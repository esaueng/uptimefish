//! Channel settings and validation shared by the API and dispatcher.

use std::fmt;

use lettre::Address;
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uptimefish_checker::Network;
use url::{Host, Url};

const MAX_RECIPIENTS: usize = 20;
const MAX_ADDRESS_BYTES: usize = 254;
const MAX_URL_BYTES: usize = 4096;
const MAX_HEADERS: usize = 16;
const MAX_HEADER_NAME_BYTES: usize = 128;
const MAX_HEADER_VALUE_BYTES: usize = 2048;
const MAX_SECRET_BYTES: usize = 512;

pub(crate) const SIGNATURE_HEADER: &str = "x-uptimefish-signature";
pub(crate) const TIMESTAMP_HEADER: &str = "x-uptimefish-timestamp";

/// Destination settings. Serialized values contain credentials and are for storage.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ChannelConfig {
    Email {
        recipients: Vec<String>,
    },
    Slack {
        url: Url,
    },
    Discord {
        url: Url,
    },
    Telegram {
        bot_token: String,
        chat_id: String,
    },
    Teams {
        url: Url,
    },
    Pushover {
        user_key: String,
        app_token: String,
        /// -2 through 2. Priority 2 repeats on the device every 60 seconds
        /// until acknowledged or until one hour elapses.
        #[serde(default)]
        priority: Option<i8>,
    },
    Ntfy {
        #[serde(default = "default_ntfy_server")]
        server_url: Url,
        topic: String,
        #[serde(default)]
        access_token: Option<String>,
        /// 1 (minimum) through 5 (maximum), or `None` for the server default.
        #[serde(default)]
        priority: Option<u8>,
    },
    Webhook {
        url: Url,
        /// Extra header name/value pairs. Names must be unique ignoring case.
        #[serde(default)]
        headers: Vec<(String, String)>,
        #[serde(default)]
        signing_secret: Option<String>,
    },
}

fn default_ntfy_server() -> Url {
    Url::parse("https://ntfy.sh").expect("fixed ntfy endpoint is a URL")
}

/// Display data the API can safely serialize and show in the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RedactedChannel {
    pub kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipient_count: Option<usize>,
}

impl fmt::Debug for ChannelConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChannelConfig")
            .field("channel", &self.redacted())
            .finish_non_exhaustive()
    }
}

/// Invalid settings. Neither the display text nor debug output contains values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ValidationError {
    #[error("{0} is empty or too long")]
    Length(&'static str),
    #[error("{0} is invalid")]
    Format(&'static str),
    #[error("the URL scheme is not allowed for this channel and network")]
    UrlScheme,
    #[error("the destination address is not allowed")]
    BlockedAddress,
    #[error("webhook header names contain a duplicate or reserved name")]
    HeaderName,
}

impl ChannelConfig {
    pub fn redacted(&self) -> RedactedChannel {
        let (kind, recipient_count) = match self {
            Self::Email { recipients } => ("email", Some(recipients.len())),
            Self::Slack { .. } => ("slack", None),
            Self::Discord { .. } => ("discord", None),
            Self::Telegram { .. } => ("telegram", None),
            Self::Teams { .. } => ("teams", None),
            Self::Pushover { .. } => ("pushover", None),
            Self::Ntfy { .. } => ("ntfy", None),
            Self::Webhook { .. } => ("webhook", None),
        };
        RedactedChannel {
            kind,
            recipient_count,
        }
    }

    /// Checks lengths and formats for storage. Use [`Self::validate_for`] to
    /// apply the destination policy of a dispatcher as well.
    pub fn validate(&self) -> Result<(), ValidationError> {
        self.validate_for(&Network::Any)
    }

    /// Validates settings and checks IP literals. The dispatcher checks DNS
    /// answers at connection time.
    pub fn validate_for(&self, network: &Network) -> Result<(), ValidationError> {
        match self {
            Self::Email { recipients } => validate_recipients(recipients),
            Self::Slack { url } | Self::Discord { url } | Self::Teams { url } => {
                validate_url(url, network, false)
            }
            Self::Telegram { bot_token, chat_id } => {
                length(bot_token, 128, "bot token")?;
                if !bot_token.split_once(':').is_some_and(|(id, token)| {
                    !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()) && slug(token)
                }) {
                    return Err(ValidationError::Format("bot token"));
                }
                length(chat_id, 64, "chat id")?;
                if telegram_chat_number(chat_id).is_some()
                    || chat_id.strip_prefix('@').is_some_and(|name| {
                        !name.is_empty()
                            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    })
                {
                    Ok(())
                } else {
                    Err(ValidationError::Format("chat id"))
                }
            }
            Self::Pushover {
                user_key,
                app_token,
                priority,
            } => {
                pushover_key(user_key, "user key")?;
                pushover_key(app_token, "app token")?;
                validate_priority(*priority, -2..=2)
            }
            Self::Ntfy {
                server_url,
                topic,
                access_token,
                priority,
            } => {
                validate_url(server_url, network, true)?;
                if server_url.query().is_some() {
                    return Err(ValidationError::Format("server URL"));
                }
                length(topic, 64, "topic")?;
                if !slug(topic) {
                    return Err(ValidationError::Format("topic"));
                }
                if let Some(token) = access_token {
                    length(token, MAX_SECRET_BYTES, "access token")?;
                    if !token.bytes().all(|b| b.is_ascii_graphic()) {
                        return Err(ValidationError::Format("access token"));
                    }
                }
                validate_priority(*priority, 1..=5)
            }
            Self::Webhook {
                url,
                headers,
                signing_secret,
            } => {
                validate_url(url, network, true)?;
                webhook_headers(headers)?;
                if let Some(secret) = signing_secret {
                    length(secret, MAX_SECRET_BYTES, "signing secret")?;
                }
                Ok(())
            }
        }
    }
}

pub(crate) fn address(value: &str, field: &'static str) -> Result<Address, ValidationError> {
    length(value, MAX_ADDRESS_BYTES, field)?;
    if value.chars().any(|c| c.is_control()) {
        return Err(ValidationError::Format(field));
    }
    value.parse().map_err(|_| ValidationError::Format(field))
}

pub(crate) fn length(value: &str, max: usize, field: &'static str) -> Result<(), ValidationError> {
    if value.is_empty() || value.len() > max {
        return Err(ValidationError::Length(field));
    }
    Ok(())
}

pub(crate) fn telegram_chat_number(value: &str) -> Option<i64> {
    value.parse().ok().filter(|&id| id != 0)
}

fn validate_recipients(recipients: &[String]) -> Result<(), ValidationError> {
    if recipients.is_empty() || recipients.len() > MAX_RECIPIENTS {
        return Err(ValidationError::Length("recipients"));
    }
    for recipient in recipients {
        address(recipient, "recipient address")?;
    }
    Ok(())
}

fn validate_url(url: &Url, network: &Network, allow_http: bool) -> Result<(), ValidationError> {
    length(url.as_str(), MAX_URL_BYTES, "URL")?;
    if url.scheme() != "https"
        && !(allow_http && matches!(network, Network::Any) && url.scheme() == "http")
    {
        return Err(ValidationError::UrlScheme);
    }
    if !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.port() == Some(0)
    {
        return Err(ValidationError::Format("URL"));
    }
    let ip = match url.host() {
        Some(Host::Domain(_)) => return Ok(()),
        Some(Host::Ipv4(ip)) => ip.into(),
        Some(Host::Ipv6(ip)) => ip.into(),
        None => return Err(ValidationError::Format("URL")),
    };
    if !network.allows(ip) {
        return Err(ValidationError::BlockedAddress);
    }
    Ok(())
}

fn slug(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn pushover_key(value: &str, field: &'static str) -> Result<(), ValidationError> {
    if value.len() != 30 || !value.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return Err(ValidationError::Format(field));
    }
    Ok(())
}

fn validate_priority<T: PartialOrd>(
    priority: Option<T>,
    range: std::ops::RangeInclusive<T>,
) -> Result<(), ValidationError> {
    if priority.is_some_and(|value| !range.contains(&value)) {
        return Err(ValidationError::Format("priority"));
    }
    Ok(())
}

pub(crate) fn webhook_headers(headers: &[(String, String)]) -> Result<HeaderMap, ValidationError> {
    if headers.len() > MAX_HEADERS {
        return Err(ValidationError::Length("headers"));
    }
    let mut map = HeaderMap::with_capacity(headers.len());
    for (name, value) in headers {
        length(name, MAX_HEADER_NAME_BYTES, "header name")?;
        if value.len() > MAX_HEADER_VALUE_BYTES {
            return Err(ValidationError::Length("header value"));
        }
        let name = HeaderName::from_bytes(name.as_bytes())
            .map_err(|_| ValidationError::Format("header name"))?;
        // Keep framing, routing and the signature under the dispatcher's control.
        if name.as_str().starts_with("proxy-")
            || name.as_str().starts_with("content-")
            || matches!(
                name.as_str(),
                "host"
                    | "connection"
                    | "keep-alive"
                    | "transfer-encoding"
                    | "upgrade"
                    | "te"
                    | "trailer"
                    | "expect"
                    | SIGNATURE_HEADER
                    | TIMESTAMP_HEADER
            )
            || map.contains_key(&name)
        {
            return Err(ValidationError::HeaderName);
        }
        let mut value =
            HeaderValue::from_str(value).map_err(|_| ValidationError::Format("header value"))?;
        value.set_sensitive(true);
        map.insert(name, value);
    }
    Ok(map)
}

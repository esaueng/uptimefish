//! HTTP delivery, destination policy and webhook signing.

use std::fmt::Write;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue, RETRY_AFTER};
use reqwest::{Client, ClientBuilder, Response, StatusCode};
use ring::hmac;
use serde::Deserialize;
use uptimefish_checker::{Network, PolicyResolver, classify_request_error};
use uptimefish_core::Failure;
use url::Url;

use crate::config::{ChannelConfig, SIGNATURE_HEADER, TIMESTAMP_HEADER, webhook_headers};
use crate::dispatch::{BuildError, DeliveryError};
use crate::event::Event;
use crate::render;

pub(crate) struct Http {
    client: Client,
}

impl Http {
    pub fn new(network: Network) -> Result<Self, BuildError> {
        Ok(Self {
            client: Self::client_builder(network)
                .build()
                .map_err(|_| BuildError::Http)?,
        })
    }

    pub(crate) fn client_builder(network: Network) -> ClientBuilder {
        Client::builder()
            .user_agent(concat!("UptimeFish/", env!("CARGO_PKG_VERSION")))
            .dns_resolver(PolicyResolver::new(network))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .referer(false)
            .connection_verbose(false)
            // HTTP/2 frame diagnostics can log the path, which may contain a token.
            .http1_only()
            // Every delivery resolves and connects afresh, so a range removed
            // from the network at run time stops deliveries at once instead
            // of living on in a pooled connection.
            .pool_max_idle_per_host(0)
    }

    #[cfg(test)]
    pub(crate) fn for_test(client: Client) -> Self {
        Self { client }
    }

    pub async fn send(
        &self,
        channel: &ChannelConfig,
        event: &Event,
        now: SystemTime,
    ) -> Result<(), DeliveryError> {
        let (request, confirmation) = match channel {
            ChannelConfig::Email { .. } => return Err(DeliveryError::EmailUnavailable),
            ChannelConfig::Slack { url } => (
                self.client.post(url.clone()).json(&render::slack(event)),
                Confirmation::Http,
            ),
            ChannelConfig::Discord { url } => (
                self.client
                    .post(discord_url(url))
                    .json(&render::discord(event)),
                Confirmation::Http,
            ),
            ChannelConfig::Telegram { bot_token, chat_id } => (
                self.client
                    .post(format!(
                        "https://api.telegram.org/bot{bot_token}/sendMessage"
                    ))
                    .json(&render::telegram(event, chat_id)),
                Confirmation::Telegram,
            ),
            ChannelConfig::Teams { url } => (
                self.client.post(url.clone()).json(&render::teams(event)),
                Confirmation::Http,
            ),
            ChannelConfig::Pushover {
                user_key,
                app_token,
                priority,
            } => (
                self.client
                    .post("https://api.pushover.net/1/messages.json")
                    .json(&render::pushover(event, user_key, app_token, *priority)),
                Confirmation::Pushover,
            ),
            ChannelConfig::Ntfy {
                server_url,
                topic,
                access_token,
                priority,
            } => {
                let mut request = self
                    .client
                    .post(server_url.clone())
                    .json(&render::ntfy(event, topic, *priority));
                if let Some(token) = access_token {
                    let value = sensitive_value(&format!("Bearer {token}"))?;
                    request = request.header(AUTHORIZATION, value);
                }
                (request, Confirmation::Http)
            }
            ChannelConfig::Webhook {
                url,
                headers,
                signing_secret,
            } => {
                let body = event
                    .webhook_body()
                    .map_err(|_| DeliveryError::InvalidMessage)?;
                let mut request = self
                    .client
                    .post(url.clone())
                    .headers(webhook_headers(headers)?)
                    .header(CONTENT_TYPE, "application/json");
                if let Some(secret) = signing_secret {
                    let timestamp = now
                        .duration_since(UNIX_EPOCH)
                        .map_err(|_| DeliveryError::Clock)?
                        .as_secs()
                        .to_string();
                    let signature = webhook_signature(secret, &timestamp, &body)?;
                    request = request
                        .header(TIMESTAMP_HEADER, timestamp)
                        .header(SIGNATURE_HEADER, signature);
                }
                (request.body(body), Confirmation::Http)
            }
        };
        let response = request.send().await.map_err(request_error)?;
        let status = response.status();
        if status.is_success() {
            confirmation.check(response).await
        } else if status == StatusCode::TOO_MANY_REQUESTS {
            let delay = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| retry_after(value, SystemTime::now()));
            Err(DeliveryError::RateLimited { retry_after: delay })
        } else if status.is_server_error() {
            Err(DeliveryError::HttpUnavailable {
                status: status.as_u16(),
            })
        } else {
            Err(DeliveryError::HttpRejected {
                status: status.as_u16(),
            })
        }
    }
}

enum Confirmation {
    Http,
    Telegram,
    Pushover,
}

impl Confirmation {
    async fn check(self, mut response: Response) -> Result<(), DeliveryError> {
        if matches!(self, Self::Http) {
            return Ok(());
        }

        // The APIs return JSON. Read only a bounded acknowledgement and
        // discard all fields other than the provider's success flag.
        const MAX_ACK_BYTES: usize = 32 * 1024;
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(request_error)? {
            if chunk.len() > MAX_ACK_BYTES - body.len() {
                return Err(DeliveryError::ProviderRejected);
            }
            body.extend_from_slice(&chunk);
        }
        #[derive(Deserialize)]
        struct TelegramAck {
            ok: bool,
        }
        #[derive(Deserialize)]
        struct PushoverAck {
            status: u8,
        }
        let accepted = match self {
            Self::Telegram => serde_json::from_slice::<TelegramAck>(&body).is_ok_and(|ack| ack.ok),
            Self::Pushover => {
                serde_json::from_slice::<PushoverAck>(&body).is_ok_and(|ack| ack.status == 1)
            }
            Self::Http => true,
        };
        if accepted {
            Ok(())
        } else {
            Err(DeliveryError::ProviderRejected)
        }
    }
}

fn discord_url(url: &Url) -> Url {
    // With wait=false the API can return success without saving the message.
    let mut destination = url.clone();
    destination
        .query_pairs_mut()
        .clear()
        .extend_pairs(url.query_pairs().filter(|(key, _)| key != "wait"))
        .append_pair("wait", "true");
    destination
}

fn retry_after(value: &str, now: SystemTime) -> Option<Duration> {
    const MAX_DELAY: Duration = Duration::from_secs(86_400);
    let value = value.trim();
    let delay = if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        Duration::from_secs(value.parse().unwrap_or(MAX_DELAY.as_secs()))
    } else {
        let at = httpdate::parse_http_date(value).ok()?;
        at.duration_since(now).unwrap_or_default()
    };
    Some(delay.min(MAX_DELAY))
}

fn request_error(error: reqwest::Error) -> DeliveryError {
    match classify_request_error(&error) {
        Failure::Timeout => DeliveryError::Timeout,
        Failure::BlockedAddress => DeliveryError::BlockedAddress,
        Failure::Tls => DeliveryError::Tls,
        _ if error.is_builder() => DeliveryError::InvalidMessage,
        _ => DeliveryError::Transport,
    }
}

fn webhook_signature(
    secret: &str,
    timestamp: &str,
    body: &[u8],
) -> Result<HeaderValue, DeliveryError> {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    let mut context = hmac::Context::with_key(&key);
    context.update(timestamp.as_bytes());
    context.update(b".");
    context.update(body);
    let tag = context.sign();
    let mut signature = String::with_capacity(7 + 2 * tag.as_ref().len());
    signature.push_str("sha256=");
    for byte in tag.as_ref() {
        write!(&mut signature, "{byte:02x}").map_err(|_| DeliveryError::InvalidMessage)?;
    }
    sensitive_value(&signature)
}

fn sensitive_value(value: &str) -> Result<HeaderValue, DeliveryError> {
    let mut value = HeaderValue::from_str(value).map_err(|_| DeliveryError::InvalidMessage)?;
    value.set_sensitive(true);
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Answers every request with 200 and keeps the connection open, as a
    /// keep-alive server would, counting connections.
    async fn keep_alive_server() -> (u16, Arc<AtomicUsize>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accepted = Arc::new(AtomicUsize::new(0));
        let count = accepted.clone();
        tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                count.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = [0; 4096];
                    while let Ok(n) = stream.read(&mut buf).await {
                        if n == 0 {
                            break;
                        }
                        let reply = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n";
                        if stream.write_all(reply).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        (port, accepted)
    }

    #[tokio::test]
    async fn a_removed_range_stops_the_next_delivery() {
        let (port, accepted) = keep_alive_server().await;
        let network = Network::listed(Vec::new());
        let client = Http::client_builder(network.clone()).build().unwrap();
        let url = format!("http://localhost:{port}/hook");
        assert!(network.set_extra(vec!["127.0.0.1/32".parse().unwrap()]));
        let response = client.post(&url).send().await.unwrap();
        assert_eq!(response.status(), 200);
        drop(response);
        // Revoked: the next delivery must not reuse the open connection.
        assert!(network.set_extra(Vec::new()));
        assert!(client.post(&url).send().await.is_err());
        assert_eq!(accepted.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn retry_after_accepts_seconds_or_http_date() {
        let now = UNIX_EPOCH + Duration::from_secs(784_111_776);
        assert_eq!(retry_after(" 60 ", now), Some(Duration::from_secs(60)));
        assert_eq!(
            retry_after("Sun, 06 Nov 1994 08:49:42 GMT", now),
            Some(Duration::from_secs(6))
        );
        assert_eq!(
            retry_after("Sun, 06 Nov 1994 08:49:00 GMT", now),
            Some(Duration::ZERO)
        );
        assert_eq!(retry_after("-1", now), None);
    }

    #[test]
    fn retry_after_caps_large_delays_in_both_formats() {
        let now = UNIX_EPOCH + Duration::from_secs(784_111_776);
        let max = Duration::from_secs(86_400);
        let future = httpdate::fmt_http_date(now + Duration::from_secs(365 * 86_400));
        for value in [
            "86401",
            "18446744073709551615",
            "18446744073709551616",
            &future,
        ] {
            assert_eq!(retry_after(value, now), Some(max));
        }
    }
}

//! Calls to the Uptime Fish server: the two agent endpoints of the
//! documented contract, and nothing else.
//!
//! The client follows no redirects and caps every response body it reads,
//! so a misbehaving server can neither move the token elsewhere nor make
//! the agent buffer without limit. The token is read from its file, sent
//! only in a sensitive `Authorization` header, and never logged; after the
//! server refuses it, the file is read again, so a rotated token is picked
//! up without a restart.

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, SystemTime};

use reqwest::header::{self, HeaderMap, HeaderValue};
use reqwest::{Response, StatusCode, redirect};
use serde_json::Value;
use uptimefish_core::agent::{AgentConfig, BatchReply};
use url::Url;

use crate::backoff::parse_retry_after;
use crate::buffer::Batch;
use crate::config::{Config, Token, read_token};

/// Largest monitor list read. [`crate::monitors::MAX_MONITORS`] monitors
/// of a few KiB each fit with room to spare.
const MAX_CONFIG_BYTES: usize = 16 * 1024 * 1024;
/// Largest reply to a batch read.
const MAX_REPLY_BYTES: usize = 1024 * 1024;
/// Longest a call may take, unless a shorter deadline is given.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Why a call did not succeed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CallError {
    /// 401 or 403: the token is wrong, revoked, or not an agent token.
    Auth(StatusCode),
    /// 429 or 503: the server asked the agent to wait, perhaps saying how
    /// long. A 503 to a batch means the server could not confirm it was
    /// stored; the same batch is sent again.
    Busy {
        status: StatusCode,
        retry_after: Option<Duration>,
    },
    /// The batch can never be taken, such as a 422: retrying it cannot
    /// help. Only for batches. `code` is the error code, when it is one the
    /// contract names; anything else the server says is not kept.
    Refused {
        status: StatusCode,
        code: Option<&'static str>,
    },
    /// 413: the batch is too large for the server, or for a proxy in front
    /// of it with a smaller limit. It was not taken; smaller ones may be.
    TooLarge,
    /// Anything else worth retrying: a network error, a timeout, another
    /// 5xx, an unexpected status or an unreadable body.
    Transient(String),
}

impl fmt::Display for CallError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CallError::Auth(status) => write!(f, "the server refused the token ({status})"),
            CallError::Busy {
                status,
                retry_after: Some(after),
            } => write!(f, "{status}, retry after {}s", after.as_secs()),
            CallError::Busy { status, .. } => write!(f, "{status}"),
            CallError::Refused { status, code } => match code {
                Some(code) => write!(f, "{status} {code}"),
                None => write!(f, "{status}"),
            },
            CallError::TooLarge => f.write_str("413 Payload Too Large"),
            CallError::Transient(reason) => f.write_str(reason),
        }
    }
}

/// A new monitor list, or none since the ETag sent.
#[derive(Debug)]
pub(crate) enum Fetched {
    Config {
        config: AgentConfig,
        etag: Option<String>,
    },
    NotModified,
}

/// The reasons the contract names for rejecting a result. The agent logs
/// these names and nothing else the server writes: a server, or whatever
/// answers in its place, holds the agent's token, and any free text it
/// sends could carry it into the agent's logs.
const REJECT_REASONS: [&str; 5] = [
    "not_assigned",
    "paused",
    "too_old",
    "in_future",
    "invalid_elapsed",
];

/// The error codes the contract names for a refused batch.
const BATCH_ERROR_CODES: [&str; 8] = [
    "invalid_gzip",
    "invalid_json",
    "invalid_body",
    "invalid_batch_id",
    "too_many_results",
    "payload_too_large",
    "unsupported_media_type",
    "unsupported_encoding",
];

/// `name` if the contract names it among `known`, else `other`.
fn known(name: &str, known: &[&'static str]) -> &'static str {
    known
        .iter()
        .find(|known| **known == name)
        .copied()
        .unwrap_or("other")
}

/// The server's reply to a delivered batch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Reply {
    pub accepted: u64,
    pub duplicate: bool,
    /// Rejected results, counted by reason: one the contract names, or
    /// `other`.
    pub rejected: BTreeMap<&'static str, u64>,
    /// Whether the body could not be read. The batch is delivered
    /// anyway: the server said 200.
    pub unreadable: bool,
}

impl Reply {
    fn parse(body: &[u8]) -> Self {
        if let Ok(reply) = serde_json::from_slice::<BatchReply>(body) {
            let mut rejected = BTreeMap::new();
            for item in reply.rejected {
                let reason = serde_json::to_value(item.reason).unwrap_or_default();
                let reason = known(reason.as_str().unwrap_or_default(), &REJECT_REASONS);
                *rejected.entry(reason).or_default() += 1;
            }
            return Self {
                accepted: u64::from(reply.accepted),
                duplicate: reply.duplicate,
                rejected,
                unreadable: false,
            };
        }
        // A newer server may send reasons this build does not know. Count
        // them as `other` rather than lose the reply.
        let Ok(value) = serde_json::from_slice::<Value>(body) else {
            return Self {
                unreadable: true,
                ..Self::default()
            };
        };
        let mut rejected = BTreeMap::new();
        for item in value["rejected"].as_array().into_iter().flatten() {
            let reason = known(item["reason"].as_str().unwrap_or_default(), &REJECT_REASONS);
            *rejected.entry(reason).or_default() += 1;
        }
        Self {
            accepted: value["accepted"].as_u64().unwrap_or(0),
            duplicate: value["duplicate"].as_bool().unwrap_or(false),
            rejected,
            unreadable: false,
        }
    }
}

pub(crate) struct Server {
    http: reqwest::Client,
    config_url: Url,
    results_url: Url,
    token_file: PathBuf,
    token: Mutex<Token>,
}

impl fmt::Debug for Server {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Server")
            .field("config_url", &self.config_url.as_str())
            .finish_non_exhaustive()
    }
}

impl Server {
    pub fn new(config: &Config, token: Token) -> Result<Self, reqwest::Error> {
        let http = reqwest::Client::builder()
            .user_agent(concat!("uptimefish-agent/", env!("CARGO_PKG_VERSION")))
            // A redirect could carry the agent to another host; the server
            // URL must be the final one.
            .redirect(redirect::Policy::none())
            .https_only(!config.allow_insecure_http)
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .retry(reqwest::retry::never())
            .build()?;
        let join = |path: &str| {
            config
                .server_url
                .join(path)
                .expect("a fixed relative path joins any base URL")
        };
        Ok(Self {
            http,
            config_url: join("api/v1/agent/config"),
            results_url: join("api/v1/agent/results"),
            token_file: config.token_file.clone(),
            token: Mutex::new(token),
        })
    }

    fn authorization(&self) -> HeaderValue {
        let token = self.token.lock().unwrap_or_else(PoisonError::into_inner);
        // The token was checked to be letters, digits and `_` when read.
        let mut value = HeaderValue::from_str(&format!("Bearer {}", token.expose()))
            .unwrap_or_else(|_| HeaderValue::from_static("Bearer invalid"));
        value.set_sensitive(true);
        value
    }

    /// Reads the token file again, after the server refused the token.
    /// Returns whether it now holds a different token.
    pub fn reload_token(&self) -> bool {
        match read_token(&self.token_file) {
            Ok(token) => {
                let mut current = self.token.lock().unwrap_or_else(PoisonError::into_inner);
                let changed = *current != token;
                *current = token;
                changed
            }
            Err(error) => {
                tracing::warn!(error = %report(&error), "keeping the token already read");
                false
            }
        }
    }

    /// `GET /api/v1/agent/config`, with `If-None-Match: etag` if given.
    pub async fn fetch_config(&self, etag: Option<&str>) -> Result<Fetched, CallError> {
        let mut request = self
            .http
            .get(self.config_url.clone())
            .header(header::AUTHORIZATION, self.authorization())
            .header(header::ACCEPT, "application/json");
        if let Some(etag) = etag.and_then(|etag| HeaderValue::from_str(etag).ok()) {
            request = request.header(header::IF_NONE_MATCH, etag);
        }
        let response = request.send().await.map_err(transport)?;
        match response.status() {
            StatusCode::OK => {}
            StatusCode::NOT_MODIFIED => return Ok(Fetched::NotModified),
            status => return Err(failure(status, response.headers(), false)),
        }
        let etag = response
            .headers()
            .get(header::ETAG)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let body = read_capped(response, MAX_CONFIG_BYTES).await?;
        let config = serde_json::from_slice(&body).map_err(|error| {
            // serde_json's message can quote the offending value, which
            // the server wrote; only where it failed is kept.
            CallError::Transient(format!(
                "the monitor list did not parse ({:?} error at line {}, column {})",
                error.classify(),
                error.line(),
                error.column()
            ))
        })?;
        Ok(Fetched::Config { config, etag })
    }

    /// `POST /api/v1/agent/results` with `batch`, gzip-compressed, within
    /// `timeout` if given.
    pub async fn push(&self, batch: &Batch, timeout: Option<Duration>) -> Result<Reply, CallError> {
        let mut request = self
            .http
            .post(self.results_url.clone())
            .header(header::AUTHORIZATION, self.authorization())
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::CONTENT_ENCODING, "gzip")
            .header(header::ACCEPT, "application/json")
            .body(batch.body.to_vec());
        if let Some(timeout) = timeout {
            request = request.timeout(timeout);
        }
        let response = request.send().await.map_err(transport)?;
        let status = response.status();
        if status != StatusCode::OK {
            let error = failure(status, response.headers(), true);
            return Err(match error {
                // Only a refusal carrying one of the server's own error
                // codes refuses the batch for good. Without one, it may come
                // from a proxy in front of the server, such as one instance
                // in a rolling deployment, and may pass: it is retried.
                CallError::Refused { status, .. } => match error_code(response).await {
                    Some(code) if code != "other" => CallError::Refused {
                        status,
                        code: Some(code),
                    },
                    _ => CallError::Transient(format!(
                        "{status} without an Uptime Fish error code, perhaps from a proxy"
                    )),
                },
                other => other,
            });
        }
        // Delivered whatever the body says.
        let body = read_capped(response, MAX_REPLY_BYTES)
            .await
            .unwrap_or_default();
        Ok(Reply::parse(&body))
    }
}

/// What a status other than 200 and 304 means. `batch` says whether it
/// answered a batch, where some 4xx refuse the batch for good.
fn failure(status: StatusCode, headers: &HeaderMap, batch: bool) -> CallError {
    match status {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => CallError::Auth(status),
        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => CallError::Busy {
            status,
            retry_after: headers
                .get(header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| parse_retry_after(value, SystemTime::now())),
        },
        StatusCode::PAYLOAD_TOO_LARGE if batch => CallError::TooLarge,
        StatusCode::BAD_REQUEST
        | StatusCode::UNSUPPORTED_MEDIA_TYPE
        | StatusCode::UNPROCESSABLE_ENTITY
            if batch =>
        {
            CallError::Refused { status, code: None }
        }
        StatusCode::NOT_FOUND => CallError::Transient(
            "404: the server has no agent endpoints; check server_url, and that the server \
             sets [agents] enabled = true"
                .into(),
        ),
        status if status.is_redirection() => CallError::Transient(format!(
            "{status}: the server redirects; set server_url to the address it redirects to"
        )),
        status => CallError::Transient(status.to_string()),
    }
}

/// The `error.code` of an error body, if it has one the contract names.
async fn error_code(response: Response) -> Option<&'static str> {
    let body = read_capped(response, 64 * 1024).await.ok()?;
    let value: Value = serde_json::from_slice(&body).ok()?;
    Some(known(value["error"]["code"].as_str()?, &BATCH_ERROR_CODES))
}

async fn read_capped(mut response: Response, cap: usize) -> Result<Vec<u8>, CallError> {
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport)? {
        if body.len() + chunk.len() > cap {
            return Err(CallError::Transient(format!(
                "the response is larger than {cap} bytes"
            )));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn transport(error: reqwest::Error) -> CallError {
    CallError::Transient(describe(&error))
}

/// What kind of failure a call met, in words of our own. The error's own
/// text is not used: its sources can carry text the peer sent, such as an
/// HTTP/2 `GOAWAY`'s debug data, and the server could put the token there.
fn describe(error: &reqwest::Error) -> String {
    let what = if error.is_timeout() {
        "the call timed out"
    } else if error.is_connect() {
        "could not connect to the server"
    } else if error.is_body() || error.is_decode() {
        "the response could not be read"
    } else if error.is_request() {
        "the request failed"
    } else {
        "the call failed"
    };
    // An I/O error's kind is ours to name, and says a good deal.
    let mut source = error.source();
    while let Some(cause) = source {
        if let Some(io) = cause.downcast_ref::<std::io::Error>() {
            return format!("{what} ({:?})", io.kind());
        }
        source = cause.source();
    }
    what.to_owned()
}

/// An error and its sources, joined by `: `.
pub fn report(error: &dyn Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_text = cause.to_string();
        if !text.ends_with(&cause_text) {
            text.push_str(": ");
            text.push_str(&cause_text);
        }
        source = cause.source();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_count_rejections_by_reason() {
        let reply = Reply::parse(
            br#"{"accepted": 2, "duplicate": false, "rejected": [
                {"index": 1, "monitor": 9, "reason": "not_assigned"},
                {"index": 3, "monitor": 9, "reason": "not_assigned"},
                {"index": 4, "monitor": 2, "reason": "too_old"}]}"#,
        );
        assert_eq!(reply.accepted, 2);
        assert!(!reply.unreadable);
        assert_eq!(
            reply.rejected,
            BTreeMap::from([("not_assigned", 2), ("too_old", 1)])
        );
    }

    /// Regression: an unknown reason was kept as the server wrote it, and
    /// logged, so a server could write the agent's token into its logs.
    #[test]
    fn replies_with_new_reasons_count_as_other() {
        let reply = Reply::parse(
            br#"{"accepted": 0, "duplicate": true, "rejected": [
                {"index": 0, "monitor": 1, "reason": "uwa_0123456789abcdef"},
                {"index": 1, "monitor": 1, "reason": "too_old"}]}"#,
        );
        assert!(reply.duplicate);
        assert_eq!(
            reply.rejected,
            BTreeMap::from([("other", 1), ("too_old", 1)])
        );
        assert!(Reply::parse(b"not json").unreadable);
        assert_eq!(known("uwa_x", &BATCH_ERROR_CODES), "other");
        assert_eq!(known("invalid_gzip", &BATCH_ERROR_CODES), "invalid_gzip");
    }

    #[test]
    fn statuses_map_to_what_the_agent_does() {
        let mut headers = HeaderMap::new();
        assert_eq!(
            failure(StatusCode::UNAUTHORIZED, &headers, true),
            CallError::Auth(StatusCode::UNAUTHORIZED)
        );
        assert_eq!(
            failure(StatusCode::FORBIDDEN, &headers, false),
            CallError::Auth(StatusCode::FORBIDDEN)
        );
        assert_eq!(
            failure(StatusCode::SERVICE_UNAVAILABLE, &headers, true),
            CallError::Busy {
                status: StatusCode::SERVICE_UNAVAILABLE,
                retry_after: None
            }
        );
        headers.insert(header::RETRY_AFTER, HeaderValue::from_static("12"));
        assert_eq!(
            failure(StatusCode::TOO_MANY_REQUESTS, &headers, false),
            CallError::Busy {
                status: StatusCode::TOO_MANY_REQUESTS,
                retry_after: Some(Duration::from_secs(12))
            }
        );
        assert!(matches!(
            failure(StatusCode::UNPROCESSABLE_ENTITY, &headers, true),
            CallError::Refused { .. }
        ));
        // A proxy's smaller limit is not the batch's fault: it is split.
        assert_eq!(
            failure(StatusCode::PAYLOAD_TOO_LARGE, &headers, true),
            CallError::TooLarge
        );
        // A monitor list is never refused for good.
        assert!(matches!(
            failure(StatusCode::UNPROCESSABLE_ENTITY, &headers, false),
            CallError::Transient(_)
        ));
        for status in [
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::NOT_FOUND,
            StatusCode::FOUND,
        ] {
            assert!(matches!(
                failure(status, &headers, true),
                CallError::Transient(_)
            ));
        }
    }

    /// Transport errors are described in our own words only: the error's
    /// text can carry what the peer sent.
    #[tokio::test]
    async fn transport_errors_are_described_in_our_own_words() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let error = reqwest::Client::new()
            .get(format!("http://{addr}/secret-path-uwa_0123"))
            .send()
            .await
            .unwrap_err();
        let CallError::Transient(text) = transport(error) else {
            panic!("transient");
        };
        assert!(
            text.starts_with("could not connect to the server"),
            "{text}"
        );
        assert!(!text.contains("secret-path"), "{text}");
        assert!(!text.contains("127.0.0.1"), "{text}");
    }
}

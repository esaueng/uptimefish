//! The result of one check.
//!
//! Results carry status codes, timings, certificate lifetime and failure kinds.
//! They omit response bodies and error text to keep private data inside the
//! network that produced it, which matters most for customer agents.

use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::id::{LocationId, MonitorId};
use crate::time::{Timestamp, millis};

/// One check of one monitor from one location.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckResult {
    pub monitor: MonitorId,
    pub location: LocationId,
    pub started_at: Timestamp,
    /// Time from starting the request to the final outcome.
    #[serde(with = "millis")]
    pub elapsed: Duration,
    pub outcome: Outcome,
    /// Whole 24-hour days remaining on a verified TLS leaf certificate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls_days_remaining: Option<u32>,
}

/// Whether the check passed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Outcome {
    Up {
        /// The final HTTP status, for HTTP-based checks.
        status: Option<u16>,
    },
    Down {
        failure: Failure,
    },
}

impl Outcome {
    pub fn is_up(&self) -> bool {
        matches!(self, Outcome::Up { .. })
    }

    pub fn failure(&self) -> Option<Failure> {
        match self {
            Outcome::Up { .. } => None,
            Outcome::Down { failure } => Some(*failure),
        }
    }
}

/// Why a check failed. Deliberately carries no free text from the target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Failure {
    /// No complete response within the timeout.
    Timeout,
    /// The host name did not resolve.
    Dns,
    /// No answer of the requested type, or an expected value was absent.
    DnsMismatch,
    /// The connection was refused, reset or unreachable.
    Connect,
    /// The TLS handshake or certificate check failed.
    Tls,
    /// The verified leaf expires within the configured minimum lifetime.
    TlsExpiringSoon,
    /// A passive monitor was passed to an active checker.
    PassiveCheck,
    /// A heartbeat ping was due and did not arrive.
    HeartbeatOverdue,
    /// The server sent something that is not valid HTTP.
    Protocol,
    /// The target resolved to an address checks may not reach, such as a
    /// private or cloud-metadata address on a hosted node.
    BlockedAddress,
    /// Too many redirects, or a redirect to an unsupported scheme.
    Redirect,
    /// The response status is not accepted.
    Status { code: u16 },
    /// The body exceeded the size limit for keyword and JSON checks.
    BodyTooLarge,
    /// The keyword rule did not hold.
    Keyword,
    /// The body is not valid JSON.
    InvalidJson,
    /// Nothing at the JSON Pointer.
    JsonMissing,
    /// The value at the JSON Pointer differs from the expected one.
    JsonMismatch,
}

impl Failure {
    /// Every failure whose wording is fixed: all but
    /// [`Status`](Failure::Status), whose wording has the code in it. For
    /// finding stored failures by the words people see for them.
    pub const FIXED: [Failure; 16] = [
        Failure::Timeout,
        Failure::Dns,
        Failure::DnsMismatch,
        Failure::Connect,
        Failure::Tls,
        Failure::TlsExpiringSoon,
        Failure::PassiveCheck,
        Failure::HeartbeatOverdue,
        Failure::Protocol,
        Failure::BlockedAddress,
        Failure::Redirect,
        Failure::BodyTooLarge,
        Failure::Keyword,
        Failure::InvalidJson,
        Failure::JsonMissing,
        Failure::JsonMismatch,
    ];

    /// The `kind` in the serialized form.
    pub const fn kind(self) -> &'static str {
        match self {
            Failure::Timeout => "timeout",
            Failure::Dns => "dns",
            Failure::DnsMismatch => "dns_mismatch",
            Failure::Connect => "connect",
            Failure::Tls => "tls",
            Failure::TlsExpiringSoon => "tls_expiring_soon",
            Failure::PassiveCheck => "passive_check",
            Failure::HeartbeatOverdue => "heartbeat_overdue",
            Failure::Protocol => "protocol",
            Failure::BlockedAddress => "blocked_address",
            Failure::Redirect => "redirect",
            Failure::Status { .. } => "status",
            Failure::BodyTooLarge => "body_too_large",
            Failure::Keyword => "keyword",
            Failure::InvalidJson => "invalid_json",
            Failure::JsonMissing => "json_missing",
            Failure::JsonMismatch => "json_mismatch",
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Failure::Timeout => f.write_str("timed out"),
            Failure::Dns => f.write_str("DNS lookup failed"),
            Failure::DnsMismatch => f.write_str("DNS answer did not match"),
            Failure::Connect => f.write_str("connection failed"),
            Failure::Tls => f.write_str("TLS error"),
            Failure::TlsExpiringSoon => f.write_str("TLS certificate expiring soon"),
            Failure::PassiveCheck => f.write_str("passive monitor cannot be probed"),
            Failure::HeartbeatOverdue => f.write_str("heartbeat overdue"),
            Failure::Protocol => f.write_str("invalid HTTP response"),
            Failure::BlockedAddress => f.write_str("address not allowed"),
            Failure::Redirect => f.write_str("redirect error"),
            Failure::Status { code } => write!(f, "HTTP {code}"),
            Failure::BodyTooLarge => f.write_str("response too large"),
            Failure::Keyword => f.write_str("keyword rule failed"),
            Failure::InvalidJson => f.write_str("response is not valid JSON"),
            Failure::JsonMissing => f.write_str("JSON value missing"),
            Failure::JsonMismatch => f.write_str("JSON value differs"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serialized_form_is_stable() {
        let result = CheckResult {
            monitor: MonitorId(1),
            location: LocationId(2),
            started_at: Timestamp::from_unix_millis(1_000),
            elapsed: Duration::from_millis(250),
            tls_days_remaining: None,
            outcome: Outcome::Down {
                failure: Failure::Status { code: 503 },
            },
        };
        let value = serde_json::to_value(&result).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "monitor": 1, "location": 2, "started_at": 1000, "elapsed": 250,
                "outcome": {"state": "down", "failure": {"kind": "status", "code": 503}}
            })
        );
        assert_eq!(
            serde_json::from_value::<CheckResult>(value).unwrap(),
            result
        );
    }

    #[test]
    fn kinds_match_the_serialized_form() {
        for failure in Failure::FIXED
            .into_iter()
            .chain([Failure::Status { code: 503 }])
        {
            let value = serde_json::to_value(failure).unwrap();
            assert_eq!(value["kind"], failure.kind());
        }
    }

    #[test]
    fn every_failure_but_a_status_is_in_the_fixed_list() {
        // serde names every kind it knows when it meets one it does not.
        let error = serde_json::from_str::<Failure>(r#"{"kind": "?"}"#).unwrap_err();
        let error = error.to_string();
        let known: Vec<&str> = error.split('`').skip(3).step_by(2).collect();
        let listed = Failure::FIXED.map(Failure::kind);
        assert_eq!(known.len(), listed.len() + 1, "{error}");
        for kind in known {
            assert!(kind == "status" || listed.contains(&kind), "{kind}");
        }
    }

    #[test]
    fn outcome_helpers() {
        assert!(Outcome::Up { status: Some(200) }.is_up());
        assert_eq!(
            Outcome::Down {
                failure: Failure::Dns
            }
            .failure(),
            Some(Failure::Dns)
        );
        assert_eq!(Failure::Status { code: 502 }.to_string(), "HTTP 502");
    }
}

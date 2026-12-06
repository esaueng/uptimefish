//! Notification channels and the delivery log.
//!
//! A channel is somewhere alerts go: an email address, a Slack webhook and so
//! on. Its `kind` and `config` are defined by the notify crate; storage keeps
//! them as a string and a JSON value. The config holds secrets such as webhook
//! URLs and API keys, so [`ChannelConfig`] never prints them, and nothing in
//! this crate logs them.
//!
//! Every alert sent, or attempted, goes in the delivery log. The engine counts
//! an account's email deliveries in the current UTC calendar month to enforce
//! [`Limits::monthly_alert_emails`](uptimeworker_core::Limits::monthly_alert_emails).

use std::fmt;

use serde_json::Value;
use uptimeworker_core::Timestamp;

use crate::error::StorageError;
use crate::id::{AccountId, ChannelId, DeliveryId, IncidentId};

/// The channel kind whose deliveries count toward the monthly email limit.
pub const EMAIL_KIND: &str = "email";

/// A channel's settings. Contains secrets: `Debug` prints nothing of it.
#[derive(Clone, PartialEq, Eq)]
pub struct ChannelConfig(Value);

impl ChannelConfig {
    pub const fn new(value: Value) -> Self {
        Self(value)
    }

    /// The settings, secrets included. Never log the result.
    pub const fn expose(&self) -> &Value {
        &self.0
    }

    pub fn into_inner(self) -> Value {
        self.0
    }
}

impl fmt::Debug for ChannelConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ChannelConfig(..)")
    }
}

/// A notification channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Channel {
    pub id: ChannelId,
    pub account: AccountId,
    pub name: String,
    /// Such as `email`, `slack` or `webhook`.
    pub kind: String,
    pub config: ChannelConfig,
    pub enabled: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// A channel's editable fields, for create and update.
#[derive(Debug, Clone)]
pub struct ChannelInput {
    pub name: String,
    pub kind: String,
    pub config: ChannelConfig,
    pub enabled: bool,
}

/// An entry in the delivery log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delivery {
    pub id: DeliveryId,
    pub account: AccountId,
    /// `None` once the channel is deleted.
    pub channel: Option<ChannelId>,
    pub incident: Option<IncidentId>,
    /// The channel's kind when sent, kept after the channel is deleted.
    pub channel_kind: String,
    /// What was sent, such as `down`, `recovered` or `test`.
    pub event: String,
    pub at: Timestamp,
    pub ok: bool,
    /// A short machine-readable reason for a failure, such as `http_500` or
    /// `timeout`. Never a provider's full error text.
    pub error_code: Option<String>,
}

/// A delivery to log.
#[derive(Debug, Clone)]
pub struct NewDelivery {
    pub account: AccountId,
    pub channel: Option<ChannelId>,
    pub incident: Option<IncidentId>,
    pub channel_kind: String,
    pub event: String,
    pub at: Timestamp,
    pub ok: bool,
    pub error_code: Option<String>,
}

/// Longest kind, event or error code, in bytes.
const MAX_CODE_BYTES: usize = 64;

/// Checks a short machine-readable string: a kind, event or error code.
pub(crate) fn check_code(code: &str, what: &'static str) -> Result<(), StorageError> {
    let valid = !code.is_empty()
        && code.len() <= MAX_CODE_BYTES
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'));
    if valid {
        Ok(())
    } else {
        Err(StorageError::Invalid(what))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_stays_out_of_debug() {
        let config = ChannelConfig::new(serde_json::json!({"webhook": "https://hooks/secret"}));
        let channel = Channel {
            id: ChannelId(1),
            account: AccountId(1),
            name: "ops".into(),
            kind: "slack".into(),
            config,
            enabled: true,
            created_at: Timestamp::EPOCH,
            updated_at: Timestamp::EPOCH,
        };
        let debug = format!("{channel:?}");
        assert!(!debug.contains("secret"), "{debug}");
        assert!(debug.contains("ChannelConfig(..)"));
    }

    #[test]
    fn codes() {
        assert!(check_code("http_500", "x").is_ok());
        assert!(check_code("", "x").is_err());
        assert!(check_code("has space", "x").is_err());
        assert!(check_code(&"a".repeat(65), "x").is_err());
    }
}

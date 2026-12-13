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
//! [`Limits::monthly_alert_emails`](uptimefish_core::Limits::monthly_alert_emails).
//!
//! A sender gives each delivery a random [`DeliveryKey`] before logging it.
//! Logging is idempotent on the key, so a write retried after its reply was
//! lost is stored once and the email counts once (see
//! [`record_delivery_with_retries`](crate::record_delivery_with_retries)).

use std::fmt;

use serde_json::Value;
use uptimefish_core::Timestamp;

use crate::error::StorageError;
use crate::id::{AccountId, ChannelId, DeliveryId, IncidentId, OutboxId, SubscriberId};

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
    /// `None` for entries logged before keys existed, or without one.
    pub key: Option<DeliveryKey>,
    /// The alert outbox row the attempt delivers. `None` for entries
    /// logged before the outbox, without one, or once the row is pruned.
    pub outbox: Option<OutboxId>,
    /// The alert-lease epoch the sending engine ran under, if any.
    pub lease_epoch: Option<u64>,
    /// The status page subscriber a notice went to. Kept after the
    /// subscriber is deleted.
    pub subscriber: Option<SubscriberId>,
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
    /// Makes logging idempotent: a second write with the same key stores
    /// nothing and returns the first entry. Pick it with
    /// [`DeliveryKey::random`] before the first write, and reuse it for
    /// every retry of that write. Without a key, every write adds an entry,
    /// so a write must not be retried.
    pub key: Option<DeliveryKey>,
    /// The alert outbox row the attempt delivers, if any. `NotFound` if it
    /// is not in the delivery's account.
    pub outbox: Option<OutboxId>,
    /// The alert-lease epoch the sending engine runs under, if any.
    pub lease_epoch: Option<u64>,
    /// The status page subscriber a notice goes to, if any. Not checked:
    /// the subscriber may be deleted by the time the attempt is logged.
    pub subscriber: Option<SubscriberId>,
}

/// A delivery's idempotency key: 128 random bits, stored as 32 lowercase
/// hex digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DeliveryKey([u8; 16]);

impl DeliveryKey {
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// A fresh random key, or `None` if the system has no randomness to
    /// give. A delivery without a key is still logged, just not retried.
    pub fn random() -> Option<Self> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).ok()?;
        Some(Self(bytes))
    }

    /// Reads the stored form back. `None` unless it is 32 lowercase hex
    /// digits.
    pub(crate) fn parse(text: &str) -> Option<Self> {
        let (pairs, []) = text.as_bytes().as_chunks::<2>() else {
            return None;
        };
        if pairs.len() != 16 {
            return None;
        }
        let mut bytes = [0; 16];
        for (byte, [high, low]) in bytes.iter_mut().zip(pairs) {
            *byte = (hex_digit(*high)? << 4) | hex_digit(*low)?;
        }
        Some(Self(bytes))
    }
}

fn hex_digit(digit: u8) -> Option<u8> {
    match digit {
        b'0'..=b'9' => Some(digit - b'0'),
        b'a'..=b'f' => Some(digit - b'a' + 10),
        _ => None,
    }
}

/// The stored form: 32 lowercase hex digits.
impl fmt::Display for DeliveryKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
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
    fn delivery_keys_round_trip_as_hex() {
        let key = DeliveryKey::from_bytes([
            0x00, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x10, 0x32, 0x54, 0x76, 0x98,
            0xba, 0xff,
        ]);
        let text = key.to_string();
        assert_eq!(text, "000123456789abcdef1032547698baff");
        assert_eq!(DeliveryKey::parse(&text), Some(key));
        assert_eq!(DeliveryKey::parse("000123456789ABCDEF1032547698BAFF"), None);
        assert_eq!(DeliveryKey::parse("0001"), None);
        assert_eq!(DeliveryKey::parse(&format!("{}g", &text[..31])), None);
    }

    #[test]
    fn random_delivery_keys_differ() {
        assert_ne!(DeliveryKey::random(), DeliveryKey::random());
        assert!(DeliveryKey::random().is_some());
    }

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

//! The alert outbox: alerts owed, written with the transition that raises
//! them.
//!
//! Opening or resolving an incident can write an outbox row in the same
//! transaction (see [`Storage::open_incident`](crate::Storage::open_incident)),
//! so an alert is owed exactly when its transition committed. The row
//! records what the alert says and who delivers it: a [`SenderId`], one per
//! server process, and the alert-lease epoch its engine runs under.
//!
//! Delivery is at least once:
//!
//! - The owner checks it still owns the row before every attempt
//!   ([`Storage::fence_outbox`](crate::Storage::fence_outbox)) and marks it
//!   sent once every channel and subscriber has a final outcome
//!   ([`Storage::outbox_sent`](crate::Storage::outbox_sent)).
//! - A new engine, in this process or another, takes over what is still
//!   unsent and under [`OUTBOX_REPLAY_WINDOW`] old
//!   ([`Storage::claim_outbox`](crate::Storage::claim_outbox)), skipping
//!   channels and subscribers the delivery log already shows as delivered
//!   ([`Storage::outbox_progress`](crate::Storage::outbox_progress)). Once
//!   it claims a row, the old owner's next fence fails and it stops.
//! - Rows past the window that nobody sent are marked expired once, so the
//!   lost alert is logged once.

use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

use uptimefish_core::{Failure, MonitorId, Timestamp};

use crate::error::StorageError;
use crate::id::{AccountId, ChannelId, IncidentId, OutboxId, SubscriberId};

/// How long an unsent alert stays worth sending. A claim takes over only
/// rows created within this window, and marks older unsent ones expired.
pub const OUTBOX_REPLAY_WINDOW: Duration = Duration::from_secs(60 * 60);

/// The most rows one [`claim_outbox`](crate::Storage::claim_outbox) call
/// takes. Call it again while it returns this many.
pub const OUTBOX_CLAIM_PAGE: u32 = 1000;

/// Longest sender id, in bytes.
const MAX_SENDER_BYTES: usize = 64;

/// Who delivers an outbox row: one id per server process, such as
/// `a:` and 32 hex digits. Two engines of one process share it, so a new
/// engine never takes over what the process's older one is still sending.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SenderId(String);

impl SenderId {
    /// Checks a stored or configured id: 1 to 64 ASCII letters, digits or
    /// `:`, `_`, `-`, `.`.
    pub fn new(id: impl Into<String>) -> Result<Self, StorageError> {
        let id = id.into();
        let valid = !id.is_empty()
            && id.len() <= MAX_SENDER_BYTES
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-' | b'.'));
        if valid {
            Ok(Self(id))
        } else {
            Err(StorageError::Invalid("the sender id is not valid"))
        }
    }

    /// A fresh id: `prefix`, a colon and 128 random bits as 32 lowercase
    /// hex digits. `None` if the system has no randomness to give, or the
    /// prefix would make the id invalid.
    pub fn random(prefix: &str) -> Option<Self> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).ok()?;
        let mut id = format!("{prefix}:");
        for byte in bytes {
            id.push_str(&format!("{byte:02x}"));
        }
        Self::new(id).ok()
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SenderId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// What an outbox row announces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutboxEvent {
    Down { cause: Failure },
    Recovered { resolved_at: Timestamp },
}

impl OutboxEvent {
    /// As stored, and as the delivery log's `event`.
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Down { .. } => "down",
            Self::Recovered { .. } => "recovered",
        }
    }
}

/// An outbox row to write with an incident transition. What the alert
/// announces (its event, cause and times) comes from the transition; this
/// holds the rest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewOutbox {
    /// The monitor's name when the alert is raised.
    pub monitor_name: String,
    /// What the monitor checks, without query strings or fragments.
    pub monitor_target: String,
    /// When the outage began, as the engine saw it. A recovery that finds
    /// no open incident to resolve gives this as the row's start; otherwise
    /// the incident's own start is used.
    pub down_since: Timestamp,
    pub created_at: Timestamp,
    /// The alert-lease epoch the raising engine runs under, `None` without
    /// one. It also becomes the row's owner epoch.
    pub raised_epoch: Option<u64>,
    /// The raising engine's process, which delivers the row.
    pub owner: SenderId,
}

/// An outbox row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxEntry {
    pub id: OutboxId,
    pub account: AccountId,
    pub monitor: MonitorId,
    /// `None` for a recovery that found no open incident, or once the
    /// incident is deleted.
    pub incident: Option<IncidentId>,
    pub event: OutboxEvent,
    pub monitor_name: String,
    pub monitor_target: String,
    pub started_at: Timestamp,
    pub created_at: Timestamp,
    pub raised_epoch: Option<u64>,
    pub owner: SenderId,
    pub owner_epoch: Option<u64>,
    pub claimed_at: Timestamp,
    /// How many owners it has had, the first included.
    pub claims: u32,
    pub sent_at: Option<Timestamp>,
    pub expired_at: Option<Timestamp>,
}

/// An unsent row a claim found past the replay window and marked expired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpiredAlert {
    pub id: OutboxId,
    pub monitor: MonitorId,
    /// `down` or `recovered`.
    pub event: &'static str,
    pub created_at: Timestamp,
}

/// What one [`claim_outbox`](crate::Storage::claim_outbox) call did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutboxClaim {
    /// The rows now owned by the caller, by id.
    pub claimed: Vec<OutboxEntry>,
    /// Rows other processes left unsent past the window, marked expired by
    /// this call, by id. Each is reported once, to one caller.
    pub expired: Vec<ExpiredAlert>,
}

/// Who already got an outbox row's alert, from the delivery log's
/// successful entries for it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutboxProgress {
    pub channels: BTreeSet<ChannelId>,
    pub subscribers: BTreeSet<SubscriberId>,
}

/// What [`prune_outbox`](crate::Storage::prune_outbox) deleted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct OutboxPruned {
    pub deleted: u64,
    /// Of those, rows that were never marked sent.
    pub unsent: u64,
}

/// An epoch as stored. Epochs are far below `i64::MAX`; a larger one is
/// refused rather than wrapped.
pub(crate) fn sql_epoch(epoch: Option<u64>) -> Result<Option<i64>, StorageError> {
    epoch
        .map(|epoch| {
            i64::try_from(epoch).map_err(|_| StorageError::Invalid("the epoch is too large"))
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sender_ids() {
        let id = SenderId::random("a").unwrap();
        assert!(id.as_str().starts_with("a:"));
        assert_eq!(id.as_str().len(), 34);
        assert_ne!(SenderId::random("a"), Some(id.clone()));
        assert_eq!(SenderId::new(id.to_string()).unwrap(), id);
        assert!(SenderId::new("").is_err());
        assert!(SenderId::new("a b").is_err());
        assert!(SenderId::new("a".repeat(65)).is_err());
        assert!(SenderId::random("bad prefix").is_none());
    }

    #[test]
    fn epochs_are_checked() {
        assert_eq!(sql_epoch(None).unwrap(), None);
        assert_eq!(
            sql_epoch(Some(1_800_000_000_000_000)).unwrap(),
            Some(1_800_000_000_000_000)
        );
        assert!(sql_epoch(Some(u64::MAX)).is_err());
    }

    #[test]
    fn event_names() {
        let down = OutboxEvent::Down {
            cause: Failure::Timeout,
        };
        assert_eq!(down.name(), "down");
        let recovered = OutboxEvent::Recovered {
            resolved_at: Timestamp::EPOCH,
        };
        assert_eq!(recovered.name(), "recovered");
    }
}

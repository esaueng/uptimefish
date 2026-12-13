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
//! - Every holder of a row has a [`ClaimToken`] of its own: the engine
//!   that raised it, then each claim that took it over. The holder checks
//!   its token is still the row's before every attempt
//!   ([`Storage::fence_outbox`](crate::Storage::fence_outbox)) and marks it
//!   sent once every channel and subscriber has a final outcome
//!   ([`Storage::outbox_sent`](crate::Storage::outbox_sent)).
//! - A new engine, in this process or another, takes over what is still
//!   unsent and under [`OUTBOX_REPLAY_WINDOW`] old
//!   ([`Storage::claim_outbox`](crate::Storage::claim_outbox)), skipping
//!   channels and subscribers the delivery log already shows as delivered
//!   ([`Storage::outbox_progress`](crate::Storage::outbox_progress)). Once
//!   it claims a row, the old holder's next fence fails and it stops, even
//!   when the row comes back to the old holder's process under a later
//!   claim.
//! - Rows past the window that nobody sent are marked expired once, so the
//!   lost alert is logged once. An expired row is never marked sent: its
//!   holder's next fence fails.
//! - A down alert whose incident is already resolved, and whose recovery
//!   was sent or is held by the claiming process, is not taken over but
//!   marked superseded (and so sent): its recovery has gone, or is going,
//!   out ahead of it, and a down after its own recovery would tell
//!   subscribers the monitor is down when it is up. A recovery is never
//!   superseded: incidents are never reopened, so a resolved incident's
//!   recovery always stays true.
//! - Claims of idle rows compare times by the database's clock: a row's
//!   claim time is set by it, so servers whose clocks disagree still agree
//!   on how long a row has gone untouched. A holder about to wait longer
//!   than usual, as for a destination's `Retry-After`, says until when
//!   ([`Storage::outbox_busy`](crate::Storage::outbox_busy)), and the row
//!   counts as touched until then.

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
/// usually takes. Call it again while [`OutboxClaim::more_pending`] is set.
pub const OUTBOX_CLAIM_PAGE: u32 = 1000;

/// Longest sender id or claim token, in bytes.
const MAX_ID_BYTES: usize = 64;

/// Whether `id` is 1 to 64 ASCII letters, digits or `:`, `_`, `-`, `.`.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'-' | b'.'))
}

/// `prefix`, a colon and 128 random bits as 32 lowercase hex digits.
fn random_id(prefix: &str) -> Option<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).ok()?;
    let mut id = format!("{prefix}:");
    for byte in bytes {
        id.push_str(&format!("{byte:02x}"));
    }
    Some(id)
}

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
        if valid_id(&id) {
            Ok(Self(id))
        } else {
            Err(StorageError::Invalid("the sender id is not valid"))
        }
    }

    /// A fresh id: `prefix`, a colon and 128 random bits as 32 lowercase
    /// hex digits. `None` if the system has no randomness to give, or the
    /// prefix would make the id invalid.
    pub fn random(prefix: &str) -> Option<Self> {
        Self::new(random_id(prefix)?).ok()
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

/// One hold on outbox rows: the raising engine's on the rows it writes, or
/// one [`claim_outbox`](crate::Storage::claim_outbox) call's on the rows it
/// takes. The fence and [`outbox_sent`](crate::Storage::outbox_sent) pass
/// only for the row's current token, so a job from an earlier hold stops
/// once the row is claimed again, even by the same process.
///
/// Make a fresh one with [`random`](Self::random) for each engine and for
/// each claim, and reuse a claim's token only to retry that same claim,
/// from the same process under the same epoch: any other use is refused.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ClaimToken(String);

impl ClaimToken {
    /// Checks a stored token: 1 to 64 ASCII letters, digits or `:`, `_`,
    /// `-`, `.`.
    pub fn new(token: impl Into<String>) -> Result<Self, StorageError> {
        let token = token.into();
        if valid_id(&token) {
            Ok(Self(token))
        } else {
            Err(StorageError::Invalid("the claim token is not valid"))
        }
    }

    /// A fresh token: `c:` and 128 random bits as 32 lowercase hex digits.
    /// `None` if the system has no randomness to give.
    pub fn random() -> Option<Self> {
        Self::new(random_id("c")?).ok()
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ClaimToken {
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
    /// When the outage began, as the engine saw it. Each row starts when
    /// its incident did, so storage does not read this.
    pub down_since: Timestamp,
    pub created_at: Timestamp,
    /// The alert-lease epoch the raising engine runs under, `None` without
    /// one. It also becomes the row's owner epoch.
    pub raised_epoch: Option<u64>,
    /// The raising engine's process, which delivers the row.
    pub owner: SenderId,
    /// The raising engine's own token, which its fence and
    /// [`outbox_sent`](crate::Storage::outbox_sent) calls give. Never one
    /// given to [`claim_outbox`](crate::Storage::claim_outbox).
    pub claim: ClaimToken,
}

/// An outbox row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutboxEntry {
    pub id: OutboxId,
    pub account: AccountId,
    pub monitor: MonitorId,
    /// `None` once the incident is deleted.
    pub incident: Option<IncidentId>,
    pub event: OutboxEvent,
    pub monitor_name: String,
    pub monitor_target: String,
    pub started_at: Timestamp,
    pub created_at: Timestamp,
    pub raised_epoch: Option<u64>,
    pub owner: SenderId,
    pub owner_epoch: Option<u64>,
    /// The current hold's token: the raising engine's, the last claim's,
    /// or, once expired, the expiring claim's.
    pub claim: ClaimToken,
    pub claimed_at: Timestamp,
    /// How many owners it has had, the first included.
    pub claims: u32,
    /// When it was handled: every channel and subscriber had a final
    /// outcome, or it was superseded.
    pub sent_at: Option<Timestamp>,
    pub expired_at: Option<Timestamp>,
    /// Until when its holder said it waits before the next attempt, by the
    /// database's clock.
    pub busy_until: Option<Timestamp>,
    /// When a claim found its incident already recovered and the recovery
    /// sent, so it was marked handled without being sent.
    pub superseded_at: Option<Timestamp>,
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

/// A down alert a claim found superseded by its incident's recovery, and
/// marked handled rather than taking it over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SupersededAlert {
    pub id: OutboxId,
    pub monitor: MonitorId,
    pub incident: IncidentId,
    pub created_at: Timestamp,
}

/// What one [`claim_outbox`](crate::Storage::claim_outbox) call did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OutboxClaim {
    /// The rows now held by the caller under the claim's token, by id.
    pub claimed: Vec<OutboxEntry>,
    /// Rows other processes left unsent past the window, marked expired by
    /// this claim, by id. Each is reported to one claim only, and again to
    /// that claim's retries.
    pub expired: Vec<ExpiredAlert>,
    /// Down alerts other processes left unsent whose incident is resolved
    /// and whose recovery was sent or is held by the caller's process,
    /// marked superseded by this claim instead of taken over, by id. The
    /// claim would have taken them otherwise. Reported as `expired` is.
    pub superseded: Vec<SupersededAlert>,
    /// Whether rows this claim did not take are still there for the caller
    /// to take or expire: unsent rows of other processes that the claim
    /// rules allow it. They were past the page, or, on Postgres, held by
    /// another transaction (such as their owner's fence) and skipped rather
    /// than waited for. Read after the claim, without locks.
    ///
    /// While it is set, the caller must keep claiming, with a new token each
    /// time, on an interval: a row skipped while held is not taken until a
    /// later claim finds it free. A concurrent claim that takes the rows
    /// first can make it set needlessly; the next claim then finds none.
    pub more_pending: bool,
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
    fn claim_tokens() {
        let token = ClaimToken::random().unwrap();
        assert!(token.as_str().starts_with("c:"));
        assert_eq!(token.as_str().len(), 34);
        assert_ne!(ClaimToken::random(), Some(token.clone()));
        assert_eq!(ClaimToken::new(token.to_string()).unwrap(), token);
        assert!(ClaimToken::new("").is_err());
        assert!(ClaimToken::new("c 1").is_err());
        assert!(ClaimToken::new("c".repeat(65)).is_err());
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

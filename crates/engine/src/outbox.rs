//! Alerts sent from the alert outbox.
//!
//! An engine writes each alert it raises to the outbox in the transaction
//! that opens or resolves the incident (see [`Raiser`]), so an alert is
//! owed exactly when its transition committed. It then sends the alert
//! from that row, under the row's hold ([`OutboxHold`]): before each
//! delivery attempt it checks it still holds the row, and once every
//! channel and subscriber has a final outcome it marks the row sent
//! ([`Pending`]). A row left unsent, because the engine stopped first or
//! could not look up where to send it, stays in the outbox, where an
//! engine of another process takes it over (see [`crate::takeover`]).
//!
//! A row this engine raised but never learned the id of, because the
//! database's reply to the transition's commit was lost, is found again by
//! its monitor's task (see [`Unconfirmed`]): no claim takes it, as claims
//! leave a process's own rows alone.

use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::OnceCell;
use uptimefish_core::Timestamp;
use uptimefish_storage::{
    ClaimToken, MonitorRecord, NewOutbox, OutboxEntry, OutboxId, OutboxProgress, SenderId,
};

use crate::alert::target;
use crate::config::EngineConfig;

/// Who an engine's alerts are written to the outbox as: its process, the
/// lease epoch it runs under, and a token of its own for the rows it
/// raises. One per engine, so a later engine of the same process, under a
/// new epoch, never passes the fence of an earlier one's rows.
#[derive(Debug, Clone)]
pub(crate) struct Raiser {
    owner: SenderId,
    epoch: Option<u64>,
    token: ClaimToken,
}

impl Raiser {
    /// The raiser for a new engine, with a fresh token. `None` without a
    /// sender or without randomness for the token: the engine then sends
    /// its alerts from memory, as before the outbox.
    pub fn new(config: &EngineConfig) -> Option<Self> {
        let raiser = Self {
            owner: config.sender.clone()?,
            epoch: config.lease_epoch,
            token: ClaimToken::random()?,
        };
        Some(raiser)
    }

    /// The outbox row to write with a transition of `record` whose outage
    /// began at `down_since`, raised at `now`.
    pub fn draft(
        &self,
        record: &MonitorRecord,
        down_since: Timestamp,
        now: Timestamp,
    ) -> NewOutbox {
        NewOutbox {
            monitor_name: record.monitor.name.clone(),
            monitor_target: target(&record.monitor.check),
            down_since,
            created_at: now,
            raised_epoch: self.epoch,
            owner: self.owner.clone(),
            claim: self.token.clone(),
        }
    }

    /// The hold on row `id`, written with one of this raiser's drafts.
    pub fn hold(&self, id: OutboxId) -> OutboxHold {
        OutboxHold {
            id,
            owner: self.owner.clone(),
            token: self.token.clone(),
            replayed: false,
        }
    }

    /// The process the rows are raised for.
    pub fn owner(&self) -> &SenderId {
        &self.owner
    }

    /// The lease epoch the engine runs under.
    pub fn epoch(&self) -> Option<u64> {
        self.epoch
    }

    /// Whether this raiser still holds `entry`, unsent and unexpired: it
    /// wrote the row, and no claim has taken it since.
    pub fn holds(&self, entry: &OutboxEntry) -> bool {
        entry.owner == self.owner
            && entry.claim == self.token
            && entry.sent_at.is_none()
            && entry.expired_at.is_none()
    }
}

/// The outbox row an alert is sent from, and the hold it is sent under:
/// the raising engine's, or a claim's that took the row over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct OutboxHold {
    pub id: OutboxId,
    pub owner: SenderId,
    pub token: ClaimToken,
    /// Whether the row was taken over from another holder, which may have
    /// sent it to some channels and subscribers already: those the delivery
    /// log shows as delivered are skipped.
    pub replayed: bool,
}

/// A transition whose write failed with its outbox draft, so it may have
/// committed with a row whose id this engine never learned. Its monitor's
/// task looks the row up before it applies its next result, takes on the
/// state saved with it if it committed, and sends it if this engine still
/// holds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Unconfirmed {
    /// `down` or `recovered`.
    pub event: &'static str,
    /// The draft's `created_at`, which the row would carry.
    pub created_at: Timestamp,
}

impl Unconfirmed {
    /// Whether `entry` is the row this write would have committed.
    pub fn matches(&self, entry: &OutboxEntry) -> bool {
        entry.created_at == self.created_at && entry.event.name() == self.event
    }
}

/// The parts of one row's alert still without a final outcome: the
/// channels' fan-out, each channel it queues, and the subscriber notices.
/// The part that finishes last marks the row sent.
///
/// A part that never finishes, because the shutdown grace dropped its job,
/// its lane was full, the channels could not be looked up, or another
/// holder took the row over, leaves the row unsent.
#[derive(Debug)]
pub(crate) struct Pending {
    pub hold: OutboxHold,
    parts: AtomicUsize,
    /// For a replayed row, who already got it, read once for the channels
    /// and the notices both.
    pub progress: OnceCell<OutboxProgress>,
}

impl Pending {
    /// `parts` parts to go.
    pub fn new(hold: OutboxHold, parts: usize) -> Self {
        Self {
            hold,
            parts: AtomicUsize::new(parts),
            progress: OnceCell::new(),
        }
    }

    /// Adds `parts` more. Call it before finishing the part that adds them,
    /// so the count never reaches zero early.
    pub fn add(&self, parts: usize) {
        self.parts.fetch_add(parts, Ordering::AcqRel);
    }

    /// Finishes one part: `true` if it was the last.
    pub fn finish(&self) -> bool {
        self.parts.fetch_sub(1, Ordering::AcqRel) == 1
    }
}

#[cfg(test)]
mod tests {
    use uptimefish_core::LocationId;

    use super::*;

    #[test]
    fn each_raiser_has_a_token_of_its_own_and_the_config_s_sender() {
        let mut config = EngineConfig::new(LocationId(1));
        config.lease_epoch = Some(7);
        let (one, two) = (Raiser::new(&config).unwrap(), Raiser::new(&config).unwrap());
        assert_ne!(one.token, two.token);
        assert_eq!(&one.owner, config.sender.as_ref().unwrap());
        assert_eq!(one.epoch, Some(7));
        let hold = one.hold(OutboxId(3));
        assert_eq!(
            (hold.id, &hold.owner, &hold.token),
            (OutboxId(3), &one.owner, &one.token)
        );

        config.sender = None;
        assert!(Raiser::new(&config).is_none());
    }

    #[test]
    fn the_last_part_to_finish_is_the_last() {
        let hold = OutboxHold {
            id: OutboxId(1),
            owner: SenderId::new("n:1").unwrap(),
            token: ClaimToken::new("c:1").unwrap(),
            replayed: false,
        };
        let pending = Pending::new(hold, 2);
        assert!(!pending.finish());
        pending.add(2);
        assert!(!pending.finish());
        assert!(!pending.finish());
        assert!(pending.finish());
    }
}

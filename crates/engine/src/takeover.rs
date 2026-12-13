//! Taking over the alerts other processes left unsent.
//!
//! As it starts, after loading its monitors and before scheduling any of
//! them, an engine claims the outbox rows that other server processes left
//! unsent and that are still within
//! [`OUTBOX_REPLAY_WINDOW`](uptimefish_storage::OUTBOX_REPLAY_WINDOW)
//! ([`Store::claim_outbox`]), and hands each to the alert sender as if it
//! had raised it, in row order. So a replayed alert enters its monitor's
//! lane before any alert a check of this engine raises, and a "down" still
//! reaches each channel before its "recovered". The rules of who may take
//! a row are storage's: never a row this process owns (an older engine of
//! the process may still be sending it), never one whose owner runs under
//! a higher lease epoch, and either may lack an epoch. The holder a row is
//! taken from stops at its next fence check.
//!
//! - **Retries.** A claim that fails is tried again
//!   [`CLAIM_RETRIES`] times, [`CLAIM_RETRY_DELAY`] apart, with the same
//!   token: the failure may have hidden a claim that committed, and only
//!   its token finds those rows again, as no later claim of this process
//!   takes them. If it still fails, the engine starts anyway and keeps
//!   trying, with the same token, every [`BACKGROUND_CLAIM`]. Alerts it
//!   takes over then may go out after newer ones, so their order is
//!   best-effort, and the log says so.
//! - **More pending.** A claim takes at most
//!   [`OUTBOX_CLAIM_PAGE`](uptimefish_storage::OUTBOX_CLAIM_PAGE) rows, and
//!   on Postgres skips rows another transaction holds. While it reports
//!   more, the engine claims again with a new token: at once while the
//!   pages come back full, still before scheduling, and otherwise every
//!   [`MORE_PENDING_CLAIM`] from the background.
//! - **Expired rows.** Rows past the window that a claim marks expired are
//!   never sent. Each is logged once, and counted in
//!   [`EngineStats::alerts_expired_unsent`](crate::EngineStats::alerts_expired_unsent).
//!
//! An engine without an outbox sender claims nothing.

use std::sync::Arc;
use std::time::Duration;

use tokio_util::sync::CancellationToken;
use uptimefish_storage::{
    ACQUIRE_TIMEOUT, ClaimToken, ConflictKind, OUTBOX_CLAIM_PAGE, OutboxClaim, SenderId,
    StorageError,
};

use crate::alert::Alert;
use crate::engine::Shared;
use crate::handle::Counters;
use crate::outbox::OutboxHold;

/// How many times a failed claim at startup is tried again before the
/// engine starts without it.
pub(crate) const CLAIM_RETRIES: u32 = 3;
/// The wait between those tries.
pub(crate) const CLAIM_RETRY_DELAY: Duration = Duration::from_secs(1);
/// How often a claim that kept failing at startup is tried again once the
/// engine runs.
pub(crate) const BACKGROUND_CLAIM: Duration = Duration::from_secs(30);
/// How soon to claim again when a claim reports rows it skipped, rather
/// than a full page.
pub(crate) const MORE_PENDING_CLAIM: Duration = Duration::from_secs(5);
/// The longest one claim may take: the storage pool's wait for a
/// connection, and 10 s more for the transaction. One that takes longer
/// counts as failed, and is tried again with its token.
pub(crate) const CLAIM_TIMEOUT: Duration = ACQUIRE_TIMEOUT.saturating_add(Duration::from_secs(10));

/// Claims an engine's share of the unsent outbox rows.
pub(crate) struct Claimer {
    shared: Arc<Shared>,
    owner: SenderId,
    epoch: Option<u64>,
    /// The token of the claim whose outcome is not known yet: it is kept
    /// across failed tries, and replaced once a try succeeds.
    token: Option<ClaimToken>,
}

/// What one try at a claim came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tried {
    /// It committed; `more` if rows may be left, `full` if it took a whole
    /// page.
    Claimed { more: bool, full: bool },
    /// It failed, and may have committed: try again with the same token.
    Failed,
    /// It cannot be made: no randomness for a token.
    Impossible,
}

/// What the claim at startup leaves for the background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Next {
    /// Nothing: every row due was claimed.
    Done,
    /// Claim again after this long.
    After(Duration),
}

impl Claimer {
    /// The claimer for the engine, `None` if it writes no outbox.
    pub fn new(shared: &Arc<Shared>) -> Option<Self> {
        let raiser = shared.raiser.as_ref()?;
        Some(Self {
            owner: raiser.owner().clone(),
            epoch: raiser.epoch(),
            shared: shared.clone(),
            token: None,
        })
    }

    /// The claim at startup: claims until no page comes back full, trying
    /// a failed claim [`CLAIM_RETRIES`] more times. Stops early, between
    /// tries, once `stop` or `hand_over` is cancelled; a try under way
    /// always finishes, so the rows a claim took are never dropped unsent.
    pub async fn at_startup(
        &mut self,
        stop: &CancellationToken,
        hand_over: &CancellationToken,
    ) -> Next {
        let mut failed = 0;
        loop {
            match self.try_claim().await {
                Tried::Claimed { more: false, .. } | Tried::Impossible => return Next::Done,
                Tried::Claimed { full: true, .. } => failed = 0,
                Tried::Claimed { .. } => {
                    tracing::info!(
                        "unsent alerts are still held elsewhere; claiming them from the background, \
                         so they may go out after newer alerts"
                    );
                    return Next::After(MORE_PENDING_CLAIM);
                }
                Tried::Failed if failed < CLAIM_RETRIES => {
                    failed += 1;
                    tokio::select! {
                        biased;
                        () = stop.cancelled() => return Next::Done,
                        () = hand_over.cancelled() => return Next::Done,
                        () = tokio::time::sleep(CLAIM_RETRY_DELAY) => {}
                    }
                }
                Tried::Failed => {
                    tracing::warn!(
                        tries = failed + 1,
                        every = ?BACKGROUND_CLAIM,
                        "could not take over the alerts other engines left unsent; starting anyway \
                         and trying again from the background, so those alerts may go out after \
                         newer ones"
                    );
                    return Next::After(BACKGROUND_CLAIM);
                }
            }
            if stop.is_cancelled() || hand_over.is_cancelled() {
                return Next::Done;
            }
        }
    }

    /// Claims from the background, first after `wait`, until a claim
    /// leaves nothing pending or `stop` is cancelled. A claim under way
    /// when `stop` is cancelled finishes, and what it takes is sent.
    pub async fn run(mut self, mut wait: Duration, stop: CancellationToken) {
        loop {
            tokio::select! {
                biased;
                () = stop.cancelled() => return,
                () = tokio::time::sleep(wait) => {}
            }
            wait = match self.try_claim().await {
                Tried::Claimed { more: false, .. } | Tried::Impossible => return,
                Tried::Claimed { full: true, .. } => Duration::ZERO,
                Tried::Claimed { .. } => MORE_PENDING_CLAIM,
                Tried::Failed => BACKGROUND_CLAIM,
            };
        }
    }

    /// One try at a claim, with the token of the claim under way or a new
    /// one. The rows it takes are sent, and the rows it expires logged and
    /// counted.
    async fn try_claim(&mut self) -> Tried {
        let token = match &self.token {
            Some(token) => token.clone(),
            None => match ClaimToken::random() {
                Some(token) => self.token.insert(token).clone(),
                None => {
                    tracing::error!(
                        "no randomness for an outbox claim token; not taking over unsent alerts"
                    );
                    return Tried::Impossible;
                }
            },
        };
        let now = self.shared.clock.now();
        let claimed = tokio::time::timeout(
            CLAIM_TIMEOUT,
            self.shared
                .store
                .claim_outbox(&self.owner, self.epoch, &token, now, OUTBOX_CLAIM_PAGE),
        )
        .await;
        let error = match claimed {
            Ok(Ok(claim)) => {
                self.token = None;
                let full = claim.claimed.len() >= OUTBOX_CLAIM_PAGE as usize;
                let more = claim.more_pending;
                self.take(claim, &token);
                return Tried::Claimed { more, full };
            }
            Ok(Err(StorageError::Conflict(ConflictKind::ClaimToken))) => {
                // Only a token reused in a way storage refuses; it never
                // will take this one, so the next try gets a new one.
                tracing::error!(
                    "storage refused the outbox claim token; trying again with a new one"
                );
                self.token = None;
                return Tried::Failed;
            }
            Ok(Err(error)) => error.to_string(),
            Err(_) => "timed out".to_owned(),
        };
        tracing::warn!(%error, "could not claim unsent alerts; will try again with the same claim");
        Tried::Failed
    }

    /// Sends the rows `claim` took, under its `token`, and logs and counts
    /// those it expired.
    fn take(&self, claim: OutboxClaim, token: &ClaimToken) {
        let shared = &self.shared;
        if !claim.expired.is_empty() {
            Counters::add(
                &shared.counters.alerts_expired_unsent,
                claim.expired.len() as u64,
            );
        }
        for expired in &claim.expired {
            tracing::error!(
                outbox = %expired.id,
                monitor = %expired.monitor,
                event = expired.event,
                created_at = %expired.created_at,
                "an alert was never sent and is past the replay window; it will not be sent"
            );
        }
        if !claim.claimed.is_empty() {
            tracing::info!(
                alerts = claim.claimed.len(),
                "taking over alerts other engines left unsent"
            );
        }
        for entry in claim.claimed {
            let hold = OutboxHold {
                id: entry.id,
                owner: self.owner.clone(),
                token: token.clone(),
                replayed: true,
            };
            tracing::info!(
                outbox = %entry.id,
                monitor = %entry.monitor,
                event = entry.event.name(),
                from = %entry.owner,
                "sending an alert taken over"
            );
            shared.alerts.dispatch(Alert::from_outbox(&entry, hold));
        }
    }
}

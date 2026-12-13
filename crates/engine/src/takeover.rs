//! Taking over the alerts other processes left unsent.
//!
//! As it starts, after loading its monitors and before scheduling any of
//! them, an engine claims the outbox rows that other server processes left
//! unsent and that are still within
//! [`OUTBOX_REPLAY_WINDOW`](uptimefish_storage::OUTBOX_REPLAY_WINDOW)
//! ([`Store::claim_outbox`](crate::store::Store::claim_outbox)), and hands
//! each to the alert sender as if it had raised it, in row order. So a
//! replayed alert enters its monitor's lane before any alert a check of
//! this engine raises, and a "down" still reaches each channel before its
//! "recovered". The rules of who may take a row are storage's: never a row
//! this process owns (an older engine of the process may still be sending
//! it), never one whose owner runs under a higher lease epoch, and either
//! may lack an epoch. The holder a row is taken from stops at its next
//! fence check.
//!
//! - **Retries.** A claim that fails is tried again
//!   [`CLAIM_RETRIES`] times, [`CLAIM_RETRY_DELAY`] apart, with the same
//!   token: the failure may have hidden a claim that committed, and only
//!   its token finds those rows again, as no later claim of this process
//!   takes them. If it still fails, the engine starts anyway and keeps
//!   trying, with the same token, every [`BACKGROUND_CLAIM`]. Alerts it
//!   takes over then may go out after newer ones, so their order is
//!   best-effort, and the log says so.
//! - **Claims of earlier engines.** A claim whose outcome is not known
//!   outlives its engine: it stays in its process's book of unresolved
//!   claims (see [`book`]) until a try returns, and every claim of any
//!   engine of the process first retries those, each with its own token
//!   and the epoch it was made under, the one retry storage replays. So a
//!   claim that committed while its engine was handing over, or whose
//!   engine stopped before it retried, is still sent, by the next engine
//!   of the same process, whose own claims skip those rows. One try at a
//!   time, under the book's lock, so a claim's rows are sent by one engine
//!   only: the engine that made it never learned of them. One that storage
//!   refuses for good, as one under an epoch it cannot store, never
//!   committed, and is dropped and logged; one that fails again stays for
//!   the next try. Neither keeps the engine from claiming for itself.
//! - **More pending.** A claim takes at most
//!   [`OUTBOX_CLAIM_PAGE`](uptimefish_storage::OUTBOX_CLAIM_PAGE) rows, and
//!   on Postgres skips rows another transaction holds. While it reports
//!   more, the engine claims again with a new token: at once while the
//!   pages come back full, still before scheduling, and otherwise every
//!   [`MORE_PENDING_CLAIM`] from the background.
//! - **Periodic claims.** Once nothing more is pending, the engine claims
//!   again every [`PERIODIC_CLAIM`] for as long as it runs, with a new
//!   token each time, so a row that commits after its claims at startup,
//!   such as one whose owner's last check was still in flight as its lease
//!   lapsed, is still taken over. These take only rows that no holder has
//!   touched for [`IDLE_CLAIM`], so a holder still sending, such as a peer
//!   engine sending its own alerts beside this one without a lease, is not
//!   robbed of a row it is working on. Storage times that by its own
//!   clock, so servers whose clocks disagree agree on it, and a holder
//!   that waits out a destination's long `Retry-After` notes the wait on
//!   the row first (see [`crate::alert`]), which counts as a touch until
//!   it ends.
//! - **Superseded downs.** A "down" whose incident is resolved and whose
//!   "recovered" was sent, or is this process's to send, is never taken
//!   over: storage marks it superseded, and the engine logs it. Sent now,
//!   it would follow its own recovery out, as when another process commits
//!   a down after this engine's claims at startup and this engine adopts
//!   the incident and recovers it before a periodic claim finds the down.
//!   No recovery is superseded, as incidents are never reopened.
//! - **Expired rows.** Rows past the window that a claim marks expired are
//!   never sent. Each is logged once, and counted in
//!   [`EngineStats::alerts_expired_unsent`](crate::EngineStats::alerts_expired_unsent).
//!
//! An engine without an outbox sender claims nothing.

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, PoisonError};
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
/// How often a claim that kept failing is tried again once the engine
/// runs.
pub(crate) const BACKGROUND_CLAIM: Duration = Duration::from_secs(30);
/// How soon to claim again when a claim reports rows it skipped, rather
/// than a full page.
pub(crate) const MORE_PENDING_CLAIM: Duration = Duration::from_secs(5);
/// How often an engine claims once nothing more is pending.
pub(crate) const PERIODIC_CLAIM: Duration = Duration::from_secs(60);
/// How long a row must have gone untouched for a periodic claim to take
/// it, by the database's clock. Its holder touches it as it writes it, and
/// with a fence check before every delivery attempt, so a holder still
/// sending touches it more often than this: under the default retry
/// policy the longest wait between two attempts is 80 s, and an attempt is
/// cut off at the 30 s notification timeout. A longer wait, as a
/// destination's `Retry-After` can ask for, is noted on the row first, and
/// the row counts as touched until it ends (see
/// [`BUSY_FROM`](crate::alert::BUSY_FROM)). A row stranded by its holder
/// waits this long after its last touch, and up to [`PERIODIC_CLAIM`]
/// more, well inside the hour of the replay window unless its holder
/// waited out most of that hour.
pub(crate) const IDLE_CLAIM: Duration = Duration::from_secs(300);
/// The longest one claim may take: the storage pool's wait for a
/// connection, and 10 s more for the transaction. One that takes longer
/// counts as failed, and is tried again with its token.
pub(crate) const CLAIM_TIMEOUT: Duration = ACQUIRE_TIMEOUT.saturating_add(Duration::from_secs(10));

/// A claim whose outcome is not known yet: it was never tried, or its last
/// try failed or was cut short, and it may have committed.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Unresolved {
    token: ClaimToken,
    /// The epoch it was made under, which its retries must give.
    epoch: Option<u64>,
    /// Whether it takes only idle rows, and how idle.
    idle: Option<Duration>,
}

/// One process's unresolved claims, oldest first. Its lock is held for the
/// whole of each try at a claim, so a claim's outcome is learned by one
/// engine only.
type Book = Arc<tokio::sync::Mutex<Vec<Unresolved>>>;

/// The book of `owner`'s unresolved claims, which every engine of the
/// process shares, however many it builds and drops, as the sender id is
/// made once per process. A process makes one id, so this keeps one book;
/// tests that build many keep one each.
fn book(owner: &SenderId) -> Book {
    static BOOKS: LazyLock<std::sync::Mutex<HashMap<SenderId, Book>>> =
        LazyLock::new(Default::default);
    BOOKS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(owner.clone())
        .or_default()
        .clone()
}

/// Claims an engine's share of the unsent outbox rows.
pub(crate) struct Claimer {
    shared: Arc<Shared>,
    owner: SenderId,
    epoch: Option<u64>,
    book: Book,
    /// The token of this claimer's own claim in the book, if it is still
    /// there: a try that resolves it is that claim's outcome.
    own: Option<ClaimToken>,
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

/// Why a try at one claim did not return its rows.
enum Unanswered {
    /// Storage refused it, and always will: its token is another's, or its
    /// input is invalid, such as an epoch storage cannot hold. It never
    /// committed, so there is nothing to find again.
    Refused(String),
    /// It failed or timed out, and may have committed.
    Failed(String),
}

/// What the claims at startup leave for the background.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Next {
    /// How long to wait before the next claim.
    pub wait: Duration,
    /// Whether the claims at startup are still unfinished, so the next
    /// claim takes every row due, not only idle ones.
    pub sweeping: bool,
}

impl Next {
    /// Claims only every [`PERIODIC_CLAIM`] from now on.
    const PERIODIC: Self = Self {
        wait: PERIODIC_CLAIM,
        sweeping: false,
    };
}

impl Claimer {
    /// The claimer for the engine, `None` if it writes no outbox.
    pub fn new(shared: &Arc<Shared>) -> Option<Self> {
        let raiser = shared.raiser.as_ref()?;
        Some(Self {
            owner: raiser.owner().clone(),
            epoch: raiser.epoch(),
            book: book(raiser.owner()),
            shared: shared.clone(),
            own: None,
        })
    }

    /// The claims at startup: claims until no page comes back full, trying
    /// a failed claim [`CLAIM_RETRIES`] more times. Stops early, between
    /// tries, once `stop` or `hand_over` is cancelled, and then returns
    /// `None`; a try under way always finishes, so the rows a claim took
    /// are never dropped unsent, and a claim left unresolved stays in the
    /// process's book for its next engine.
    pub async fn at_startup(
        &mut self,
        stop: &CancellationToken,
        hand_over: &CancellationToken,
    ) -> Option<Next> {
        let mut failed = 0;
        loop {
            match self.try_claim(None).await {
                Tried::Claimed { more: false, .. } | Tried::Impossible => {
                    return Some(Next::PERIODIC);
                }
                Tried::Claimed { full: true, .. } => failed = 0,
                Tried::Claimed { .. } => {
                    tracing::info!(
                        "unsent alerts are still held elsewhere; claiming them from the background, \
                         so they may go out after newer alerts"
                    );
                    return Some(Next {
                        wait: MORE_PENDING_CLAIM,
                        sweeping: true,
                    });
                }
                Tried::Failed if failed < CLAIM_RETRIES => {
                    failed += 1;
                    tokio::select! {
                        biased;
                        () = stop.cancelled() => return None,
                        () = hand_over.cancelled() => return None,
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
                    return Some(Next {
                        wait: BACKGROUND_CLAIM,
                        sweeping: true,
                    });
                }
            }
            if stop.is_cancelled() || hand_over.is_cancelled() {
                return None;
            }
        }
    }

    /// Claims from the background for as long as the engine runs, first
    /// after `next.wait`, until `stop` is cancelled. A claim under way when
    /// `stop` is cancelled finishes, and what it takes is sent.
    pub async fn run(mut self, next: Next, stop: CancellationToken) {
        let Next {
            mut wait,
            mut sweeping,
        } = next;
        loop {
            tokio::select! {
                biased;
                () = stop.cancelled() => return,
                () = tokio::time::sleep(wait) => {}
            }
            let idle = (!sweeping).then_some(IDLE_CLAIM);
            wait = match self.try_claim(idle).await {
                Tried::Claimed { more: false, .. } | Tried::Impossible => {
                    sweeping = false;
                    PERIODIC_CLAIM
                }
                Tried::Claimed { full: true, .. } => Duration::ZERO,
                Tried::Claimed { .. } => MORE_PENDING_CLAIM,
                Tried::Failed => BACKGROUND_CLAIM,
            };
        }
    }

    /// One try at a claim, under the book's lock. First the process's
    /// unresolved claims, oldest first, each with its own token and epoch:
    /// one storage refuses for good is dropped, and one that fails again
    /// stays for the next try, but neither stops the others, nor this
    /// claimer's new claim. If this claimer's own claim was among them, its
    /// outcome is the try's. Otherwise a new claim, with a new token, of
    /// rows untouched for `idle` if given, entered in the book until it
    /// returns. The rows each claim takes are sent, and the rows it expires
    /// or supersedes logged.
    async fn try_claim(&mut self, idle: Option<Duration>) -> Tried {
        let book = self.book.clone();
        let mut book = book.lock().await;
        let mut own = None;
        let mut next = 0;
        while let Some(claim) = book.get(next).cloned() {
            let mine = self.own.as_ref() == Some(&claim.token);
            match self.attempt(&claim).await {
                Ok(taken) => {
                    book.remove(next);
                    if mine {
                        self.own = None;
                        own = Some(Self::tried(&taken));
                    } else {
                        tracing::info!(
                            epoch = ?claim.epoch,
                            "a claim an earlier engine of this process left unresolved went through"
                        );
                    }
                    self.take(taken, &claim.token);
                }
                Err(Unanswered::Refused(error)) => {
                    book.remove(next);
                    tracing::error!(
                        %error,
                        epoch = ?claim.epoch,
                        "storage refused an unresolved claim for good; dropping it, as it never \
                         committed"
                    );
                    if mine {
                        self.own = None;
                        own = Some(Tried::Failed);
                    }
                }
                Err(Unanswered::Failed(error)) => {
                    tracing::warn!(
                        %error,
                        epoch = ?claim.epoch,
                        "could not claim unsent alerts; will try again with the same claim"
                    );
                    if mine {
                        own = Some(Tried::Failed);
                    }
                    next += 1;
                }
            }
        }
        if let Some(own) = own {
            return own;
        }
        let Some(token) = ClaimToken::random() else {
            tracing::error!(
                "no randomness for an outbox claim token; not taking over unsent alerts"
            );
            return Tried::Impossible;
        };
        let claim = Unresolved {
            token,
            epoch: self.epoch,
            idle,
        };
        book.push(claim.clone());
        match self.attempt(&claim).await {
            Ok(taken) => {
                book.pop();
                let tried = Self::tried(&taken);
                self.take(taken, &claim.token);
                tried
            }
            Err(Unanswered::Refused(error)) => {
                book.pop();
                tracing::error!(%error, "storage refused an outbox claim; dropping it");
                Tried::Failed
            }
            Err(Unanswered::Failed(error)) => {
                self.own = Some(claim.token);
                tracing::warn!(
                    %error,
                    "could not claim unsent alerts; will try again with the same claim"
                );
                Tried::Failed
            }
        }
    }

    /// What a claim that returned came to.
    fn tried(claim: &OutboxClaim) -> Tried {
        Tried::Claimed {
            more: claim.more_pending,
            full: claim.claimed.len() >= OUTBOX_CLAIM_PAGE as usize,
        }
    }

    /// Makes, or retries, `claim`.
    async fn attempt(&self, claim: &Unresolved) -> Result<OutboxClaim, Unanswered> {
        let now = self.shared.clock.now();
        let claimed = tokio::time::timeout(
            CLAIM_TIMEOUT,
            self.shared.store.claim_outbox(
                &self.owner,
                claim.epoch,
                &claim.token,
                now,
                claim.idle,
                OUTBOX_CLAIM_PAGE,
            ),
        )
        .await;
        match claimed {
            Ok(Ok(claim)) => Ok(claim),
            // A token reused in a way storage refuses, or input it cannot
            // take, such as an epoch past what it stores: refused before
            // anything was written, and every time. The next try gets a new
            // token.
            Ok(Err(
                error @ (StorageError::Conflict(ConflictKind::ClaimToken)
                | StorageError::Invalid(_)),
            )) => Err(Unanswered::Refused(error.to_string())),
            Ok(Err(error)) => Err(Unanswered::Failed(error.to_string())),
            Err(_) => Err(Unanswered::Failed("timed out".to_owned())),
        }
    }

    /// Sends the rows `claim` took, under its `token`, logs and counts
    /// those it expired, and logs those it superseded.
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
        for superseded in &claim.superseded {
            tracing::warn!(
                outbox = %superseded.id,
                monitor = %superseded.monitor,
                incident = %superseded.incident,
                created_at = %superseded.created_at,
                "a down alert left unsent has its recovery sent or under way already; it will \
                 not be sent after it"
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

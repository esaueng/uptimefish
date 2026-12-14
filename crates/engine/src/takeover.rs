//! Taking over the alerts other processes left unsent.
//!
//! As it starts, after loading its monitors and before scheduling any of
//! them, an engine claims the outbox rows that other server processes left
//! unsent and that are still within
//! [`OUTBOX_REPLAY_WINDOW`](uptimefish_storage::OUTBOX_REPLAY_WINDOW)
//! ([`Store::claim_outbox`](crate::store::Store::claim_outbox)), and hands
//! each to the alert sender as if it had raised it, in row order. So an
//! alert claimed at startup enters its monitor's lane, if the lane has
//! room, before any alert a check of this engine raises for that monitor;
//! one a full lane refuses is left unsent, as any alert a full lane refuses
//! is. Nothing more is promised
//! about order: rows claimed later, from the background (see below), and
//! rows of different claims, monitors or engines, a hand-over within the
//! process included, can go out after newer alerts, and a "down" after its
//! "recovered". The rules of who may take a row are storage's:
//! never a row this process owns (an older engine of the process may still
//! be sending it), never one whose owner runs under a higher lease epoch,
//! and either may lack an epoch. The holder a row is taken from stops at
//! its next fence check.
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
//!   the next try, which the engine makes from the background every
//!   [`BACKGROUND_CLAIM`] until none is left. Neither keeps the engine from
//!   claiming for itself.
//! - **More pending.** A claim takes at most
//!   [`OUTBOX_CLAIM_PAGE`](uptimefish_storage::OUTBOX_CLAIM_PAGE) rows, and
//!   on Postgres skips rows another transaction holds. While any claim
//!   that returns reports more, a retry of an earlier engine's claim
//!   included, the engine claims again with a new token: at once while the
//!   pages come back full, still before scheduling, and otherwise every
//!   [`MORE_PENDING_CLAIM`] from the background.
//! - **Superseded downs.** A "down" whose incident is resolved is never
//!   taken over: storage marks it superseded, and the engine logs it. Its
//!   "recovered" covers it, whether that was sent, gave up after its
//!   retries, or is still unsent and taken over in its own right. So when
//!   a down's sending was cut short, a webhook may get the "recovered"
//!   without its "down". The rule makes a late "down" rarer, not
//!   impossible: one taken while its incident was open can still follow
//!   its "recovered" when the two go out from different claims or engines.
//!   No recovery is superseded, as incidents are never reopened.
//! - **Expired rows.** Rows past the window that a claim marks expired are
//!   never sent. Each is logged once, and counted in
//!   [`EngineStats::alerts_expired_unsent`](crate::EngineStats::alerts_expired_unsent).
//!
//! The engine claims only as it starts, and from the background only
//! until those claims are done: once nothing is pending and no claim of
//! its process is unresolved, it claims no more. So a row that is left
//! unsent after that waits until an engine of another process starts: the
//! next restart, or the other node taking over. That is the case of a row
//! whose transition committed but whose reply was lost, which its own
//! process never claims, and of a row the old owner committed after this
//! engine's claims at startup, as from a check still in flight as its
//! lease lapsed. If that start comes more than an hour later, the row has
//! expired and is not sent.
//!
//! Expiry compares the `created_at` the raising server's clock gave the
//! row with the claiming server's clock, so a claimant whose clock runs
//! ahead may expire a row early.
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
    /// This claimer's claim committed; `full` if it took a whole page.
    Claimed { full: bool },
    /// It failed, and may have committed: it stays in the book, and is
    /// tried again with the same token.
    Failed,
    /// It cannot be made: no randomness for a token, or storage refuses
    /// it for good.
    Impossible,
    /// This claimer has no claim to make: only the book's were tried.
    Retried,
}

/// What one try came to, whether the book still holds claims, this
/// claimer's or an earlier engine's, whose outcome is not known, and
/// whether any claim that returned in it, this claimer's or a retry of an
/// earlier engine's, reported rows still pending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Try {
    tried: Tried,
    unresolved: bool,
    more: bool,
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
    /// How long to wait before the next try.
    pub wait: Duration,
    /// Whether rows are still pending, so the next try makes a new claim
    /// once the book's are tried, rather than only retrying the book's.
    pub pending: bool,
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
    /// a failed claim [`CLAIM_RETRIES`] more times. Returns what is left
    /// for the background, if anything. Stops early, between tries, once
    /// `stop` or `hand_over` is cancelled, and then returns `None`; a try
    /// under way always finishes, so the rows a claim took are never
    /// dropped unsent, and a claim left unresolved stays in the process's
    /// book for its next engine.
    pub async fn at_startup(
        &mut self,
        stop: &CancellationToken,
        hand_over: &CancellationToken,
    ) -> Option<Next> {
        let mut failed = 0;
        loop {
            let Try {
                tried,
                unresolved,
                more,
            } = self.try_claim(true).await;
            match tried {
                Tried::Claimed { full: true } if more => failed = 0,
                Tried::Claimed { .. } | Tried::Retried if more => {
                    tracing::info!(
                        "unsent alerts are still held elsewhere; claiming them from the background, \
                         so they may go out after newer alerts"
                    );
                    return Some(Next {
                        wait: MORE_PENDING_CLAIM,
                        pending: true,
                    });
                }
                Tried::Claimed { .. } | Tried::Impossible | Tried::Retried => {
                    return unresolved.then_some(Next {
                        wait: BACKGROUND_CLAIM,
                        pending: false,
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
                        pending: true,
                    });
                }
            }
            if stop.is_cancelled() || hand_over.is_cancelled() {
                return None;
            }
        }
    }

    /// Finishes the claims at startup from the background, first after
    /// `next.wait`: a failed claim is tried again every
    /// [`BACKGROUND_CLAIM`] with its token, and while any claim that
    /// returns, a retry of an earlier engine's included, reports rows
    /// pending, a new claim is made every [`MORE_PENDING_CLAIM`], or at
    /// once after a full page. Returns once no claim reports rows pending
    /// and the book holds no unresolved claim, or once `stop` is cancelled.
    /// A claim under way when `stop` is cancelled finishes, and what it
    /// takes is sent.
    pub async fn run(mut self, next: Next, stop: CancellationToken) {
        let Next {
            mut wait,
            mut pending,
        } = next;
        loop {
            tokio::select! {
                biased;
                () = stop.cancelled() => return,
                () = tokio::time::sleep(wait) => {}
            }
            let Try {
                tried,
                unresolved,
                more,
            } = self.try_claim(pending).await;
            (wait, pending) = match tried {
                Tried::Claimed { full: true } if more => (Duration::ZERO, true),
                Tried::Claimed { .. } | Tried::Retried if more => (MORE_PENDING_CLAIM, true),
                Tried::Failed => (BACKGROUND_CLAIM, pending || more),
                Tried::Claimed { .. } | Tried::Impossible | Tried::Retried => {
                    if !unresolved {
                        tracing::debug!("the claims at startup are done");
                        return;
                    }
                    (BACKGROUND_CLAIM, false)
                }
            };
        }
    }

    /// One try at a claim, under the book's lock. First the process's
    /// unresolved claims, oldest first, each with its own token and epoch:
    /// one storage refuses for good is dropped, and one that fails again
    /// stays for the next try, but neither stops the others, nor this
    /// claimer's new claim. If this claimer's own claim was among them, its
    /// outcome is the try's. Otherwise, if `fresh`, a new claim, with a new
    /// token, entered in the book until it returns. The rows each claim
    /// takes are sent, and the rows it expires or supersedes logged.
    async fn try_claim(&mut self, fresh: bool) -> Try {
        let book = self.book.clone();
        let mut book = book.lock().await;
        let mut own = None;
        let mut more = false;
        let mut next = 0;
        while let Some(claim) = book.get(next).cloned() {
            let mine = self.own.as_ref() == Some(&claim.token);
            match self.attempt(&claim).await {
                Ok(taken) => {
                    book.remove(next);
                    more |= taken.more_pending;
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
                        own = Some(Tried::Impossible);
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
        let tried = match own {
            Some(own) => own,
            None if !fresh => Tried::Retried,
            None => {
                let (tried, pending) = self.fresh_claim(&mut book).await;
                more |= pending;
                tried
            }
        };
        if matches!(tried, Tried::Claimed { .. } | Tried::Retried) && book.is_empty() && !more {
            self.shared
                .counters
                .replay_claimed
                .store(true, std::sync::atomic::Ordering::Release);
        }
        Try {
            tried,
            unresolved: !book.is_empty(),
            more,
        }
    }

    /// A new claim, with a new token, entered in `book` until it returns,
    /// and whether it reported rows still pending.
    async fn fresh_claim(&mut self, book: &mut Vec<Unresolved>) -> (Tried, bool) {
        let Some(token) = ClaimToken::random() else {
            tracing::error!(
                "no randomness for an outbox claim token; not taking over unsent alerts"
            );
            return (Tried::Impossible, false);
        };
        let claim = Unresolved {
            token,
            epoch: self.epoch,
        };
        book.push(claim.clone());
        match self.attempt(&claim).await {
            Ok(taken) => {
                book.pop();
                let tried = Self::tried(&taken);
                let more = taken.more_pending;
                self.take(taken, &claim.token);
                (tried, more)
            }
            Err(Unanswered::Refused(error)) => {
                book.pop();
                tracing::error!(
                    %error,
                    "storage refused an outbox claim for good; not taking over unsent alerts"
                );
                (Tried::Impossible, false)
            }
            Err(Unanswered::Failed(error)) => {
                self.own = Some(claim.token);
                tracing::warn!(
                    %error,
                    "could not claim unsent alerts; will try again with the same claim"
                );
                (Tried::Failed, false)
            }
        }
    }

    /// What a claim that returned came to.
    fn tried(claim: &OutboxClaim) -> Tried {
        Tried::Claimed {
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
                "a down alert left unsent has its incident resolved already; its recovery covers \
                 it, so it will not be sent"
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

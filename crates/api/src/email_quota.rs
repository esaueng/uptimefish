//! The monthly email limit for emails the API sends itself, such as
//! subscription confirmations.
//!
//! Storage counts the emails logged this month, and this process's
//! [`EmailBook`] the ones it has under way or could not log; see there for
//! how an email counts once. Other processes (the engine, other nodes) keep
//! their own books, so across processes the limit is approximate, as it is
//! for alerts.

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use tokio::sync::{Mutex, Semaphore};
use uptimefish_core::Timestamp;
use uptimefish_storage::{
    AccountId, EmailBook, StorageError, month_bounds, record_delivery_with_retries,
};

use crate::state::ApiState;

/// A place in the confirmation email path that tests can watch and hold,
/// to force an interleaving.
#[doc(hidden)]
#[derive(Debug)]
pub struct Pause {
    arrivals: Semaphore,
    gate: Semaphore,
}

impl Pause {
    /// Holds every arrival until [`release`](Self::release)d.
    pub fn closed() -> Arc<Self> {
        Arc::new(Self {
            arrivals: Semaphore::new(0),
            gate: Semaphore::new(0),
        })
    }

    /// Lets every arrival through, only counting them.
    pub fn open() -> Arc<Self> {
        Arc::new(Self {
            arrivals: Semaphore::new(0),
            gate: Semaphore::new(Semaphore::MAX_PERMITS),
        })
    }

    /// Waits until `n` more tasks have arrived.
    pub async fn arrivals(&self, n: u32) {
        if let Ok(permits) = self.arrivals.acquire_many(n).await {
            permits.forget();
        }
    }

    /// Lets `n` held tasks through, in the order they arrived.
    pub fn release(&self, n: usize) {
        self.gate.add_permits(n);
    }

    fn arrive(&self) {
        self.arrivals.add_permits(1);
    }

    /// Arrives at `pause`, if set, and waits to be let through.
    pub(crate) async fn pass(pause: Option<&Arc<Self>>) {
        if let Some(pause) = pause {
            pause.arrive();
            if let Ok(permit) = pause.gate.acquire().await {
                permit.forget();
            }
        }
    }
}

/// Where the confirmation email path pauses, for tests. Unset ones do not.
#[doc(hidden)]
#[derive(Debug, Default, Clone)]
pub struct EmailPauses {
    /// When a reservation has to wait for the book another send holds.
    pub lock_contended: Option<Arc<Pause>>,
    /// After a reservation is taken or refused.
    pub reserved: Option<Arc<Pause>>,
    /// Before the send is claimed for the subscriber.
    pub before_claim: Option<Arc<Pause>>,
    /// After the send is claimed, before the email is reserved.
    pub after_claim: Option<Arc<Pause>>,
    /// After an email is logged: for a sent one, before its reservation is
    /// given back; for an unsent one, after its claim was given back.
    pub after_log: Option<Arc<Pause>>,
    /// When a confirmation task ends, however it ends. Never holds.
    pub finished: Option<Arc<Pause>>,
    /// In confirming a subscription, after the link's subscriber is read
    /// and before the subscriber limit is checked.
    pub before_room_check: Option<Arc<Pause>>,
    /// How many upcoming tries to give back a claim fail, as if storage
    /// were down.
    pub fail_give_backs: Option<Arc<AtomicU32>>,
    /// How many upcoming email log writes store the entry and then fail, as
    /// if the reply were lost.
    pub lose_log_replies: Option<Arc<AtomicU32>>,
}

impl EmailPauses {
    /// Whether to fail this try to give back a claim.
    pub(crate) fn take_give_back_failure(&self) -> bool {
        take_one(self.fail_give_backs.as_ref())
    }

    /// Whether to lose the reply of this email log write.
    fn take_lost_reply(&self) -> bool {
        take_one(self.lose_log_replies.as_ref())
    }

    /// Arrives at `finished` when dropped.
    pub(crate) fn finished_guard(&self) -> Finished {
        Finished(self.finished.clone())
    }
}

/// Takes one from `left`, if set and above zero.
fn take_one(left: Option<&Arc<AtomicU32>>) -> bool {
    left.is_some_and(|left| {
        left.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
    })
}

/// Arrives at [`EmailPauses::finished`] when dropped.
pub(crate) struct Finished(Option<Arc<Pause>>);

impl Drop for Finished {
    fn drop(&mut self) {
        if let Some(pause) = &self.0 {
            pause.arrive();
        }
    }
}

/// One email taken from an account's monthly allowance. Log it with
/// [`ApiState::log_email`]; dropped otherwise, even by a panic, it is
/// given back.
#[must_use]
pub(crate) struct Reservation {
    book: Option<Arc<Mutex<EmailBook>>>,
    account: AccountId,
    month: Timestamp,
}

impl Reservation {
    /// Gives back an email that was not sent, at once. A failed send is not
    /// counted against the limit, so it needs no log first. Cancelled while
    /// it waits for the book, the reservation is given back on drop.
    pub(crate) async fn release(mut self) {
        if let Some(book) = self.book.clone() {
            let mut guard = book.lock().await;
            guard.release(self.account);
            // Given back; nothing left for the drop to do.
            self.book = None;
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let Some(book) = self.book.take() else {
            return;
        };
        let account = self.account;
        // The lock is async; give it back from a task.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move { book.lock().await.release(account) });
        }
    }
}

impl ApiState {
    /// Takes one of the account's monthly emails as of `now`, or `None` at
    /// the limit.
    pub(crate) async fn reserve_email(
        &self,
        account: AccountId,
        now: Timestamp,
    ) -> Option<Reservation> {
        let limits = &self.config().limits;
        let month = month_bounds(now).0;
        if limits.monthly_alert_emails.is_none() {
            return Some(Reservation {
                book: None,
                account,
                month,
            });
        }
        let book = self.email_book();
        let mut guard = match book.try_lock() {
            Ok(guard) => guard,
            Err(_) => {
                Pause::pass(self.email_pauses().lock_contended.as_ref()).await;
                book.lock().await
            }
        };
        let sent = match self
            .storage()
            .count_monthly_deliveries(account, uptimefish_storage::EMAIL_KIND, now)
            .await
        {
            Ok(sent) => sent,
            Err(error) => {
                tracing::warn!(%error, "could not count this month's emails; sending anyway");
                0
            }
        };
        let held = guard.held(account, month);
        if !limits.allow_alert_email(sent.saturating_add(held)) {
            return None;
        }
        guard.reserve(account);
        drop(guard);
        Some(Reservation {
            book: Some(book.clone()),
            account,
            month,
        })
    }

    /// Logs a reserved email and gives back its reservation under one
    /// lock, so no count sees it both logged and under way. A failed log
    /// write is retried with the delivery's key, so a write whose reply was
    /// lost is stored once and the email counts once. One that went out but
    /// could not be logged after every retry stays counted for its month.
    pub(crate) async fn log_email(
        &self,
        mut reservation: Reservation,
        delivery: &uptimefish_storage::NewDelivery,
    ) {
        let book = reservation.book.take();
        let mut guard = match &book {
            Some(book) => Some(book.lock().await),
            None => None,
        };
        let write = || async {
            let result = self.storage().record_delivery(delivery).await;
            if result.is_ok() && self.email_pauses().take_lost_reply() {
                return Err(StorageError::Backend("the reply was lost".into()));
            }
            result
        };
        let logged = match record_delivery_with_retries(delivery, write).await {
            Ok(_) => true,
            Err(error) => {
                tracing::warn!(%error, event = %delivery.event, "could not log an email");
                false
            }
        };
        Pause::pass(self.email_pauses().after_log.as_ref()).await;
        if let Some(guard) = guard.as_mut() {
            if !logged && delivery.ok {
                guard.keep_unlogged(reservation.account, reservation.month);
            }
            guard.release(reservation.account);
        }
    }

    /// Logs an email that was not sent, whose reservation was already
    /// [released](Reservation::release).
    pub(crate) async fn log_unsent_email(&self, delivery: &uptimefish_storage::NewDelivery) {
        if let Err(error) = self.storage().record_delivery(delivery).await {
            tracing::warn!(%error, event = %delivery.event, "could not log an email");
        }
        Pause::pass(self.email_pauses().after_log.as_ref()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACME: AccountId = AccountId(1);

    fn month(ms: i64) -> Timestamp {
        month_bounds(Timestamp::from_unix_millis(ms)).0
    }

    #[tokio::test]
    async fn a_reservation_dropped_by_a_panic_is_given_back() {
        let book = Arc::new(Mutex::new(EmailBook::default()));
        book.lock().await.reserve(ACME);
        let reservation = Reservation {
            book: Some(book.clone()),
            account: ACME,
            month: month(0),
        };
        let task = tokio::spawn(async move {
            let _held = reservation;
            panic!("the mail transport panicked");
        });
        assert!(task.await.is_err());
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(book.lock().await.held(ACME, month(0)), 0);
    }

    #[tokio::test]
    async fn a_cancelled_release_still_gives_back_the_email() {
        let book = Arc::new(Mutex::new(EmailBook::default()));
        book.lock().await.reserve(ACME);
        let reservation = Reservation {
            book: Some(book.clone()),
            account: ACME,
            month: month(0),
        };
        // Another send holds the book, so the release waits; then it is
        // cancelled.
        let held = book.lock().await;
        let release = tokio::spawn(reservation.release());
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(!release.is_finished());
        release.abort();
        assert!(release.await.unwrap_err().is_cancelled());
        drop(held);
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(book.lock().await.held(ACME, month(0)), 0);
    }
}

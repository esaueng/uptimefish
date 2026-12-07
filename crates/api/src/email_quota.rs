//! The monthly email limit for emails the API sends itself, such as
//! subscription confirmations.
//!
//! Storage counts the emails logged this month. On top of that, this
//! process counts the ones it has under way, so two sends cannot both take
//! the last one, and the ones that went out but could not be logged, so a
//! failed log does not hand the email back. Other processes (the engine,
//! other nodes) keep their own counts, so across processes the limit is
//! approximate, as it is for alerts.

use std::collections::HashMap;
use std::sync::Arc;

use tokio::sync::{Mutex, Semaphore};
use uptimeworker_core::Timestamp;
use uptimeworker_storage::{AccountId, month_bounds};

use crate::state::ApiState;

/// This process's emails, per account.
#[derive(Debug, Default)]
pub(crate) struct EmailBook {
    /// Reserved and not yet logged or given back.
    pending: HashMap<AccountId, u32>,
    /// Sent but not logged, by the start of the month they count in.
    unlogged: HashMap<AccountId, (Timestamp, u32)>,
}

impl EmailBook {
    /// The emails `account` has taken this month beyond the logged ones.
    fn held(&mut self, account: AccountId, month: Timestamp) -> u32 {
        if self
            .unlogged
            .get(&account)
            .is_some_and(|(m, _)| *m != month)
        {
            self.unlogged.remove(&account);
        }
        let pending = self.pending.get(&account).copied().unwrap_or(0);
        let unlogged = self.unlogged.get(&account).map_or(0, |(_, n)| *n);
        pending.saturating_add(unlogged)
    }

    fn release(&mut self, account: AccountId) {
        if let Some(held) = self.pending.get_mut(&account) {
            *held = held.saturating_sub(1);
            if *held == 0 {
                self.pending.remove(&account);
            }
        }
    }

    fn keep_unlogged(&mut self, account: AccountId, month: Timestamp) {
        let entry = self.unlogged.entry(account).or_insert((month, 0));
        if entry.0 != month {
            *entry = (month, 0);
        }
        entry.1 = entry.1.saturating_add(1);
    }
}

/// Places in the confirmation email path that wait for a permit, so tests
/// can force an interleaving. Unset ones do not wait.
#[doc(hidden)]
#[derive(Debug, Default, Clone)]
pub struct EmailPauses {
    /// Before the send is claimed for the subscriber.
    pub before_claim: Option<Arc<Semaphore>>,
    /// After the email is logged, before its reservation is given back.
    pub after_log: Option<Arc<Semaphore>>,
}

impl EmailPauses {
    pub(crate) async fn wait(gate: Option<&Arc<Semaphore>>) {
        if let Some(gate) = gate
            && let Ok(permit) = gate.acquire().await
        {
            permit.forget();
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
    /// Gives the email back now.
    pub(crate) async fn release(mut self) {
        if let Some(book) = self.book.take() {
            book.lock().await.release(self.account);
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
        let mut guard = book.lock().await;
        let sent = match self
            .storage()
            .count_monthly_deliveries(account, uptimeworker_storage::EMAIL_KIND, now)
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
        *guard.pending.entry(account).or_default() += 1;
        drop(guard);
        Some(Reservation {
            book: Some(book.clone()),
            account,
            month,
        })
    }

    /// Logs a reserved email and gives back its reservation under one
    /// lock, so no count sees it both logged and under way. One that went
    /// out but could not be logged stays counted for its month.
    pub(crate) async fn log_email(
        &self,
        mut reservation: Reservation,
        delivery: &uptimeworker_storage::NewDelivery,
    ) {
        let book = reservation.book.take();
        let mut guard = match &book {
            Some(book) => Some(book.lock().await),
            None => None,
        };
        let logged = match self.storage().record_delivery(delivery).await {
            Ok(_) => true,
            Err(error) => {
                tracing::warn!(%error, event = %delivery.event, "could not log an email");
                false
            }
        };
        EmailPauses::wait(self.email_pauses().after_log.as_ref()).await;
        if let Some(guard) = guard.as_mut() {
            if !logged && delivery.ok {
                guard.keep_unlogged(reservation.account, reservation.month);
            }
            guard.release(reservation.account);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACME: AccountId = AccountId(1);

    fn month(ms: i64) -> Timestamp {
        month_bounds(Timestamp::from_unix_millis(ms)).0
    }

    #[test]
    fn an_unlogged_email_counts_until_its_month_ends() {
        let june = month(1_780_000_000_000);
        let july = month(1_783_000_000_000);
        assert_ne!(june, july);
        let mut book = EmailBook::default();
        book.pending.insert(ACME, 1);
        book.keep_unlogged(ACME, june);
        book.release(ACME);
        assert_eq!(book.held(ACME, june), 1, "kept after its reservation");
        assert_eq!(book.held(ACME, july), 0);
        assert!(book.unlogged.is_empty(), "dropped once the month is over");
    }

    #[tokio::test]
    async fn a_reservation_dropped_by_a_panic_is_given_back() {
        let book = Arc::new(Mutex::new(EmailBook::default()));
        book.lock().await.pending.insert(ACME, 1);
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
}

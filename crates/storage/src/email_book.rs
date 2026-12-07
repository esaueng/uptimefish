//! One process's share of an account's monthly email count.
//!
//! [`Storage::count_monthly_deliveries`](crate::Storage::count_monthly_deliveries)
//! counts the emails logged this month. A process that sends emails adds the
//! ones it has under way, so two sends cannot both take the last one, and the
//! ones that went out but could not be logged, so a failed log does not hand
//! the email back. An email counts once: a sender logs it and gives back its
//! reservation under the same lock as its counts, so no count sees it both
//! logged and under way. Other processes keep their own books, so across
//! processes the limit is approximate.

use std::collections::HashMap;

use uptimeworker_core::Timestamp;

use crate::{AccountId, month_bounds};

/// A process's emails beyond the logged ones, per account. Pure
/// bookkeeping: the caller keeps it behind a lock, together with the count
/// from storage and the log write.
#[derive(Debug, Default)]
pub struct EmailBook {
    /// Reserved and not yet logged or given back.
    pending: HashMap<AccountId, u32>,
    /// Sent but not logged, by account and the start of the month they
    /// count in.
    unlogged: HashMap<(AccountId, Timestamp), u32>,
}

impl EmailBook {
    /// The emails `account` has taken in the month containing `at` beyond
    /// the logged ones. Forgets unlogged emails of earlier months, which no
    /// longer count against anything.
    pub fn held(&mut self, account: AccountId, at: Timestamp) -> u32 {
        let month = month_bounds(at).0;
        self.unlogged.retain(|(_, of), _| *of >= month);
        let pending = self.pending.get(&account).copied().unwrap_or(0);
        let unlogged = self.unlogged.get(&(account, month)).copied().unwrap_or(0);
        pending.saturating_add(unlogged)
    }

    /// Takes one email for `account`, until [`release`](Self::release)d.
    pub fn reserve(&mut self, account: AccountId) {
        let count = self.pending.entry(account).or_default();
        *count = count.saturating_add(1);
    }

    /// Gives back one of `account`'s reservations. Does nothing if it holds
    /// none.
    pub fn release(&mut self, account: AccountId) {
        if let Some(held) = self.pending.get_mut(&account) {
            *held = held.saturating_sub(1);
            if *held == 0 {
                self.pending.remove(&account);
            }
        }
    }

    /// Counts an email `account` sent at `at` that could not be logged, for
    /// the rest of that month.
    pub fn keep_unlogged(&mut self, account: AccountId, at: Timestamp) {
        let count = self
            .unlogged
            .entry((account, month_bounds(at).0))
            .or_default();
        *count = count.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ACME: AccountId = AccountId(1);
    const OTHER: AccountId = AccountId(2);
    /// Mid-June and mid-July 2026, UTC.
    const JUNE: Timestamp = Timestamp::from_unix_millis(1_780_000_000_000);
    const JULY: Timestamp = Timestamp::from_unix_millis(1_783_000_000_000);

    #[test]
    fn the_test_months_differ() {
        assert_ne!(month_bounds(JUNE).0, month_bounds(JULY).0);
    }

    #[test]
    fn a_reservation_counts_until_given_back() {
        let mut book = EmailBook::default();
        book.reserve(ACME);
        book.reserve(ACME);
        assert_eq!(book.held(ACME, JUNE), 2);
        assert_eq!(book.held(OTHER, JUNE), 0);
        book.release(ACME);
        assert_eq!(book.held(ACME, JUNE), 1);
        book.release(ACME);
        book.release(ACME);
        assert_eq!(book.held(ACME, JUNE), 0);
        assert!(book.pending.is_empty());
    }

    #[test]
    fn an_unlogged_email_counts_until_its_month_ends() {
        let mut book = EmailBook::default();
        book.reserve(ACME);
        book.keep_unlogged(ACME, JUNE);
        book.release(ACME);
        assert_eq!(book.held(ACME, JUNE), 1, "kept after its reservation");
        assert_eq!(book.held(ACME, JULY), 0);
        assert!(book.unlogged.is_empty(), "forgotten once its month is over");
    }

    #[test]
    fn unlogged_emails_of_adjacent_months_stay_apart() {
        let mut book = EmailBook::default();
        book.keep_unlogged(ACME, JULY);
        book.keep_unlogged(ACME, JULY);
        // A send reserved in June finishes in July.
        book.keep_unlogged(ACME, JUNE);
        book.keep_unlogged(OTHER, JULY);
        assert_eq!(book.held(ACME, JULY), 2, "June's does not touch July's");
        assert_eq!(book.held(OTHER, JULY), 1);
        // A reservation still made as of June sees June's, and keeps July's.
        book.keep_unlogged(ACME, JUNE);
        assert_eq!(book.held(ACME, JUNE), 1);
        assert_eq!(book.held(ACME, JULY), 2);
    }
}

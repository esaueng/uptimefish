//! Email subscribers of status pages.
//!
//! Visitors subscribe with double opt-in: [`Storage::subscribe`] stores a
//! pending subscriber, the API emails a signed link, and
//! [`Storage::confirm_subscriber`] activates it. Only confirmed subscribers
//! get emails. Each subscriber has random `token_nonce` bytes that its signed
//! links include, so links stop working once the subscriber is deleted, and
//! a re-subscription gets new ones.
//!
//! Lookups by id, as a signed link carries it, take no account: like a
//! token hash, the link itself is the credential, and the API checks the
//! signature before calling them.
//!
//! [`Storage::subscribe`]: crate::Storage::subscribe
//! [`Storage::confirm_subscriber`]: crate::Storage::confirm_subscriber

use std::fmt;

use uptimeworker_core::Timestamp;

use crate::id::{AccountId, StatusPageId, SubscriberId};

/// Where a confirmation claim takes its time from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimClock {
    /// The database's clock, read once the claim holds the subscriber's
    /// row, after any wait for a lock on it.
    Database,
    /// This time, for tests that run on a manual clock. Production always
    /// claims with [`Database`](Self::Database).
    #[doc(hidden)]
    Fixed(Timestamp),
}

/// A subscriber. `Debug` leaves out the address and nonce.
#[derive(Clone, PartialEq, Eq)]
pub struct Subscriber {
    pub id: SubscriberId,
    pub page: StatusPageId,
    pub account: AccountId,
    /// As entered. One address subscribes once per page, ignoring case.
    pub email: String,
    /// Random bytes signed links include.
    pub token_nonce: Vec<u8>,
    pub created_at: Timestamp,
    /// When the last confirmation email went out.
    pub confirmation_sent_at: Option<Timestamp>,
    /// `None` until the address is confirmed.
    pub confirmed_at: Option<Timestamp>,
}

impl Subscriber {
    pub fn is_confirmed(&self) -> bool {
        self.confirmed_at.is_some()
    }
}

impl fmt::Debug for Subscriber {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Subscriber")
            .field("id", &self.id)
            .field("page", &self.page)
            .field("confirmed", &self.is_confirmed())
            .finish_non_exhaustive()
    }
}

/// What [`Storage::subscribe`](crate::Storage::subscribe) found or did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Subscription {
    /// A new pending subscriber, with the nonce passed in.
    Created(Subscriber),
    /// The address was already pending; nothing changed.
    Pending(Subscriber),
    /// The address was already confirmed; nothing changed.
    Confirmed(Subscriber),
}

impl Subscription {
    pub fn subscriber(&self) -> &Subscriber {
        match self {
            Self::Created(s) | Self::Pending(s) | Self::Confirmed(s) => s,
        }
    }
}

/// A confirmed subscriber to email about one monitor or window, with what
/// the email should say about the page and the monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubscriberTarget {
    pub subscriber: Subscriber,
    pub page_title: String,
    pub page_slug: String,
    pub page_hostname: Option<String>,
    /// The monitor's display name on the page, or its own name. `None` for
    /// a maintenance window, which may cover several monitors.
    pub monitor_name: Option<String>,
}

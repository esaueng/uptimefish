//! The time a claim takes effect.
//!
//! A claim (a confirmation email, a maintenance start notice) checks a
//! condition on the time and records it in one statement. It may first wait
//! for a lock on its row, so the time is read after that wait, from the
//! database's clock: Postgres `clock_timestamp()` (not `now()`, the time
//! the transaction began), SQLite `unixepoch('subsec')`. Everything else
//! runs on the caller's clock; in production both are the host's wall
//! clock.

use uptimeworker_core::Timestamp;

/// Where a claim takes its time from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimClock {
    /// The database's clock, read once the claim holds its row, after any
    /// wait for a lock on it.
    Database,
    /// This time, for tests that run on a manual clock. Production always
    /// claims with [`Database`](Self::Database).
    #[doc(hidden)]
    Fixed(Timestamp),
}

impl ClaimClock {
    /// The bound parameter: `NULL` for the database's clock.
    pub(crate) fn fixed_ms(self) -> Option<i64> {
        match self {
            Self::Database => None,
            Self::Fixed(at) => Some(at.as_unix_millis()),
        }
    }
}

//! The degraded-mode journal.
//!
//! While the primary database is down, a node writes what it would have
//! written there to a journal on its own disk, and the journal is replayed
//! into the database later. This crate writes and reads that journal; it
//! knows nothing about the engine or storage.
//!
//! # Layout
//!
//! A [`Spool`] is a directory, locked by one process at a time, holding one
//! directory per session (see [`Spool`] for the tree). A session is one run
//! of degraded mode: a [`Header`], written once, then two kinds of
//! append-only file:
//!
//! - `transitions.jsonl`: incidents, state changes, alerts and deliveries,
//!   as [`Record`]s. It is never rotated. Once it reaches
//!   [`Limits::transitions_max_bytes`], `state` and `delivery` records are
//!   dropped and everything else is still written.
//! - `results-NNNNNN.jsonl`: check results, one per line, in segments that
//!   rotate at [`Limits::segment_bytes`]. Results stop, and are counted in
//!   `results_dropped` records instead, at [`Limits::max_result_bytes`]
//!   across the spool, below the free-space floor, or after a result
//!   segment could not be written. One session of a spool is written at a
//!   time.
//!
//! # Lines
//!
//! Every line is `<compact JSON>\t<sum>\n`, where `sum` is the first 8 hex
//! digits of the SHA-256 of the JSON. A bad last line, with no newline or a
//! wrong sum, is a torn tail from a crash: readers ignore it and
//! [`Spool::reopen`] cuts it off. A bad line anywhere else is corruption,
//! which the [reader](Session) reports line by line, so a caller can refuse
//! it or skip it.
//!
//! # Durability
//!
//! One [`Writer`] thread owns a session's files. [`Writer::append`] returns
//! a [`Pending`] acknowledgement: for a synced record, such as an
//! `incident_open` or an `alert`, it resolves only after `sync_data` has
//! returned, so acting on the record after it is the same order as writing
//! to the database first. See [`Body::is_synced`] and [`Writer`].

mod durable;
mod error;
mod frame;
mod limits;
mod reader;
mod record;
mod session;
mod writer;

#[cfg(test)]
mod tests;

pub use error::{AppendError, DropReason, ReadError, SpoolError};
pub use limits::{DiskSpace, Limits, Space, SystemDisk};
pub use reader::{ResultEntry, Results, Session, Transitions};
pub use record::{Body, FORMAT_VERSION, Header, InvalidKey, Key, Record, Ref, Standby};
pub use session::{Finish, SessionId, Spool};
pub use writer::{Pending, Stats, Writer};

/// Test fixture for the server shutdown path. Fail the first result
/// sync, allow the cut-back sync and fail the ensuing gap sync.
#[doc(hidden)]
#[cfg(any(test, feature = "test-support"))]
pub fn spool_with_failed_result_and_gap_sync(root: &std::path::Path) -> Spool {
    use durable::{Fs, Hook, Op};
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};
    let failed = AtomicBool::new(false);
    let hook = Hook::with(move |op, path| {
        if op == Op::SyncFile {
            if path.ends_with(session::segment_name(1)) && !failed.swap(true, Ordering::Relaxed) {
                return Err(io::Error::other("result sync failed"));
            }
            if path.ends_with(session::TRANSITIONS) && failed.load(Ordering::Relaxed) {
                return Err(io::Error::other("gap sync failed"));
            }
        }
        Ok(())
    });
    Spool::open_with(root.to_owned(), Fs::hooked(hook)).unwrap()
}

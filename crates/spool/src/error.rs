//! Errors.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use crate::session::SessionId;

/// Opening the spool, or creating, reopening, reading or moving a session.
#[derive(Debug, thiserror::Error)]
pub enum SpoolError {
    #[error("{action} {}: {source}", path.display())]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// Another process holds the spool's `LOCK`.
    #[error("another process is writing to the spool at {}", path.display())]
    Locked { path: PathBuf },
    #[error("invalid session name {0:?}")]
    InvalidSession(String),
    #[error("invalid node name {0:?}: use 1 to 16 lowercase letters and digits")]
    InvalidNode(String),
    #[error("session {0} already exists")]
    SessionExists(SessionId),
    /// A writer in this process still has the session open.
    #[error("session {0} is open for writing")]
    SessionBusy(SessionId),
    /// A sealed session ended cleanly and is not written again.
    #[error("session {0} is sealed")]
    Sealed(SessionId),
    #[error("the header of {} does not parse: {source}", path.display())]
    BadHeader {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("the header of {} names session {found}", path.display())]
    HeaderMismatch { path: PathBuf, found: SessionId },
    #[error("journal format version {0} is not supported")]
    UnsupportedVersion(u32),
    /// Reopening for writing found damage that is not a torn tail.
    #[error(transparent)]
    Read(#[from] ReadError),
}

impl SpoolError {
    pub(crate) fn io(
        action: &'static str,
        path: impl Into<PathBuf>,
    ) -> impl FnOnce(io::Error) -> Self {
        let path = path.into();
        move |source| Self::Io {
            action,
            path,
            source,
        }
    }
}

/// One bad line or a failed read, from the session reader.
///
/// [`ReadError::Corrupt`] and [`ReadError::Decode`] concern one line, and
/// the reader goes on to the next line after either, so a caller that skips
/// corrupt lines keeps reading; one that refuses them stops at the first.
/// After [`ReadError::Io`] the reader stops.
#[derive(Debug, thiserror::Error)]
pub enum ReadError {
    /// The line's framing or checksum is wrong, and it is not a torn tail.
    #[error("{}: line {line} (byte {offset}) is corrupt", file.display())]
    Corrupt {
        file: PathBuf,
        line: u64,
        offset: u64,
    },
    /// The checksum is right but the record is not a v1 record, for example
    /// one written by a newer version.
    #[error("{}: line {line} (byte {offset}) is not a known record: {source}", file.display())]
    Decode {
        file: PathBuf,
        line: u64,
        offset: u64,
        #[source]
        source: serde_json::Error,
    },
    #[error("reading {}: {source}", file.display())]
    Io {
        file: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Why a transition record was not made durable. Resolves a [`Pending`](crate::Pending).
#[derive(Debug, Clone, thiserror::Error)]
pub enum AppendError {
    /// `transitions.jsonl` is over [`Limits::transitions_max_bytes`](crate::Limits::transitions_max_bytes),
    /// so `state` and `delivery` records are no longer written. Every other
    /// record still is.
    #[error("the transition journal is full; state and delivery records are dropped")]
    TransitionsFull,
    /// Writing or syncing `transitions.jsonl` failed. The writer writes no
    /// more transition records; reopening the session repairs its tail.
    #[error("the transition journal could not be written: {0}")]
    Failed(Arc<io::Error>),
    /// The writer has stopped.
    #[error("the journal writer has stopped")]
    Closed,
}

/// Why a result was not journaled. The writer counts each one and writes a
/// `results_dropped` record for them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DropReason {
    /// The spool's result segments reached [`Limits::max_result_bytes`](crate::Limits::max_result_bytes).
    #[error("the result journal is at its size limit")]
    ResultCap,
    /// The filesystem has less free space than the floor in [`Limits`](crate::Limits).
    #[error("the filesystem is below its free-space floor")]
    FreeSpace,
    /// The free space could not be read, so it is treated as too low.
    #[error("the filesystem's free space could not be read")]
    FreeSpaceUnknown,
    /// Writing a result segment failed, or the writer has stopped.
    #[error("the result journal could not be written")]
    WriterFailed,
}

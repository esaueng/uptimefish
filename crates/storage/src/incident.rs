//! Stored incidents and their notes.
//!
//! The database allows one open incident per monitor, with a partial unique
//! index, so two engine instances racing on the same outage cannot both open
//! one. Opening and resolving also save the monitor's state in the same
//! transaction, so the state and the incident never disagree after a crash.

use uptimefish_core::{Incident, MonitorId, Timestamp};

use crate::error::StorageError;
use crate::id::{AccountId, IncidentId, NoteId};

/// An incident with its id and account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IncidentRecord {
    pub id: IncidentId,
    pub account: AccountId,
    pub incident: Incident,
}

/// Which of an account's incidents to list. Each field that is set narrows
/// the list; the default leaves out none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IncidentFilter {
    /// `Some(true)` for unresolved incidents, `Some(false)` for resolved ones.
    pub open: Option<bool>,
    pub monitor: Option<MonitorId>,
    /// Only those of these monitors; when empty, of any.
    pub monitors: Vec<MonitorId>,
    /// Incidents still going at this moment or later: those unresolved, and
    /// those resolved at or after it. One that began long before and ran
    /// into the period counts, as it was an outage in that period.
    pub since: Option<Timestamp>,
    /// Text that the monitor's name or the cause contains, ignoring ASCII
    /// case. Blank text filters nothing. The cause is matched as people see
    /// it, by its `Display` form such as `timed out` or `HTTP 503`, not by
    /// how it is stored.
    pub text: Option<String>,
}

/// How many incidents are unresolved and how many resolved.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IncidentCounts {
    pub open: u64,
    pub resolved: u64,
}

/// An update on an incident, shown on status pages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IncidentNote {
    pub id: NoteId,
    pub incident: IncidentId,
    pub at: Timestamp,
    pub body: String,
}

/// Longest note body, in bytes.
pub const MAX_NOTE_BYTES: usize = 10_000;

pub(crate) fn check_note(body: &str) -> Result<(), StorageError> {
    if body.trim().is_empty() {
        return Err(StorageError::Invalid("the note is empty"));
    }
    if body.len() > MAX_NOTE_BYTES {
        return Err(StorageError::Invalid("the note is too long"));
    }
    Ok(())
}

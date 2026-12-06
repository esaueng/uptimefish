//! Stored incidents and their notes.
//!
//! The database allows one open incident per monitor, with a partial unique
//! index, so two engine instances racing on the same outage cannot both open
//! one. Opening and resolving also save the monitor's state in the same
//! transaction, so the state and the incident never disagree after a crash.

use uptimeworker_core::{Incident, Timestamp};

use crate::error::StorageError;
use crate::id::{AccountId, IncidentId, NoteId};

/// An incident with its id and account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IncidentRecord {
    pub id: IncidentId,
    pub account: AccountId,
    pub incident: Incident,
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

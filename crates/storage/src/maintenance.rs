//! Maintenance windows.
//!
//! A window is a planned period, from `starts_at` (inclusive) to `ends_at`
//! (exclusive), during which some of an account's monitors are expected to
//! fail. While a monitor is in a window the engine still runs its checks
//! but stores them with
//! [`append_maintenance_results`](crate::Storage::append_maintenance_results):
//! they are kept and shown, flagged, but never change the monitor's state,
//! never open or resolve an incident and never alert, and uptime leaves
//! them out (the hourly rollups count them in a separate column). After the
//! window, checks count again; a monitor still failing then goes down and
//! alerts as usual.
//!
//! Windows are one-off. Recurring windows are not supported yet: doing them
//! right needs a time-zone database to follow daylight-saving changes,
//! which is a new dependency, and one-off windows cover planned work.
//!
//! The engine emails a status page's subscribers once when a window that
//! affects a listed monitor starts; [`Storage::claim_maintenance_start`]
//! makes sure only one engine does.
//!
//! [`Storage::claim_maintenance_start`]: crate::Storage::claim_maintenance_start

use uptimeworker_core::{MonitorId, Timestamp};

use crate::account::check_name;
use crate::error::StorageError;
use crate::id::{AccountId, MaintenanceId};
use crate::status_page::MAX_DESCRIPTION_BYTES;

/// Most monitors one window may cover.
pub const MAX_WINDOW_MONITORS: usize = 1000;

/// A maintenance window and the monitors it covers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaintenanceWindow {
    pub id: MaintenanceId,
    pub account: AccountId,
    pub title: String,
    pub description: String,
    pub starts_at: Timestamp,
    pub ends_at: Timestamp,
    /// Sorted by id.
    pub monitors: Vec<MonitorId>,
    /// Whether subscribers were told it started.
    pub start_notified: bool,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl MaintenanceWindow {
    /// Whether the window covers `at`.
    pub fn is_active(&self, at: Timestamp) -> bool {
        self.starts_at <= at && at < self.ends_at
    }

    /// Whether the window has not started by `at`.
    pub fn is_upcoming(&self, at: Timestamp) -> bool {
        at < self.starts_at
    }
}

/// A window's editable fields, for create and update.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaintenanceInput {
    pub title: String,
    pub description: String,
    pub starts_at: Timestamp,
    pub ends_at: Timestamp,
    /// Each must be in the window's account. Duplicates are ignored.
    pub monitors: Vec<MonitorId>,
}

impl MaintenanceInput {
    pub(crate) fn check(&self) -> Result<(), StorageError> {
        check_name(&self.title)?;
        if self.description.len() > MAX_DESCRIPTION_BYTES {
            return Err(StorageError::Invalid("the description is too long"));
        }
        if self.ends_at <= self.starts_at {
            return Err(StorageError::Invalid(
                "a maintenance window must end after it starts",
            ));
        }
        if self.monitors.len() > MAX_WINDOW_MONITORS {
            return Err(StorageError::Invalid(
                "a maintenance window covers at most 1000 monitors",
            ));
        }
        Ok(())
    }
}

/// Which windows to list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaintenanceFilter {
    /// Every window, newest start first.
    All,
    /// Windows that have not ended at this time, active or upcoming,
    /// soonest start first.
    Current(Timestamp),
    /// Windows that ended at or before this time, latest end first.
    Past(Timestamp),
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(ms: i64) -> Timestamp {
        Timestamp::from_unix_millis(ms)
    }

    fn input() -> MaintenanceInput {
        MaintenanceInput {
            title: "Database upgrade".into(),
            description: String::new(),
            starts_at: ts(10),
            ends_at: ts(20),
            monitors: vec![],
        }
    }

    #[test]
    fn checks_inputs() {
        assert!(input().check().is_ok());
        let empty = MaintenanceInput {
            ends_at: ts(10),
            ..input()
        };
        assert!(empty.check().is_err());
        let untitled = MaintenanceInput {
            title: " ".into(),
            ..input()
        };
        assert!(untitled.check().is_err());
    }

    #[test]
    fn active_is_half_open() {
        let window = MaintenanceWindow {
            id: MaintenanceId(1),
            account: AccountId(1),
            title: "x".into(),
            description: String::new(),
            starts_at: ts(10),
            ends_at: ts(20),
            monitors: vec![],
            start_notified: false,
            created_at: ts(0),
            updated_at: ts(0),
        };
        assert!(window.is_upcoming(ts(9)));
        assert!(!window.is_active(ts(9)));
        assert!(window.is_active(ts(10)));
        assert!(window.is_active(ts(19)));
        assert!(!window.is_active(ts(20)));
    }
}

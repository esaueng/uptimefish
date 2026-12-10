//! Stored monitors.
//!
//! A [`Monitor`] is stored as columns plus its [`Check`](uptimefish_core::Check)
//! as JSON, so new check types need no schema change. Storage assigns the
//! [`MonitorId`](uptimefish_core::MonitorId); the id in a monitor passed to
//! `create_monitor` is ignored. Limits and settings validation are the API's
//! job, not this crate's.

use uptimefish_core::{LocationId, Monitor, Timestamp};

use crate::id::{AccountId, MonitorGroupId};

/// A monitor with what storage knows about it.
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorRecord {
    pub account: AccountId,
    pub monitor: Monitor,
    /// The dashboard group it sits in, if any. Set with
    /// [`set_monitors_group`](crate::Storage::set_monitors_group).
    pub group: Option<MonitorGroupId>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
    /// Whether a heartbeat ping token is set. The token itself is never stored.
    pub has_ping_token: bool,
    /// When the last heartbeat ping arrived.
    pub last_ping_at: Option<Timestamp>,
    /// The account's agent it runs from, or `None` to run from the server's
    /// own nodes. Set with
    /// [`create_monitor_at`](crate::Storage::create_monitor_at) or
    /// [`set_monitor_location`](crate::Storage::set_monitor_location).
    pub location: Option<LocationId>,
}

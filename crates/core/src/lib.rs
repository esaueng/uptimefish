//! Monitor model, schedules, state machine and incidents, shared by every other crate.
//!
//! This crate is pure data and logic: no I/O, no clock and no async runtime.
//! Callers pass the current time in, so every rule here is deterministic and
//! testable. The checker, storage, API and web crates, and the hosted platform,
//! all use these types directly instead of defining their own.

pub mod agent;
pub mod clock;
pub mod id;
pub mod incident;
pub mod limits;
pub mod location;
pub mod monitor;
pub mod result;
pub mod schedule;
pub mod state;
pub mod theme;
pub mod time;

pub use id::{LocationId, MonitorId};
pub use incident::Incident;
pub use limits::{LimitError, Limits};
pub use location::{AGENT_LOCATION_MIN, Location, LocationKind};
pub use monitor::{
    Check, DnsCheck, DnsRecordType, HeartbeatCheck, HttpCheck, HttpMethod, JsonExpect, JsonMatch,
    JsonMiss, KeywordMatch, Monitor, StatusRange, TcpCheck, TlsCheck, ValidationError,
};
pub use result::{CheckResult, Failure, Outcome};
pub use schedule::{Interval, IntervalError};
pub use state::{MonitorState, Status, Transition};
pub use time::Timestamp;

//! The v1 records: the session header, transition records and result lines.

use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use uptimefish_core::{CheckResult, Failure, MonitorId, MonitorState, Timestamp};

use crate::error::{DropReason, SpoolError};
use crate::session::SessionId;

/// The journal format this crate writes and reads.
pub const FORMAT_VERSION: u32 = 1;

/// `header.json`: written once when a session starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Header {
    /// The format version, [`FORMAT_VERSION`].
    pub v: u32,
    /// The node writing the journal, such as `b`.
    pub node: String,
    pub session: SessionId,
    pub started_at: Timestamp,
    /// The alert lease epoch the node held, if any.
    pub epoch: Option<u64>,
    /// The writing server's version.
    pub version: String,
    /// The database lineage the standby follows, in hex. The replay refuses
    /// a database with another one.
    pub cluster_id: String,
    pub standby: Standby,
    /// Each monitor's state in the standby when the session started: the
    /// base the replay compares against before applying the session.
    pub base_states: BTreeMap<MonitorId, MonitorState>,
    /// Monitors suspended for the session, such as heartbeat and agent
    /// monitors.
    pub suspended: Vec<MonitorId>,
}

impl Header {
    /// A v1 header with no base states or suspended monitors. The session
    /// name is `<node>-<epoch or 0>-<started_at ms>`.
    pub fn new(
        node: &str,
        epoch: Option<u64>,
        started_at: Timestamp,
        version: impl Into<String>,
        cluster_id: impl Into<String>,
        standby: Standby,
    ) -> Result<Self, SpoolError> {
        Ok(Self {
            v: FORMAT_VERSION,
            node: node.to_owned(),
            session: SessionId::new(node, epoch, started_at)?,
            started_at,
            epoch,
            version: version.into(),
            cluster_id: cluster_id.into(),
            standby,
            base_states: BTreeMap::new(),
            suspended: Vec::new(),
        })
    }
}

/// How far the standby had replayed when the session started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Standby {
    /// `pg_last_wal_replay_lsn()`, such as `0/5A3F2C8`.
    pub replay_lsn: String,
    /// `pg_last_xact_replay_timestamp()`.
    pub replay_at: Timestamp,
}

/// One line of `transitions.jsonl`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// Monotonic within a session, from 1, in file order.
    pub seq: u64,
    /// When the record was made.
    pub at: Timestamp,
    #[serde(flatten)]
    pub body: Body,
}

/// What a transition record says. Serialized with its type in `t`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub enum Body {
    /// A monitor went down and an incident was opened in the journal.
    IncidentOpen {
        key: Key,
        monitor: MonitorId,
        started_at: Timestamp,
        cause: Failure,
        /// The incident id handed to the engine.
        local_id: u64,
        state: MonitorState,
    },
    /// A monitor recovered and its incident was resolved.
    IncidentResolve {
        key: Key,
        monitor: MonitorId,
        /// The design calls this `at`; it is `resolved_at` here because
        /// every record already has an `at`.
        resolved_at: Timestamp,
        /// The incident resolved: a database row or a journal `incident_open`.
        target: Ref,
        state: MonitorState,
    },
    /// A state change that is not a transition, such as a failure count.
    State {
        monitor: MonitorId,
        state: MonitorState,
    },
    /// An alert about to be dispatched: the journal's outbox row.
    Alert {
        key: Key,
        monitor: MonitorId,
        /// `down` or `recovered`.
        event: String,
        incident: Option<Ref>,
        /// The outbox row it stands for: one of the primary's or this one.
        outbox: Ref,
        account: u64,
        name: String,
        target: String,
        started_at: Timestamp,
        resolved_at: Option<Timestamp>,
        cause: Option<Failure>,
    },
    /// Every delivery of an `alert` record finished.
    AlertDone { alert: Key },
    /// One of the primary's unsent outbox rows was sent.
    OutboxSent { outbox_id: u64 },
    /// One delivery attempt, as the delivery log stores it.
    Delivery {
        /// The delivery log's idempotency key.
        key: Key,
        /// The outbox row the delivery is for.
        alert: Ref,
        channel: Option<u64>,
        subscriber: Option<u64>,
        kind: String,
        event: String,
        ok: bool,
        error_code: Option<String>,
        epoch: Option<u64>,
    },
    /// Results not journaled, with the start times of the first and last,
    /// and why.
    ResultsDropped {
        from: Timestamp,
        to: Timestamp,
        count: u64,
        reason: DropReason,
    },
    /// The journal missed something it should have written.
    Gap { reason: String },
}

impl Body {
    // Replay needs this terminal outcome even if the alert has other
    // recipients outstanding when the standby stops.
    fn quota_refusal(&self) -> bool {
        matches!(self, Body::Delivery { ok: false, error_code: Some(code), .. } if code == "standby_email_limit")
    }

    /// Whether [`Writer::append`](crate::Writer::append) syncs the record
    /// before acknowledging it. The others ride along with the next sync,
    /// at most [`Limits::sync_interval`](crate::Limits::sync_interval) later.
    pub fn is_synced(&self) -> bool {
        self.quota_refusal()
            || matches!(
                self,
                Body::IncidentOpen { .. }
                    | Body::IncidentResolve { .. }
                    | Body::Alert { .. }
                    | Body::AlertDone { .. }
                    | Body::OutboxSent { .. }
            )
    }

    /// Whether the record is dropped once `transitions.jsonl` is full.
    pub(crate) fn is_droppable(&self) -> bool {
        !self.quota_refusal() && matches!(self, Body::State { .. } | Body::Delivery { .. })
    }
}

/// A reference to a row in the primary's database or to a journal record.
/// Serialized as `{"db":id}` or `{"journal":"<key>"}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ref {
    Db(u64),
    Journal(Key),
}

/// A record's idempotency key: 128 random bits, written as 32 lowercase hex
/// digits, the same form as the delivery log's keys.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Key([u8; 16]);

impl Key {
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// A fresh random key, or `None` if the system has no randomness.
    pub fn random() -> Option<Self> {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).ok()?;
        Some(Self(bytes))
    }
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Key({self})")
    }
}

/// The key is not 32 lowercase hex digits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a key is 32 lowercase hex digits")]
pub struct InvalidKey;

impl FromStr for Key {
    type Err = InvalidKey;

    fn from_str(text: &str) -> Result<Self, InvalidKey> {
        fn digit(d: u8) -> Result<u8, InvalidKey> {
            match d {
                b'0'..=b'9' => Ok(d - b'0'),
                b'a'..=b'f' => Ok(d - b'a' + 10),
                _ => Err(InvalidKey),
            }
        }
        let (pairs, []) = text.as_bytes().as_chunks::<2>() else {
            return Err(InvalidKey);
        };
        if pairs.len() != 16 {
            return Err(InvalidKey);
        }
        let mut bytes = [0; 16];
        for (byte, [high, low]) in bytes.iter_mut().zip(pairs) {
            *byte = (digit(*high)? << 4) | digit(*low)?;
        }
        Ok(Self(bytes))
    }
}

impl Serialize for Key {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Key {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

/// One line of a `results-NNNNNN.jsonl` segment, as written.
#[derive(Serialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub(crate) enum ResultLineRef<'a> {
    Result {
        #[serde(flatten)]
        result: &'a CheckResult,
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        maintenance: bool,
    },
}

/// One line of a `results-NNNNNN.jsonl` segment, as read.
#[derive(Deserialize)]
#[serde(tag = "t", rename_all = "snake_case")]
pub(crate) enum ResultLine {
    Result {
        #[serde(flatten)]
        result: CheckResult,
        #[serde(default)]
        maintenance: bool,
    },
}

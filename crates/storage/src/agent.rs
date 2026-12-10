//! Push agents and their tokens.
//!
//! An agent runs inside a customer's network, fetches the monitors assigned
//! to it and pushes their results (see
//! [`LocationKind::Agent`](uptimefish_core::LocationKind::Agent)). Each agent
//! belongs to one account and is a check location: its id is the
//! [`LocationId`] its results are stored under, always at or above
//! [`AGENT_LOCATION_MIN`](uptimefish_core::AGENT_LOCATION_MIN), so it never
//! collides with a node's.
//!
//! An agent authenticates with a token, stored only as its SHA-256
//! ([`TokenHash`](crate::TokenHash)). It may have up to
//! [`MAX_ACTIVE_AGENT_TOKENS`] tokens that are not revoked, so a new token
//! can be rolled out before the old one is revoked.

use uptimefish_core::{Interval, LocationId, Timestamp};

use crate::id::{AccountId, AgentTokenId};

/// Most tokens an agent may have that are not revoked.
pub const MAX_ACTIVE_AGENT_TOKENS: u32 = 2;

/// A push agent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Agent {
    /// Also the location id of its results.
    pub id: LocationId,
    pub account: AccountId,
    pub name: String,
    pub created_at: Timestamp,
    /// The last authenticated call it made, if any.
    pub last_seen_at: Option<Timestamp>,
    /// When the engine marked it offline, if it is marked so now.
    pub offline_since: Option<Timestamp>,
}

/// An agent token. The token itself is never stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentToken {
    pub id: AgentTokenId,
    pub agent: LocationId,
    pub created_at: Timestamp,
    pub last_used_at: Option<Timestamp>,
    /// When it stopped working, if it has been revoked.
    pub revoked_at: Option<Timestamp>,
}

/// A change to an agent's offline mark, for
/// [`Storage::set_agent_offline`](crate::Storage::set_agent_offline).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentMark {
    /// Offline since `since`, decided from a read that found the agent's
    /// last contact at `seen`. Written only while the last contact is still
    /// exactly `seen`, so any call from the agent that commits after the
    /// read refuses it.
    Offline { seen: Timestamp, since: Timestamp },
    /// Online again.
    Online,
}

/// An agent with what the engine needs to tell whether it is offline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLiveness {
    pub agent: Agent,
    /// The shortest interval of its monitors that are not paused, if it
    /// has any.
    pub shortest_interval: Option<Interval>,
}

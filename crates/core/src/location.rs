//! Check locations.
//!
//! A location is anywhere a checker runs: one of the service's own nodes (for
//! example Node A in the EU and Node B in North America), a self-hosted
//! single binary, or a customer's push-only agent inside their own network.
//! Nothing here assumes how many nodes exist or where they are.
//!
//! # Location ids
//!
//! Node and agent results share one column, `check_results.location_id`, so
//! their ids must never collide. Node ids come from configuration and must
//! be below [`AGENT_LOCATION_MIN`] (2^32); configuration validation refuses
//! anything else. Agents are rows in storage whose ids start at
//! [`AGENT_LOCATION_MIN`], enforced by the schema, and an agent's row id is
//! its location id. So any id at or above 2^32 is an agent and anything
//! below is a node, whichever process assigned it.

use serde::{Deserialize, Serialize};

use crate::id::LocationId;

/// Where checks run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Location {
    pub id: LocationId,
    /// Display name, such as "Frankfurt" or "Office NAS agent".
    pub name: String,
    pub kind: LocationKind,
    /// Coarse region used to pick a confirming location on another continent,
    /// such as "eu" or "na". `None` for locations that never confirm others.
    pub region: Option<String>,
}

/// What runs the checks at a location.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocationKind {
    /// A node operated by the service, or a self-hosted server.
    Node,
    /// A customer's push-only agent, running inside their own network.
    ///
    /// Monitors are created in the dashboard and assigned to an agent. The
    /// agent connects out to the server over HTTPS: it pulls the list of
    /// monitors assigned to it, runs their checks, and pushes the results
    /// back. The server never connects to the agent and never joins the
    /// customer's network.
    ///
    /// The server is not trusted to decide what the agent may reach. The
    /// agent enforces its own local address policy (public addresses plus
    /// the ranges allowed in its local configuration) on every check, so a
    /// compromised or mistaken server cannot point it at anything else.
    Agent,
}

/// The lowest location id an agent can have. Every node id is below it.
/// See the module docs.
pub const AGENT_LOCATION_MIN: u64 = 1 << 32;

impl LocationId {
    /// Whether this id belongs to an agent rather than a node.
    pub const fn is_agent(self) -> bool {
        self.0 >= AGENT_LOCATION_MIN
    }
}

impl Location {
    /// Whether this location can re-check another location's failure before an
    /// alert goes out. Only nodes with a region can; agents only report on
    /// their own private monitors.
    pub fn can_confirm(&self) -> bool {
        self.kind == LocationKind::Node && self.region.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn location(kind: LocationKind, region: Option<&str>) -> Location {
        Location {
            id: LocationId(1),
            name: "test".into(),
            kind,
            region: region.map(Into::into),
        }
    }

    #[test]
    fn only_nodes_with_a_region_confirm() {
        assert!(location(LocationKind::Node, Some("eu")).can_confirm());
        assert!(!location(LocationKind::Node, None).can_confirm());
        assert!(!location(LocationKind::Agent, Some("eu")).can_confirm());
    }

    #[test]
    fn agent_ids_sit_above_node_ids() {
        assert!(!LocationId(1).is_agent());
        assert!(!LocationId(AGENT_LOCATION_MIN - 1).is_agent());
        assert!(LocationId(AGENT_LOCATION_MIN).is_agent());
        assert!(LocationId(u64::MAX).is_agent());
    }

    #[test]
    fn kind_serializes_in_snake_case() {
        assert_eq!(
            serde_json::to_string(&LocationKind::Agent).unwrap(),
            "\"agent\""
        );
    }
}

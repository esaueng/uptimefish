//! Check locations.
//!
//! A location is anywhere a checker runs: one of the service's own nodes (for
//! example Node A in the EU and Node B in North America), a self-hosted
//! single binary, or a customer's push-only agent inside their own network.
//! Nothing here assumes how many nodes exist or where they are.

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
    /// A customer's push-only agent. It runs only the monitors in its own local
    /// configuration and reports results; nothing is sent to it.
    Agent,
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
    fn kind_serializes_in_snake_case() {
        assert_eq!(
            serde_json::to_string(&LocationKind::Agent).unwrap(),
            "\"agent\""
        );
    }
}

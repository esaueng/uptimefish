//! Opaque numeric identifiers.
//!
//! Storage assigns the numbers. Keeping each kind of id a distinct type stops a
//! monitor id being passed where a location id is expected.

use std::fmt;

use serde::{Deserialize, Serialize};

macro_rules! id_type {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub u64);

        impl $name {
            /// The raw number, for storage and logs.
            pub const fn get(self) -> u64 {
                self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }
    };
}

id_type!(
    /// Identifies a monitor.
    MonitorId
);
id_type!(
    /// Identifies a check location: a node or a customer's agent.
    LocationId
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_serialize_as_plain_numbers() {
        assert_eq!(serde_json::to_string(&MonitorId(42)).unwrap(), "42");
        assert_eq!(
            serde_json::from_str::<LocationId>("7").unwrap(),
            LocationId(7)
        );
        assert_eq!(MonitorId(9).to_string(), "9");
    }
}

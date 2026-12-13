//! Identifiers for the rows this crate owns.
//!
//! Like [`MonitorId`](uptimefish_core::MonitorId), each is a distinct type
//! over a `u64` that storage assigns, so a user id cannot be passed where an
//! account id is expected.

use std::fmt;

use serde::{Deserialize, Serialize};

macro_rules! id_type {
    ($(#[$doc:meta])* $name:ident) => {
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub u64);

        impl $name {
            /// The raw number, for URLs and logs.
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
    /// Identifies an account: a tenant that owns users, monitors, channels
    /// and status pages.
    AccountId
);
id_type!(
    /// Identifies a user.
    UserId
);
id_type!(
    /// Identifies a login session.
    SessionId
);
id_type!(
    /// Identifies an API token.
    ApiTokenId
);
id_type!(
    /// Identifies an incident.
    IncidentId
);
id_type!(
    /// Identifies a note on an incident.
    NoteId
);
id_type!(
    /// Identifies a notification channel.
    ChannelId
);
id_type!(
    /// Identifies an entry in the delivery log.
    DeliveryId
);
id_type!(
    /// Identifies a status page.
    StatusPageId
);
id_type!(
    /// Identifies a monitor group.
    MonitorGroupId
);
id_type!(
    /// Identifies a tag.
    TagId
);
id_type!(
    /// Identifies a maintenance window.
    MaintenanceId
);
id_type!(
    /// Identifies a section of a status page.
    SectionId
);
id_type!(
    /// Identifies an email subscriber of a status page.
    SubscriberId
);
id_type!(
    /// Identifies a push agent's token.
    AgentTokenId
);
id_type!(
    /// Identifies an alert in the outbox.
    OutboxId
);

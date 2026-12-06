//! Monitor groups and tags.
//!
//! Both are account-scoped labels for organising the dashboard. A monitor
//! sits in at most one group, which the dashboard shows as a collapsible
//! section; groups have an order. Tags are free-form and many-to-many with
//! monitors. Names are unique per account, ignoring case, so a clash is
//! [`ConflictKind::Name`](crate::ConflictKind::Name).
//!
//! Linking checks that the group or tag and every monitor belong to the
//! same account, so a monitor can never be grouped or tagged across
//! accounts.

use uptimeworker_core::Timestamp;

use crate::account::check_name;
use crate::error::StorageError;
use crate::id::{AccountId, MonitorGroupId, TagId};

/// Most groups or tags one account may have.
pub const MAX_LABELS: u32 = 500;

/// A dashboard section of monitors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorGroup {
    pub id: MonitorGroupId,
    pub account: AccountId,
    pub name: String,
    /// Display order, lowest first. Ties are broken by id.
    pub position: i64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// A label on monitors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    pub id: TagId,
    pub account: AccountId,
    pub name: String,
    pub created_at: Timestamp,
}

/// Checks a group or tag name and returns it trimmed, with its unique key:
/// the name lowercased.
pub(crate) fn label(name: &str) -> Result<(String, String), StorageError> {
    let name = name.trim();
    check_name(name)?;
    Ok((name.to_owned(), name.to_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_trimmed_and_keyed_by_lowercase() {
        assert_eq!(
            label("  Internal Services ").unwrap(),
            ("Internal Services".into(), "internal services".into())
        );
        assert!(label("   ").is_err());
        assert!(label(&"x".repeat(201)).is_err());
    }
}

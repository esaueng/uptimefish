//! Storage errors.
//!
//! Four kinds, so the API can map them straight to HTTP: [`NotFound`] to 404,
//! [`Conflict`] to 409, [`Invalid`] to 400 and [`Backend`] to 500. Messages
//! never include stored values, so they are safe to log and, apart from
//! `Backend`, to show to the caller.
//!
//! [`NotFound`]: StorageError::NotFound
//! [`Conflict`]: StorageError::Conflict
//! [`Invalid`]: StorageError::Invalid
//! [`Backend`]: StorageError::Backend

use std::fmt;

use thiserror::Error;

/// Result alias for storage calls.
pub type Result<T, E = StorageError> = std::result::Result<T, E>;

/// Why a storage call failed.
#[derive(Debug, Error)]
pub enum StorageError {
    /// No such row, or it belongs to another account.
    #[error("not found")]
    NotFound,
    /// A unique or other constraint refused the change.
    #[error("{0}")]
    Conflict(ConflictKind),
    /// The input breaks a rule checked before touching the database.
    #[error("invalid input: {0}")]
    Invalid(&'static str),
    /// The database failed, or returned data this version cannot read.
    #[error("storage backend error: {0}")]
    Backend(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// Which rule a [`StorageError::Conflict`] broke.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ConflictKind {
    /// Another user has this email address, ignoring case.
    Email,
    /// Another status page has this slug.
    Slug,
    /// Another status page has this custom hostname.
    Hostname,
    /// The monitor already has an open incident.
    OpenIncident,
    /// The token hash is already in use.
    Token,
    /// The change would leave an account that has an owner with none.
    LastOwner,
    /// Another group or tag of the account has this name, ignoring case.
    Name,
    /// Something still uses the row, such as a monitor assigned to an
    /// agent that is being deleted.
    InUse,
    /// The agent already has as many active tokens as it may.
    TooManyTokens,
    /// The monitor no longer runs from the agent whose result this is.
    NotAssigned,
    /// The alert outbox claim token was used by another process or lease
    /// epoch, or is an engine's: only the same caller may retry a claim
    /// with its token.
    ClaimToken,
    /// Replay superseded the engine snapshot for this monitor.
    Replayed,
    /// Any other unique, foreign key or check constraint.
    Other,
}

impl fmt::Display for ConflictKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ConflictKind::Email => "a user with this email address already exists",
            ConflictKind::Slug => "a status page with this slug already exists",
            ConflictKind::Hostname => "a status page with this hostname already exists",
            ConflictKind::OpenIncident => "the monitor already has an open incident",
            ConflictKind::Token => "the token is already in use",
            ConflictKind::LastOwner => "the account must keep at least one owner",
            ConflictKind::Name => "an item with this name already exists",
            ConflictKind::InUse => "the item is still in use",
            ConflictKind::TooManyTokens => "the agent already has two active tokens",
            ConflictKind::NotAssigned => "the monitor no longer runs from that agent",
            ConflictKind::Replayed => "monitor changed during journal replay",
            ConflictKind::ClaimToken => "the claim token belongs to another claim",
            ConflictKind::Other => "the change conflicts with existing data",
        })
    }
}

impl StorageError {
    /// Wraps a failure to read stored data, such as JSON written by a newer
    /// version.
    pub(crate) fn corrupt(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Backend(Box::new(error))
    }

    /// A stored value outside its allowed range.
    pub(crate) fn bad_value(what: &'static str) -> Self {
        Self::Backend(format!("stored {what} is out of range").into())
    }
}

impl From<sqlx::Error> for StorageError {
    fn from(error: sqlx::Error) -> Self {
        match error {
            sqlx::Error::RowNotFound => Self::NotFound,
            sqlx::Error::Database(db) => match db.kind() {
                sqlx::error::ErrorKind::UniqueViolation => {
                    Self::Conflict(unique_conflict(db.constraint(), db.message()))
                }
                sqlx::error::ErrorKind::ForeignKeyViolation
                | sqlx::error::ErrorKind::NotNullViolation
                | sqlx::error::ErrorKind::CheckViolation
                | sqlx::error::ErrorKind::ExclusionViolation => Self::Conflict(ConflictKind::Other),
                _ => Self::Backend(Box::new(sqlx::Error::Database(db))),
            },
            other => Self::Backend(Box::new(other)),
        }
    }
}

impl From<sqlx::migrate::MigrateError> for StorageError {
    fn from(error: sqlx::migrate::MigrateError) -> Self {
        Self::Backend(Box::new(error))
    }
}

/// Names the unique rule a violation broke. Postgres reports the constraint
/// name, such as `users_email_key_key`; SQLite reports the columns, such as
/// `users.email_key`. Both contain the markers below.
fn unique_conflict(constraint: Option<&str>, message: &str) -> ConflictKind {
    let text = constraint.unwrap_or(message);
    const MARKERS: &[(&str, ConflictKind)] = &[
        ("email_key", ConflictKind::Email),
        ("slug", ConflictKind::Slug),
        ("custom_hostname", ConflictKind::Hostname),
        ("incidents_one_open", ConflictKind::OpenIncident),
        ("incidents.monitor_id", ConflictKind::OpenIncident),
        ("token_hash", ConflictKind::Token),
        ("name_key", ConflictKind::Name),
    ];
    MARKERS
        .iter()
        .find(|(marker, _)| text.contains(marker))
        .map_or(ConflictKind::Other, |&(_, kind)| kind)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_unique_conflicts_from_either_backend() {
        assert_eq!(
            unique_conflict(Some("users_email_key_key"), "duplicate key"),
            ConflictKind::Email
        );
        assert_eq!(
            unique_conflict(None, "UNIQUE constraint failed: users.email_key"),
            ConflictKind::Email
        );
        assert_eq!(
            unique_conflict(None, "UNIQUE constraint failed: incidents.monitor_id"),
            ConflictKind::OpenIncident
        );
        assert_eq!(
            unique_conflict(Some("incidents_one_open"), ""),
            ConflictKind::OpenIncident
        );
        assert_eq!(
            unique_conflict(Some("status_pages_custom_hostname_key"), ""),
            ConflictKind::Hostname
        );
        assert_eq!(
            unique_conflict(None, "UNIQUE constraint failed: status_pages.slug"),
            ConflictKind::Slug
        );
        assert_eq!(
            unique_conflict(Some("monitors_ping_token_hash_key"), ""),
            ConflictKind::Token
        );
        assert_eq!(
            unique_conflict(Some("tags_account_name_key"), ""),
            ConflictKind::Name
        );
        assert_eq!(
            unique_conflict(
                None,
                "UNIQUE constraint failed: monitor_groups.account_id, monitor_groups.name_key"
            ),
            ConflictKind::Name
        );
        assert_eq!(
            unique_conflict(
                None,
                "UNIQUE constraint failed: monitor_channels.monitor_id, monitor_channels.channel_id"
            ),
            ConflictKind::Other
        );
    }

    #[test]
    fn messages_hold_no_values() {
        assert_eq!(StorageError::NotFound.to_string(), "not found");
        assert_eq!(
            StorageError::Conflict(ConflictKind::Slug).to_string(),
            "a status page with this slug already exists"
        );
        assert_eq!(
            StorageError::Invalid("the slug is not valid").to_string(),
            "invalid input: the slug is not valid"
        );
    }
}

//! Accounts, users, sessions and API tokens.
//!
//! An account is a tenant. A self-hosted install has exactly one, made by
//! [`Storage::ensure_default_account`](crate::Storage::ensure_default_account)
//! on first run; a hosted platform makes one per customer. Users log in to
//! one account and have a role in it.

use std::fmt;
use std::str::FromStr;

use uptimefish_core::Timestamp;

use crate::error::StorageError;
use crate::id::{AccountId, ApiTokenId, SessionId, UserId};
use crate::secret::{PasswordHash, TokenHash};

/// Name given to the account a self-hosted install creates.
pub const DEFAULT_ACCOUNT_NAME: &str = "Default";

/// A tenant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Account {
    pub id: AccountId,
    pub name: String,
    pub created_at: Timestamp,
}

/// What a user may do in their account.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    /// Everything, including managing users and the account.
    Owner,
    /// Everything except managing owners and the account.
    Admin,
    /// Read only.
    Viewer,
}

impl Role {
    pub const fn as_str(self) -> &'static str {
        match self {
            Role::Owner => "owner",
            Role::Admin => "admin",
            Role::Viewer => "viewer",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Role {
    type Err = StorageError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "owner" => Ok(Role::Owner),
            "admin" => Ok(Role::Admin),
            "viewer" => Ok(Role::Viewer),
            _ => Err(StorageError::Invalid("unknown role")),
        }
    }
}

/// A user. `Debug` hides the password hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct User {
    pub id: UserId,
    pub account: AccountId,
    /// As entered. Lookups ignore case.
    pub email: String,
    pub password_hash: PasswordHash,
    pub role: Role,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// A user to create.
#[derive(Debug, Clone)]
pub struct NewUser {
    pub email: String,
    pub password_hash: PasswordHash,
    pub role: Role,
}

/// Changes to a user. `None` leaves a field as it is.
#[derive(Debug, Clone, Default)]
pub struct UserUpdate {
    pub email: Option<String>,
    pub password_hash: Option<PasswordHash>,
    pub role: Option<Role>,
}

/// A login session. Only the hash of its token is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub id: SessionId,
    pub user: UserId,
    pub account: AccountId,
    pub created_at: Timestamp,
    pub last_seen_at: Timestamp,
    pub expires_at: Timestamp,
}

/// An API token. Only the hash of the token itself is stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiToken {
    pub id: ApiTokenId,
    pub account: AccountId,
    /// The user the token acts as. Deleting the user deletes the token.
    pub user: UserId,
    pub name: String,
    /// Limits the token to reads, whatever the user's role.
    pub read_only: bool,
    pub created_at: Timestamp,
    pub last_used_at: Option<Timestamp>,
    pub expires_at: Option<Timestamp>,
}

/// An API token to create.
#[derive(Debug, Clone)]
pub struct NewApiToken {
    pub user: UserId,
    pub name: String,
    pub token_hash: TokenHash,
    pub read_only: bool,
    pub expires_at: Option<Timestamp>,
}

/// Longest email address, per RFC 5321's path limit.
const MAX_EMAIL_BYTES: usize = 254;

/// Checks an email address loosely and returns the key it is unique by: the
/// address lowercased. Real validation is sending mail to it.
pub(crate) fn email_key(email: &str) -> Result<String, StorageError> {
    let valid = email.len() <= MAX_EMAIL_BYTES
        && !email.chars().any(|c| c.is_whitespace() || c.is_control())
        && email
            .rsplit_once('@')
            .is_some_and(|(local, domain)| !local.is_empty() && !domain.is_empty());
    if !valid {
        return Err(StorageError::Invalid("the email address is not valid"));
    }
    Ok(email.to_lowercase())
}

/// Checks an email address as creating a user does, for a form that reports
/// every mistake at once.
pub fn check_email(email: &str) -> Result<(), StorageError> {
    email_key(email).map(drop)
}

/// Checks a display name, such as an account, monitor or channel name.
pub(crate) fn check_name(name: &str) -> Result<(), StorageError> {
    if name.trim().is_empty() {
        return Err(StorageError::Invalid("the name is empty"));
    }
    if name.len() > MAX_NAME_BYTES {
        return Err(StorageError::Invalid("the name is too long"));
    }
    Ok(())
}

/// Longest display name, in bytes.
pub const MAX_NAME_BYTES: usize = 200;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_keys_ignore_case() {
        assert_eq!(email_key("Ops@Example.COM").unwrap(), "ops@example.com");
        assert_eq!(email_key("ÅSA@example.se").unwrap(), "åsa@example.se");
        for bad in ["", "no-at", "@example.com", "ops@", "a b@example.com"] {
            assert!(email_key(bad).is_err(), "{bad:?}");
        }
        assert!(email_key(&format!("{}@example.com", "a".repeat(250))).is_err());
    }

    #[test]
    fn roles_round_trip() {
        for role in [Role::Owner, Role::Admin, Role::Viewer] {
            assert_eq!(role.as_str().parse::<Role>().unwrap(), role);
        }
        assert!("root".parse::<Role>().is_err());
    }

    #[test]
    fn names() {
        assert!(check_name("API").is_ok());
        assert!(check_name("  ").is_err());
        assert!(check_name(&"x".repeat(201)).is_err());
    }
}

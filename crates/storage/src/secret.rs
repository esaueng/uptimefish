//! Secrets at rest: token hashes and password hashes.
//!
//! Session tokens, API tokens and heartbeat ping tokens are random strings
//! the API hands out once. Storage keeps only their SHA-256, so a copy of the
//! database cannot be used to log in or send pings. A token is high-entropy,
//! so a plain hash is enough; passwords are not, and the API hashes them with
//! a slow password hash before they get here.
//!
//! Neither type prints its contents in `Debug`, so they can sit inside
//! records that get logged.

use std::fmt;

use sha2::{Digest, Sha256};

use crate::error::StorageError;

/// The SHA-256 of a secret token.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct TokenHash([u8; 32]);

impl TokenHash {
    /// Hashes a token as presented by a client.
    pub fn of(token: &str) -> Self {
        Self(Sha256::digest(token.as_bytes()).into())
    }

    /// A hash computed elsewhere.
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl fmt::Debug for TokenHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TokenHash(..)")
    }
}

/// A password hash in PHC string format, such as `$argon2id$v=19$...`.
///
/// Opaque here: the API crate creates and verifies it.
#[derive(Clone, PartialEq, Eq)]
pub struct PasswordHash(String);

/// Longest accepted PHC string, in bytes. Real ones are about 100.
const MAX_PHC_BYTES: usize = 512;

impl PasswordHash {
    /// Wraps a PHC string. Refuses anything that does not start with `$`,
    /// which catches a plain password passed by mistake.
    pub fn new(phc: impl Into<String>) -> Result<Self, StorageError> {
        let phc = phc.into();
        if !phc.starts_with('$') || phc.len() > MAX_PHC_BYTES || phc.contains(char::is_whitespace) {
            return Err(StorageError::Invalid(
                "the password hash is not a PHC string",
            ));
        }
        Ok(Self(phc))
    }

    /// The PHC string, for verifying a password.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Wraps a stored value without checking it.
    pub(crate) fn stored(phc: String) -> Self {
        Self(phc)
    }
}

impl fmt::Debug for PasswordHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PasswordHash(..)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_hash_is_sha256() {
        let hash = TokenHash::of("abc");
        assert_eq!(
            hash.as_bytes()[..4],
            [0xba, 0x78, 0x16, 0xbf],
            "SHA-256(\"abc\") starts ba7816bf"
        );
        assert_eq!(TokenHash::from_bytes(*hash.as_bytes()), hash);
    }

    #[test]
    fn secrets_stay_out_of_debug() {
        assert_eq!(format!("{:?}", TokenHash::of("secret")), "TokenHash(..)");
        let hash = PasswordHash::new("$argon2id$v=19$m=19456,t=2,p=1$c2FsdA$aGFzaA").unwrap();
        assert_eq!(format!("{hash:?}"), "PasswordHash(..)");
        assert!(hash.as_str().starts_with("$argon2id$"));
    }

    #[test]
    fn password_hash_must_look_like_phc() {
        assert!(PasswordHash::new("hunter2").is_err());
        assert!(PasswordHash::new("$argon2id$ spaces").is_err());
        assert!(PasswordHash::new(format!("${}", "a".repeat(600))).is_err());
    }
}

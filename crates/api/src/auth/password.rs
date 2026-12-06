//! Password hashing with Argon2id.
//!
//! Parameters follow the OWASP Password Storage Cheat Sheet's first choice:
//! Argon2id, 19 MiB of memory, two passes and one lane. Each hash has a
//! fresh random salt and is stored as a PHC string, which records the
//! parameters, so they can be raised later without breaking old hashes.
//!
//! Hashing takes tens of milliseconds of CPU on purpose, so it runs on the
//! blocking thread pool. A login for an unknown email still verifies a
//! password, against a fixed dummy hash, so response time does not reveal
//! whether the account exists.

use std::sync::OnceLock;

use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use argon2::{Algorithm, Argon2, Params, Version};
use uptimeworker_storage::PasswordHash;

use crate::error::ApiError;

/// Shortest password, in characters.
pub const MIN_PASSWORD_CHARS: usize = 8;
/// Longest password, in bytes, to bound hashing work.
pub const MAX_PASSWORD_BYTES: usize = 1024;

fn argon2() -> Argon2<'static> {
    Argon2::new(Algorithm::Argon2id, Version::V0x13, Params::default())
}

/// Checks a new password's length.
pub fn validate_password(password: &str) -> Result<(), ApiError> {
    if password.chars().count() < MIN_PASSWORD_CHARS {
        return Err(ApiError::invalid(
            "the password must be at least 8 characters",
        ));
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(ApiError::invalid("the password must be at most 1024 bytes"));
    }
    Ok(())
}

/// Hashes a password for storage. Validate it first.
pub async fn hash_password(password: String) -> Result<PasswordHash, ApiError> {
    let phc = tokio::task::spawn_blocking(move || {
        argon2()
            .hash_password(password.as_bytes())
            .map(|hash| hash.to_string())
    })
    .await
    .map_err(|error| ApiError::log("password hashing task failed", error))?
    .map_err(|error| ApiError::log("password hashing failed", error))?;
    PasswordHash::new(phc).map_err(|error| ApiError::log("password hash rejected", error))
}

/// Whether `password` matches `hash`. With no hash, as for an unknown email,
/// verifies against a dummy hash and returns `false`, taking the same time.
pub(crate) async fn verify_password(
    password: String,
    hash: Option<PasswordHash>,
) -> Result<bool, ApiError> {
    tokio::task::spawn_blocking(move || {
        let (phc, real) = match &hash {
            Some(hash) => (hash.as_str(), true),
            None => (dummy_hash(), false),
        };
        let matches = argon2().verify_password(password.as_bytes(), phc).is_ok();
        matches && real
    })
    .await
    .map_err(|error| ApiError::log("password verification task failed", error))
}

/// A hash of a random password, made once, for unknown emails.
fn dummy_hash() -> &'static str {
    static DUMMY: OnceLock<String> = OnceLock::new();
    DUMMY.get_or_init(|| {
        let mut password = [0u8; 16];
        // Without randomness, a fixed dummy password is still never valid:
        // the result is ignored for unknown emails.
        getrandom::fill(&mut password).ok();
        argon2()
            .hash_password(&password)
            .map(|hash| hash.to_string())
            .unwrap_or_default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hashes_verify_and_differ() {
        let first = hash_password("correct horse".into()).await.unwrap();
        let second = hash_password("correct horse".into()).await.unwrap();
        assert!(
            first
                .as_str()
                .starts_with("$argon2id$v=19$m=19456,t=2,p=1$")
        );
        assert_ne!(first, second, "salts differ");
        assert!(
            verify_password("correct horse".into(), Some(first.clone()))
                .await
                .unwrap()
        );
        assert!(!verify_password("wrong".into(), Some(first)).await.unwrap());
        assert!(!verify_password("anything".into(), None).await.unwrap());
    }

    #[test]
    fn lengths() {
        assert!(validate_password("short").is_err());
        assert!(validate_password("long enough").is_ok());
        assert!(validate_password("ééééééééé").is_ok());
        assert!(validate_password(&"x".repeat(1025)).is_err());
    }
}

//! Per-account key–value settings with JSON values, for small preferences
//! that do not deserve a table, such as a default time zone for the
//! dashboard. Never put secrets here; channels hold those.

use crate::error::StorageError;

/// Longest key, in bytes.
pub const MAX_KEY_BYTES: usize = 64;
/// Longest value once serialized, in bytes.
pub const MAX_VALUE_BYTES: usize = 64 * 1024;

/// Keys are 1–64 of `a-z`, `0-9`, `_`, `-` and `.`.
pub(crate) fn check_key(key: &str) -> Result<(), StorageError> {
    let valid = (1..=MAX_KEY_BYTES).contains(&key.len())
        && key.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-' | b'.')
        });
    if valid {
        Ok(())
    } else {
        Err(StorageError::Invalid("the setting key is not valid"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert!(check_key("dashboard.timezone").is_ok());
        assert!(check_key("").is_err());
        assert!(check_key("Upper").is_err());
        assert!(check_key(&"k".repeat(65)).is_err());
    }
}

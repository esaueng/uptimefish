//! Random secret tokens.
//!
//! Session, API and ping tokens are 256 bits from the operating system's
//! random number generator, written as lowercase hex. API tokens start with
//! `uw_` so secret scanners and people can recognise them.

use crate::error::ApiError;

/// The prefix of every API token.
pub const API_TOKEN_PREFIX: &str = "uw_";
/// Longest token accepted from a client, to skip hashing junk.
pub(crate) const MAX_TOKEN_BYTES: usize = 128;

/// 32 random bytes as 64 hex digits.
pub(crate) fn random_token() -> Result<String, ApiError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| ApiError::log("no randomness", error))?;
    Ok(hex(&bytes))
}

pub(crate) fn new_api_token() -> Result<String, ApiError> {
    Ok(format!("{API_TOKEN_PREFIX}{}", random_token()?))
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0xf)]));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_random_hex() {
        let a = random_token().unwrap();
        let b = random_token().unwrap();
        assert_eq!(a.len(), 64);
        assert!(
            a.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );
        assert_ne!(a, b);
        let api = new_api_token().unwrap();
        assert!(api.starts_with("uw_") && api.len() == 67);
        assert_eq!(hex(&[0x00, 0xab, 0xff]), "00abff");
    }
}

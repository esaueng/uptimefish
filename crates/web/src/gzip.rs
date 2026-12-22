//! Compressing what is the same for everyone (assets and public status
//! pages) once, rather than for each request.
//!
//! Signed-in pages are never compressed: they hold secrets next to text an
//! attacker may control, which a compressed size would leak (BREACH).

use std::io::Write;

use axum::http::{HeaderMap, header};
use flate2::Compression;
use flate2::write::GzEncoder;

/// For pages, compressed every few seconds.
pub(crate) const FAST: Compression = Compression::new(6);
/// For assets, compressed once.
pub(crate) const BEST: Compression = Compression::new(9);

pub(crate) fn compress(bytes: &[u8], level: Compression) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::with_capacity(bytes.len() / 4), level);
    // Writing to memory does not fail.
    let written = encoder.write_all(bytes).and_then(|()| encoder.finish());
    written.unwrap_or_default()
}

/// Whether the client takes gzip: by name, or by `*` if not named, with a
/// weight above zero.
pub(crate) fn accepted(headers: &HeaderMap) -> bool {
    let mut any = false;
    for coding in headers
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
    {
        let mut parts = coding.split(';').map(str::trim);
        let name = parts.next().unwrap_or_default();
        let weight = parts
            .find_map(|part| part.strip_prefix("q=").or(part.strip_prefix("Q=")))
            .map_or(Ok(1.0), str::parse::<f32>);
        let wanted = weight.is_ok_and(|weight| weight > 0.0);
        if name.eq_ignore_ascii_case("gzip") || name.eq_ignore_ascii_case("x-gzip") {
            return wanted;
        }
        if name == "*" {
            any = wanted;
        }
    }
    any
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use axum::http::HeaderValue;

    use super::*;

    #[test]
    fn compresses() {
        let text = "status ".repeat(500);
        for level in [FAST, BEST] {
            let packed = compress(text.as_bytes(), level);
            assert!(packed.len() < text.len() / 10);
            let mut back = String::new();
            flate2::read::GzDecoder::new(packed.as_slice())
                .read_to_string(&mut back)
                .unwrap();
            assert_eq!(back, text);
        }
    }

    #[test]
    fn reads_accept_encoding() {
        for (value, expected) in [
            ("gzip", true),
            ("gzip, deflate, br, zstd", true),
            ("br;q=1.0, GZIP;q=0.8, *;q=0.1", true),
            ("*", true),
            ("gzip;q=0.0001, identity;q=0", true),
            ("", false),
            ("identity", false),
            ("br", false),
            ("gzip;q=0", false),
            ("*, gzip; q=0", false),
            ("gzip;q=0.000, *;q=1", false),
            ("*;q=0", false),
            ("gzip;q=nonsense", false),
        ] {
            let mut headers = HeaderMap::new();
            headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static(value));
            assert_eq!(accepted(&headers), expected, "{value}");
        }
        assert!(!accepted(&HeaderMap::new()));
    }
}

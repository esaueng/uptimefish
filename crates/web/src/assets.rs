//! Static files embedded in the binary.
//!
//! Every file in [`ASSETS`] is compiled in with `include_bytes!` and served
//! at `/assets/{version}/{name}`, where `version` is derived from the
//! SHA-256 of all of them. A new release with changed files therefore has
//! new URLs, so responses can be cached forever (`immutable`). A request for
//! another version is 404 rather than today's file, so a cache never stores
//! a file under the wrong version.
//!
//! The vendored htmx and uPlot files are pinned releases; `assets/README.md`
//! records their versions, sources, SHA-256 hashes and licences, and a test
//! checks the embedded bytes against those hashes.

use std::sync::{LazyLock, OnceLock};

use axum::body::Bytes;
use axum::extract::Path;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};

use crate::gzip;

/// One embedded file.
#[derive(Debug, Clone, Copy)]
pub struct Asset {
    /// Its name under `/assets/{version}/`.
    pub name: &'static str,
    pub content_type: &'static str,
    pub bytes: &'static [u8],
}

/// Every served file.
pub const ASSETS: &[Asset] = &[
    Asset {
        name: "app.css",
        content_type: "text/css; charset=utf-8",
        bytes: include_bytes!("../assets/app.css"),
    },
    // Beside app.css, which names it by a relative URL.
    Asset {
        name: "besley-700.woff2",
        content_type: "font/woff2",
        bytes: include_bytes!("../assets/fonts/besley-700.woff2"),
    },
    Asset {
        name: "favicon.svg",
        content_type: "image/svg+xml",
        bytes: include_bytes!("../assets/favicon.svg"),
    },
    Asset {
        name: "favicon-down.svg",
        content_type: "image/svg+xml",
        bytes: include_bytes!("../assets/favicon-down.svg"),
    },
    Asset {
        name: "theme-init.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/theme-init.js"),
    },
    Asset {
        name: "app.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/app.js"),
    },
    Asset {
        name: "theme.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/theme.js"),
    },
    Asset {
        name: "fish.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/fish.js"),
    },
    Asset {
        name: "menus.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/menus.js"),
    },
    Asset {
        name: "time.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/time.js"),
    },
    Asset {
        name: "toast.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/toast.js"),
    },
    Asset {
        name: "actions.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/actions.js"),
    },
    Asset {
        name: "copy.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/copy.js"),
    },
    Asset {
        name: "clicks.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/clicks.js"),
    },
    Asset {
        name: "shortcuts.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/shortcuts.js"),
    },
    Asset {
        name: "settings.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/settings.js"),
    },
    Asset {
        name: "palette.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/palette.js"),
    },
    Asset {
        name: "groups.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/groups.js"),
    },
    Asset {
        name: "filters.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/filters.js"),
    },
    Asset {
        name: "place.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/place.js"),
    },
    Asset {
        name: "bulk.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/bulk.js"),
    },
    Asset {
        name: "forms.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/forms.js"),
    },
    Asset {
        name: "fields.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/fields.js"),
    },
    Asset {
        name: "quickfill.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/quickfill.js"),
    },
    Asset {
        name: "kinds.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/kinds.js"),
    },
    Asset {
        name: "strips.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/strips.js"),
    },
    Asset {
        name: "appearance.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/appearance.js"),
    },
    Asset {
        name: "theme_editor.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/theme_editor.js"),
    },
    Asset {
        name: "chart.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/chart.js"),
    },
    Asset {
        name: "public.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/js/public.js"),
    },
    Asset {
        name: "htmx.min.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/vendor/htmx-2.0.11/htmx.min.js"),
    },
    Asset {
        name: "uplot.min.js",
        content_type: "text/javascript; charset=utf-8",
        bytes: include_bytes!("../assets/vendor/uplot-1.6.32/uPlot.iife.min.js"),
    },
    Asset {
        name: "uplot.min.css",
        content_type: "text/css; charset=utf-8",
        bytes: include_bytes!("../assets/vendor/uplot-1.6.32/uPlot.min.css"),
    },
];

/// Assets are cached for a year and never revalidated: their URL changes
/// whenever their content does.
pub const CACHE_CONTROL: &str = "public, max-age=31536000, immutable";

struct Index {
    version: String,
    etags: Vec<HeaderValue>,
}

static INDEX: LazyLock<Index> = LazyLock::new(|| {
    let mut all = Sha256::new();
    let mut etags = Vec::with_capacity(ASSETS.len());
    for asset in ASSETS {
        let digest = Sha256::digest(asset.bytes);
        all.update(asset.name.as_bytes());
        all.update([0]);
        all.update(digest);
        let etag = format!("\"{}\"", &hex(&digest)[..32]);
        // Hex digits in quotes are always a valid header value.
        etags.push(HeaderValue::from_str(&etag).unwrap_or(HeaderValue::from_static("\"\"")));
    }
    Index {
        version: hex(&all.finalize())[..16].to_owned(),
        etags,
    }
});

/// The current asset version, a hash of every file.
pub fn version() -> &'static str {
    &INDEX.version
}

/// The route the assets are served on, as axum's `MatchedPath` reports it.
pub const ROUTE: &str = "/assets/{version}/{*path}";

/// The URL path of the asset called `name`.
pub fn url(name: &str) -> String {
    format!("/assets/{}/{name}", version())
}

/// Lowercase hex of `bytes`.
pub(crate) fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0xf)]));
    }
    out
}

/// Each asset compressed, from the first request that takes it.
static GZIPPED: [OnceLock<Bytes>; ASSETS.len()] = [const { OnceLock::new() }; ASSETS.len()];

/// `GET /assets/{version}/{*name}`.
pub(crate) async fn serve(
    Path((requested, name)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let found = ASSETS.iter().position(|asset| asset.name == name);
    let (Some(index), true) = (found, requested == version()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let asset = ASSETS[index];
    let etag = INDEX.etags[index].clone();
    let cached = headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|tag| {
            let tag = tag.trim();
            tag == "*" || tag.trim_start_matches("W/") == etag
        });
    let common = [
        (
            header::CACHE_CONTROL,
            HeaderValue::from_static(CACHE_CONTROL),
        ),
        (header::ETAG, etag),
        (header::VARY, HeaderValue::from_static("accept-encoding")),
    ];
    if cached {
        return (StatusCode::NOT_MODIFIED, common).into_response();
    }
    let content_type = [(
        header::CONTENT_TYPE,
        HeaderValue::from_static(asset.content_type),
    )];
    if gzip::accepted(&headers) {
        let packed = GZIPPED[index].get_or_init(|| gzip::compress(asset.bytes, gzip::BEST).into());
        let encoding = [(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"))];
        return (common, content_type, encoding, packed.clone()).into_response();
    }
    (common, content_type, asset.bytes).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The vendored files and their published SHA-256 hashes, as recorded
    /// in `assets/README.md`.
    const VENDORED: &[(&str, &str)] = &[
        (
            "htmx.min.js",
            "d6fdc75f204e6bdefa99b69bf1e6d4ac69b8a364f77929f45c13476b4000f717",
        ),
        (
            "uplot.min.js",
            "19c8d4c6ad88929a79f4ae49d6f7161566dfd0ba3d15cc495e974f787eb78f1f",
        ),
        (
            "uplot.min.css",
            "df630c6a8d6f8eeaff264b50f73ce5b114f646ffd9a0bb74f049b0a00135fa04",
        ),
    ];

    #[test]
    fn vendored_files_match_their_recorded_hashes() {
        let readme = include_str!("../assets/README.md");
        for (name, expected) in VENDORED {
            let asset = ASSETS
                .iter()
                .find(|asset| asset.name == *name)
                .unwrap_or_else(|| panic!("{name} is not embedded"));
            assert_eq!(hex(&Sha256::digest(asset.bytes)), *expected, "{name}");
            assert!(readme.contains(expected), "README records {name}'s hash");
        }
    }

    #[test]
    fn vendored_licences_are_kept() {
        let htmx = include_str!("../assets/vendor/htmx-2.0.11/LICENSE");
        let uplot = include_str!("../assets/vendor/uplot-1.6.32/LICENSE");
        assert!(htmx.contains("Zero-Clause BSD"));
        assert!(uplot.contains("The MIT License"));
    }

    #[test]
    fn versions_and_urls() {
        assert_eq!(version().len(), 16);
        assert!(version().bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(url("app.css"), format!("/assets/{}/app.css", version()));
        let names: std::collections::HashSet<_> = ASSETS.iter().map(|a| a.name).collect();
        assert_eq!(names.len(), ASSETS.len(), "names are unique");
        assert_eq!(hex(&[0x00, 0xab, 0xff]), "00abff");
    }
}

//! The account's theme pack as a stylesheet.
//!
//! A pack ([`uptimefish_core::theme`]) is compiled to CSS on the server and
//! served at `/theme/{account}/{hash}.css`, where `hash` is taken from the
//! CSS itself. Pages link it after `app.css`: signed-in pages always, and a
//! public status page when its owner turned "Use the account's theme" on
//! and it has the fish look. The URL changes whenever the CSS does, so the
//! file is cached for good, and the Content Security Policy needs no
//! change: it is a same-origin stylesheet, never an inline style.
//!
//! A request whose hash is not the account's current one answers 404, so
//! the URL cannot be used to read another account's theme by guessing its
//! id, and a page left open across a change simply falls back to the Fish
//! look until it reloads.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};
use uptimefish_api::actions;
use uptimefish_core::theme::ThemePack;
use uptimefish_storage::AccountId;

use crate::assets::hex;
use crate::state::WebState;

/// The stylesheet route.
pub(crate) const ROUTE: &str = "/theme/{account}/{file}";

/// A hashed URL never changes content.
const CACHE_CONTROL: &str = "public, max-age=31536000, immutable";

/// The pack's CSS and the hash that names it: the first 16 bytes of its
/// SHA-256, in hex.
fn compiled(pack: &ThemePack) -> (String, String) {
    let css = pack.css();
    let digest = Sha256::digest(css.as_bytes());
    (css, hex(&digest[..16]))
}

/// The URL of the account's theme stylesheet, or `None` when it has no
/// pack. A storage failure is logged and also gives `None`, so pages still
/// render, in the Fish look.
pub(crate) async fn link(state: &WebState, account: AccountId) -> Option<String> {
    match actions::account_theme(state.api(), account).await {
        Ok(pack) => pack.map(|pack| url(account, &pack)),
        Err(error) => {
            tracing::warn!(account = account.get(), %error, "could not load the theme pack");
            None
        }
    }
}

/// The URL `pack`'s stylesheet is served at for `account`.
pub(crate) fn url(account: AccountId, pack: &ThemePack) -> String {
    let (_, hash) = compiled(pack);
    format!("/theme/{}/{hash}.css", account.get())
}

/// `GET /theme/{account}/{hash}.css`: the account's current theme
/// stylesheet, if `hash` names it.
pub(crate) async fn serve(
    State(state): State<WebState>,
    Path((account, file)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let not_found = || StatusCode::NOT_FOUND.into_response();
    let (Ok(account), Some(requested)) = (account.parse::<u64>(), file.strip_suffix(".css")) else {
        return not_found();
    };
    if account == 0 {
        return not_found();
    }
    let pack = match actions::account_theme(state.api(), AccountId(account)).await {
        Ok(Some(pack)) => pack,
        Ok(None) => return not_found(),
        Err(error) => return error.into_response(),
    };
    let (css, hash) = compiled(&pack);
    if requested != hash {
        return not_found();
    }
    let etag = HeaderValue::from_str(&format!("\"{hash}\"")).expect("hex is a valid header");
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
    ];
    if cached {
        return (StatusCode::NOT_MODIFIED, common).into_response();
    }
    (
        common,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/css; charset=utf-8"),
        )],
        css,
    )
        .into_response()
}

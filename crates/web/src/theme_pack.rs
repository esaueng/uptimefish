//! The account's theme pack as a stylesheet.
//!
//! A pack ([`uptimefish_core::theme`]) is compiled to CSS on the server and
//! served at `/theme/{account}/{hash}.css`, where `hash` is taken from the
//! CSS itself. Pages link it after `app.css`: signed-in pages always, and a
//! public status page when its owner turned "Use the account's theme"
//! on. The URL changes whenever the CSS does, and the Content Security
//! Policy needs no change: it is a same-origin stylesheet, never an inline
//! style.
//!
//! Who may load it: the account's own signed-in users, and anyone while
//! the account has a published status page that shows the theme.
//! Otherwise, and when the hash is not the account's current one, it
//! answers 404. A pack's hash can be predicted (a pack that only sets a
//! radius has 17 possible stylesheets), so the hash alone is not what keeps
//! a dashboard-only theme private. Caching follows the access rule rather
//! than the hash: a member's copy is revalidated on every use, so it is not
//! reused after signing out, and a public copy lives as long as the status
//! page that links it (30 seconds), so it is not served long after the last
//! page stops showing the theme. A page left open across a change falls
//! back to the Fish theme until it reloads.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};
use uptimefish_api::actions;
use uptimefish_api::auth::CurrentUser;
use uptimefish_core::theme::ThemePack;
use uptimefish_storage::AccountId;

use crate::assets::hex;
use crate::state::WebState;

/// The stylesheet route.
pub(crate) const ROUTE: &str = "/theme/{account}/{file}";

/// A theme a published status page shows: cached as long as the page.
const PUBLIC_CACHE: &str = crate::pages::public::CACHE_CONTROL;

/// A theme only the account's users may load: kept by their browser, but
/// checked with the server (a 304) before each use, so signing out ends it.
const PRIVATE_CACHE: &str = "private, no-cache";

/// The pack's CSS and the hash that names it: the first 16 bytes of its
/// SHA-256, in hex.
fn compiled(pack: &ThemePack) -> (String, String) {
    let css = pack.css();
    let digest = Sha256::digest(css.as_bytes());
    (css, hex(&digest[..16]))
}

/// The URL of the account's theme stylesheet, or `None` when it has no
/// pack. A storage failure is logged and also gives `None`, so pages still
/// render, in the Fish theme.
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
    user: Option<CurrentUser>,
    headers: HeaderMap,
) -> Response {
    let not_found = || StatusCode::NOT_FOUND.into_response();
    let (Ok(account), Some(requested)) = (account.parse::<u64>(), file.strip_suffix(".css")) else {
        return not_found();
    };
    if account == 0 {
        return not_found();
    }
    let account = AccountId(account);
    let member = user.is_some_and(|user| user.account() == account);
    // A stranger's pack and the pages that may show it come from one read,
    // so a pack no page showed is never served to them, however the
    // account's admins change things while the request runs.
    let read = if member {
        actions::account_theme(state.api(), account)
            .await
            .map(|pack| (pack, false))
    } else {
        actions::account_theme_and_shown(state.api(), account).await
    };
    let (pack, shown) = match read {
        Ok((Some(pack), shown)) => (pack, shown),
        Ok((None, _)) => return not_found(),
        Err(error) => return error.into_response(),
    };
    let (css, hash) = compiled(&pack);
    if requested != hash {
        return not_found();
    }
    let Some(cache) = cache(member, shown) else {
        return not_found();
    };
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
        (header::CACHE_CONTROL, HeaderValue::from_static(cache)),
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

/// How to cache a stylesheet, or `None` to refuse it: privately for the
/// account's users, publicly while a published status page shows it.
fn cache(member: bool, shown: bool) -> Option<&'static str> {
    if member {
        Some(PRIVATE_CACHE)
    } else if shown {
        Some(PUBLIC_CACHE)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use uptimefish_core::theme::PRESETS;

    use super::*;

    #[test]
    fn only_members_and_shown_themes_are_served() {
        assert_eq!(cache(true, false), Some(PRIVATE_CACHE));
        assert_eq!(cache(true, true), Some(PRIVATE_CACHE));
        assert_eq!(cache(false, true), Some(PUBLIC_CACHE));
        assert_eq!(cache(false, false), None);
    }

    /// The URL names the text of the stylesheet, not the pack: a release
    /// that writes the same pack differently gets a new URL too.
    #[test]
    fn the_url_changes_with_the_stylesheets_text() {
        let pack = PRESETS[0].pack();
        let (css, hash) = compiled(&pack);
        assert_eq!(hash, hex(&Sha256::digest(css.as_bytes())[..16]));
        assert_ne!(
            hash,
            hex(&Sha256::digest(format!("{css}\n").as_bytes())[..16])
        );
        assert_eq!(url(AccountId(7), &pack), format!("/theme/7/{hash}.css"));
    }

    #[test]
    fn caching_follows_access() {
        assert_eq!(PRIVATE_CACHE, "private, no-cache");
        assert_eq!(PUBLIC_CACHE, "public, max-age=30");
    }
}

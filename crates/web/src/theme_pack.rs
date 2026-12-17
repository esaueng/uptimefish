//! The account's theme pack as a stylesheet.
//!
//! A pack ([`uptimefish_core::theme`]) is compiled to CSS on the server and
//! served at `/theme/{account}/{hash}.css`, where `hash` is taken from the
//! CSS itself. Pages link it after `app.css`: signed-in pages always, and a
//! public status page when its owner turned "Use the account's theme" on
//! and it has the fish look. The URL changes whenever the CSS does, and the
//! Content Security Policy needs no change: it is a same-origin stylesheet,
//! never an inline style.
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
//! back to the Fish look until it reloads.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use sha2::{Digest, Sha256};
use uptimefish_api::auth::CurrentUser;
use uptimefish_api::{ApiError, actions};
use uptimefish_core::theme::ThemePack;
use uptimefish_storage::{AccountId, PageLook};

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
    let pack = match actions::account_theme(state.api(), account).await {
        Ok(Some(pack)) => pack,
        Ok(None) => return not_found(),
        Err(error) => return error.into_response(),
    };
    let (css, hash) = compiled(&pack);
    if requested != hash {
        return not_found();
    }
    let member = user.is_some_and(|user| user.account() == account);
    let mut access = Access {
        member,
        shown: false,
        current: None,
    };
    if !member {
        access.shown = match shown_publicly(&state, account).await {
            Ok(shown) => shown,
            Err(error) => return error.into_response(),
        };
        if access.shown {
            access.current = match actions::account_theme(state.api(), account).await {
                Ok(again) => again.map(|again| compiled(&again).1),
                Err(error) => return error.into_response(),
            };
        }
    }
    let Some(cache) = access.cache(&hash) else {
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

/// What a request for a stylesheet found, beyond the pack it read.
struct Access {
    /// The request is signed in to the stylesheet's account.
    member: bool,
    /// A published status page shows the account's theme.
    shown: bool,
    /// The current pack's hash, read again after `shown`.
    current: Option<String>,
}

impl Access {
    /// How to cache the stylesheet whose hash is `served`, or `None` to
    /// refuse it. The pack and the pages are separate reads, so a stranger
    /// gets it only if the pack is still the current one after the pages
    /// were read: otherwise a pack replaced in between, which no page ever
    /// showed, could be served and cached publicly.
    fn cache(&self, served: &str) -> Option<&'static str> {
        if self.member {
            Some(PRIVATE_CACHE)
        } else if self.shown && self.current.as_deref() == Some(served) {
            Some(PUBLIC_CACHE)
        } else {
            None
        }
    }
}

/// Whether the account has a published status page that shows its theme:
/// one with "Use the account's theme" on and the fish look.
async fn shown_publicly(state: &WebState, account: AccountId) -> Result<bool, ApiError> {
    let pages = state.api().storage().status_pages(account).await?;
    Ok(pages
        .iter()
        .any(|page| page.published && page.use_theme && page.look == PageLook::Fish))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strangers_get_only_a_theme_still_shown_after_the_pages_were_read() {
        let access = |member, shown, current: Option<&str>| Access {
            member,
            shown,
            current: current.map(str::to_owned),
        };
        assert_eq!(access(true, false, None).cache("a"), Some(PRIVATE_CACHE));
        assert_eq!(
            access(false, true, Some("a")).cache("a"),
            Some(PUBLIC_CACHE)
        );
        assert_eq!(access(false, false, Some("a")).cache("a"), None);
        // Replaced (or removed) while the pages were read: pack "a" was read
        // first, then a page was published showing pack "b".
        assert_eq!(access(false, true, Some("b")).cache("a"), None);
        assert_eq!(access(false, true, None).cache("a"), None);
    }

    #[test]
    fn caching_follows_access() {
        assert_eq!(PRIVATE_CACHE, "private, no-cache");
        assert_eq!(PUBLIC_CACHE, "public, max-age=30");
    }
}

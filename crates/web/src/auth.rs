//! Who is signed in, for pages.

use axum::extract::{FromRequestParts, OptionalFromRequestParts};
use axum::http::request::Parts;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use uptimefish_api::auth::{CurrentUser, HTMX_HEADER};
use uptimefish_storage::Role;

use crate::error::WebError;
use crate::state::WebState;
use crate::theme_pack;

/// The signed-in user of a page request. Only a session cookie counts: a
/// request with an API token, or with no valid session, is sent to the login
/// page, with the page it asked for to return to.
///
/// It also carries the URL of the account's theme stylesheet, if it has a
/// theme pack, for the page frame.
#[derive(Debug, Clone)]
pub(crate) struct SignedIn {
    user: CurrentUser,
    theme: Option<String>,
}

impl SignedIn {
    /// The account's theme stylesheet URL, if it has a theme pack.
    pub(crate) fn theme_css(&self) -> Option<&str> {
        self.theme.as_deref()
    }

    /// 403 unless the user may change data.
    pub(crate) fn require_admin(&self) -> Result<(), WebError> {
        Ok(self.user.require(Role::Admin)?)
    }

    /// 403 unless the user is an owner.
    pub(crate) fn require_owner(&self) -> Result<(), WebError> {
        Ok(self.user.require(Role::Owner)?)
    }
}

impl std::ops::Deref for SignedIn {
    type Target = CurrentUser;

    fn deref(&self) -> &CurrentUser {
        &self.user
    }
}

impl FromRequestParts<WebState> for SignedIn {
    type Rejection = Response;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &WebState,
    ) -> Result<Self, Self::Rejection> {
        match <CurrentUser as OptionalFromRequestParts<WebState>>::from_request_parts(parts, state)
            .await
        {
            Ok(Some(user)) if user.is_session() => {
                let theme = theme_pack::link(state, user.account()).await;
                Ok(Self { user, theme })
            }
            Ok(_) => Err(to_login(parts)),
            Err(error) => Err(WebError::from(error).into_response()),
        }
    }
}

/// Sends a signed-out request to the login page: htmx requests with
/// `HX-Redirect`, page loads with a redirect that returns to the page
/// after login.
fn to_login(parts: &Parts) -> Response {
    if is_htmx(&parts.headers) {
        // The page it was asked from, not the part of it that was asked for.
        let page = parts
            .headers
            .get("hx-current-url")
            .and_then(|url| url::Url::parse(url.to_str().ok()?).ok());
        let next = page.as_ref().map_or("/", |url| {
            &url[url::Position::BeforePath..url::Position::AfterQuery]
        });
        let login =
            HeaderValue::from_str(&login_path(next)).unwrap_or(HeaderValue::from_static("/login"));
        return (StatusCode::UNAUTHORIZED, [("hx-redirect", login)]).into_response();
    }
    if parts.method != axum::http::Method::GET {
        return Redirect::to("/login").into_response();
    }
    let next = parts.uri.path_and_query().map_or("/", |path| path.as_str());
    Redirect::to(&login_path(next)).into_response()
}

/// The login page, which leads back to `next`.
fn login_path(next: &str) -> String {
    if next == "/" || next == "/login" || next.starts_with("/login?") {
        return "/login".to_owned();
    }
    let next: String = url::form_urlencoded::byte_serialize(next.as_bytes()).collect();
    format!("/login?next={next}")
}

/// Whether htmx made the request.
pub(crate) fn is_htmx(headers: &HeaderMap) -> bool {
    headers
        .get(HTMX_HEADER)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"true"))
}

/// Where to go after a successful form post. htmx follows `HX-Redirect`
/// with a full page load; other clients get a 303.
///
/// `to` has no fragment: on the page itself htmx would only scroll to it,
/// leaving what was just saved out of sight.
pub(crate) fn see_other(headers: &HeaderMap, to: &str) -> Response {
    debug_assert!(!to.contains('#'), "{to} would not load");
    if is_htmx(headers)
        && let Ok(value) = HeaderValue::from_str(to)
    {
        return (StatusCode::NO_CONTENT, [("hx-redirect", value)]).into_response();
    }
    Redirect::to(to).into_response()
}

/// A path to return to after login: a local path only, never another site
/// (`//evil.example`) or a backslash trick.
pub(crate) fn safe_next(next: Option<&str>) -> &str {
    match next {
        Some(next)
            if next.starts_with('/')
                && !next.starts_with("//")
                && !next.contains('\\')
                && !next.chars().any(char::is_control) =>
        {
            next
        }
        _ => "/",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_paths_stay_local() {
        assert_eq!(
            safe_next(Some("/monitors/3?range=7d")),
            "/monitors/3?range=7d"
        );
        for bad in ["//evil.example", "https://evil.example", "/\\evil", "", "x"] {
            assert_eq!(safe_next(Some(bad)), "/", "{bad:?}");
        }
        assert_eq!(safe_next(None), "/");
    }
}

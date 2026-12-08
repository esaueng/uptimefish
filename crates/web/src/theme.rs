//! The person's chosen theme, look and other small display preferences,
//! read from cookies the page scripts set.
//!
//! `uf_theme` is `light` or `dark`; without it pages follow the system's
//! preference. `uf_look` is `plain` to turn the fish look off; without it
//! signed-in pages use the fish look. Signed-in pages render `data-theme`
//! and `data-look` on `<html>` from them, so there is no flash of the wrong
//! theme and no inline script. Public status pages are cached by shared
//! caches, so they never vary by cookie: their `theme-init.js` applies the
//! theme cookie before first paint instead, and their look is a setting of
//! the page, not the visitor's cookie.
//!
//! The cookies are read once per request by [`layer`], which makes them
//! available to [`Layout`](crate::layout::Layout) through a task-local, so
//! handlers do not pass them around.

use axum::extract::Request;
use axum::http::{HeaderMap, header};
use axum::middleware::Next;
use axum::response::Response;

/// The theme cookie's name.
pub const THEME_COOKIE: &str = "uf_theme";
/// The look cookie's name.
pub const LOOK_COOKIE: &str = "uf_look";
/// The cookie listing collapsed dashboard groups.
pub const COLLAPSED_COOKIE: &str = "uf_collapsed";

/// The display preferences of one request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Prefs {
    /// `Some("light")`, `Some("dark")`, or `None` to follow the system.
    pub theme: Option<&'static str>,
    /// `Some("plain")`, or `None` for the default fish look.
    pub look: Option<&'static str>,
}

tokio::task_local! {
    static PREFS: Prefs;
}

/// Makes the request's preferences available to [`current`] while the
/// request is handled.
pub(crate) async fn layer(request: Request, next: Next) -> Response {
    let prefs = from_headers(request.headers());
    PREFS.scope(prefs, next.run(request)).await
}

/// The preferences of the request being handled; the defaults outside one.
pub(crate) fn current() -> Prefs {
    PREFS.try_with(|prefs| *prefs).unwrap_or_default()
}

/// The preferences a request's cookies choose. Only known values are
/// accepted, so a cookie's text is never echoed into a page.
pub(crate) fn from_headers(headers: &HeaderMap) -> Prefs {
    let theme = match cookie(headers, THEME_COOKIE) {
        Some("light") => Some("light"),
        Some("dark") => Some("dark"),
        _ => None,
    };
    let look = match cookie(headers, LOOK_COOKIE) {
        Some("plain") => Some("plain"),
        _ => None,
    };
    Prefs { theme, look }
}

/// The value of the first cookie called `name`.
pub(crate) fn cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|pair| {
            let (key, value) = pair.trim().split_once('=')?;
            (key == name).then_some(value.trim())
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(cookie: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::COOKIE, HeaderValue::from_str(cookie).unwrap());
        headers
    }

    fn theme(cookie: &str) -> Option<&'static str> {
        from_headers(&headers(cookie)).theme
    }

    fn look(cookie: &str) -> Option<&'static str> {
        from_headers(&headers(cookie)).look
    }

    #[test]
    fn themes_from_cookies() {
        assert_eq!(theme("uf_theme=light"), Some("light"));
        assert_eq!(theme("a=b; uf_theme=dark; c=d"), Some("dark"));
        assert_eq!(theme("uf_theme=\"><script>"), None);
        assert_eq!(theme("xuf_theme=light"), None);
        assert_eq!(theme("uw_theme=light"), None, "the old name is gone");
        assert_eq!(from_headers(&HeaderMap::new()), Prefs::default());
        assert_eq!(current(), Prefs::default(), "outside a request");
    }

    #[test]
    fn looks_from_cookies() {
        assert_eq!(look("uf_look=plain"), Some("plain"));
        assert_eq!(
            from_headers(&headers("uf_theme=light; uf_look=plain")),
            Prefs {
                theme: Some("light"),
                look: Some("plain"),
            }
        );
        // Fish is the default, so only `plain` is ever stored.
        assert_eq!(look("uf_look=fish"), None);
        assert_eq!(look("uf_look=\"><script>"), None);
        assert_eq!(look("xuf_look=plain"), None);
    }
}

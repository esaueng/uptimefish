//! The person's chosen theme and other small display preferences, read
//! from cookies the page scripts set.
//!
//! `uw_theme` is `light` or `dark`; without it pages follow the system's
//! preference. Signed-in pages render `data-theme` on `<html>` from it, so
//! there is no flash of the wrong theme and no inline script. Public status
//! pages are cached by shared caches, so they never vary by cookie: their
//! `theme-init.js` applies the cookie before first paint instead.
//!
//! The cookie is read once per request by [`layer`], which makes it
//! available to [`Layout`](crate::layout::Layout) through a task-local, so
//! handlers do not pass it around.

use axum::extract::Request;
use axum::http::{HeaderMap, header};
use axum::middleware::Next;
use axum::response::Response;

/// The theme cookie's name.
pub const THEME_COOKIE: &str = "uw_theme";
/// The cookie listing collapsed dashboard groups.
pub const COLLAPSED_COOKIE: &str = "uw_collapsed";

tokio::task_local! {
    static THEME: Option<&'static str>;
}

/// Makes the request's theme available to [`current`] while the request
/// is handled.
pub(crate) async fn layer(request: Request, next: Next) -> Response {
    let theme = from_headers(request.headers());
    THEME.scope(theme, next.run(request)).await
}

/// The theme of the request being handled: `Some("light")`,
/// `Some("dark")`, or `None` to follow the system.
pub(crate) fn current() -> Option<&'static str> {
    THEME.try_with(|theme| *theme).ok().flatten()
}

/// The theme a request's cookies choose.
pub(crate) fn from_headers(headers: &HeaderMap) -> Option<&'static str> {
    match cookie(headers, THEME_COOKIE)? {
        "light" => Some("light"),
        "dark" => Some("dark"),
        _ => None,
    }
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

    #[test]
    fn themes_from_cookies() {
        assert_eq!(from_headers(&headers("uw_theme=light")), Some("light"));
        assert_eq!(
            from_headers(&headers("a=b; uw_theme=dark; c=d")),
            Some("dark")
        );
        assert_eq!(from_headers(&headers("uw_theme=\"><script>")), None);
        assert_eq!(from_headers(&headers("xuw_theme=light")), None);
        assert_eq!(from_headers(&HeaderMap::new()), None);
        assert_eq!(current(), None, "outside a request");
    }
}

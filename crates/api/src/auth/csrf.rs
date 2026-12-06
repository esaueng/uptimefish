//! Cross-site request forgery protection for cookie-authenticated requests.
//!
//! A browser attaches the session cookie to any request to this site,
//! including one a hostile page triggers. `SameSite=Lax` already keeps the
//! cookie off cross-site POSTs in current browsers; two checks make that not
//! the only defence:
//!
//! 1. **A custom header.** The request must carry `X-UptimeWorker-CSRF` with
//!    any non-empty value, or `HX-Request: true`, which htmx adds to every
//!    request it makes. An HTML form cannot set headers, and a cross-origin
//!    script needs a CORS preflight to, which this API never approves.
//! 2. **The origin.** If the browser says where the request came from, in
//!    `Origin` or else `Referer`, that must be the base URL's origin or the
//!    origin the request was sent to (its `Host`). `Sec-Fetch-Site`, when
//!    present, must be `same-origin` or `none`.
//!
//! Requests with an `Authorization` header skip this: browsers never add
//! that header by themselves, so it is proof the caller chose to send it.

use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use url::Url;

use crate::config::ApiConfig;
use crate::error::ApiError;
use crate::state::ApiState;

/// The custom header a cookie-authenticated, state-changing request must
/// send. Any non-empty value works; htmx pages can send it with
/// `hx-headers='{"X-UptimeWorker-CSRF": "1"}'`, or rely on [`HTMX_HEADER`].
pub const CSRF_HEADER: &str = "x-uptimeworker-csrf";
/// htmx's request header, accepted in place of [`CSRF_HEADER`] when `true`.
pub const HTMX_HEADER: &str = "hx-request";

/// Checks a state-changing request that is not bearer-authenticated.
pub fn check_csrf(config: &ApiConfig, headers: &HeaderMap) -> Result<(), ApiError> {
    let custom = headers
        .get(CSRF_HEADER)
        .is_some_and(|value| !value.is_empty())
        || headers
            .get(HTMX_HEADER)
            .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"true"));
    if !custom {
        return Err(csrf_error("missing the X-UptimeWorker-CSRF header"));
    }
    if let Some(site) = headers.get("sec-fetch-site")
        && !matches!(site.as_bytes(), b"same-origin" | b"none")
    {
        return Err(csrf_error("cross-site requests are not allowed"));
    }
    let source = headers
        .get(header::ORIGIN)
        .or_else(|| headers.get(header::REFERER));
    if let Some(source) = source {
        let allowed = source
            .to_str()
            .ok()
            .and_then(|value| Url::parse(value).ok())
            .is_some_and(|url| same_origin(config, headers, &url));
        if !allowed {
            return Err(csrf_error("the request origin is not allowed"));
        }
    }
    Ok(())
}

/// Whether `url` (an `Origin` or `Referer`) is this site.
fn same_origin(config: &ApiConfig, headers: &HeaderMap, url: &Url) -> bool {
    let origin = url.origin();
    if !origin.is_tuple() {
        // An opaque origin such as `null`, from a sandboxed frame or a file.
        return false;
    }
    let origin = origin.ascii_serialization();
    if origin == config.origin() {
        return true;
    }
    // Reached under another name, such as the server's IP address on a LAN.
    // The browser sets Host to where it sent the request, which a hostile
    // page cannot change.
    let host = headers.get(header::HOST).and_then(|h| h.to_str().ok());
    let authority = origin.split_once("://").map(|(_, authority)| authority);
    host.is_some_and(|host| Some(host.to_ascii_lowercase().as_str()) == authority)
}

fn csrf_error(message: &'static str) -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, "csrf", message)
}

/// Middleware that applies [`check_csrf`] to unsafe requests without an
/// `Authorization` header.
pub(crate) async fn csrf_layer(
    State(state): State<ApiState>,
    request: Request,
    next: Next,
) -> Response {
    if !request.method().is_safe()
        && !request.headers().contains_key(header::AUTHORIZATION)
        && let Err(error) = check_csrf(state.config(), request.headers())
    {
        return error.into_response();
    }
    next.run(request).await
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn config() -> ApiConfig {
        ApiConfig::new(Url::parse("https://uptime.example").unwrap())
    }

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, HeaderValue::from_static(value));
        }
        map
    }

    #[test]
    fn needs_the_custom_header() {
        let config = config();
        assert!(check_csrf(&config, &headers(&[])).is_err());
        assert!(check_csrf(&config, &headers(&[(CSRF_HEADER, "1")])).is_ok());
        assert!(check_csrf(&config, &headers(&[(HTMX_HEADER, "true")])).is_ok());
        assert!(check_csrf(&config, &headers(&[(HTMX_HEADER, "false")])).is_err());
    }

    #[test]
    fn checks_origin_referer_and_fetch_site() {
        let config = config();
        let ok = |pairs: &[(&'static str, &'static str)]| {
            let mut all = pairs.to_vec();
            all.push((CSRF_HEADER, "1"));
            check_csrf(&config, &headers(&all)).is_ok()
        };
        assert!(ok(&[("origin", "https://uptime.example")]));
        assert!(!ok(&[("origin", "https://evil.example")]));
        assert!(!ok(&[("origin", "http://uptime.example")]));
        assert!(!ok(&[("origin", "null")]));
        assert!(ok(&[("referer", "https://uptime.example/monitors")]));
        assert!(!ok(&[("referer", "https://evil.example/")]));
        assert!(ok(&[
            ("origin", "http://10.0.0.2:8080"),
            ("host", "10.0.0.2:8080")
        ]));
        assert!(!ok(&[
            ("origin", "http://10.0.0.2:8080"),
            ("host", "10.0.0.3:8080")
        ]));
        assert!(ok(&[("sec-fetch-site", "same-origin")]));
        assert!(!ok(&[("sec-fetch-site", "same-site")]));
        assert!(!ok(&[("sec-fetch-site", "cross-site")]));
    }
}

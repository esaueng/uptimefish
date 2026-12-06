//! Response headers and CSRF checks for every web route.

use axum::extract::{Request, State};
use axum::http::{HeaderValue, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use uptimeworker_api::auth::check_csrf;

use crate::error::WebError;
use crate::pages::subscriptions::is_public_post;
use crate::state::WebState;

/// The Content Security Policy on every response. Scripts, styles and
/// images load from this origin only (images also from `data:` URLs), and
/// nothing inline runs: no `<script>` blocks, `style` attributes or event
/// handler attributes. htmx is configured by a `<meta>` tag and charts are
/// started by a static script, so pages need none. Pages cannot be framed.
pub const CONTENT_SECURITY_POLICY: &str = "default-src 'self'; script-src 'self'; \
    style-src 'self'; img-src 'self' data:; frame-ancestors 'none'";

/// Adds the security headers, and `Cache-Control: no-store` to responses
/// that did not choose their own caching: signed-in pages hold one
/// account's data and must not be kept by browsers or proxies.
pub(crate) async fn headers(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CONTENT_SECURITY_POLICY),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    if !headers.contains_key(header::CACHE_CONTROL) {
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    response
}

/// Refuses state-changing requests that fail the API's CSRF check, with an
/// HTML 403. Unlike the API, a bearer token does not exempt a request,
/// because web routes only accept session cookies. The visitors' email
/// subscription routes are exempt: they use no session (see
/// [`subscriptions`](crate::pages::subscriptions)).
pub(crate) async fn csrf_layer(
    State(state): State<WebState>,
    request: Request,
    next: Next,
) -> Response {
    if !request.method().is_safe()
        && !is_public_post(request.uri().path())
        && let Err(error) = check_csrf(state.api().config(), request.headers())
    {
        return WebError::from(error).into_response();
    }
    next.run(request).await
}

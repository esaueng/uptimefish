//! The HTTP application: the API, the web dashboard and status pages, the
//! readiness probe, and the middleware around them.
//!
//! Every request gets an `x-request-id` (a client's own is kept), echoed in
//! the response and recorded on its log span. Spans name the matched route,
//! such as `/ping/{token}`, never the raw path, which can carry a ping
//! token. Panics in handlers become 500s. Only static assets (scripts,
//! styles, SVG) are compressed: API and page responses can hold secrets
//! next to text an attacker controls, which compression would leak
//! (BREACH). A client that accepts no encoding the server offers gets an
//! uncompressed response rather than a 406, so a request that refuses gzip
//! and identity still learns whether its change was applied.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::extract::{MatchedPath, State};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;
use tokio_util::sync::CancellationToken;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;
use tower_http::compression::predicate::{DefaultPredicate, Predicate};
use tower_http::request_id::{
    MakeRequestId, PropagateRequestIdLayer, RequestId, SetRequestIdLayer,
};
use tower_http::trace::TraceLayer;
use uptimefish_api::ApiState;
use uptimefish_engine::EngineHandle;
use uptimefish_storage::Storage;
use uptimefish_web::WebState;

/// How long the readiness probe waits for storage.
const STORAGE_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// What the readiness probe reports on.
#[derive(Clone)]
pub struct Health {
    pub storage: Arc<dyn Storage>,
    pub engine: EngineHandle,
    /// True while the engine runs.
    pub engine_running: Arc<AtomicBool>,
    /// Cancelled once shutdown starts.
    pub shutdown: CancellationToken,
}

/// The whole application.
pub fn router(api: ApiState, health: Health) -> Router {
    let readyz = Router::new()
        .route("/readyz", get(readyz))
        .with_state(health);
    let web = uptimefish_web::router(WebState::new(api.clone()));
    uptimefish_api::router(api)
        .merge(web)
        .merge(readyz)
        .layer(CompressionLayer::new().compress_when(DefaultPredicate::new().and(is_asset)))
        .layer(axum::middleware::map_request(identity_unless_gzip))
        .layer(CatchPanicLayer::new())
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(TraceLayer::new_for_http().make_span_with(span_for))
        .layer(SetRequestIdLayer::x_request_id(RandomRequestId))
}

/// `GET /readyz`: 200 when storage answers and the engine runs, else 503.
/// Reports no secrets.
async fn readyz(State(health): State<Health>) -> Response {
    let storage = tokio::time::timeout(STORAGE_PROBE_TIMEOUT, health.storage.count_users()).await;
    let storage_ok = matches!(storage, Ok(Ok(_)));
    let engine_running = health.engine_running.load(Ordering::Relaxed);
    let stopping = health.shutdown.is_cancelled();
    let ready = storage_ok && engine_running && !stopping;
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let body = json!({
        "status": if ready { "ready" } else if stopping { "stopping" } else { "unavailable" },
        "version": env!("CARGO_PKG_VERSION"),
        "storage": { "reachable": storage_ok },
        "engine": { "running": engine_running, "stats": health.engine.stats() },
    });
    (
        status,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(body),
    )
        .into_response()
}

/// A request's log span: method, matched route and request id.
fn span_for<B>(request: &Request<B>) -> tracing::Span {
    let route = request
        .extensions()
        .get::<MatchedPath>()
        .map_or("unmatched", MatchedPath::as_str);
    let id = request
        .extensions()
        .get::<RequestId>()
        .and_then(|id| id.header_value().to_str().ok())
        .unwrap_or("-");
    tracing::info_span!("request", method = %request.method(), route, request_id = id)
}

/// Compresses scripts, styles and SVG only.
fn is_asset(
    _status: StatusCode,
    _version: axum::http::Version,
    headers: &HeaderMap,
    _extensions: &axum::http::Extensions,
) -> bool {
    let Some(content_type) = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let essence = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    matches!(
        essence.as_str(),
        "text/css" | "text/javascript" | "application/javascript" | "image/svg+xml"
    )
}

/// Drops `Accept-Encoding` unless it accepts gzip, the only encoding the
/// server offers, so the compression layer falls back to an uncompressed
/// response. Without this, tower-http answers 406 when a client refuses both
/// gzip and identity, after the handler has already run: a delete would
/// succeed but report failure.
async fn identity_unless_gzip<B>(mut request: Request<B>) -> Request<B> {
    let values: Option<Vec<&str>> = request
        .headers()
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .map(|value| value.to_str().ok())
        .collect();
    if !values.is_some_and(|values| accepts_gzip(values.into_iter())) {
        request.headers_mut().remove(header::ACCEPT_ENCODING);
    }
    request
}

/// Whether `Accept-Encoding` values accept gzip with a non-zero quality:
/// an explicit `gzip` (or `x-gzip`) entry decides, else a `*` entry, else no.
fn accepts_gzip<'a>(values: impl Iterator<Item = &'a str>) -> bool {
    let mut gzip = None;
    let mut wildcard = None;
    for entry in values.flat_map(|value| value.split(',')) {
        let mut parts = entry.split(';');
        let coding = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
        let mut quality = Some(true);
        for param in parts {
            if let Some((name, value)) = param.split_once('=')
                && name.trim().eq_ignore_ascii_case("q")
            {
                quality = value.trim().parse::<f32>().ok().map(|q| q > 0.0);
            }
        }
        let Some(positive) = quality else { continue };
        match coding.as_str() {
            "gzip" | "x-gzip" => gzip = Some(gzip.unwrap_or(false) || positive),
            "*" => wildcard = Some(positive),
            _ => {}
        }
    }
    gzip.or(wildcard).unwrap_or(false)
}

/// 128 random bits, as hex.
#[derive(Debug, Clone, Copy)]
struct RandomRequestId;

impl MakeRequestId for RandomRequestId {
    fn make_request_id<B>(&mut self, _request: &Request<B>) -> Option<RequestId> {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).ok()?;
        let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        HeaderValue::from_str(&hex).ok().map(RequestId::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_assets_are_compressed() {
        let with = |value: &'static str| {
            let mut headers = HeaderMap::new();
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(value));
            is_asset(
                StatusCode::OK,
                axum::http::Version::HTTP_11,
                &headers,
                &axum::http::Extensions::new(),
            )
        };
        assert!(with("text/javascript; charset=utf-8"));
        assert!(with("text/css"));
        assert!(with("image/svg+xml"));
        assert!(!with("application/json"));
        assert!(!with("text/html; charset=utf-8"));
        assert!(!with("text/plain"));
    }

    #[test]
    fn gzip_acceptance_follows_quality_values() {
        let accepts = |value: &str| accepts_gzip(std::iter::once(value));
        assert!(accepts("gzip"));
        assert!(accepts("br, gzip;q=0.5"));
        assert!(accepts("X-GZIP"));
        assert!(accepts("*"));
        assert!(accepts("identity;q=0, *;q=0.1"));
        assert!(!accepts(""));
        assert!(!accepts("identity"));
        assert!(!accepts("identity;q=0"));
        assert!(!accepts("gzip;q=0"));
        assert!(!accepts("gzip;q=0, *"));
        assert!(!accepts("*;q=0"));
        assert!(!accepts("br"));
        assert!(!accepts("gzip;q=nonsense"));
    }

    #[test]
    fn request_ids_are_random_hex() {
        let request = Request::new(());
        let a = RandomRequestId.make_request_id(&request).unwrap();
        let b = RandomRequestId.make_request_id(&request).unwrap();
        assert_ne!(a.header_value(), b.header_value());
        assert_eq!(a.header_value().len(), 32);
    }
}

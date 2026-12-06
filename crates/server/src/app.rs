//! The HTTP application: the API, the web dashboard and status pages, the
//! readiness probe, and the middleware around them.
//!
//! Every request gets an `x-request-id` (a client's own is kept), echoed in
//! the response and recorded on its log span. Spans name the matched route,
//! such as `/ping/{token}`, never the raw path, which can carry a ping
//! token. Panics in handlers become 500s. Only static assets (scripts,
//! styles, SVG) are compressed: API and page responses can hold secrets
//! next to text an attacker controls, which compression would leak
//! (BREACH).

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
use uptimeworker_api::ApiState;
use uptimeworker_engine::EngineHandle;
use uptimeworker_storage::Storage;
use uptimeworker_web::WebState;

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
    let web = uptimeworker_web::router(WebState::new(api.clone()));
    uptimeworker_api::router(api)
        .merge(web)
        .merge(readyz)
        .layer(CompressionLayer::new().compress_when(DefaultPredicate::new().and(is_asset)))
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
    fn request_ids_are_random_hex() {
        let request = Request::new(());
        let a = RandomRequestId.make_request_id(&request).unwrap();
        let b = RandomRequestId.make_request_id(&request).unwrap();
        assert_ne!(a.header_value(), b.header_value());
        assert_eq!(a.header_value().len(), 32);
    }
}

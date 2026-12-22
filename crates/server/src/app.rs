//! The HTTP application: the API, the web dashboard and status pages, the
//! readiness probe, and the middleware around them.
//!
//! Every request gets an `x-request-id` (a client's own is kept), echoed in
//! the response and recorded on its log span. Spans name the matched route,
//! such as `/ping/{token}`, never the raw path, which can carry a ping
//! token. Panics in handlers become 500s. Only what holds no secrets is
//! compressed: static assets (scripts, styles, SVG) here, and public status
//! pages by the web crate, which compresses each built page once. API and
//! signed-in page responses can hold secrets next to text an attacker
//! controls, which compression would leak (BREACH). Compression negotiation
//! only sees the routes of those two, so a request that refuses every
//! encoding can't turn a handled write into a 406.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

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
use uptimefish_core::Timestamp;
use uptimefish_storage::Storage;
use uptimefish_web::WebState;

use crate::events::CurrentEngine;
use crate::witness::{Lease, Role, WitnessState};

/// How long the readiness probe waits for storage.
pub(crate) const STORAGE_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// What the readiness probe reports on.
#[derive(Clone)]
pub struct Health {
    pub storage: Arc<dyn Storage>,
    /// The engine that runs now, or ran last.
    pub engine: CurrentEngine,
    /// Cancelled once shutdown starts.
    pub shutdown: CancellationToken,
    /// Whether an `[smtp]` server is configured, so email channels can send.
    pub email_configured: bool,
    /// When the server started, by the wall clock.
    pub started_at: Timestamp,
    /// When the server started, for its uptime.
    pub started: Instant,
    /// The alert lease as the witness client last saw it, when a
    /// `[witness]` section is configured.
    pub witness: Option<watch::Receiver<WitnessState>>,
}

/// The whole application.
pub fn router(api: ApiState, health: Health) -> Router {
    server_router(default_routes(api), health, false)
}

pub(crate) fn default_routes(api: ApiState) -> Router {
    let web = uptimefish_web::router(WebState::new(api.clone()));
    uptimefish_api::router(api).merge(web)
}

pub(crate) fn server_router(routes: Router, health: Health, wait_for_primary: bool) -> Router {
    let storage = health.storage.clone();
    let journal = health.engine.journal.clone();
    let readyz = Router::new()
        .route("/readyz", get(readyz))
        .with_state(health);
    let routes = routes.merge(readyz);
    with_middleware(if wait_for_primary {
        until_primary_ready(routes, storage, journal)
    } else {
        routes
    })
}

/// Before the first verified primary read, even routes that do not
/// normally touch storage must not advertise a working application.
/// Keep liveness and the detailed readiness probe available throughout.
fn until_primary_ready(
    app: Router,
    storage: Arc<dyn Storage>,
    journal: crate::degraded::activation::Gate,
) -> Router {
    let ready = Arc::new(tokio::sync::OnceCell::new());
    app.layer(axum::middleware::from_fn(
        move |request: axum::extract::Request, next: axum::middleware::Next| {
            let journal = journal.clone();
            let ready = ready.clone();
            let storage = storage.clone();
            async move {
                if !matches!(request.uri().path(), "/healthz" | "/readyz") && ready.get().is_none()
                {
                    let probe = ready.get_or_try_init(|| async {
                        storage
                            .default_account()
                            .await?
                            .map(|_| ())
                            .ok_or(uptimefish_storage::StorageError::NotFound)
                    });
                    if !matches!(
                        tokio::time::timeout(STORAGE_PROBE_TIMEOUT, probe).await,
                        Ok(Ok(_))
                    ) {
                        return (
                            StatusCode::SERVICE_UNAVAILABLE,
                            [(header::CACHE_CONTROL, "no-store")],
                        )
                            .into_response();
                    }
                }
                if !matches!(request.uri().path(), "/healthz" | "/readyz") && journal.pending() {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        [(header::CACHE_CONTROL, "no-store")],
                    )
                        .into_response();
                }
                next.run(request).await
            }
        },
    ))
}

/// Request ids, request spans, panic recovery and asset compression around
/// `app`, as described above; `uptimefish demo` uses them too.
pub(crate) fn with_middleware(app: Router) -> Router {
    app.layer(CompressionLayer::new().compress_when(DefaultPredicate::new().and(is_asset)))
        .layer(axum::middleware::map_request(negotiate_public_only))
        .layer(CatchPanicLayer::new())
        .layer(PropagateRequestIdLayer::x_request_id())
        .layer(TraceLayer::new_for_http().make_span_with(span_for))
        .layer(SetRequestIdLayer::x_request_id(RandomRequestId))
}

/// `GET /readyz`: 200 when storage answers and the node does its part,
/// else 503. An active node does its part while its engine schedules
/// checks, which it does once it has loaded its monitors; a passive
/// one while its witness client runs; a starting one not yet. Also reports
/// the node's role and how the parts are doing: the database's response
/// time, the engine's counters and when checks and notifications last ran,
/// whether email is set up, the alert lease as the witness client last
/// saw it, and, with a peer, what the other node last said. Reports no
/// secrets, settings or error text, so it is safe to leave public.
async fn readyz(State(health): State<Health>) -> Response {
    let probe = Instant::now();
    let storage = tokio::time::timeout(STORAGE_PROBE_TIMEOUT, health.storage.count_users()).await;
    let storage_ok = matches!(storage, Ok(Ok(_)));
    let latency_ms =
        storage_ok.then(|| u64::try_from(probe.elapsed().as_millis()).unwrap_or(u64::MAX));
    let engine_running = health.engine.scheduling();
    let stopping = health.shutdown.is_cancelled();
    let role = health.witness.as_ref().map_or(Role::Active, |rx| {
        let state = rx.borrow();
        let now = Instant::now();
        state.engine_role(
            now,
            health.engine.checking(),
            health.engine.contact.until(now).is_some(),
        )
    });
    let doing_its_part = match role {
        Role::Active | Role::ActiveWithoutLease => engine_running,
        // The witness client stops only at shutdown, or if it fails.
        Role::Passive => health
            .witness
            .as_ref()
            .is_some_and(|witness| witness.has_changed().is_ok()),
        Role::Starting => false,
    };
    let journal = health.engine.journal.pending();
    let ready = storage_ok && doing_its_part && !stopping && !journal;
    let status = if ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let stats = health.engine.stats();
    let mut body = json!({
        "status": if ready { "ready" } else if stopping { "stopping" } else { "unavailable" },
        "role": if journal && engine_running { "degraded" } else { role.as_str() },
        "version": env!("CARGO_PKG_VERSION"),
        "started_at": health.started_at,
        "uptime_seconds": health.started.elapsed().as_secs(),
        "storage": { "reachable": storage_ok, "latency_ms": latency_ms },
        "engine": { "running": engine_running, "stats": stats },
        "email": {
            "configured": health.email_configured,
            "sent": stats.emails_sent,
            "failures": stats.email_failures,
            "last_sent_at": stats.last_email_at,
            "last_failure_at": stats.last_email_failure_at,
        },
        "witness": witness_view(health.witness.as_ref()),
    });
    if let Some(peer) = peer_view(health.witness.as_ref()) {
        body["peer"] = peer;
    }
    (
        status,
        [(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
        Json(body),
    )
        .into_response()
}

/// The witness section of `/readyz`. `lease` is `held` while this node may
/// send alerts, `lapsed` once that time has run out with no answer from the
/// witness, `not_held` when the witness refused, and `unknown` before its
/// first definite answer.
fn witness_view(witness: Option<&watch::Receiver<WitnessState>>) -> serde_json::Value {
    let Some(witness) = witness else {
        return json!({ "configured": false, "reachable": null, "lease": null });
    };
    let state = *witness.borrow();
    let lease = match state.lease {
        Lease::Unknown => "unknown",
        Lease::NotHeld => "not_held",
        Lease::Held { until, .. } if Instant::now() < until => "held",
        Lease::Held { .. } => "lapsed",
    };
    json!({ "configured": true, "reachable": state.reachable, "lease": lease })
}

/// The peer section of `/readyz`, with a peer: whether the other node
/// answered the last question, and whether it said it was sending in the
/// last answer it gave; each `null` before the first.
fn peer_view(witness: Option<&watch::Receiver<WitnessState>>) -> Option<serde_json::Value> {
    let peer = witness?.borrow().peer?;
    Some(json!({
        "configured": true,
        "reachable": peer.reachable,
        "last_seen_sending": peer.last_seen_sending,
    }))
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

/// Drops `Accept-Encoding` from every request that didn't match the asset
/// route or one that serves public status pages (`/` does at a custom
/// hostname; the dashboard there stays uncompressed, as [`is_asset`] sees
/// to). tower-http 0.7 answers 406 when a request refuses every encoding
/// offered, and does so after the handler has run: without this, a delete
/// sent with `Accept-Encoding: identity;q=0` would succeed but report
/// failure. Paths under `/assets/` that fall through to the dashboard's 404
/// page have no matched route, so they keep their 404. The routes kept
/// answer GET only, for which a 406 is harmless.
async fn negotiate_public_only<B>(mut request: Request<B>) -> Request<B> {
    let public = request
        .extensions()
        .get::<MatchedPath>()
        .is_some_and(|path| {
            matches!(
                path.as_str(),
                uptimefish_web::assets::ROUTE | uptimefish_web::STATUS_PAGE_ROUTE | "/"
            )
        });
    if !public {
        request.headers_mut().remove(header::ACCEPT_ENCODING);
    }
    request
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
    fn the_witness_section_names_each_lease_state() {
        let view = |lease, reachable| {
            let (_tx, rx) = watch::channel(WitnessState {
                lease,
                reachable,
                takeover_at: None,
                ..WitnessState::START
            });
            witness_view(Some(&rx))
        };
        let now = Instant::now();
        let hour = Duration::from_secs(3600);
        assert_eq!(
            witness_view(None),
            json!({"configured": false, "reachable": null, "lease": null})
        );
        assert_eq!(
            view(Lease::Unknown, None),
            json!({"configured": true, "reachable": null, "lease": "unknown"})
        );
        assert_eq!(
            view(Lease::NotHeld, Some(true)),
            json!({"configured": true, "reachable": true, "lease": "not_held"})
        );
        assert_eq!(
            view(
                Lease::Held {
                    epoch: 3,
                    until: now + hour
                },
                Some(true)
            ),
            json!({"configured": true, "reachable": true, "lease": "held"})
        );
        let past = now.checked_sub(Duration::from_secs(1)).unwrap_or(now);
        assert_eq!(
            view(
                Lease::Held {
                    epoch: 3,
                    until: past
                },
                Some(false)
            ),
            json!({"configured": true, "reachable": false, "lease": "lapsed"})
        );
    }

    #[test]
    fn the_peer_section_is_there_only_with_a_peer() {
        use crate::witness::{Node, PeerState};

        assert_eq!(peer_view(None), None);
        let (_tx, rx) = watch::channel(WitnessState::START);
        assert_eq!(peer_view(Some(&rx)), None);
        let (tx, rx) = watch::channel(WitnessState {
            peer: Some(PeerState::new(Node::B)),
            ..WitnessState::START
        });
        assert_eq!(
            peer_view(Some(&rx)),
            Some(json!({"configured": true, "reachable": null, "last_seen_sending": null}))
        );
        tx.send_modify(|state| {
            let peer = state.peer.as_mut().unwrap();
            peer.reachable = Some(false);
            peer.last_seen_sending = Some(true);
        });
        assert_eq!(
            peer_view(Some(&rx)),
            Some(json!({"configured": true, "reachable": false, "last_seen_sending": true}))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_lease_lapses_at_its_deadline() {
        let until = Instant::now() + Duration::from_secs(10);
        let (_tx, rx) = watch::channel(WitnessState {
            lease: Lease::Held { epoch: 3, until },
            reachable: Some(true),
            takeover_at: None,
            ..WitnessState::START
        });
        assert_eq!(witness_view(Some(&rx))["lease"], "held");
        tokio::time::advance(Duration::from_millis(9_999)).await;
        assert_eq!(witness_view(Some(&rx))["lease"], "held");
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(witness_view(Some(&rx))["lease"], "lapsed");
    }

    /// A probe over an empty in-memory database, with or without a
    /// witness state, and an engine that schedules checks or one that has
    /// not started to.
    async fn probe(
        witness: Option<WitnessState>,
        engine_running: bool,
    ) -> (StatusCode, serde_json::Value) {
        probe_mode(witness, engine_running, false).await
    }

    async fn probe_mode(
        witness: Option<WitnessState>,
        engine_running: bool,
        journal: bool,
    ) -> (StatusCode, serde_json::Value) {
        let store = uptimefish_storage::SqliteStore::open_in_memory()
            .await
            .unwrap();
        let (tx, rx) = watch::channel(witness.unwrap_or(WitnessState::START));
        let engine = crate::events::test_engine().await;
        let (_checking, rx_checking) = watch::channel(engine_running);
        let current = CurrentEngine::supervised(rx_checking);
        if journal {
            current.journal.block();
        }
        current.set(engine.handle());
        let stop = CancellationToken::new();
        let run = engine_running.then(|| tokio::spawn(engine.run(stop.clone())));
        if run.is_some() {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !current.scheduling() {
                assert!(Instant::now() < deadline, "never started");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
        let health = Health {
            storage: crate::database::Database::Sqlite(store).storage(),
            engine: current,
            shutdown: CancellationToken::new(),
            email_configured: false,
            started_at: Timestamp::from_unix_millis(1_000),
            started: Instant::now(),
            witness: witness.map(|_| rx),
        };
        let response = readyz(State(health)).await;
        drop(tx);
        stop.cancel();
        if let Some(run) = run {
            run.await.unwrap().unwrap();
        }
        let status = response.status();
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        (status, serde_json::from_slice(&body).unwrap())
    }

    #[tokio::test]
    async fn standby_monitoring_does_not_advertise_primary_readiness() {
        let (status, body) = probe_mode(None, true, true).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["role"], "degraded");
        assert_eq!(body["engine"]["running"], true);
        assert_eq!(body["storage"]["reachable"], true);
    }

    #[tokio::test]
    async fn readyz_reports_the_role_and_a_passive_node_is_ready() {
        let hour = Duration::from_secs(3600);
        let held = WitnessState {
            lease: Lease::Held {
                epoch: 3,
                until: Instant::now() + hour,
            },
            reachable: Some(true),
            takeover_at: None,
            ..WitnessState::START
        };
        let refused = WitnessState {
            lease: Lease::NotHeld,
            reachable: Some(true),
            takeover_at: None,
            ..WitnessState::START
        };

        // Without a witness, as before, with the role added.
        let (status, body) = probe(None, true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["status"], "ready");
        assert_eq!(body["role"], "active");
        assert_eq!(body["engine"]["running"], true);
        assert_eq!(body["storage"]["reachable"], true);
        assert_eq!(body["engine"]["stats"]["checks_completed"], 0);
        assert_eq!(body["email"]["configured"], false);
        assert_eq!(body["witness"]["configured"], false);
        assert!(body.get("peer").is_none(), "{body}");
        let (status, body) = probe(None, false).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["status"], "unavailable");

        // Holding the lease: ready once the engine schedules checks, not
        // while it is still loading.
        let (status, body) = probe(Some(held), true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["role"], "active");
        assert_eq!(body["engine"]["running"], true);
        assert_eq!(body["witness"]["lease"], "held");
        let (status, _) = probe(Some(held), false).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

        // Passive: ready with no engine, while the witness client runs.
        let (status, body) = probe(Some(refused), false).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "ready");
        assert_eq!(body["role"], "passive");
        assert_eq!(body["engine"]["running"], false);
        assert_eq!(body["witness"]["lease"], "not_held");

        // After losing its grant, idle B yields while A still answers.
        let idle_b = WitnessState {
            lease: Lease::Held {
                epoch: 3,
                until: Instant::now(),
            },
            reachable: Some(false),
            peer: Some(crate::witness::PeerState {
                seen: crate::witness::Seen::Answered(crate::witness::peer::Answer {
                    sending: false,
                    holds_lease: false,
                    epoch: None,
                    ready: false,
                    witness_reachable: false,
                }),
                ..crate::witness::PeerState::new(crate::witness::Node::B)
            }),
            ..WitnessState::START
        };
        let (status, body) = probe(Some(idle_b), false).await;
        assert_eq!(body["role"], "passive");
        assert_eq!(status, StatusCode::OK);
        let (status, body) = probe(Some(idle_b), true).await;
        assert_eq!(body["role"], "active_without_lease");
        assert_eq!(status, StatusCode::OK);

        // Starting: not ready yet.
        let (status, body) = probe(Some(WitnessState::START), false).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["role"], "starting");

        // Active without the lease: ready while the engine runs.
        let cut_off = WitnessState {
            lease: Lease::Unknown,
            reachable: Some(false),
            takeover_at: Some(Instant::now()),
            ..WitnessState::START
        };
        let (status, body) = probe(Some(cut_off), true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["role"], "active_without_lease");
    }

    #[tokio::test]
    async fn a_passive_node_whose_witness_client_stopped_is_not_ready() {
        let store = uptimefish_storage::SqliteStore::open_in_memory()
            .await
            .unwrap();
        let (tx, rx) = watch::channel(WitnessState {
            lease: Lease::NotHeld,
            reachable: Some(true),
            takeover_at: None,
            ..WitnessState::START
        });
        drop(tx);
        let health = Health {
            storage: crate::database::Database::Sqlite(store).storage(),
            engine: CurrentEngine::default(),
            shutdown: CancellationToken::new(),
            email_configured: false,
            started_at: Timestamp::from_unix_millis(1_000),
            started: Instant::now(),
            witness: Some(rx),
        };
        let response = readyz(State(health)).await;
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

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

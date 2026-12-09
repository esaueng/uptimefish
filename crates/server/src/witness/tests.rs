//! The client against a scripted witness on a local port, in real time with
//! short timings: Tokio's paused clock would fire timeouts while real
//! sockets wait.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::*;
use crate::secret::Secret;

const TOKEN: &str = "node-a-s3cret-0123456789abcdef0123456789";
const MS: Duration = Duration::from_millis(1);

/// Polls every 400 ms until a grant of 300 ms sets it to 100 ms.
const FAST: Timing = Timing {
    first_poll_every: Duration::from_millis(400),
    min_poll_every: Duration::from_millis(10),
    request_timeout: Duration::from_millis(250),
    release_timeout: Duration::from_millis(250),
    deadline_margin: Duration::from_millis(50),
    stats_window: Duration::from_secs(5),
    // Figures off unless a test turns them on.
    stats_min_age: Duration::from_secs(3600),
};

/// One scripted answer.
#[derive(Debug, Clone, Copy)]
enum Answer {
    Grant {
        epoch: u64,
        ttl_ms: u64,
    },
    Refuse {
        holder: Option<&'static str>,
    },
    Status(u16),
    /// Never answers in time.
    Hang,
    /// `200` with a body that is not a grant.
    Garbage,
}

/// A request the mock received.
#[derive(Debug, Clone)]
struct Seen {
    path: String,
    authorization: Option<String>,
    body: Value,
    at: std::time::Instant,
}

#[derive(Default)]
struct MockState {
    /// Answers to lease requests, in order; `503` once they run out.
    script: Mutex<VecDeque<Answer>>,
    /// The answer to a release; `200` by default.
    release: Mutex<Option<Answer>>,
    seen: Mutex<Vec<Seen>>,
}

struct Mock {
    addr: SocketAddr,
    state: Arc<MockState>,
}

impl Mock {
    async fn start(script: impl IntoIterator<Item = Answer>) -> Self {
        let state = Arc::new(MockState {
            script: Mutex::new(script.into_iter().collect()),
            ..MockState::default()
        });
        let app = Router::new()
            .route("/{*path}", post(handle))
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { addr, state }
    }

    fn config(&self, path: &str) -> WitnessConfig {
        WitnessConfig {
            url: Url::parse(&format!("http://{}{path}", self.addr)).unwrap(),
            token: Secret::new(TOKEN),
        }
    }

    fn spawn(&self, timing: Timing) -> Witness {
        Witness::spawn_with(&self.config("/"), Arc::new(Fixed::default()), timing).unwrap()
    }

    fn seen(&self) -> Vec<Seen> {
        self.state.seen.lock().unwrap().clone()
    }

    fn bodies(&self) -> Vec<Value> {
        self.seen().into_iter().map(|s| s.body).collect()
    }

    /// Waits until `n` requests have arrived.
    async fn wait_for(&self, n: usize) -> Vec<Seen> {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let seen = self.seen();
            if seen.len() >= n {
                return seen;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "only {} of {n} requests arrived: {seen:?}",
                seen.len()
            );
            tokio::time::sleep(5 * MS).await;
        }
    }
}

async fn handle(
    State(state): State<Arc<MockState>>,
    Path(path): Path<String>,
    headers: HeaderMap,
    body: String,
) -> Response {
    let path = format!("/{path}");
    let body: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
    let release = path.ends_with("/v1/lease/release");
    state.seen.lock().unwrap().push(Seen {
        path,
        authorization: headers
            .get("authorization")
            .map(|v| v.to_str().unwrap().to_owned()),
        body,
        at: std::time::Instant::now(),
    });
    let answer = if release {
        *state.release.lock().unwrap()
    } else {
        Some(
            state
                .script
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Answer::Status(503)),
        )
    };
    match answer {
        None => Json(json!({"released": true})).into_response(),
        Some(Answer::Grant { epoch, ttl_ms }) => {
            Json(json!({"held": true, "holder": "a", "epoch": epoch, "ttl_ms": ttl_ms}))
                .into_response()
        }
        Some(Answer::Refuse { holder }) => (
            StatusCode::CONFLICT,
            Json(json!({"held": false, "holder": holder, "epoch": 6, "retry_after_ms": 41_250})),
        )
            .into_response(),
        Some(Answer::Status(code)) => StatusCode::from_u16(code).unwrap().into_response(),
        Some(Answer::Hang) => {
            tokio::time::sleep(Duration::from_secs(30)).await;
            StatusCode::GATEWAY_TIMEOUT.into_response()
        }
        Some(Answer::Garbage) => Json(json!({"held": "maybe"})).into_response(),
    }
}

/// Figures that only change when a test says so.
#[derive(Default)]
struct Fixed {
    stored: AtomicU64,
    expected_millis: AtomicU64,
}

impl Figures for Fixed {
    fn results_stored(&self) -> u64 {
        self.stored.load(Ordering::Relaxed)
    }

    fn expected_per_minute(&self) -> f64 {
        self.expected_millis.load(Ordering::Relaxed) as f64 / 1000.0
    }
}

fn grant(epoch: u64) -> Answer {
    Answer::Grant { epoch, ttl_ms: 300 }
}

/// Every state the client publishes, until it stops.
fn record_states(witness: &Witness) -> JoinHandle<Vec<WitnessState>> {
    let mut rx = witness.state();
    tokio::spawn(async move {
        let mut states = Vec::new();
        while rx.changed().await.is_ok() {
            states.push(*rx.borrow_and_update());
        }
        states
    })
}

fn releases(seen: &[Seen]) -> Vec<&Seen> {
    seen.iter()
        .filter(|s| s.path.ends_with("/v1/lease/release"))
        .collect()
}

#[tokio::test]
async fn acquires_then_renews_with_its_epoch() {
    let mock = Mock::start([grant(7), grant(7), grant(7)]).await;
    // A base URL with a path and no trailing slash keeps its path.
    let witness =
        Witness::spawn_with(&mock.config("/base"), Arc::new(Fixed::default()), FAST).unwrap();
    let seen = mock.wait_for(3).await;

    assert_eq!(seen[0].path, "/base/v1/lease");
    assert_eq!(
        seen[0].authorization.as_deref(),
        Some(format!("Bearer {TOKEN}").as_str())
    );
    assert_eq!(seen[0].body, json!({}));
    assert_eq!(seen[1].body, json!({"epoch": 7}));
    assert_eq!(seen[2].body, json!({"epoch": 7}));
    // After a 300 ms grant it polls every 100 ms, not every 400 ms.
    let gap = seen[2].at - seen[1].at;
    assert!(gap >= 90 * MS && gap < 300 * MS, "{gap:?}");

    let state = *witness.state().borrow();
    assert_eq!(state.reachable, Some(true));
    match state.lease {
        // The deadline is from when the request started, less the margin.
        Lease::Held { epoch: 7, until } => assert!(until <= Instant::now() + 250 * MS),
        other => panic!("{other:?}"),
    }

    // A graceful shutdown gives the lease back.
    witness.shut_down().await;
    let seen = mock.seen();
    let released = releases(&seen);
    assert_eq!(released.len(), 1);
    assert_eq!(released[0].path, "/base/v1/lease/release");
    assert_eq!(released[0].body, json!({"epoch": 7}));
    assert_eq!(
        released[0].authorization.as_deref(),
        Some(format!("Bearer {TOKEN}").as_str())
    );
}

#[tokio::test]
async fn a_conflict_means_not_held_and_the_next_request_acquires() {
    let refused = Answer::Refuse { holder: Some("b") };
    let mock = Mock::start([grant(7), refused, refused, grant(9), grant(9)]).await;
    let witness = mock.spawn(FAST);
    let states = record_states(&witness);
    mock.wait_for(5).await;

    assert_eq!(
        mock.bodies()[..5],
        [
            json!({}),
            json!({"epoch": 7}),
            json!({}),
            json!({}),
            json!({"epoch": 9}),
        ]
    );
    witness.shut_down().await;
    let states = states.await.unwrap();
    let leases: Vec<_> = states.iter().map(|s| s.held_epoch()).collect();
    assert_eq!(leases[..4], [Some(7), None, None, Some(9)], "{states:?}");
    assert!(states.iter().all(|s| s.reachable == Some(true)));
    assert_eq!(releases(&mock.seen())[0].body, json!({"epoch": 9}));
}

#[tokio::test]
async fn nothing_is_released_when_the_lease_is_not_held() {
    let refused = Answer::Refuse { holder: Some("b") };
    let mock = Mock::start([refused, refused]).await;
    let witness = mock.spawn(FAST);
    mock.wait_for(1).await;
    // The first answer is in once the state changes.
    let mut rx = witness.state();
    rx.wait_for(|s| s.reachable.is_some()).await.unwrap();
    assert_eq!(rx.borrow().lease, Lease::NotHeld);
    witness.shut_down().await;
    assert!(releases(&mock.seen()).is_empty());
}

#[tokio::test]
async fn after_a_lost_acquire_it_waits_like_anyone_else() {
    // The first grant's reply never arrives; until that grant lapses the
    // witness refuses this node, naming it as the holder.
    let mine = Answer::Refuse { holder: Some("a") };
    let mock = Mock::start([Answer::Hang, mine, mine, grant(4), grant(4)]).await;
    let witness = mock.spawn(FAST);
    mock.wait_for(5).await;
    assert_eq!(
        mock.bodies()[..5],
        [
            json!({}),
            json!({}),
            json!({}),
            json!({}),
            json!({"epoch": 4})
        ]
    );
    assert_eq!(witness.state().borrow().held_epoch(), Some(4));
    witness.shut_down().await;
}

#[tokio::test]
async fn timeouts_and_errors_keep_the_lease_and_one_request_in_flight() {
    let mock = Mock::start([
        grant(7),
        Answer::Status(500),
        Answer::Hang,
        Answer::Garbage,
        Answer::Status(401),
        grant(7),
        grant(7),
    ])
    .await;
    let witness = mock.spawn(FAST);
    let states = record_states(&witness);
    let seen = mock.wait_for(7).await;

    // A lease held at the last definite answer is still renewed.
    for (i, s) in seen.iter().enumerate().take(7).skip(1) {
        assert_eq!(s.body, json!({"epoch": 7}), "request {i}");
    }
    // No request starts while one is in flight: the one after the hang
    // waits for its timeout.
    let gap = seen[3].at - seen[2].at;
    assert!(gap >= FAST.request_timeout, "{gap:?}");

    witness.shut_down().await;
    let states = states.await.unwrap();
    // Unreachable for four requests, the lease kept throughout.
    let unreachable: Vec<_> = states
        .iter()
        .filter(|s| s.reachable == Some(false))
        .collect();
    assert!(!unreachable.is_empty(), "{states:?}");
    assert!(unreachable.iter().all(|s| s.held_epoch() == Some(7)));
    // Then reachable again, still holding.
    let last_answer = states.iter().rev().find(|s| s.reachable.is_some()).unwrap();
    assert_eq!(last_answer.reachable, Some(true));
    assert_eq!(releases(&mock.seen())[0].body, json!({"epoch": 7}));
}

#[tokio::test]
async fn a_witness_that_cannot_be_reached_at_all_leaves_the_lease_unknown() {
    // Nothing listens on this port once the listener is dropped.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let config = WitnessConfig {
        url: Url::parse(&format!("http://{addr}/")).unwrap(),
        token: Secret::new(TOKEN),
    };
    let witness = Witness::spawn_with(&config, Arc::new(Fixed::default()), FAST).unwrap();
    let mut rx = witness.state();
    let state = *rx.wait_for(|s| s.reachable.is_some()).await.unwrap();
    assert_eq!(
        state,
        WitnessState {
            lease: Lease::Unknown,
            reachable: Some(false),
        }
    );
    witness.shut_down().await;
}

#[tokio::test]
async fn requests_carry_the_figures_once_the_process_is_old_enough() {
    let mock = Mock::start((0..8).map(|_| grant(3))).await;
    let figures = Arc::new(Fixed::default());
    figures.stored.store(100, Ordering::Relaxed);
    figures.expected_millis.store(4_200, Ordering::Relaxed);
    let timing = Timing {
        stats_min_age: 150 * MS,
        ..FAST
    };
    let witness = Witness::spawn_with(&mock.config("/"), figures.clone(), timing).unwrap();
    // Results stored after the start count; the 100 before it do not.
    figures.stored.store(130, Ordering::Relaxed);
    let seen = mock.wait_for(5).await;
    witness.shut_down().await;

    // Too young at first: no figures at all.
    assert_eq!(seen[0].body, json!({}));
    let with_stats: Vec<_> = seen
        .iter()
        .filter(|s| s.body.get("stats").is_some())
        .collect();
    assert!(with_stats.len() >= 2, "{seen:?}");
    let start = seen[0].at;
    for s in with_stats {
        // The witness ignores fields it does not know, and still reads the
        // epoch next to them.
        let body = s.body.as_object().unwrap();
        assert_eq!(body["epoch"], 3);
        let stats = body["stats"].as_object().unwrap();
        assert_eq!(stats.len(), 2, "{stats:?}");
        assert_eq!(stats["expected_per_minute"], 4.2);
        // 30 results since the start, per minute of age.
        let rate = stats["results_per_minute"].as_f64().unwrap();
        let age = (s.at - start).as_secs_f64();
        let max = 30.0 * 60.0 / (age - 0.05);
        assert!(rate > 0.0 && rate <= max, "{rate} at {age} s");
        assert!(s.at - start >= timing.stats_min_age, "{s:?}");
    }
}

#[tokio::test]
async fn a_release_that_hangs_does_not_hold_up_shutdown() {
    let mock = Mock::start([grant(7), grant(7)]).await;
    *mock.state.release.lock().unwrap() = Some(Answer::Hang);
    let witness = mock.spawn(FAST);
    let mut rx = witness.state();
    rx.wait_for(|s| s.held_epoch() == Some(7)).await.unwrap();
    let started = std::time::Instant::now();
    witness.shut_down().await;
    assert!(started.elapsed() < FAST.release_timeout + 500 * MS);
    assert_eq!(releases(&mock.seen()).len(), 1);
}

#[tokio::test]
async fn shutdown_stops_polling() {
    let mock = Mock::start((0..20).map(|_| grant(2))).await;
    let witness = mock.spawn(FAST);
    mock.wait_for(2).await;
    witness.shut_down().await;
    let count = mock.seen().len();
    tokio::time::sleep(300 * MS).await;
    assert_eq!(mock.seen().len(), count);
}

#[tokio::test]
async fn debug_never_shows_the_token() {
    let mock = Mock::start([]).await;
    let config = mock.config("/");
    let witness = mock.spawn(FAST);
    for shown in [format!("{config:?}"), format!("{witness:?}")] {
        assert!(!shown.contains("s3cret"), "{shown}");
    }
    witness.shut_down().await;
}

#[test]
fn endpoints_sit_under_the_base_url() {
    for (base, expected) in [
        ("https://w.example", "https://w.example/v1/lease"),
        ("https://w.example/", "https://w.example/v1/lease"),
        (
            "https://w.example/witness",
            "https://w.example/witness/v1/lease",
        ),
        (
            "https://w.example/witness/",
            "https://w.example/witness/v1/lease",
        ),
    ] {
        let base = Url::parse(base).unwrap();
        assert_eq!(endpoint(&base, "v1/lease").as_str(), expected);
    }
}

//! The client against a scripted witness on a local port, in real time with
//! short timings: Tokio's paused clock would fire timeouts while real
//! sockets wait.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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
    ungranted_poll_every: Duration::from_millis(20),
    // Never taken over unless a test says so.
    takeover_after: Duration::from_secs(3600),
    request_timeout: Duration::from_millis(250),
    release_timeout: Duration::from_millis(250),
    deadline_margin: Duration::from_millis(50),
    stats_window: Duration::from_secs(5),
    // Figures off unless a test turns them on.
    stats_min_span: Duration::from_secs(3600),
    ..Timing::DEFAULT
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
    /// `409` with a body that is not JSON.
    RefuseGarbage,
    /// A grant that takes this long to arrive.
    Slow {
        epoch: u64,
        delay: Duration,
    },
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
            node: None,
            peer: None,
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
        Some(Answer::RefuseGarbage) => (StatusCode::CONFLICT, "{\"held\": fa").into_response(),
        Some(Answer::Slow { epoch, delay }) => {
            tokio::time::sleep(delay).await;
            Json(json!({"held": true, "holder": "a", "epoch": epoch, "ttl_ms": 300}))
                .into_response()
        }
    }
}

/// Engine counts that only change when a test says so.
#[derive(Default)]
struct Fixed {
    started: AtomicBool,
    span_secs: AtomicU64,
    stored: AtomicU64,
    expected: AtomicU64,
    /// The window last asked for, in seconds.
    asked_secs: AtomicU64,
}

impl Fixed {
    fn set(&self, span_secs: u64, stored: u64, expected: u64) {
        self.span_secs.store(span_secs, Ordering::SeqCst);
        self.stored.store(stored, Ordering::SeqCst);
        self.expected.store(expected, Ordering::SeqCst);
    }
}

impl Figures for Fixed {
    fn throughput(&self, window: Duration) -> Throughput {
        self.asked_secs.store(window.as_secs(), Ordering::SeqCst);
        Throughput {
            started: self.started.load(Ordering::SeqCst),
            span: Duration::from_secs(self.span_secs.load(Ordering::SeqCst)),
            stored: self.stored.load(Ordering::SeqCst),
            expected: self.expected.load(Ordering::SeqCst),
            booked_per_minute: 0.0,
        }
    }
}

fn counts(started: bool, span_secs: u64, stored: u64, expected: u64) -> Throughput {
    Throughput {
        started,
        span: Duration::from_secs(span_secs),
        stored,
        expected,
        booked_per_minute: 0.0,
    }
}

#[test]
fn figures_are_counts_per_minute_of_the_window() {
    let min_span = Duration::from_secs(60);
    // An engine stuck loading its monitors reports no figures, rather than
    // a healthy-looking 0 / 0, and neither does a window under a minute.
    assert_eq!(Stats::from_counts(counts(false, 300, 0, 0), min_span), None);
    assert_eq!(Stats::from_counts(counts(true, 0, 0, 0), min_span), None);
    assert_eq!(Stats::from_counts(counts(true, 59, 1, 1), min_span), None);
    assert_eq!(
        Stats::from_counts(counts(true, 60, 3, 3), min_span),
        Some(Stats {
            results_per_minute: 3.0,
            expected_per_minute: 3.0
        })
    );
    // One minutely monitor whose writes all fail: 0 against exactly 1.
    assert_eq!(
        Stats::from_counts(counts(true, 300, 0, 5), min_span),
        Some(Stats {
            results_per_minute: 0.0,
            expected_per_minute: 1.0
        })
    );
    assert_eq!(
        Stats::from_counts(counts(true, 300, 30, 34), min_span),
        Some(Stats {
            results_per_minute: 6.0,
            expected_per_minute: 6.8
        })
    );
}

/// A passive node's lease request: an acquire with idle figures.
fn idle() -> Value {
    json!({"stats": {"results_per_minute": 0.0, "expected_per_minute": 0.0}})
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
            // Passive: idle figures.
            idle(),
            idle(),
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
        [json!({}), json!({}), idle(), idle(), json!({"epoch": 4})]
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
        Answer::Status(502),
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

/// Regression: a status below 500 other than 200 and 409, as for a wrong or
/// rotated token, is a definite answer that this node does not hold the
/// lease: it drops a held lease at once and goes passive.
#[tokio::test]
async fn any_other_status_below_500_drops_the_lease_at_once() {
    for status in [401, 403, 400, 404, 204, 302] {
        let mock = Mock::start([grant(7), Answer::Status(status), grant(9), grant(9)]).await;
        let witness = mock.spawn(FAST);
        let states = record_states(&witness);
        mock.wait_for(4).await;
        // Passive after it: an acquire with idle figures.
        assert_eq!(
            mock.bodies()[..4],
            [json!({}), json!({"epoch": 7}), idle(), json!({"epoch": 9})],
            "{status}"
        );
        witness.shut_down().await;
        let states = states.await.unwrap();
        assert_eq!(
            states[1],
            WitnessState {
                lease: Lease::NotHeld,
                reachable: Some(true),
                takeover_at: None,
                rejected: true,
                peer: None,
            },
            "{status}: {states:?}"
        );
        assert_eq!(states[1].role(Instant::now()), Role::Passive);
    }
}

/// A `429` asks to try later: like a `502`, it is no answer, and a held
/// lease is kept and renewed with its epoch.
#[tokio::test]
async fn too_many_requests_while_holding_keeps_the_lease_like_a_server_error() {
    for status in [429, 502] {
        let mock = Mock::start([grant(7), Answer::Status(status), grant(7), grant(7)]).await;
        let witness = mock.spawn(FAST);
        let states = record_states(&witness);
        mock.wait_for(4).await;
        assert_eq!(
            mock.bodies()[..4],
            [
                json!({}),
                json!({"epoch": 7}),
                json!({"epoch": 7}),
                json!({"epoch": 7})
            ],
            "{status}"
        );
        witness.shut_down().await;
        let states = states.await.unwrap();
        assert_eq!(states[1].reachable, Some(false), "{status}: {states:?}");
        assert_eq!(states[1].held_epoch(), Some(7), "{status}: {states:?}");
        assert!(
            states
                .iter()
                .all(|s| s.lease != Lease::NotHeld || s == states.last().unwrap()),
            "{status}: {states:?}"
        );
    }
}

/// Regression: a node whose requests are rejected, for example with `401`,
/// never takes over by rule 5, however long it lasts: the witness answers.
#[tokio::test]
async fn a_rejected_node_never_takes_over() {
    let mock = Mock::start((0..100).map(|_| Answer::Status(401))).await;
    let timing = Timing {
        first_poll_every: Duration::from_millis(20),
        takeover_after: Duration::from_millis(100),
        ..FAST
    };
    let witness =
        Witness::spawn_with(&mock.config("/"), Arc::new(Fixed::default()), timing).unwrap();
    let states = record_states(&witness);
    tokio::time::sleep(500 * MS).await;
    let state = *witness.state().borrow();
    witness.shut_down().await;
    assert_eq!(state.role(Instant::now()), Role::Passive);
    let states = states.await.unwrap();
    assert!(states.len() >= 10, "{states:?}");
    assert!(
        states.iter().all(|s| s.lease == Lease::NotHeld
            && s.reachable == Some(true)
            && s.takeover_at.is_none()),
        "{states:?}"
    );
    // Polled at the usual pace, not the fast one of a node sending without
    // a grant.
    let seen = mock.seen();
    assert!(seen.windows(2).all(|w| w[1].at - w[0].at >= 15 * MS));
    assert!(mock.bodies()[1..].iter().all(|b| *b == idle()));
}

/// A renewal refused with no holder named means the lease lapsed with
/// nobody holding it: the node acquires again at once.
#[tokio::test]
async fn a_renewal_refused_with_no_holder_acquires_again_at_once() {
    let lapsed = Answer::Refuse { holder: None };
    let mock = Mock::start([grant(7), lapsed, grant(8), grant(8)]).await;
    let witness = mock.spawn(FAST);
    let seen = mock.wait_for(4).await;
    assert_eq!(
        mock.bodies()[..4],
        [json!({}), json!({"epoch": 7}), idle(), json!({"epoch": 8})]
    );
    // At once, not a poll (100 ms) later.
    let gap = seen[2].at - seen[1].at;
    assert!(gap < 50 * MS, "{gap:?}");
    assert_eq!(witness.state().borrow().held_epoch(), Some(8));
    witness.shut_down().await;

    // Named, another node holds it: the next poll waits as usual.
    let mock = Mock::start([grant(7), Answer::Refuse { holder: Some("b") }, grant(8)]).await;
    let witness = mock.spawn(FAST);
    let seen = mock.wait_for(3).await;
    let gap = seen[2].at - seen[1].at;
    assert!(gap >= 90 * MS, "{gap:?}");
    witness.shut_down().await;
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
        node: None,
        peer: None,
    };
    let witness = Witness::spawn_with(&config, Arc::new(Fixed::default()), FAST).unwrap();
    let mut rx = witness.state();
    let state = *rx.wait_for(|s| s.reachable.is_some()).await.unwrap();
    assert_eq!(
        (state.lease, state.reachable),
        (Lease::Unknown, Some(false))
    );
    // It still waits for the takeover time before sending without a grant.
    assert!(state.takeover_at.is_some());
    assert_eq!(state.role(Instant::now()), Role::Starting);
    witness.shut_down().await;
}

#[tokio::test]
async fn requests_carry_the_figures_once_the_engine_has_started() {
    let mock = Mock::start((0..30).map(|_| grant(3))).await;
    let figures = Arc::new(Fixed::default());
    let timing = Timing {
        stats_window: Duration::from_secs(300),
        stats_min_span: Duration::from_secs(60),
        ..FAST
    };
    let witness = Witness::spawn_with(&mock.config("/"), figures.clone(), timing).unwrap();
    // An engine stuck loading its monitors: no figures, however long.
    mock.wait_for(4).await;
    // Started, but its window is still too short.
    figures.set(30, 9, 9);
    figures.started.store(true, Ordering::SeqCst);
    let before = mock.seen().len();
    mock.wait_for(before + 2).await;
    let full_at = std::time::Instant::now();
    figures.set(300, 30, 34);
    let seen = mock.wait_for(before + 6).await;
    witness.shut_down().await;
    assert_eq!(figures.asked_secs.load(Ordering::SeqCst), 300);

    let with_stats: Vec<_> = seen
        .iter()
        .filter(|s| s.body.get("stats").is_some())
        .collect();
    assert!(with_stats.len() >= 2, "{seen:?}");
    for s in &with_stats {
        assert!(s.at >= full_at, "{s:?}");
        // The witness ignores fields it does not know, and still reads the
        // epoch next to them.
        let body = s.body.as_object().unwrap();
        assert_eq!(body["epoch"], 3);
        assert_eq!(
            body["stats"],
            json!({"results_per_minute": 6.0, "expected_per_minute": 6.8})
        );
    }
}

/// Regression: a `409` whose body could not be read counted as the witness
/// being unreachable, so the client kept renewing a lease it had lost.
#[tokio::test]
async fn a_conflict_with_a_bad_body_still_means_not_held() {
    let mock = Mock::start([grant(7), Answer::RefuseGarbage, grant(8), grant(8)]).await;
    let witness = mock.spawn(FAST);
    let states = record_states(&witness);
    mock.wait_for(4).await;
    assert_eq!(
        mock.bodies()[..4],
        [json!({}), json!({"epoch": 7}), idle(), json!({"epoch": 8})]
    );
    witness.shut_down().await;
    let states = states.await.unwrap();
    assert_eq!(states[1].lease, Lease::NotHeld, "{states:?}");
    assert!(
        states.iter().all(|s| s.reachable == Some(true)),
        "{states:?}"
    );
}

/// Regression: shutdown dropped an acquire in flight, so a grant it
/// brought was never released and a restart waited for it to lapse.
#[tokio::test]
async fn shutdown_lets_an_acquire_in_flight_finish_and_releases_its_grant() {
    let slow = Answer::Slow {
        epoch: 7,
        delay: 150 * MS,
    };
    let mock = Mock::start([slow]).await;
    let witness = mock.spawn(FAST);
    mock.wait_for(1).await;
    witness.shut_down().await;
    let seen = mock.seen();
    let released = releases(&seen);
    assert_eq!(released.len(), 1, "{seen:?}");
    assert_eq!(released[0].body, json!({"epoch": 7}));
    // Nothing was polled after the stop.
    assert_eq!(seen.len(), 2, "{seen:?}");
}

#[tokio::test]
async fn shutdown_gives_up_on_a_request_that_takes_too_long() {
    let mock = Mock::start([Answer::Hang]).await;
    // The request could take 5 s; shutdown waits for it only 250 ms.
    let timing = Timing {
        request_timeout: Duration::from_secs(5),
        ..FAST
    };
    let witness = mock.spawn(timing);
    mock.wait_for(1).await;
    let started = std::time::Instant::now();
    witness.shut_down().await;
    let took = started.elapsed();
    assert!(took >= timing.release_timeout, "{took:?}");
    assert!(took < timing.release_timeout + 200 * MS, "{took:?}");
    assert!(releases(&mock.seen()).is_empty());
}

/// Regression: a task that first ran after shutdown was requested still
/// started an acquire, whose grant could come too late to release.
#[tokio::test]
async fn no_request_starts_once_shutdown_is_requested() {
    let mock = Mock::start([grant(7)]).await;
    let witness = mock.spawn(FAST);
    // The task has not run yet on this single-threaded runtime.
    witness.shut_down().await;
    tokio::time::sleep(100 * MS).await;
    assert!(mock.seen().is_empty(), "{:?}", mock.seen());
}

/// Figures that block in `throughput` until released.
struct Blocking {
    entered: Mutex<std::sync::mpsc::Sender<()>>,
    release: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl Figures for Blocking {
    fn throughput(&self, window: Duration) -> Throughput {
        self.entered.lock().unwrap().send(()).unwrap();
        self.release.lock().unwrap().recv().unwrap();
        Fixed::default().throughput(window)
    }
}

/// Regression: shutdown requested while the figures were being read still
/// let an acquire start, whose grant could come too late to release.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_request_starts_when_shutdown_comes_while_reading_figures() {
    let mock = Mock::start([grant(7)]).await;
    let (entered_tx, entered) = std::sync::mpsc::channel();
    let (release, release_rx) = std::sync::mpsc::channel();
    let figures = Arc::new(Blocking {
        entered: Mutex::new(entered_tx),
        release: Mutex::new(release_rx),
    });
    let witness = Witness::spawn_with(&mock.config("/"), figures, FAST).unwrap();
    entered.recv_timeout(Duration::from_secs(5)).unwrap();
    witness.stop.cancel();
    release.send(()).unwrap();
    witness.shut_down().await;
    tokio::time::sleep(100 * MS).await;
    assert!(mock.seen().is_empty(), "{:?}", mock.seen());
}

/// What a raw mock does with one connection.
enum Raw {
    /// Sends this response and closes.
    Send(String),
    /// Sends this much of a response and holds the connection open.
    Hold(String),
}

/// A witness on raw TCP, for replies no HTTP framework would send. Each
/// connection gets the next reply.
struct RawMock {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<Value>>>,
}

impl RawMock {
    async fn start(replies: Vec<Raw>) -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = requests.clone();
        tokio::spawn(async move {
            for reply in replies {
                let (mut stream, _) = listener.accept().await.unwrap();
                // The request: headers, then a Content-Length body.
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let body = loop {
                    let n = stream.read(&mut chunk).await.unwrap();
                    assert_ne!(n, 0, "the client closed early");
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).into_owned();
                    let Some((head, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let length: usize = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse().unwrap())
                        })
                        .unwrap_or(0);
                    if body.len() >= length {
                        break body.to_owned();
                    }
                };
                seen.lock()
                    .unwrap()
                    .push(serde_json::from_str(&body).unwrap_or(Value::Null));
                match reply {
                    Raw::Send(text) => {
                        stream.write_all(text.as_bytes()).await.unwrap();
                        stream.shutdown().await.unwrap();
                    }
                    Raw::Hold(text) => {
                        stream.write_all(text.as_bytes()).await.unwrap();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_secs(30)).await;
                            drop(stream);
                        });
                    }
                }
            }
        });
        Self { addr, requests }
    }

    fn spawn(&self, timing: Timing) -> Witness {
        let config = WitnessConfig {
            url: Url::parse(&format!("http://{}/", self.addr)).unwrap(),
            token: Secret::new(TOKEN),
            node: None,
            peer: None,
        };
        Witness::spawn_with(&config, Arc::new(Fixed::default()), timing).unwrap()
    }
}

fn raw_grant(epoch: u64) -> Raw {
    let body = format!(r#"{{"held":true,"holder":"a","epoch":{epoch},"ttl_ms":300}}"#);
    Raw::Send(format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ))
}

/// Regression: a `409` dropped the lease only once its body had been read,
/// so a body that stalled kept a refused epoch published until the request
/// timed out.
#[tokio::test]
async fn a_conflict_drops_the_lease_before_its_body_arrives() {
    let stalled = Raw::Hold(
        "HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: 500\r\n\r\n{\"held\":false"
            .into(),
    );
    let mock = RawMock::start(vec![raw_grant(7), stalled]).await;
    let timing = Timing {
        request_timeout: Duration::from_secs(5),
        ..FAST
    };
    let witness = mock.spawn(timing);
    let mut rx = witness.state();
    rx.wait_for(|s| s.held_epoch() == Some(7)).await.unwrap();
    // The renewal's 409 arrives about 100 ms later; the lease must go well
    // before the 5 s request timeout.
    let gone = tokio::time::timeout(
        Duration::from_secs(1),
        rx.wait_for(|s| s.lease == Lease::NotHeld),
    )
    .await
    .map(|state| *state.unwrap());
    let state = *witness.state().borrow();
    let gone = gone.unwrap_or_else(|_| panic!("still {state:?}"));
    assert_eq!(gone.reachable, Some(true));
    assert_eq!(mock.requests.lock().unwrap()[1], json!({"epoch": 7}));
    witness.shut_down().await;
}

/// A `200` whose grant parses but whose body is cut short is no grant.
#[tokio::test]
async fn a_grant_cut_short_is_not_a_grant() {
    let body = r#"{"held":true,"holder":"a","epoch":7,"ttl_ms":300}"#;
    let cut = Raw::Send(format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len() + 50
    ));
    let mock = RawMock::start(vec![cut]).await;
    let witness = mock.spawn(FAST);
    let mut rx = witness.state();
    let state = *rx.wait_for(|s| s.reachable.is_some()).await.unwrap();
    assert_eq!(
        (state.lease, state.reachable),
        (Lease::Unknown, Some(false))
    );
    // It still waits for the takeover time before sending without a grant.
    assert!(state.takeover_at.is_some());
    assert_eq!(state.role(Instant::now()), Role::Starting);
    witness.shut_down().await;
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

/// Each role, by the protocol's rules, and when it may next change.
#[tokio::test(start_paused = true)]
async fn the_role_follows_the_lease_the_deadline_and_the_takeover_time() {
    let now = Instant::now();
    let later = now + Duration::from_secs(30);
    let state = |lease, reachable, takeover_at| WitnessState {
        lease,
        reachable,
        takeover_at,
        ..WitnessState::START
    };
    let held = |until| Lease::Held { epoch: 2, until };
    let earlier = now - Duration::from_secs(1);

    assert_eq!(WitnessState::START.role(now), Role::Starting);
    assert_eq!(WitnessState::START.next_change(now), None);
    // Unreachable at startup: starting until the takeover time.
    let waiting = state(Lease::Unknown, Some(false), Some(later));
    assert_eq!(waiting.role(now), Role::Starting);
    assert_eq!(waiting.next_change(now), Some(later));
    assert_eq!(waiting.role(later), Role::ActiveWithoutLease);
    assert_eq!(waiting.next_change(later), None);
    // Refused: passive, until unreachable for the takeover time.
    assert_eq!(
        state(Lease::NotHeld, Some(true), None).role(now),
        Role::Passive
    );
    let refused_then_cut_off = state(Lease::NotHeld, Some(false), Some(later));
    assert_eq!(refused_then_cut_off.role(now), Role::Passive);
    assert_eq!(refused_then_cut_off.role(later), Role::ActiveWithoutLease);
    // Held: active until the deadline.
    let granted = state(held(later), Some(true), None);
    assert_eq!(granted.role(now), Role::Active);
    assert_eq!(granted.next_change(now), Some(later));
    // Past it with the witness answering, only a stalled client: passive.
    assert_eq!(granted.role(later), Role::Passive);
    // Past it with the witness unreachable: active without the lease at
    // once, whatever the takeover time.
    let cut_off = state(held(earlier), Some(false), Some(later));
    assert_eq!(cut_off.role(now), Role::ActiveWithoutLease);
    let cut_off_early = state(held(later), Some(false), Some(later));
    assert_eq!(cut_off_early.role(now), Role::Active);
    assert_eq!(cut_off_early.role(later), Role::ActiveWithoutLease);

    assert!(Role::Active.may_send() && Role::ActiveWithoutLease.may_send());
    assert!(!Role::Passive.may_send() && !Role::Starting.may_send());
    let names: Vec<_> = [
        Role::Starting,
        Role::Active,
        Role::ActiveWithoutLease,
        Role::Passive,
    ]
    .map(Role::as_str)
    .into();
    assert_eq!(
        names,
        ["starting", "active", "active_without_lease", "passive"]
    );
}

/// Rule 5 with no peer: a node that never had an answer polls as usual
/// until the witness has been unreachable for the takeover time, then
/// every `ungranted_poll_every`, and stops at its first `409`, after which
/// it polls as usual again and sends idle figures.
#[tokio::test]
async fn unreachable_for_the_takeover_time_it_sends_without_a_grant_and_polls_fast() {
    let refused = Answer::Refuse { holder: Some("b") };
    let script = (0..12)
        .map(|_| Answer::Status(503))
        .chain([refused, grant(5)]);
    let mock = Mock::start(script).await;
    let timing = Timing {
        first_poll_every: Duration::from_millis(100),
        takeover_after: Duration::from_millis(300),
        ..FAST
    };
    let started = std::time::Instant::now();
    let witness =
        Witness::spawn_with(&mock.config("/"), Arc::new(Fixed::default()), timing).unwrap();
    let states = record_states(&witness);
    let seen = mock.wait_for(14).await;
    witness.shut_down().await;

    // Every 100 ms until 300 ms after the first failed request started,
    // then every 20 ms.
    let gaps: Vec<_> = seen.windows(2).map(|w| w[1].at - w[0].at).collect();
    for (i, gap) in gaps.iter().enumerate().take(3) {
        assert!(*gap >= 90 * MS, "gap {i}: {gaps:?}");
    }
    for (i, gap) in gaps.iter().enumerate().take(11).skip(4) {
        assert!(*gap < 80 * MS, "gap {i}: {gaps:?}");
    }
    // After the 409, the usual interval again.
    assert!(gaps[12] >= 90 * MS, "{gaps:?}");
    assert!(seen[3].at - started >= 290 * MS);
    let bodies = mock.bodies();
    assert!(bodies[..12].iter().all(|b| *b == json!({})), "{bodies:?}");
    assert_eq!(bodies[12], json!({}));
    assert_eq!(bodies[13], idle());

    let states = states.await.unwrap();
    let roles: Vec<_> = states
        .iter()
        .map(|s| match (s.lease, s.reachable, s.takeover_at) {
            (Lease::Unknown, Some(false), Some(_)) => "unreachable",
            (Lease::NotHeld, Some(true), None) => "refused",
            (Lease::Held { .. }, Some(true), None) => "granted",
            _ => "other",
        })
        .collect();
    assert_eq!(roles[..14].last(), Some(&"granted"), "{states:?}");
    assert!(roles[..12].iter().all(|r| *r == "unreachable"), "{roles:?}");
    assert_eq!(roles[12], "refused");
    // The takeover time counts from the first failed request, unbroken.
    let takeover: Vec<_> = states[..12].iter().map(|s| s.takeover_at).collect();
    assert!(takeover.windows(2).all(|w| w[0] == w[1]), "{takeover:?}");
}

/// Rule 5 for a holder: past its deadline with the witness unreachable it
/// still renews with its epoch, every `ungranted_poll_every`.
#[tokio::test]
async fn a_holder_cut_off_past_its_deadline_renews_fast() {
    let script = [grant(7)]
        .into_iter()
        .chain((0..12).map(|_| Answer::Status(503)))
        .chain([grant(7), grant(7)]);
    let mock = Mock::start(script).await;
    let witness = mock.spawn(FAST);
    let mut rx = witness.state();
    let seen = mock.wait_for(15).await;
    let state = *rx.borrow_and_update();
    witness.shut_down().await;

    assert!(seen[1..14].iter().all(|s| s.body == json!({"epoch": 7})));
    // Every 100 ms (a third of the 300 ms lease) until the 250 ms deadline,
    // then every 20 ms.
    let gaps: Vec<_> = seen.windows(2).map(|w| w[1].at - w[0].at).collect();
    assert!(gaps[0] >= 90 * MS, "{gaps:?}");
    for (i, gap) in gaps.iter().enumerate().take(12).skip(4) {
        assert!(*gap < 80 * MS, "gap {i}: {gaps:?}");
    }
    assert_eq!(state.held_epoch(), Some(7));
}

#[tokio::test]
async fn mode_only_on_renewal_while_scheduling_even_without_stats() {
    let mock = Mock::start([grant(7); 5]).await;
    let mut client = WitnessClient::new(&mock.config("/"), FAST).unwrap();
    let current = crate::events::CurrentEngine::default();
    client.engine = Some(current.clone());
    current.journal.block();
    client.lease(Some(7), None).await.unwrap();
    let engine = crate::events::test_engine().await;
    current.set(engine.handle());
    let stop = CancellationToken::new();
    let task = tokio::spawn(engine.run(stop.clone()));
    tokio::time::timeout(Duration::from_secs(5), async {
        while !current.scheduling() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    client.lease(None, None).await.unwrap();
    client.lease(Some(7), None).await.unwrap();
    current.journal.replayed();
    client.lease(Some(7), None).await.unwrap();
    stop.cancel();
    task.await.unwrap().unwrap();
    client.lease(Some(7), None).await.unwrap();
    assert_eq!(
        mock.bodies(),
        vec![
            json!({"epoch":7}),
            json!({}),
            json!({"epoch":7,"degraded":true}),
            json!({"epoch":7,"degraded":false}),
            json!({"epoch":7})
        ]
    );
}

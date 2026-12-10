//! The agent against a fake Uptime Fish server that speaks the documented
//! contract and records every call.
//!
//! The agent runs on a clock a hundred times faster than real time, so a
//! monitor's 20 s slots come every 200 ms, and with short pull, push and
//! retry intervals. Monitors are TCP checks of the fake server's own
//! address, which the agent's `allow_cidrs` lists, so they come up, or of
//! cloud metadata, which the policy blocks.

use std::collections::{HashSet, VecDeque};
use std::io::Read;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use flate2::read::GzDecoder;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uptimefish_agent::clock::Clock;
use uptimefish_agent::config::{Config, RetryPolicy};
use uptimefish_agent::{Hooks, StartError, run};
use uptimefish_core::agent::{
    AgentConfig, AgentInfo, AgentResult, BatchReply, MAX_BATCH_BODY_BYTES, ResultBatch,
};
use uptimefish_core::{
    Check, Failure, HeartbeatCheck, Interval, LocationId, Monitor, MonitorId, Outcome, TcpCheck,
    Timestamp,
};

const TOKEN: &str = "uwa_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const OTHER_TOKEN: &str = "uwa_fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";
const AGENT: LocationId = LocationId(1 << 32);

/// Wall-clock time from the start, running `SPEED` times faster.
struct FastClock {
    origin: Instant,
    start: i64,
}

const SPEED: u32 = 100;

impl FastClock {
    fn new() -> Arc<Self> {
        let start = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        Arc::new(Self {
            origin: Instant::now(),
            start,
        })
    }
}

impl Clock for FastClock {
    fn now(&self) -> Timestamp {
        let elapsed = self.origin.elapsed() * SPEED;
        Timestamp::from_unix_millis(self.start + elapsed.as_millis() as i64)
    }

    fn real(&self, span: Duration) -> Duration {
        span / SPEED
    }
}

/// A scripted answer to a batch, instead of storing it.
#[derive(Debug, Clone)]
struct Scripted {
    status: StatusCode,
    retry_after: Option<&'static str>,
    /// Stores the batch before answering, as a server that saved it but
    /// could not confirm so.
    store: bool,
    /// How long the answer takes.
    delay: Duration,
    /// The body to answer with, as is, instead of the usual one.
    body: Option<String>,
}

impl Scripted {
    fn status(status: StatusCode) -> Self {
        Self {
            status,
            retry_after: None,
            store: false,
            delay: Duration::ZERO,
            body: None,
        }
    }
}

#[derive(Debug, Clone)]
struct ConfigCall {
    at: Instant,
    if_none_match: Option<String>,
    status: StatusCode,
}

#[derive(Debug, Clone)]
struct BatchCall {
    at: Instant,
    status: StatusCode,
    gzip: bool,
    json_type: bool,
    size: usize,
    batch: Option<ResultBatch>,
}

#[derive(Default)]
struct FakeState {
    token: String,
    config: String,
    version: u32,
    config_calls: Vec<ConfigCall>,
    batch_calls: Vec<BatchCall>,
    script: VecDeque<Scripted>,
    seen: HashSet<String>,
    stored: Vec<AgentResult>,
    /// Like a proxy with a body size limit: batches of more results are
    /// answered 413.
    max_results: Option<usize>,
}

#[derive(Clone)]
struct Fake {
    state: Arc<Mutex<FakeState>>,
    addr: SocketAddr,
}

impl Fake {
    async fn start(monitors: Vec<Monitor>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let fake = Self {
            state: Arc::new(Mutex::new(FakeState {
                token: TOKEN.into(),
                ..FakeState::default()
            })),
            addr,
        };
        fake.set_monitors(monitors);
        let app = Router::new()
            .route("/api/v1/agent/config", get(config))
            .route("/api/v1/agent/results", post(results))
            .with_state(fake.clone());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        fake
    }

    fn set_monitors(&self, monitors: Vec<Monitor>) {
        self.set_named_monitors("Office", monitors);
    }

    fn set_named_monitors(&self, agent_name: &str, monitors: Vec<Monitor>) {
        let config = AgentConfig {
            agent: AgentInfo {
                id: AGENT,
                name: agent_name.into(),
            },
            monitors,
        };
        self.set_raw_config(serde_json::to_string(&config).unwrap());
    }

    /// Serves `text` as the monitor list, whatever it is.
    fn set_raw_config(&self, text: String) {
        let mut state = self.state.lock().unwrap();
        state.config = text;
        state.version += 1;
    }

    fn set_max_results(&self, max: Option<usize>) {
        self.state.lock().unwrap().max_results = max;
    }

    fn script(&self, answers: &[Scripted]) {
        self.state
            .lock()
            .unwrap()
            .script
            .extend(answers.iter().cloned());
    }

    fn config_calls(&self) -> Vec<ConfigCall> {
        self.state.lock().unwrap().config_calls.clone()
    }

    fn batch_calls(&self) -> Vec<BatchCall> {
        self.state.lock().unwrap().batch_calls.clone()
    }

    fn stored(&self) -> Vec<AgentResult> {
        self.state.lock().unwrap().stored.clone()
    }

    fn stored_for(&self, id: u64) -> Vec<AgentResult> {
        self.stored()
            .into_iter()
            .filter(|r| r.monitor == MonitorId(id))
            .collect()
    }

    /// A TCP monitor of this server, which the agent may reach.
    fn reachable(&self, id: u64) -> Monitor {
        monitor(id, "127.0.0.1", self.addr.port())
    }
}

fn authorized(state: &FakeState, headers: &HeaderMap) -> bool {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        == Some(&format!("Bearer {}", state.token))
}

async fn config(State(fake): State<Fake>, headers: HeaderMap) -> Response {
    let mut state = fake.state.lock().unwrap();
    let if_none_match = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    let etag = format!("\"v{}\"", state.version);
    let status = if !authorized(&state, &headers) {
        StatusCode::UNAUTHORIZED
    } else if if_none_match.as_deref() == Some(etag.as_str()) {
        StatusCode::NOT_MODIFIED
    } else {
        StatusCode::OK
    };
    state.config_calls.push(ConfigCall {
        at: Instant::now(),
        if_none_match,
        status,
    });
    match status {
        StatusCode::OK => (
            status,
            [
                (header::ETAG, etag),
                (header::CONTENT_TYPE, "application/json".into()),
            ],
            state.config.clone(),
        )
            .into_response(),
        StatusCode::NOT_MODIFIED => (status, [(header::ETAG, etag)]).into_response(),
        _ => status.into_response(),
    }
}

async fn results(State(fake): State<Fake>, headers: HeaderMap, body: Bytes) -> Response {
    let (answer, reply) = take_batch(&fake, &headers, &body);
    tokio::time::sleep(answer.delay).await;
    if let Some(body) = answer.body {
        return (
            answer.status,
            [(header::CONTENT_TYPE, "application/json")],
            body,
        )
            .into_response();
    }
    if answer.status != StatusCode::OK {
        let mut response = answer.status.into_response();
        if let Some(after) = answer.retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from_static(after));
        }
        return response;
    }
    axum::Json(reply).into_response()
}

/// A refusal as the server sends it, with its error code.
fn refusal(status: StatusCode, code: &str) -> Scripted {
    Scripted {
        body: Some(format!(
            r#"{{"error": {{"code": "{code}", "message": "refused"}}}}"#
        )),
        ..Scripted::status(status)
    }
}

/// Records a batch call, stores the batch if it should be, and says how
/// to answer.
fn take_batch(fake: &Fake, headers: &HeaderMap, body: &[u8]) -> (Scripted, BatchReply) {
    let mut state = fake.state.lock().unwrap();
    let gzip = headers.get(header::CONTENT_ENCODING) == Some(&HeaderValue::from_static("gzip"));
    let json_type =
        headers.get(header::CONTENT_TYPE) == Some(&HeaderValue::from_static("application/json"));
    let mut json = Vec::new();
    let batch = if gzip {
        GzDecoder::new(body)
            .read_to_end(&mut json)
            .ok()
            .and_then(|_| serde_json::from_slice::<ResultBatch>(&json).ok())
    } else {
        serde_json::from_slice::<ResultBatch>(body).ok()
    };
    let mut answer = Scripted {
        store: true,
        ..Scripted::status(StatusCode::OK)
    };
    if !authorized(&state, headers) {
        answer = Scripted::status(StatusCode::UNAUTHORIZED);
    } else if !gzip || !json_type {
        answer = refusal(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media_type");
    } else if batch.is_none() {
        answer = refusal(StatusCode::UNPROCESSABLE_ENTITY, "invalid_body");
    } else if batch
        .as_ref()
        .zip(state.max_results)
        .is_some_and(|(batch, max)| batch.results.len() > max)
    {
        answer = Scripted::status(StatusCode::PAYLOAD_TOO_LARGE);
    } else if let Some(scripted) = state.script.pop_front() {
        answer = scripted;
    }
    state.batch_calls.push(BatchCall {
        at: Instant::now(),
        status: answer.status,
        gzip,
        json_type,
        size: body.len(),
        batch: batch.clone(),
    });
    let mut reply = BatchReply::default();
    if let Some(batch) = batch.filter(|_| answer.store) {
        reply.duplicate = !state.seen.insert(batch.batch_id.clone());
        if !reply.duplicate {
            reply.accepted = batch.results.len() as u32;
            state.stored.extend(batch.results);
        }
    }
    (answer, reply)
}

fn monitor(id: u64, host: &str, port: u16) -> Monitor {
    Monitor {
        id: MonitorId(id),
        name: format!("monitor {id}"),
        check: Check::Tcp(TcpCheck {
            host: host.into(),
            port,
        }),
        interval: Interval::MIN,
        timeout: Duration::from_secs(5),
        failure_threshold: NonZeroU32::MIN,
        paused: false,
    }
}

struct Agent {
    shutdown: CancellationToken,
    task: JoinHandle<Result<(), StartError>>,
    token_file: PathBuf,
    _dir: tempfile::TempDir,
}

impl Agent {
    async fn start(fake: &Fake, tweak: impl FnOnce(&mut Config)) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let token_file = dir.path().join("token");
        std::fs::write(&token_file, format!("{TOKEN}\n")).unwrap();
        let toml = format!(
            "server_url = \"http://{}\"\n\
             allow_insecure_http = true\n\
             token_file = \"{}\"\n\
             allow_cidrs = [\"127.0.0.1/32\"]\n",
            fake.addr,
            token_file.display()
        );
        let mut config =
            Config::from_sources(Some((Path::new("agent.toml"), &toml)), Vec::new()).unwrap();
        config.pull_interval = Duration::from_millis(100);
        config.push_interval = Duration::from_millis(100);
        config.retry = RetryPolicy {
            initial_backoff: Duration::from_millis(20),
            max_backoff: Duration::from_millis(100),
            max_retry_after: Duration::from_secs(5),
            slow_retry: Duration::from_millis(400),
            shutdown_push: Duration::from_secs(3),
        };
        tweak(&mut config);
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(run(
            config,
            Hooks {
                clock: Some(FastClock::new()),
                ..Hooks::default()
            },
            shutdown.clone(),
        ));
        Self {
            shutdown,
            task,
            token_file,
            _dir: dir,
        }
    }

    async fn stop(self) {
        self.shutdown.cancel();
        tokio::time::timeout(Duration::from_secs(10), self.task)
            .await
            .expect("the agent stops")
            .unwrap()
            .unwrap();
    }
}

/// Waits up to ten seconds for `condition`.
async fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_monitor_list_is_fetched_with_its_etag() {
    let fake = Fake::start(Vec::new()).await;
    fake.set_monitors(vec![fake.reachable(1)]);
    let agent = Agent::start(&fake, |_| {}).await;
    eventually("three fetches", || fake.config_calls().len() >= 3).await;
    let calls = fake.config_calls();
    assert_eq!(calls[0].if_none_match, None);
    assert_eq!(calls[0].status, StatusCode::OK);
    for call in &calls[1..] {
        assert_eq!(call.if_none_match.as_deref(), Some("\"v2\""));
        assert_eq!(call.status, StatusCode::NOT_MODIFIED);
    }

    // A changed list is fetched in full once, then answered 304 again.
    fake.set_monitors(vec![fake.reachable(1), fake.reachable(2)]);
    let seen = fake.config_calls().len();
    eventually("two more fetches", || fake.config_calls().len() >= seen + 2).await;
    let calls = &fake.config_calls()[seen..];
    assert_eq!(calls[0].status, StatusCode::OK);
    assert_eq!(calls[1].if_none_match.as_deref(), Some("\"v3\""));
    assert_eq!(calls[1].status, StatusCode::NOT_MODIFIED);
    eventually("the new monitor's results", || {
        !fake.stored_for(2).is_empty()
    })
    .await;
    agent.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn monitors_are_added_changed_and_removed_without_a_restart() {
    let fake = Fake::start(Vec::new()).await;
    let mut heartbeat = fake.reachable(9);
    heartbeat.check = Check::Heartbeat(HeartbeatCheck {
        grace: Duration::ZERO,
    });
    let mut invalid = fake.reachable(8);
    invalid.timeout = Duration::from_secs(600);
    fake.set_monitors(vec![
        fake.reachable(1),
        fake.reachable(2),
        heartbeat,
        invalid,
    ]);
    let agent = Agent::start(&fake, |_| {}).await;
    eventually("results of 1 and 2", || {
        !fake.stored_for(1).is_empty() && !fake.stored_for(2).is_empty()
    })
    .await;
    assert!(
        fake.stored_for(1)
            .iter()
            .all(|r| r.outcome == Outcome::Up { status: None })
    );

    // 1 now points at cloud metadata, 2 is gone and 3 is new.
    fake.set_monitors(vec![monitor(1, "169.254.169.254", 80), fake.reachable(3)]);
    eventually("results of 3 and a blocked 1", || {
        !fake.stored_for(3).is_empty()
            && fake.stored_for(1).iter().any(|r| {
                r.outcome
                    == Outcome::Down {
                        failure: Failure::BlockedAddress,
                    }
            })
    })
    .await;
    // Let anything 2 had in flight arrive, then make sure nothing follows.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let two = fake.stored_for(2).len();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(fake.stored_for(2).len(), two, "2 was removed");
    assert!(fake.stored_for(3).len() >= 3);
    assert!(fake.stored_for(8).is_empty(), "invalid monitors never run");
    assert!(fake.stored_for(9).is_empty(), "heartbeats never run");
    agent.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_batch_is_retried_unchanged_and_kept_until_a_200() {
    let fake = Fake::start(Vec::new()).await;
    fake.set_monitors(vec![fake.reachable(1)]);
    let error = Scripted::status;
    // A 4xx without the server's error code may come from a proxy in front
    // of it, such as one instance in a rolling deployment: retried too.
    fake.script(&[
        error(StatusCode::INTERNAL_SERVER_ERROR),
        error(StatusCode::UNSUPPORTED_MEDIA_TYPE),
        error(StatusCode::BAD_GATEWAY),
        error(StatusCode::BAD_REQUEST),
        error(StatusCode::SERVICE_UNAVAILABLE),
    ]);
    let agent = Agent::start(&fake, |_| {}).await;
    eventually("a delivered batch and one after it", || {
        fake.batch_calls()
            .iter()
            .filter(|c| c.status == StatusCode::OK)
            .count()
            >= 2
    })
    .await;
    let calls = fake.batch_calls();
    let first = calls[0].batch.clone().unwrap();
    assert!(!first.results.is_empty());
    let statuses: Vec<u16> = calls[..6].iter().map(|c| c.status.as_u16()).collect();
    assert_eq!(statuses, [500, 415, 502, 400, 503, 200]);
    for call in &calls[..6] {
        assert_eq!(
            call.batch.as_ref(),
            Some(&first),
            "the same id and the same results"
        );
    }
    // Delivered once, and the next batch is new and holds only newer
    // results.
    let next = calls[6].batch.clone().unwrap();
    assert_ne!(next.batch_id, first.batch_id);
    let first_slots: HashSet<Timestamp> = first.results.iter().map(|r| r.started_at).collect();
    assert!(
        next.results
            .iter()
            .all(|r| !first_slots.contains(&r.started_at))
    );
    let stored = fake.stored();
    assert_eq!(&stored[..first.results.len()], &first.results[..]);
    agent.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_after_is_honoured_on_503_and_429() {
    let fake = Fake::start(Vec::new()).await;
    fake.set_monitors(vec![fake.reachable(1)]);
    fake.script(&[
        Scripted {
            retry_after: Some("1"),
            ..Scripted::status(StatusCode::SERVICE_UNAVAILABLE)
        },
        Scripted {
            retry_after: Some("1"),
            ..Scripted::status(StatusCode::TOO_MANY_REQUESTS)
        },
    ]);
    let agent = Agent::start(&fake, |_| {}).await;
    eventually("a delivered batch", || {
        fake.batch_calls()
            .iter()
            .any(|c| c.status == StatusCode::OK)
    })
    .await;
    let calls = fake.batch_calls();
    let statuses: Vec<u16> = calls[..3].iter().map(|c| c.status.as_u16()).collect();
    assert_eq!(statuses, [503, 429, 200]);
    // The backoff alone would be 20 to 100 ms.
    for pair in calls[..3].windows(2) {
        let gap = pair[1].at - pair[0].at;
        assert!(gap >= Duration::from_millis(950), "{gap:?}");
        assert_eq!(
            pair[0].batch.as_ref().unwrap().batch_id,
            pair[1].batch.as_ref().unwrap().batch_id,
            "a 503 or 429 batch is sent again with its id"
        );
    }
    agent.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refused_token_is_retried_slowly_until_a_new_one_is_written() {
    let fake = Fake::start(Vec::new()).await;
    fake.set_monitors(vec![fake.reachable(1)]);
    // The server only takes the other token, as after a rotation.
    fake.state.lock().unwrap().token = OTHER_TOKEN.into();
    let agent = Agent::start(&fake, |_| {}).await;
    eventually("three refused fetches", || fake.config_calls().len() >= 3).await;
    let calls = fake.config_calls();
    assert!(calls.iter().all(|c| c.status == StatusCode::UNAUTHORIZED));
    for pair in calls.windows(2) {
        let gap = pair[1].at - pair[0].at;
        // The auth retry, not the 20 ms backoff.
        assert!(gap >= Duration::from_millis(380), "{gap:?}");
    }
    assert!(!agent.task.is_finished(), "the agent keeps running");

    // The new token is picked up from the file without a restart, when it
    // is replaced the usual way: written beside it, then renamed over it.
    let staged = agent.token_file.with_extension("new");
    std::fs::write(&staged, OTHER_TOKEN).unwrap();
    std::fs::rename(&staged, &agent.token_file).unwrap();
    eventually("results with the new token", || !fake.stored().is_empty()).await;
    agent.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn batches_are_gzip_json_within_the_size_cap() {
    let fake = Fake::start(Vec::new()).await;
    fake.set_monitors((1..=20).map(|id| fake.reachable(id)).collect());
    let agent = Agent::start(&fake, |_| {}).await;
    eventually("results of every monitor", || {
        (1..=20).all(|id| !fake.stored_for(id).is_empty())
    })
    .await;
    let calls = fake.batch_calls();
    assert!(
        calls.iter().all(|c| c.status == StatusCode::OK),
        "{calls:?}"
    );
    for call in &calls {
        assert!(call.gzip && call.json_type);
        assert!(call.size <= MAX_BATCH_BODY_BYTES);
    }
    let ids: HashSet<&str> = calls
        .iter()
        .map(|c| c.batch.as_ref().unwrap().batch_id.as_str())
        .collect();
    assert_eq!(ids.len(), calls.len(), "every batch has its own id");
    agent.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_pushes_what_is_left() {
    let fake = Fake::start(Vec::new()).await;
    fake.set_monitors(vec![fake.reachable(1), monitor(2, "169.254.169.254", 80)]);
    // Pushes would wait a minute; only the shutdown push sends anything.
    let agent = Agent::start(&fake, |config| {
        config.push_interval = Duration::from_secs(60);
    })
    .await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(fake.batch_calls().is_empty());
    agent.stop().await;
    let calls = fake.batch_calls();
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert!(!fake.stored_for(1).is_empty());
    assert!(fake.stored_for(2).iter().all(|r| r.outcome
        == Outcome::Down {
            failure: Failure::BlockedAddress
        }));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_stored_but_unconfirmed_is_replayed_and_counted_once() {
    let fake = Fake::start(Vec::new()).await;
    fake.set_monitors(vec![fake.reachable(1)]);
    // The server keeps the batch but answers 503: it could not confirm.
    fake.script(&[Scripted {
        store: true,
        ..Scripted::status(StatusCode::SERVICE_UNAVAILABLE)
    }]);
    let agent = Agent::start(&fake, |_| {}).await;
    eventually("the replay and a batch after it", || {
        fake.batch_calls()
            .iter()
            .filter(|c| c.status == StatusCode::OK)
            .count()
            >= 2
    })
    .await;
    let calls = fake.batch_calls();
    let first = calls[0].batch.clone().unwrap();
    assert_eq!(calls[0].status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(calls[1].batch.as_ref(), Some(&first), "replayed as is");
    assert_ne!(calls[2].batch.as_ref().unwrap().batch_id, first.batch_id);
    let stored = fake.stored();
    for result in &first.results {
        assert_eq!(
            stored.iter().filter(|r| *r == result).count(),
            1,
            "stored once"
        );
    }
    agent.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn shutdown_does_not_wait_for_a_hanging_call() {
    let fake = Fake::start(Vec::new()).await;
    fake.set_monitors(vec![fake.reachable(1)]);
    fake.script(&[Scripted {
        delay: Duration::from_secs(60),
        ..Scripted::status(StatusCode::SERVICE_UNAVAILABLE)
    }]);
    let agent = Agent::start(&fake, |_| {}).await;
    eventually("a push", || !fake.batch_calls().is_empty()).await;
    let started = Instant::now();
    agent.stop().await;
    assert!(started.elapsed() < Duration::from_secs(5));
    // The final push sent the hanging batch again, under its id.
    let calls = fake.batch_calls();
    assert!(calls.len() >= 2, "{calls:?}");
    assert_eq!(calls[0].batch, calls[1].batch);
    assert_eq!(calls[1].status, StatusCode::OK);
    assert!(!fake.stored().is_empty());
}

/// Regression: a 413, as from a proxy with a smaller body limit than the
/// server's, dropped the batch. Now it is split, the halves go oldest
/// first, nothing newer overtakes them, and every result arrives.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_batch_too_large_is_split_in_order_and_nothing_is_lost() {
    let fake = Fake::start(Vec::new()).await;
    fake.set_monitors((1..=10).map(|id| fake.reachable(id)).collect());
    // About fifteen results a batch, against a limit of two: each batch
    // splits several times over until the halves fit.
    fake.set_max_results(Some(2));
    let agent = Agent::start(&fake, |config| {
        config.push_interval = Duration::from_millis(300);
    })
    .await;
    eventually("several batches split and delivered", || {
        let calls = fake.batch_calls();
        calls
            .iter()
            .filter(|c| c.status == StatusCode::PAYLOAD_TOO_LARGE)
            .count()
            >= 2
            && calls.iter().filter(|c| c.status == StatusCode::OK).count() >= 10
    })
    .await;
    agent.stop().await;

    let calls = fake.batch_calls();
    let key = |r: &AgentResult| (r.monitor, r.started_at);
    let stored: HashSet<_> = fake.stored().iter().map(key).collect();
    for (i, call) in calls.iter().enumerate() {
        if call.status != StatusCode::PAYLOAD_TOO_LARGE {
            continue;
        }
        let refused = call.batch.as_ref().unwrap();
        let wanted: HashSet<_> = refused.results.iter().map(key).collect();
        assert!(wanted.is_subset(&stored), "every result of a 413 arrives");
        // The calls after it carry only its results, until all of them
        // are delivered, and in started_at order.
        let mut delivered = HashSet::new();
        let mut last = None;
        for later in &calls[i + 1..] {
            if delivered == wanted {
                break;
            }
            let batch = later.batch.as_ref().unwrap();
            assert!(batch.results.len() < refused.results.len());
            for result in &batch.results {
                assert!(wanted.contains(&key(result)), "a newer result overtook");
            }
            if later.status == StatusCode::OK {
                for result in &batch.results {
                    assert!(last <= Some(result.started_at), "out of order");
                    last = Some(result.started_at);
                    delivered.insert(key(result));
                }
            }
        }
        assert_eq!(delivered, wanted);
    }
    // Nothing went missing on the agent's side either.
    let sent: HashSet<_> = calls
        .iter()
        .flat_map(|c| c.batch.as_ref().unwrap().results.iter().map(key))
        .collect();
    assert_eq!(sent, stored, "every result sent was eventually stored");
}

/// Regression: a single result answered 413 was dropped. It is kept, sent
/// again slowly under the same id, and delivered once the limit allows.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_single_result_too_large_waits_and_is_never_dropped() {
    let fake = Fake::start(Vec::new()).await;
    fake.set_monitors(vec![fake.reachable(1)]);
    fake.set_max_results(Some(0));
    let agent = Agent::start(&fake, |_| {}).await;
    let singles = |fake: &Fake| -> Vec<BatchCall> {
        fake.batch_calls()
            .into_iter()
            .filter(|c| c.batch.as_ref().unwrap().results.len() == 1)
            .collect()
    };
    eventually("a single result sent three times", || {
        singles(&fake).len() >= 3
    })
    .await;
    let calls = singles(&fake);
    let stuck = calls[0].batch.clone().unwrap();
    for pair in calls[..3].windows(2) {
        assert_eq!(pair[1].batch.as_ref(), Some(&stuck), "same id, same result");
        let gap = pair[1].at - pair[0].at;
        assert!(gap >= Duration::from_millis(380), "the slow retry: {gap:?}");
    }
    assert!(
        fake.batch_calls()
            .iter()
            .all(|c| c.status == StatusCode::PAYLOAD_TOO_LARGE)
    );
    assert!(!agent.task.is_finished());

    fake.set_max_results(None);
    eventually("the stuck result delivered", || {
        fake.stored().contains(&stuck.results[0])
    })
    .await;
    agent.stop().await;
}

/// Log lines from every test in this file.
static LOGS: Mutex<Vec<u8>> = Mutex::new(Vec::new());

struct Capture;

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        LOGS.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Regression: the agent logged the agent's name as the server sent it, so
/// a server, which holds the token, could write the token into the
/// agent's logs. Nothing the server writes as free text is logged now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nothing_the_server_writes_reaches_the_logs() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("warn,uptimefish_agent=trace,uptimefish_checker=trace")
        .with_writer(|| Capture)
        .with_ansi(false)
        .try_init();
    let fake = Fake::start(Vec::new()).await;
    // The token wherever the server writes free text: the agent's and the
    // monitors' names, a rejection reason, an error code and message, and a
    // value in a monitor list that does not parse.
    let mut named = fake.reachable(1);
    named.name = TOKEN.into();
    let mut invalid = fake.reachable(8);
    invalid.name = TOKEN.into();
    invalid.timeout = Duration::from_secs(600);
    fake.set_named_monitors(TOKEN, vec![named, invalid]);
    fake.script(&[
        Scripted {
            store: true,
            body: Some(format!(
                r#"{{"accepted": 0, "duplicate": false, "rejected": [
                    {{"index": 0, "monitor": 1, "reason": "{TOKEN}"}}]}}"#
            )),
            ..Scripted::status(StatusCode::OK)
        },
        // An unknown code is not the server's: retried, not refused.
        Scripted {
            body: Some(format!(
                r#"{{"error": {{"code": "{TOKEN}", "message": "{TOKEN}"}}}}"#
            )),
            ..Scripted::status(StatusCode::UNPROCESSABLE_ENTITY)
        },
        // A known code refuses the batch for good; its message is not shown.
        Scripted {
            body: Some(format!(
                r#"{{"error": {{"code": "invalid_body", "message": "{TOKEN}"}}}}"#
            )),
            ..Scripted::status(StatusCode::UNPROCESSABLE_ENTITY)
        },
    ]);
    let agent = Agent::start(&fake, |_| {}).await;
    eventually("the scripted answers and one more batch", || {
        fake.batch_calls().len() >= 4
    })
    .await;
    let fetched = fake.config_calls().len();
    fake.set_raw_config(format!(
        r#"{{"agent": {{"id": "{TOKEN}", "name": "x"}}, "monitors": []}}"#
    ));
    eventually("the bad list fetched twice", || {
        fake.config_calls()[fetched..]
            .iter()
            .filter(|c| c.status == StatusCode::OK)
            .count()
            >= 2
    })
    .await;
    agent.stop().await;

    let logs = String::from_utf8(LOGS.lock().unwrap().clone()).unwrap();
    for expected in [
        "monitor list updated",
        "not running some monitors",
        "rejected results (other: 1)",
        "refused a batch for good",
        "the monitor list did not parse",
    ] {
        assert!(logs.contains(expected), "no {expected:?} in:\n{logs}");
    }
    // Any 24 characters of the token would be too many.
    let secret = &TOKEN["uwa_".len()..];
    for window in secret.as_bytes().windows(24) {
        let piece = std::str::from_utf8(window).unwrap();
        assert!(!logs.contains(piece), "the token reached the logs:\n{logs}");
    }
}

//! The real server on an ephemeral port, over a temporary SQLite file, with
//! a local mock target and a local mock webhook.
//!
//! Monitors run on the core schedule grid, at least 20 s apart, so a test
//! that waited for real slots would take minutes. Instead the server runs on
//! a [`TestClock`] the test can move forward: before each check it jumps the
//! clock to just before the monitor's next slot and edits the monitor's
//! interval through the API, which makes the engine reschedule from the new
//! time. The check then runs within about a second, through the real
//! checker, pipeline, storage and dispatcher.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use reqwest::header::{COOKIE, SET_COOKIE};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use uptimefish_core::schedule::first_due;
use uptimefish_core::{Interval, LocationId, MonitorId, Timestamp};
use uptimefish_server::server::{self, Hooks, Running};
use uptimefish_server::witness::Timing;
use uptimefish_server::{Config, config::DatabaseUrl};

/// How far before a slot the clock is moved. Leaves the engine this long to
/// pick up the edit before the slot passes.
const LEAD: Duration = Duration::from_millis(1500);

/// Wall-clock time plus an offset the test can only increase.
struct TestClock {
    origin: Instant,
    start: i64,
    offset: AtomicI64,
}

impl TestClock {
    fn new() -> Arc<Self> {
        let start = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        Arc::new(Self {
            origin: Instant::now(),
            start,
            offset: AtomicI64::new(0),
        })
    }

    fn now(&self) -> Timestamp {
        let elapsed = self.origin.elapsed().as_millis() as i64;
        Timestamp::from_unix_millis(self.start + elapsed + self.offset.load(Ordering::SeqCst))
    }

    /// Moves the clock forward to `at`.
    fn jump_to(&self, at: Timestamp) {
        let ahead = at.as_unix_millis() - self.now().as_unix_millis();
        assert!(ahead >= 0, "the clock only moves forward");
        self.offset.fetch_add(ahead, Ordering::SeqCst);
    }
}

impl uptimefish_api::Clock for TestClock {
    fn now(&self) -> Timestamp {
        TestClock::now(self)
    }
}

impl uptimefish_engine::Clock for TestClock {
    fn now(&self) -> Timestamp {
        TestClock::now(self)
    }
}

/// An HTTP target whose status the test sets, and a webhook receiver.
#[derive(Clone, Default)]
struct Mock {
    status: Arc<AtomicU16>,
    hooks: Arc<Mutex<Vec<Value>>>,
    /// Webhook calls still to refuse with `429`, asking for a retry in 4 s.
    refuse_hooks: Arc<Mutex<u16>>,
    /// Webhook calls refused so far.
    refused_hooks: Arc<AtomicU16>,
}

impl Mock {
    async fn start() -> (Self, SocketAddr) {
        let mock = Self::default();
        mock.status.store(200, Ordering::SeqCst);
        let app = Router::new()
            .route("/health", get(Self::health))
            .route("/hook", post(Self::hook))
            .with_state(mock.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (mock, addr)
    }

    async fn health(State(mock): State<Self>) -> StatusCode {
        StatusCode::from_u16(mock.status.load(Ordering::SeqCst)).unwrap()
    }

    async fn hook(State(mock): State<Self>, body: axum::Json<Value>) -> axum::response::Response {
        use axum::response::IntoResponse;
        let refuse = {
            let mut left = mock.refuse_hooks.lock().unwrap();
            let refuse = *left > 0;
            *left = left.saturating_sub(1);
            refuse
        };
        if refuse {
            mock.refused_hooks.fetch_add(1, Ordering::SeqCst);
            return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "4")]).into_response();
        }
        mock.hooks.lock().unwrap().push(body.0);
        StatusCode::NO_CONTENT.into_response()
    }

    fn set_status(&self, status: u16) {
        self.status.store(status, Ordering::SeqCst);
    }

    /// Events delivered: the webhook calls not refused.
    fn events(&self) -> Vec<String> {
        self.hooks
            .lock()
            .unwrap()
            .iter()
            .map(|hook| hook["event"].as_str().unwrap_or_default().to_owned())
            .collect()
    }
}

/// A start that fails leaves no tailscale watcher behind to open the
/// network to the tailnet, while a start that succeeds opens it.
#[cfg(unix)]
#[tokio::test]
async fn a_failed_start_leaves_the_tailnet_closed() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    // A connected, tagged node with one peer, on every connection.
    let socket = dir.path().join("tailscaled.sock");
    let tailscaled = tokio::net::UnixListener::bind(&socket).unwrap();
    let status = json!({
        "BackendState": "Running",
        "AuthURL": "",
        "Self": {"HostName": "uptimefish", "TailscaleIPs": ["100.64.0.5"],
                 "Tags": ["tag:uptimefish"], "Online": true},
        "CurrentTailnet": {"Name": "example.github"},
        "Peer": {"nodekey:b": {"HostName": "nas", "TailscaleIPs": ["100.101.1.2"],
                               "Online": true}}
    });
    let answer = format!("HTTP/1.0 200 OK\r\n\r\n{status}");
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = tailscaled.accept().await.unwrap();
            let answer = answer.clone();
            tokio::spawn(async move {
                let mut request = [0; 1024];
                let _ = stream.read(&mut request).await;
                let _ = stream.write_all(answer.as_bytes()).await;
            });
        }
    });
    let config_for = |listen: SocketAddr| {
        let toml = format!(
            "[server]\nlisten = \"{listen}\"\n[log]\nlevel = \"warn\"\n\
             [checks]\nnetwork = \"public\"\ntailscale_socket = \"{}\"\n",
            socket.display()
        );
        let mut config = Config::from_sources(
            Some((std::path::Path::new("test.toml"), &toml)),
            Vec::new(),
            |_| unreachable!(),
            || DatabaseUrl::SqliteMemory,
        )
        .unwrap();
        config.database = DatabaseUrl::Sqlite(dir.path().join("uptimefish.db"));
        config
    };
    let nas = "100.101.1.2".parse().unwrap();

    // The address is taken, so the start fails after setting up the rest.
    let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let config = config_for(taken.local_addr().unwrap());
    assert!(server::start(&config, Hooks::default()).await.is_err());
    // Long enough for a leftover watcher to read the status many times.
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(!config.checks.network.allows(nas), "nothing opened it");

    // The same socket opens the network for a server that starts.
    let config = config_for("127.0.0.1:0".parse().unwrap());
    let running = server::start(&config, Hooks::default()).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while !config.checks.network.allows(nas) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(config.checks.network.allows(nas), "the watcher opened it");
    running.shutdown().await.unwrap();
    assert!(!config.checks.network.allows(nas), "shutdown closed it");
}

/// A running server and a signed-in client.
struct Harness {
    running: Running,
    clock: Arc<TestClock>,
    http: reqwest::Client,
    base: String,
    cookie: Option<String>,
    _dir: tempfile::TempDir,
}

fn test_config(dir: &std::path::Path) -> Config {
    let toml = r#"
        [server]
        listen = "127.0.0.1:0"
        [log]
        level = "warn"
    "#;
    let mut config = Config::from_sources(
        Some((std::path::Path::new("test.toml"), toml)),
        Vec::new(),
        |_| unreachable!(),
        || DatabaseUrl::SqliteMemory,
    )
    .unwrap();
    config.database = DatabaseUrl::Sqlite(dir.join("uptimefish.db"));
    config
}

impl Harness {
    async fn start() -> Self {
        Self::start_with(|_| {}).await
    }

    async fn start_with(configure: impl FnOnce(&mut Config)) -> Self {
        Self::start_with_witness_timing(configure, None).await
    }

    async fn start_with_witness_timing(
        configure: impl FnOnce(&mut Config),
        witness_timing: Option<Timing>,
    ) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut config = test_config(dir.path());
        configure(&mut config);
        uptimefish_server::logging::init(&config.log);
        let clock = TestClock::new();
        let running = server::start(
            &config,
            Hooks {
                api_clock: Some(clock.clone()),
                engine_clock: Some(clock.clone()),
                witness_timing,
                ..Hooks::default()
            },
        )
        .await
        .unwrap();
        let base = format!("http://{}", running.local_addr());
        Self {
            running,
            clock,
            http: reqwest::Client::new(),
            base,
            cookie: None,
            _dir: dir,
        }
    }

    async fn send(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.base))
            .header("x-uptimefish-csrf", "1");
        if let Some(cookie) = &self.cookie {
            request = request.header(COOKIE, cookie);
        }
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = StatusCode::from_u16(response.status().as_u16()).unwrap();
        let text = response.text().await.unwrap();
        let value = serde_json::from_str(&text).unwrap_or(Value::String(text));
        (status, value)
    }

    async fn get(&self, path: &str) -> Value {
        let (status, body) = self.send(reqwest::Method::GET, path, None).await;
        assert_eq!(status, StatusCode::OK, "GET {path}: {body}");
        body
    }

    async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Value,
        expect: StatusCode,
    ) -> Value {
        let (status, body) = self.send(method.clone(), path, Some(body)).await;
        assert_eq!(status, expect, "{method} {path}: {body}");
        body
    }

    /// First-run setup: creates the owner and keeps the session cookie.
    async fn set_up_owner(&mut self) {
        let setup = self.get("/api/v1/setup").await;
        assert_eq!(setup["required"], true);
        let response = self
            .http
            .post(format!("{}/api/v1/setup", self.base))
            .header("x-uptimefish-csrf", "1")
            .json(&json!({"email": "owner@example.com", "password": "correct horse battery"}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status().as_u16(), 201);
        let cookie = response
            .headers()
            .get(SET_COOKIE)
            .unwrap()
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        assert!(cookie.starts_with("uw_session="), "{cookie}");
        self.cookie = Some(cookie);
        assert_eq!(self.get("/api/v1/setup").await["required"], false);
    }

    /// Moves the clock to just before monitor `id`'s next slot at `interval`
    /// and saves `monitor` with that interval, so the engine reschedules and
    /// checks at that slot.
    async fn check_soon(&self, id: u64, monitor: &mut Value, interval: u32) {
        let after = self.clock.now().saturating_add(Duration::from_secs(2));
        let slot = first_due(MonitorId(id), Interval::from_secs(interval).unwrap(), after);
        self.clock.jump_to(Timestamp::from_unix_millis(
            slot.as_unix_millis() - LEAD.as_millis() as i64,
        ));
        monitor["interval"] = json!(interval);
        monitor["paused"] = json!(false);
        self.call(
            reqwest::Method::PUT,
            &format!("/api/v1/monitors/{id}"),
            monitor.clone(),
            StatusCode::OK,
        )
        .await;
    }

    async fn results(&self, id: u64) -> Vec<Value> {
        let body = self
            .get(&format!(
                "/api/v1/monitors/{id}/results?from=0&to={}",
                i64::MAX
            ))
            .await;
        body["items"].as_array().unwrap().clone()
    }
}

/// Waits up to fifteen seconds for `condition`.
async fn eventually<F, Fut>(what: &str, mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if condition().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_outage_opens_an_incident_and_alerts_down_then_recovered() {
    let (mock, mock_addr) = Mock::start().await;
    let mut app = Harness::start().await;
    // Without a witness, the engine starts with the server, as before.
    assert!(app.running.engine().is_some());
    app.set_up_owner().await;

    let ready = app.get("/readyz").await;
    assert_eq!(ready["status"], "ready");
    assert_eq!(ready["role"], "active");
    assert_eq!(ready["storage"]["reachable"], true);
    assert!(ready["storage"]["latency_ms"].is_u64(), "{ready}");
    assert_eq!(ready["engine"]["running"], true);
    assert!(ready["started_at"].is_i64(), "{ready}");
    assert!(ready["uptime_seconds"].is_u64(), "{ready}");
    assert_eq!(
        ready["engine"]["stats"]["last_check_at"],
        json!(null),
        "{ready}"
    );
    assert_eq!(
        ready["email"],
        json!({"configured": false, "sent": 0, "failures": 0,
               "last_sent_at": null, "last_failure_at": null}),
    );
    assert_eq!(
        ready["witness"],
        json!({"configured": false, "reachable": null, "lease": null}),
    );

    let channel = app
        .call(
            reqwest::Method::POST,
            "/api/v1/channels",
            json!({
                "name": "hook",
                "config": {"kind": "webhook", "url": format!("http://{mock_addr}/hook")}
            }),
            StatusCode::CREATED,
        )
        .await;
    let mut monitor = json!({
        "name": "Target",
        "check": {
            "type": "http",
            "url": format!("http://{mock_addr}/health"),
            "method": "GET",
            "headers": [],
            "accepted_status": [{"min": 200, "max": 299}],
            "follow_redirects": false
        },
        "interval": 20,
        "timeout": 5000,
        "failure_threshold": 1,
        "paused": true
    });
    let created = app
        .call(
            reqwest::Method::POST,
            "/api/v1/monitors",
            monitor.clone(),
            StatusCode::CREATED,
        )
        .await;
    let id = created["id"].as_u64().unwrap();
    app.call(
        reqwest::Method::PUT,
        &format!("/api/v1/monitors/{id}/channels"),
        json!({"channels": [channel["id"]]}),
        StatusCode::OK,
    )
    .await;

    // Up: a result arrives and the engine counts the monitor.
    app.check_soon(id, &mut monitor, 21).await;
    eventually("the first result", || async {
        !app.results(id).await.is_empty()
    })
    .await;
    let results = app.results(id).await;
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(app.running.engine().unwrap().stats().monitors_scheduled, 1);
    let monitor_view = app.get(&format!("/api/v1/monitors/{id}")).await;
    assert_eq!(monitor_view["state"]["status"], "up", "{monitor_view}");

    // Down: the target fails, an incident opens and the webhook hears.
    mock.set_status(503);
    app.check_soon(id, &mut monitor, 20).await;
    eventually("the down alert", || async {
        mock.events() == ["monitor_down"]
    })
    .await;
    let incidents = app.get("/api/v1/incidents").await;
    let incident = &incidents["items"][0];
    assert_eq!(incident["open"], true, "{incidents}");
    assert_eq!(incident["monitor"], id);
    assert_eq!(incident["cause"], json!({"kind": "status", "code": 503}));

    // Recovered: the target is back, the incident closes and the webhook hears.
    mock.set_status(200);
    app.check_soon(id, &mut monitor, 21).await;
    eventually("the recovery alert", || async {
        mock.events() == ["monitor_down", "monitor_recovered"]
    })
    .await;
    let incidents = app.get("/api/v1/incidents").await;
    assert_eq!(incidents["items"].as_array().unwrap().len(), 1);
    assert_eq!(incidents["items"][0]["open"], false, "{incidents}");
    assert_eq!(app.results(id).await.len(), 3);

    let ready = app.get("/readyz").await;
    assert_eq!(ready["engine"]["stats"]["checks_completed"], 3, "{ready}");
    assert_eq!(ready["engine"]["stats"]["notifications_sent"], 2, "{ready}");
    let stats = &ready["engine"]["stats"];
    assert!(
        stats["last_check_at"].as_i64() >= ready["started_at"].as_i64(),
        "{ready}"
    );
    assert!(stats["last_notification_at"].is_i64(), "{ready}");
    assert_eq!(
        stats["last_notification_failure_at"],
        json!(null),
        "{ready}"
    );
    assert_eq!(ready["email"]["sent"], 0, "the alerts went to a webhook");
    app.running.shutdown().await.unwrap();
}

/// A check asked for runs without waiting for the monitor's slot, and what
/// it finds is acted on as any other's: an incident opens, then closes.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_check_asked_for_runs_at_once_and_counts() {
    let (mock, mock_addr) = Mock::start().await;
    let mut app = Harness::start().await;
    app.set_up_owner().await;
    let created = app
        .call(
            reqwest::Method::POST,
            "/api/v1/monitors",
            json!({
                "name": "Target",
                "check": {
                    "type": "http",
                    "url": format!("http://{mock_addr}/health"),
                    "method": "GET",
                    "headers": [],
                    "accepted_status": [{"min": 200, "max": 299}],
                    "follow_redirects": false
                },
                "interval": 3600,
                "timeout": 5000,
                "failure_threshold": 1
            }),
            StatusCode::CREATED,
        )
        .await;
    let id = created["id"].as_u64().unwrap();
    let check = format!("/api/v1/monitors/{id}/check");
    eventually("the engine to start", || async {
        app.running
            .engine()
            .is_some_and(|engine| engine.scheduling())
    })
    .await;

    for (status, state, open) in [
        (200, "up", None),
        (503, "down", Some(true)),
        (200, "up", Some(false)),
    ] {
        mock.set_status(status);
        let result = app
            .call(reqwest::Method::POST, &check, json!({}), StatusCode::OK)
            .await;
        assert_eq!(result["monitor"], id);
        assert_eq!(result["outcome"]["state"], state, "{result}");
        // All of it is in place by the time the answer comes.
        assert!(app.results(id).await.contains(&result));
        let monitor = app.get(&format!("/api/v1/monitors/{id}")).await;
        assert_eq!(monitor["state"]["status"], state, "{monitor}");
        let incidents = app.get("/api/v1/incidents").await;
        let incidents = incidents["items"].as_array().unwrap();
        assert_eq!(
            incidents.first().map(|i| i["open"].as_bool().unwrap()),
            open
        );
    }
    app.running.shutdown().await.unwrap();
}

/// The node's `[checks] location_id` is stored with each of its results.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn results_are_stored_under_the_configured_location() {
    let (_mock, mock_addr) = Mock::start().await;
    let mut app = Harness::start_with(|config| config.checks.location_id = LocationId(7)).await;
    app.set_up_owner().await;
    let mut monitor = json!({
        "name": "Target",
        "check": {
            "type": "http",
            "url": format!("http://{mock_addr}/health"),
            "method": "GET",
            "headers": [],
            "accepted_status": [{"min": 200, "max": 299}],
            "follow_redirects": false
        },
        "interval": 20,
        "timeout": 5000,
        "failure_threshold": 1,
        "paused": true
    });
    let created = app
        .call(
            reqwest::Method::POST,
            "/api/v1/monitors",
            monitor.clone(),
            StatusCode::CREATED,
        )
        .await;
    let id = created["id"].as_u64().unwrap();

    app.check_soon(id, &mut monitor, 21).await;
    eventually("the first result", || async {
        !app.results(id).await.is_empty()
    })
    .await;
    let results = app.results(id).await;
    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0]["location"], 7, "{results:?}");
    assert_eq!(results[0]["outcome"]["state"], "up", "{results:?}");
    app.running.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_heartbeat_ping_reaches_the_engine() {
    let mut app = Harness::start().await;
    app.set_up_owner().await;
    let created = app
        .call(
            reqwest::Method::POST,
            "/api/v1/monitors",
            json!({
                "name": "Backup",
                "check": {"type": "heartbeat", "grace": 300000},
                "interval": 3600
            }),
            StatusCode::CREATED,
        )
        .await;
    let id = created["id"].as_u64().unwrap();
    let token = created["ping_token"].as_str().unwrap().to_owned();
    eventually("the engine to schedule the heartbeat", || async {
        app.running.engine().unwrap().stats().monitors_scheduled == 1
    })
    .await;
    assert_eq!(
        app.get(&format!("/api/v1/monitors/{id}")).await["state"],
        Value::Null
    );

    let response = app
        .http
        .post(format!("{}/ping/{token}", app.base))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), 200);

    // Only the engine saves states, so an up state means the ping reached it.
    eventually("the engine to observe the ping", || async {
        app.get(&format!("/api/v1/monitors/{id}")).await["state"]["status"] == "up"
    })
    .await;
    app.running.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agents_results_reach_the_engine_and_are_kept() {
    let mut app = Harness::start_with(|config| config.agents.enabled = true).await;
    app.set_up_owner().await;
    let agent = app
        .call(
            reqwest::Method::POST,
            "/api/v1/agents",
            json!({ "name": "Office NAS" }),
            StatusCode::CREATED,
        )
        .await;
    let agent_id = agent["id"].as_u64().unwrap();
    let token = agent["token"]["token"].as_str().unwrap().to_owned();
    let created = app
        .call(
            reqwest::Method::POST,
            "/api/v1/monitors",
            json!({
                "name": "Printer",
                // Nothing listens here; the server must never check it.
                "check": {"type": "tcp", "host": "127.0.0.1", "port": 9},
                "interval": 60,
                "agent": agent_id
            }),
            StatusCode::CREATED,
        )
        .await;
    let id = created["id"].as_u64().unwrap();

    let config: Value = app
        .http
        .get(format!("{}/api/v1/agent/config", app.base))
        .bearer_auth(&token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(config["monitors"][0]["id"], id);

    // Pushed until the engine has loaded the monitor and applied one.
    let mut batch = 0;
    eventually("an agent result to set the monitor's state", || {
        batch += 1;
        let request = app
            .http
            .post(format!("{}/api/v1/agent/results", app.base))
            .bearer_auth(&token)
            .json(&json!({
                "batch_id": format!("b-{batch}"),
                "results": [{
                    "monitor": id,
                    "started_at": app.clock.now().as_unix_millis() - 1000,
                    "elapsed": 42,
                    "outcome": {"state": "up", "status": 200}
                }]
            }))
            .send();
        let app = &app;
        async move {
            let reply: Value = request.await.unwrap().json().await.unwrap();
            assert_eq!(reply["accepted"], 1, "{reply}");
            app.get(&format!("/api/v1/monitors/{id}")).await["state"]["status"] == "up"
        }
    })
    .await;
    let results = app.results(id).await;
    assert!(!results.is_empty());
    assert!(
        results.iter().all(|r| r["location"] == agent_id),
        "{results:?}"
    );
    let listed = app.get("/api/v1/agents").await;
    assert_eq!(listed["items"][0]["status"], "online");

    // A batch whose results were stored, but whose id the server never
    // recorded because it stopped first, comes again: under its id, which
    // the server does not know, so the same results arrive twice. They are
    // stored once and change nothing.
    let post = |batch_id: &str, results: Value| {
        app.http
            .post(format!("{}/api/v1/agent/results", app.base))
            .bearer_auth(&token)
            .json(&json!({ "batch_id": batch_id, "results": results }))
            .send()
    };
    // In the slot after the ones the "up" results took: one result per
    // slot moves the state.
    let minute = Interval::from_secs(60).unwrap();
    let at = first_due(MonitorId(id), minute, app.clock.now()).as_unix_millis();
    let failing = json!([{
        "monitor": id,
        "started_at": at,
        "elapsed": 5000,
        "outcome": {"state": "down", "failure": {"kind": "timeout"}}
    }]);
    let reply: Value = post("down-1", failing.clone())
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reply["accepted"], 1, "{reply}");
    // Confirmed only once stored and applied.
    let monitor = app.get(&format!("/api/v1/monitors/{id}")).await;
    assert_eq!(monitor["state"]["status"], "down", "{monitor}");
    assert!(monitor.get("agent").is_some());
    let incidents = app.get(&format!("/api/v1/monitors/{id}/incidents")).await;
    assert_eq!(incidents["items"].as_array().unwrap().len(), 1);
    let stored = app.results(id).await.len();

    let reply: Value = post("down-1-retry", failing)
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(reply["duplicate"], false, "{reply}");
    assert_eq!(app.results(id).await.len(), stored, "stored once");
    let again = app.get(&format!("/api/v1/monitors/{id}")).await;
    assert_eq!(again["state"], monitor["state"]);
    let incidents = app.get(&format!("/api/v1/monitors/{id}/incidents")).await;
    assert_eq!(incidents["items"].as_array().unwrap().len(), 1);
    app.running.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shutdown_stops_listening_and_closes_the_database() {
    let app = Harness::start().await;
    assert_eq!(app.get("/healthz").await["status"], "ok");
    let addr = app.running.local_addr();
    let token = app.running.shutdown_token();
    let started = Instant::now();
    token.cancel();
    app.running.shutdown().await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(12));
    assert!(tokio::net::TcpStream::connect(addr).await.is_err());
    // With every connection closed, the files can be removed, even on Windows.
    let db = app._dir.path().join("uptimefish.db");
    std::fs::remove_file(&db).unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_dashboard_is_mounted_and_only_assets_are_compressed() {
    let mut app = Harness::start().await;
    let http = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let base = app.base.clone();
    let get = |path: String| {
        http.get(format!("{base}{path}"))
            .header("accept-encoding", "gzip")
            .send()
    };

    // With no users, the dashboard sends visitors to first-run setup.
    let home = get("/".into()).await.unwrap();
    assert!(home.status().is_redirection(), "{}", home.status());
    assert_eq!(home.headers()["location"], "/setup");
    let setup = get("/setup".into()).await.unwrap();
    assert_eq!(setup.status().as_u16(), 200);
    assert!(
        setup.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    assert!(setup.headers().contains_key("content-security-policy"));
    assert!(setup.headers().contains_key("x-request-id"));
    assert!(!setup.headers().contains_key("content-encoding"));

    let script = get(uptimefish_web::assets::url("htmx.min.js"))
        .await
        .unwrap();
    assert_eq!(script.status().as_u16(), 200);
    assert_eq!(script.headers()["content-encoding"], "gzip");

    let api = get("/api/v1/setup".into()).await.unwrap();
    assert_eq!(api.status().as_u16(), 200);
    assert!(!api.headers().contains_key("content-encoding"));

    // A request that refuses every encoding still gets the handler's real
    // answer outside the assets, never a 406 after the handler ran.
    for refusal in [
        "identity;q=0",
        "*;q=0",
        "gzip;q=0.0001, identity;q=0",
        "gzip;q=0, x-gzip;q=1, *;q=0",
    ] {
        for (path, status) in [("/api/v1/setup", 200), ("/setup", 200), ("/assets/", 404)] {
            let response = http
                .get(format!("{}{path}", app.base))
                .header("accept-encoding", refusal)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), status, "{path} {refusal}");
            assert!(!response.headers().contains_key("content-encoding"));
        }
    }

    // Public status pages are compressed, by the web crate; the dashboard,
    // which a custom hostname's root shares its route with, is not.
    app.set_up_owner().await;
    app.call(
        reqwest::Method::POST,
        "/api/v1/status-pages",
        json!({"slug": "acme", "title": "Acme", "published": true}),
        StatusCode::CREATED,
    )
    .await;
    let status = get("/status/acme".into()).await.unwrap();
    assert_eq!(status.status().as_u16(), 200);
    assert_eq!(status.headers()["content-encoding"], "gzip");
    assert_eq!(status.headers().get_all("vary").iter().count(), 1);
    let plain = http.get(format!("{}/status/acme", app.base)).send().await;
    assert!(!plain.unwrap().headers().contains_key("content-encoding"));
    let home = http
        .get(format!("{}/", app.base))
        .header(COOKIE, app.cookie.as_deref().unwrap())
        .header("accept-encoding", "gzip");
    let home = home.send().await.unwrap();
    assert_eq!(home.status().as_u16(), 200);
    assert!(!home.headers().contains_key("content-encoding"));

    // Unknown paths outside the API get the dashboard's 404.
    let missing = get("/no-such-page".into()).await.unwrap();
    assert_eq!(missing.status().as_u16(), 404);

    // A delete that refuses every encoding reports the success it had.
    let created = app
        .call(
            reqwest::Method::POST,
            "/api/v1/monitors",
            json!({
                "name": "Backup",
                "check": {"type": "heartbeat", "grace": 300000},
                "interval": 3600
            }),
            StatusCode::CREATED,
        )
        .await;
    let id = created["id"].as_u64().unwrap();
    let delete = http
        .delete(format!("{}/api/v1/monitors/{id}", app.base))
        .header("x-uptimefish-csrf", "1")
        .header(COOKIE, app.cookie.as_deref().unwrap())
        .header("accept-encoding", "identity;q=0")
        .send()
        .await
        .unwrap();
    assert_eq!(delete.status().as_u16(), 204);
    let (status, _) = app
        .send(
            reqwest::Method::GET,
            &format!("/api/v1/monitors/{id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    app.running.shutdown().await.unwrap();
}

/// A witness that grants every lease request and records what it gets.
#[derive(Clone, Default)]
struct MockWitness {
    requests: Arc<Mutex<Vec<(String, Value)>>>,
}

impl MockWitness {
    async fn lease(State(mock): State<Self>, body: axum::Json<Value>) -> axum::Json<Value> {
        let epoch = body.0["epoch"].as_u64().unwrap_or(5);
        mock.requests.lock().unwrap().push(("lease".into(), body.0));
        axum::Json(json!({"held": true, "holder": "a", "epoch": epoch, "ttl_ms": 60_000}))
    }

    async fn release(State(mock): State<Self>, body: axum::Json<Value>) -> axum::Json<Value> {
        mock.requests
            .lock()
            .unwrap()
            .push(("release".into(), body.0));
        axum::Json(json!({"released": true}))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_witness_lease_is_taken_at_start_and_released_at_shutdown() {
    let mock = MockWitness::default();
    let app = Router::new()
        .route("/v1/lease", post(MockWitness::lease))
        .route("/v1/lease/release", post(MockWitness::release))
        .with_state(mock.clone());
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path());
    // The config allows only https; the mock speaks plain HTTP.
    config.witness = Some(uptimefish_server::config::WitnessConfig {
        url: url::Url::parse(&format!("http://{addr}/")).unwrap(),
        token: uptimefish_server::Secret::new("node-a-token-0123456789abcdef01234567"),
        node: None,
        peer: None,
    });
    let running = server::start(&config, Hooks::default()).await.unwrap();
    let mut state = running.witness().expect("a witness client");
    tokio::time::timeout(
        Duration::from_secs(10),
        state.wait_for(|s| s.held_epoch() == Some(5)),
    )
    .await
    .expect("the lease is acquired")
    .unwrap();
    let ready: Value = reqwest::get(format!("http://{}/readyz", running.local_addr()))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        ready["witness"],
        json!({"configured": true, "reachable": true, "lease": "held"}),
        "{ready}"
    );

    running.shutdown().await.unwrap();
    let requests = mock.requests.lock().unwrap().clone();
    assert_eq!(requests[0], ("lease".into(), json!({})));
    assert_eq!(
        requests.last().unwrap(),
        &("release".into(), json!({"epoch": 5}))
    );
}

/// A witness that grants the lease, a 9-second one, only while the test
/// says so, and refuses it otherwise.
#[derive(Clone, Default)]
struct SwitchedWitness {
    grant: Arc<std::sync::atomic::AtomicBool>,
    /// Refuses the next renewal with no holder, as when the lease lapsed.
    lapse: Arc<std::sync::atomic::AtomicBool>,
    epoch: Arc<std::sync::atomic::AtomicU64>,
    bodies: Arc<Mutex<Vec<Value>>>,
}

impl SwitchedWitness {
    async fn start() -> (Self, SocketAddr) {
        let witness = Self::default();
        let app = Router::new()
            .route("/v1/lease", post(Self::lease))
            .route("/v1/lease/release", post(Self::release))
            .with_state(witness.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (witness, addr)
    }

    fn grant(&self, grant: bool) {
        self.grant.store(grant, Ordering::SeqCst);
    }

    async fn lease(
        State(witness): State<Self>,
        body: axum::Json<Value>,
    ) -> (StatusCode, axum::Json<Value>) {
        witness.bodies.lock().unwrap().push(body.0.clone());
        let current = witness.epoch.load(Ordering::SeqCst);
        let refused = (
            StatusCode::CONFLICT,
            axum::Json(json!({"held": false, "holder": "b", "epoch": current,
                              "retry_after_ms": 1000})),
        );
        if !witness.grant.load(Ordering::SeqCst) {
            return refused;
        }
        if body.0["epoch"].is_u64() && witness.lapse.swap(false, Ordering::SeqCst) {
            return (
                StatusCode::CONFLICT,
                axum::Json(json!({"held": false, "holder": null, "epoch": current,
                                  "retry_after_ms": 0})),
            );
        }
        let epoch = match body.0["epoch"].as_u64() {
            Some(epoch) if epoch == current => epoch,
            Some(_) => return refused,
            None => witness.epoch.fetch_add(1, Ordering::SeqCst) + 1,
        };
        (
            StatusCode::OK,
            axum::Json(json!({"held": true, "holder": "a", "epoch": epoch, "ttl_ms": 9000})),
        )
    }

    async fn release(State(witness): State<Self>) -> axum::Json<Value> {
        witness.grant(false);
        axum::Json(json!({"released": true}))
    }
}

/// `/readyz`, whatever its status, and the role it reports.
async fn role(app: &Harness) -> (StatusCode, String, Value) {
    let (status, ready) = app.send(reqwest::Method::GET, "/readyz", None).await;
    let role = ready["role"].as_str().unwrap_or_default().to_owned();
    (status, role, ready)
}

/// With a witness, a node checks and alerts only while it may send: not
/// before its first grant, not after losing the lease, and again once
/// granted, when the new engine picks up the saved state and the open
/// incident instead of alerting again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_checks_and_alerts_only_while_it_holds_the_alert_lease() {
    let (mock, mock_addr) = Mock::start().await;
    let (witness, witness_addr) = SwitchedWitness::start().await;
    let mut app = Harness::start_with_witness_timing(
        |config| {
            config.witness = Some(uptimefish_server::config::WitnessConfig {
                url: url::Url::parse(&format!("http://{witness_addr}/")).unwrap(),
                token: uptimefish_server::Secret::new("node-a-token-0123456789abcdef01234567"),
                node: None,
                peer: None,
            });
        },
        Some(Timing {
            first_poll_every: Duration::from_millis(200),
            ..Timing::DEFAULT
        }),
    )
    .await;

    // Refused: passive, ready, running no engine, and reporting idle
    // figures to the witness.
    eventually("the node to be passive", || async {
        role(&app).await.1 == "passive"
    })
    .await;
    let (status, _, ready) = role(&app).await;
    assert_eq!(status, StatusCode::OK, "{ready}");
    assert_eq!(ready["status"], "ready");
    assert_eq!(ready["engine"]["running"], false);
    assert_eq!(ready["witness"]["lease"], "not_held");
    assert!(app.running.engine().is_none());
    eventually("idle figures", || async {
        witness.bodies.lock().unwrap().iter().any(|body| {
            body["stats"] == json!({"results_per_minute": 0.0, "expected_per_minute": 0.0})
        })
    })
    .await;

    app.set_up_owner().await;
    let channel = app
        .call(
            reqwest::Method::POST,
            "/api/v1/channels",
            json!({
                "name": "hook",
                "config": {"kind": "webhook", "url": format!("http://{mock_addr}/hook")}
            }),
            StatusCode::CREATED,
        )
        .await;
    let mut monitor = json!({
        "name": "Target",
        "check": {
            "type": "http",
            "url": format!("http://{mock_addr}/health"),
            "method": "GET",
            "headers": [],
            "accepted_status": [{"min": 200, "max": 299}],
            "follow_redirects": false
        },
        "interval": 20,
        "timeout": 5000,
        "failure_threshold": 1,
        "paused": true
    });
    let created = app
        .call(
            reqwest::Method::POST,
            "/api/v1/monitors",
            monitor.clone(),
            StatusCode::CREATED,
        )
        .await;
    let id = created["id"].as_u64().unwrap();
    app.call(
        reqwest::Method::PUT,
        &format!("/api/v1/monitors/{id}/channels"),
        json!({"channels": [channel["id"]]}),
        StatusCode::OK,
    )
    .await;

    // The target is down, but a passive node neither checks nor alerts.
    mock.set_status(503);
    app.check_soon(id, &mut monitor, 21).await;
    tokio::time::sleep(LEAD + Duration::from_millis(1500)).await;
    let not_checked = || async {
        // Not even when asked to, and it says so at once.
        let path = format!("/api/v1/monitors/{id}/check");
        let answered = tokio::time::timeout(
            Duration::from_secs(5),
            app.call(
                reqwest::Method::POST,
                &path,
                json!({}),
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        );
        let body = answered.await.expect("an answer at once");
        assert_eq!(body["error"]["code"], "check_not_run", "{body}");
    };
    not_checked().await;
    assert!(app.results(id).await.is_empty());
    assert!(mock.events().is_empty());

    // Granted: it checks, opens an incident and alerts.
    witness.grant(true);
    eventually("the node to be active", || async {
        let (status, role, ready) = role(&app).await;
        status == StatusCode::OK && role == "active" && ready["engine"]["running"] == true
    })
    .await;
    app.check_soon(id, &mut monitor, 20).await;
    eventually("the down alert", || async {
        mock.events() == ["monitor_down"]
    })
    .await;

    // The lease is lost: the engine stops.
    witness.grant(false);
    eventually("the node to be passive again", || async {
        let (status, role, ready) = role(&app).await;
        status == StatusCode::OK && role == "passive" && ready["engine"]["running"] == false
    })
    .await;
    let checked = app.results(id).await.len();
    app.check_soon(id, &mut monitor, 21).await;
    tokio::time::sleep(LEAD + Duration::from_millis(1500)).await;
    not_checked().await;
    assert_eq!(app.results(id).await.len(), checked);

    // Granted again: a new engine, which loads the monitor down with its
    // incident open, checks on without alerting again.
    witness.grant(true);
    eventually("the node to be active again", || async {
        let (_, role, ready) = role(&app).await;
        role == "active" && ready["engine"]["running"] == true
    })
    .await;
    app.check_soon(id, &mut monitor, 20).await;
    eventually("a check by the new engine", || async {
        app.results(id).await.len() > checked
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(mock.events(), ["monitor_down"]);
    let incidents = app.get("/api/v1/incidents").await;
    assert_eq!(
        incidents["items"].as_array().unwrap().len(),
        1,
        "{incidents}"
    );
    assert_eq!(incidents["items"][0]["open"], true, "{incidents}");

    // And it recovers the same incident.
    mock.set_status(200);
    app.check_soon(id, &mut monitor, 21).await;
    eventually("the recovery alert", || async {
        mock.events() == ["monitor_down", "monitor_recovered"]
    })
    .await;
    let incidents = app.get("/api/v1/incidents").await;
    assert_eq!(
        incidents["items"].as_array().unwrap().len(),
        1,
        "{incidents}"
    );
    assert_eq!(incidents["items"][0]["open"], false, "{incidents}");
    app.running.shutdown().await.unwrap();
}

/// Regression: on a single node, a renewal refused because the lease lapsed
/// with nobody holding it hands the engine over and acquires again at once.
/// The down alert, committed before the refusal and still retrying across
/// it, is delivered once, by the old engine; the new one adopts the outage
/// without alerting again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_lapsed_lease_taken_again_alerts_once() {
    let (mock, mock_addr) = Mock::start().await;
    let (witness, witness_addr) = SwitchedWitness::start().await;
    witness.grant(true);
    let mut app = Harness::start_with_witness_timing(
        |config| {
            config.witness = Some(uptimefish_server::config::WitnessConfig {
                url: url::Url::parse(&format!("http://{witness_addr}/")).unwrap(),
                token: uptimefish_server::Secret::new("node-a-token-0123456789abcdef01234567"),
                node: None,
                peer: None,
            });
        },
        Some(Timing {
            first_poll_every: Duration::from_millis(200),
            ..Timing::DEFAULT
        }),
    )
    .await;
    eventually("the node to be active", || async {
        let (status, role, _) = role(&app).await;
        status == StatusCode::OK && role == "active"
    })
    .await;

    app.set_up_owner().await;
    let channel = app
        .call(
            reqwest::Method::POST,
            "/api/v1/channels",
            json!({
                "name": "hook",
                "config": {"kind": "webhook", "url": format!("http://{mock_addr}/hook")}
            }),
            StatusCode::CREATED,
        )
        .await;
    let mut monitor = json!({
        "name": "Target",
        "check": {
            "type": "http",
            "url": format!("http://{mock_addr}/health"),
            "method": "GET",
            "headers": [],
            "accepted_status": [{"min": 200, "max": 299}],
            "follow_redirects": false
        },
        "interval": 20,
        "timeout": 5000,
        "failure_threshold": 1,
        "paused": true
    });
    let created = app
        .call(
            reqwest::Method::POST,
            "/api/v1/monitors",
            monitor.clone(),
            StatusCode::CREATED,
        )
        .await;
    let id = created["id"].as_u64().unwrap();
    app.call(
        reqwest::Method::PUT,
        &format!("/api/v1/monitors/{id}/channels"),
        json!({"channels": [channel["id"]]}),
        StatusCode::OK,
    )
    .await;

    // Down: the incident commits, and the first delivery is refused, to be
    // retried in 4 s.
    mock.set_status(503);
    *mock.refuse_hooks.lock().unwrap() = 1;
    app.check_soon(id, &mut monitor, 20).await;
    eventually("the first delivery attempt", || async {
        mock.refused_hooks.load(Ordering::SeqCst) == 1
    })
    .await;
    assert!(mock.events().is_empty());

    // The next renewal, at most 3 s away, finds the lease lapsed.
    let first = app.running.engine().unwrap();
    assert!(first.scheduling());
    let requests = witness.bodies.lock().unwrap().len();
    witness.lapse.store(true, Ordering::SeqCst);
    eventually("the lease taken again", || async {
        let bodies = witness.bodies.lock().unwrap().clone();
        bodies.len() >= requests + 2 && !witness.lapse.load(Ordering::SeqCst) && {
            let last = &bodies[bodies.len() - 1];
            last.get("epoch").is_none()
        }
    })
    .await;
    // A replacement engine runs: the first one handed over.
    eventually("a replacement engine", || async {
        !first.scheduling() && app.running.engine().unwrap().scheduling()
    })
    .await;
    let (status, role, ready) = role(&app).await;
    assert_eq!(
        (status, role.as_str()),
        (StatusCode::OK, "active"),
        "{ready}"
    );
    assert_eq!(ready["engine"]["running"], true);
    let second = app.running.engine().unwrap();
    let first_checks = first.stats().checks_completed;
    assert!(first_checks >= 1);

    // The retry goes out once, and nothing more.
    eventually("the down alert", || async {
        mock.events() == ["monitor_down"]
    })
    .await;
    let checked = app.results(id).await.len();
    app.check_soon(id, &mut monitor, 21).await;
    eventually("a check by the new engine", || async {
        app.results(id).await.len() > checked
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    // The replacement made that check, not the first engine.
    assert_eq!(first.stats().checks_completed, first_checks);
    assert!(second.stats().checks_completed >= 1);
    assert_eq!(mock.events(), ["monitor_down"]);
    let incidents = app.get("/api/v1/incidents").await;
    assert_eq!(
        incidents["items"].as_array().unwrap().len(),
        1,
        "{incidents}"
    );
    assert_eq!(mock.refused_hooks.load(Ordering::SeqCst), 1);
    app.running.shutdown().await.unwrap();
}

const NODE_A_TOKEN: &str = "node-a-token-0123456789abcdef01234567";
const NODE_B_TOKEN: &str = "node-b-token-0123456789abcdef01234567";
const PEER_TOKEN: &str = "peer-token-0123456789abcdef0123456789ab";

/// A witness with the real lease rules for two nodes, told apart by their
/// tokens, with a 1.5-second lease.
#[derive(Clone, Default)]
struct TwoNodeWitness(Arc<Mutex<TwoNodeLease>>);

#[derive(Default)]
struct TwoNodeLease {
    holder: Option<&'static str>,
    epoch: u64,
    expires: Option<Instant>,
    /// What happened, in order: `("a", "acquired")` and so on.
    events: Vec<(&'static str, &'static str)>,
}

impl TwoNodeLease {
    fn live(&self) -> Option<&'static str> {
        self.holder
            .filter(|_| self.expires.is_some_and(|at| at > Instant::now()))
    }
}

const TWO_NODE_TTL: Duration = Duration::from_millis(1500);

impl TwoNodeWitness {
    async fn start() -> (Self, SocketAddr) {
        let witness = Self::default();
        let app = Router::new()
            .route("/v1/lease", post(Self::lease).get(Self::status))
            .route("/v1/lease/release", post(Self::release))
            .with_state(witness.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (witness, addr)
    }

    fn node(headers: &axum::http::HeaderMap) -> Option<&'static str> {
        match headers.get("authorization")?.to_str().ok()? {
            value if value == format!("Bearer {NODE_A_TOKEN}") => Some("a"),
            value if value == format!("Bearer {NODE_B_TOKEN}") => Some("b"),
            _ => None,
        }
    }

    fn events(&self) -> Vec<(&'static str, &'static str)> {
        self.0.lock().unwrap().events.clone()
    }

    async fn lease(
        State(witness): State<Self>,
        headers: axum::http::HeaderMap,
        body: axum::Json<Value>,
    ) -> (StatusCode, axum::Json<Value>) {
        let Some(node) = Self::node(&headers) else {
            return (StatusCode::UNAUTHORIZED, axum::Json(json!({})));
        };
        let mut lease = witness.0.lock().unwrap();
        let live = lease.live();
        let granted = match body.0["epoch"].as_u64() {
            None if live.is_none() => {
                lease.epoch += 1;
                lease.events.push((node, "acquired"));
                true
            }
            Some(epoch) => live == Some(node) && epoch == lease.epoch,
            None => false,
        };
        if !granted {
            return (
                StatusCode::CONFLICT,
                axum::Json(json!({"held": false, "holder": live, "epoch": lease.epoch,
                                  "retry_after_ms": 500})),
            );
        }
        lease.holder = Some(node);
        lease.expires = Some(Instant::now() + TWO_NODE_TTL);
        (
            StatusCode::OK,
            axum::Json(json!({"held": true, "holder": node, "epoch": lease.epoch,
                              "ttl_ms": TWO_NODE_TTL.as_millis() as u64})),
        )
    }

    async fn release(
        State(witness): State<Self>,
        headers: axum::http::HeaderMap,
        body: axum::Json<Value>,
    ) -> (StatusCode, axum::Json<Value>) {
        let Some(node) = Self::node(&headers) else {
            return (StatusCode::UNAUTHORIZED, axum::Json(json!({})));
        };
        let mut lease = witness.0.lock().unwrap();
        if lease.live() == Some(node) && body.0["epoch"].as_u64() == Some(lease.epoch) {
            lease.holder = None;
            lease.events.push((node, "released"));
            (StatusCode::OK, axum::Json(json!({"released": true})))
        } else {
            (StatusCode::CONFLICT, axum::Json(json!({"released": false})))
        }
    }

    async fn status(
        State(witness): State<Self>,
        headers: axum::http::HeaderMap,
    ) -> (StatusCode, axum::Json<Value>) {
        if Self::node(&headers).is_none() {
            return (StatusCode::UNAUTHORIZED, axum::Json(json!({})));
        }
        let lease = witness.0.lock().unwrap();
        (
            StatusCode::OK,
            axum::Json(json!({"holder": lease.live(), "epoch": lease.epoch})),
        )
    }
}

/// Two different local ports nothing listens on, for listeners started later.
/// Both are held until both are chosen, since a port that has been released
/// can be the next one handed out.
async fn free_ports() -> (SocketAddr, SocketAddr) {
    let first = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let second = TcpListener::bind("127.0.0.1:0").await.unwrap();
    (first.local_addr().unwrap(), second.local_addr().unwrap())
}

/// `/readyz` of a running server.
async fn readyz(running: &Running) -> Value {
    reqwest::get(format!("http://{}/readyz", running.local_addr()))
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

/// Two nodes over one database, with peers: node B, which holds the lease
/// when node A comes up, hands it back once node A is ready, and only one
/// engine schedules checks at a time throughout.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn node_b_hands_the_lease_back_to_node_a_and_one_engine_runs_at_a_time() {
    let (witness, witness_addr) = TwoNodeWitness::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (peer_a, peer_b) = free_ports().await;
    let config = |node: &str, token: &str, listen: SocketAddr, other: SocketAddr| {
        let mut config = test_config(dir.path());
        let toml = format!(
            "[witness]\nurl = \"https://witness.example\"\ntoken = {token:?}\nnode = {node:?}\n\
             peer_listen = \"{listen}\"\npeer_url = \"http://{other}\"\npeer_token = {PEER_TOKEN:?}"
        );
        let mut witness = Config::from_sources(
            Some((std::path::Path::new("test.toml"), &toml)),
            Vec::new(),
            |_| unreachable!(),
            || DatabaseUrl::SqliteMemory,
        )
        .unwrap()
        .witness
        .unwrap();
        // The config allows only https; the stub speaks plain HTTP.
        witness.url = url::Url::parse(&format!("http://{witness_addr}/")).unwrap();
        config.witness = Some(witness);
        config
    };
    let timing = Timing {
        first_poll_every: Duration::from_millis(200),
        min_poll_every: Duration::from_millis(10),
        request_timeout: Duration::from_secs(1),
        release_timeout: Duration::from_secs(1),
        deadline_margin: Duration::from_millis(200),
        // Never by rule 5 here.
        takeover_after: Duration::from_secs(3600),
        peer_poll_every: Duration::from_millis(100),
        peer_request_timeout: Duration::from_secs(1),
        hand_back_poll_every: Duration::from_millis(100),
        hand_back_hold_down: Duration::from_secs(3600),
        ..Timing::DEFAULT
    };
    let hooks = || Hooks {
        witness_timing: Some(timing),
        ..Hooks::default()
    };

    let b = Arc::new(
        server::start(&config("b", NODE_B_TOKEN, peer_b, peer_a), hooks())
            .await
            .unwrap(),
    );
    assert_eq!(b.peer_addr(), Some(peer_b));
    eventually("node B to be active", || async {
        let ready = readyz(&b).await;
        ready["role"] == "active" && ready["engine"]["running"] == true
    })
    .await;

    // Watch both engines from now on.
    let a_slot: Arc<Mutex<Option<Arc<Running>>>> = Arc::default();
    let overlap = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sampler = {
        let (b, a_slot, overlap, stop) = (b.clone(), a_slot.clone(), overlap.clone(), stop.clone());
        tokio::spawn(async move {
            while !stop.load(Ordering::SeqCst) {
                let a = a_slot.lock().unwrap().clone();
                let scheduling =
                    |running: &Running| running.engine().is_some_and(|e| e.scheduling());
                if a.as_deref().is_some_and(scheduling) && scheduling(&b) {
                    overlap.store(true, Ordering::SeqCst);
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
    };

    let a = Arc::new(
        server::start(&config("a", NODE_A_TOKEN, peer_a, peer_b), hooks())
            .await
            .unwrap(),
    );
    *a_slot.lock().unwrap() = Some(a.clone());
    eventually("node A to take the alerts over", || async {
        let (ready_a, ready_b) = (readyz(&a).await, readyz(&b).await);
        ready_a["role"] == "active"
            && ready_a["engine"]["running"] == true
            && ready_b["role"] == "passive"
    })
    .await;
    // A while longer: it stays that way.
    tokio::time::sleep(Duration::from_secs(3)).await;
    stop.store(true, Ordering::SeqCst);
    sampler.await.unwrap();
    assert!(
        !overlap.load(Ordering::SeqCst),
        "both engines scheduled at once"
    );

    let events = witness.events();
    assert_eq!(
        events,
        [("b", "acquired"), ("b", "released"), ("a", "acquired")],
        "{events:?}"
    );
    let ready_b = readyz(&b).await;
    assert_eq!(ready_b["role"], "passive", "{ready_b}");
    assert_eq!(ready_b["peer"]["configured"], true, "{ready_b}");
    assert_eq!(ready_b["peer"]["reachable"], true, "{ready_b}");
    assert_eq!(ready_b["peer"]["last_seen_sending"], true, "{ready_b}");

    // Node A's peer listener, as node B asks it.
    let url = format!("http://{peer_a}/v1/peer/status");
    let status: Value = reqwest::Client::new()
        .get(&url)
        .bearer_auth(PEER_TOKEN)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(status["node"], "a", "{status}");
    assert_eq!(status["sending"], true, "{status}");
    assert_eq!(status["holds_lease"], true, "{status}");
    assert_eq!(status["ready"], true, "{status}");
    let unauthorized = reqwest::get(&url).await.unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    // Not on the main listener.
    let main = reqwest::Client::new()
        .get(format!("http://{}/v1/peer/status", a.local_addr()))
        .bearer_auth(PEER_TOKEN)
        .send()
        .await
        .unwrap();
    assert_ne!(main.status(), StatusCode::OK);

    *a_slot.lock().unwrap() = None;
    let a = Arc::try_unwrap(a).expect("only the test holds node A");
    let b = Arc::try_unwrap(b).expect("only the test holds node B");
    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

#[tokio::test]
async fn embedded_routes_use_the_supplied_notifier_and_keep_server_readiness() {
    use uptimefish_notify::{Dispatcher, Network, Notifier};
    let dir = tempfile::tempdir().unwrap();
    let config = test_config(dir.path());
    let notifier: Arc<dyn Notifier> =
        Arc::new(Dispatcher::new(Network::Public, Duration::from_secs(5), None).unwrap());
    let expected = notifier.clone();
    let integration = server::Integration {
        notifier,
        standby_notifier: Arc::new(|_| panic!("no standby configured")),
        routes: Box::new(move |state| {
            assert!(Arc::ptr_eq(state.dispatcher(), &expected));
            Router::new().route("/healthz", get(|| async { "embedded" }))
        }),
    };
    let running = server::start_with(&config, Hooks::default(), integration)
        .await
        .unwrap();
    let base = format!("http://{}", running.local_addr());
    let response = reqwest::get(format!("{base}/healthz")).await.unwrap();
    assert!(response.headers().contains_key("x-request-id"));
    assert_eq!(response.text().await.unwrap(), "embedded");
    assert_eq!(
        reqwest::get(format!("{base}/")).await.unwrap().status(),
        StatusCode::NOT_FOUND
    );
    assert!(readyz(&running).await.get("status").is_some());
    running.shutdown().await.unwrap();
}

#[tokio::test]
async fn conflicting_embedded_routes_never_start_the_witness() {
    use uptimefish_notify::{Dispatcher, Network};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut config = test_config(dir.path());
    config.witness = Some(uptimefish_server::config::WitnessConfig {
        url: url::Url::parse(&format!("http://{addr}/")).unwrap(),
        token: uptimefish_server::Secret::new(NODE_A_TOKEN),
        node: None,
        peer: None,
    });
    let integration = server::Integration {
        notifier: Arc::new(Dispatcher::new(Network::Public, Duration::from_secs(5), None).unwrap()),
        standby_notifier: Arc::new(|_| unreachable!()),
        routes: Box::new(|_| Router::new().route("/readyz", get(|| async { "conflict" }))),
    };
    let failed =
        tokio::spawn(
            async move { server::start_with(&config, Hooks::default(), integration).await },
        )
        .await
        .unwrap_err();
    assert!(failed.is_panic());
    assert!(
        tokio::time::timeout(Duration::from_secs(1), listener.accept())
            .await
            .is_err()
    );
}

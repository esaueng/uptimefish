//! The agent against the real server from this repository: an owner
//! creates an agent and its token and assigns monitors to it, the agent
//! runs them, and the results are stored under the agent's location.
//!
//! Monitors run on the core schedule grid, at least 20 s apart. Rather than
//! wait for a slot, the agent's clock is set just ahead of real time, so
//! the monitor's first slot comes about a second after the agent starts.
//! The server accepts results stamped up to five minutes ahead of it.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use reqwest::StatusCode;
use reqwest::header::{COOKIE, SET_COOKIE};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use uptimefish_agent::clock::{Clock, SystemClock};
use uptimefish_agent::config::{Config as AgentConfig, RetryPolicy};
use uptimefish_agent::{Hooks, run};
use uptimefish_core::schedule::first_due;
use uptimefish_core::{Interval, MonitorId, Timestamp};
use uptimefish_server::Config;
use uptimefish_server::config::DatabaseUrl;
use uptimefish_server::server::{self, Hooks as ServerHooks};

/// The system clock, `offset` ahead.
struct AheadClock {
    offset: Duration,
}

impl Clock for AheadClock {
    fn now(&self) -> Timestamp {
        SystemClock.now().saturating_add(self.offset)
    }
}

struct Client {
    http: reqwest::Client,
    base: String,
    cookie: String,
}

impl Client {
    async fn call(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Value {
        let mut request = self
            .http
            .request(method.clone(), format!("{}{path}", self.base))
            .header("x-uptimefish-csrf", "1")
            .header(COOKIE, &self.cookie);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        assert!(status.is_success(), "{method} {path}: {status} {body}");
        body
    }
}

async fn eventually<F, Fut>(what: &str, mut condition: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if condition().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("timed out waiting for {what}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_agent_runs_its_monitors_and_the_server_stores_the_results() {
    // The server, with agents enabled, over a temporary SQLite file.
    let dir = tempfile::tempdir().unwrap();
    let toml =
        "[server]\nlisten = \"127.0.0.1:0\"\n[log]\nlevel = \"warn\"\n[agents]\nenabled = true\n";
    let mut config = Config::from_sources(
        Some((Path::new("test.toml"), toml)),
        Vec::new(),
        |_| unreachable!(),
        || DatabaseUrl::SqliteMemory,
    )
    .unwrap();
    config.database = DatabaseUrl::Sqlite(dir.path().join("uptimefish.db"));
    let running = server::start(&config, ServerHooks::default())
        .await
        .unwrap();
    let addr = running.local_addr();
    let base = format!("http://{addr}");

    // An owner, an agent with its token, and two monitors run from it.
    let http = reqwest::Client::new();
    let setup = http
        .post(format!("{base}/api/v1/setup"))
        .header("x-uptimefish-csrf", "1")
        .json(&json!({"email": "owner@example.com", "password": "correct horse battery"}))
        .send()
        .await
        .unwrap();
    assert_eq!(setup.status(), StatusCode::CREATED);
    let cookie = setup.headers()[SET_COOKIE]
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_owned();
    let client = Client { http, base, cookie };
    let agent = client
        .call(
            reqwest::Method::POST,
            "/api/v1/agents",
            Some(json!({"name": "Office NAS"})),
        )
        .await;
    let agent_id = agent["id"].as_u64().unwrap();
    let token = agent["token"]["token"].as_str().unwrap().to_owned();
    let monitor = |name: &str, host: &str, port: u16| {
        json!({
            "name": name,
            "check": {"type": "tcp", "host": host, "port": port},
            "interval": 20,
            "timeout": 5000,
            "agent": agent_id
        })
    };
    // The server's own port, which the agent's allow_cidrs lists...
    let reachable = client
        .call(
            reqwest::Method::POST,
            "/api/v1/monitors",
            Some(monitor("Server", "127.0.0.1", addr.port())),
        )
        .await["id"]
        .as_u64()
        .unwrap();
    // ...and cloud metadata, which the agent's policy refuses.
    let metadata = client
        .call(
            reqwest::Method::POST,
            "/api/v1/monitors",
            Some(monitor("Metadata", "169.254.169.254", 80)),
        )
        .await["id"]
        .as_u64()
        .unwrap();

    // The agent, its clock set so the first monitor's slot is a second away.
    let token_file = dir.path().join("agent-token");
    std::fs::write(&token_file, format!("{token}\n")).unwrap();
    let agent_toml = format!(
        "server_url = \"http://{addr}\"\nallow_insecure_http = true\n\
         token_file = \"{}\"\nallow_cidrs = [\"127.0.0.1/32\"]\n",
        token_file.display()
    );
    let mut agent_config =
        AgentConfig::from_sources(Some((Path::new("agent.toml"), &agent_toml)), Vec::new())
            .unwrap();
    agent_config.pull_interval = Duration::from_millis(500);
    agent_config.push_interval = Duration::from_millis(500);
    agent_config.retry = RetryPolicy {
        initial_backoff: Duration::from_millis(100),
        max_backoff: Duration::from_secs(1),
        ..RetryPolicy::default()
    };
    let now = SystemClock.now();
    let slot = first_due(
        MonitorId(reachable),
        Interval::from_secs(20).unwrap(),
        now.saturating_add(Duration::from_secs(1)),
    );
    let offset = slot.duration_since(now).unwrap() - Duration::from_secs(1);
    let shutdown = CancellationToken::new();
    let agent_task = tokio::spawn(run(
        agent_config,
        Hooks {
            clock: Some(Arc::new(AheadClock { offset })),
            ..Hooks::default()
        },
        shutdown.clone(),
    ));

    let results = |id: u64| {
        let client = &client;
        async move {
            client
                .call(
                    reqwest::Method::GET,
                    &format!("/api/v1/monitors/{id}/results?from=0&to={}", i64::MAX),
                    None,
                )
                .await["items"]
                .as_array()
                .unwrap()
                .clone()
        }
    };
    eventually("the agent's result for the server's port", || async {
        !results(reachable).await.is_empty()
    })
    .await;
    let stored = results(reachable).await;
    assert!(
        stored.iter().all(|r| r["location"] == agent_id),
        "{stored:?}"
    );
    assert_eq!(stored[0]["outcome"]["state"], "up", "{stored:?}");
    let state = client
        .call(
            reqwest::Method::GET,
            &format!("/api/v1/monitors/{reachable}"),
            None,
        )
        .await;
    assert_eq!(state["state"]["status"], "up", "{state}");

    // The metadata monitor's first slot may be up to 20 s later.
    eventually("the agent's result for cloud metadata", || async {
        !results(metadata).await.is_empty()
    })
    .await;
    let stored = results(metadata).await;
    assert_eq!(stored[0]["location"], agent_id);
    assert_eq!(
        stored[0]["outcome"],
        json!({"state": "down", "failure": {"kind": "blocked_address"}}),
        "{stored:?}"
    );

    let listed = client
        .call(
            reqwest::Method::GET,
            &format!("/api/v1/agents/{agent_id}"),
            None,
        )
        .await;
    assert_eq!(listed["status"], "online", "{listed}");

    shutdown.cancel();
    tokio::time::timeout(Duration::from_secs(15), agent_task)
        .await
        .expect("the agent stops")
        .unwrap()
        .unwrap();
    running.shutdown().await.unwrap();
}

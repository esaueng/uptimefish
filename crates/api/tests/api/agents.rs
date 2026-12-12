//! Push agents: managing them, their tokens, and the endpoints they call.

use std::io::Write;
use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};
use uptimefish_core::schedule::first_due;
use uptimefish_core::{Interval, LocationId, MonitorId, Timestamp};

use crate::harness::{
    AgentReply, App, Auth, Recorded, Response, app, app_with, heartbeat_monitor, http_monitor,
};

const CONFIG: &str = "/api/v1/agent/config";
const RESULTS: &str = "/api/v1/agent/results";

async fn enabled() -> App {
    app_with(|config| config.agents_enabled = true).await
}

/// Creates an agent as `by`; returns its id and first token.
async fn agent(app: &App, by: &Auth, name: &str) -> (u64, Auth) {
    let response = app
        .post("/api/v1/agents")
        .auth(by)
        .json(json!({ "name": name }))
        .send()
        .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text);
    let id = response.body["id"].as_u64().unwrap();
    let token = response.body["token"]["token"].as_str().unwrap().to_owned();
    (id, Auth::Bearer(token))
}

/// Creates an HTTP monitor on agent `on` as `by`; returns its id.
async fn monitor_on(app: &App, by: &Auth, name: &str, on: u64) -> u64 {
    let mut body = http_monitor(name, 60);
    body["agent"] = json!(on);
    let response = app
        .post("/api/v1/monitors")
        .auth(by)
        .json(body)
        .send()
        .await;
    assert_eq!(response.status, StatusCode::CREATED, "{}", response.text);
    assert_eq!(response.body["agent"], on);
    response.body["id"].as_u64().unwrap()
}

/// One result in the wire form, `ago` before now.
fn result(app: &App, monitor: u64, ago: Duration) -> Value {
    let at = app.clock_now().as_unix_millis() - i64::try_from(ago.as_millis()).unwrap();
    json!({
        "monitor": monitor,
        "started_at": at,
        "elapsed": 120,
        "outcome": { "state": "up", "status": 200 }
    })
}

fn batch(id: &str, results: Vec<Value>) -> Value {
    json!({ "batch_id": id, "results": results })
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

/// The batches of results the API handed to the engine in `events`.
fn agent_batches(events: &[Recorded]) -> Vec<&Vec<uptimefish_core::CheckResult>> {
    events
        .iter()
        .filter_map(|event| match event {
            Recorded::AgentResults(results) => Some(results),
            _ => None,
        })
        .collect()
}

/// Posts `sent` until it is no longer turned away as still being processed:
/// the engine's answer reaches the API on another task, which then lets the
/// batch go.
async fn post_once_free(app: &App, token: &Auth, sent: &Value) -> Response {
    for _ in 0..100 {
        let response = app
            .post(RESULTS)
            .auth(token)
            .json(sent.clone())
            .send()
            .await;
        if response.status != StatusCode::SERVICE_UNAVAILABLE {
            return response;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("the batch stayed in flight");
}

/// Results the API handed to the engine, by monitor and location.
fn handed_over(app: &App) -> Vec<(MonitorId, LocationId)> {
    app.events
        .take()
        .into_iter()
        .filter_map(|event| match event {
            Recorded::AgentResults(results) => Some(results),
            _ => None,
        })
        .flatten()
        .map(|result| (result.monitor, result.location))
        .collect()
}

#[tokio::test]
async fn everything_is_hidden_while_agents_are_disabled() {
    let app = app().await;
    let owner = app.setup_owner().await;
    app.get("/api/v1/agents")
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    app.post("/api/v1/agents")
        .auth(&owner)
        .json(json!({ "name": "nas" }))
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    app.get(CONFIG)
        .auth(&Auth::Bearer("uwa_whatever".into()))
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    app.post(RESULTS)
        .auth(&Auth::Bearer("uwa_whatever".into()))
        .json(batch("b", vec![]))
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");

    let mut body = http_monitor("api", 60);
    body["agent"] = json!(1_u64 << 32);
    app.post("/api/v1/monitors")
        .auth(&owner)
        .json(body)
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    // Existing monitors show where they run from.
    let id = app.monitor(&owner, "api").await;
    let shown = app
        .get(&format!("/api/v1/monitors/{id}"))
        .auth(&owner)
        .send()
        .await;
    // Server-run monitors look as they did before agents existed.
    assert!(shown.body.get("agent").is_none(), "{}", shown.text);
}

#[tokio::test]
async fn owners_manage_agents_and_tokens_are_shown_once() {
    let app = enabled().await;
    let owner = app.setup_owner().await;
    let created = app
        .post("/api/v1/agents")
        .auth(&owner)
        .json(json!({ "name": "  Office NAS  " }))
        .send()
        .await;
    created.expect(StatusCode::CREATED, "");
    let id = created.body["id"].as_u64().unwrap();
    assert!(id >= 1 << 32, "agent ids sit above node ids: {id}");
    assert_eq!(created.body["name"], "Office NAS");
    assert_eq!(created.body["status"], "never_seen");
    assert_eq!(created.body["last_seen_at"], Value::Null);
    let secret = created.body["token"]["token"].as_str().unwrap().to_owned();
    assert!(secret.starts_with("uwa_"), "{secret}");
    assert_eq!(secret.len(), 68);

    let listed = app.get("/api/v1/agents").auth(&owner).send().await;
    listed.expect(StatusCode::OK, "");
    assert_eq!(listed.body["items"][0]["id"], id);
    assert_eq!(listed.body["items"][0]["monitors"], 0);
    assert!(listed.body["items"][0].get("token").is_none());
    let tokens = app
        .get(&format!("/api/v1/agents/{id}/tokens"))
        .auth(&owner)
        .send()
        .await;
    tokens.expect(StatusCode::OK, "");
    assert_eq!(tokens.body["items"].as_array().unwrap().len(), 1);
    assert!(!tokens.text.contains(&secret));
    assert!(!listed.text.contains(&secret));

    // Two tokens at most, so one can be rolled out before the other goes.
    let second = app
        .post(&format!("/api/v1/agents/{id}/tokens"))
        .auth(&owner)
        .send()
        .await;
    second.expect(StatusCode::CREATED, "");
    assert!(second.body["token"].as_str().unwrap().starts_with("uwa_"));
    app.post(&format!("/api/v1/agents/{id}/tokens"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::CONFLICT, "too_many_tokens");
    let first = tokens.body["items"][0]["id"].as_u64().unwrap();
    app.delete(&format!("/api/v1/agents/{id}/tokens/{first}"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NO_CONTENT, "");
    app.post(&format!("/api/v1/agents/{id}/tokens"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::CREATED, "");

    for name in ["", "   ", &"x".repeat(101)] {
        app.post("/api/v1/agents")
            .auth(&owner)
            .json(json!({ "name": name }))
            .send()
            .await
            .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    }

    app.delete(&format!("/api/v1/agents/{id}"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NO_CONTENT, "");
    app.get(&format!("/api/v1/agents/{id}"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
}

#[tokio::test]
async fn viewers_read_agents_and_admins_change_them() {
    let app = enabled().await;
    let owner = app.setup_owner().await;
    let admin = app.user(&owner, "admin@example.com", "admin").await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let (id, _) = agent(&app, &admin, "nas").await;

    app.get("/api/v1/agents")
        .auth(&viewer)
        .send()
        .await
        .expect(StatusCode::OK, "");
    app.get(&format!("/api/v1/agents/{id}"))
        .auth(&viewer)
        .send()
        .await
        .expect(StatusCode::OK, "");
    app.get(&format!("/api/v1/agents/{id}/tokens"))
        .auth(&viewer)
        .send()
        .await
        .expect(StatusCode::OK, "");
    app.post("/api/v1/agents")
        .auth(&viewer)
        .json(json!({ "name": "mine" }))
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "forbidden");
    app.post(&format!("/api/v1/agents/{id}/tokens"))
        .auth(&viewer)
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "forbidden");
    app.delete(&format!("/api/v1/agents/{id}/tokens/1"))
        .auth(&viewer)
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "forbidden");
    app.delete(&format!("/api/v1/agents/{id}"))
        .auth(&viewer)
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "forbidden");
    // A read-only API token reads like a viewer.
    let reader = app.token(&owner, true).await;
    app.get("/api/v1/agents")
        .auth(&reader)
        .send()
        .await
        .expect(StatusCode::OK, "");
    app.post("/api/v1/agents")
        .auth(&reader)
        .json(json!({ "name": "mine" }))
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "read_only_token");
}

#[tokio::test]
async fn the_agent_limit_is_enforced() {
    let app = app_with(|config| {
        config.agents_enabled = true;
        config.limits.max_agents = Some(1);
    })
    .await;
    let owner = app.setup_owner().await;
    let (id, _) = agent(&app, &owner, "one").await;
    app.post("/api/v1/agents")
        .auth(&owner)
        .json(json!({ "name": "two" }))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "limit_reached");
    app.delete(&format!("/api/v1/agents/{id}"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NO_CONTENT, "");
    agent(&app, &owner, "two").await;
}

#[tokio::test]
async fn accounts_cannot_reach_each_others_agents() {
    let app = enabled().await;
    let owner = app.setup_owner().await;
    let (id, _) = agent(&app, &owner, "nas").await;
    app.other_account("other@example.com").await;
    let other = app.session("other@example.com").await;

    let listed = app.get("/api/v1/agents").auth(&other).send().await;
    listed.expect(StatusCode::OK, "");
    assert_eq!(listed.body["items"], json!([]));
    for path in [
        format!("/api/v1/agents/{id}"),
        format!("/api/v1/agents/{id}/tokens"),
    ] {
        app.get(&path)
            .auth(&other)
            .send()
            .await
            .expect(StatusCode::NOT_FOUND, "not_found");
    }
    app.post(&format!("/api/v1/agents/{id}/tokens"))
        .auth(&other)
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    app.delete(&format!("/api/v1/agents/{id}/tokens/1"))
        .auth(&other)
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    app.delete(&format!("/api/v1/agents/{id}"))
        .auth(&other)
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    // Nor run a monitor from it.
    let mut body = http_monitor("sneaky", 60);
    body["agent"] = json!(id);
    app.post("/api/v1/monitors")
        .auth(&other)
        .json(body)
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    let theirs = app.monitor(&other, "theirs").await;
    app.put(&format!("/api/v1/monitors/{theirs}"))
        .auth(&other)
        .json({
            let mut body = http_monitor("theirs", 60);
            body["agent"] = json!(id);
            body
        })
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    // Still there for its owner.
    app.get(&format!("/api/v1/agents/{id}"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::OK, "");
}

#[tokio::test]
async fn monitors_move_between_the_server_and_agents() {
    let app = enabled().await;
    let owner = app.setup_owner().await;
    let (id, _) = agent(&app, &owner, "nas").await;
    let monitor = monitor_on(&app, &owner, "printer", id).await;
    assert_eq!(
        app.events.take(),
        vec![Recorded::Changed(MonitorId(monitor))]
    );

    // Left out keeps it on the agent.
    let kept = app
        .put(&format!("/api/v1/monitors/{monitor}"))
        .auth(&owner)
        .json(http_monitor("printer 2", 60))
        .send()
        .await;
    kept.expect(StatusCode::OK, "");
    assert_eq!(kept.body["agent"], id);
    // Heartbeat monitors are pinged, so they never run from an agent.
    let mut heartbeat = heartbeat_monitor("cron");
    heartbeat["agent"] = json!(id);
    app.post("/api/v1/monitors")
        .auth(&owner)
        .json(heartbeat.clone())
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    app.put(&format!("/api/v1/monitors/{monitor}"))
        .auth(&owner)
        .json(heartbeat_monitor("cron"))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    // Nor from an agent that does not exist.
    let mut body = http_monitor("printer", 60);
    body["agent"] = json!(id + 1);
    app.put(&format!("/api/v1/monitors/{monitor}"))
        .auth(&owner)
        .json(body)
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");

    let listed = app.get("/api/v1/agents").auth(&owner).send().await;
    assert_eq!(listed.body["items"][0]["monitors"], 1);
    app.delete(&format!("/api/v1/agents/{id}"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::CONFLICT, "in_use");

    app.events.take();
    let mut body = http_monitor("printer", 60);
    body["agent"] = Value::Null;
    let moved = app
        .put(&format!("/api/v1/monitors/{monitor}"))
        .auth(&owner)
        .json(body)
        .send()
        .await;
    moved.expect(StatusCode::OK, "");
    assert!(moved.body.get("agent").is_none(), "{}", moved.text);
    assert_eq!(
        app.events.take(),
        vec![Recorded::Changed(MonitorId(monitor))]
    );
    app.delete(&format!("/api/v1/agents/{id}"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NO_CONTENT, "");
}

#[tokio::test]
async fn agents_fetch_only_their_own_running_monitors() {
    let app = enabled().await;
    let owner = app.setup_owner().await;
    let (nas, nas_token) = agent(&app, &owner, "nas").await;
    let (lab, _) = agent(&app, &owner, "lab").await;
    let printer = monitor_on(&app, &owner, "printer", nas).await;
    let paused = monitor_on(&app, &owner, "paused", nas).await;
    app.post(&format!("/api/v1/monitors/{paused}/pause"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::OK, "");
    monitor_on(&app, &owner, "lab only", lab).await;
    app.monitor(&owner, "public").await;

    let config = app.get(CONFIG).auth(&nas_token).send().await;
    config.expect(StatusCode::OK, "");
    assert_eq!(config.body["agent"], json!({ "id": nas, "name": "nas" }));
    let monitors = config.body["monitors"].as_array().unwrap();
    assert_eq!(monitors.len(), 1, "{}", config.text);
    assert_eq!(monitors[0]["id"], printer);
    assert_eq!(monitors[0]["check"]["url"], "https://example.com/health");
    assert_eq!(config.headers["cache-control"], "no-store");

    let etag = config.headers["etag"].to_str().unwrap().to_owned();
    let unchanged = app
        .get(CONFIG)
        .auth(&nas_token)
        .header("if-none-match", &etag)
        .send()
        .await;
    assert_eq!(unchanged.status, StatusCode::NOT_MODIFIED);
    assert_eq!(unchanged.headers["etag"], etag.as_str());
    assert!(unchanged.text.is_empty());

    monitor_on(&app, &owner, "router", nas).await;
    let changed = app
        .get(CONFIG)
        .auth(&nas_token)
        .header("if-none-match", &etag)
        .send()
        .await;
    changed.expect(StatusCode::OK, "");
    assert_ne!(changed.headers["etag"], etag.as_str());
    assert_eq!(changed.body["monitors"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn agent_tokens_and_user_credentials_never_cross() {
    let app = enabled().await;
    let owner = app.setup_owner().await;
    let (_, agent_token) = agent(&app, &owner, "nas").await;
    let api_token = app.token(&owner, false).await;

    // User credentials never reach the agent endpoints.
    for auth in [&owner, &api_token] {
        app.get(CONFIG)
            .auth(auth)
            .send()
            .await
            .expect(StatusCode::UNAUTHORIZED, "unauthorized");
        app.post(RESULTS)
            .auth(auth)
            .json(batch("b", vec![]))
            .send()
            .await
            .expect(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    // Not even a session cookie alongside an agent-looking token.
    let Auth::Cookie(cookie) = &owner else {
        unreachable!()
    };
    app.get(CONFIG)
        .header("cookie", &format!("{}={cookie}", crate::harness::COOKIE))
        .send()
        .await
        .expect(StatusCode::UNAUTHORIZED, "unauthorized");
    for header in ["Bearer uwa_nope", "Bearer ", "Basic abc"] {
        app.get(CONFIG)
            .header("authorization", header)
            .send()
            .await
            .expect(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    // And agent tokens reach nothing else.
    for path in ["/api/v1/me", "/api/v1/monitors", "/api/v1/agents"] {
        app.get(path)
            .auth(&agent_token)
            .send()
            .await
            .expect(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    app.post("/api/v1/monitors")
        .auth(&agent_token)
        .json(http_monitor("x", 60))
        .send()
        .await
        .expect(StatusCode::UNAUTHORIZED, "unauthorized");
    // A user API token with the agent prefix's first letters is still a
    // user token: the prefixes differ.
    let Auth::Bearer(secret) = &api_token else {
        unreachable!()
    };
    assert!(!secret.starts_with("uwa_"));
    // The agent's own token works.
    app.get(CONFIG)
        .auth(&agent_token)
        .send()
        .await
        .expect(StatusCode::OK, "");
}

#[tokio::test]
async fn revoked_tokens_and_deleted_agents_stop_working() {
    let app = enabled().await;
    let owner = app.setup_owner().await;
    let (id, token) = agent(&app, &owner, "nas").await;
    app.get(CONFIG)
        .auth(&token)
        .send()
        .await
        .expect(StatusCode::OK, "");
    let tokens = app
        .get(&format!("/api/v1/agents/{id}/tokens"))
        .auth(&owner)
        .send()
        .await;
    let first = tokens.body["items"][0]["id"].as_u64().unwrap();
    app.delete(&format!("/api/v1/agents/{id}/tokens/{first}"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NO_CONTENT, "");
    app.get(CONFIG)
        .auth(&token)
        .send()
        .await
        .expect(StatusCode::UNAUTHORIZED, "unauthorized");
    let listed = app
        .get(&format!("/api/v1/agents/{id}/tokens"))
        .auth(&owner)
        .send()
        .await;
    assert!(listed.body["items"][0]["revoked_at"].is_u64());

    let second = app
        .post(&format!("/api/v1/agents/{id}/tokens"))
        .auth(&owner)
        .send()
        .await;
    let token = Auth::Bearer(second.body["token"].as_str().unwrap().to_owned());
    app.get(CONFIG)
        .auth(&token)
        .send()
        .await
        .expect(StatusCode::OK, "");
    app.delete(&format!("/api/v1/agents/{id}"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NO_CONTENT, "");
    app.get(CONFIG)
        .auth(&token)
        .send()
        .await
        .expect(StatusCode::UNAUTHORIZED, "unauthorized");
}

#[tokio::test]
async fn every_call_counts_as_the_agent_being_seen() {
    let app = enabled().await;
    let owner = app.setup_owner().await;
    let (id, token) = agent(&app, &owner, "nas").await;
    monitor_on(&app, &owner, "printer", id).await;
    app.advance(Duration::from_secs(30));
    app.post(RESULTS)
        .auth(&token)
        .json(batch("b-1", vec![]))
        .send()
        .await
        .expect(StatusCode::OK, "");
    let shown = app
        .get(&format!("/api/v1/agents/{id}"))
        .auth(&owner)
        .send()
        .await;
    assert_eq!(shown.body["status"], "online");
    assert_eq!(shown.body["last_seen_at"], app.clock_now().as_unix_millis());
    let tokens = app
        .get(&format!("/api/v1/agents/{id}/tokens"))
        .auth(&owner)
        .send()
        .await;
    assert_eq!(
        tokens.body["items"][0]["last_used_at"],
        app.clock_now().as_unix_millis()
    );

    // Three intervals of its shortest monitor (60 s), but at least two
    // minutes, after which it counts as offline.
    app.advance(Duration::from_secs(179));
    let shown = app
        .get(&format!("/api/v1/agents/{id}"))
        .auth(&owner)
        .send()
        .await;
    assert_eq!(shown.body["status"], "online");
    app.advance(Duration::from_secs(2));
    let shown = app
        .get(&format!("/api/v1/agents/{id}"))
        .auth(&owner)
        .send()
        .await;
    assert_eq!(shown.body["status"], "offline");
}

#[tokio::test]
async fn results_are_taken_only_for_the_agents_own_monitors() {
    let app = enabled().await;
    let owner = app.setup_owner().await;
    let (nas, token) = agent(&app, &owner, "nas").await;
    let (lab, _) = agent(&app, &owner, "lab").await;
    let printer = monitor_on(&app, &owner, "printer", nas).await;
    let paused = monitor_on(&app, &owner, "paused", nas).await;
    app.post(&format!("/api/v1/monitors/{paused}/pause"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::OK, "");
    let labs = monitor_on(&app, &owner, "lab only", lab).await;
    let public = app.monitor(&owner, "public").await;
    app.other_account("other@example.com").await;
    let other = app.session("other@example.com").await;
    let theirs = app.monitor(&other, "theirs").await;
    app.events.take();

    let reply = app
        .post(RESULTS)
        .auth(&token)
        .json(batch(
            "b-1",
            vec![
                result(&app, printer, Duration::from_secs(30)),
                result(&app, labs, Duration::from_secs(30)),
                result(&app, public, Duration::from_secs(30)),
                result(&app, theirs, Duration::from_secs(30)),
                result(&app, paused, Duration::from_secs(30)),
                result(&app, 999_999, Duration::from_secs(30)),
                result(&app, printer, Duration::from_secs(90)),
            ],
        ))
        .send()
        .await;
    reply.expect(StatusCode::OK, "");
    assert_eq!(
        reply.body,
        json!({
            "accepted": 2,
            "duplicate": false,
            "rejected": [
                { "index": 1, "monitor": labs, "reason": "not_assigned" },
                { "index": 2, "monitor": public, "reason": "not_assigned" },
                { "index": 3, "monitor": theirs, "reason": "not_assigned" },
                { "index": 4, "monitor": paused, "reason": "paused" },
                { "index": 5, "monitor": 999_999, "reason": "not_assigned" },
            ]
        })
    );
    // In time order, located at the agent.
    let events = app.events.take();
    let [Recorded::AgentResults(results)] = events.as_slice() else {
        panic!("{events:?}");
    };
    assert_eq!(results.len(), 2);
    assert!(results[0].started_at < results[1].started_at);
    assert!(results.iter().all(|r| r.monitor == MonitorId(printer)));
    assert!(results.iter().all(|r| r.location == LocationId(nas)));
}

#[tokio::test]
async fn replayed_batches_are_taken_once() {
    let app = enabled().await;
    let owner = app.setup_owner().await;
    let (nas, token) = agent(&app, &owner, "nas").await;
    let (_, lab_token) = agent(&app, &owner, "lab").await;
    let printer = monitor_on(&app, &owner, "printer", nas).await;
    app.events.take();

    let sent = batch("2026-01-01:7", vec![result(&app, printer, Duration::ZERO)]);
    let first = app
        .post(RESULTS)
        .auth(&token)
        .json(sent.clone())
        .send()
        .await;
    first.expect(StatusCode::OK, "");
    assert_eq!(first.body["accepted"], 1);
    assert_eq!(handed_over(&app).len(), 1);

    let again = app
        .post(RESULTS)
        .auth(&token)
        .json(sent.clone())
        .send()
        .await;
    again.expect(StatusCode::OK, "");
    assert_eq!(
        again.body,
        json!({ "accepted": 0, "duplicate": true, "rejected": [] })
    );
    assert!(handed_over(&app).is_empty());

    // Batch ids are per agent: another agent may use the same one, though
    // it cannot report on this agent's monitor.
    let other = app.post(RESULTS).auth(&lab_token).json(sent).send().await;
    other.expect(StatusCode::OK, "");
    assert_eq!(other.body["duplicate"], false);
    assert_eq!(other.body["rejected"][0]["reason"], "not_assigned");
    assert!(handed_over(&app).is_empty());

    for id in ["", "has space", &"x".repeat(65), "ünïcode"] {
        app.post(RESULTS)
            .auth(&token)
            .json(batch(id, vec![]))
            .send()
            .await
            .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid_batch_id");
    }
}

#[tokio::test]
async fn results_outside_the_time_window_are_refused() {
    let app = enabled().await;
    let owner = app.setup_owner().await;
    let (nas, token) = agent(&app, &owner, "nas").await;
    let printer = monitor_on(&app, &owner, "printer", nas).await;
    app.events.take();
    let now = app.clock_now().as_unix_millis();
    let at = |offset_ms: i64| {
        json!({
            "monitor": printer,
            "started_at": now + offset_ms,
            "elapsed": 100,
            "outcome": { "state": "down", "failure": { "kind": "timeout" } }
        })
    };
    let mut slow = at(0);
    slow["elapsed"] = json!(120_001);
    let reply = app
        .post(RESULTS)
        .auth(&token)
        .json(batch(
            "window",
            vec![
                at(-3_600_000),
                at(-3_600_001),
                at(300_000),
                at(300_001),
                slow,
            ],
        ))
        .send()
        .await;
    reply.expect(StatusCode::OK, "");
    assert_eq!(reply.body["accepted"], 2);
    assert_eq!(
        reply.body["rejected"],
        json!([
            { "index": 1, "monitor": printer, "reason": "too_old" },
            { "index": 3, "monitor": printer, "reason": "in_future" },
            { "index": 4, "monitor": printer, "reason": "invalid_elapsed" },
        ])
    );
    assert_eq!(handed_over(&app).len(), 2);
}

#[tokio::test]
async fn batch_bodies_are_capped_before_and_after_inflating() {
    let app = enabled().await;
    let owner = app.setup_owner().await;
    let (nas, token) = agent(&app, &owner, "nas").await;
    let printer = monitor_on(&app, &owner, "printer", nas).await;
    app.events.take();

    // Gzip is accepted.
    let body = batch("gz", vec![result(&app, printer, Duration::ZERO)]).to_string();
    let reply = app
        .post(RESULTS)
        .auth(&token)
        .header("content-encoding", "gzip")
        .bytes(gzip(body.as_bytes()), Some("application/json"))
        .send()
        .await;
    reply.expect(StatusCode::OK, "");
    assert_eq!(reply.body["accepted"], 1);

    // Over 256 KiB as sent.
    let padding = "x".repeat(300 * 1024);
    let big = json!({ "batch_id": "big", "results": [], "padding": padding }).to_string();
    app.post(RESULTS)
        .auth(&token)
        .raw(big.clone(), Some("application/json"))
        .send()
        .await
        .expect(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large");

    // A gzip bomb: a few KiB that inflate past 1 MiB.
    let bomb = format!(
        "{{\"batch_id\":\"bomb\",\"results\":[],\"padding\":\"{}\"}}",
        " ".repeat(8 * 1024 * 1024)
    );
    let compressed = gzip(bomb.as_bytes());
    assert!(compressed.len() < 64 * 1024, "{}", compressed.len());
    app.post(RESULTS)
        .auth(&token)
        .header("content-encoding", "gzip")
        .bytes(compressed, Some("application/json"))
        .send()
        .await
        .expect(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large");
    // Under 1 MiB inflated is fine, though over 256 KiB.
    let fine = json!({
        "batch_id": "fine",
        "results": [],
        "padding": " ".repeat(512 * 1024)
    })
    .to_string();
    app.post(RESULTS)
        .auth(&token)
        .header("content-encoding", "gzip")
        .bytes(gzip(fine.as_bytes()), Some("application/json"))
        .send()
        .await
        .expect(StatusCode::OK, "");

    app.post(RESULTS)
        .auth(&token)
        .header("content-encoding", "gzip")
        .bytes(b"not gzip".to_vec(), Some("application/json"))
        .send()
        .await
        .expect(StatusCode::BAD_REQUEST, "invalid_gzip");
    app.post(RESULTS)
        .auth(&token)
        .header("content-encoding", "br")
        .raw("{}", Some("application/json"))
        .send()
        .await
        .expect(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_encoding");
    app.post(RESULTS)
        .auth(&token)
        .raw("{}", Some("text/plain"))
        .send()
        .await
        .expect(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media_type");
    app.post(RESULTS)
        .auth(&token)
        .raw("{", Some("application/json"))
        .send()
        .await
        .expect(StatusCode::BAD_REQUEST, "invalid_json");
    app.post(RESULTS)
        .auth(&token)
        .json(json!({ "batch_id": "shape", "results": "nope" }))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid_body");
    let many: Vec<Value> = (0..1001)
        .map(|_| result(&app, printer, Duration::ZERO))
        .collect();
    app.post(RESULTS)
        .auth(&token)
        .json(batch("many", many))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "too_many_results");
    // Only the first, gzip, batch got through.
    assert_eq!(handed_over(&app).len(), 1);
}

#[tokio::test]
async fn bodies_are_not_read_without_a_valid_token() {
    let app = enabled().await;
    app.setup_owner().await;
    let padding = "x".repeat(300 * 1024);
    app.post(RESULTS)
        .auth(&Auth::Bearer("uwa_nope".into()))
        .raw(padding, Some("application/json"))
        .send()
        .await
        .expect(StatusCode::UNAUTHORIZED, "unauthorized");
}

/// A result at `slot` plus `offset` milliseconds, in the wire form.
fn result_at(monitor: u64, slot: Timestamp, offset: i64, up: bool) -> Value {
    let outcome = if up {
        json!({ "state": "up", "status": 200 })
    } else {
        json!({ "state": "down", "failure": { "kind": "timeout" } })
    };
    json!({
        "monitor": monitor,
        "started_at": slot.as_unix_millis() + offset,
        "elapsed": 120,
        "outcome": outcome
    })
}

#[tokio::test]
async fn only_one_result_per_slot_is_handed_on() {
    let app = enabled().await;
    let owner = app.setup_owner().await;
    let (nas, token) = agent(&app, &owner, "nas").await;
    let printer = monitor_on(&app, &owner, "printer", nas).await;
    app.events.take();

    // A leaked token's flood: 200 results for one slot, a millisecond
    // apart, alternating outcomes, and one for the next slot.
    let minute = Interval::from_secs(60).unwrap();
    let back = Timestamp::from_unix_millis(app.clock_now().as_unix_millis() - 600_000);
    let slot = first_due(MonitorId(printer), minute, back);
    let mut results: Vec<Value> = (0..200)
        .map(|i| result_at(printer, slot, i, i % 2 == 0))
        .collect();
    results.push(result_at(printer, slot, 60_000, true));
    let reply = app
        .post(RESULTS)
        .auth(&token)
        .json(batch("flood", results))
        .send()
        .await;
    reply.expect(StatusCode::OK, "");
    // All taken, as a repeat is, but only the first of each slot goes on.
    assert_eq!(reply.body["accepted"], 201);
    assert_eq!(reply.body["rejected"], json!([]));
    let events = app.events.take();
    let [Recorded::AgentResults(results)] = events.as_slice() else {
        panic!("{events:?}");
    };
    let times: Vec<i64> = results
        .iter()
        .map(|r| r.started_at.as_unix_millis())
        .collect();
    assert_eq!(
        times,
        [slot.as_unix_millis(), slot.as_unix_millis() + 60_000]
    );
}

#[tokio::test]
async fn each_agent_hands_on_a_limited_number_of_results() {
    let app = enabled().await;
    let owner = app.setup_owner().await;
    let (nas, token) = agent(&app, &owner, "nas").await;
    let (lab, lab_token) = agent(&app, &owner, "lab").await;
    let minute = Interval::from_secs(60).unwrap();
    // 50 slots in the last hour for each monitor, so 20 monitors fill a
    // batch of 1000 with results in distinct slots.
    let mut monitors = Vec::new();
    for n in 0..20 {
        monitors.push(monitor_on(&app, &owner, &format!("m{n}"), nas).await);
    }
    let lab_monitor = monitor_on(&app, &owner, "lab", lab).await;
    let full = |monitors: &[u64]| -> Vec<Value> {
        let back = Timestamp::from_unix_millis(app.clock_now().as_unix_millis() - 3_000_000);
        monitors
            .iter()
            .flat_map(|&id| {
                let first = first_due(MonitorId(id), minute, back);
                (0..50).map(move |k| result_at(id, first, k * 60_000, true))
            })
            .collect()
    };
    app.events.take();

    // 20 monitors a minute each are under the floor of 1,000 a minute:
    // one full batch goes through...
    let reply = app
        .post(RESULTS)
        .auth(&token)
        .json(batch("b-0", full(&monitors)))
        .send()
        .await;
    reply.expect(StatusCode::OK, "");
    assert_eq!(reply.body["accepted"], 1000);
    assert_eq!(handed_over(&app).len(), 1000);
    // ...and the next waits, taking nothing.
    let limited = app
        .post(RESULTS)
        .auth(&token)
        .json(batch("b-1", full(&monitors)))
        .send()
        .await;
    limited.expect(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
    assert!(limited.headers.contains_key("retry-after"));
    assert!(handed_over(&app).is_empty());
    // A batch with nothing to hand on still answers.
    app.post(RESULTS)
        .auth(&token)
        .json(batch("empty", vec![]))
        .send()
        .await
        .expect(StatusCode::OK, "");
    // Another agent has its own allowance.
    app.post(RESULTS)
        .auth(&lab_token)
        .client_ip("192.0.2.7")
        .json(batch("lab", full(&[lab_monitor])))
        .send()
        .await
        .expect(StatusCode::OK, "");
    assert_eq!(handed_over(&app).len(), 50);
}

#[tokio::test]
async fn an_agent_with_many_monitors_gets_a_larger_allowance() {
    let app = enabled().await;
    let owner = app.setup_owner().await;
    let (nas, token) = agent(&app, &owner, "nas").await;
    // 200 monitors every 20 s produce 600 results a minute, so the agent
    // may send 2,400 a minute rather than the floor of 1,000.
    let every = Interval::from_secs(20).unwrap();
    let mut monitors = Vec::new();
    for n in 0..200 {
        let mut body = http_monitor(&format!("m{n}"), 20);
        body["agent"] = json!(nas);
        let response = app
            .post("/api/v1/monitors")
            .auth(&owner)
            .json(body)
            .send()
            .await;
        assert_eq!(response.status, StatusCode::CREATED, "{}", response.text);
        monitors.push(response.body["id"].as_u64().unwrap());
    }
    // 1,000 results in distinct slots: 100 monitors, 10 slots each.
    let full = |round: i64| -> Vec<Value> {
        let back = Timestamp::from_unix_millis(app.clock_now().as_unix_millis() - 3_000_000);
        monitors[..100]
            .iter()
            .flat_map(|&id| {
                let first = first_due(MonitorId(id), every, back);
                (0..10).map(move |k| result_at(id, first, (round * 10 + k) * 20_000, true))
            })
            .collect()
    };
    app.events.take();
    for round in 0..2 {
        let reply = app
            .post(RESULTS)
            .auth(&token)
            .json(batch(&format!("b-{round}"), full(round)))
            .send()
            .await;
        reply.expect(StatusCode::OK, "");
    }
    assert_eq!(handed_over(&app).len(), 2000);
    app.post(RESULTS)
        .auth(&token)
        .json(batch("b-2", full(2)))
        .send()
        .await
        .expect(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
}

#[tokio::test]
async fn each_agent_is_rate_limited() {
    let app = enabled().await;
    let owner = app.setup_owner().await;
    let (_, token) = agent(&app, &owner, "nas").await;
    let (_, other) = agent(&app, &owner, "lab").await;
    for _ in 0..120 {
        app.get(CONFIG)
            .auth(&token)
            .send()
            .await
            .expect(StatusCode::OK, "");
    }
    let limited = app.get(CONFIG).auth(&token).send().await;
    limited.expect(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
    assert!(limited.headers.contains_key("retry-after"));
    // Another agent behind another address is unaffected.
    app.get(CONFIG)
        .auth(&other)
        .client_ip("192.0.2.7")
        .send()
        .await
        .expect(StatusCode::OK, "");
}

#[tokio::test]
async fn monitors_on_the_server_carry_no_agent_field_even_when_enabled() {
    let app = enabled().await;
    let owner = app.setup_owner().await;
    let (nas, _) = agent(&app, &owner, "nas").await;
    let server = app.monitor(&owner, "public").await;
    let on_agent = monitor_on(&app, &owner, "printer", nas).await;
    let listed = app.get("/api/v1/monitors").auth(&owner).send().await;
    listed.expect(StatusCode::OK, "");
    for item in listed.body["items"].as_array().unwrap() {
        if item["id"] == server {
            assert!(item.get("agent").is_none(), "{item}");
        } else {
            assert_eq!(item["id"], on_agent);
            assert_eq!(item["agent"], nas);
        }
    }
}

#[tokio::test]
async fn a_batch_that_could_not_be_stored_is_not_remembered() {
    let app = enabled().await;
    let owner = app.setup_owner().await;
    let (nas, token) = agent(&app, &owner, "nas").await;
    let printer = monitor_on(&app, &owner, "printer", nas).await;
    app.events.take();
    let sent = batch("b-1", vec![result(&app, printer, Duration::ZERO)]);

    app.events.agent_reply(AgentReply::Failed);
    let refused = app
        .post(RESULTS)
        .auth(&token)
        .json(sent.clone())
        .send()
        .await;
    refused.expect(StatusCode::SERVICE_UNAVAILABLE, "retry_later");
    assert_eq!(refused.headers["retry-after"], "5");
    assert_eq!(handed_over(&app).len(), 1);

    // Sent again once the engine can store it: taken, then remembered.
    app.events.agent_reply(AgentReply::Handled);
    let taken = app
        .post(RESULTS)
        .auth(&token)
        .json(sent.clone())
        .send()
        .await;
    taken.expect(StatusCode::OK, "");
    assert_eq!(taken.body["accepted"], 1);
    assert_eq!(taken.body["duplicate"], false);
    assert_eq!(handed_over(&app).len(), 1);
    let again = app.post(RESULTS).auth(&token).json(sent).send().await;
    assert_eq!(again.body["duplicate"], true);
    assert!(
        handed_over(&app).is_empty(),
        "a remembered batch is not handed over"
    );
}

#[tokio::test]
async fn a_batch_the_engine_does_not_confirm_in_time_is_not_remembered() {
    let app = app_with(|config| {
        config.agents_enabled = true;
        config.agent_results_timeout = Duration::from_millis(50);
    })
    .await;
    let owner = app.setup_owner().await;
    let (nas, token) = agent(&app, &owner, "nas").await;
    let printer = monitor_on(&app, &owner, "printer", nas).await;
    let sent = batch("slow", vec![result(&app, printer, Duration::ZERO)]);
    app.events.agent_reply(AgentReply::Hold);
    let slow = app
        .post(RESULTS)
        .auth(&token)
        .json(sent.clone())
        .send()
        .await;
    slow.expect(StatusCode::SERVICE_UNAVAILABLE, "retry_later");
    assert!(slow.headers.get("retry-after").is_some());
    app.events.release(true);
    // Once the engine is done, the batch is taken again: it was never
    // remembered as seen.
    app.events.agent_reply(AgentReply::Handled);
    let taken = post_once_free(&app, &token, &sent).await;
    taken.expect(StatusCode::OK, "");
    assert_eq!(taken.body["duplicate"], false);
}

/// A request that timed out leaves its batch with the engine. Until the
/// engine is done with it, the same batch sent again is turned away without
/// queuing anything more, so retries cannot pile up.
#[tokio::test]
async fn a_batch_still_being_processed_is_not_queued_again() {
    let app = app_with(|config| {
        config.agents_enabled = true;
        config.agent_results_timeout = Duration::from_millis(50);
    })
    .await;
    let owner = app.setup_owner().await;
    let (nas, token) = agent(&app, &owner, "nas").await;
    let printer = monitor_on(&app, &owner, "printer", nas).await;
    let sent = batch("stuck", vec![result(&app, printer, Duration::ZERO)]);
    app.events.take();
    app.events.agent_reply(AgentReply::Hold);
    app.post(RESULTS)
        .auth(&token)
        .json(sent.clone())
        .send()
        .await
        .expect(StatusCode::SERVICE_UNAVAILABLE, "retry_later");
    assert_eq!(agent_batches(&app.events.take()).len(), 1);
    for _ in 0..3 {
        let again = app
            .post(RESULTS)
            .auth(&token)
            .json(sent.clone())
            .send()
            .await;
        again.expect(StatusCode::SERVICE_UNAVAILABLE, "retry_later");
        assert!(again.headers.get("retry-after").is_some());
    }
    assert!(
        agent_batches(&app.events.take()).is_empty(),
        "nothing queued while the first is processed"
    );
    // Another batch from the same agent is not held up.
    app.events.agent_reply(AgentReply::Handled);
    let other = batch("other", vec![result(&app, printer, Duration::from_secs(1))]);
    app.post(RESULTS)
        .auth(&token)
        .json(other)
        .send()
        .await
        .expect(StatusCode::OK, "");
    app.events.take();

    // The engine finishes the first: the claim goes with it, and the batch
    // is taken again.
    app.events.release(true);
    let taken = post_once_free(&app, &token, &sent).await;
    taken.expect(StatusCode::OK, "");
    assert_eq!(taken.body["duplicate"], false);
    assert_eq!(agent_batches(&app.events.take()).len(), 1);
    // And remembered now.
    let again = app.post(RESULTS).auth(&token).json(sent).send().await;
    again.expect(StatusCode::OK, "");
    assert_eq!(again.body["duplicate"], true);
}

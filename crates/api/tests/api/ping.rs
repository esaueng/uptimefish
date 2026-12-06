//! Heartbeat pings and the health check.

use std::time::Duration;

use axum::http::{Method, StatusCode};
use uptimeworker_core::{MonitorId, Timestamp};

use crate::harness::{App, Auth, Recorded, START, app, heartbeat_monitor, http_monitor};

/// A heartbeat monitor made through the API, and its ping token.
async fn pinged_monitor(app: &App) -> (Auth, u64, String) {
    let owner = app.setup_owner().await;
    let response = app
        .post("/api/v1/monitors")
        .auth(&owner)
        .json(heartbeat_monitor("Backup"))
        .send()
        .await;
    response.expect(StatusCode::CREATED, "");
    app.events.take();
    let token = response.body["ping_token"].as_str().unwrap().to_owned();
    (owner, response.body["id"].as_u64().unwrap(), token)
}

#[tokio::test]
async fn pings_are_recorded() {
    let app = app().await;
    let (owner, id, token) = pinged_monitor(&app).await;
    for method in [Method::GET, Method::POST, Method::HEAD] {
        let response = app
            .call(method.clone(), &format!("/ping/{token}"))
            .no_csrf()
            .send()
            .await;
        assert_eq!(response.status, StatusCode::OK, "{method}");
        if method != Method::HEAD {
            assert_eq!(response.text, "OK\n");
        }
        app.advance(Duration::from_secs(1));
    }
    let at = |s: i64| Timestamp::from_unix_millis(START + s * 1000);
    let monitor = MonitorId(id);
    assert_eq!(
        app.events.take(),
        [
            Recorded::Heartbeat(monitor, at(0)),
            Recorded::Heartbeat(monitor, at(1)),
            Recorded::Heartbeat(monitor, at(2)),
        ]
    );
    let view = app
        .get(&format!("/api/v1/monitors/{id}"))
        .auth(&owner)
        .send()
        .await;
    assert_eq!(view.body["last_ping_at"], START + 2000);
    assert_eq!(view.body["has_ping_token"], true);
}

#[tokio::test]
async fn unknown_and_paused_look_the_same() {
    let app = app().await;
    let (owner, id, token) = pinged_monitor(&app).await;
    let unknown = app.get("/ping/not-a-real-token").send().await;
    unknown.expect(StatusCode::NOT_FOUND, "not_found");
    app.post(&format!("/api/v1/monitors/{id}/pause"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::OK, "");
    let paused = app.get(&format!("/ping/{token}")).send().await;
    paused.expect(StatusCode::NOT_FOUND, "not_found");
    assert_eq!(paused.text, unknown.text);
    assert_eq!(
        paused.headers.get("content-type"),
        unknown.headers.get("content-type")
    );
    let long = format!("/ping/{}", "a".repeat(200));
    app.get(&long)
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    assert!(
        !app.events
            .take()
            .iter()
            .any(|e| matches!(e, Recorded::Heartbeat(..)))
    );
}

#[tokio::test]
async fn bodies_are_capped() {
    let app = app().await;
    let (_, _, token) = pinged_monitor(&app).await;
    app.post(&format!("/ping/{token}"))
        .raw("x".repeat(2000), Some("text/plain"))
        .send()
        .await
        .expect(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large");
    app.post(&format!("/ping/{token}"))
        .raw("backup finished", Some("text/plain"))
        .send()
        .await
        .expect(StatusCode::OK, "");
}

#[tokio::test]
async fn pings_are_rate_limited() {
    let app = app().await;
    let (_, _, token) = pinged_monitor(&app).await;
    for _ in 0..10 {
        app.get(&format!("/ping/{token}"))
            .send()
            .await
            .expect(StatusCode::OK, "");
    }
    let limited = app.get(&format!("/ping/{token}")).send().await;
    limited.expect(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
    assert!(limited.headers.contains_key("retry-after"));
    app.advance(Duration::from_secs(6));
    app.get(&format!("/ping/{token}"))
        .send()
        .await
        .expect(StatusCode::OK, "");

    // Per address too, whatever the token.
    for _ in 0..120 {
        app.get("/ping/unknown")
            .client_ip("203.0.113.9")
            .send()
            .await;
    }
    app.get("/ping/unknown")
        .client_ip("203.0.113.9")
        .send()
        .await
        .expect(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
}

#[tokio::test]
async fn heartbeat_tokens_are_shown_once_and_can_be_replaced() {
    let app = app().await;
    let (owner, id, token) = pinged_monitor(&app).await;
    assert_eq!(token.len(), 64);
    let view = app
        .get(&format!("/api/v1/monitors/{id}"))
        .auth(&owner)
        .send()
        .await;
    assert_eq!(view.body["has_ping_token"], true);
    assert!(view.body.get("ping_token").is_none());
    assert!(!view.text.contains(&token));
    let list = app.get("/api/v1/monitors").auth(&owner).send().await;
    assert!(!list.text.contains(&token));

    let fresh = app
        .post(&format!("/api/v1/monitors/{id}/ping-token"))
        .auth(&owner)
        .send()
        .await;
    fresh.expect(StatusCode::OK, "");
    let new_token = fresh.body["ping_token"].as_str().unwrap().to_owned();
    assert_eq!(
        fresh.body["ping_url"],
        format!("https://uptime.example/ping/{new_token}")
    );
    app.get(&format!("/ping/{token}"))
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    app.get(&format!("/ping/{new_token}"))
        .send()
        .await
        .expect(StatusCode::OK, "");

    // Becoming an HTTP monitor drops the token; becoming a heartbeat
    // monitor again issues a new one, once.
    let http = app
        .put(&format!("/api/v1/monitors/{id}"))
        .auth(&owner)
        .json(http_monitor("Backup", 60))
        .send()
        .await;
    assert_eq!(http.body["has_ping_token"], false);
    app.get(&format!("/ping/{new_token}"))
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    app.post(&format!("/api/v1/monitors/{id}/ping-token"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "not_heartbeat");
    let back = app
        .put(&format!("/api/v1/monitors/{id}"))
        .auth(&owner)
        .json(heartbeat_monitor("Backup"))
        .send()
        .await;
    back.expect(StatusCode::OK, "");
    let third = back.body["ping_token"].as_str().unwrap();
    app.get(&format!("/ping/{third}"))
        .send()
        .await
        .expect(StatusCode::OK, "");
    let again = app
        .put(&format!("/api/v1/monitors/{id}"))
        .auth(&owner)
        .json(heartbeat_monitor("Backup renamed"))
        .send()
        .await;
    assert!(again.body.get("ping_token").is_none(), "{}", again.text);
}

#[tokio::test]
async fn healthz() {
    let app = app().await;
    let response = app.get("/healthz").send().await;
    response.expect(StatusCode::OK, "");
    assert_eq!(response.body["status"], "ok");
}

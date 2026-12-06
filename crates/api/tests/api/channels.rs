//! Notification channels: redaction, partial updates, tests and links.

use axum::Router;
use axum::http::StatusCode;
use axum::routing::post;
use serde_json::{Value, json};
use uptimeworker_storage::{AccountId, ChannelId};

use crate::harness::{Recorded, app, app_with};

const SECRET_URL: &str = "https://hooks.slack.com/services/T000/B000/SECRETPART";
const SIGNING_SECRET: &str = "whsec-very-secret-value";

async fn stored(app: &crate::harness::App, id: u64) -> Value {
    app.store
        .channel(AccountId(1), ChannelId(id))
        .await
        .unwrap()
        .config
        .expose()
        .clone()
}

#[tokio::test]
async fn responses_redact_secrets() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let created = app
        .post("/api/v1/channels")
        .auth(&owner)
        .json(json!({ "name": "Ops", "config": { "kind": "slack", "url": SECRET_URL } }))
        .send()
        .await;
    created.expect(StatusCode::CREATED, "");
    assert_eq!(created.body["kind"], "slack");
    assert_eq!(created.body["config"], json!({ "kind": "slack" }));
    assert_eq!(created.body["enabled"], true);
    assert!(!created.text.contains("SECRETPART"));
    let id = created.body["id"].as_u64().unwrap();

    for path in [
        "/api/v1/channels".to_owned(),
        format!("/api/v1/channels/{id}"),
    ] {
        let response = app.get(&path).auth(&owner).send().await;
        response.expect(StatusCode::OK, "");
        assert!(!response.text.contains("SECRETPART"), "{path}");
    }

    let email = app
        .post("/api/v1/channels")
        .auth(&owner)
        .json(json!({ "name": "Mail", "config": { "kind": "email", "recipients": ["a@example.com", "b@example.com"] } }))
        .send()
        .await;
    assert_eq!(
        email.body["config"],
        json!({ "kind": "email", "recipient_count": 2 })
    );
    assert!(!email.text.contains("a@example.com"));
}

#[tokio::test]
async fn validation_uses_notify_rules() {
    let app = app_with(|config| config.network = uptimeworker_notify::Network::Public).await;
    let owner = app.setup_owner().await;
    let send = |config: Value| {
        app.post("/api/v1/channels")
            .auth(&owner)
            .json(json!({ "name": "x", "config": config }))
            .send()
    };
    send(json!({ "kind": "slack", "url": "http://hooks.slack.com/x" }))
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    send(json!({ "kind": "webhook", "url": "https://127.0.0.1/hook" }))
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    send(json!({ "kind": "carrier_pigeon" }))
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid_body");
    send(json!({ "kind": "email", "recipients": [] }))
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
}

#[tokio::test]
async fn partial_updates_keep_stored_secrets() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let created = app
        .post("/api/v1/channels")
        .auth(&owner)
        .json(json!({
            "name": "Hook",
            "config": {
                "kind": "webhook",
                "url": "https://hooks.example/secret-path",
                "signing_secret": SIGNING_SECRET
            }
        }))
        .send()
        .await;
    created.expect(StatusCode::CREATED, "");
    assert!(!created.text.contains(SIGNING_SECRET));
    let id = created.body["id"].as_u64().unwrap();
    let path = format!("/api/v1/channels/{id}");

    let renamed = app
        .patch(&path)
        .auth(&owner)
        .json(json!({ "name": "Renamed", "enabled": false }))
        .send()
        .await;
    renamed.expect(StatusCode::OK, "");
    assert_eq!(renamed.body["name"], "Renamed");
    assert_eq!(renamed.body["enabled"], false);
    assert_eq!(stored(&app, id).await["signing_secret"], SIGNING_SECRET);

    // A config change that leaves the secrets out keeps them.
    app.patch(&path)
        .auth(&owner)
        .json(json!({ "config": { "kind": "webhook", "headers": [["X-Team", "ops"]] } }))
        .send()
        .await
        .expect(StatusCode::OK, "");
    let config = stored(&app, id).await;
    assert_eq!(config["signing_secret"], SIGNING_SECRET);
    assert_eq!(config["url"], "https://hooks.example/secret-path");
    assert_eq!(config["headers"], json!([["X-Team", "ops"]]));

    // `null` clears an optional secret.
    app.patch(&path)
        .auth(&owner)
        .json(json!({ "config": { "signing_secret": null } }))
        .send()
        .await
        .expect(StatusCode::OK, "");
    assert_eq!(stored(&app, id).await["signing_secret"], Value::Null);

    // Changing kind replaces the config, so required fields must be given.
    app.patch(&path)
        .auth(&owner)
        .json(json!({ "config": { "kind": "slack" } }))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid_body");
    let slack = app
        .patch(&path)
        .auth(&owner)
        .json(json!({ "config": { "kind": "slack", "url": SECRET_URL } }))
        .send()
        .await;
    slack.expect(StatusCode::OK, "");
    assert_eq!(slack.body["kind"], "slack");
    assert_eq!(
        stored(&app, id).await,
        json!({ "kind": "slack", "url": SECRET_URL })
    );

    app.delete(&path)
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NO_CONTENT, "");
}

#[tokio::test]
async fn test_notifications_report_delivery() {
    let app = app().await;
    let owner = app.setup_owner().await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let receiver = Router::new()
        .route("/ok", post(|| async { "thanks" }))
        .route("/gone", post(|| async { StatusCode::GONE }));
    let server = tokio::spawn(async move { axum::serve(listener, receiver).await });

    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_address = closed.local_addr().unwrap();
    drop(closed);

    let channel = |url: String| {
        let app = &app;
        let owner = owner.clone();
        async move {
            let response = app
                .post("/api/v1/channels")
                .auth(&owner)
                .json(json!({ "name": "Hook", "config": { "kind": "webhook", "url": url } }))
                .send()
                .await;
            response.expect(StatusCode::CREATED, "");
            response.body["id"].as_u64().unwrap()
        }
    };
    let ok = channel(format!("http://{address}/ok")).await;
    let gone = channel(format!("http://{address}/gone")).await;
    let refused = channel(format!("http://{closed_address}/hook")).await;

    let delivered = app
        .post(&format!("/api/v1/channels/{ok}/test"))
        .auth(&owner)
        .send()
        .await;
    delivered.expect(StatusCode::OK, "");
    assert_eq!(delivered.body["delivered"], true);
    app.post(&format!("/api/v1/channels/{gone}/test"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::BAD_GATEWAY, "delivery_http_rejected");
    app.post(&format!("/api/v1/channels/{refused}/test"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::SERVICE_UNAVAILABLE, "delivery_transport");

    let log = app
        .store
        .deliveries(AccountId(1), uptimeworker_storage::Page::first(10))
        .await
        .unwrap();
    assert_eq!(log.len(), 3);
    assert!(log.iter().all(|d| d.event == "test"));
    assert_eq!(log.iter().filter(|d| d.ok).count(), 1);
    server.abort();
}

#[tokio::test]
async fn email_tests_respect_the_monthly_allowance() {
    let app = app_with(|config| {
        config.limits.monthly_alert_emails = Some(0);
    })
    .await;
    let owner = app.setup_owner().await;
    let created = app
        .post("/api/v1/channels")
        .auth(&owner)
        .json(json!({ "name": "Mail", "config": { "kind": "email", "recipients": ["a@example.com"] } }))
        .send()
        .await;
    let id = created.body["id"].as_u64().unwrap();
    app.post(&format!("/api/v1/channels/{id}/test"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::TOO_MANY_REQUESTS, "email_limit_reached");
}

#[tokio::test]
async fn link_and_unlink_monitors() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let monitor = app.monitor(&owner, "Site").await;
    let mut channels = Vec::new();
    for name in ["A", "B"] {
        let response = app
            .post("/api/v1/channels")
            .auth(&owner)
            .json(json!({ "name": name, "config": { "kind": "slack", "url": SECRET_URL } }))
            .send()
            .await;
        channels.push(response.body["id"].as_u64().unwrap());
    }
    app.events.take();
    let base = format!("/api/v1/monitors/{monitor}/channels");
    let linked = app
        .put(&format!("{base}/{}", channels[0]))
        .auth(&owner)
        .send()
        .await;
    linked.expect(StatusCode::OK, "");
    assert_eq!(linked.body["items"].as_array().unwrap().len(), 1);
    assert!(!linked.text.contains("SECRETPART"));

    let set = app
        .put(&base)
        .auth(&owner)
        .json(json!({ "channels": channels }))
        .send()
        .await;
    assert_eq!(set.body["items"].as_array().unwrap().len(), 2);
    app.delete(&format!("{base}/{}", channels[0]))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::OK, "");
    app.delete(&format!("{base}/{}", channels[0]))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    let list = app.get(&base).auth(&owner).send().await;
    assert_eq!(list.body["items"][0]["id"], channels[1]);
    app.put(&format!("{base}/999"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    let id = uptimeworker_core::MonitorId(monitor);
    assert_eq!(
        app.events.take(),
        [
            Recorded::Changed(id),
            Recorded::Changed(id),
            Recorded::Changed(id)
        ]
    );
}

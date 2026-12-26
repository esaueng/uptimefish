//! One account can never see or change another's objects.

use axum::http::StatusCode;
use serde_json::json;
use uptimefish_core::{Failure, Incident, MonitorState, Status, Timestamp};
use uptimefish_storage::{ChannelConfig, ChannelInput, StatusPageInput};

use crate::harness::{app, http_monitor};

#[tokio::test]
async fn other_accounts_objects_are_not_found() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let mine = app.monitor(&owner, "Mine").await;

    let (other, _) = app.other_account("eve@example.com").await;
    let eve = app.session("eve@example.com").await;
    let now = app.clock_now();
    let theirs = app
        .store
        .create_monitor(
            other.id,
            &serde_json::from_value({
                let mut monitor = http_monitor("Theirs", 60);
                monitor["id"] = json!(0);
                monitor["paused"] = json!(false);
                monitor
            })
            .unwrap(),
            None,
            now,
        )
        .await
        .unwrap()
        .monitor
        .id
        .get();
    let channel = app
        .store
        .create_channel(
            other.id,
            &ChannelInput {
                name: "Theirs".into(),
                kind: "slack".into(),
                config: ChannelConfig::new(
                    json!({"kind": "slack", "url": "https://hooks.slack.com/services/x"}),
                ),
                enabled: true,
            },
            now,
        )
        .await
        .unwrap();
    let page = app
        .store
        .create_status_page(
            other.id,
            &StatusPageInput {
                slug: "theirs".into(),
                title: "Theirs".into(),
                description: String::new(),
                published: true,
                custom_hostname: None,
                bar_window: Some(uptimefish_storage::BarWindow::Days90),
                look: Default::default(),
                subscriptions_enabled: Some(false),
                use_theme: None,
            },
            now,
        )
        .await
        .unwrap();
    let (incident, _) = app
        .store
        .open_incident(
            &Incident {
                monitor: uptimefish_core::MonitorId(theirs),
                started_at: now,
                resolved_at: None,
                cause: Failure::Timeout,
            },
            &MonitorState {
                status: Status::Down,
                consecutive_failures: 2,
                since: Some(now),
                outage_since: Some(now),
                last_failure_at: Some(now),
            },
            None,
        )
        .await
        .unwrap();

    let not_found = [
        ("GET", format!("/api/v1/monitors/{theirs}")),
        ("PUT", format!("/api/v1/monitors/{theirs}")),
        ("DELETE", format!("/api/v1/monitors/{theirs}")),
        ("POST", format!("/api/v1/monitors/{theirs}/pause")),
        ("POST", format!("/api/v1/monitors/{theirs}/check")),
        ("GET", format!("/api/v1/monitors/{theirs}/results")),
        (
            "GET",
            format!("/api/v1/monitors/{theirs}/results?outcome=down"),
        ),
        ("GET", format!("/api/v1/monitors/{theirs}/uptime")),
        ("GET", format!("/api/v1/monitors/{theirs}/series")),
        ("GET", format!("/api/v1/monitors/{theirs}/incidents")),
        (
            "GET",
            format!("/api/v1/monitors/{theirs}/incidents?status=open"),
        ),
        ("GET", format!("/api/v1/monitors/{theirs}/channels")),
        ("GET", format!("/api/v1/channels/{}", channel.id)),
        ("PATCH", format!("/api/v1/channels/{}", channel.id)),
        ("DELETE", format!("/api/v1/channels/{}", channel.id)),
        ("POST", format!("/api/v1/channels/{}/test", channel.id)),
        (
            "PUT",
            format!("/api/v1/monitors/{mine}/channels/{}", channel.id),
        ),
        ("GET", format!("/api/v1/status-pages/{}", page.id)),
        ("DELETE", format!("/api/v1/status-pages/{}", page.id)),
        ("GET", format!("/api/v1/incidents/{}", incident.id)),
        ("GET", format!("/api/v1/incidents/{}/notes", incident.id)),
        ("POST", format!("/api/v1/incidents/{}/notes", incident.id)),
    ];
    for (method, path) in not_found {
        let body = if path.contains("notes") {
            json!({ "body": "hi" })
        } else if path.contains("channels/") && method == "PATCH" {
            json!({ "enabled": false })
        } else {
            http_monitor("x", 60)
        };
        let response = app
            .call(method.parse().unwrap(), &path)
            .auth(&owner)
            .json(body)
            .send()
            .await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{method} {path}");
        response.expect(StatusCode::NOT_FOUND, "not_found");
    }

    for path in [
        "/api/v1/monitors",
        "/api/v1/channels",
        "/api/v1/status-pages",
        "/api/v1/incidents",
    ] {
        let response = app.get(path).auth(&owner).send().await;
        response.expect(StatusCode::OK, "");
        assert!(
            !response.text.contains("Theirs"),
            "{path}: {}",
            response.text
        );
    }
    // Nor does any incident filter reach theirs.
    for query in [
        format!("monitor_id={theirs}"),
        "status=open".to_owned(),
        "q=timed%20out".to_owned(),
        "since=0".to_owned(),
    ] {
        let path = format!("/api/v1/incidents?{query}");
        let response = app.get(&path).auth(&owner).send().await;
        response.expect(StatusCode::OK, "");
        assert_eq!(response.body["items"], json!([]), "{path}");
        let response = app.get(&path).auth(&eve).send().await;
        assert_eq!(response.body["items"][0]["id"], incident.id.get(), "{path}");
    }
    // And the other way round.
    app.get(&format!("/api/v1/monitors/{mine}"))
        .auth(&eve)
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    let theirs_view = app
        .get(&format!("/api/v1/monitors/{theirs}"))
        .auth(&eve)
        .send()
        .await;
    theirs_view.expect(StatusCode::OK, "");
    assert_eq!(theirs_view.body["state"]["status"], "down");

    // Nothing of theirs changed.
    assert_eq!(app.store.monitors(other.id).await.unwrap().len(), 1);
    assert!(
        app.store
            .channel(other.id, channel.id)
            .await
            .unwrap()
            .enabled
    );
    let _ = Timestamp::EPOCH;
}

#[tokio::test]
async fn users_and_tokens_stay_in_their_account() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let (_, eve) = app.other_account("eve@example.com").await;
    app.get(&format!("/api/v1/users/{}", eve.id))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    app.delete(&format!("/api/v1/users/{}", eve.id))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    let users = app.get("/api/v1/users").auth(&owner).send().await;
    assert!(!users.text.contains("eve@example.com"));

    let eve_session = app.session("eve@example.com").await;
    let eve_token = app.token(&eve_session, false).await;
    let tokens = app.get("/api/v1/tokens").auth(&owner).send().await;
    assert_eq!(tokens.body["items"].as_array().unwrap().len(), 0);
    let theirs = app.get("/api/v1/tokens").auth(&eve_token).send().await;
    let id = theirs.body["items"][0]["id"].as_u64().unwrap();
    app.delete(&format!("/api/v1/tokens/{id}"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
}

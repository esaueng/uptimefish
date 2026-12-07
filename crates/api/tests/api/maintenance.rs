//! Maintenance windows.

use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::harness::{Recorded, START, app};

const HOUR: i64 = 3_600_000;

fn window(title: &str, from: i64, to: i64, monitors: Value) -> Value {
    json!({ "title": title, "starts_at": from, "ends_at": to, "monitors": monitors })
}

#[tokio::test]
async fn windows_crud_roles_and_engine_events() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let a = app.monitor(&owner, "a").await;
    app.events.take();

    let created = app
        .post("/api/v1/maintenance")
        .auth(&owner)
        .json(window(
            "DB upgrade",
            START + HOUR,
            START + 2 * HOUR,
            json!([a]),
        ))
        .send()
        .await;
    created.expect(StatusCode::CREATED, "");
    assert_eq!(created.body["state"], "upcoming");
    assert_eq!(created.body["description"], "");
    assert_eq!(created.body["monitors"], json!([a]));
    let id = created.body["id"].as_u64().unwrap();
    assert_eq!(app.events.take(), vec![Recorded::MaintenanceChanged]);

    app.post("/api/v1/maintenance")
        .auth(&viewer)
        .json(window("x", START, START + HOUR, json!([])))
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "forbidden");
    app.post("/api/v1/maintenance")
        .auth(&owner)
        .json(window("x", START + HOUR, START, json!([])))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    app.post("/api/v1/maintenance")
        .auth(&owner)
        .json(window("x", START, START + HOUR, json!([999])))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");

    // Ending works only while it is active.
    app.post(&format!("/api/v1/maintenance/{id}/end"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    app.advance(Duration::from_secs(90 * 60));
    let shown = app
        .get(&format!("/api/v1/maintenance/{id}"))
        .auth(&viewer)
        .send()
        .await;
    assert_eq!(shown.body["state"], "active");
    let ended = app
        .post(&format!("/api/v1/maintenance/{id}/end"))
        .auth(&owner)
        .send()
        .await;
    ended.expect(StatusCode::OK, "");
    assert_eq!(ended.body["state"], "past");
    assert_eq!(ended.body["ends_at"], START + 90 * 60_000);
    assert_eq!(app.events.take(), vec![Recorded::MaintenanceChanged]);

    let upcoming = app
        .post("/api/v1/maintenance")
        .auth(&owner)
        .json(window(
            "Later",
            START + 5 * HOUR,
            START + 6 * HOUR,
            json!([]),
        ))
        .send()
        .await;
    let later = upcoming.body["id"].as_u64().unwrap();
    let titles = |body: &Value| -> Vec<String> {
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["title"].as_str().unwrap().to_owned())
            .collect()
    };
    let current = app.get("/api/v1/maintenance").auth(&viewer).send().await;
    assert_eq!(titles(&current.body), ["Later"]);
    let past = app
        .get("/api/v1/maintenance?state=past")
        .auth(&viewer)
        .send()
        .await;
    assert_eq!(titles(&past.body), ["DB upgrade"]);
    let all = app
        .get("/api/v1/maintenance?state=all&limit=1")
        .auth(&viewer)
        .send()
        .await;
    assert_eq!(titles(&all.body), ["Later"]);
    assert_eq!(all.body["limit"], 1);
    app.get("/api/v1/maintenance?state=soon")
        .auth(&viewer)
        .send()
        .await
        .expect(StatusCode::BAD_REQUEST, "invalid_query");

    let updated = app
        .put(&format!("/api/v1/maintenance/{later}"))
        .auth(&owner)
        .json(json!({
            "title": "Later, longer",
            "description": "Moving racks",
            "starts_at": START + 5 * HOUR,
            "ends_at": START + 8 * HOUR,
            "monitors": [a]
        }))
        .send()
        .await;
    updated.expect(StatusCode::OK, "");
    assert_eq!(updated.body["description"], "Moving racks");
    app.delete(&format!("/api/v1/maintenance/{later}"))
        .auth(&viewer)
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "forbidden");
    app.delete(&format!("/api/v1/maintenance/{later}"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NO_CONTENT, "");
    app.get(&format!("/api/v1/maintenance/{later}"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
}

#[tokio::test]
async fn windows_stay_in_the_account() {
    let app = app().await;
    let owner = app.setup_owner().await;
    app.other_account("other@example.com").await;
    let theirs = app.session("other@example.com").await;
    let their_monitor = app.monitor(&theirs, "theirs").await;
    let their_window = app
        .post("/api/v1/maintenance")
        .auth(&theirs)
        .json(window(
            "Theirs",
            START,
            START + HOUR,
            json!([their_monitor]),
        ))
        .send()
        .await
        .body["id"]
        .as_u64()
        .unwrap();

    for (method, path) in [
        ("GET", format!("/api/v1/maintenance/{their_window}")),
        ("DELETE", format!("/api/v1/maintenance/{their_window}")),
        ("POST", format!("/api/v1/maintenance/{their_window}/end")),
    ] {
        app.call(method.parse().unwrap(), &path)
            .auth(&owner)
            .send()
            .await
            .expect(StatusCode::NOT_FOUND, "not_found");
    }
    app.put(&format!("/api/v1/maintenance/{their_window}"))
        .auth(&owner)
        .json(window("Mine", START, START + HOUR, json!([])))
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    app.post("/api/v1/maintenance")
        .auth(&owner)
        .json(window(
            "Sneaky",
            START,
            START + HOUR,
            json!([their_monitor]),
        ))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    let listed = app
        .get("/api/v1/maintenance?state=all")
        .auth(&owner)
        .send()
        .await;
    assert_eq!(listed.body["items"], json!([]));
}

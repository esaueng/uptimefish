//! Owner, admin and viewer permissions.

use axum::http::StatusCode;
use serde_json::json;

use crate::harness::{PASSWORD, app, http_monitor};

#[tokio::test]
async fn viewers_only_read() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let id = app.monitor(&owner, "Site").await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;

    app.get("/api/v1/monitors")
        .auth(&viewer)
        .send()
        .await
        .expect(StatusCode::OK, "");
    app.get(&format!("/api/v1/monitors/{id}"))
        .auth(&viewer)
        .send()
        .await
        .expect(StatusCode::OK, "");
    for (method, path) in [
        ("POST", "/api/v1/monitors".to_owned()),
        ("PUT", format!("/api/v1/monitors/{id}")),
        ("DELETE", format!("/api/v1/monitors/{id}")),
        ("POST", format!("/api/v1/monitors/{id}/pause")),
        ("POST", "/api/v1/channels".to_owned()),
        ("POST", "/api/v1/status-pages".to_owned()),
        ("POST", "/api/v1/tokens".to_owned()),
        ("POST", "/api/v1/users".to_owned()),
    ] {
        let response = app
            .call(method.parse().unwrap(), &path)
            .auth(&viewer)
            .json(http_monitor("x", 60))
            .send()
            .await;
        response.expect(StatusCode::FORBIDDEN, "forbidden");
    }
    for path in ["/api/v1/users", "/api/v1/tokens"] {
        app.get(path)
            .auth(&viewer)
            .send()
            .await
            .expect(StatusCode::FORBIDDEN, "forbidden");
    }
    // Their own password and logout are theirs.
    app.post("/api/v1/me/password")
        .auth(&viewer)
        .json(json!({ "current_password": PASSWORD, "new_password": "viewer's new one" }))
        .send()
        .await
        .expect(StatusCode::NO_CONTENT, "");
}

#[tokio::test]
async fn admins_manage_but_cannot_touch_owners() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let admin = app.user(&owner, "admin@example.com", "admin").await;

    let id = app.monitor(&admin, "Site").await;
    app.post(&format!("/api/v1/monitors/{id}/pause"))
        .auth(&admin)
        .send()
        .await
        .expect(StatusCode::OK, "");
    app.get("/api/v1/users")
        .auth(&admin)
        .send()
        .await
        .expect(StatusCode::OK, "");
    let created = app
        .post("/api/v1/users")
        .auth(&admin)
        .json(json!({ "email": "v@example.com", "password": PASSWORD, "role": "viewer" }))
        .send()
        .await;
    created.expect(StatusCode::CREATED, "");

    app.post("/api/v1/users")
        .auth(&admin)
        .json(json!({ "email": "o2@example.com", "password": PASSWORD, "role": "owner" }))
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "forbidden");
    let users = app.get("/api/v1/users").auth(&admin).send().await;
    let owner_id = users.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["role"] == "owner")
        .unwrap()["id"]
        .as_u64()
        .unwrap();
    app.patch(&format!("/api/v1/users/{owner_id}"))
        .auth(&admin)
        .json(json!({ "role": "viewer" }))
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "forbidden");
    app.delete(&format!("/api/v1/users/{owner_id}"))
        .auth(&admin)
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "forbidden");
}

#[tokio::test]
async fn the_last_owner_stays() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let me = app.get("/api/v1/me").auth(&owner).send().await;
    let my_id = me.body["user"]["id"].as_u64().unwrap();
    app.patch(&format!("/api/v1/users/{my_id}"))
        .auth(&owner)
        .json(json!({ "role": "admin" }))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "last_owner");
    app.delete(&format!("/api/v1/users/{my_id}"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");

    // With a second owner, the first may step down.
    let created = app
        .post("/api/v1/users")
        .auth(&owner)
        .json(json!({ "email": "o2@example.com", "password": PASSWORD, "role": "owner" }))
        .send()
        .await;
    created.expect(StatusCode::CREATED, "");
    app.patch(&format!("/api/v1/users/{my_id}"))
        .auth(&owner)
        .json(json!({ "role": "admin" }))
        .send()
        .await
        .expect(StatusCode::OK, "");
}

#[tokio::test]
async fn resetting_a_password_logs_the_user_out() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let users = app.get("/api/v1/users").auth(&owner).send().await;
    let viewer_id = users.body["items"][1]["id"].as_u64().unwrap();
    app.patch(&format!("/api/v1/users/{viewer_id}"))
        .auth(&owner)
        .json(json!({ "password": "reset by owner" }))
        .send()
        .await
        .expect(StatusCode::OK, "");
    app.get("/api/v1/me")
        .auth(&viewer)
        .send()
        .await
        .expect(StatusCode::UNAUTHORIZED, "unauthorized");
    app.login("viewer@example.com", "reset by owner")
        .await
        .expect(StatusCode::OK, "");
}

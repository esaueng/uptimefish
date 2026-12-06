//! API tokens.

use std::time::Duration;

use axum::http::StatusCode;
use serde_json::json;

use crate::harness::{Auth, app, http_monitor};

#[tokio::test]
async fn bearer_tokens_authenticate_and_are_shown_once() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let created = app
        .post("/api/v1/tokens")
        .auth(&owner)
        .json(json!({ "name": "deploy" }))
        .send()
        .await;
    created.expect(StatusCode::CREATED, "");
    let secret = created.body["token"].as_str().unwrap().to_owned();
    assert!(secret.starts_with("uw_") && secret.len() == 67);
    assert_eq!(created.body["read_only"], false);

    let listed = app.get("/api/v1/tokens").auth(&owner).send().await;
    listed.expect(StatusCode::OK, "");
    assert_eq!(listed.body["items"][0]["name"], "deploy");
    assert!(listed.body["items"][0].get("token").is_none());
    assert!(!listed.text.contains(&secret));

    let bearer = Auth::Bearer(secret.clone());
    let me = app.get("/api/v1/me").auth(&bearer).send().await;
    me.expect(StatusCode::OK, "");
    assert_eq!(me.body["auth"]["kind"], "token");
    // Scheme is case-insensitive.
    app.get("/api/v1/me")
        .header("authorization", &format!("bearer {secret}"))
        .send()
        .await
        .expect(StatusCode::OK, "");

    let id = created.body["id"].as_u64().unwrap();
    app.delete(&format!("/api/v1/tokens/{id}"))
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NO_CONTENT, "");
    app.get("/api/v1/me")
        .auth(&bearer)
        .send()
        .await
        .expect(StatusCode::UNAUTHORIZED, "unauthorized");
}

#[tokio::test]
async fn invalid_bearer_tokens_do_not_fall_back_to_the_cookie() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let Auth::Cookie(cookie) = owner else {
        unreachable!()
    };
    for authorization in ["Bearer uw_nope", "Basic abc", "Bearer "] {
        app.get("/api/v1/me")
            .header("authorization", authorization)
            .header("cookie", &format!("{}={cookie}", crate::harness::COOKIE))
            .send()
            .await
            .expect(StatusCode::UNAUTHORIZED, "unauthorized");
    }
}

#[tokio::test]
async fn read_only_tokens_cannot_write() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let reader = app.token(&owner, true).await;
    app.get("/api/v1/monitors")
        .auth(&reader)
        .send()
        .await
        .expect(StatusCode::OK, "");
    app.post("/api/v1/monitors")
        .auth(&reader)
        .json(http_monitor("Site", 60))
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "read_only_token");
    app.post("/api/v1/me/password")
        .auth(&reader)
        .json(json!({ "current_password": "x", "new_password": "yyyyyyyyyy" }))
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "read_only_token");
}

#[tokio::test]
async fn tokens_expire() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let created = app
        .post("/api/v1/tokens")
        .auth(&owner)
        .json(json!({ "name": "short", "expires_in_days": 1 }))
        .send()
        .await;
    created.expect(StatusCode::CREATED, "");
    let bearer = Auth::Bearer(created.body["token"].as_str().unwrap().to_owned());
    app.get("/api/v1/me")
        .auth(&bearer)
        .send()
        .await
        .expect(StatusCode::OK, "");
    app.advance(Duration::from_secs(86_400));
    app.get("/api/v1/me")
        .auth(&bearer)
        .send()
        .await
        .expect(StatusCode::UNAUTHORIZED, "unauthorized");

    app.post("/api/v1/tokens")
        .auth(&owner)
        .json(json!({ "name": "bad", "expires_in_days": 0 }))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
}

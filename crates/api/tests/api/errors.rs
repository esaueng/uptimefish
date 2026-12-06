//! Every error has the same JSON shape.

use axum::http::{Method, StatusCode};
use serde_json::json;

use crate::harness::{app, app_with};

#[tokio::test]
async fn error_shapes() {
    let app = app().await;
    let owner = app.setup_owner().await;

    app.get("/api/v1/monitors")
        .send()
        .await
        .expect(StatusCode::UNAUTHORIZED, "unauthorized");
    app.get("/api/v1/nothing-here")
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    app.get("/api/v1/monitors/abc")
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    app.get("/api/v1/monitors/12345")
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    app.call(Method::PATCH, "/api/v1/monitors")
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed");
    app.post("/api/v1/monitors")
        .auth(&owner)
        .raw("{not json", Some("application/json"))
        .send()
        .await
        .expect(StatusCode::BAD_REQUEST, "invalid_json");
    app.post("/api/v1/monitors")
        .auth(&owner)
        .raw("{}", Some("text/plain"))
        .send()
        .await
        .expect(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media_type");
    app.post("/api/v1/monitors")
        .auth(&owner)
        .json(json!({ "name": 5 }))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid_body");
    app.get("/api/v1/incidents?limit=abc")
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::BAD_REQUEST, "invalid_query");
    let huge = json!({ "body": "x".repeat(70 * 1024) });
    app.post("/api/v1/incidents/1/notes")
        .auth(&owner)
        .json(huge)
        .send()
        .await
        .expect(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large");

    let response = app.get("/api/v1/monitors").auth(&owner).send().await;
    assert_eq!(response.headers["cache-control"], "no-store");
}

#[tokio::test]
async fn conflicts_are_409() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let body = json!({ "email": "Owner@example.com", "password": "long enough", "role": "admin" });
    app.post("/api/v1/users")
        .auth(&owner)
        .json(body)
        .send()
        .await
        .expect(StatusCode::CONFLICT, "email_taken");
}

#[tokio::test]
async fn slow_requests_time_out() {
    let app = app_with(|config| {
        config.request_timeout = std::time::Duration::from_millis(1);
    })
    .await;
    // Password hashing takes far longer than a millisecond.
    app.post("/api/v1/setup")
        .json(json!({ "email": "a@example.com", "password": "long enough" }))
        .send()
        .await
        .expect(StatusCode::SERVICE_UNAVAILABLE, "timeout");
}

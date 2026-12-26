//! Owner, admin and viewer permissions.

use axum::http::StatusCode;
use serde_json::json;

use crate::harness::{App, Auth, PASSWORD, app, http_monitor};

use std::future::Future;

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
        ("POST", format!("/api/v1/monitors/{id}/check")),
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

#[tokio::test]
async fn own_password_needs_the_current_one() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let me = app.get("/api/v1/me").auth(&owner).send().await;
    let my_id = me.body["user"]["id"].as_u64().unwrap();
    app.patch(&format!("/api/v1/users/{my_id}"))
        .auth(&owner)
        .json(json!({ "password": "set without the old one" }))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    app.login(crate::harness::OWNER_EMAIL, PASSWORD)
        .await
        .expect(StatusCode::OK, "");
}

#[tokio::test]
async fn concurrent_demotions_keep_an_owner() {
    let app = app().await;
    let first = app.setup_owner().await;
    let second = app.user(&first, "o2@example.com", "owner").await;
    let users = app.get("/api/v1/users").auth(&first).send().await;
    let ids: Vec<u64> = users.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["id"].as_u64().unwrap())
        .collect();
    // Each owner demotes the other at the same time.
    let a = app
        .patch(&format!("/api/v1/users/{}", ids[1]))
        .auth(&first)
        .json(json!({ "role": "admin" }))
        .send();
    let b = app
        .patch(&format!("/api/v1/users/{}", ids[0]))
        .auth(&second)
        .json(json!({ "role": "admin" }))
        .send();
    let (a, b) = join(a, b).await;
    let mut statuses = [a.status.as_u16(), b.status.as_u16()];
    statuses.sort_unstable();
    assert_eq!(statuses, [200, 422], "{} / {}", a.text, b.text);
    let users = app.get("/api/v1/users").auth(&first).send().await;
    let owners = users.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|u| u["role"] == "owner")
        .count();
    assert_eq!(owners, 1);
}

#[tokio::test]
async fn demotions_on_two_processes_keep_an_owner() {
    // The in-process lock does not span replicas; the re-count after each
    // change must still leave an owner, whichever way the requests race.
    for delete in [false, true] {
        let app = app().await;
        let other = app.replica();
        let first = app.setup_owner().await;
        let second = app.user(&first, "o2@example.com", "owner").await;
        let ids = user_ids(&app, &first).await;
        let (a, b) = join(
            demote(&app, ids[1], &first, delete),
            demote(&other, ids[0], &second, delete),
        )
        .await;
        let statuses = [a.status.as_u16(), b.status.as_u16()];
        assert!(
            statuses.contains(&422),
            "delete={delete}: {} / {}",
            a.text,
            b.text
        );
        let owners = app
            .store
            .users(uptimefish_storage::AccountId(1))
            .await
            .unwrap()
            .iter()
            .filter(|u| u.role == uptimefish_storage::Role::Owner)
            .count();
        assert!(owners >= 1, "delete={delete}: {statuses:?}");
    }
}

/// Demotes user `id` to admin, or deletes them.
async fn demote(app: &App, id: u64, auth: &Auth, delete: bool) -> crate::harness::Response {
    let path = format!("/api/v1/users/{id}");
    let call = if delete {
        app.delete(&path)
    } else {
        app.patch(&path).json(json!({ "role": "admin" }))
    };
    call.auth(auth).send().await
}

async fn user_ids(app: &App, auth: &Auth) -> Vec<u64> {
    let users = app.get("/api/v1/users").auth(auth).send().await;
    users.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|u| u["id"].as_u64().unwrap())
        .collect()
}

/// Polls both futures concurrently on this task.
async fn join<A: Future, B: Future>(a: A, b: B) -> (A::Output, B::Output) {
    let (mut a, mut b) = (Box::pin(a), Box::pin(b));
    let (mut ra, mut rb) = (None, None);
    std::future::poll_fn(|cx| {
        if ra.is_none()
            && let std::task::Poll::Ready(v) = a.as_mut().poll(cx)
        {
            ra = Some(v);
        }
        if rb.is_none()
            && let std::task::Poll::Ready(v) = b.as_mut().poll(cx)
        {
            rb = Some(v);
        }
        if ra.is_some() && rb.is_some() {
            std::task::Poll::Ready(())
        } else {
            std::task::Poll::Pending
        }
    })
    .await;
    (ra.unwrap(), rb.unwrap())
}

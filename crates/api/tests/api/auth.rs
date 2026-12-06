//! Setup, login, sessions and CSRF.

use std::time::Duration;

use axum::http::StatusCode;
use serde_json::json;

use crate::harness::{Auth, BASE, OWNER_EMAIL, PASSWORD, app, app_with};

#[tokio::test]
async fn setup_succeeds_only_once() {
    let app = app().await;
    let status = app.get("/api/v1/setup").send().await;
    assert_eq!(status.body["required"], true);

    let owner = app.setup_owner().await;
    let me = app.get("/api/v1/me").auth(&owner).send().await;
    me.expect(StatusCode::OK, "");
    assert_eq!(me.body["user"]["email"], OWNER_EMAIL);
    assert_eq!(me.body["user"]["role"], "owner");
    assert!(me.body["user"].get("password_hash").is_none());

    let again = app
        .post("/api/v1/setup")
        .json(json!({ "email": "second@example.com", "password": PASSWORD }))
        .send()
        .await;
    again.expect(StatusCode::CONFLICT, "setup_done");
    assert_eq!(
        app.get("/api/v1/setup").send().await.body["required"],
        false
    );
}

#[tokio::test]
async fn concurrent_setups_create_one_owner() {
    let app = app().await;
    let attempts: Vec<_> = (0..4)
        .map(|i| {
            app.post("/api/v1/setup").json(json!({
                "email": format!("owner{i}@example.com"),
                "password": PASSWORD
            }))
        })
        .map(|call| call.send())
        .collect();
    let mut created = 0;
    for response in futures_join(attempts).await {
        match response.status {
            StatusCode::CREATED => created += 1,
            _ => response.expect(StatusCode::CONFLICT, "setup_done"),
        }
    }
    assert_eq!(created, 1);
    assert_eq!(app.store.count_users().await.unwrap(), 1);
}

/// Polls every future to completion concurrently on this task.
async fn futures_join<F: std::future::Future>(futures: Vec<F>) -> Vec<F::Output> {
    let mut futures: Vec<_> = futures.into_iter().map(Box::pin).collect();
    let mut outputs: Vec<Option<F::Output>> = futures.iter().map(|_| None).collect();
    std::future::poll_fn(|cx| {
        let mut pending = false;
        for (future, output) in futures.iter_mut().zip(outputs.iter_mut()) {
            if output.is_none() {
                match future.as_mut().poll(cx) {
                    std::task::Poll::Ready(value) => *output = Some(value),
                    std::task::Poll::Pending => pending = true,
                }
            }
        }
        if pending {
            std::task::Poll::Pending
        } else {
            std::task::Poll::Ready(())
        }
    })
    .await;
    outputs.into_iter().map(Option::unwrap).collect()
}

#[tokio::test]
async fn setup_rejects_weak_passwords() {
    let app = app().await;
    app.post("/api/v1/setup")
        .json(json!({ "email": OWNER_EMAIL, "password": "short" }))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
}

#[tokio::test]
async fn login_success_and_failure() {
    let app = app().await;
    app.setup_owner().await;

    let wrong = app.login(OWNER_EMAIL, "wrong password").await;
    wrong.expect(StatusCode::UNAUTHORIZED, "invalid_credentials");
    assert!(wrong.set_cookie().is_none());
    let unknown = app.login("nobody@example.com", PASSWORD).await;
    unknown.expect(StatusCode::UNAUTHORIZED, "invalid_credentials");
    assert_eq!(unknown.body, wrong.body, "unknown email looks the same");

    let ok = app.login("Owner@Example.com", PASSWORD).await;
    ok.expect(StatusCode::OK, "");
    assert_eq!(ok.body["email"], OWNER_EMAIL);
    let cookie = Auth::Cookie(ok.session().unwrap());
    app.get("/api/v1/me")
        .auth(&cookie)
        .send()
        .await
        .expect(StatusCode::OK, "");
}

#[tokio::test]
async fn login_is_rate_limited_per_account() {
    let app = app().await;
    app.setup_owner().await;
    for _ in 0..5 {
        app.login(OWNER_EMAIL, "wrong password")
            .await
            .expect(StatusCode::UNAUTHORIZED, "invalid_credentials");
    }
    let limited = app.login(OWNER_EMAIL, PASSWORD).await;
    limited.expect(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
    assert!(limited.headers.contains_key("retry-after"));
    // Another account from the same address is unaffected.
    app.login("someone@example.com", "x")
        .await
        .expect(StatusCode::UNAUTHORIZED, "invalid_credentials");

    app.advance(Duration::from_secs(15 * 60));
    app.login(OWNER_EMAIL, PASSWORD)
        .await
        .expect(StatusCode::OK, "");
}

#[tokio::test]
async fn concurrent_guesses_share_the_account_limit() {
    let app = app().await;
    app.setup_owner().await;
    let guesses: Vec<_> = (0..10)
        .map(|i| {
            app.post("/api/v1/auth/login")
                .json(json!({ "email": OWNER_EMAIL, "password": format!("guess {i}") }))
                .client_ip(&format!("198.51.100.{i}"))
                .send()
        })
        .collect();
    let responses = futures_join(guesses).await;
    let failed = responses
        .iter()
        .filter(|r| r.status == StatusCode::UNAUTHORIZED)
        .count();
    let limited = responses
        .iter()
        .filter(|r| r.status == StatusCode::TOO_MANY_REQUESTS)
        .count();
    assert_eq!((failed, limited), (5, 5));
}

#[tokio::test]
async fn login_is_rate_limited_per_ip() {
    let app = app().await;
    for i in 0..20 {
        app.post("/api/v1/auth/login")
            .json(json!({ "email": format!("u{i}@example.com"), "password": "x" }))
            .client_ip("198.51.100.7")
            .send()
            .await
            .expect(StatusCode::UNAUTHORIZED, "invalid_credentials");
    }
    app.post("/api/v1/auth/login")
        .json(json!({ "email": "u99@example.com", "password": "x" }))
        .client_ip("198.51.100.7")
        .send()
        .await
        .expect(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
    app.post("/api/v1/auth/login")
        .json(json!({ "email": "u99@example.com", "password": "x" }))
        .client_ip("198.51.100.8")
        .send()
        .await
        .expect(StatusCode::UNAUTHORIZED, "invalid_credentials");
}

#[tokio::test]
async fn session_cookie_flags() {
    let app = app().await;
    app.setup_owner().await;
    let response = app.login(OWNER_EMAIL, PASSWORD).await;
    let cookie = response.set_cookie().unwrap();
    assert!(cookie.starts_with("__Host-uw_session="));
    for flag in [
        "Path=/",
        "HttpOnly",
        "SameSite=Lax",
        "Secure",
        "Max-Age=2592000",
    ] {
        assert!(cookie.contains(flag), "{flag} in {cookie}");
    }
    assert!(!cookie.contains("Domain"));
    // 256 bits as hex.
    assert_eq!(response.session().unwrap().len(), 64);

    let plain = app_with(|config| {
        config.base_url = "http://192.168.1.10:8080".parse().unwrap();
    })
    .await;
    let response = plain
        .post("/api/v1/setup")
        .json(json!({ "email": OWNER_EMAIL, "password": PASSWORD }))
        .header("origin", "http://192.168.1.10:8080")
        .send()
        .await;
    response.expect(StatusCode::CREATED, "");
    let cookie = response.set_cookie().unwrap();
    assert!(cookie.starts_with("uw_session="), "{cookie}");
    assert!(!cookie.contains("Secure"));
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Lax"));
}

#[tokio::test]
async fn sessions_expire_when_idle() {
    let app = app().await;
    let owner = app.setup_owner().await;
    app.advance(Duration::from_secs(6 * 24 * 3600));
    app.get("/api/v1/me")
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::OK, "");
    // Use moved the idle deadline.
    app.advance(Duration::from_secs(6 * 24 * 3600));
    app.get("/api/v1/me")
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::OK, "");
    app.advance(Duration::from_secs(7 * 24 * 3600 + 1));
    app.get("/api/v1/me")
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::UNAUTHORIZED, "unauthorized");
}

#[tokio::test]
async fn sessions_expire_absolutely() {
    let app = app().await;
    let owner = app.setup_owner().await;
    for _ in 0..29 {
        app.advance(Duration::from_secs(24 * 3600));
        app.get("/api/v1/me")
            .auth(&owner)
            .send()
            .await
            .expect(StatusCode::OK, "");
    }
    app.advance(Duration::from_secs(24 * 3600));
    app.get("/api/v1/me")
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::UNAUTHORIZED, "unauthorized");
}

#[tokio::test]
async fn logout_ends_the_session() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let response = app.post("/api/v1/auth/logout").auth(&owner).send().await;
    response.expect(StatusCode::NO_CONTENT, "");
    let cleared = response.set_cookie().unwrap();
    assert!(cleared.starts_with("__Host-uw_session=;") && cleared.contains("Max-Age=0"));
    app.get("/api/v1/me")
        .auth(&owner)
        .send()
        .await
        .expect(StatusCode::UNAUTHORIZED, "unauthorized");
}

#[tokio::test]
async fn login_rotates_the_session() {
    let app = app().await;
    let first = app.setup_owner().await;
    let response = app
        .post("/api/v1/auth/login")
        .auth(&first)
        .json(json!({ "email": OWNER_EMAIL, "password": PASSWORD }))
        .send()
        .await;
    response.expect(StatusCode::OK, "");
    let second = Auth::Cookie(response.session().unwrap());
    let Auth::Cookie(first_token) = &first else {
        unreachable!()
    };
    assert_ne!(Some(first_token.clone()), response.session());
    app.get("/api/v1/me")
        .auth(&first)
        .send()
        .await
        .expect(StatusCode::UNAUTHORIZED, "unauthorized");
    app.get("/api/v1/me")
        .auth(&second)
        .send()
        .await
        .expect(StatusCode::OK, "");
}

#[tokio::test]
async fn password_change_ends_other_sessions() {
    let app = app().await;
    let first = app.setup_owner().await;
    let other = app.session(OWNER_EMAIL).await;
    let response = app
        .post("/api/v1/me/password")
        .auth(&first)
        .json(json!({ "current_password": "nope nope", "new_password": "a new password" }))
        .send()
        .await;
    response.expect(StatusCode::FORBIDDEN, "invalid_credentials");

    let response = app
        .post("/api/v1/me/password")
        .auth(&first)
        .json(json!({ "current_password": PASSWORD, "new_password": "a new password" }))
        .send()
        .await;
    response.expect(StatusCode::NO_CONTENT, "");
    let renewed = Auth::Cookie(response.session().unwrap());
    for old in [&first, &other] {
        app.get("/api/v1/me")
            .auth(old)
            .send()
            .await
            .expect(StatusCode::UNAUTHORIZED, "unauthorized");
    }
    app.get("/api/v1/me")
        .auth(&renewed)
        .send()
        .await
        .expect(StatusCode::OK, "");
    app.login(OWNER_EMAIL, "a new password")
        .await
        .expect(StatusCode::OK, "");
}

#[tokio::test]
async fn csrf_is_required_for_cookie_writes() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let body = crate::harness::http_monitor("Site", 60);

    app.post("/api/v1/monitors")
        .auth(&owner)
        .json(body.clone())
        .no_csrf()
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "csrf");
    app.post("/api/v1/monitors")
        .auth(&owner)
        .json(body.clone())
        .no_csrf()
        .header("x-uptimeworker-csrf", "1")
        .header("origin", "https://evil.example")
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "csrf");
    app.post("/api/v1/monitors")
        .auth(&owner)
        .json(body.clone())
        .no_csrf()
        .header("hx-request", "true")
        .header("sec-fetch-site", "cross-site")
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "csrf");
    app.post("/api/v1/monitors")
        .auth(&owner)
        .json(body.clone())
        .no_csrf()
        .header("hx-request", "true")
        .header("origin", BASE)
        .send()
        .await
        .expect(StatusCode::CREATED, "");
    // Login needs it too, against login CSRF.
    app.post("/api/v1/auth/login")
        .json(json!({ "email": OWNER_EMAIL, "password": PASSWORD }))
        .no_csrf()
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "csrf");
    // Reads never do.
    app.get("/api/v1/monitors")
        .auth(&owner)
        .no_csrf()
        .send()
        .await
        .expect(StatusCode::OK, "");
    // Bearer tokens are exempt.
    let token = app.token(&owner, false).await;
    app.post("/api/v1/monitors")
        .auth(&token)
        .json(body)
        .no_csrf()
        .send()
        .await
        .expect(StatusCode::CREATED, "");
}

#[tokio::test]
async fn signup_is_off_by_default() {
    let app = app().await;
    let body = json!({ "email": "new@example.com", "password": PASSWORD, "account_name": "New" });
    app.post("/api/v1/signup")
        .json(body.clone())
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");

    let open = app_with(|config| config.allow_signup = true).await;
    let response = open.post("/api/v1/signup").json(body.clone()).send().await;
    response.expect(StatusCode::CREATED, "");
    assert_eq!(response.body["role"], "owner");
    open.post("/api/v1/signup")
        .json(body)
        .send()
        .await
        .expect(StatusCode::CONFLICT, "email_taken");
}

#[tokio::test]
async fn a_login_racing_a_password_change_gets_no_session() {
    let app = app().await;
    let owner = app.setup_owner().await;
    // What a login read just before the password changed.
    let stale = app.store.user_by_email(OWNER_EMAIL).await.unwrap().unwrap();
    app.post("/api/v1/me/password")
        .auth(&owner)
        .json(json!({ "current_password": PASSWORD, "new_password": "a new password" }))
        .send()
        .await
        .expect(StatusCode::NO_CONTENT, "");
    let error =
        uptimeworker_api::auth::start_session(&app.state, &stale, &axum::http::HeaderMap::new())
            .await
            .unwrap_err();
    assert_eq!(error.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(error.code(), "invalid_credentials");
}

//! The read-only demo: anyone may sign in with the published login and look
//! around, but every change, and every heartbeat ping, is refused.

use axum::http::StatusCode;
use uptimefish_core::MonitorId;
use uptimefish_web::demo::{EMAIL, PASSWORD};

use crate::harness::{App, app, demo_app};

/// Signs in with the demo's published login, as its login page does.
async fn sign_in(app: &App) -> String {
    sign_in_from(app, "198.51.100.1").await
}

/// Signs in from the client address `ip`, as the proxy reports it.
async fn sign_in_from(app: &App, ip: &str) -> String {
    let response = app
        .post("/login")
        .header("cf-connecting-ip", ip)
        .form(&[("email", EMAIL), ("password", PASSWORD), ("next", "/")])
        .send()
        .await;
    response.session().expect("the demo login works")
}

/// A monitor that is running, not paused.
async fn first_monitor(app: &App) -> MonitorId {
    let account = app.account_of(EMAIL).await;
    app.store
        .monitors(account)
        .await
        .unwrap()
        .into_iter()
        .find(|record| !record.monitor.paused)
        .expect("the demo has running monitors")
        .monitor
        .id
}

/// The login form as the demo draws it: both fields filled in with the
/// demo's login, and the address nowhere else on the page, since a proxy
/// that hides email addresses in page text leaves attributes alone.
fn assert_login_filled_in(page: &str) {
    assert!(
        page.contains(&format!("name=\"email\" type=\"email\" value=\"{EMAIL}\"")),
        "{page}"
    );
    assert!(
        page.contains(&format!(
            "name=\"password\" type=\"password\" value=\"{PASSWORD}\""
        )),
        "{page}"
    );
    assert_eq!(page.matches(EMAIL).count(), 1, "{page}");
    assert!(page.contains("autocomplete=\"off\""), "{page}");
}

#[tokio::test]
async fn the_login_page_fills_in_the_demo_login_and_every_page_says_it_is_a_demo() {
    let app = demo_app().await;
    let login = app.get("/login").send().await;
    login.ok();
    assert_login_filled_in(&login.text);
    assert!(login.text.contains("id=\"demo-notice\""));

    let session = sign_in(&app).await;
    let home = app.get("/").cookie(&session).send().await;
    home.ok();
    assert!(home.text.contains("id=\"demo-notice\""));
    let page = app.get("/status/acme").send().await;
    page.ok();
}

#[tokio::test]
async fn changes_in_the_dashboard_are_refused_and_explained() {
    let app = demo_app().await;
    let session = sign_in(&app).await;
    let id = first_monitor(&app).await;
    let pause = format!("/monitors/{id}/pause");

    // htmx: sent to the explanation, not swapped into the button.
    let refused = app.post(&pause).cookie(&session).send().await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_eq!(refused.header("hx-redirect"), Some("/demo"));
    // A plain form post.
    let refused = app.post(&pause).cookie(&session).plain().send().await;
    assert_eq!(refused.status, StatusCode::SEE_OTHER);
    assert_eq!(refused.header("location"), Some("/demo"));

    let account = app.account_of(EMAIL).await;
    let monitor = app.store.monitor(account, id).await.unwrap();
    assert!(!monitor.monitor.paused, "the monitor was paused");

    // The password stays the published one.
    let refused = app
        .post("/account/password")
        .cookie(&session)
        .form(&[
            ("current_password", PASSWORD),
            ("new_password", "a different password"),
            ("confirm_password", "a different password"),
        ])
        .send()
        .await;
    assert_eq!(refused.header("hx-redirect"), Some("/demo"));
    sign_in(&app).await;

    let explained = app.get("/demo").cookie(&session).send().await;
    explained.ok();
    assert!(explained.text.contains("This demo is read-only"));
}

#[tokio::test]
async fn changes_through_the_api_are_refused() {
    let app = demo_app().await;
    let session = sign_in(&app).await;
    let id = first_monitor(&app).await;
    for (path, body) in [
        ("/api/v1/monitors".to_owned(), "{}"),
        (format!("/api/v1/monitors/{id}/pause"), ""),
        ("/api/v1/tokens".to_owned(), r#"{"name":"mine"}"#),
        (
            "/api/v1/public/status-pages/acme/subscribe".to_owned(),
            r#"{"email":"a@b.c"}"#,
        ),
    ] {
        let refused = app
            .post(&path)
            .cookie(&session)
            .body("application/json", body.as_bytes().to_vec())
            .send()
            .await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{path}");
        assert!(
            refused.text.contains("\"read_only_demo\""),
            "{path}: {}",
            refused.text
        );
    }
    // Reads still work.
    let list = app.get("/api/v1/monitors").cookie(&session).send().await;
    list.ok();
}

#[tokio::test]
async fn heartbeat_pings_are_refused_whatever_their_method() {
    let app = demo_app().await;
    for path in ["/ping/anything", "/ping/anything/fail"] {
        let refused = app.get(path).send().await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{path}");
        let refused = app.post(path).send().await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{path}");
    }
}

#[tokio::test]
async fn a_login_typed_over_is_filled_in_again() {
    let app = demo_app().await;
    let wrong = app
        .post("/login")
        .form(&[
            ("email", "someone@else.test"),
            ("password", "not it"),
            ("next", "/"),
        ])
        .send()
        .await;
    assert_eq!(
        wrong.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        wrong.text
    );
    assert_login_filled_in(&wrong.text);
    assert_eq!(
        wrong
            .text
            .matches("The email or password is incorrect")
            .count(),
        1,
        "{}",
        wrong.text
    );
    assert!(!wrong.text.contains("someone@else.test"), "{}", wrong.text);
}

#[tokio::test]
async fn wrong_passwords_from_one_visitor_never_lock_out_another() {
    let app = demo_app().await;
    let mut limited = false;
    // Past both limits: 5 failures per account, 20 attempts per address.
    for _ in 0..21 {
        let wrong = app
            .post("/login")
            .header("cf-connecting-ip", "203.0.113.7")
            .form(&[
                ("email", EMAIL),
                ("password", "a wrong guess"),
                ("next", "/"),
            ])
            .send()
            .await;
        limited |= wrong.status == StatusCode::TOO_MANY_REQUESTS;
    }
    assert!(limited, "the guessing visitor is still limited by address");
    sign_in_from(&app, "198.51.100.2").await;
}

#[tokio::test]
async fn signing_out_still_works() {
    let app = demo_app().await;
    let session = sign_in(&app).await;
    let out = app.post("/logout").cookie(&session).send().await;
    assert!(
        out.status.is_redirection() || out.status.is_success(),
        "{}",
        out.status
    );
    let home = app.get("/").cookie(&session).send().await;
    assert!(
        home.status.is_redirection(),
        "still signed in: {}",
        home.status
    );
}

#[tokio::test]
async fn outside_a_demo_there_is_no_demo_page_or_notice() {
    let app = app().await;
    app.setup().await;
    let missing = app.get("/demo").send().await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    let login = app.get("/login").send().await;
    assert!(!login.text.contains("demo-notice"));
    assert!(!login.text.contains(PASSWORD));
    assert!(!login.text.contains(EMAIL));
}

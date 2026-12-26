//! First-run setup, login, logout, redirects and CSRF.

use axum::http::StatusCode;

use crate::harness::{OWNER, PASSWORD, app};

#[tokio::test]
async fn setup_is_offered_only_while_there_are_no_users() {
    let app = app().await;
    assert_eq!(app.get("/").send().await.redirect(), Some("/setup"));
    assert_eq!(app.get("/login").send().await.redirect(), Some("/setup"));
    let form = app.get("/setup").send().await;
    form.ok();
    assert!(form.text.contains("Create owner"));

    let owner = app.setup().await;
    assert_eq!(app.store.count_users().await.unwrap(), 1);
    app.get("/").cookie(&owner).send().await.ok();

    // Afterwards, setup is gone: the form redirects and a post creates
    // nobody.
    assert_eq!(app.get("/setup").send().await.redirect(), Some("/login"));
    let again = app
        .post("/setup")
        .form(&[("email", "intruder@example.com"), ("password", PASSWORD)])
        .send()
        .await;
    assert_eq!(again.redirect(), Some("/login"));
    assert!(again.session().is_none());
    assert_eq!(app.store.count_users().await.unwrap(), 1);
}

#[tokio::test]
async fn setup_shows_validation_errors() {
    let app = app().await;
    let response = app
        .post("/setup")
        .form(&[("email", OWNER), ("password", "short")])
        .send()
        .await;
    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        response.text.contains("at least 8 characters"),
        "{}",
        response.text
    );
    assert_eq!(app.store.count_users().await.unwrap(), 0);
}

#[tokio::test]
async fn signed_out_requests_go_to_login() {
    let app = app().await;
    app.setup().await;
    assert_eq!(app.get("/").send().await.redirect(), Some("/login"));
    assert_eq!(
        app.get("/monitors/1?range=7d").send().await.redirect(),
        Some("/login?next=%2Fmonitors%2F1%3Frange%3D7d")
    );
    for path in [
        "/incidents",
        "/channels",
        "/status-pages",
        "/tokens",
        "/users",
        "/account",
    ] {
        let response = app.get(path).send().await;
        assert_eq!(response.status, StatusCode::SEE_OTHER, "{path}");
        assert!(response.redirect().unwrap().starts_with("/login"), "{path}");
    }
    // htmx polling is told to navigate instead of swapping in a login page.
    let poll = app
        .get("/fragments/monitors")
        .header("hx-request", "true")
        .send()
        .await;
    assert_eq!(poll.status, StatusCode::UNAUTHORIZED);
    assert_eq!(poll.header("hx-redirect"), Some("/login"));
    // A form post without a session changes nothing.
    let post = app
        .post("/monitors")
        .form(&[("name", "x"), ("type", "http")])
        .send()
        .await;
    assert_eq!(post.redirect(), Some("/login"));
    // An invalid session is the same as none.
    let stale = app.get("/").cookie("not-a-session").send().await;
    assert_eq!(stale.redirect(), Some("/login"));
}

#[tokio::test]
async fn api_tokens_do_not_open_pages() {
    let app = app().await;
    let owner = app.setup().await;
    let created = app
        .post("/tokens")
        .cookie(&owner)
        .form(&[("name", "ci")])
        .send()
        .await;
    created.ok();
    let token = created.created_token();
    let response = app
        .get("/")
        .header("authorization", &format!("Bearer {token}"))
        .send()
        .await;
    assert_eq!(response.redirect(), Some("/login"));
}

#[tokio::test]
async fn login_and_logout() {
    let app = app().await;
    let owner = app.setup().await;
    let wrong = app
        .post("/login")
        .form(&[("email", OWNER), ("password", "wrong password")])
        .send()
        .await;
    assert_eq!(wrong.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(wrong.text.contains("email or password is incorrect"));
    assert!(wrong.session().is_none());

    // Login returns to a local `next` only.
    let back = app
        .post("/login")
        .form(&[
            ("email", OWNER),
            ("password", PASSWORD),
            ("next", "/incidents"),
        ])
        .send()
        .await;
    assert_eq!(back.redirect(), Some("/incidents"));
    let away = app
        .post("/login")
        .form(&[
            ("email", OWNER),
            ("password", PASSWORD),
            ("next", "//evil.example/"),
        ])
        .send()
        .await;
    assert_eq!(away.redirect(), Some("/"));

    // The login form sends a signed-in user on.
    let signed_in = app.get("/login?next=/channels").cookie(&owner).send().await;
    assert_eq!(signed_in.redirect(), Some("/channels"));

    let logout = app.post("/logout").cookie(&owner).send().await;
    assert_eq!(logout.redirect(), Some("/login"));
    assert!(logout.header("set-cookie").unwrap().contains("Max-Age=0"));
    assert_eq!(
        app.get("/").cookie(&owner).send().await.redirect(),
        Some("/login")
    );
}

#[tokio::test]
async fn form_posts_need_the_csrf_header_and_origin() {
    let app = app().await;
    let owner = app.setup().await;
    let fields = [
        ("name", "Site"),
        ("type", "http"),
        ("url", "https://example.com"),
        ("interval", "60"),
        ("timeout", "10"),
        ("failure_threshold", "1"),
        ("method", "GET"),
        ("accepted_status", "200-299"),
    ];
    // A plain cross-site form post carries the cookie but not the header.
    let plain = app
        .post("/monitors")
        .cookie(&owner)
        .form(&fields)
        .plain()
        .send()
        .await;
    assert_eq!(plain.status, StatusCode::FORBIDDEN, "{}", plain.text);
    // The header from another origin.
    let foreign = app
        .post("/monitors")
        .cookie(&owner)
        .form(&fields)
        .plain()
        .header("hx-request", "true")
        .header("origin", "https://evil.example")
        .send()
        .await;
    assert_eq!(foreign.status, StatusCode::FORBIDDEN);
    // Login and logout are protected too.
    let login = app
        .post("/login")
        .form(&[("email", OWNER), ("password", PASSWORD)])
        .plain()
        .send()
        .await;
    assert_eq!(login.status, StatusCode::FORBIDDEN);
    assert!(login.session().is_none());
    assert!(
        app.store
            .monitors(app.account_of(OWNER).await)
            .await
            .unwrap()
            .is_empty()
    );

    let accepted = app
        .post("/monitors")
        .cookie(&owner)
        .form(&fields)
        .send()
        .await;
    assert!(
        accepted.redirect().unwrap().starts_with("/monitors/"),
        "{}",
        accepted.text
    );
}

/// Most sessions end on an open page. Signing in leads back to that page,
/// and never off the site.
#[tokio::test]
async fn a_page_left_open_leads_back_after_signing_in() {
    let app = app().await;
    app.setup().await;
    for (page, login) in [
        (
            "https://up.example/monitors/3?range=7d",
            "/login?next=%2Fmonitors%2F3%3Frange%3D7d",
        ),
        ("https://up.example/", "/login"),
        ("https://up.example/login?next=%2F", "/login"),
        (
            "https://up.example//evil.example/x",
            "/login?next=%2F%2Fevil.example%2Fx",
        ),
        ("nonsense", "/login"),
    ] {
        let answer = app
            .get("/fragments/monitors")
            .header("hx-request", "true")
            .header("hx-current-url", page)
            .send()
            .await;
        assert_eq!(answer.header("hx-redirect"), Some(login), "{page}");
    }
}

//! Security headers on every response, and escaping.

use axum::http::StatusCode;
use uptimeworker_web::{CONTENT_SECURITY_POLICY, assets};

use crate::harness::{App, OWNER, app};

const CSP: &str = "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data:; frame-ancestors 'none'";

#[track_caller]
fn assert_secure(path: &str, response: &crate::harness::Response) {
    assert_eq!(
        response.header("content-security-policy"),
        Some(CSP),
        "{path}"
    );
    assert_eq!(
        response.header("x-content-type-options"),
        Some("nosniff"),
        "{path}"
    );
    assert_eq!(
        response.header("referrer-policy"),
        Some("same-origin"),
        "{path}"
    );
    // Nothing the policy would block: inline scripts, style attributes or
    // event handlers.
    let html = response.text.to_ascii_lowercase();
    if response
        .header("content-type")
        .is_some_and(|t| t.starts_with("text/html"))
    {
        let mut rest = html.as_str();
        while let Some(at) = rest.find("<script") {
            let tag_end = rest[at..].find('>').unwrap() + at;
            assert!(rest[at..tag_end].contains(" src="), "{path}: inline script");
            rest = &rest[tag_end..];
        }
        assert!(!html.contains("<style"), "{path}: style element");
        assert!(!html.contains(" style="), "{path}: style attribute");
        for handler in [
            " onclick=",
            " onload=",
            " onchange=",
            " onsubmit=",
            " onerror=",
            " hx-on",
        ] {
            assert!(!html.contains(handler), "{path}: {handler}");
        }
    }
}

async fn seeded() -> (App, String, u64, u64) {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Website", "https://example.com/")
        .await;
    app.results(id, 30, true).await;
    let incident = app.incident(id).await;
    app.page(
        account,
        "acme",
        true,
        Some("status.acme.test"),
        &[(id, None)],
    )
    .await;
    (app, owner, id.get(), incident.id.get())
}

#[tokio::test]
async fn every_page_sends_the_security_headers() {
    assert_eq!(CONTENT_SECURITY_POLICY, CSP);
    let (app, owner, id, incident) = seeded().await;
    let signed_in = [
        "/".to_owned(),
        "/fragments/monitors".into(),
        format!("/monitors/{id}"),
        format!("/monitors/{id}?range=90d"),
        format!("/monitors/{id}/edit"),
        format!("/monitors/{id}/delete"),
        format!("/monitors/{id}/series.json"),
        "/monitors/new".into(),
        "/monitors/check-fields?type=dns".into(),
        "/incidents".into(),
        format!("/incidents/{incident}"),
        "/channels".into(),
        "/channels/new".into(),
        "/channels/fields?kind=webhook".into(),
        "/status-pages".into(),
        "/status-pages/new".into(),
        "/tokens".into(),
        "/users".into(),
        "/users/new".into(),
        "/account".into(),
        "/monitors/999".into(),
        "/no-such-page".into(),
    ];
    for path in &signed_in {
        let response = app.get(path).cookie(&owner).send().await;
        assert!(
            response.status == StatusCode::OK || response.status == StatusCode::NOT_FOUND,
            "{path}: {}",
            response.status
        );
        assert_secure(path, &response);
        assert_eq!(response.header("cache-control"), Some("no-store"), "{path}");
    }
    let public = [
        "/login".to_owned(),
        "/status/acme".into(),
        "/status/missing".into(),
        assets::url("app.css"),
    ];
    for path in &public {
        let response = app.get(path).send().await;
        assert_secure(path, &response);
    }
    let by_host = app.get("/").header("host", "status.acme.test").send().await;
    by_host.ok();
    assert_secure("/ (custom host)", &by_host);
    // Errors and redirects too.
    let redirect = app.get("/").send().await;
    assert_secure("/ (signed out)", &redirect);
    let refused = app.post("/monitors").cookie(&owner).plain().send().await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert_secure("POST /monitors (csrf)", &refused);
}

#[tokio::test]
async fn names_and_notes_are_escaped() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let evil = "<script>alert('name')</script>";
    let id = app
        .http_monitor(account, evil, "https://example.com/")
        .await;
    let incident = app.incident(id).await;
    let note = app
        .post(&format!("/incidents/{}/notes", incident.id))
        .cookie(&owner)
        .form(&[(
            "body",
            "<script>alert('note')</script><img src=x onerror=alert(1)>",
        )])
        .send()
        .await;
    assert!(note.redirect().is_some(), "{}", note.text);
    app.page(account, "acme", true, None, &[(id, None)]).await;

    for (path, cookie) in [
        ("/".to_owned(), true),
        (format!("/monitors/{id}"), true),
        (format!("/monitors/{id}/edit"), true),
        ("/incidents".into(), true),
        (format!("/incidents/{}", incident.id), true),
        ("/status/acme".into(), false),
    ] {
        let mut call = app.get(&path);
        if cookie {
            call = call.cookie(&owner);
        }
        let response = call.send().await;
        response.ok();
        assert!(!response.text.contains("<script>alert"), "{path}");
        assert!(!response.text.contains("<img src=x"), "{path}");
        assert!(
            response.text.contains("&#60;script&#62;"),
            "{path} shows the text escaped"
        );
    }
}

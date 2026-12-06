//! Viewers see read-only pages, and the server refuses their writes.

use axum::http::StatusCode;

use crate::harness::{OWNER, app};

#[tokio::test]
async fn viewers_get_no_edit_controls_and_cannot_write() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Website", "https://example.com/")
        .await;
    let incident = app.incident(id).await;

    // The owner sees the controls...
    let dashboard = app.get("/").cookie(&owner).send().await;
    assert!(dashboard.text.contains("href=\"/monitors/new\""));
    let page = app
        .get(&format!("/monitors/{id}"))
        .cookie(&owner)
        .send()
        .await;
    assert!(page.text.contains(&format!("/monitors/{id}/edit")));

    // ...the viewer does not.
    let dashboard = app.get("/").cookie(&viewer).send().await;
    dashboard.ok();
    assert!(dashboard.text.contains("Website"));
    let page = app
        .get(&format!("/monitors/{id}"))
        .cookie(&viewer)
        .send()
        .await;
    page.ok();
    let incident_page = app
        .get(&format!("/incidents/{}", incident.id))
        .cookie(&viewer)
        .send()
        .await;
    incident_page.ok();
    let channels = app.get("/channels").cookie(&viewer).send().await;
    let pages = app.get("/status-pages").cookie(&viewer).send().await;
    for (html, what) in [
        (&dashboard.text, "dashboard"),
        (&page.text, "monitor"),
        (&incident_page.text, "incident"),
        (&channels.text, "channels"),
        (&pages.text, "status pages"),
    ] {
        for control in [
            "/monitors/new",
            "/edit\"",
            "/pause\"",
            "/delete\"",
            "/channels/new",
            "/status-pages/new",
            "/notes\"",
            "/ping-token",
            "action=\"/monitors/",
            "href=\"/tokens\"",
            "href=\"/users\"",
        ] {
            assert!(!html.contains(control), "{what} shows {control}");
        }
    }

    // Forms for changes are refused, and so are the changes.
    for path in [
        "/monitors/new",
        &format!("/monitors/{id}/edit"),
        &format!("/monitors/{id}/delete"),
        "/channels/new",
        "/status-pages/new",
        "/tokens",
        "/users",
    ] {
        let response = app.get(path).cookie(&viewer).send().await;
        assert_eq!(response.status, StatusCode::FORBIDDEN, "GET {path}");
    }
    let posts: Vec<(String, Vec<(&str, &str)>)> = vec![
        (
            "/monitors".into(),
            vec![
                ("name", "x"),
                ("type", "http"),
                ("url", "https://example.com"),
            ],
        ),
        (format!("/monitors/{id}/pause"), vec![]),
        (format!("/monitors/{id}/delete"), vec![]),
        (format!("/monitors/{id}"), vec![("name", "Renamed")]),
        (format!("/monitors/{id}/channels"), vec![]),
        (
            format!("/incidents/{}/notes", incident.id),
            vec![("body", "hi")],
        ),
        ("/channels".into(), vec![("name", "x"), ("kind", "email")]),
        ("/status-pages".into(), vec![("slug", "x"), ("title", "x")]),
        ("/tokens".into(), vec![("name", "x")]),
        (
            "/users".into(),
            vec![("email", "x@example.com"), ("role", "owner")],
        ),
    ];
    for (path, fields) in posts {
        let response = app.post(&path).cookie(&viewer).form(&fields).send().await;
        assert_eq!(response.status, StatusCode::FORBIDDEN, "POST {path}");
    }
    let record = app.store.monitor(account, id).await.unwrap();
    assert_eq!(record.monitor.name, "Website");
    assert!(!record.monitor.paused);
    assert!(
        app.store
            .incident_notes(account, incident.id)
            .await
            .unwrap()
            .is_empty()
    );

    // Viewers may still change their own password.
    let account_page = app.get("/account").cookie(&viewer).send().await;
    account_page.ok();
    assert!(account_page.text.contains("Change password"));
}

#[tokio::test]
async fn admins_cannot_create_owners() {
    let app = app().await;
    let owner = app.setup().await;
    let admin = app.user(&owner, "admin@example.com", "admin").await;
    let form = app.get("/users/new").cookie(&admin).send().await;
    form.ok();
    assert!(!form.text.contains("value=\"owner\""));
    let response = app
        .post("/users")
        .cookie(&admin)
        .form(&[
            ("email", "boss@example.com"),
            ("password", "long enough password"),
            ("role", "owner"),
        ])
        .send()
        .await;
    assert_eq!(response.status, StatusCode::FORBIDDEN);
    assert!(
        app.store
            .user_by_email("boss@example.com")
            .await
            .unwrap()
            .is_none()
    );
}

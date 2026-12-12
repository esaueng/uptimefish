//! Public status pages show only what their owner chose to publish.

use axum::http::StatusCode;

use crate::harness::{OWNER, app};

#[tokio::test]
async fn published_pages_show_listed_monitors_by_display_name() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let api = app
        .http_monitor(
            account,
            "Internal API name",
            "https://secret-target.internal/health",
        )
        .await;
    let hidden = app
        .http_monitor(account, "Unlisted thing", "https://unlisted.internal/")
        .await;
    app.results(api, 20, true).await;
    app.results(hidden, 20, false).await;
    let other = app.other_account("someone@other.example").await;
    let foreign = app
        .http_monitor(other, "Other account monitor", "https://other.example/")
        .await;
    // Listing another account's monitor is refused by storage or ignored;
    // either way it must never appear.
    app.page(
        account,
        "acme",
        true,
        Some("status.acme.test"),
        &[(api, Some("Public API"))],
    )
    .await;
    let _ = app
        .store
        .set_status_page_monitors(
            account,
            app.store
                .status_page_by_slug("acme")
                .await
                .unwrap()
                .unwrap()
                .id,
            &[
                uptimefish_storage::StatusPageMonitor {
                    monitor: api,
                    display_name: Some("Public API".into()),
                },
                uptimefish_storage::StatusPageMonitor {
                    monitor: foreign,
                    display_name: None,
                },
            ],
        )
        .await;
    let incident = app.incident(api).await;
    let note = app
        .post(&format!("/incidents/{}/notes", incident.id))
        .cookie(&owner)
        .form(&[("body", "We are looking into it.")])
        .send()
        .await;
    assert!(note.redirect().is_some(), "{}", note.text);

    let page = app.get("/status/acme").send().await;
    page.ok();
    assert_eq!(page.header("cache-control"), Some("public, max-age=30"));
    assert!(page.text.contains("acme status"));
    assert!(page.text.contains("Public API"));
    assert!(page.text.contains("We are looking into it."));
    for absent in [
        "Internal API name",
        "secret-target",
        "https://",
        "Unlisted thing",
        "unlisted.internal",
        "Other account monitor",
        "other.example",
        "/monitors/",
    ] {
        assert!(!page.text.contains(absent), "status page shows {absent}");
    }
    // On narrow screens the daily history wraps into two rows of 45.
    assert!(
        page.text
            .contains(r#"90 days ago<em class="axis-origin"> (top left)</em>"#)
    );
    // 90 daily squares for the one listed monitor.
    assert_eq!(
        page.text.matches("<li class=\"q-").count(),
        90,
        "{}",
        page.text
    );

    // The same page at its custom hostname, with or without a port.
    for host in ["status.acme.test", "STATUS.acme.test:443"] {
        let by_host = app.get("/").header("host", host).send().await;
        by_host.ok();
        assert!(by_host.text.contains("Public API"), "{host}");
        assert_eq!(by_host.header("cache-control"), Some("public, max-age=30"));
    }
    // Other hosts get the app.
    let app_host = app.get("/").header("host", "uptime.example").send().await;
    assert_eq!(app_host.status, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn unpublished_and_unknown_pages_are_not_found() {
    let app = app().await;
    app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Website", "https://example.com/")
        .await;
    app.page(
        account,
        "draft",
        false,
        Some("draft.acme.test"),
        &[(id, None)],
    )
    .await;
    for path in ["/status/draft", "/status/missing", "/status/DRAFT"] {
        let response = app.get(path).send().await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{path}");
        assert!(!response.text.contains("Website"), "{path}");
    }
    let by_host = app.get("/").header("host", "draft.acme.test").send().await;
    assert_eq!(by_host.status, StatusCode::NOT_FOUND);
    assert!(!by_host.text.contains("Website"));
}

#[tokio::test]
async fn pages_are_managed_from_the_form() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let first = app
        .http_monitor(account, "First", "https://one.example/")
        .await;
    let second = app
        .http_monitor(account, "Second", "https://two.example/")
        .await;
    let form = app.get("/status-pages/new").cookie(&owner).send().await;
    form.ok();
    assert!(form.text.contains(&format!("name=\"listed_{first}\"")));

    let invalid = app
        .post("/status-pages")
        .cookie(&owner)
        .form(&[("slug", "Bad Slug!"), ("title", "")])
        .send()
        .await;
    assert_eq!(invalid.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(invalid.text.contains("Bad Slug!"));

    // The dashboard's own hostname can't be a status page's.
    let own_host = app
        .post("/status-pages")
        .cookie(&owner)
        .form(&[
            ("slug", "own"),
            ("title", "Own"),
            ("custom_hostname", "Uptime.Example"),
        ])
        .send()
        .await;
    assert_eq!(own_host.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(own_host.text.contains("own hostname"), "{}", own_host.text);

    let listed = format!("listed_{first}");
    let listed2 = format!("listed_{second}");
    let position = format!("position_{first}");
    let position2 = format!("position_{second}");
    let name2 = format!("display_name_{second}");
    let created = app
        .post("/status-pages")
        .cookie(&owner)
        .form(&[
            ("slug", "public"),
            ("title", "Our status"),
            ("description", "Live"),
            ("published", "on"),
            (&listed, "on"),
            (&position, "2"),
            (&listed2, "on"),
            (&position2, "1"),
            (&name2, "Shown second-first"),
        ])
        .send()
        .await;
    assert_eq!(
        created.redirect(),
        Some("/status-pages"),
        "{}",
        created.text
    );
    let page = app.get("/status/public").send().await;
    page.ok();
    let a = page.text.find("Shown second-first").unwrap();
    let b = page.text.find("First").unwrap();
    assert!(a < b, "monitors follow their positions");
}

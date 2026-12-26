//! Public status pages show only what their owner chose to publish.

use axum::http::StatusCode;
use uptimefish_storage::StatusPageInput;

use crate::harness::{OWNER, app, gunzip};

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

/// A page is built once for everyone who visits within a few seconds, and
/// sent compressed, but edits to the page itself show at once.
#[tokio::test]
async fn visitors_share_a_built_page() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Website", "https://example.com/")
        .await;
    let host = Some("status.acme.test");
    app.page(account, "acme", true, host, &[(id, None)]).await;
    let get = async |encoding: &str| {
        let page = app.get("/status/acme").header("accept-encoding", encoding);
        let page = page.send().await;
        page.ok();
        assert_eq!(page.header("vary"), Some("accept-encoding"));
        page
    };
    let plain = get("identity").await;
    assert_eq!(plain.header("content-encoding"), None);
    let packed = get("gzip").await;
    assert_eq!(packed.header("content-encoding"), Some("gzip"));
    assert_eq!(
        packed.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(packed.header("cache-control"), Some("public, max-age=30"));
    assert_eq!(gunzip(&packed.bytes), plain.bytes);

    // Nobody's session changes what everyone is sent.
    let signed_in = app.get("/status/acme").cookie(&owner).send().await;
    assert_eq!(signed_in.bytes, plain.bytes);

    // An incident waits for the next build; the page's own settings don't.
    app.incident(id).await;
    assert_eq!(get("identity").await.bytes, plain.bytes);
    let mut input = StatusPageInput {
        slug: "acme".into(),
        title: "Acme, live".into(),
        description: String::new(),
        published: true,
        custom_hostname: host.map(str::to_owned),
        bar_window: None,
        subscriptions_enabled: None,
        use_theme: None,
    };
    let page = app.store.status_page_by_slug("acme").await.unwrap();
    let page = page.unwrap().id;
    let save = async |input: &StatusPageInput| {
        let saved = app
            .store
            .update_status_page(account, page, input, app.now());
        saved.await.unwrap();
    };
    save(&input).await;
    let edited = get("identity").await;
    assert!(edited.text.contains("Acme, live"));
    assert!(edited.text.contains("503"), "built anew: {}", edited.text);

    // At its own hostname its links start at the root.
    let by_host = app.get("/").header("host", "status.acme.test");
    let by_host = by_host.header("accept-encoding", "gzip").send().await;
    assert_eq!(by_host.header("content-encoding"), Some("gzip"));
    assert!(
        !String::from_utf8(gunzip(&by_host.bytes))
            .unwrap()
            .contains("/status/acme")
    );

    input.published = false;
    save(&input).await;
    let gone = app.get("/status/acme").send().await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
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
    assert!(
        own_host
            .text
            .contains("Uptime Fish itself is at this domain."),
        "{}",
        own_host.text
    );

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

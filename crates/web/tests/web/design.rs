//! The theme, the frame's menus and the status page's privacy, across
//! every page.

use axum::http::StatusCode;
use uptimeworker_core::{
    Check, DnsCheck, DnsRecordType, HeartbeatCheck, MonitorState, Status, TcpCheck, TlsCheck,
};

use crate::harness::{App, OWNER, app};

/// Signed-in pages to check, after `seeded`.
async fn seeded() -> (App, String, Vec<String>) {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let mut paths = vec![
        "/".to_owned(),
        "/?status=down&sort=name".into(),
        "/incidents".into(),
        "/channels".into(),
        "/channels/new".into(),
        "/status-pages".into(),
        "/status-pages/new".into(),
        "/tokens".into(),
        "/users".into(),
        "/users/new".into(),
        "/account".into(),
        "/monitors/new".into(),
        "/no-such-page".into(),
    ];
    let checks = [
        Check::Http(uptimeworker_core::HttpCheck::get(
            url::Url::parse("https://example.com/").unwrap(),
        )),
        Check::Tcp(TcpCheck {
            host: "db.example.com".into(),
            port: 5432,
        }),
        Check::Dns(DnsCheck {
            name: "example.com".into(),
            record_type: DnsRecordType::Mx,
            expected_values: Vec::new(),
        }),
        Check::Tls(TlsCheck {
            host: "example.com".into(),
            port: 443,
            sni: None,
            min_days_remaining: 14,
        }),
        Check::Heartbeat(HeartbeatCheck {
            grace: std::time::Duration::from_secs(60),
        }),
    ];
    for (i, check) in checks.into_iter().enumerate() {
        let id = app.monitor(account, &format!("Monitor {i}"), check).await;
        app.results(id, 80, i != 1).await;
        paths.push(format!("/monitors/{id}"));
        paths.push(format!("/monitors/{id}/edit"));
        paths.push(format!("/monitors/{id}/delete"));
        if i == 1 {
            let incident = app.incident(id).await;
            paths.push(format!("/incidents/{}", incident.id));
        }
    }
    (app, owner, paths)
}

#[tokio::test]
async fn every_page_renders_in_both_themes() {
    let (app, owner, paths) = seeded().await;
    for path in &paths {
        let system = app.get(path).cookie(&owner).send().await;
        assert!(
            system.status == StatusCode::OK || system.status == StatusCode::NOT_FOUND,
            "{path}: {}",
            system.status
        );
        assert!(
            system.text.contains("<html lang=\"en\">"),
            "{path}: follows the system"
        );
        for theme in ["light", "dark"] {
            let page = app
                .get(path)
                .cookie(&owner)
                .with_cookie(&format!("uw_theme={theme}"))
                .send()
                .await;
            assert_eq!(page.status, system.status, "{path} {theme}");
            assert!(
                page.text
                    .contains(&format!("<html lang=\"en\" data-theme=\"{theme}\">")),
                "{path} {theme}"
            );
            // The theme menu marks the choice.
            if page.status == StatusCode::OK {
                assert!(
                    page.text
                        .contains(&format!("data-theme-set=\"{theme}\" aria-checked=\"true\"")),
                    "{path} {theme}"
                );
            }
            // Runs before first paint, so never deferred.
            assert!(page.text.contains("/theme-init.js\"></script>"), "{path}");
        }
    }
    // A forged cookie value is ignored, not echoed.
    let forged = app
        .get("/")
        .cookie(&owner)
        .with_cookie("uw_theme=\"><script>alert(1)</script>")
        .send()
        .await;
    assert!(forged.text.contains("<html lang=\"en\">"));
    assert!(!forged.text.contains("<script>alert"));
    // Signed-out pages follow the cookie too.
    let login = app.get("/login").with_cookie("uw_theme=light").send().await;
    assert!(login.text.contains("data-theme=\"light\""));
}

#[tokio::test]
async fn status_pages_never_vary_by_cookie() {
    let app = app().await;
    app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Website", "https://example.com/")
        .await;
    app.page(account, "acme", true, None, &[(id, None)]).await;
    let plain = app.get("/status/acme").send().await;
    let themed = app
        .get("/status/acme")
        .with_cookie("uw_theme=light")
        .send()
        .await;
    plain.ok();
    assert_eq!(plain.text, themed.text, "shared caches keep one copy");
    assert!(plain.text.contains("<html lang=\"en\">"));
    assert!(plain.text.contains("/theme-init.js\"></script>"));
    assert!(plain.text.contains("data-theme-toggle"));
    assert!(plain.text.contains("data-relative"), "a live updated time");
}

#[tokio::test]
async fn status_pages_show_no_targets_or_other_accounts_data() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let listed = [
        app.http_monitor(
            account,
            "Shop",
            "https://shop-target.example/health?key=s3cret",
        )
        .await,
        app.monitor(
            account,
            "Database",
            Check::Tcp(TcpCheck {
                host: "db-target.internal".into(),
                port: 6543,
            }),
        )
        .await,
        app.monitor(
            account,
            "Mail",
            Check::Dns(DnsCheck {
                name: "mx-target.example".into(),
                record_type: DnsRecordType::Mx,
                expected_values: vec!["mail-expected.example".into()],
            }),
        )
        .await,
    ];
    for id in listed {
        app.results(id, 30, true).await;
    }
    let unlisted = app
        .http_monitor(account, "Admin panel", "https://admin-target.example/")
        .await;
    let unlisted_incident = app.incident(unlisted).await;
    app.post(&format!("/incidents/{}/notes", unlisted_incident.id))
        .cookie(&owner)
        .form(&[("body", "Unlisted incident note")])
        .send()
        .await;
    let other = app.other_account("other@example.com").await;
    let foreign = app
        .http_monitor(other, "Foreign monitor", "https://foreign-target.example/")
        .await;
    app.incident(foreign).await;
    app.page(
        account,
        "acme",
        true,
        None,
        &[
            (listed[0], Some("Online shop")),
            (listed[1], None),
            (listed[2], None),
        ],
    )
    .await;

    let page = app.get("/status/acme").send().await;
    page.ok();
    for shown in ["Online shop", "Database", "Mail"] {
        assert!(page.text.contains(shown), "{shown}");
    }
    for hidden in [
        "Shop<",
        "shop-target",
        "s3cret",
        "db-target",
        "6543",
        "mx-target",
        "mail-expected",
        "Admin panel",
        "admin-target",
        "Unlisted incident note",
        "Foreign monitor",
        "foreign-target",
        "/monitors/",
        "/incidents/",
        "HTTP",
        "TCP",
        "owner@example.com",
        "hx-",
        "htmx",
    ] {
        assert!(!page.text.contains(hidden), "status page shows {hidden}");
    }
}

#[tokio::test]
async fn the_frame_menus_load_their_fragments() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Checkout", "https://example.com/")
        .await;
    app.incident(id).await;
    let other = app.other_account("other@example.com").await;
    let foreign = app
        .http_monitor(other, "Checkout elsewhere", "https://example.org/")
        .await;
    app.incident(foreign).await;

    let page = app.get("/").cookie(&owner).send().await;
    for part in [
        "hx-get=\"/fragments/notifications\"",
        "id=\"palette\"",
        "hx-get=\"/fragments/search\"",
        "aria-keyshortcuts",
        "href=\"/maintenance\"",
        "href=\"/settings\"",
    ] {
        assert!(page.text.contains(part), "{part}");
    }

    let bell = app
        .get("/fragments/notifications")
        .cookie(&owner)
        .send()
        .await;
    bell.ok();
    assert!(bell.text.contains("Checkout: HTTP 503."));
    assert!(!bell.text.contains("elsewhere"));
    assert!(bell.text.contains("class=\"indicator\""));
    assert!(!bell.text.contains("<html"));

    let search = app
        .get("/fragments/search?q=check")
        .cookie(&owner)
        .send()
        .await;
    search.ok();
    assert!(search.text.contains(&format!("href=\"/monitors/{id}\"")));
    assert!(search.text.contains("role=\"option\""));
    assert!(
        !search.text.contains("elsewhere"),
        "other accounts' monitors"
    );
    let empty = app.get("/fragments/search?q=").cookie(&owner).send().await;
    assert!(empty.text.contains("New monitor"), "places to go");
    let none = app
        .get("/fragments/search?q=%3Cscript%3E")
        .cookie(&owner)
        .send()
        .await;
    assert!(none.text.contains("&#60;script&#62;"));

    let signed_out = app.get("/fragments/search?q=x").send().await;
    assert_ne!(signed_out.status, StatusCode::OK);
    let settings = app.get("/settings").cookie(&owner).send().await;
    assert_eq!(settings.redirect(), Some("/channels"));
}

#[tokio::test]
async fn strips_describe_every_check_in_words() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Flaky", "https://example.com/")
        .await;
    app.results(id, 60, true).await;
    app.clock.advance(std::time::Duration::from_secs(600));
    app.results(id, 5, false).await;
    app.store
        .save_state(
            id,
            &MonitorState {
                status: Status::Down,
                consecutive_failures: 5,
                since: Some(app.now()),
                outage_since: Some(app.now()),
                last_failure_at: Some(app.now()),
            },
        )
        .await
        .unwrap();
    for path in ["/".to_owned(), format!("/monitors/{id}")] {
        let page = app.get(&path).cookie(&owner).send().await;
        page.ok();
        assert!(
            page.text
                .contains("aria-label=\"Last 65 checks: 60 up, 5 down\""),
            "{path}"
        );
        // Each failed check has its own tooltip; the monitor's page also
        // says why it failed.
        assert_eq!(page.text.matches(": down, ").count(), 5, "{path}");
        let why = if path == "/" { 0 } else { 5 };
        assert_eq!(page.text.matches("down, HTTP 503, ").count(), why, "{path}");
    }
}

/// Every element the dashboard's scripts look up by id is on the page
/// they run on, for an admin with monitors.
#[tokio::test]
async fn dashboard_scripts_find_their_elements() {
    let app = crate::harness::app().await;
    let owner = app.setup().await;
    let account = app.account_of(crate::harness::OWNER).await;
    app.http_monitor(account, "API", "https://api.example/")
        .await;
    let page = app.get("/").cookie(&owner).send().await;
    page.ok();
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/js");
    for script in ["bulk.js", "groups.js", "palette.js", "menus.js", "theme.js"] {
        let source = std::fs::read_to_string(dir.join(script)).unwrap();
        for part in source.split("getElementById(\"").skip(1) {
            let id = &part[..part.find('"').unwrap()];
            assert!(
                page.text.contains(&format!("id=\"{id}\"")),
                "{script} looks up #{id}, which the dashboard lacks"
            );
        }
    }
}

/// Filtering replaces the whole monitor list, so the scripts working on
/// it must look its elements up when used, never keep them from load.
#[test]
fn list_scripts_keep_no_elements() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/js");
    for script in ["bulk.js", "groups.js"] {
        let source = std::fs::read_to_string(dir.join(script)).unwrap();
        for line in source.lines() {
            assert!(
                !((line.starts_with("const ") || line.starts_with("let "))
                    && (line.contains("getElementById(") || line.contains("querySelector("))),
                "{script} keeps an element from load: {line}"
            );
        }
    }
}

//! The Monitors list: filters, search, sorting, grouping state and bulk
//! actions.

use axum::http::StatusCode;
use uptimefish_core::{MonitorId, MonitorState, Status, Timestamp};

use crate::harness::{App, OWNER, app};

/// Names in the order the list shows them.
fn names(html: &str) -> Vec<String> {
    html.split("class=\"row-link\"")
        .skip(1)
        .map(|rest| {
            let start = rest.find('>').unwrap() + 1;
            rest[start..].chars().take_while(|c| *c != '<').collect()
        })
        .collect()
}

async fn set_status(app: &App, id: MonitorId, status: Status, minutes_ago: i64) {
    let at = uptimefish_core::Timestamp::from_unix_millis(
        app.now().as_unix_millis() - minutes_ago * 60_000,
    );
    app.store
        .save_state(
            id,
            &MonitorState {
                status,
                consecutive_failures: u32::from(status == Status::Down),
                since: Some(at),
                outage_since: None,
                last_failure_at: None,
            },
        )
        .await
        .unwrap();
}

/// Bravo (down), alpha api (up, changed long ago), charlie (up, recent),
/// delta (paused) and echo (pending).
async fn seeded() -> (App, String, Vec<MonitorId>) {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let alpha = app
        .http_monitor(account, "Alpha API", "https://alpha.example/")
        .await;
    let bravo = app
        .http_monitor(account, "Bravo", "https://bravo.example/")
        .await;
    let charlie = app
        .http_monitor(account, "Charlie", "https://charlie-api.example/")
        .await;
    let delta = app
        .http_monitor(account, "Delta", "https://delta.example/")
        .await;
    let echo = app
        .http_monitor(account, "Echo", "https://echo.example/")
        .await;
    app.results(alpha, 20, true).await;
    app.results(bravo, 20, false).await;
    app.results(charlie, 20, true).await;
    app.results(charlie, 1, false).await;
    set_status(&app, alpha, Status::Up, 600).await;
    set_status(&app, bravo, Status::Down, 30).await;
    set_status(&app, charlie, Status::Up, 5).await;
    let response = app
        .post(&format!("/monitors/{delta}/pause"))
        .cookie(&owner)
        .send()
        .await;
    assert!(response.status.is_success() || response.status.is_redirection());
    (app, owner, vec![alpha, bravo, charlie, delta, echo])
}

#[tokio::test]
async fn filters_search_and_sort() {
    let (app, owner, _) = seeded().await;
    let get = |path: &str| {
        let path = path.to_owned();
        let app = &app;
        let owner = owner.clone();
        async move {
            let page = app.get(&path).cookie(&owner).send().await;
            page.ok();
            page.text
        }
    };
    // Status order by default: down, pending, up, paused.
    let all = get("/").await;
    assert_eq!(
        names(&all),
        ["Bravo", "Echo", "Alpha API", "Charlie", "Delta"]
    );
    for (label, key, count) in [
        ("All", "all", 5),
        ("Up", "up", 2),
        ("Down", "down", 1),
        ("Pending", "pending", 1),
        ("Paused", "paused", 1),
        ("Maintenance", "maint", 0),
    ] {
        assert!(all.contains(&format!(
            r#"{label} <span class="n" id="count-{key}">{count}</span>"#
        )));
    }

    assert_eq!(names(&get("/?status=down").await), ["Bravo"]);
    assert_eq!(
        names(&get("/?status=up&status=paused").await),
        ["Alpha API", "Charlie", "Delta"]
    );
    // Search matches names and targets, ignoring case.
    assert_eq!(names(&get("/?q=API").await), ["Alpha API", "Charlie"]);
    assert_eq!(
        names(&get("/?q=api&status=up&sort=name").await),
        ["Alpha API", "Charlie"]
    );
    assert_eq!(
        names(&get("/?sort=name").await),
        ["Alpha API", "Bravo", "Charlie", "Delta", "Echo"]
    );
    // Lowest uptime first; monitors without checks last.
    assert_eq!(
        names(&get("/?sort=uptime").await)[..3],
        ["Bravo", "Charlie", "Alpha API"]
    );
    // Most recent change first.
    assert_eq!(
        names(&get("/?sort=changed").await)[..3],
        ["Charlie", "Bravo", "Alpha API"]
    );
    let none = get("/?q=nothing-matches").await;
    assert!(none.contains("No monitors match"));
    // The current view is marked and every link keeps the others.
    let view = get("/?status=down&sort=name&q=b").await;
    assert!(view.contains("href=\"/?q=b&#38;sort=name\" aria-current=\"false\">All"));
    assert!(view.contains("aria-current=\"true\">Name</a>"));
    // Polling refreshes the same view.
    assert!(view.contains("hx-get=\"/fragments/monitors?status=down&#38;q=b&#38;sort=name\""));
    let fragment = app
        .get("/fragments/monitors?status=down&q=b&sort=name")
        .cookie(&owner)
        .send()
        .await;
    fragment.ok();
    assert_eq!(names(&fragment.text), ["Bravo"]);
    assert!(fragment.text.contains("hx-trigger=\"every 30s\""));
    assert!(!fragment.text.contains("<html"));
    // Unknown values fall back to the defaults.
    assert_eq!(names(&get("/?status=nope&sort=nope").await).len(), 5);
}

#[tokio::test]
async fn bulk_actions_pause_resume_and_delete() {
    let (app, owner, ids) = seeded().await;
    let account = app.account_of(OWNER).await;
    let (alpha, bravo, charlie) = (ids[0], ids[1], ids[2]);
    let page = app.get("/").cookie(&owner).send().await;
    assert!(page.text.contains("id=\"bulk\""));
    assert!(
        page.text
            .contains(&format!("form=\"bulk\" name=\"id\" value=\"{alpha}\""))
    );

    let paused = app
        .post("/monitors/bulk")
        .cookie(&owner)
        .form(&[
            ("action", "pause"),
            ("id", &alpha.to_string()),
            ("id", &bravo.to_string()),
            ("return", "/?sort=name"),
        ])
        .send()
        .await;
    assert_eq!(paused.redirect(), Some("/?sort=name"), "{}", paused.text);
    for id in [alpha, bravo] {
        assert!(app.store.monitor(account, id).await.unwrap().monitor.paused);
    }
    assert!(
        !app.store
            .monitor(account, charlie)
            .await
            .unwrap()
            .monitor
            .paused
    );

    let resumed = app
        .post("/monitors/bulk")
        .cookie(&owner)
        .form(&[
            ("action", "resume"),
            ("id", &alpha.to_string()),
            ("return", "https://evil.example/"),
        ])
        .send()
        .await;
    assert_eq!(resumed.redirect(), Some("/"), "never leaves the site");
    assert!(
        !app.store
            .monitor(account, alpha)
            .await
            .unwrap()
            .monitor
            .paused
    );

    // Deleting asks first, by name, whatever sent it.
    let delete = |confirmed: Option<&'static str>| {
        let (app, owner) = (&app, &owner);
        let mut form = vec![
            ("action", "delete".to_owned()),
            ("id", alpha.to_string()),
            ("id", charlie.to_string()),
            ("return", "/?sort=name".to_owned()),
        ];
        form.extend(confirmed.map(|value| ("confirmed", value.to_owned())));
        async move {
            let form: Vec<_> = form.iter().map(|(k, v)| (*k, v.as_str())).collect();
            app.post("/monitors/bulk")
                .cookie(owner)
                .form(&form)
                .send()
                .await
        }
    };
    let asked = delete(None).await;
    asked.ok();
    for part in [
        "Delete 2 monitors?</h1>",
        "<li>Alpha API</li><li>Charlie</li>",
        &format!("name=\"id\" value=\"{charlie}\""),
        "name=\"confirmed\" value=\"1\"",
        "name=\"return\" value=\"/?sort=name\"",
        "href=\"/?sort=name\">Cancel",
    ] {
        assert!(asked.text.contains(part), "{part}");
    }
    for id in [alpha, charlie] {
        assert!(app.store.monitor(account, id).await.is_ok());
    }
    let deleted = delete(Some("1")).await;
    assert_eq!(deleted.redirect(), Some("/?sort=name"));
    for id in [alpha, charlie] {
        assert!(app.store.monitor(account, id).await.is_err());
    }
    assert!(app.store.monitor(account, bravo).await.is_ok());
}

/// A closed row's details stay out of the page and its refresh; they come
/// when it is opened, and with the refresh while it is open.
#[tokio::test]
async fn row_details_load_when_opened() {
    let (app, owner, ids) = seeded().await;
    let account = app.account_of(OWNER).await;
    let (alpha, bravo) = (ids[0], ids[1]);
    let get = |path: String| {
        let (app, owner) = (&app, &owner);
        async move { app.get(&path).cookie(owner).send().await }
    };
    for path in ["/", "/fragments/monitors"] {
        let page = get(path.to_owned()).await;
        page.ok();
        assert!(!page.text.contains("check-summary"), "{path}");
        assert!(
            !page
                .text
                .contains("aria-expanded=\"true\" aria-controls=\"checks-")
        );
    }

    let details = get(format!("/fragments/monitors/{alpha}?q=a&sort=name")).await;
    details.ok();
    assert!(!details.text.contains("<html"));
    for part in [
        "class=\"check-summary\"",
        &format!("id=\"pause-{alpha}\""),
        "name=\"return\" value=\"/?q=a&#38;sort=name\"",
        "<span class=\"micro\">Since</span>",
    ] {
        assert!(details.text.contains(part), "{part}");
    }

    let poll = get(format!(
        "/fragments/monitors?sort=name&open={alpha}.x.{bravo}"
    ))
    .await;
    poll.ok();
    assert_eq!(poll.text.matches("class=\"check-summary\"").count(), 2);
    for id in [alpha, bravo] {
        assert!(poll.text.contains(&format!(
            "aria-expanded=\"true\" aria-controls=\"checks-{id}\""
        )));
        assert!(poll.text.contains(&format!("id=\"checks-{id}\">")));
    }
    // Which rows are open is no part of the view.
    assert!(
        poll.text
            .contains("hx-get=\"/fragments/monitors?sort=name\"")
    );
    assert!(poll.text.contains("name=\"return\" value=\"/?sort=name\""));

    // Another account's monitor is not found, and a viewer gets no buttons
    // that would be refused.
    let other = app.other_account("other@example.com").await;
    let theirs = app
        .http_monitor(other, "Theirs", "https://theirs.example/")
        .await;
    for id in [theirs.to_string(), "x".to_owned()] {
        let missing = get(format!("/fragments/monitors/{id}")).await;
        assert_eq!(missing.status, StatusCode::NOT_FOUND);
    }
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let details = app
        .get(&format!("/fragments/monitors/{alpha}"))
        .cookie(&viewer)
        .send()
        .await;
    assert!(details.ok().text.contains("View monitor"));
    assert!(!details.text.contains("Pause"));

    // During maintenance "Since" would be when it last went up or down.
    app.store
        .create_maintenance(
            account,
            &uptimefish_storage::MaintenanceInput {
                title: "Upgrade".to_owned(),
                description: String::new(),
                starts_at: app.now(),
                ends_at: Timestamp::from_unix_millis(app.now().as_unix_millis() + 60_000),
                monitors: vec![alpha],
            },
            app.now(),
        )
        .await
        .unwrap();
    let details = get(format!("/fragments/monitors/{alpha}")).await;
    assert!(details.text.contains("In maintenance"));
    assert!(!details.text.contains("Since"));
}

/// Controls a filter replaces have ids, which the focus is given back by,
/// and clearing the menu keeps the search and the order.
#[tokio::test]
async fn filters_keep_their_ids_and_clear_alone() {
    let (app, owner, _) = seeded().await;
    let page = app
        .get("/?status=down&q=b&sort=name")
        .cookie(&owner)
        .send()
        .await;
    page.ok();
    for id in [
        "list-status",
        "chip-all",
        "chip-down",
        "filter-summary",
        "filter-down",
        "group-toggle",
        "sort-summary",
    ] {
        assert!(page.text.contains(&format!("id=\"{id}\"")), "{id}");
    }
    assert!(page.text.contains("href=\"/?q=b&#38;sort=name\">"));
    assert!(page.text.contains("Clear filters</a>"));
    // The search field clears itself.
    let searched = app.get("/?q=b").cookie(&owner).send().await;
    assert!(!searched.text.contains("Clear filters"));
}

#[tokio::test]
async fn a_bulk_action_adds_an_alert_channel() {
    let (app, owner, ids) = seeded().await;
    let account = app.account_of(OWNER).await;
    let ops = app.channel(account, "Ops", true).await;
    let mail = app.channel(account, "Mail", true).await;
    let off = app.channel(account, "Old pager", false).await;
    let other = app.other_account("other@example.com").await;
    let theirs = app.channel(other, "Theirs", true).await;
    let (alpha, bravo, charlie) = (ids[0], ids[1], ids[2]);
    app.store
        .set_monitor_channels(account, alpha, &[mail])
        .await
        .unwrap();
    let page = app.get("/").cookie(&owner).send().await;
    for id in [ops, mail] {
        assert!(page.text.contains(&format!("value=\"channel:{id}\"")));
    }
    for id in [off, theirs] {
        assert!(!page.text.contains(&format!("value=\"channel:{id}\"")));
    }

    let add = async |channel: String| {
        app.post("/monitors/bulk")
            .cookie(&owner)
            .form(&[
                ("action", &format!("channel:{channel}")),
                ("id", &alpha.to_string()),
                ("id", &bravo.to_string()),
            ])
            .send()
            .await
    };
    let foreign = add(theirs.to_string()).await;
    assert_eq!(foreign.status, StatusCode::NOT_FOUND);
    let unknown = add("ops".into()).await;
    assert_eq!(unknown.status, StatusCode::BAD_REQUEST);
    assert_eq!(app.alerts(account, alpha).await, [mail]);
    for _ in 0..2 {
        assert_eq!(add(ops.to_string()).await.redirect(), Some("/"));
        let mut alerts = app.alerts(account, alpha).await;
        alerts.sort_unstable();
        assert_eq!(alerts, [ops, mail], "added to the one it had");
        assert_eq!(app.alerts(account, bravo).await, [ops]);
        assert!(app.alerts(account, charlie).await.is_empty());
    }
}

#[tokio::test]
async fn bulk_actions_are_guarded() {
    let (app, owner, ids) = seeded().await;
    let account = app.account_of(OWNER).await;
    let alpha = ids[0].to_string();

    // CSRF: a plain cross-site form post is refused.
    let forged = app
        .post("/monitors/bulk")
        .cookie(&owner)
        .plain()
        .form(&[("action", "delete"), ("id", &alpha)])
        .send()
        .await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN);
    // A wrong origin is refused too.
    let cross = app
        .post("/monitors/bulk")
        .cookie(&owner)
        .plain()
        .header("hx-request", "true")
        .header("origin", "https://evil.example")
        .form(&[("action", "delete"), ("id", &alpha)])
        .send()
        .await;
    assert_eq!(cross.status, StatusCode::FORBIDDEN);
    assert!(app.store.monitor(account, ids[0]).await.is_ok());

    // Viewers see no bulk controls and cannot post.
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let page = app.get("/").cookie(&viewer).send().await;
    assert!(!page.text.contains("id=\"bulk\""));
    assert!(!page.text.contains("select-box"));
    let refused = app
        .post("/monitors/bulk")
        .cookie(&viewer)
        .form(&[("action", "pause"), ("id", &alpha)])
        .send()
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);

    // Another account's monitor, among ours, changes nothing.
    let other = app.other_account("other@example.com").await;
    let foreign = app
        .http_monitor(other, "Theirs", "https://theirs.example/")
        .await;
    let mixed = app
        .post("/monitors/bulk")
        .cookie(&owner)
        .form(&[
            ("action", "pause"),
            ("id", &alpha),
            ("id", &foreign.to_string()),
        ])
        .send()
        .await;
    assert_eq!(mixed.status, StatusCode::NOT_FOUND);
    assert!(
        !app.store
            .monitor(account, ids[0])
            .await
            .unwrap()
            .monitor
            .paused
    );
    assert!(
        !app.store
            .monitor(other, foreign)
            .await
            .unwrap()
            .monitor
            .paused
    );

    for fields in [
        vec![("action", "pause")],
        vec![("action", "explode"), ("id", alpha.as_str())],
        vec![("action", "pause"), ("id", "abc")],
    ] {
        let bad = app
            .post("/monitors/bulk")
            .cookie(&owner)
            .form(&fields)
            .send()
            .await;
        assert_eq!(bad.status, StatusCode::BAD_REQUEST, "{fields:?}");
    }
}

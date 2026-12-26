//! The Monitors list: its filters, sorts, figures and quick actions.

use std::time::Duration;

use axum::http::StatusCode;
use serde_json::Value;
use uptimefish_core::{
    Check, CheckResult, HeartbeatCheck, LocationId, MonitorId, Outcome, TcpCheck, Timestamp,
};
use uptimefish_storage::{AccountId, TagId};

use crate::harness::{App, OWNER, Response, app};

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

/// A monitor's row. What it opens to is asked for apart, see
/// [`Seeded::row`].
fn row(html: &str, id: MonitorId) -> &str {
    let link = html
        .find(&format!("class=\"row-link\" href=\"/monitors/{id}\""))
        .unwrap();
    let start = html[..link].rfind("<tr class=\"mon-row").unwrap();
    let end = html[start..].find("</tr>").unwrap();
    &html[start..start + end]
}

struct Seeded {
    app: App,
    owner: String,
    account: AccountId,
    web: MonitorId,
    port: MonitorId,
    job: MonitorId,
}

/// "Web shop" (HTTP, group Shop, tags eu and prod), "Database" (TCP, tag
/// prod) and "Backup" (heartbeat).
async fn seeded() -> Seeded {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let web = app
        .http_monitor(account, "Web shop", "https://shop.example/health")
        .await;
    let port = app
        .monitor(
            account,
            "Database",
            Check::Tcp(TcpCheck {
                host: "db.example".into(),
                port: 5432,
            }),
        )
        .await;
    let job = app
        .monitor(
            account,
            "Backup",
            Check::Heartbeat(HeartbeatCheck {
                grace: Duration::from_secs(60),
            }),
        )
        .await;
    let now = app.now();
    let group = app.store.create_group(account, "Shop", now).await.unwrap();
    app.store
        .set_monitors_group(account, &[web], Some(group.id), now)
        .await
        .unwrap();
    for (name, monitors) in [("eu", vec![web]), ("prod", vec![web, port])] {
        let tag: TagId = app.store.create_tag(account, name, now).await.unwrap().id;
        app.store
            .tag_monitors(account, &monitors, tag)
            .await
            .unwrap();
    }
    Seeded {
        app,
        owner,
        account,
        web,
        port,
        job,
    }
}

impl Seeded {
    async fn list(&self, path: &str) -> String {
        let page = self.app.get(path).cookie(&self.owner).send().await;
        page.ok();
        page.text
    }

    /// Everything the list has about one monitor: its row on the page, and
    /// what it opens to.
    async fn row(&self, page: &str, id: MonitorId) -> String {
        let details = self.list(&format!("/fragments/monitors/{id}")).await;
        assert!(details.contains("class=\"check-summary\""));
        format!("{}{details}", row(page, id))
    }

    /// Posts as a button with `data-act` does, and reads its answer.
    async fn act(&self, session: &str, path: &str, fields: &[(&str, &str)]) -> (Response, Value) {
        let answer = self
            .app
            .post(path)
            .cookie(session)
            .header("accept", "application/json")
            .form(fields)
            .send()
            .await;
        let notice = serde_json::from_str(&answer.text).expect("a notice");
        (answer, notice)
    }

    async fn paused(&self, id: MonitorId) -> bool {
        let record = self.app.store.monitor(self.account, id).await.unwrap();
        record.monitor.paused
    }
}

#[tokio::test]
async fn the_filter_menu_narrows_by_type_group_tag_and_alerts() {
    let seeded = seeded().await;
    let group = seeded.app.store.groups(seeded.account).await.unwrap()[0].id;

    // Choices of one kind widen the list; kinds narrow each other.
    for (path, expected) in [
        ("/?type=tcp".to_owned(), vec!["Database"]),
        (
            "/?type=tcp&type=heartbeat&sort=name".to_owned(),
            vec!["Backup", "Database"],
        ),
        (format!("/?group={group}"), vec!["Web shop"]),
        (
            "/?group=none&sort=name".to_owned(),
            vec!["Backup", "Database"],
        ),
        // Two tags mean both.
        (
            "/?tag=prod&flat=1&sort=name".to_owned(),
            vec!["Database", "Web shop"],
        ),
        ("/?tag=prod&tag=eu".to_owned(), vec!["Web shop"]),
        ("/?type=tcp&tag=eu".to_owned(), vec![]),
        // Every word, in any order, in the name, address, group or tags.
        ("/?q=shop+health".to_owned(), vec!["Web shop"]),
        ("/?q=PROD+5432".to_owned(), vec!["Database"]),
        // What is not a choice is left out rather than an error.
        (
            format!("/?type=nope&group={group}&from=x"),
            vec!["Web shop"],
        ),
    ] {
        assert_eq!(names(&seeded.list(&path).await), expected, "{path}");
    }

    // Each choice says how many it has; one no monitor has is not offered.
    let page = seeded.list("/").await;
    let choices = &page[page.find("menu-panel left facets").unwrap()..];
    let choices = &choices[..choices.find("</details>").unwrap()];
    for (name, value, n) in [("type", "tcp", 1), ("tag", "prod", 2), ("group", "none", 2)] {
        let at = choices
            .find(&format!("name=\"{name}\" value=\"{value}\""))
            .unwrap_or_else(|| panic!("{name}={value}"));
        let end = at + choices[at..].find("</label>").unwrap();
        assert!(
            choices[at..end].contains(&format!(">{n}</span>")),
            "{name}={value}"
        );
    }
    assert!(!choices.contains("name=\"type\" value=\"dns\""));

    // Set filters are listed, each with a link that takes only it away.
    let page = seeded.list("/?type=tcp&tag=prod&q=data").await;
    for href in [
        "/?type=tcp&amp;tag=prod",
        "/?q=data&amp;tag=prod",
        "/?type=tcp&amp;q=data",
    ] {
        let href = href.replace("&amp;", "&#38;");
        assert!(page.contains(&format!("href=\"{href}\"")), "{href}");
    }
    assert!(!seeded.list("/").await.contains("class=\"filter-chip"));
}

#[tokio::test]
async fn a_list_nobody_is_alerted_for_says_so() {
    let seeded = seeded().await;
    // None has alerts: said once, not on every row.
    let page = seeded.list("/").await;
    assert!(page.contains("No alerts are set up"), "said above the list");
    assert!(!page.contains("class=\"unwatched\""));

    let channel = seeded.app.channel(seeded.account, "Ops", true).await;
    seeded
        .app
        .store
        .set_monitor_channels(seeded.account, seeded.web, &[channel])
        .await
        .unwrap();
    let page = seeded.list("/?sort=name").await;
    assert!(!page.contains("No alerts are set up"));
    assert!(!row(&page, seeded.web).contains("class=\"unwatched\""));
    assert!(row(&page, seeded.port).contains("class=\"unwatched\""));
    let page = seeded.list("/?alerts=none&sort=name").await;
    assert_eq!(names(&page), ["Backup", "Database"]);
}

#[tokio::test]
async fn headers_sort_the_list_and_turn_it_round() {
    let seeded = seeded().await;
    seeded.app.results(seeded.web, 20, true).await;
    seeded.app.results(seeded.port, 5, true).await;
    // The slowest first, then the other way; without a figure always last.
    let slowest = seeded.list("/?sort=latency&flat=1").await;
    assert_eq!(names(&slowest), ["Web shop", "Database", "Backup"]);
    assert!(slowest.contains("aria-sort=\"descending\""));
    assert_eq!(slowest.matches("aria-sort=").count(), 1);
    let turned = "/?sort=latency&#38;dir=asc&#38;flat=1";
    assert!(slowest.contains(&format!("href=\"{turned}\"")));
    let fastest = seeded.list(&turned.replace("&#38;", "&")).await;
    assert_eq!(names(&fastest), ["Database", "Web shop", "Backup"]);
    assert!(fastest.contains("aria-sort=\"ascending\""));
}

#[tokio::test]
async fn a_down_monitor_says_why() {
    let seeded = seeded().await;
    let page = seeded.list("/").await;
    assert!(row(&page, seeded.web).contains(">shop.example/health</span>"));
    seeded.app.incident(seeded.web).await;
    let page = seeded.list("/").await;
    let down = seeded.row(&page, seeded.web).await;
    assert!(down.contains("<span class=\"row-sub t-down\" title=\"HTTP 503\">HTTP 503</span>"));
    assert!(down.contains("<dt>Reason</dt><dd class=\"t-down\">HTTP 503</dd>"));
    assert!(!seeded.row(&page, seeded.port).await.contains("t-down"));
}

#[tokio::test]
async fn rows_offer_the_action_that_fits() {
    let seeded = seeded().await;
    let check = |id| format!("data-act=\"/monitors/{id}/check\"");
    let page = seeded.list("/").await;
    let web = seeded.row(&page, seeded.web).await;
    assert_eq!(web.matches(&check(seeded.web)).count(), 2);
    for part in [
        format!("href=\"/monitors/{}/edit\"", seeded.web),
        format!("href=\"/monitors/new?copy={}\"", seeded.web),
        format!("data-act=\"/monitors/{}/pause\"", seeded.web),
    ] {
        assert!(web.contains(&part), "{part}");
    }
    // Nothing to run for a job that calls in.
    let job = seeded.row(&page, seeded.job).await;
    assert!(!job.contains(&check(seeded.job)));
    seeded
        .act(
            &seeded.owner,
            &format!("/monitors/{}/pause", seeded.web),
            &[],
        )
        .await;
    let page = seeded.list("/").await;
    let paused = seeded.row(&page, seeded.web).await;
    assert!(!paused.contains(&check(seeded.web)));
    assert!(paused.contains(&format!("data-act=\"/monitors/{}/resume\"", seeded.web)));

    let viewer = seeded
        .app
        .user(&seeded.owner, "viewer@example.com", "viewer")
        .await;
    let page = seeded.app.get("/").cookie(&viewer).send().await;
    assert!(!page.ok().text.contains("data-act="));
    assert!(!page.text.contains("/edit\""));
    let details = format!("/fragments/monitors/{}", seeded.web);
    let details = seeded.app.get(&details).cookie(&viewer).send().await;
    assert!(!details.ok().text.contains("data-act="));
    assert!(!details.text.contains("/edit\""));
}

#[tokio::test]
async fn a_button_on_a_row_answers_with_a_notice() {
    let seeded = seeded().await;
    let path = format!("/monitors/{}/pause", seeded.web);
    let (answer, notice) = seeded.act(&seeded.owner, &path, &[]).await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(notice["kind"], "good");
    assert!(notice["message"].as_str().unwrap().contains("Web shop"));
    assert!(seeded.paused(seeded.web).await);
    // Its button takes it back.
    let undo = notice["undo"]["post"].as_str().unwrap().to_owned();
    let (_, notice) = seeded.act(&seeded.owner, &undo, &[]).await;
    assert!(!seeded.paused(seeded.web).await);
    // A resumed monitor is checked at once, so the page looks again soon.
    assert_eq!(notice["checking"], true);
    let job = |act: &str| format!("/monitors/{}/{act}", seeded.job);
    seeded.act(&seeded.owner, &job("pause"), &[]).await;
    let (_, notice) = seeded.act(&seeded.owner, &job("resume"), &[]).await;
    assert_eq!(notice["checking"], Value::Null, "a job calls by itself");

    // Without scripts, the page reloads and carries the notice in a cookie.
    let reload = seeded.app.post(&path).cookie(&seeded.owner).send().await;
    assert!(reload.redirect().is_some());
    let cookie = reload
        .headers
        .get_all("set-cookie")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .find(|value| value.starts_with("uf_notice=good."))
        .expect("a notice for the next page");
    assert!(cookie.contains("Max-Age=30") && cookie.contains("SameSite=Lax"));

    // Refusals are notices too.
    let viewer = seeded
        .app
        .user(&seeded.owner, "viewer@example.com", "viewer")
        .await;
    let resume = format!("/monitors/{}/resume", seeded.web);
    let (answer, notice) = seeded.act(&viewer, &resume, &[]).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    assert_eq!(notice["kind"], "bad");
    assert!(seeded.paused(seeded.web).await);
}

#[tokio::test]
async fn quick_bulk_buttons_outrank_the_menu() {
    let seeded = seeded().await;
    let (web, port) = (seeded.web.to_string(), seeded.port.to_string());
    let (answer, notice) = seeded
        .act(
            &seeded.owner,
            "/monitors/bulk",
            &[
                ("id", &web),
                ("id", &port),
                ("action", "delete"),
                ("do", "pause"),
            ],
        )
        .await;
    assert_eq!(answer.status, StatusCode::OK);
    assert_eq!(notice["message"], "Paused 2 monitors.");
    assert!(seeded.paused(seeded.web).await && seeded.paused(seeded.port).await);
    assert!(!seeded.paused(seeded.job).await);
}

#[tokio::test]
async fn a_check_that_cannot_run_says_why() {
    let seeded = seeded().await;
    let path = |id: MonitorId| format!("/monitors/{id}/check");
    // No engine runs in these tests, so nothing can be checked right now.
    let (answer, notice) = seeded.act(&seeded.owner, &path(seeded.web), &[]).await;
    assert_eq!(answer.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(notice["kind"], "bad");
    let (answer, notice) = seeded.act(&seeded.owner, &path(seeded.job), &[]).await;
    assert_eq!(answer.status, StatusCode::CONFLICT);
    assert!(notice["message"].as_str().unwrap().contains("heartbeat"));

    // Not for viewers, nor for another account's monitor.
    let viewer = seeded
        .app
        .user(&seeded.owner, "viewer@example.com", "viewer")
        .await;
    let (answer, _) = seeded.act(&viewer, &path(seeded.web), &[]).await;
    assert_eq!(answer.status, StatusCode::FORBIDDEN);
    let other = seeded.app.other_account("other@example.com").await;
    let theirs = seeded
        .app
        .http_monitor(other, "Theirs", "https://theirs.example/")
        .await;
    let (answer, notice) = seeded.act(&seeded.owner, &path(theirs), &[]).await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
    assert!(!notice["message"].as_str().unwrap().contains("Theirs"));
    // Never by following a link.
    let link = seeded
        .app
        .get(&path(seeded.web))
        .cookie(&seeded.owner)
        .send()
        .await;
    assert_eq!(link.status, StatusCode::METHOD_NOT_ALLOWED);
}

#[tokio::test]
async fn a_heartbeat_is_counted_by_the_clock() {
    let seeded = seeded().await;
    let page = seeded.list("/").await;
    assert!(row(&page, seeded.job).contains("Waiting for its first ping"));

    // Ten hours on, it has missed a ping ten minutes ago. Only the miss is
    // stored as a check, which must not read as 0% up.
    seeded.app.clock.advance(Duration::from_secs(10 * 3600));
    seeded.app.results(seeded.job, 1, false).await;
    seeded.app.incident(seeded.job).await;
    let page = seeded.list("/").await;
    let job = seeded.row(&page, seeded.job).await;
    assert!(job.contains(">98.33%</span>"), "{job}");
    assert!(
        !job.contains("Recent checks") && job.contains("strip-cell\"><span class=\"row-ping\">"),
        "{job}"
    );
    let own = seeded.list(&format!("/monitors/{}", seeded.job)).await;
    assert!(own.contains("98.33%"), "the same as on its own page");
    // Another monitor's checks still count as checks.
    seeded.app.results(seeded.web, 4, true).await;
    let page = seeded.list("/").await;
    assert!(row(&page, seeded.web).contains(">100%</span>"));
}

/// The rows' checkboxes are named `id` and belong to the bulk form, so in a
/// script the form's `id` is the checkboxes. A script that compares it never
/// knows the form, and the quick buttons would load the list again. Deleting
/// asks first in any case: the server does, see `lists.rs`.
#[tokio::test]
async fn the_bulk_script_knows_its_form() {
    let seeded = seeded().await;
    let page = seeded.list("/").await;
    assert!(page.contains(r#"form="bulk" name="id""#));
    let script = include_str!("../../assets/js/bulk.js");
    let submit = script
        .split_once(r#"addEventListener("submit""#)
        .expect("keeps the page")
        .1;
    assert!(submit.contains("event.target !== form()"));
    assert!(!submit.contains("if (event.target.id"));
}

/// Each choice says how many monitors it would leave beside the other
/// filters, and the menu keeps its choices.
#[tokio::test]
async fn counts_follow_the_other_filters() {
    let seeded = seeded().await;
    let count = |page: &str, value: &str| -> String {
        let choice = page.split(&format!("value=\"{value}\"")).nth(1).unwrap();
        let n = choice.split("<span class=\"n\">").nth(1).unwrap();
        n.split('<').next().unwrap().to_owned()
    };
    let chip = |page: &str, key: &str| -> String {
        let n = page.split(&format!("id=\"count-{key}\"")).nth(1).unwrap();
        n.split_once('>')
            .unwrap()
            .1
            .split('<')
            .next()
            .unwrap()
            .to_owned()
    };
    let all = seeded.list("/").await;
    assert_eq!(
        (count(&all, "http"), count(&all, "prod")),
        ("1".into(), "2".into())
    );
    assert_eq!(
        (chip(&all, "all"), chip(&all, "pending")),
        ("3".into(), "3".into())
    );

    let tcp = seeded.list("/?type=tcp").await;
    // Its own kind can still be widened; the others only narrow it.
    assert_eq!(count(&tcp, "http"), "1");
    assert_eq!(
        (count(&tcp, "eu"), count(&tcp, "prod")),
        ("0".into(), "1".into())
    );
    assert_eq!(
        (chip(&tcp, "all"), chip(&tcp, "pending")),
        ("1".into(), "1".into())
    );
    assert!(tcp.contains("</strong> of 3 shown"));
    // A status says what the others would show.
    let down = seeded.list("/?status=down&q=shop").await;
    assert_eq!(
        (chip(&down, "all"), chip(&down, "down")),
        ("1".into(), "0".into())
    );
    assert_eq!(count(&down, "http"), "0");
    let poll = seeded.list("/fragments/monitors?q=shop").await;
    assert_eq!(chip(&poll, "all"), "1");
}

#[tokio::test]
async fn a_filter_opens_folded_groups() {
    let seeded = seeded().await;
    let group = seeded.app.store.groups(seeded.account).await.unwrap()[0].id;
    let folded = async |path: &str| {
        let page = seeded.app.get(path).cookie(&seeded.owner);
        let page = page
            .with_cookie(&format!("uf_collapsed=g{group}"))
            .send()
            .await;
        page.ok().text.matches("class=\"collapsed\"").count()
    };
    assert_eq!(folded("/").await, 1);
    assert_eq!(folded("/?q=shop").await, 0, "a match would be out of sight");
}

#[tokio::test]
async fn a_check_during_maintenance_is_not_called_up() {
    let seeded = seeded().await;
    let now = seeded.app.now();
    let hour = Duration::from_secs(3600);
    seeded
        .app
        .store
        .create_maintenance(
            seeded.account,
            &uptimefish_storage::MaintenanceInput {
                title: "Move".into(),
                description: String::new(),
                starts_at: Timestamp::from_unix_millis(now.as_unix_millis() - 3_600_000),
                ends_at: now.saturating_add(hour),
                monitors: vec![seeded.web],
            },
            now,
        )
        .await
        .unwrap();
    let seen = CheckResult {
        monitor: seeded.web,
        location: LocationId(1),
        started_at: Timestamp::from_unix_millis(now.as_unix_millis() - 60_000),
        elapsed: Duration::from_millis(80),
        outcome: Outcome::Up { status: Some(200) },
        tls_days_remaining: None,
    };
    let store = &seeded.app.store;
    store.append_maintenance_results(&[seen]).await.unwrap();
    let page = seeded.list("/").await;
    let web = seeded.row(&page, seeded.web).await;
    assert!(web.contains("during maintenance"), "{web}");
    assert!(!web.contains("up in "));
}

#[tokio::test]
async fn it_says_when_alerts_are_only_switched_off() {
    let seeded = seeded().await;
    let off = seeded.app.channel(seeded.account, "Pager", false).await;
    let page = seeded.list("/").await;
    assert!(page.contains("All channels are off") && page.contains("Turn one on"));
    // A list from before it was switched off still offers it.
    let (_, notice) = seeded
        .act(
            &seeded.owner,
            "/monitors/bulk",
            &[
                ("id", &seeded.web.to_string()),
                ("action", &format!("channel:{off}")),
            ],
        )
        .await;
    assert_eq!(notice["kind"], "info");
    assert!(notice["message"].as_str().unwrap().contains("it is off"));
}

#[tokio::test]
async fn a_deleted_monitor_is_named_on_the_list() {
    let seeded = seeded().await;
    let gone = seeded
        .app
        .post(&format!("/monitors/{}/delete", seeded.port))
        .cookie(&seeded.owner)
        .send()
        .await;
    assert_eq!(gone.redirect(), Some("/"));
    let cookie = gone.header("set-cookie").unwrap();
    assert!(
        cookie.starts_with("uf_notice=good.Database%20is%20deleted."),
        "{cookie}"
    );
}

/// However many outages other monitors had, a heartbeat keeps its figures.
#[tokio::test]
async fn outages_of_others_cost_a_heartbeat_no_figures() {
    let seeded = seeded().await;
    seeded
        .app
        .store
        .record_ping(seeded.job, seeded.app.now())
        .await
        .unwrap();
    seeded.app.clock.advance(Duration::from_secs(3600));
    for _ in 0..1_000 {
        seeded.app.incident(seeded.web).await;
        seeded
            .app
            .store
            .resolve_incident(
                seeded.web,
                seeded.app.now(),
                &uptimefish_core::MonitorState::new(),
                None,
            )
            .await
            .unwrap();
    }
    let page = seeded.list("/").await;
    let job = row(&page, seeded.job);
    assert!(job.contains("100%"), "{job}");
}

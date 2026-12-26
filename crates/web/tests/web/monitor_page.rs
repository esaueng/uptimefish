//! A monitor's own page: its actions, figures and results.

use std::num::NonZeroU32;
use std::time::Duration;

use uptimefish_core::schedule::first_due;
use uptimefish_core::{
    Check, CheckResult, DnsCheck, DnsRecordType, Failure, HeartbeatCheck, LocationId, MonitorId,
    MonitorState, Outcome, Status, Timestamp, TlsCheck,
};
use uptimefish_storage::{AccountId, MaintenanceInput};

use crate::harness::{App, OWNER, app};

const MINUTE: i64 = 60_000;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

async fn page(app: &App, session: &str, path: &str) -> String {
    let page = app.get(path).cookie(session).send().await;
    page.ok();
    page.text
}

fn ago(app: &App, millis: i64) -> Timestamp {
    Timestamp::from_unix_millis(app.now().as_unix_millis() - millis)
}

fn result(monitor: MonitorId, at: Timestamp, failure: Option<Failure>) -> CheckResult {
    CheckResult {
        monitor,
        location: LocationId(1),
        started_at: at,
        elapsed: Duration::from_millis(100),
        outcome: match failure {
            Some(failure) => Outcome::Down { failure },
            None => Outcome::Up { status: Some(200) },
        },
        tls_days_remaining: None,
    }
}

fn state(status: Status, since: Timestamp) -> MonitorState {
    MonitorState {
        status,
        since: Some(since),
        ..MonitorState::new()
    }
}

/// The text between `start` and `end`, with tags dropped and spaces joined.
fn words(html: &str, start: &str, end: &str) -> String {
    let part = html.split(start).nth(1).expect(start);
    let part = part.split(end).next().unwrap();
    let mut out = String::new();
    let mut tag = false;
    for c in part.chars() {
        match c {
            '<' => tag = true,
            '>' => tag = false,
            c if !tag => out.push(c),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn timing(html: &str) -> String {
    words(html, "<p class=\"checked\">", "</p>")
}

fn rows(html: &str) -> usize {
    html.matches("class=\"check-time\"").count()
}

/// Changes a stored monitor.
async fn change(
    app: &App,
    account: AccountId,
    id: MonitorId,
    change: impl FnOnce(&mut uptimefish_core::Monitor),
) {
    let mut monitor = app.store.monitor(account, id).await.unwrap().monitor;
    change(&mut monitor);
    app.store
        .update_monitor(account, &monitor, app.now())
        .await
        .unwrap();
}

/// Every action is a link or a real form, and a button names the path that a
/// script posts to instead.
#[tokio::test]
async fn the_actions_follow_the_monitor() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Site", "https://example.com/a?b=1&c=2")
        .await;
    let path = format!("/monitors/{id}");
    // There are incidents to view only once there was one.
    let html = page(&app, &owner, &path).await;
    assert!(!html.contains("href=\"/incidents?monitor="));
    app.incident(id).await;
    let html = page(&app, &owner, &path).await;
    for (action, key) in [("check", "c"), ("pause", "p")] {
        assert!(html.contains(&format!(
            "<form method=\"post\" action=\"{path}/{action}\">"
        )));
        let button = format!("data-act=\"{path}/{action}\" data-key=\"{key}\"");
        assert!(html.contains(&button), "{action}");
    }
    for link in [
        format!("href=\"{path}/edit\" data-key=\"e\""),
        format!("href=\"/monitors/new?copy={id}\""),
        format!("href=\"/maintenance/new?monitor={id}\""),
        format!("href=\"/incidents?monitor={id}\""),
        format!("href=\"{path}/delete\""),
        "href=\"https://example.com/a?b=1&#38;c=2\" target=\"_blank\" rel=\"noopener noreferrer\""
            .to_owned(),
        "data-copy=\"https://example.com/a?b=1&#38;c=2\"".to_owned(),
    ] {
        assert!(html.contains(&link), "{link}");
    }

    // Paused, it can only be resumed; the refresh after the click says so.
    let paused = app.post(&format!("{path}/pause")).cookie(&owner);
    let paused = paused.header("accept", "application/json").send().await;
    assert!(paused.ok().text.contains(&format!("{path}/resume")));
    let html = page(&app, &owner, &format!("{path}/live")).await;
    assert!(html.contains(&format!("data-act=\"{path}/resume\" data-key=\"p\"")));
    assert!(!html.contains(&format!("{path}/check")));
    assert!(!html.contains(&format!("{path}/pause")));

    // The name alone is what a DNS monitor's address is.
    let dns = Check::Dns(DnsCheck {
        name: "example.com".into(),
        record_type: DnsRecordType::Mx,
        expected_values: Vec::new(),
    });
    let dns = app.monitor(account, "Mail", dns).await;
    let html = page(&app, &owner, &format!("/monitors/{dns}")).await;
    assert!(html.contains("<span class=\"target\">MX example.com</span>"));
    assert!(html.contains("data-copy=\"example.com\""));
    assert!(!html.contains("target=\"_blank\""));

    // A heartbeat has nothing to check, to open or to copy.
    let job = Check::Heartbeat(HeartbeatCheck {
        grace: Duration::from_secs(300),
    });
    let job = app.monitor(account, "Job", job).await;
    let html = page(&app, &owner, &format!("/monitors/{job}")).await;
    assert!(!html.contains(&format!("/monitors/{job}/check")));
    assert!(!html.contains("target=\"_blank\"") && !html.contains("Copy the address"));
    assert!(!html.contains("data-series"), "it has no response time");
}

/// A viewer keeps what only reads.
#[tokio::test]
async fn viewers_get_the_actions_that_only_read() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Site", "https://example.com/")
        .await;
    app.channel(account, "Ops", true).await;
    app.incident(id).await;
    app.store
        .create_maintenance(
            account,
            &MaintenanceInput {
                title: "Move <b>racks</b>".into(),
                description: String::new(),
                starts_at: ago(&app, -HOUR),
                ends_at: ago(&app, -2 * HOUR),
                monitors: vec![id],
            },
            app.now(),
        )
        .await
        .unwrap();
    let html = page(&app, &viewer, &format!("/monitors/{id}")).await;
    for shown in [
        "href=\"https://example.com/\" target=\"_blank\"",
        "Copy the address",
        &format!("href=\"/incidents?monitor={id}\""),
        "Nobody is told when this goes down.",
        "Move &#60;b&#62;racks&#60;/b&#62;",
    ] {
        assert!(html.contains(shown), "{shown}");
    }
    for hidden in [
        "data-act=",
        "data-key=\"e\"",
        "?copy=",
        "/maintenance/new",
        "/edit\"",
        "name=\"channel\"",
        "Choose who to tell",
    ] {
        assert!(!html.contains(hidden), "{hidden}");
    }
    let refused = app
        .post(&format!("/monitors/{id}/channels"))
        .cookie(&viewer)
        .form(&[])
        .send()
        .await;
    assert_eq!(refused.status, 403);
}

/// Another account's monitor is not there, however the page is asked for.
#[tokio::test]
async fn other_accounts_see_nothing() {
    let app = app().await;
    let owner = app.setup().await;
    let other = app.other_account("other@example.com").await;
    let id = app
        .http_monitor(other, "Secret", "https://secret.example/")
        .await;
    app.results(id, 3, false).await;
    for path in [
        "",
        "?results=failed",
        "/live",
        "/live?results=failed&show=200",
        "/series.json",
    ] {
        let page = app.get(&format!("/monitors/{id}{path}"));
        let page = page.cookie(&owner).send().await;
        // An empty series is all that one says.
        assert!(!page.text.contains("ecret"), "{path}");
        assert!(
            page.status == 404 || page.text.contains("\"t\":[]"),
            "{path}"
        );
    }
}

/// The page says when it was checked, and promises a next check only when it
/// knows of one.
#[tokio::test]
async fn it_says_when_it_was_checked_and_will_be() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Site", "https://example.com/")
        .await;
    let path = format!("/monitors/{id}");
    let interval = app.store.monitor(account, id).await.unwrap();
    let interval = interval.monitor.interval;
    let next = |app: &App| {
        let at = first_due(id, interval, app.now()).as_unix_millis();
        let time = at.div_euclid(1000).rem_euclid(DAY / 1000);
        let (hour, minute, second) = (time / 3600, time % 3600 / 60, time % 60);
        format!("T{hour:02}:{minute:02}:{second:02}Z\" data-soon")
    };

    // It is checked as soon as it is added, and the page waits for that.
    let html = page(&app, &owner, &path).await;
    assert!(timing(&html).starts_with("Not checked yet, first check "));
    assert!(html.contains("load delay:2s"));
    // The state comes just before its result.
    let down = state(Status::Down, app.now());
    app.store.save_state(id, &down).await.unwrap();
    let html = page(&app, &owner, &path).await;
    assert!(timing(&html).starts_with("Checked just now, next "));
    assert!(html.contains("load delay:2s"));
    app.store
        .save_state(id, &MonitorState::new())
        .await
        .unwrap();
    app.clock.advance(Duration::from_secs(30));
    let html = page(&app, &owner, &path).await;
    assert!(!html.contains("load delay:2s"));
    assert!(
        timing(&html).starts_with("Not checked yet, first check "),
        "{}",
        timing(&html)
    );
    assert!(html.contains(&next(&app)));

    app.results(id, 1, true).await;
    let html = page(&app, &owner, &path).await;
    assert!(
        timing(&html).starts_with("Checked a minute ago, next "),
        "{}",
        timing(&html)
    );
    assert!(html.contains(&next(&app)));

    // Nothing has checked it for a while, so nothing is promised.
    app.clock.advance(Duration::from_secs(1800));
    let html = page(&app, &owner, &path).await;
    assert_eq!(timing(&html), "Checked 31 minutes ago");
    assert!(!html.contains("data-soon"));

    // An edit sets it going again; a pause ends it.
    change(&app, account, id, |_| {}).await;
    let html = page(&app, &owner, &path).await;
    assert!(html.contains("data-soon"));
    change(&app, account, id, |monitor| monitor.paused = true).await;
    let html = page(&app, &owner, &path).await;
    assert_eq!(timing(&html), "Last checked 31 minutes ago");

    // A heartbeat: from the last ping, late only after the grace period.
    let job = Check::Heartbeat(HeartbeatCheck {
        grace: Duration::from_secs(300),
    });
    let job = app.monitor(account, "Job", job).await;
    let path = format!("/monitors/{job}");
    let html = page(&app, &owner, &path).await;
    assert_eq!(timing(&html), "No ping yet, first expected in a minute");
    app.store.record_ping(job, app.now()).await.unwrap();
    let html = page(&app, &owner, &path).await;
    assert_eq!(
        timing(&html),
        "Last ping just now, next expected in a minute"
    );
    app.clock.advance(Duration::from_secs(120));
    let html = page(&app, &owner, &path).await;
    assert_eq!(
        timing(&html),
        "Last ping 2 minutes ago, next expected any moment now"
    );
    app.clock.advance(Duration::from_secs(1200));
    let html = page(&app, &owner, &path).await;
    assert_eq!(
        timing(&html),
        "Last ping 22 minutes ago, next was due 21 minutes ago"
    );
}

/// After a pause the engine waits for a ping from the moment it resumed, so
/// the page does not call the one before the pause overdue.
#[tokio::test]
async fn a_resumed_heartbeat_starts_waiting_again() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let job = Check::Heartbeat(HeartbeatCheck {
        grace: Duration::from_secs(300),
    });
    let id = app.monitor(account, "Job", job).await;
    let path = format!("/monitors/{id}");
    app.store.record_ping(id, app.now()).await.unwrap();
    let up = state(Status::Up, app.now());
    app.store.save_state(id, &up).await.unwrap();
    change(&app, account, id, |monitor| monitor.paused = true).await;
    app.store
        .save_state(id, &state(Status::Paused, app.now()))
        .await
        .unwrap();
    app.clock.advance(Duration::from_secs(3 * 3600));
    let html = page(&app, &owner, &path).await;
    assert_eq!(timing(&html), "Last ping 3 hours ago");
    assert!(html.contains("No missed pings."));

    // The engine takes a moment to notice, and then says since when.
    change(&app, account, id, |monitor| monitor.paused = false).await;
    let resumed = "Last ping 3 hours ago, next expected in a minute";
    assert_eq!(timing(&page(&app, &owner, &path).await), resumed);
    app.store
        .save_state(id, &state(Status::Pending, app.now()))
        .await
        .unwrap();
    assert_eq!(timing(&page(&app, &owner, &path).await), resumed);
    app.clock.advance(Duration::from_secs(1200));
    let html = page(&app, &owner, &path).await;
    assert_eq!(
        timing(&html),
        "Last ping 3 hours ago, next was due 19 minutes ago"
    );
    // What the engine really leaves: the state from before the pause, while
    // it counts from the resume. When a ping is due is then not known here.
    let up = state(Status::Up, ago(&app, 3 * HOUR));
    app.store.save_state(id, &up).await.unwrap();
    let html = page(&app, &owner, &path).await;
    assert_eq!(timing(&html), "Last ping 3 hours ago");
}

/// An agent asks for its work when it can, so its next check has no time.
/// Without results on record, a pause does not say there never were any.
#[tokio::test]
async fn it_promises_nothing_it_does_not_know() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Site", "https://example.com/")
        .await;
    let path = format!("/monitors/{id}");
    let agent = app.store.create_agent(account, "<b>nas</b>", app.now());
    let agent = agent.await.unwrap().id;
    app.store
        .set_monitor_location(account, id, Some(agent), app.now())
        .await
        .unwrap();
    let html = page(&app, &owner, &path).await;
    assert_eq!(
        timing(&html),
        "Waiting for a check by agent &#60;b&#62;nas&#60;/b&#62;"
    );
    assert!(
        !html.contains(&format!("{path}/check")),
        "it runs elsewhere"
    );
    app.results(id, 1, true).await;
    let html = page(&app, &owner, &path).await;
    assert_eq!(
        timing(&html),
        "Checked a minute ago by agent &#60;b&#62;nas&#60;/b&#62;"
    );
    assert!(!html.contains("data-soon"));
    // Nor does the page ask at a time of its own.
    assert!(html.contains("hx-trigger=\"every 10s, uf-refresh from:body\""));

    let other = app
        .http_monitor(account, "Other", "https://example.org/")
        .await;
    change(&app, account, other, |monitor| monitor.paused = true).await;
    let html = page(&app, &owner, &format!("/monitors/{other}")).await;
    assert_eq!(timing(&html), "Not checked while it is paused");
    assert!(!html.contains("first check"));
}

/// The page asks again a few seconds after the next check is due, however
/// soon that is, and otherwise on its timer.
#[tokio::test]
async fn it_asks_again_just_after_the_next_check() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Site", "https://example.com/")
        .await;
    let path = format!("/monitors/{id}");
    let interval = app.store.monitor(account, id).await.unwrap();
    let interval = interval.monitor.interval;
    app.store
        .save_state(id, &state(Status::Up, app.now()))
        .await
        .unwrap();
    for left in [58, 50, 2] {
        let due = first_due(id, interval, app.now()).as_unix_millis();
        let minute = interval.duration().as_millis() as i64;
        let wait = (due - left * 1000 - app.now().as_unix_millis()).rem_euclid(minute);
        app.clock.advance(Duration::from_millis(wait as u64));
        app.results(id, 1, true).await;
        let html = page(&app, &owner, &path).await;
        let trigger = html.split("hx-trigger=\"every ").nth(1).unwrap();
        let trigger = trigger.split('"').next().unwrap();
        if left == 58 {
            assert_eq!(trigger, "60s, uf-refresh from:body");
        } else {
            let wait = left + 5;
            let want = format!("60s, uf-refresh from:body, load delay:{wait}s");
            assert_eq!(trigger, want);
        }
    }
}

/// An outage is at the top once: since when, why, and where to read on.
#[tokio::test]
async fn an_outage_is_said_at_the_top() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Site", "https://example.com/")
        .await;
    let path = format!("/monitors/{id}");
    change(&app, account, id, |monitor| {
        monitor.failure_threshold = NonZeroU32::new(3).unwrap();
    })
    .await;

    // One failure is not an outage yet, and says so.
    let up = state(Status::Up, ago(&app, DAY));
    app.store.save_state(id, &up).await.unwrap();
    let failed = result(id, ago(&app, MINUTE), Some(Failure::Dns));
    app.store.append_results(&[failed]).await.unwrap();
    let html = page(&app, &owner, &path).await;
    let notices = |html: &str| words(html, "class=\"monitor-notices\">", "<section");
    let state = |html: &str| words(html, "<p class=\"state\">", "</p>");
    assert!(
        notices(&html).starts_with(
            "The latest check failed: DNS lookup failed. It counts as down once 3 scheduled checks in a row have failed."
        ),
        "{}",
        notices(&html)
    );
    assert_eq!(state(&html), "Up for 1d");

    let incident = app.incident(id).await;
    let html = page(&app, &owner, &path).await;
    assert_eq!(
        state(&html),
        "Down for 10m, since 31 Dec 2025 23:50 · Incident: HTTP 503"
    );
    assert!(html.contains(&format!(
        "id=\"open-incident\" href=\"/incidents/{}\"",
        incident.id
    )));
    assert!(!html.contains("The latest check failed"));
    assert!(!notices(&html).contains("Down"), "it is said once");

    // Paused, it is not looked at, so it is not called down.
    change(&app, account, id, |monitor| monitor.paused = true).await;
    let html = page(&app, &owner, &path).await;
    assert!(state(&html).starts_with("Paused"), "{}", state(&html));
    assert!(!html.contains("open-incident") && !html.contains(">Down<"));
}

/// A low uptime says in words how much was missing.
#[tokio::test]
async fn figures_say_what_was_missing() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Site", "https://example.com/")
        .await;
    let path = format!("/monitors/{id}");
    let mut checks: Vec<CheckResult> = (1..=100)
        .map(|i| result(id, ago(&app, i * MINUTE), None))
        .collect();
    checks[4].elapsed = Duration::from_millis(12_500);
    checks[9].outcome = Outcome::Down {
        failure: Failure::Timeout,
    };
    app.store.append_results(&checks).await.unwrap();
    let html = page(&app, &owner, &path).await;
    assert!(html.contains(
        "Uptime 24h</span><span class=\"v\">99.00%</span><span class=\"figure-note low\">1 of 100 failed<"
    ));
    // (98 * 100 + 12500) / 99.
    assert!(html.contains(
        "Response 24h</span><span class=\"v\">225 ms</span><span class=\"figure-note\">Average, slowest 12.5 s<"
    ));

    // An outage from before the last day counts for the part within it.
    let started = ago(&app, DAY + HOUR);
    let incident = uptimefish_core::Incident {
        monitor: id,
        started_at: started,
        resolved_at: None,
        cause: Failure::Timeout,
    };
    let down = state(Status::Down, started);
    app.store
        .open_incident(&incident, &down, None)
        .await
        .unwrap();
    let resolved = ago(&app, DAY - 30 * MINUTE);
    let up = state(Status::Up, resolved);
    app.store
        .resolve_incident(id, resolved, &up, None)
        .await
        .unwrap();
    let html = page(&app, &owner, &path).await;
    let note = |range: &str| {
        let stat = format!("Uptime {range}</span>");
        words(&html, &stat, "</div>")
    };
    // A period ends a millisecond from now, to have what happens now.
    assert!(note("24h").contains("29m down") || note("24h").contains("30m down"));
    assert!(note("7d").contains("1h 30m down"), "{}", note("7d"));
    // How many checks that was stays beside it.
    assert!(note("7d").contains("1 of 100 failed"), "{}", note("7d"));

    // A heartbeat stores only what it missed, so its uptime counts time.
    let job = Check::Heartbeat(HeartbeatCheck {
        grace: Duration::from_secs(300),
    });
    let job = app.monitor(account, "Job", job).await;
    let path = format!("/monitors/{job}");
    let html = page(&app, &owner, &path).await;
    assert!(html.contains("Uptime 24h</span><span class=\"v\">–</span></div>"));
    app.clock.advance(Duration::from_secs(10 * 3600));
    app.store.record_ping(job, app.now()).await.unwrap();
    let missed = result(job, ago(&app, 2 * HOUR), Some(Failure::HeartbeatOverdue));
    app.store.append_results(&[missed]).await.unwrap();
    let html = page(&app, &owner, &path).await;
    assert!(
        html.contains(
            "Uptime 24h</span><span class=\"v\">100.00%</span><span class=\"figure-note \">1 missed ping<"
        ),
        "{html}"
    );
    assert!(html.contains("Missed pings") && html.contains("Heartbeat overdue"));
    assert!(!html.contains("results=failed"), "all of them are");
}

/// Nobody knows how a paused monitor does, so its figures end at the pause.
#[tokio::test]
async fn a_pause_stops_the_clock() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let job = Check::Heartbeat(HeartbeatCheck {
        grace: Duration::from_secs(300),
    });
    let fine = app.monitor(account, "Fine", job.clone()).await;
    let late = app.monitor(account, "Late", job).await;
    let site = app
        .http_monitor(account, "Site", "https://example.com/")
        .await;
    app.clock.advance(Duration::from_secs(10 * 3600));
    app.store.record_ping(fine, app.now()).await.unwrap();
    app.incident(late).await;
    app.incident(site).await;
    app.clock.advance(Duration::from_secs(1200));
    for id in [fine, late, site] {
        change(&app, account, id, |monitor| monitor.paused = true).await;
        let paused = state(Status::Paused, app.now());
        app.store.save_state(id, &paused).await.unwrap();
    }
    let figure = async |id: MonitorId, range: &str| {
        let html = page(&app, &owner, &format!("/monitors/{id}")).await;
        words(&html, &format!("Uptime {range}</span>"), "</div>")
    };
    let was = figure(late, "24h").await;
    assert!(was.contains("%30m down"), "{was}");
    app.clock.advance(Duration::from_secs(5 * 3600));
    let is = figure(late, "7d").await;
    assert!(is.contains("%30m down"), "{is}");
    let is = figure(site, "24h").await;
    assert!(is.contains("30m down"), "{is}");
    // Paused longer than the period: there is no figure for it.
    app.clock.advance(Duration::from_secs(3 * 86_400));
    for id in [fine, late, site] {
        let checks = if id == site { "No checks" } else { "" };
        assert_eq!(figure(id, "24h").await, format!("–{checks}"));
    }
    let list = page(&app, &owner, "/").await;
    assert!(!list.contains(">100%</span>"));
}

/// A certificate warns in time, against the days its own check asks for.
#[tokio::test]
async fn certificates_warn_before_they_fail() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let check = Check::Tls(TlsCheck {
        host: "example.com".into(),
        port: 443,
        sni: None,
        min_days_remaining: 14,
    });
    let id = app.monitor(account, "Cert", check).await;
    for (minutes, days, class) in [(30, 64, ""), (20, 21, "low"), (10, 14, "bad")] {
        let mut seen = result(id, ago(&app, minutes * MINUTE), None);
        seen.tls_days_remaining = Some(days);
        app.store.append_results(&[seen]).await.unwrap();
        let html = page(&app, &owner, &format!("/monitors/{id}")).await;
        let figure = format!(
            "<span class=\"v\">{days} <small>days left</small></span>\
             <span class=\"figure-note {class}\">Fails at 14 days</span>"
        );
        assert!(html.contains(&figure), "{days}");
    }
}

/// The results can be cut down to the failures, and listed further back.
/// The range, the filter and the count keep each other, also in the page's
/// own refresh.
#[tokio::test]
async fn results_have_a_filter_and_more() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Site", "https://example.com/")
        .await;
    let path = format!("/monitors/{id}");
    let empty = page(&app, &owner, &format!("{path}?results=failed")).await;
    assert!(empty.contains("No failed checks in the last 30 days."));

    let mut checks: Vec<CheckResult> = (1..=300)
        .map(|i| result(id, ago(&app, i * MINUTE), None))
        .collect();
    // Two weeks ago, far beyond the newest that any page lists, and one
    // from before the time the filter covers.
    checks.push(result(id, ago(&app, 14 * DAY), Some(Failure::Dns)));
    checks.push(result(id, ago(&app, 31 * DAY), Some(Failure::Keyword)));
    app.store.append_results(&checks).await.unwrap();

    let html = page(&app, &owner, &path).await;
    assert_eq!(rows(&html), 15);
    assert!(!html.contains("DNS lookup failed"));
    assert!(html.contains(&format!("hx-get=\"{path}/live\"")));
    assert!(html.contains(&format!(
        "id=\"results-all\" href=\"{path}\" aria-current=\"true\""
    )));
    let html = page(&app, &owner, &format!("{path}?results=failed&range=7d")).await;
    assert_eq!(rows(&html), 1);
    assert!(html.contains("DNS lookup failed") && !html.contains("Keyword rule failed"));
    // The time a phone has room for, and the whole one on it.
    assert!(
        html.contains(
            "data-local=\"short\" title=\"2025-12-18 00:00 UTC\">18 Dec 2025 00:00</time>"
        )
    );
    for link in [
        "id=\"results-failed\" href=\"{path}?range=7d&#38;results=failed\" aria-current=\"true\"",
        "id=\"results-all\" href=\"{path}?range=7d\">",
        "id=\"range-24h\" href=\"{path}?results=failed\" data-range=\"{path}/series.json?range=24h\">",
        "id=\"range-30d\" href=\"{path}?range=30d&#38;results=failed\" data-range=\"{path}/series.json?range=30d\">",
        "hx-get=\"{path}/live?range=7d&#38;results=failed\"",
    ] {
        let link = link.replace("{path}", &path);
        assert!(html.contains(&link), "{link}");
    }

    // Each view link takes the place of a refresh that is on its way, whose
    // late answer would undo it, and so brings all that the refresh does.
    let refresh = html.split("hx-select-oob=\"").nth(1).unwrap();
    let refresh = refresh.split('"').next().unwrap();
    let mut groups = 0;
    for group in html.split('<').filter(|tag| tag.contains("show:none")) {
        groups += 1;
        assert!(
            group.contains("hx-sync=\"#monitor-head:replace\""),
            "{group}"
        );
        assert!(group.contains("#monitor-head,"), "{group}");
        // The ranges, which keep the filter, are the script's to change.
        for part in refresh.split(',').chain(["#chart-range"]) {
            assert!(group.contains(part), "{part} in {group}");
        }
    }
    assert_eq!(groups, 1, "the filter");

    // More in steps, up to a bound, whatever the address asks for.
    let mut next = format!("{path}?range=30d");
    for count in [15, 50, 100, 200] {
        let html = page(&app, &owner, &next).await;
        assert_eq!(rows(&html), count);
        // The filter's links and the one for more.
        assert_eq!(html.matches("show:none").count(), 2);
        match html.split("id=\"more-results\" href=\"").nth(1) {
            Some(rest) => {
                next = rest.split('"').next().unwrap().replace("&#38;", "&");
                assert!(next.contains("range=30d"), "{next}");
            }
            None => {
                assert_eq!(count, 200);
                // It takes over the focus of the link that is gone.
                assert!(html.contains("id=\"more-results\" tabindex=\"-1\">These are the newest"));
            }
        }
    }
    for (asked, count) in [("999999", 200), ("20", 50), ("-1", 15), ("x", 15)] {
        let html = page(&app, &owner, &format!("{path}?show={asked}")).await;
        assert_eq!(rows(&html), count, "{asked}");
    }
    let odd = page(
        &app,
        &owner,
        &format!("{path}?results=%22%3E&range=%3Cb%3E"),
    )
    .await;
    assert_eq!(rows(&odd), 15);
    assert!(!odd.contains("<b>"));
}

/// Names and labels are text, also in the links to the list they are in.
#[tokio::test]
async fn labels_are_text_and_lead_to_the_list() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "<i>Site</i>", "https://example.com/")
        .await;
    let now = app.now();
    let group = app.store.create_group(account, "A & <b>", now);
    let group = group.await.unwrap().id;
    let tag = app.store.create_tag(account, "x\"&y=1", now).await.unwrap();
    app.store
        .set_monitors_group(account, &[id], Some(group), now)
        .await
        .unwrap();
    app.store
        .set_monitor_tags(account, id, &[tag.id])
        .await
        .unwrap();
    let html = page(&app, &owner, &format!("/monitors/{id}")).await;
    assert!(!html.contains("<i>Site") && !html.contains("<b>"));
    assert!(html.contains(&format!("href=\"/?group={group}\"")));
    assert!(html.contains("href=\"/?tag=x%22%26y%3D1\""));
    let list = page(&app, &owner, "/?tag=x%22%26y%3D1").await;
    assert!(list.contains(&format!("href=\"/monitors/{id}\"")));
}

/// The alerts come first in their column while nobody is told, and a save is
/// answered in the page's corner, with or without a script.
#[tokio::test]
async fn alerts_come_first_until_someone_is_told() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let ops = app.channel(account, "Ops", true).await;
    let id = app
        .http_monitor(account, "Site", "https://example.com/")
        .await;
    let path = format!("/monitors/{id}");
    let first = |html: &str| {
        html.find("id=\"alerts\"").unwrap() < html.find("id=\"monitor-incidents\"").unwrap()
    };
    let html = page(&app, &owner, &path).await;
    assert!(first(&html) && html.contains("href=\"#alerts\""));
    let saved = app
        .post(&format!("{path}/channels"))
        .cookie(&owner)
        .header("accept", "application/json")
        .form(&[("channel", &ops.to_string())])
        .send()
        .await;
    assert_eq!(
        saved.ok().text,
        "{\"kind\":\"good\",\"message\":\"Alerts saved.\"}"
    );
    assert_eq!(app.alerts(account, id).await, [ops]);
    let html = page(&app, &owner, &path).await;
    assert!(!first(&html) && !html.contains("href=\"#alerts\""));
    // Someone else's channel is not there to choose.
    let other = app.other_account("other@example.com").await;
    let theirs = app.channel(other, "Theirs", true).await;
    let refused = app
        .post(&format!("{path}/channels"))
        .cookie(&owner)
        .form(&[("channel", &theirs.to_string())])
        .send()
        .await;
    assert_eq!(refused.status, 404);
    assert_eq!(app.alerts(account, id).await, [ops]);
}

/// A new ping URL can be copied, alone and as a command, on that page only.
#[tokio::test]
async fn a_new_ping_url_is_there_to_copy_once() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let job = Check::Heartbeat(HeartbeatCheck {
        grace: Duration::from_secs(300),
    });
    let id = app.monitor(account, "Job", job).await;
    let path = format!("/monitors/{id}");
    let before = page(&app, &owner, &path).await;
    assert!(before.contains("Create a ping URL"));
    let issued = app.post(&format!("{path}/ping-token")).cookie(&owner);
    let issued = issued.send().await;
    let html = &issued.ok().text;
    let url = html.split("<code class=\"secret\" tabindex=\"0\">").nth(1);
    let url = url.unwrap().split('<').next().unwrap();
    assert!(url.starts_with("https://uptime.example/ping/"), "{url}");
    // Each has a button that copies the code before it.
    let copy = "</code><button type=\"button\" class=\"button";
    let command = format!(">curl -fsS -m 10 --retry 3 -o /dev/null {url}{copy}");
    assert!(html.contains(&command));
    assert!(html.contains(&format!("{url}{copy}")));
    assert_eq!(html.matches(" data-copy data-copied=").count(), 2);
    for path in [path.clone(), format!("{path}/live")] {
        let later = page(&app, &owner, &path).await;
        assert!(!later.contains(url) && !later.contains(" data-copy "));
        assert!(later.contains("Issue a new ping URL"));
    }
}

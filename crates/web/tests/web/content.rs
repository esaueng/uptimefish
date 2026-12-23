//! What the incident, maintenance and status page screens, the bell and
//! the command palette show, and how lists are split up.

use axum::http::StatusCode;
use uptimefish_core::{Failure, Incident, MonitorId, MonitorState, Status, Timestamp};
use uptimefish_storage::{AccountId, MaintenanceInput};

use crate::harness::{App, BASE, OWNER, app};

const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;

fn state(status: Status, at: Timestamp) -> MonitorState {
    let down = (status == Status::Down).then_some(at);
    MonitorState {
        status,
        consecutive_failures: 0,
        since: Some(at),
        outage_since: down,
        last_failure_at: down,
    }
}

/// An incident that began `ago` milliseconds back and lasted ten minutes.
async fn over(app: &App, monitor: MonitorId, ago: i64) {
    let at = Timestamp::from_unix_millis(app.now().as_unix_millis() - ago);
    let end = Timestamp::from_unix_millis(at.as_unix_millis() + 600_000);
    let incident = Incident {
        monitor,
        started_at: at,
        resolved_at: None,
        cause: Failure::Status { code: 503 },
    };
    let down = state(Status::Down, at);
    app.store
        .open_incident(&incident, &down, None)
        .await
        .unwrap();
    let up = state(Status::Up, end);
    let ended = app.store.resolve_incident(monitor, end, &up, None).await;
    ended.unwrap().0.unwrap();
}

async fn window(app: &App, account: AccountId, title: &str, starts: i64, ends: i64) {
    let now = app.now().as_unix_millis();
    let input = MaintenanceInput {
        title: title.into(),
        description: String::new(),
        starts_at: Timestamp::from_unix_millis(now + starts),
        ends_at: Timestamp::from_unix_millis(now + ends),
        monitors: vec![],
    };
    app.store
        .create_maintenance(account, &input, app.now())
        .await
        .unwrap();
}

/// Where each of `parts` starts in `text`, which must hold them in order.
fn in_order(text: &str, parts: &[&str]) {
    let mut from = 0;
    for part in parts {
        let at = text[from..].find(part);
        from += at.unwrap_or_else(|| panic!("{part} after the ones before it in {text}"));
    }
}

#[tokio::test]
async fn ongoing_incidents_come_first_however_old() {
    let app = app().await;
    app.setup().await;
    let account = app.account_of(OWNER).await;
    let url = "https://a.example/";
    let stuck = app.http_monitor(account, "Stuck service", url).await;
    let open = app.incident(stuck).await;
    app.store
        .add_incident_note(account, open.id, app.now(), "Waiting for the <host>.")
        .await
        .unwrap();
    let flaky = app.http_monitor(account, "Flaky service", url).await;
    // More than a page of newer ones than the one still open.
    app.clock.set(Timestamp::from_unix_millis(
        app.now().as_unix_millis() + 40 * DAY + 12 * HOUR,
    ));
    for n in (1..=60).rev() {
        over(&app, flaky, n * 6 * HOUR).await;
    }
    // That long away needs a new login.
    let owner = app.login(OWNER).await;
    let get = |path: &'static str| app.get(path).cookie(&owner).send();

    let all = get("/incidents").await;
    all.ok();
    in_order(
        &all.text,
        &[
            r#"class="n">1</span>"#,
            r#"id="ongoing-heading""#,
            "Stuck service",
            "Waiting for the &#60;host&#62;.",
            r#"id="resolved-heading""#,
            r#"<h3 class="day-name">Today</h3>"#,
            "Flaky service",
            r#"<h3 class="day-name">Yesterday</h3>"#,
            "/incidents?page=2",
        ],
    );
    let ongoing = get("/incidents?show=ongoing").await;
    assert!(ongoing.text.contains("Stuck service"));
    assert!(!ongoing.text.contains("Flaky service"));
    let resolved = get("/incidents?show=resolved").await;
    assert!(resolved.text.contains("Flaky service"));
    assert!(!resolved.text.contains("Stuck service"));
    assert!(
        resolved
            .text
            .contains("/incidents?show=resolved&#38;page=2")
    );
    let second = get("/incidents?show=resolved&page=2").await;
    second.ok();
    assert!(second.text.contains("Flaky service"));
    assert!(second.text.contains(r#"href="/incidents?show=resolved""#));
    // Anything else in the address shows everything.
    get("/incidents?show=nonsense").await.ok();

    // The bell has it as well, though it is far from the newest.
    let bell = get("/fragments/notifications").await;
    in_order(&bell.text, &["Ongoing: 1", "Stuck service", "Resolved"]);
}

#[tokio::test]
async fn empty_places_say_what_they_are_for() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    for (path, words) in [
        ("/incidents", "Calm waters"),
        ("/incidents?show=ongoing", "Nothing is down"),
        ("/status-pages", "Let people see for themselves"),
        ("/maintenance", "No maintenance planned"),
        ("/status-pages/new", "You have no monitors yet"),
        ("/maintenance/new", "You have no monitors yet"),
        ("/fragments/notifications", "Nothing has gone down yet"),
    ] {
        let page = app.get(path).cookie(&owner).send().await;
        page.ok();
        assert!(page.text.contains(words), "{path}: {}", page.text);
    }
    let seen = app.get("/status-pages").cookie(&viewer).send().await;
    assert!(seen.text.contains("No status pages yet"));
    assert!(!seen.text.contains("/status-pages/new"));
}

#[tokio::test]
async fn an_incident_says_where_its_updates_are_shown() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let api = app.http_monitor(account, "API", "https://a.example/").await;
    let incident = app.incident(api).await;
    let path = format!("/incidents/{}", incident.id);
    let page = app.get(&path).cookie(&owner).send().await;
    assert!(page.text.contains("Went down:"));
    assert!(page.text.contains("data-fill=\"#f-body\""));
    assert!(!page.text.contains("Public: anyone can read it"));

    app.page(account, "draft", false, None, &[(api, None)])
        .await;
    app.page(account, "acme", true, None, &[(api, None)]).await;
    let page = app.get(&path).cookie(&owner).send().await;
    assert!(page.text.contains("Public: anyone can read it"));
    assert!(page.text.contains(r#"href="/status/acme""#));
    assert!(!page.text.contains(r#"href="/status/draft""#));

    // An empty update is refused beside its field.
    let empty = app
        .post(&format!("{path}/notes"))
        .cookie(&owner)
        .form(&[("body", " ")])
        .send()
        .await;
    assert_eq!(empty.status, StatusCode::UNPROCESSABLE_ENTITY);
    in_order(&empty.text, &["aria-invalid=\"true\"", "Write an update"]);
}

#[tokio::test]
async fn maintenance_is_split_into_now_next_and_over() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    window(&app, account, "Next week", 7 * DAY, 7 * DAY + HOUR).await;
    window(&app, account, "Tomorrow", DAY, DAY + HOUR).await;
    window(&app, account, "Right now", -HOUR, HOUR).await;
    for n in 1..=7 {
        let title = format!("Past {n}");
        window(&app, account, &title, -n * DAY, -n * DAY + 2 * HOUR).await;
    }
    let list = app.get("/maintenance").cookie(&owner).send().await;
    list.ok();
    in_order(
        &list.text,
        &[
            "In progress",
            "Right now",
            "Ends in 1h",
            "Upcoming",
            "Tomorrow",
            "Starts in 1d",
            "Next week",
            r#"id="past-heading""#,
            "Past 1",
            "Lasted 2h",
            "Past 5",
            "Show 2 older",
            "Past 6",
        ],
    );
    let form = app.get("/maintenance/new").cookie(&owner).send().await;
    for minutes in [30, 60, 120, 240] {
        let button = format!(r#"data-minutes="{minutes}""#);
        assert!(form.text.contains(&button), "{button}");
    }
}

#[tokio::test]
async fn status_page_cards_say_how_each_page_is() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let api = app.http_monitor(account, "API", "https://a.example/").await;
    app.incident(api).await;
    app.page(account, "acme", true, None, &[(api, None)]).await;
    app.page(account, "draft", false, None, &[]).await;
    let list = app.get("/status-pages").cookie(&owner).send().await;
    list.ok();
    let address = format!("{BASE}/status/acme");
    assert!(list.text.contains(&address));
    assert!(list.text.contains("data-copy=\"#page-url-"));
    assert!(list.text.contains("No monitors on it yet"));
    assert!(!list.text.contains(&format!("{BASE}/status/draft")));

    // An address that is taken is an error on the address.
    let taken = app
        .post("/status-pages")
        .cookie(&owner)
        .form(&[
            ("title", "Second"),
            ("slug", "acme"),
            ("bar_window", "24h"),
            ("section_name_1", ""),
        ])
        .send()
        .await;
    assert_eq!(
        taken.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        taken.text
    );
    in_order(
        &taken.text,
        &[r#"id="f-slug""#, r#"aria-invalid="true""#, "already has"],
    );
}

#[tokio::test]
async fn public_pages_explain_their_squares_and_fold_old_incidents() {
    let app = app().await;
    app.setup().await;
    let account = app.account_of(OWNER).await;
    let api = app.http_monitor(account, "API", "https://a.example/").await;
    app.page(account, "acme", true, None, &[(api, None)]).await;
    let page = app.get("/status/acme").send().await;
    page.ok();
    assert!(page.text.contains("One square for each day:"));
    assert!(page.text.contains("No incidents have ended"));
    // Every day says what happened in words, without a pointer.
    assert_eq!(page.text.matches(r#"<li class="q-"#).count(), 90);

    for n in (1..=10).rev() {
        over(&app, api, n * DAY).await;
    }
    // A built page is kept for a few seconds, so this looks at another.
    app.page(account, "busy", true, None, &[(api, None)]).await;
    let page = app.get("/status/busy").send().await;
    page.ok();
    in_order(
        &page.text,
        &[
            r#"id="past-heading""#,
            r#"<h3 class="day-name">Yesterday</h3>"#,
            "Down for <b>10m</b>",
            "Show 5 older",
        ],
    );
}

#[tokio::test]
async fn the_palette_offers_what_a_person_may_do() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    app.http_monitor(account, "<b>Shop</b> front", "https://a.example/")
        .await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let home = app.get("/").cookie(&owner).send().await;
    for command in [
        "/monitors/new",
        "/status-pages/new",
        "/settings/appearance",
        "data-palette-theme",
    ] {
        assert!(home.text.contains(command), "{command}");
    }
    let search = |cookie: String, q: &'static str| {
        let app = &app;
        async move {
            let path = format!("/fragments/search?q={q}");
            app.get(&path).cookie(&cookie).send().await
        }
    };
    let found = search(owner.clone(), "status%20page").await;
    assert!(found.text.contains(r#"href="/status-pages/new""#));
    let found = search(viewer, "status%20page").await;
    assert!(!found.text.contains(r#"href="/status-pages/new""#));
    // The part that matched is marked, and names stay escaped.
    let found = search(owner.clone(), "shop").await;
    assert!(
        found.text.contains("&#60;b&#62;<mark>Shop</mark>"),
        "{}",
        found.text
    );
    let none = search(owner, "zzz").await;
    assert!(none.text.contains("Nothing matches"));
}

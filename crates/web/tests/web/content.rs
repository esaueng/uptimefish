//! What the incident, maintenance and status page screens, the bell and
//! the command palette show, and how lists are split up.

use axum::http::StatusCode;
use uptimefish_core::{Failure, Incident, MonitorId, MonitorState, Status, Timestamp};
use uptimefish_storage::{AccountId, MaintenanceFilter, MaintenanceInput, Page};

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
            r#"id="count-open">1</span>"#,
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
    // Every monitor is a choice in the filters above the list.
    let listed = |text: &str| {
        let (_, list) = text.split_once(r#"id="incident-results""#).unwrap();
        list.to_owned()
    };
    let ongoing = listed(&get("/incidents?status=open").await.text);
    assert!(ongoing.contains("Stuck service"));
    assert!(!ongoing.contains("Flaky service"));
    let resolved = get("/incidents?status=resolved").await;
    assert!(listed(&resolved.text).contains("Flaky service"));
    assert!(!listed(&resolved.text).contains("Stuck service"));
    assert!(
        resolved
            .text
            .contains("/incidents?status=resolved&#38;page=2")
    );
    let second = get("/incidents?status=resolved&page=2").await;
    second.ok();
    assert!(listed(&second.text).contains("Flaky service"));
    assert!(second.text.contains(r#"href="/incidents?status=resolved""#));
    // Anything else in the address shows everything.
    get("/incidents?status=nonsense").await.ok();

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
        ("/incidents?status=open", "Calm waters"),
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
    // Another name than the monitor form's own buttons have.
    assert!(page.text.contains("data-starter=\"#f-body\""));
    assert!(!page.text.contains("data-fill"));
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
            "in 1 hour</time>",
            "Upcoming",
            "Tomorrow",
            "in 1 day</time>, for 1 hour",
            "Next week",
            r#"id="past-heading""#,
            "Past 1",
            ", after 2 hours",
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
    // For an hour that comes twice, quickfill.js offers the other one.
    for field in ["f-starts_at", "f-ends_at"] {
        assert!(form.text.contains(&format!(r#"id="{field}""#)));
        let button = format!(r##"data-twin="#{field}" hidden></button>"##);
        assert!(form.text.contains(&button), "{button}");
    }
}

#[tokio::test]
async fn maintenance_that_is_over_is_refused_unless_it_was_already() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let api = app.http_monitor(account, "API", "https://a.example/").await;
    let form = app.get("/maintenance/new").cookie(&owner).send().await;
    // Without a script the fields are in UTC, and say so.
    for part in ["Starts (UTC)", "Ends (UTC)", r#"name="starts_at" type="d"#] {
        assert!(form.text.contains(part), "{part}");
    }
    let send = async |path: &str, title: &str, times: [&str; 2]| {
        let monitor = api.get().to_string();
        app.post(path)
            .cookie(&owner)
            .form(&[
                ("title", title),
                ("starts_at", times[0]),
                ("ends_at", times[1]),
                ("monitor", &monitor),
            ])
            .send()
            .await
    };
    let long = "x".repeat(201);
    let year_out = ["2025-01-01T02:00", "2025-01-01T03:00"];
    let refused = send("/maintenance", &long, year_out).await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    in_order(
        &refused.text,
        &["Shorten the title.", "This has already ended."],
    );

    // One that is over can still be renamed, but not moved to another past.
    let times = ["2026-01-01T00:00", "2026-01-01T01:00"];
    let saved = send("/maintenance", "Upgrade", times).await;
    assert_eq!(saved.redirect(), Some("/maintenance"), "{}", saved.text);
    app.clock.set(Timestamp::from_unix_millis(
        app.now().as_unix_millis() + 2 * HOUR,
    ));
    let past = MaintenanceFilter::Past(app.now());
    let windows = app
        .store
        .maintenance_windows(account, past, Page::first(1))
        .await
        .unwrap();
    let edit = &format!("/maintenance/{}", windows[0].id);
    let renamed = send(edit, "Upgraded", times).await;
    assert_eq!(renamed.redirect(), Some("/maintenance"), "{}", renamed.text);
    let moved = send(edit, "Upgraded", [times[0], "2026-01-01T01:30"]).await;
    assert_eq!(moved.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(moved.text.contains("This has already ended."));
}

/// quickfill.js makes the address from the title until it is edited. The
/// form can be sent and shown again before that.
#[tokio::test]
async fn only_a_new_pages_address_follows_its_title() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    app.http_monitor(account, "API", "https://a.example/").await;
    app.page(account, "acme", true, None, &[]).await;
    let page = app.store.status_page_by_slug("acme").await.unwrap();
    let page = page.unwrap().id;
    let follows = r##"data-slug-from="#f-title""##;
    let new = app.get("/status-pages/new").cookie(&owner).send().await;
    assert!(new.text.contains(follows));
    let fields = |op: &'static str| {
        [
            ("title", "My page"),
            ("slug", "my-page"),
            ("section_name_1", ""),
            ("custom_hostname", "https://status.example.com"),
            ("op", op),
        ]
    };
    let send = async |path: &str, op| app.post(path).cookie(&owner).form(&fields(op)).send().await;
    let added = send("/status-pages", "add").await;
    added.ok();
    assert!(added.text.contains(r#"value="my-page""#) && added.text.contains(follows));
    let refused = send("/status-pages", "").await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(refused.text.contains("Enter only the domain"));
    assert!(refused.text.contains(follows));
    // One that was typed is known as such, also when it is what the title
    // makes.
    let typed = |on: &str| format!(r#"name="slug_typed" value="{on}" data-slug-typed"#);
    assert!(new.text.contains(&typed("")) && added.text.contains(&typed("")));
    let mut own = fields("add").to_vec();
    own.push(("slug_typed", "on"));
    let shown = app.post("/status-pages").cookie(&owner).form(&own);
    assert!(shown.send().await.ok().text.contains(&typed("on")));
    let script = include_str!("../../assets/js/quickfill.js");
    assert!(script.contains("!slugTyped()?.value && address.value === slug(title.value)"));

    // Links to a page that is there already must keep working.
    let path = format!("/status-pages/{page}");
    let edit = app.get(&format!("{path}/edit")).cookie(&owner);
    assert!(!edit.send().await.ok().text.contains("data-slug"));
    assert!(!send(&path, "add").await.ok().text.contains("data-slug"));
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
    // Tab stops once in each row, at its newest square.
    let squares = page.text.split(r#"<li class="q-"#).skip(1);
    let stops: Vec<bool> = squares
        .map(|square| square.split('>').next().unwrap().contains("tabindex=\"0\""))
        .collect();
    assert_eq!(stops.iter().filter(|stop| **stop).count(), 1);
    assert_eq!(stops.last(), Some(&true));
    // What public.js keeps current is named, and the banner's words are read
    // out when they change.
    for part in ["banner", "key", "section-1", "past"] {
        assert!(
            page.text.contains(&format!("data-part=\"{part}\"")),
            "{part}"
        );
    }
    assert!(page.text.contains(r#"<div role="status"><h2>"#));
    // Email updates can be turned on or off while the page is open: these
    // are what the script finds them and their places by.
    let script = include_str!("../../assets/js/public.js");
    assert!(script.contains("syncSubscribe(next);"));
    for (part, found_by) in [
        (r#"<div class="sp-tools">"#, r#"".sp-tools""#),
        (r#"<footer class="sp-foot">"#, r#"".sp-foot""#),
    ] {
        assert!(page.text.contains(part), "{part}");
        assert!(script.contains(found_by), "{found_by}");
    }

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
        "data-press",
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
    // Each group is named by its heading, and only the field is a tab stop.
    in_order(
        &found.text,
        &[
            r#"<li role="group" aria-labelledby="pg-monitors">"#,
            r#"id="pg-monitors" role="presentation">Monitors</div>"#,
        ],
    );
    for page in [&found.text, &home.text] {
        for option in page.split(r#"role="option""#).skip(1) {
            assert!(option.starts_with(r#" tabindex="-1""#));
        }
    }
    let none = search(owner, "zzz").await;
    assert!(none.text.contains("Nothing matches"));
}

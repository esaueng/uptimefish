//! The Incidents list's filters and an incident's page.

use std::time::Duration;

use axum::http::StatusCode;
use uptimefish_core::{Failure, Incident, MonitorId, MonitorState, Status, Timestamp};

use crate::harness::{App, OWNER, Response, app};

const MINUTE: i64 = 60;
const HOUR: i64 = 60 * MINUTE;
const DAY: i64 = 24 * HOUR;

/// Stores an incident that began `ago` seconds ago, over after `lasted`
/// seconds or still ongoing. Returns its id.
async fn outage(
    app: &App,
    monitor: MonitorId,
    ago: i64,
    lasted: Option<i64>,
    cause: Failure,
) -> u64 {
    let at = |ago: i64| Timestamp::from_unix_millis(app.now().as_unix_millis() - ago * 1_000);
    let began = at(ago);
    let down = MonitorState {
        status: Status::Down,
        consecutive_failures: 3,
        since: Some(began),
        outage_since: Some(began),
        last_failure_at: Some(began),
    };
    let incident = Incident {
        monitor,
        started_at: began,
        resolved_at: None,
        cause,
    };
    let record = app
        .store
        .open_incident(&incident, &down, None)
        .await
        .unwrap()
        .0;
    if let Some(lasted) = lasted {
        let ended = at(ago - lasted);
        let up = MonitorState {
            status: Status::Up,
            consecutive_failures: 0,
            since: Some(ended),
            outage_since: None,
            last_failure_at: None,
        };
        app.store
            .resolve_incident(monitor, ended, &up, None)
            .await
            .unwrap()
            .0
            .unwrap();
    }
    record.id.get()
}

async fn get(app: &App, session: &str, path: &str) -> Response {
    let response = app.get(path).cookie(session).send().await;
    response.ok();
    response
}

/// The ids of the incidents a list shows, in its order.
fn listed(page: &Response) -> Vec<u64> {
    page.text
        .split("<a class=\"row-link\" id=\"incident-")
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap().parse().unwrap())
        .collect()
}

/// What the All, Ongoing and Resolved chips count.
fn counts(page: &Response) -> [u64; 3] {
    ["all", "open", "resolved"].map(|key| {
        let (_, rest) = page
            .text
            .split_once(&format!("id=\"count-{key}\">"))
            .unwrap_or_else(|| panic!("a count for {key}"));
        rest.split('<').next().unwrap().parse().unwrap()
    })
}

/// Three monitors with four incidents: `[old and ongoing, recent, a week
/// old, two months old]`, with the monitors in the order of their names.
struct Seeded {
    app: App,
    owner: String,
    monitors: [MonitorId; 3],
    ongoing: u64,
    recent: u64,
    week: u64,
    months: u64,
}

async fn seeded() -> Seeded {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    // Stored in another order than by name.
    let website = app
        .http_monitor(account, "website", "https://www.example/")
        .await;
    let api = app
        .http_monitor(account, "API", "https://api.example/")
        .await;
    let blog = app
        .http_monitor(account, "Blog", "https://blog.example/")
        .await;
    let status = |code| Failure::Status { code };
    let months = outage(&app, website, 60 * DAY, Some(2 * HOUR), status(503)).await;
    let ongoing = outage(&app, api, 20 * DAY, None, Failure::Timeout).await;
    let week = outage(&app, blog, 6 * DAY, Some(9 * MINUTE), status(503)).await;
    let recent = outage(&app, website, 3 * HOUR, Some(5 * MINUTE), Failure::Dns).await;
    Seeded {
        app,
        owner,
        monitors: [api, blog, website],
        ongoing,
        recent,
        week,
        months,
    }
}

/// Ongoing incidents come first however old they are, in a list of their
/// own, then resolved ones, newest first.
#[tokio::test]
async fn ongoing_incidents_come_first_however_old() {
    let s = seeded().await;
    let page = get(&s.app, &s.owner, "/incidents").await;
    assert_eq!(listed(&page), [s.ongoing, s.recent, s.week, s.months]);
    assert_eq!(counts(&page), [4, 1, 3]);
    let now = page
        .text
        .find("aria-labelledby=\"ongoing-heading\"")
        .unwrap();
    let over = page
        .text
        .find("aria-labelledby=\"resolved-heading\"")
        .unwrap();
    assert!(now < over);
    assert_eq!(page.text.matches("<section class=\"ongoing\"").count(), 1);
    // Each says so in words, and how long it has been or was.
    let (ongoing, resolved) = page.text[now..].split_at(over - now);
    assert!(ongoing.contains(">Ongoing</h2>"));
    assert!(ongoing.contains("Down for 20d"), "{ongoing}");
    assert!(resolved.contains(">Resolved</h2>"));
    assert!(resolved.contains("Lasted <b>5m</b>"));
    // A row leads to its incident, and has a link to the monitor as well.
    let [api, ..] = s.monitors;
    assert!(ongoing.contains(&format!("href=\"/incidents/{}\"", s.ongoing)));
    assert!(ongoing.contains(&format!(
        "href=\"/monitors/{api}\" aria-label=\"View monitor API\""
    )));
    // Nothing is filtered, so nothing says it is.
    assert!(!page.text.contains("class=\"active-filters\""));
}

#[tokio::test]
async fn the_list_is_filtered_by_its_address() {
    let s = seeded().await;
    let [api, blog, website] = s.monitors;
    let cases: Vec<(String, Vec<u64>, [u64; 3])> = vec![
        ("status=open".into(), vec![s.ongoing], [4, 1, 3]),
        (
            "status=resolved".into(),
            vec![s.recent, s.week, s.months],
            [4, 1, 3],
        ),
        // The search reads names, in any case, and causes.
        ("q=WEB".into(), vec![s.recent, s.months], [2, 0, 2]),
        ("q=503".into(), vec![s.week, s.months], [2, 0, 2]),
        ("q=timed".into(), vec![s.ongoing], [1, 1, 0]),
        (format!("monitor={blog}"), vec![s.week], [1, 0, 1]),
        // What still goes on belongs to every period, however old it is.
        ("since=24h".into(), vec![s.ongoing, s.recent], [2, 1, 1]),
        (
            "since=7d".into(),
            vec![s.ongoing, s.recent, s.week],
            [3, 1, 2],
        ),
        (
            "since=90d".into(),
            vec![s.ongoing, s.recent, s.week, s.months],
            [4, 1, 3],
        ),
        // All at once. The chips count what the other filters leave.
        (
            format!("status=resolved&q=503&monitor={website}&since=90d"),
            vec![s.months],
            [1, 0, 1],
        ),
        (format!("status=resolved&monitor={api}"), vec![], [1, 1, 0]),
    ];
    for (query, incidents, numbers) in cases {
        let page = get(&s.app, &s.owner, &format!("/incidents?{query}")).await;
        assert_eq!(listed(&page), incidents, "{query}");
        assert_eq!(counts(&page), numbers, "{query}");
    }
}

/// The controls show what is in force, and each part can be taken away.
#[tokio::test]
async fn the_controls_show_the_filters_in_force() {
    let s = seeded().await;
    let [api, blog, website] = s.monitors;
    let query = format!("status=resolved&q=503&monitor={website}&since=90d");
    let page = get(&s.app, &s.owner, &format!("/incidents?{query}")).await;
    for part in [
        "<input type=\"hidden\" name=\"status\" value=\"resolved\">".to_owned(),
        "name=\"q\" value=\"503\"".to_owned(),
        format!("<option value=\"{website}\" selected>website</option>"),
        "<option value=\"90d\" selected>Last 90 days</option>".to_owned(),
        "<strong>1</strong> of 4 incidents".to_owned(),
        // Without the search, the monitor and the period in turn.
        format!("href=\"/incidents?status=resolved&#38;monitor={website}&#38;since=90d\""),
        "href=\"/incidents?status=resolved&#38;q=503&#38;since=90d\"".to_owned(),
        format!("href=\"/incidents?status=resolved&#38;q=503&#38;monitor={website}\""),
        "<a class=\"link clear-filters\" id=\"clear-filters\" href=\"/incidents\">Clear all</a>"
            .to_owned(),
        // The chips keep the other filters.
        format!(
            "id=\"chip-open\" href=\"/incidents?status=open&#38;q=503&#38;monitor={website}&#38;since=90d\" aria-current=\"false\""
        ),
    ] {
        assert!(page.text.contains(&part), "{part} in {}", page.text);
    }
    assert!(page.text.contains("id=\"chip-resolved\""));
    assert_eq!(page.text.matches("aria-current=\"true\"").count(), 1);
    // The menu has the account's monitors by name, in any case.
    let place = |id: MonitorId| page.text.find(&format!("<option value=\"{id}\"")).unwrap();
    assert!(place(api) < place(blog) && place(blog) < place(website));
}

/// Without scripts the filters are a plain form and plain links.
#[tokio::test]
async fn the_filters_work_without_scripts() {
    let s = seeded().await;
    let page = get(&s.app, &s.owner, "/incidents").await;
    assert!(page.text.contains(
        "<form id=\"incident-filters\" class=\"toolbar-form\" method=\"get\" action=\"/incidents\""
    ));
    assert!(
        page.text.contains(
            "<noscript><button type=\"submit\" class=\"button\">Filter</button></noscript>"
        )
    );
    assert!(page.text.contains("data-page-search"));
    // Such a form sends the fields nobody filled in as well.
    let sent = get(
        &s.app,
        &s.owner,
        "/incidents?status=open&q=&monitor=&since=",
    )
    .await;
    assert_eq!(listed(&sent), [s.ongoing]);
    assert_eq!(sent.header("hx-push-url"), None);
    // With them, the address bar gets the short way to say the same.
    let swapped = s
        .app
        .get("/incidents?status=open&q=a%26b&monitor=&since=7d")
        .cookie(&s.owner)
        .header("hx-request", "true")
        .header("hx-trigger", "incident-filters")
        .send()
        .await;
    swapped.ok();
    assert_eq!(
        swapped.header("hx-push-url"),
        Some("/incidents?status=open&q=a%26b&since=7d")
    );
}

#[tokio::test]
async fn unknown_filters_are_ignored() {
    let s = seeded().await;
    for query in [
        "status=bogus",
        "since=5y",
        "monitor=abc",
        "monitor=999999",
        "page=two",
        "page=0",
        "q=%00",
        "sort=name&x",
    ] {
        let page = get(&s.app, &s.owner, &format!("/incidents?{query}")).await;
        assert_eq!(listed(&page).len(), 4, "{query}");
        assert!(!page.text.contains("class=\"active-filters\""), "{query}");
    }
    // Longer than storage takes: cut, not refused.
    let long = "x".repeat(5_000);
    let page = get(&s.app, &s.owner, &format!("/incidents?q={long}")).await;
    assert!(listed(&page).is_empty());
}

/// Neither the list, the menu of monitors nor any address shows another
/// account's incidents or that its monitors exist.
#[tokio::test]
async fn other_accounts_stay_out_of_the_list() {
    let s = seeded().await;
    let other = s.app.other_account("other@example.com").await;
    let foreign = s
        .app
        .http_monitor(other, "Foreign", "https://foreign.example/")
        .await;
    let incident = outage(&s.app, foreign, HOUR, None, Failure::Timeout).await;
    for path in [
        "/incidents".to_owned(),
        "/incidents?status=open".to_owned(),
        "/incidents/live".to_owned(),
        "/fragments/notifications".to_owned(),
        // Ignored, as one that does not exist is.
        format!("/incidents?monitor={foreign}"),
    ] {
        let page = get(&s.app, &s.owner, &path).await;
        assert!(!page.text.contains("Foreign"), "{path}");
        assert!(!listed(&page).contains(&incident), "{path}");
    }
    let page = get(&s.app, &s.owner, &format!("/incidents?monitor={foreign}")).await;
    assert_eq!(listed(&page).len(), 4);
    let search = get(&s.app, &s.owner, "/incidents?q=foreign").await;
    assert!(listed(&search).is_empty());
    assert_eq!(counts(&search), [0, 0, 0]);
    for path in [
        format!("/incidents/{incident}"),
        format!("/incidents/{incident}/live"),
    ] {
        let page = s.app.get(&path).cookie(&s.owner).send().await;
        assert_eq!(page.status, StatusCode::NOT_FOUND, "{path}");
    }
    let note = s
        .app
        .post(&format!("/incidents/{incident}/notes"))
        .cookie(&s.owner)
        .form(&[("body", "Not mine.")])
        .send()
        .await;
    assert_eq!(note.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn what_users_type_stays_text() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let name = "<img src=x onerror=alert(1)> \"A\"";
    let id = app.http_monitor(account, name, "https://a.example/").await;
    let incident = outage(&app, id, HOUR, None, Failure::Timeout).await;
    app.post(&format!("/incidents/{incident}/notes"))
        .cookie(&owner)
        .form(&[("body", "<script>alert(2)</script>")])
        .send()
        .await;
    for path in [
        "/incidents".to_owned(),
        format!("/incidents?monitor={id}"),
        "/incidents?q=%22%3E%3Cscript%3Ealert(3)%3C/script%3E".to_owned(),
        format!("/incidents/{incident}"),
        "/fragments/notifications".to_owned(),
    ] {
        let page = get(&app, &owner, &path).await;
        assert!(!page.text.contains("<img src=x"), "{path}");
        assert!(!page.text.contains("<script>alert"), "{path}");
        assert!(!page.text.contains("\"A\""), "{path}");
    }
    let page = get(&app, &owner, &format!("/incidents/{incident}")).await;
    assert!(page.text.contains("alert(2)"));
}

/// The pager keeps the filters, counts ongoing and resolved incidents as
/// one list, and answers a page past the end with the last one.
#[tokio::test]
async fn pages_keep_the_filters() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app.http_monitor(account, "A", "https://a.example/").await;
    let mut ids = Vec::new();
    for n in (1..=29).rev() {
        ids.push(outage(&app, id, n * HOUR, Some(MINUTE), Failure::Timeout).await);
    }
    ids.push(outage(&app, id, 30, None, Failure::Timeout).await);
    ids.reverse();
    let first = get(&app, &owner, "/incidents?q=timed").await;
    assert_eq!(listed(&first), ids[..25]);
    assert!(first.text.contains("1 to 25 of 30"));
    assert!(!first.text.contains("id=\"page-newer\""));
    assert!(
        first
            .text
            .contains("id=\"page-older\" href=\"/incidents?q=timed&#38;page=2\"")
    );
    let second = get(&app, &owner, "/incidents?q=timed&page=2").await;
    assert_eq!(listed(&second), ids[25..]);
    assert!(second.text.contains("26 to 30 of 30"));
    assert!(!second.text.contains("id=\"page-older\""));
    assert!(
        second
            .text
            .contains("id=\"page-newer\" href=\"/incidents?q=timed\"")
    );
    let past = get(&app, &owner, "/incidents?q=timed&page=4000000000").await;
    assert_eq!(listed(&past), ids[25..]);
    // A chip starts over at the first page.
    assert!(
        second
            .text
            .contains("id=\"chip-resolved\" href=\"/incidents?status=resolved&#38;q=timed\"")
    );
    // What fits on one page has no pager.
    let day = get(&app, &owner, "/incidents?since=24h").await;
    assert_eq!(listed(&day).len(), 25);
    assert!(!day.text.contains("class=\"pager\""));
}

/// An account without incidents, one with nothing ongoing, and filters that
/// leave nothing are three different things.
#[tokio::test]
async fn an_empty_list_says_why() {
    let app = app().await;
    let owner = app.setup().await;
    for path in ["/incidents", "/incidents?q=nothing&status=open"] {
        let page = get(&app, &owner, path).await;
        assert!(page.text.contains("Calm waters"), "{path}");
        // There is nothing to filter yet.
        assert!(!page.text.contains("id=\"incident-filters\""), "{path}");
        assert!(!page.text.contains("class=\"active-filters\""), "{path}");
    }
    let account = app.account_of(OWNER).await;
    let id = app.http_monitor(account, "A", "https://a.example/").await;
    outage(&app, id, HOUR, Some(MINUTE), Failure::Timeout).await;
    let open = get(&app, &owner, "/incidents?status=open").await;
    assert!(open.text.contains("<h2>Nothing is down</h2>"));
    let none = get(&app, &owner, "/incidents?q=nothing").await;
    assert!(none.text.contains("<h2>No incidents match</h2>"));
    assert!(none.text.contains("<strong>0</strong> of 1 incidents"));
    assert!(none.text.contains("name=\"q\" value=\"nothing\""));
    for page in [&open, &none] {
        assert!(!page.text.contains("Calm waters"));
        assert!(page.text.contains(
            "<a class=\"button\" id=\"show-all\" href=\"/incidents\">Show all incidents</a>"
        ));
    }
}

/// The list and an incident refresh themselves while something is ongoing,
/// and are left alone once it is over.
#[tokio::test]
async fn pages_refresh_only_while_something_is_ongoing() {
    let s = seeded().await;
    let page = get(&s.app, &s.owner, "/incidents?since=30d&page=1").await;
    let poll = "id=\"incident-results\" hx-get=\"/incidents/live?since=30d\" hx-trigger=\"every 60s, uf-refresh from:body\"";
    assert!(page.text.contains(poll), "{}", page.text);
    // The refresh answers with the same page.
    let live = get(&s.app, &s.owner, "/incidents/live?since=30d").await;
    assert_eq!(listed(&live), listed(&page));
    assert!(live.text.contains(poll));
    // Nothing ongoing is among these.
    let calm = get(&s.app, &s.owner, "/incidents?q=503").await;
    assert!(calm.text.contains("<div id=\"incident-results\">"));

    let ongoing = get(&s.app, &s.owner, &format!("/incidents/{}", s.ongoing)).await;
    let poll = format!(
        "id=\"incident-now\" hx-get=\"/incidents/{}/live\"",
        s.ongoing
    );
    assert!(ongoing.text.contains(&poll), "{}", ongoing.text);
    let live = get(&s.app, &s.owner, &format!("/incidents/{}/live", s.ongoing)).await;
    assert!(live.text.contains(&poll));
    let over = get(&s.app, &s.owner, &format!("/incidents/{}", s.recent)).await;
    assert!(over.text.contains("<div id=\"incident-now\">"));

    // Deleted meanwhile, with its monitor: the browser loads the page again.
    let account = s.app.account_of(OWNER).await;
    s.app
        .store
        .delete_monitor(account, s.monitors[0])
        .await
        .unwrap();
    let gone = s
        .app
        .get(&format!("/incidents/{}/live", s.ongoing))
        .cookie(&s.owner)
        .send()
        .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
    assert_eq!(gone.header("hx-refresh"), Some("true"));
}

/// A refresh and a filter never cross: whichever answered last would leave
/// its own list, or its counts, beside the other's controls. In the same
/// way a refresh never puts back the timeline from before an update.
#[tokio::test]
async fn a_refresh_and_a_filter_never_cross() {
    let s = seeded().await;
    // The opening tag that has `mark`.
    fn tag<'a>(page: &'a Response, mark: &str) -> &'a str {
        let at = page
            .text
            .find(mark)
            .unwrap_or_else(|| panic!("{mark} in {}", page.text));
        let start = page.text[..at].rfind('<').unwrap();
        let end = page.text[at..].find('>').unwrap();
        &page.text[start..at + end]
    }
    let page = get(&s.app, &s.owner, "/incidents?q=timed").await;
    // The chips and the form take this from around them.
    assert!(tag(&page, "id=\"incidents\"").contains("hx-sync=\"this:replace\""));
    for mark in ["id=\"incident-chips\"", "id=\"incident-filters\""] {
        assert!(!tag(&page, mark).contains("hx-sync"), "{mark}");
    }
    assert!(tag(&page, "id=\"incident-results\"").contains("hx-sync=\"closest #incidents:abort\""));
    assert!(
        tag(&page, "class=\"active-filters\"").contains("hx-sync=\"closest #incidents:replace\"")
    );

    let page = get(&s.app, &s.owner, &format!("/incidents/{}", s.ongoing)).await;
    assert!(tag(&page, "id=\"incident-now\"").contains("hx-sync=\"this:abort\""));
    // Nor is an update posted twice by pressing twice.
    assert!(tag(&page, "/notes\"").contains("hx-sync=\"#incident-now:drop\""));
}

/// What a refresh replaces gets its focus back by its id, so every link and
/// button in there has one, and no page has an id twice.
#[tokio::test]
async fn whatever_a_refresh_replaces_keeps_the_focus() {
    let s = seeded().await;
    let [_, _, website] = s.monitors;
    let again = outage(&s.app, website, HOUR, None, Failure::Timeout).await;
    let incident = format!("/incidents/{again}");
    for (path, part) in [
        ("/incidents", "<div id=\"incident-results\""),
        (
            "/incidents?q=e&since=90d&status=resolved",
            "<div id=\"incident-results\"",
        ),
        (incident.as_str(), "<div id=\"incident-now\""),
    ] {
        let page = get(&s.app, &s.owner, path).await;
        let (_, rest) = page.text.split_once(part).unwrap();
        let (replaced, _) = rest.split_once("</main>").unwrap();
        let (replaced, _) = replaced
            .split_once("<div class=\"incident-grid")
            .unwrap_or((replaced, ""));
        // The facts beside the timeline are refreshed as well.
        let facts = page.text.split_once("id=\"facts\"");
        let replaced = format!(
            "{replaced}{}",
            facts.map_or("", |(_, facts)| { facts.split_once("</main>").unwrap().0 })
        );
        let mut controls = 0;
        for control in replaced.split('<').filter(|tag| {
            tag.starts_with("a ") || tag.starts_with("button ") || tag.starts_with("select ")
        }) {
            controls += 1;
            assert!(control.contains(" id=\""), "{control} on {path}");
        }
        assert!(controls > 1, "{path}");

        let mut ids: Vec<&str> = page
            .text
            .split(" id=\"")
            .skip(1)
            .map(|rest| rest.split('"').next().unwrap())
            .collect();
        ids.sort_unstable();
        let all = ids.len();
        ids.dedup();
        assert_eq!(ids.len(), all, "{path}");
    }
}

/// Refreshing is background traffic: a tab left open signs out at the idle
/// deadline all the same.
#[tokio::test]
async fn refreshing_never_keeps_an_idle_session_alive() {
    let s = seeded().await;
    let paths = [
        "/incidents/live".to_owned(),
        format!("/incidents/{}/live", s.ongoing),
    ];
    let day = Duration::from_secs(24 * 3600);
    for _ in 0..6 {
        s.app.clock.advance(day);
        for path in &paths {
            get(&s.app, &s.owner, path).await;
        }
    }
    s.app.clock.advance(day + Duration::from_secs(60));
    for path in &paths {
        let polled = s
            .app
            .get(path)
            .cookie(&s.owner)
            .header("hx-request", "true")
            .send()
            .await;
        assert_eq!(polled.status, StatusCode::UNAUTHORIZED, "{path}");
    }
}

/// Only an ongoing incident offers a check, and only where one can be made
/// by someone who may.
#[tokio::test]
async fn checks_are_offered_where_they_can_be_made() {
    let s = seeded().await;
    let account = s.app.account_of(OWNER).await;
    let [api, _, website] = s.monitors;
    let viewer = s.app.user(&s.owner, "viewer@example.com", "viewer").await;
    let check = |id: MonitorId| format!("action=\"/monitors/{id}/check\"");
    let incident = format!("/incidents/{}", s.ongoing);

    let list = get(&s.app, &s.owner, "/incidents").await;
    assert!(list.text.contains(&check(api)));
    assert!(!list.text.contains(&check(website)));
    let page = get(&s.app, &s.owner, &incident).await;
    assert!(page.text.contains(&check(api)));
    assert!(page.text.contains(&format!(
        "data-act=\"/monitors/{api}/check\" data-key=\"c\""
    )));
    assert!(page.text.contains("Post update"));

    // A viewer reads the same pages, without the controls.
    for path in ["/incidents", &incident] {
        let page = get(&s.app, &viewer, path).await;
        assert!(!page.text.contains("/check\""), "{path}");
        assert!(!page.text.contains("/notes\""), "{path}");
        assert!(page.text.contains(&format!("href=\"/monitors/{api}\"")));
    }
    let note = s
        .app
        .post(&format!("{incident}/notes"))
        .cookie(&viewer)
        .form(&[("body", "hi")])
        .send()
        .await;
    assert_eq!(note.status, StatusCode::FORBIDDEN);

    // A paused monitor is not checked, which is why its incident stays open.
    let why = "The monitor is paused";
    assert!(!get(&s.app, &s.owner, &incident).await.text.contains(why));
    s.app
        .store
        .set_monitors_paused(account, &[api], true, s.app.now())
        .await
        .unwrap();
    for path in ["/incidents", &incident] {
        let page = get(&s.app, &s.owner, path).await;
        assert!(!page.text.contains(&check(api)), "{path}");
    }
    assert!(get(&s.app, &viewer, &incident).await.text.contains(why));
}

/// The page leads with the state and the cause, and tells the story from
/// the newest moment back to how it began.
#[tokio::test]
async fn an_incident_tells_its_story() {
    let s = seeded().await;
    let path = format!("/incidents/{}", s.ongoing);
    let post = async |body: &str| {
        s.app.clock.advance(Duration::from_secs(60));
        s.app
            .post(&format!("{path}/notes"))
            .cookie(&s.owner)
            .form(&[("body", body)])
            .send()
            .await
    };
    let posted = post("Looking into it.").await;
    assert_eq!(posted.redirect(), Some(path.as_str()));
    // The next page says it was posted.
    let cookie = posted.header("set-cookie").unwrap();
    assert!(
        cookie.starts_with("uf_notice=good.Update%20posted."),
        "{cookie}"
    );
    post("Found it.").await;
    let page = get(&s.app, &s.owner, &path).await;
    assert!(page.text.contains("API is down</h1>"));
    assert!(
        page.text
            .contains("<span class=\"badge badge-down\">Ongoing</span>")
    );
    assert!(page.text.contains("Not yet"));
    let order = |page: &Response, parts: &[&str]| {
        let places: Vec<_> = parts
            .iter()
            .map(|part| {
                page.text
                    .find(part)
                    .unwrap_or_else(|| panic!("{part} in {}", page.text))
            })
            .collect();
        assert!(places.is_sorted(), "{parts:?} at {places:?}");
    };
    // While it is ongoing the form is above the story.
    order(
        &page,
        &[
            "id=\"update\"",
            "id=\"timeline\"",
            "Found it.",
            "Looking into it.",
            "Went down: Timed out",
        ],
    );

    let ended = s.app.now();
    let up = MonitorState {
        status: Status::Up,
        consecutive_failures: 0,
        since: Some(ended),
        outage_since: None,
        last_failure_at: None,
    };
    s.app
        .store
        .resolve_incident(s.monitors[0], ended, &up, None)
        .await
        .unwrap();
    post("What we learned.").await;
    let page = get(&s.app, &s.owner, &path).await;
    assert!(page.text.contains("API was down</h1>"));
    assert!(
        page.text
            .contains("<span class=\"badge badge-up\">Resolved</span>")
    );
    order(
        &page,
        &[
            "id=\"timeline\"",
            "What we learned.",
            "Recovered after 20d",
            "Found it.",
            "Went down: Timed out",
            "id=\"update\"",
        ],
    );

    // A blank one comes back with the reason.
    let blank = post("  ").await;
    assert_eq!(blank.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(blank.text.contains("Write an update first."));
}

#[tokio::test]
async fn an_incident_leads_to_the_monitors_others() {
    let s = seeded().await;
    let [api, _, website] = s.monitors;
    let page = get(&s.app, &s.owner, &format!("/incidents/{}", s.recent)).await;
    assert!(page.text.contains(&format!(
        "<a id=\"other-incidents\" href=\"/incidents?monitor={website}\">1 other incident of this monitor</a>"
    )));
    let only = get(&s.app, &s.owner, &format!("/incidents/{}", s.ongoing)).await;
    assert!(!only.text.contains("of this monitor</a>"));
    assert!(only.text.contains(&format!("href=\"/monitors/{api}\"")));
}

/// The bell has what is ongoing first, however many incidents came and went
/// since, then the newest resolved ones, eight in all.
#[tokio::test]
async fn the_bell_has_ongoing_incidents_first() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let bell = async || get(&app, &owner, "/fragments/notifications").await;
    assert!(bell().await.text.contains("Nothing has gone down yet."));

    let old = app.http_monitor(account, "Old", "https://o.example/").await;
    outage(&app, old, 30 * DAY, None, Failure::Timeout).await;
    let busy = app
        .http_monitor(account, "Busy", "https://b.example/")
        .await;
    for n in (1..=9).rev() {
        outage(&app, busy, n * HOUR, Some(9 * MINUTE), Failure::Dns).await;
    }
    let menu = bell().await;
    let first = menu.text.find("Old: Timed out").unwrap();
    assert!(first < menu.text.find("Busy: ").unwrap());
    assert_eq!(menu.text.matches("Busy: ").count(), 7);
    assert!(menu.text.contains("Down for 30d"));
    assert!(menu.text.contains(", lasted 9m"));
    assert!(menu.text.contains("aria-label=\"Ongoing\""));
    assert!(menu.text.contains("aria-label=\"Resolved\""));
    assert!(
        menu.text.contains(
            "class=\"indicator\"><span class=\"visually-hidden\">1 ongoing</span></span>"
        )
    );
    assert!(!menu.text.contains("See all"));

    // More than fit: the rest is a link away, and the count has them all.
    for n in 0..9 {
        let id = app
            .http_monitor(account, &format!("M{n}"), "https://m.example/")
            .await;
        outage(&app, id, MINUTE, None, Failure::Timeout).await;
    }
    let menu = bell().await;
    assert_eq!(menu.text.matches("Down for ").count(), 8);
    assert!(!menu.text.contains("Busy: "));
    assert!(
        menu.text
            .contains("href=\"/incidents?status=open\">See all 10 ongoing")
    );
    assert!(menu.text.contains("10 ongoing</span></span>"));
}

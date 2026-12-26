//! Maintenance windows and status pages: what their lists and forms offer.

use axum::http::StatusCode;
use uptimefish_core::{MonitorId, MonitorState, Status, Timestamp};
use uptimefish_storage::{AccountId, MaintenanceFilter, MaintenanceId, MaintenanceInput, Page};

use crate::harness::{App, BASE, OWNER, Response, app};

const MINUTE: i64 = 60_000;
const DAY: i64 = 86_400_000;
const JSON: (&str, &str) = ("accept", "application/json");

/// The notice a form leaves for the page it leads to: `good.Channel saved.`
#[track_caller]
fn notice(response: &Response) -> String {
    let cookie = response
        .headers
        .get_all("set-cookie")
        .iter()
        .find_map(|value| value.to_str().ok()?.strip_prefix("uf_notice="))
        .expect("a notice waits for the next page");
    let value = cookie.split(';').next().unwrap();
    url::form_urlencoded::parse(format!("v={value}").as_bytes())
        .next()
        .unwrap()
        .1
        .into_owned()
}

/// The row of a list that `name` titles.
#[track_caller]
fn row<'a>(html: &'a str, name: &str) -> &'a str {
    html.split("<li data-item=")
        .skip(1)
        .find(|row| {
            let title = row.split("class=\"title\"").nth(1).unwrap_or_default();
            let title = title.split_once('>').unwrap_or_default().1;
            title.split('<').next() == Some(name)
        })
        .unwrap_or_else(|| panic!("no row for {name}"))
        .split("</li>")
        .next()
        .unwrap()
}

fn later(app: &App, ms: i64) -> Timestamp {
    Timestamp::from_unix_millis(app.now().as_unix_millis() + ms)
}

async fn window(
    app: &App,
    account: AccountId,
    title: &str,
    from: i64,
    to: i64,
    monitors: &[MonitorId],
) -> MaintenanceId {
    app.store
        .create_maintenance(
            account,
            &MaintenanceInput {
                title: title.into(),
                description: String::new(),
                starts_at: later(app, from),
                ends_at: later(app, to),
                monitors: monitors.to_vec(),
            },
            app.now(),
        )
        .await
        .unwrap()
        .id
}

async fn set_status(app: &App, id: MonitorId, status: Status) {
    app.store
        .save_state(
            id,
            &MonitorState {
                status,
                consecutive_failures: u32::from(status == Status::Down),
                since: Some(app.now()),
                outage_since: None,
                last_failure_at: None,
            },
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn status_pages_say_that_they_are_saved_and_deleted() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;

    let draft = app
        .post("/status-pages")
        .cookie(&owner)
        .form(&[("title", "Shop"), ("slug", "shop")])
        .send()
        .await;
    assert_eq!(draft.redirect(), Some("/status-pages"), "{}", draft.text);
    assert!(notice(&draft).starts_with("good.Status page saved. Nobody can see it"));
    let id = app.store.status_pages(account).await.unwrap()[0].id.get();
    let live = app
        .post(&format!("/status-pages/{id}"))
        .cookie(&owner)
        .form(&[("title", "Shop"), ("slug", "shop"), ("published", "on")])
        .send()
        .await;
    assert!(notice(&live).starts_with("good.Status page saved. Everyone can see it."));
    let gone = app
        .post(&format!("/status-pages/{id}/delete"))
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(notice(&gone), "good.Status page deleted.");
}

#[tokio::test]
async fn a_search_field_appears_over_long_plans_only() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let monitor = app.http_monitor(account, "API", "https://a.example/").await;
    let pages = ["/status-pages", "/maintenance"];
    for n in 1..=7 {
        app.page(account, &format!("page-{n}"), true, None, &[])
            .await;
        window(&app, account, &format!("Window {n}"), -DAY, -n, &[monitor]).await;
        if n == 1 {
            for path in pages {
                let list = app.get(path).cookie(&owner).send().await;
                assert!(!list.ok().text.contains("data-list-filter"), "{path}");
            }
        }
    }
    for path in pages {
        let list = app.get(path).cookie(&owner).send().await;
        let html = &list.ok().text;
        let field = html
            .split("data-list-filter=\"#")
            .nth(1)
            .unwrap_or_else(|| panic!("{path} has no search field"));
        let id = field.split('"').next().unwrap();
        assert!(
            field
                .split('>')
                .next()
                .unwrap()
                .contains("data-page-search")
        );
        assert!(html.contains(&format!("id=\"{id}\"")), "{path}: #{id}");
        assert!(html.contains(&format!(
            "data-list-empty=\"#{id}\" hidden>Nothing matches."
        )));
        assert_eq!(html.matches("data-item=").count(), 7, "{path}");
    }
}

#[tokio::test]
async fn status_pages_show_their_state_and_address() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.test", "viewer").await;
    let account = app.account_of(OWNER).await;
    let up = app.http_monitor(account, "Up", "https://a.example/").await;
    let down = app
        .http_monitor(account, "Down", "https://b.example/")
        .await;
    set_status(&app, up, Status::Up).await;
    set_status(&app, down, Status::Down).await;
    app.page(account, "good", true, None, &[(up, None)]).await;
    app.page(
        account,
        "bad",
        true,
        Some("status.acme.example"),
        &[(up, None), (down, None)],
    )
    .await;
    app.page(account, "secret", false, None, &[(down, None)])
        .await;

    let list = app.get("/status-pages").cookie(&owner).send().await;
    let html = &list.ok().text;
    let good = row(html, "good status");
    assert!(good.contains("Its monitor is up") && good.contains(">Published<"));
    // The whole address is there to be copied, by hand too.
    assert!(good.contains(&format!(">{BASE}/status/good</code>")));
    assert!(good.contains("data-copy=\"#page-url-"));
    let bad = row(html, "bad status");
    assert!(bad.contains("1 of 2 monitors down"));
    // The page's own address is what others should open.
    assert!(bad.contains("://status.acme.example/</a></code>"));
    assert!(bad.contains("href=\"/status/bad\""));
    // Nobody can open a draft, so there is nothing to view or copy.
    let draft = row(html, "secret status");
    assert!(draft.contains(">Draft<") && draft.contains("/edit\""));
    assert!(!draft.contains("data-copy") && !draft.contains("href=\"/status/secret\""));

    // Not all well while one was never checked, as the page itself says.
    let new = app.http_monitor(account, "New", "https://c.example/").await;
    app.page(account, "young", true, None, &[(up, None), (new, None)])
        .await;
    let list = app.get("/status-pages").cookie(&owner).send().await;
    let young = row(&list.text, "young status");
    assert!(young.contains("1 of 2 monitors not checked yet") && !young.contains("dot-up"));

    // A window over the one that is down counts first as planned work.
    window(&app, account, "Work", -MINUTE, DAY, &[down]).await;
    let list = app.get("/status-pages").cookie(&owner).send().await;
    assert!(row(&list.text, "bad status").contains("1 of 2 monitors in maintenance"));

    let seen = app.get("/status-pages").cookie(&viewer).send().await;
    assert!(seen.text.contains(&format!("{BASE}/status/good")));
    assert!(!seen.text.contains("/edit\"") && !seen.text.contains("/delete\""));
}

#[tokio::test]
async fn maintenance_reads_in_words() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.test", "viewer").await;
    let account = app.account_of(OWNER).await;
    let mut ids = Vec::new();
    for name in ["Echo", "Alpha", "Bravo", "Charlie & <Co>", "Delta"] {
        ids.push(app.http_monitor(account, name, "https://a.example/").await);
    }
    let hour = 60 * MINUTE;
    window(&app, account, "Tomorrow", DAY, DAY + 2 * hour, &ids[..1]).await;
    window(&app, account, "Soon", hour, 2 * hour, &ids[..1]).await;
    let running = window(&app, account, "Running", -hour, 40 * MINUTE, &ids).await;
    let past = window(&app, account, "Past", -DAY, -DAY + 30 * MINUTE, &ids[..1]).await;

    let list = app.get("/maintenance").cookie(&owner).send().await;
    let html = &list.ok().text;
    let at = |title: &str| html.find(&format!("class=\"title\">{title}<")).unwrap();
    assert!(at("Running") < at("Soon") && at("Soon") < at("Tomorrow"));
    assert!(at("Tomorrow") < at("Past"));

    let now = row(html, "Running");
    assert!(now.contains("Ends <time") && now.contains(">in 40 minutes</time>"));
    assert!(
        now.contains(" data-until=\""),
        "exact times, which scripts localize"
    );
    assert!(now.contains(&format!("data-act=\"/maintenance/{}/end\"", running.get())));
    // By name, linked, the rest folded away; and never as markup.
    assert!(now.contains(&format!("href=\"/monitors/{}\">Alpha</a>", ids[1].get())));
    assert!(now.contains(">2 more<span") && now.contains(">Echo</a>"));
    assert!(!html.contains("<Co>"));
    let next = row(html, "Tomorrow");
    assert!(
        next.contains("Starts <time")
            && next.contains(">in 1 day</time>, for 2 hours")
            && !next.contains("End now")
    );
    let done = row(html, "Past");
    assert!(done.contains(", after 30 minutes") && done.contains("Repeat<"));
    // The focus finds its way by these ids after a refresh: from End now to
    // Repeat when a window ends.
    assert!(now.contains(&format!("id=\"act-{}\" data-act", running.get())));
    assert!(done.contains(&format!("id=\"act-{}\" href", past.get())));
    let mut ids: Vec<&str> = html
        .split(" id=\"")
        .skip(1)
        .map(|rest| rest.split('"').next().unwrap())
        .collect();
    ids.sort_unstable();
    let all = ids.len();
    ids.dedup();
    assert_eq!(ids.len(), all, "an id is there twice");
    assert!(done.contains(&format!("href=\"/maintenance/new?copy={}\"", past.get())));
    assert!(!html.contains("Times are in UTC"));

    let seen = app.get("/maintenance").cookie(&viewer).send().await;
    for control in ["data-act", "copy=", "/edit\"", "/delete\""] {
        assert!(!seen.ok().text.contains(control), "{control}");
    }

    // Ending it from the list answers with a notice.
    let ended = app
        .post(&format!("/maintenance/{}/end", running.get()))
        .cookie(&owner)
        .header(JSON.0, JSON.1)
        .send()
        .await;
    let answer: serde_json::Value = serde_json::from_str(&ended.ok().text).unwrap();
    assert_eq!(
        answer["message"],
        "Running has ended: its monitors count and alert again."
    );
    let again = app
        .post(&format!("/maintenance/{}/end", running.get()))
        .cookie(&owner)
        .header(JSON.0, JSON.1)
        .send()
        .await;
    assert_eq!(again.status, StatusCode::UNPROCESSABLE_ENTITY);
    let answer: serde_json::Value = serde_json::from_str(&again.text).unwrap();
    assert_eq!(answer["kind"], "bad");
}

/// The ids ticked on a maintenance form.
fn ticked(html: &str) -> Vec<u64> {
    html.split("name=\"monitor\" value=\"")
        .skip(1)
        .filter_map(|rest| {
            let (id, rest) = rest.split_once('"')?;
            rest.starts_with(" checked").then(|| id.parse().unwrap())
        })
        .collect()
}

/// The value of a maintenance form's field.
fn value<'a>(html: &'a str, name: &str) -> &'a str {
    let field = html.split(&format!("name=\"{name}\"")).nth(1).unwrap();
    let field = field.split("value=\"").nth(1).unwrap();
    field.split('"').next().unwrap()
}

#[tokio::test]
async fn a_window_starts_from_a_monitor_or_an_old_one() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.test", "viewer").await;
    let account = app.account_of(OWNER).await;
    let one = app.http_monitor(account, "One", "https://a.example/").await;
    let two = app.http_monitor(account, "Two", "https://b.example/").await;
    let other = app.other_account("someone@other.example").await;
    let foreign = app
        .http_monitor(other, "Theirs", "https://c.example/")
        .await;
    let get = |path: String| app.get(&path).cookie(&owner).send();

    let plain = get("/maintenance/new".into()).await;
    assert!(ticked(&plain.ok().text).is_empty());
    let form = get(format!(
        "/maintenance/new?monitor={}&monitor={}",
        two.get(),
        foreign.get()
    ))
    .await;
    let html = &form.ok().text;
    assert_eq!(ticked(html), [two.get()]);
    assert!(!html.contains("Theirs"));
    // The clock of these tests starts on the hour.
    let local = |ms: i64| {
        let page = later(&app, ms);
        let minutes = page.as_unix_millis().rem_euclid(DAY) / MINUTE;
        format!("T{:02}:{:02}", minutes / 60, minutes % 60)
    };
    assert!(value(html, "starts_at").ends_with(&local(0)));
    assert!(value(html, "ends_at").ends_with(&local(60 * MINUTE)));
    // What does not name a monitor is as good as nothing.
    let junk = get("/maintenance/new?monitor=x&copy=".into()).await;
    assert!(ticked(&junk.ok().text).is_empty());

    let past = window(
        &app,
        account,
        "Backup <x>",
        -3 * DAY - 90 * MINUTE,
        -3 * DAY,
        &[one],
    )
    .await;
    let copy = get(format!("/maintenance/new?copy={}", past.get())).await;
    let html = &copy.ok().text;
    assert_eq!(ticked(html), [one.get()]);
    assert!(html.contains("action=\"/maintenance\"") && !html.contains("Backup <x>"));
    assert!(value(html, "title").starts_with("Backup "));
    assert!(value(html, "starts_at").ends_with(&local(-90 * MINUTE)));
    assert!(value(html, "ends_at").ends_with(&local(0)));
    assert!(value(html, "ends_at") > value(&plain.text, "starts_at"));

    let theirs = window(&app, other, "Hidden", -DAY, -MINUTE, &[foreign]).await;
    let hidden = get(format!("/maintenance/new?copy={}", theirs.get())).await;
    assert_eq!(hidden.status, StatusCode::NOT_FOUND);
    let refused = app
        .get(&format!("/maintenance/new?copy={}", past.get()))
        .cookie(&viewer)
        .send()
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn long_monitor_lists_can_be_searched_and_ticked_at_once() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let mut ids = Vec::new();
    for n in 1..=6 {
        let name = format!("Service {n}");
        ids.push(app.http_monitor(account, &name, "https://a.example/").await);
    }
    for path in ["/maintenance/new", "/status-pages/new"] {
        let form = app.get(path).cookie(&owner).send().await;
        // Few enough to see at a glance: all or none, but no search.
        assert!(!form.ok().text.contains("data-list-filter="), "{path}");
        assert!(form.text.contains(">Select all</button>"), "{path}");
        assert_eq!(form.text.matches("data-item=").count(), 6, "{path}");
    }
    ids.push(
        app.http_monitor(account, "Shop", "https://a.example/")
            .await,
    );
    for path in ["/maintenance/new", "/status-pages/new"] {
        let form = app.get(path).cookie(&owner).send().await;
        for part in [
            "data-chooser",
            "data-list-filter=",
            "data-choose=\"shown\"",
            "data-choose=\"none\"",
            ">Select all shown</button>",
            "data-chosen aria-live=\"polite\"",
        ] {
            assert!(form.ok().text.contains(part), "{path}: {part}");
        }
        // The search field is no part of what is sent.
        let field = form.text.split("data-list-filter=").next().unwrap();
        let field = field.rsplit("<input").next().unwrap();
        assert!(!field.contains("name="), "{path}");
    }

    // What is chosen comes first when the form is opened again.
    let id = window(&app, account, "Work", DAY, DAY + MINUTE, &ids[6..]).await;
    let form = app
        .get(&format!("/maintenance/{}/edit", id.get()))
        .cookie(&owner)
        .send()
        .await;
    let first = form.ok().text.split("data-item=\"").nth(1).unwrap();
    assert!(first.starts_with("Shop\"") && first.contains(" checked"));
    assert_eq!(ticked(&form.text), [ids[6].get()]);
    // Lengths need a script; the field takes any time without one.
    assert!(
        form.text
            .contains("<button type=\"button\" class=\"chip\" data-minutes=\"30\"")
    );

    let saved = app
        .post(&format!("/maintenance/{}", id.get()))
        .cookie(&owner)
        .form(&[
            ("title", "Work"),
            ("starts_at", "2030-01-01T10:00"),
            ("ends_at", "2030-01-01T11:00"),
            ("monitor", &ids[0].get().to_string()),
            ("monitor", &ids[6].get().to_string()),
        ])
        .send()
        .await;
    assert_eq!(notice(&saved), "good.Maintenance saved.");
    let windows = app
        .store
        .maintenance_windows(account, MaintenanceFilter::All, Page::first(5))
        .await
        .unwrap();
    assert_eq!(windows[0].monitors, [ids[0], ids[6]]);
    let gone = app
        .post(&format!("/maintenance/{}/delete", id.get()))
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(notice(&gone), "good.Maintenance window deleted.");
}

#[tokio::test]
async fn names_in_plans_never_become_markup() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let bad = "\"><script>x</script>";
    let monitor = app.http_monitor(account, bad, "https://a.example/").await;
    window(&app, account, bad, -MINUTE, DAY, &[monitor]).await;
    for path in ["/maintenance", "/maintenance/new", "/status-pages/new"] {
        let page = app.get(path).cookie(&owner).send().await;
        assert!(!page.ok().text.contains("<script>x"), "{path}");
    }
}

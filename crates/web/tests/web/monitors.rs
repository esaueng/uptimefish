//! The monitor form, a monitor's page, deleting one and its ping URL.

use axum::http::StatusCode;
use uptimefish_core::{Check, HeartbeatCheck, KeywordMatch, TcpCheck, Timestamp};
use uptimefish_storage::MaintenanceInput;

use crate::harness::{App, OWNER, START, app};

const KINDS: [&str; 7] = ["http", "keyword", "heartbeat", "tcp", "tls", "dns", "json"];

async fn get(app: &App, cookie: &str, path: &str) -> String {
    let page = app.get(path).cookie(cookie).send().await;
    page.ok();
    page.text
}

/// Every kind of check is a radio button in words of its own, one of them
/// picked, and the group asks for the picked kind's fields.
#[tokio::test]
async fn every_kind_of_check_can_be_picked() {
    let app = app().await;
    let owner = app.setup().await;
    let new = get(&app, &owner, "/monitors/new").await;
    let group = new.split_once("id=\"f-type\"").unwrap().1;
    let (tag, rest) = group.split_once('>').unwrap();
    for attribute in [
        "hx-get=\"/monitors/check-fields\"",
        "hx-include=\"#f-type input:checked\"",
        "hx-target=\"#check-fields\"",
        "hx-trigger=\"change\"",
    ] {
        assert!(tag.contains(attribute), "{attribute}: {tag}");
    }
    let group = rest.split_once("</fieldset>").unwrap().0;
    assert_eq!(group.matches("type=\"radio\" name=\"type\"").count(), 7);
    assert_eq!(group.matches(" checked>").count(), 1);
    for kind in KINDS {
        assert!(group.contains(&format!("value=\"{kind}\"")), "{kind}");
        let page = get(&app, &owner, &format!("/monitors/new?type={kind}")).await;
        let picked = format!("name=\"type\" value=\"{kind}\" checked>");
        assert_eq!(page.matches(&picked).count(), 1, "{kind}");
    }
}

/// A picked kind's fields come with the parts of the form further down that
/// depend on it, each named where it goes.
#[tokio::test]
async fn a_picked_kind_brings_its_schedule_and_options() {
    let app = app().await;
    let owner = app.setup().await;
    let new = get(&app, &owner, "/monitors/new").await;
    for kind in KINDS {
        let fields = get(&app, &owner, &format!("/monitors/check-fields?type={kind}")).await;
        for id in ["h-name", "schedule-fields", "advanced-fields"] {
            assert_eq!(new.matches(&format!("id=\"{id}\"")).count(), 1, "{id}");
            let part = format!("id=\"{id}\" hx-swap-oob=\"true\"");
            let class = format!("<p class=\"hint\" {part}");
            assert!(
                fields.contains(&format!("<div {part}")) || fields.contains(&class),
                "{kind} {id}"
            );
        }
        assert!(fields.contains("name=\"interval\""), "{kind}");
        assert!(fields.contains("name=\"failure_threshold\""), "{kind}");
        let job = kind == "heartbeat";
        assert_eq!(fields.contains("name=\"grace\""), job, "{kind}");
        assert_eq!(fields.contains("name=\"timeout\""), !job, "{kind}");
        // Only a job has no address to be named after.
        assert_eq!(fields.contains("blank to use the address"), !job, "{kind}");
    }
}

/// The usual intervals are buttons that say which is chosen; the number
/// they fill in is the field that is sent.
#[tokio::test]
async fn the_usual_intervals_are_one_click() {
    let app = app().await;
    let owner = app.setup().await;
    let button = |field: &str, seconds: u32, on: bool| {
        format!("data-fill=\"f-{field}\" value=\"{seconds}\" aria-pressed=\"{on}\"")
    };
    let http = get(&app, &owner, "/monitors/new").await;
    for seconds in [30, 60, 300, 900, 3600] {
        let button = button("interval", seconds, seconds == 60);
        assert!(http.contains(&button), "{button}");
    }
    // A job is more likely to run each day than each minute.
    let job = get(&app, &owner, "/monitors/new?type=heartbeat").await;
    assert!(job.contains(&button("interval", 86_400, true)));
    assert!(job.contains(&button("grace", 3600, true)));
}

/// Options most people leave alone are folded away, unless one is set or
/// wrong.
#[tokio::test]
async fn advanced_options_show_when_they_matter() {
    let app = app().await;
    let owner = app.setup().await;
    let open = |page: &str| {
        let details = page.split_once("<details class=\"group more\"").unwrap().1;
        details.split_once('>').unwrap().0.contains("open")
    };
    for kind in KINDS.into_iter().filter(|kind| *kind != "heartbeat") {
        let page = get(&app, &owner, &format!("/monitors/new?type={kind}")).await;
        assert!(!open(&page), "{kind}");
    }
    for (timeout, headers) in [("0", ""), ("20", ""), ("10", "no colon")] {
        // Refused for its interval or for the option itself.
        let refused = app
            .post("/monitors")
            .cookie(&owner)
            .form(&[
                ("type", "http"),
                ("url", "example.com"),
                ("interval", "5"),
                ("timeout", timeout),
                ("failure_threshold", "1"),
                ("method", "GET"),
                ("accepted_status", "200-299"),
                ("follow_redirects", "on"),
                ("headers", headers),
            ])
            .send()
            .await;
        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(open(&refused.text), "{timeout} {headers}");
        assert!(refused.text.contains("id=\"e-interval\""));
    }
}

/// The kind of an existing monitor is one line, with the others a click
/// away and the way back in the breadcrumb.
#[tokio::test]
async fn editing_shows_the_kind_compactly() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .monitor(
            account,
            "Database",
            Check::Tcp(TcpCheck {
                host: "db.example.com".into(),
                port: 5432,
            }),
        )
        .await;
    let edit = get(&app, &owner, &format!("/monitors/{id}/edit")).await;
    let kind = edit.split_once("<details class=\"kind-now\">").unwrap().1;
    let line = kind.split_once("</summary>").unwrap().0;
    assert!(line.contains("<b>Is a port open?</b>"), "{line}");
    assert!(edit.contains("name=\"type\" value=\"tcp\" checked>"));
    assert!(edit.contains(&format!("<a href=\"/monitors/{id}\">Database</a>")));
    assert!(!edit.contains("name=\"channel-"));
}

/// The head says how it is with a drawing as well as in words, and an HTTP
/// target opens in a tab of its own.
#[tokio::test]
async fn the_head_shows_the_state_and_the_target() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let site = app
        .http_monitor(account, "Site", "https://example.com/health")
        .await;
    let head = |page: &str| {
        let head = page.split_once("id=\"monitor-head\"").unwrap().1;
        head.split_once("</div>\n  </div>").unwrap().0.to_owned()
    };
    let bones = "M50 24Q58 40 48 58";
    let waiting = get(&app, &owner, &format!("/monitors/{site}")).await;
    assert!(head(&waiting).contains(">Pending<"));
    // No figures yet, so none are shown; the refresh still finds them.
    assert!(waiting.contains("id=\"monitor-figures\" aria-label=\"Figures\" hidden"));

    app.results(site, 3, false).await;
    app.incident(site).await;
    let down = get(&app, &owner, &format!("/monitors/{site}")).await;
    let shown = head(&down);
    assert!(shown.contains(">Down<") && shown.contains(bones), "{shown}");
    assert!(shown.contains(
        "href=\"https://example.com/health\" target=\"_blank\" rel=\"noopener noreferrer\""
    ));
    assert!(shown.contains("data-copy=\"https://example.com/health\""));
    assert!(down.contains("<span class=\"figure-note\">3 of 3 failed</span>"));
    assert!(!down.contains("aria-label=\"Figures\" hidden"));

    // Nothing a browser could open.
    let port = Check::Tcp(TcpCheck {
        host: "db.example.com".into(),
        port: 5432,
    });
    let port = app.monitor(account, "Database", port).await;
    let page = get(&app, &owner, &format!("/monitors/{port}")).await;
    assert!(!head(&page).contains("target=\"_blank\""));
    assert!(head(&page).contains(">db.example.com:5432</span>"));
}

/// Each range is a link of its own, with the figures chart.js needs to
/// change to it in place. A job has no response times.
#[tokio::test]
async fn chart_ranges_work_as_links_and_in_place() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Site", "https://example.com/")
        .await;
    let page = get(&app, &owner, &format!("/monitors/{id}?range=7d")).await;
    for range in ["24h", "7d", "30d", "90d"] {
        let query = if range == "24h" {
            String::new() // What the page shows anyway.
        } else {
            format!("?range={range}")
        };
        let link = format!(
            "<a id=\"range-{range}\" href=\"/monitors/{id}{query}\" data-range=\"/monitors/{id}/series.json?range={range}\"{}>",
            if range == "7d" {
                " aria-current=\"true\""
            } else {
                ""
            }
        );
        assert!(page.contains(&link), "{link}");
    }
    let job = Check::Heartbeat(HeartbeatCheck {
        grace: std::time::Duration::from_secs(60),
    });
    let job = app.monitor(account, "Backup", job).await;
    let page = get(&app, &owner, &format!("/monitors/{job}")).await;
    assert!(!page.contains("data-series="));
}

/// The summary says what the check looks for, but never shows request
/// headers, which may hold secrets.
#[tokio::test]
async fn settings_say_what_the_check_looks_for() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let mut http =
        uptimefish_core::HttpCheck::get(url::Url::parse("https://example.com/").unwrap());
    http.headers = vec![("Authorization".into(), "Bearer hush".into())];
    let check = Check::Keyword {
        http,
        keyword: KeywordMatch {
            text: "<b>sold out</b>".into(),
            case_sensitive: false,
            present: false,
        },
    };
    let id = app.monitor(account, "Shop", check).await;
    let page = get(&app, &owner, &format!("/monitors/{id}")).await;
    let settings = page.split_once("id=\"settings-heading\"").unwrap().1;
    assert!(
        settings
            .contains("<dt>Must not say</dt><dd><code>&#60;b&#62;sold out&#60;/b&#62;</code></dd>")
    );
    assert!(!page.contains("Bearer hush"));
}

/// A new ping URL comes with a command to paste and buttons that copy both.
/// Replacing one asks first, since the job stops being heard.
#[tokio::test]
async fn a_new_ping_url_is_ready_to_copy() {
    let app = app().await;
    let owner = app.setup().await;
    let created = app
        .post("/monitors")
        .cookie(&owner)
        .form(&[
            ("name", "Backup"),
            ("type", "heartbeat"),
            ("interval", "86400"),
            ("grace", "3600"),
            ("failure_threshold", "1"),
        ])
        .send()
        .await;
    created.ok();
    let marker = "<code class=\"secret\" tabindex=\"0\">";
    let url = created.text.split_once(marker).unwrap().1;
    let url = url.split_once('<').unwrap().0;
    assert!(url.starts_with("https://uptime.example/ping/"), "{url}");
    let command = format!("curl -fsS -m 10 --retry 3 -o /dev/null {url}</code>");
    assert!(created.text.contains(&command));
    let card = created.text.split_once("id=\"ping-heading\"").unwrap().1;
    let card = card.split_once("</section>").unwrap().0;
    assert_eq!(card.matches(" data-copy ").count(), 2);

    let path = created.header("hx-push-url").unwrap().to_owned();
    let later = get(&app, &owner, &path).await;
    assert!(!later.contains(url));
    assert!(later.contains("hx-confirm=\"Issue a new ping URL?"));
}

/// Viewers see who is told and what is checked, with nothing to press that
/// would be refused.
#[tokio::test]
async fn viewers_read_a_monitor_without_its_controls() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let ops = app.channel(account, "Ops", true).await;
    let id = app
        .http_monitor(account, "Site", "https://example.com/")
        .await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let page = get(&app, &viewer, &format!("/monitors/{id}")).await;
    assert!(page.contains("Nobody is told when this goes down."));
    for control in ["/edit\"", "/delete\"", "/pause\"", "Save alerts"] {
        assert!(!page.contains(control), "{control}");
    }
    app.post(&format!("/monitors/{id}/channels"))
        .cookie(&owner)
        .form(&[("channel", &ops.to_string())])
        .send()
        .await;
    let page = get(&app, &viewer, &format!("/monitors/{id}")).await;
    assert!(page.contains("<li>Ops <span"));
}

/// Deleting asks first, offers pausing instead and is easy to back out of.
#[tokio::test]
async fn deleting_asks_and_offers_a_way_out() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Site", "https://example.com/")
        .await;
    let path = format!("/monitors/{id}/delete");
    let asks = get(&app, &owner, &path).await;
    assert!(asks.contains("cannot be undone"));
    assert!(asks.contains("pause it instead"));
    assert!(asks.contains(&format!("href=\"/monitors/{id}\">Cancel</a>")));
    app.post(&format!("/monitors/{id}/pause"))
        .cookie(&owner)
        .send()
        .await;
    assert!(!get(&app, &owner, &path).await.contains("pause it instead"));
}

/// During maintenance the page says since when, which is not when the
/// monitor last changed, and links viewers to what they may open.
#[tokio::test]
async fn maintenance_counts_from_its_start() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app.http_monitor(account, "Site", "https://example.com/");
    let id = id.await;
    app.incident(id).await; // Down for 10 minutes.
    let at = |minutes: i64| Timestamp::from_unix_millis(START + minutes * 60_000);
    let window = MaintenanceInput {
        title: "Upgrade".into(),
        description: String::new(),
        starts_at: at(-180),
        ends_at: at(60),
        monitors: vec![id],
    };
    let window = app.store.create_maintenance(account, &window, app.now());
    let window = window.await.unwrap().id;
    let path = format!("/monitors/{id}");
    let page = get(&app, &owner, &path).await;
    assert!(page.contains("since 2025-12-31 21:00"), "{page}");
    let edit = format!("href=\"/maintenance/{window}/edit\"");
    assert!(page.contains(&edit));
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let page = get(&app, &viewer, &path).await;
    assert!(!page.contains(&edit) && page.contains(" href=\"/maintenance\">Upgrade</a>"));
}

/// Editing a job that pings us does not promise it a new URL.
#[tokio::test]
async fn an_edited_heartbeat_keeps_its_ping_url() {
    const KEEPS: &str = "Your job keeps its ping URL";
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let fields = [
        ("type", "heartbeat"),
        ("name", "Backup"),
        ("interval", "300"),
        ("timeout", "10"),
        ("failure_threshold", "1"),
        ("grace", "60"),
    ];
    let made = app.post("/monitors").cookie(&owner).form(&fields);
    assert!(made.send().await.text.contains("Copy this URL now"));
    let id = app.store.monitors(account).await.unwrap()[0].monitor.id;
    let edit = get(&app, &owner, &format!("/monitors/{id}/edit")).await;
    assert!(edit.contains(KEEPS));
    // Also after a mistake, and on trying another kind and coming back.
    let refused = app.post(&format!("/monitors/{id}")).cookie(&owner);
    let refused = refused.form(&[("type", "heartbeat"), ("interval", "x")]);
    assert!(refused.send().await.text.contains(KEEPS));
    let fragment = "/monitors/check-fields?ping=1";
    assert!(edit.contains(&format!("hx-get=\"{fragment}\"")));
    let back = format!("{fragment}&type=heartbeat");
    assert!(get(&app, &owner, &back).await.contains(KEEPS));
    let new = get(&app, &owner, "/monitors/new?type=heartbeat").await;
    assert!(!new.contains(KEEPS));
}

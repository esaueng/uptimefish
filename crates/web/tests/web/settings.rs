//! Settings lists, status pages and maintenance windows.

use axum::http::StatusCode;
use uptimefish_core::{MonitorId, MonitorState, Status, Timestamp};
use uptimefish_storage::{
    AccountId, MaintenanceFilter, MaintenanceId, MaintenanceInput, NewApiToken, Page, TokenHash,
};

use crate::harness::{App, OWNER, Response, app, app_with};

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
async fn channels_say_how_many_monitors_use_them() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.test", "viewer").await;
    let account = app.account_of(OWNER).await;
    let ops = app.channel(account, "Ops", true).await;
    let old = app.channel(account, "Old pager", false).await;
    app.channel(account, "Spare", true).await;
    // Nothing to warn about, or to look at, before there are monitors.
    let empty = app.get("/channels").cookie(&owner).send().await;
    assert!(!empty.text.contains("No monitor uses it"));
    assert!(!empty.text.contains("class=\"list-note\""));

    let mut ids = Vec::new();
    for name in ["One", "Two", "Three", "Four"] {
        ids.push(app.http_monitor(account, name, "https://a.example/").await);
    }
    for id in &ids[..2] {
        app.store
            .set_monitor_channels(account, *id, &[ops, old])
            .await
            .unwrap();
    }
    // Only a channel that is off: nobody is told.
    app.store
        .set_monitor_channels(account, ids[2], &[old])
        .await
        .unwrap();
    // Another account's channels and links count for nothing here.
    let other = app.other_account("someone@other.example").await;
    let theirs = app.channel(other, "Theirs", true).await;
    let monitor = app.http_monitor(other, "M", "https://m.example/").await;
    app.store
        .set_monitor_channels(other, monitor, &[theirs])
        .await
        .unwrap();

    for session in [&owner, &viewer] {
        let list = app.get("/channels").cookie(session).send().await;
        list.ok();
        assert!(row(&list.text, "Ops").contains("2 monitors"));
        assert!(row(&list.text, "Old pager").contains("3 monitors"));
        assert!(row(&list.text, "Old pager").contains(">Disabled<"));
        let spare = row(&list.text, "Spare");
        assert!(spare.contains("No monitor uses it") && spare.contains("<svg"));
        assert!(!row(&list.text, "Ops").contains("No monitor uses it"));
        assert!(list.text.contains("2 monitors alert nobody."));
        assert!(
            list.text
                .contains(r#"<a href="/?alerts=none">Monitors without alerts</a>"#)
        );
        assert!(!list.text.contains("Theirs"));
    }
    // Viewers get no buttons.
    let seen = app.get("/channels").cookie(&viewer).send().await;
    for control in ["data-act", "Send test", "/channels/new", "/delete"] {
        assert!(!seen.text.contains(control), "{control}");
    }
}

#[tokio::test]
async fn a_channel_is_turned_off_and_on_from_the_list() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.test", "viewer").await;
    let account = app.account_of(OWNER).await;
    let ops = app.channel(account, "Ops <b>", true).await;
    let before = app.store.channel(account, ops).await.unwrap();
    let path = |what: &str| format!("/channels/{}/{what}", ops.get());

    let list = app.get("/channels").cookie(&owner).send().await;
    assert!(
        list.text
            .contains(&format!("data-act=\"{}\"", path("disable")))
    );
    assert!(!list.text.contains("Ops <b>"));

    // A button gets the notice, with the way back.
    let off = app
        .post(&path("disable"))
        .cookie(&owner)
        .header(JSON.0, JSON.1)
        .send()
        .await;
    let answer: serde_json::Value = serde_json::from_str(&off.ok().text).unwrap();
    assert_eq!(answer["message"], "Ops <b> is off: nothing is sent to it.");
    assert_eq!(answer["undo"]["post"], path("enable"));
    assert!(!off.text.contains("hook.example"));
    let stored = app.store.channel(account, ops).await.unwrap();
    assert!(!stored.enabled);
    assert_eq!(stored.config.expose(), before.config.expose());
    assert_eq!(stored.name, before.name);
    let list = app.get("/channels").cookie(&owner).send().await;
    assert!(
        list.text
            .contains(&format!("data-act=\"{}\"", path("enable")))
    );

    // Without a script asking for JSON it leads back to the list.
    let on = app.post(&path("enable")).cookie(&owner).send().await;
    assert_eq!(on.redirect(), Some("/channels"));
    assert_eq!(notice(&on), "good.Ops <b> is on again.");
    assert!(app.store.channel(account, ops).await.unwrap().enabled);

    // Not for viewers, other accounts or forged posts.
    let refused = app.post(&path("disable")).cookie(&viewer).send().await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    // The button reads its answer as JSON, a refusal too.
    let refused = app
        .post(&path("disable"))
        .cookie(&viewer)
        .header("accept", "application/json")
        .send()
        .await;
    assert_eq!(refused.status, StatusCode::FORBIDDEN);
    assert!(refused.text.starts_with("{\"kind\":\"bad\""));
    let forged = app
        .post(&path("disable"))
        .cookie(&owner)
        .plain()
        .send()
        .await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN);
    app.other_account("someone@other.example").await;
    let stranger = app.login("someone@other.example").await;
    let hidden = app
        .post(&path("disable"))
        .cookie(&stranger)
        .header(JSON.0, JSON.1)
        .send()
        .await;
    assert_eq!(hidden.status, StatusCode::NOT_FOUND);
    assert!(!hidden.text.contains("Ops"));
    assert!(app.store.channel(account, ops).await.unwrap().enabled);
}

#[tokio::test]
async fn saves_and_deletes_say_so() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let secret = "https://hook.example/very-secret";
    let form = [
        ("name", "Hook"),
        ("kind", "webhook"),
        ("enabled", "on"),
        ("url", secret),
    ];
    let added = app
        .post("/channels")
        .cookie(&owner)
        .form(&form)
        .send()
        .await;
    assert_eq!(added.redirect(), Some("/channels"), "{}", added.text);
    assert!(notice(&added).starts_with("good.Channel added."));
    let id = app.store.channels(account).await.unwrap()[0].id.get();
    let saved = app
        .post(&format!("/channels/{id}"))
        .cookie(&owner)
        .form(&form)
        .send()
        .await;
    assert_eq!(notice(&saved), "good.Channel saved.");
    let gone = app
        .post(&format!("/channels/{id}/delete"))
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(notice(&gone), "good.Channel deleted.");
    for response in [&added, &saved, &gone] {
        assert!(!format!("{:?}", response.headers).contains("secret"));
    }

    let user = [
        ("email", "sam@example.test"),
        ("password", "a long enough password"),
        ("role", "viewer"),
    ];
    let added = app.post("/users").cookie(&owner).form(&user).send().await;
    assert_eq!(notice(&added), "good.User added.");
    let id = app
        .store
        .user_by_email("sam@example.test")
        .await
        .unwrap()
        .unwrap()
        .id;
    let saved = app
        .post(&format!("/users/{}", id.get()))
        .cookie(&owner)
        .form(&[("email", "sam@example.test"), ("role", "admin")])
        .send()
        .await;
    assert_eq!(notice(&saved), "good.User saved.");
    let gone = app
        .post(&format!("/users/{}/delete", id.get()))
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(notice(&gone), "good.User removed.");

    let draft = app
        .post("/status-pages")
        .cookie(&owner)
        .form(&[("title", "Shop"), ("slug", "shop")])
        .send()
        .await;
    assert_eq!(draft.redirect(), Some("/status-pages"), "{}", draft.text);
    assert!(notice(&draft).starts_with("good.Status page saved as a draft."));
    let id = app.store.status_pages(account).await.unwrap()[0].id.get();
    let live = app
        .post(&format!("/status-pages/{id}"))
        .cookie(&owner)
        .form(&[("title", "Shop"), ("slug", "shop"), ("published", "on")])
        .send()
        .await;
    assert_eq!(notice(&live), "good.Status page saved.");
    let gone = app
        .post(&format!("/status-pages/{id}/delete"))
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(notice(&gone), "good.Status page deleted.");
}

#[tokio::test]
async fn a_search_field_appears_over_long_lists_only() {
    let app = app_with(|config| config.agents_enabled = true).await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let monitor = app.http_monitor(account, "API", "https://a.example/").await;
    let pages = [
        "/channels",
        "/users",
        "/tokens",
        "/settings/agents",
        "/status-pages",
        "/maintenance",
    ];
    let me = app.store.user_by_email(OWNER).await.unwrap().unwrap().id;
    for n in 1..=7 {
        app.channel(account, &format!("Channel {n}"), true).await;
        app.page(account, &format!("page-{n}"), true, None, &[])
            .await;
        window(&app, account, &format!("Window {n}"), -DAY, -n, &[monitor]).await;
        app.store
            .create_agent(account, &format!("Agent {n}"), app.now())
            .await
            .unwrap();
        app.store
            .create_api_token(
                account,
                &NewApiToken {
                    user: me,
                    name: format!("Token {n}"),
                    token_hash: TokenHash::of(&n.to_string()),
                    read_only: false,
                    expires_at: None,
                },
                app.now(),
            )
            .await
            .unwrap();
        if n < 7 {
            app.store
                .create_user(
                    account,
                    &uptimefish_storage::NewUser {
                        email: format!("user{n}@example.test"),
                        password_hash: uptimefish_storage::PasswordHash::new("$none").unwrap(),
                        role: uptimefish_storage::Role::Viewer,
                    },
                    app.now(),
                )
                .await
                .unwrap();
        }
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
async fn tokens_warn_before_and_after_they_expire() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let user = app.store.user_by_email(OWNER).await.unwrap().unwrap().id;
    for (name, expires) in [
        ("Forever", None),
        ("Next year", Some(300 * DAY)),
        ("This week", Some(5 * DAY)),
        ("Last month", Some(-30 * DAY)),
    ] {
        let token = app
            .store
            .create_api_token(
                account,
                &NewApiToken {
                    user,
                    name: name.into(),
                    token_hash: TokenHash::of(name),
                    read_only: name == "Forever",
                    expires_at: expires.map(|ms| later(&app, ms)),
                },
                app.now(),
            )
            .await
            .unwrap();
        if name == "Forever" {
            app.store
                .touch_api_token(token.id, later(&app, -3 * 60 * MINUTE))
                .await
                .unwrap();
        }
    }
    let list = app.get("/tokens").cookie(&owner).send().await;
    let html = &list.ok().text;
    let forever = row(html, "Forever");
    assert!(forever.contains("Never expires") && forever.contains("Read only"));
    assert!(forever.contains("data-relative>3 hours ago</time>"));
    assert!(forever.contains(" UTC\""), "the exact time is in the title");
    let created = forever.split("title=\"Created ").nth(1).unwrap();
    let created = created.split('"').next().unwrap();
    assert!(
        created.starts_with("20") && created.len() == 10,
        "{created}"
    );
    let year = row(html, "Next year");
    assert!(year.contains(&format!("Never used, created {created}<")));
    assert!(year.contains("data-relative=\"ahead\">in 300 days</time>"));
    assert!(year.contains("Never used") && !year.contains("<strong"));
    let week = row(html, "This week");
    assert!(week.contains("in 5 days</time>") && week.contains("class=\"t-warn\""));
    let month = row(html, "Last month");
    assert!(month.contains("</svg>Expired <time") && month.contains(">30 days ago</time>"));
}

#[tokio::test]
async fn a_new_token_can_be_copied_without_showing_in_a_notice() {
    let app = app_with(|config| config.agents_enabled = true).await;
    let owner = app.setup().await;
    let created = app
        .post("/tokens")
        .cookie(&owner)
        .form(&[("name", "CI")])
        .send()
        .await;
    let token = created.created_token();
    assert!(created.text.contains(&format!(
        "data-copy=\"{token}\" data-copied=\"Token copied.\""
    )));
    assert!(created.headers.get("set-cookie").is_none());

    let agent = app
        .post("/settings/agents")
        .cookie(&owner)
        .form(&[("name", "Office")])
        .send()
        .await;
    agent.ok();
    assert!(agent.text.contains("data-copied=\"Token copied.\""));
    let command = agent
        .text
        .split("data-copy=\"")
        .nth(2)
        .and_then(|rest| rest.split('"').next())
        .unwrap();
    assert!(command.contains("docker run") && !command.contains("uwa_"));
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
    assert!(good.contains("All up") && good.contains("1 monitor<"));
    assert!(good.contains("data-copy=\"/status/good\"") && good.contains(">Published<"));
    let bad = row(html, "bad status");
    assert!(bad.contains("1 down") && bad.contains("2 monitors"));
    // The page's own address is what others should open.
    let copied = bad.split("data-copy=\"").nth(1).unwrap();
    assert!(copied.contains("://status.acme.example/\""));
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
    assert!(young.contains("1 not checked yet") && !young.contains("All up"));

    // A window over the one that is down counts first as planned work.
    window(&app, account, "Work", -MINUTE, DAY, &[down]).await;
    let list = app.get("/status-pages").cookie(&owner).send().await;
    assert!(row(&list.text, "bad status").contains("1 in maintenance"));

    let seen = app.get("/status-pages").cookie(&viewer).send().await;
    assert!(seen.text.contains("data-copy=\"/status/good\""));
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
    assert!(now.contains("In progress, ends <time") && now.contains(">in 40 minutes</time>"));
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
    assert!(next.contains(">in 1 day</time>, for 2 hours") && !next.contains("End now"));
    let done = row(html, "Past");
    assert!(done.contains(", after 30 minutes") && done.contains(">Repeat<"));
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
        assert!(!form.ok().text.contains("data-choose="), "{path}");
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
            .contains("<button type=\"button\" class=\"button small subtle\" data-length=\"30\"")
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
async fn names_never_become_markup() {
    let app = app_with(|config| config.agents_enabled = true).await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let bad = "\"><script>x</script>";
    let monitor = app.http_monitor(account, bad, "https://a.example/").await;
    app.channel(account, bad, true).await;
    window(&app, account, bad, -MINUTE, DAY, &[monitor]).await;
    app.store
        .create_agent(account, bad, app.now())
        .await
        .unwrap();
    for path in [
        "/channels",
        "/maintenance",
        "/maintenance/new",
        "/settings/agents",
        "/status-pages/new",
    ] {
        let page = app.get(path).cookie(&owner).send().await;
        assert!(!page.ok().text.contains("<script>x"), "{path}");
    }
}

/// The search fields and other tools that need scripts are left out where
/// none run. A `<noscript>` cannot tell: after a form is sent, htmx puts in
/// a page whose `<noscript>` holds real elements though scripts do run.
#[test]
fn script_only_tools_wait_for_the_scripts_mark() {
    let css = include_str!("../../assets/app.css");
    assert!(css.contains(
        ":root:not([data-scripts]) :is(.list-tools, .chooser-tools, .lengths) { display: none; }"
    ));
    assert!(!css.contains(":has(noscript"));
    let first = include_str!("../../assets/theme-init.js");
    assert!(first.contains(r#"document.documentElement.setAttribute("data-scripts", "")"#));
}

//! Quick search and the form for a new monitor.

use std::time::Duration;

use axum::http::StatusCode;
use uptimefish_core::{
    Check, HeartbeatCheck, HttpCheck, MonitorId, MonitorState, StatusRange, TcpCheck, TlsCheck,
};
use uptimefish_storage::AccountId;
use url::Url;

use crate::harness::{App, OWNER, Response, app, app_with};

/// The palette's answer to `q`.
async fn search(app: &App, session: &str, q: &str) -> String {
    let q: String = url::form_urlencoded::byte_serialize(q.as_bytes()).collect();
    let found = app
        .get(&format!("/fragments/search?q={q}"))
        .cookie(session)
        .send()
        .await;
    found.ok();
    found.text
}

/// The ids of the entries, in order.
fn entries(html: &str) -> Vec<&str> {
    html.split(" role=\"option\"")
        .map(|before| before.rsplit("id=\"").next().unwrap())
        .map(|id| id.split('"').next().unwrap())
        .take(html.matches(" role=\"option\"").count())
        .collect()
}

/// The entry with this id, up to its end.
#[track_caller]
fn entry<'a>(html: &'a str, id: &str) -> &'a str {
    let at = html
        .find(&format!("id=\"{id}\""))
        .unwrap_or_else(|| panic!("no {id} in {html}"));
    let start = html[..at].rfind('<').unwrap();
    let rest = &html[start..];
    let end = ["</a>", "</button>"]
        .into_iter()
        .filter_map(|end| rest.find(end))
        .min()
        .unwrap();
    &rest[..end]
}

/// The value of a field as the form shows it.
#[track_caller]
fn value<'a>(html: &'a str, name: &str) -> &'a str {
    let at = html
        .find(&format!("name=\"{name}\""))
        .unwrap_or_else(|| panic!("no field {name}"));
    let tag = &html[at..at + html[at..].find('>').unwrap()];
    let value = tag.split("value=\"").nth(1).unwrap_or_default();
    value.split('"').next().unwrap()
}

/// The words a notice leaves for the next page.
fn notice(response: &Response) -> String {
    let cookie = response
        .headers
        .get_all("set-cookie")
        .iter()
        .filter_map(|cookie| cookie.to_str().ok()?.strip_prefix("uf_notice="))
        .next()
        .and_then(|cookie| cookie.split(';').next())
        .unwrap_or_default()
        .to_owned();
    let decoded: Vec<(String, String)> = url::form_urlencoded::parse(cookie.as_bytes())
        .into_owned()
        .collect();
    decoded
        .into_iter()
        .map(|(words, _)| words)
        .next()
        .unwrap_or_default()
}

async fn pause(app: &App, session: &str, id: MonitorId) {
    let paused = app
        .post(&format!("/monitors/{id}/pause"))
        .cookie(session)
        .send()
        .await;
    assert!(paused.redirect().is_some(), "{}", paused.text);
}

#[tokio::test]
async fn an_empty_search_lists_what_the_person_may_do() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let all = search(&app, &owner, "").await;
    for path in [
        "/",
        "/?status=down",
        "/?alerts=none",
        "/incidents?status=open",
        "/monitors/new",
        "/status-pages/new",
        "/maintenance/new",
        "/channels/new",
        "/channels",
        "/users",
        "/settings/transfer",
        "/account",
    ] {
        assert!(all.contains(&format!("href=\"{path}\"")), "{path}");
    }
    // They press what every page has.
    let page = app.get("/incidents").cookie(&owner).send().await;
    for (id, control) in [
        ("pc-keys", "data-shortcuts-open"),
        ("pc-theme", "data-theme-toggle"),
    ] {
        assert!(entry(&all, id).contains(&format!("{control}]\"")), "{id}");
        assert!(page.text.contains(control), "{control}");
        // The same list is on the page from the start.
        assert!(page.text.contains(&format!("id=\"{id}\"")), "{id}");
    }

    let fewer = search(&app, &viewer, "").await;
    for path in ["/", "/?status=down", "/channels", "/account"] {
        assert!(fewer.contains(&format!("href=\"{path}\"")), "{path}");
    }
    for path in ["/new\"", "/users\"", "/tokens\"", "/settings/transfer\""] {
        assert!(!fewer.contains(path), "{path}");
    }
}

#[tokio::test]
async fn commands_are_found_by_their_words() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    for (typed, wanted) in [
        ("chan", vec!["pc-new-channel", "pc-channels"]),
        ("stat pag", vec!["pc-pages", "pc-new-page"]),
        ("DOWN", vec!["pc-down"]),
        ("password", vec!["pc-account"]),
        ("schedule", vec!["pc-new-window"]),
        ("shortcuts", vec!["pc-keys"]),
    ] {
        let found = search(&app, &owner, typed).await;
        for id in wanted {
            assert!(entries(&found).contains(&id), "{typed}: {found}");
        }
    }
    // What is named so comes before what is only about it.
    let found = search(&app, &owner, "down").await;
    assert_eq!(entries(&found)[0], "pc-down");
    // Inside a word is not a match.
    let found = search(&app, &owner, "hannel").await;
    assert!(entries(&found).is_empty(), "{found}");
    let found = search(&app, &viewer, "chan").await;
    assert_eq!(entries(&found), ["pc-channels"]);
}

#[tokio::test]
async fn the_best_monitors_come_with_their_actions() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let web = app
        .http_monitor(account, "Shop orders", "https://shop.example/")
        .await;
    let api = app
        .http_monitor(account, "Orders API", "https://api.example/orders")
        .await;
    let job = app
        .monitor(
            account,
            "Orders export",
            Check::Heartbeat(HeartbeatCheck {
                grace: Duration::from_secs(60),
            }),
        )
        .await;
    pause(&app, &owner, web).await;

    let found = search(&app, &owner, "orders").await;
    // A name that starts with it comes first. What makes no sense for a
    // monitor is left out: a heartbeat is not checked, nor is one at rest.
    let wanted = [
        format!("ps-m{api}"),
        format!("ps-m{job}"),
        format!("ps-m{web}"),
        format!("pa-check-{api}"),
        format!("pa-pause-{api}"),
        format!("pa-edit-{api}"),
        format!("pa-pause-{job}"),
        format!("pa-edit-{job}"),
        format!("pa-resume-{web}"),
        format!("pa-edit-{web}"),
    ];
    assert_eq!(entries(&found), wanted);
    // A write is a button that posts, never a link.
    for (id, path) in [
        (format!("pa-check-{api}"), format!("/monitors/{api}/check")),
        (format!("pa-pause-{api}"), format!("/monitors/{api}/pause")),
        (
            format!("pa-resume-{web}"),
            format!("/monitors/{web}/resume"),
        ),
    ] {
        let button = entry(&found, &id);
        assert!(button.starts_with("<button type=\"button\""), "{button}");
        assert!(button.contains(&format!("data-act=\"{path}\"")), "{button}");
        assert!(!found.contains(&format!("href=\"{path}\"")), "{path}");
    }
    assert!(entry(&found, &format!("ps-m{web}")).contains("Paused"));

    // Also found by its address.
    let found = search(&app, &owner, "shop.example").await;
    assert_eq!(
        entries(&found),
        [
            format!("ps-m{web}"),
            // Another monitor for the address, or something to do with this
            // one.
            "pa-new".to_owned(),
            format!("pa-resume-{web}"),
            format!("pa-edit-{web}"),
        ]
    );
}

#[tokio::test]
async fn an_action_typed_in_words_comes_first() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let orders = app
        .http_monitor(account, "Orders API", "https://api.example/")
        .await;
    let billing = app
        .http_monitor(account, "Billing", "https://billing.example/")
        .await;
    for (typed, wanted) in [
        ("check orders", format!("pa-check-{orders}")),
        ("Check Orders API now", format!("pa-check-{orders}")),
        ("pause orders", format!("pa-pause-{orders}")),
        ("orders pause", format!("pa-pause-{orders}")),
        ("edit bill", format!("pa-edit-{billing}")),
        ("duplicate orders", format!("pa-duplicate-{orders}")),
    ] {
        let found = search(&app, &owner, typed).await;
        assert_eq!(entries(&found)[0], wanted, "{typed}: {found}");
        assert_eq!(
            found.matches(" data-act=").count(),
            usize::from(typed.to_lowercase().contains("check") || typed.contains("pause")),
            "{typed}"
        );
    }

    // On its own it is about every monitor it can be done to.
    let found = search(&app, &owner, "pause").await;
    assert_eq!(
        entries(&found),
        [format!("pa-pause-{billing}"), format!("pa-pause-{orders}")]
    );
    pause(&app, &owner, orders).await;
    let found = search(&app, &owner, "resume").await;
    assert_eq!(entries(&found), [format!("pa-resume-{orders}")]);
    // Nothing to check while it is paused: what it is, and what can be done.
    let found = search(&app, &owner, "check orders").await;
    assert_eq!(
        entries(&found),
        [
            format!("ps-m{orders}"),
            format!("pa-resume-{orders}"),
            format!("pa-edit-{orders}")
        ]
    );

    // A name that has the word is what was meant.
    let named = app
        .http_monitor(account, "Check orders nightly", "https://night.example/")
        .await;
    let found = search(&app, &owner, "check orders").await;
    assert_eq!(entries(&found)[0], format!("ps-m{named}"));
}

#[tokio::test]
async fn an_address_offers_a_new_monitor() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    for (typed, words, path) in [
        (
            "https://shop.example/health?a=1&b=2",
            "New monitor for shop.example/health?a=1",
            "/monitors/new?url=https%3A%2F%2Fshop.example%2Fhealth%3Fa%3D1%26b%3D2",
        ),
        (
            "http://shop.example",
            "New monitor for http://shop.example",
            "/monitors/new?url=http%3A%2F%2Fshop.example",
        ),
        (
            " shop.example ",
            "New monitor for shop.example",
            "/monitors/new?url=https%3A%2F%2Fshop.example",
        ),
        (
            "10.0.0.7",
            "New monitor for 10.0.0.7",
            "/monitors/new?url=https%3A%2F%2F10.0.0.7",
        ),
        (
            "db.shop.example:5432",
            "New monitor for db.shop.example:5432",
            "/monitors/new?type=tcp&#38;host=db.shop.example&#38;port=5432",
        ),
        (
            "[fd7a::9]:22",
            "New monitor for [fd7a::9]:22",
            "/monitors/new?type=tcp&#38;host=fd7a%3A%3A9&#38;port=22",
        ),
    ] {
        let found = search(&app, &owner, typed).await;
        let offer = entry(&found, "pa-new");
        // What was typed is marked.
        let offer = offer.replace("<mark>", "").replace("</mark>", "");
        assert!(offer.contains(words), "{typed}: {offer}");
        assert!(
            offer.contains(&format!("href=\"{path}\"")),
            "{typed}: {offer}"
        );
        // The form takes it from there.
        let form = app
            .get(&path.replace("&#38;", "&"))
            .cookie(&owner)
            .send()
            .await;
        form.ok();
        assert!(form.text.contains("data-filled"), "{typed}");
        let seen = search(&app, &viewer, typed).await;
        assert!(!seen.contains("pa-new"), "{typed}");
    }
    // Words, times, versions, other schemes, and what the form would refuse.
    for typed in [
        "orders",
        "orders api",
        "12:30",
        "1.2",
        "v1.2.3",
        "e.g.",
        "db:0",
        "db:70000",
        "ftp://shop.example",
        "javascript:alert(1)",
        "me@shop.example",
        "https://me:secret@shop.example/",
        "https://",
        "\"><script>x</script>.com",
    ] {
        let found = search(&app, &owner, typed).await;
        assert!(!found.contains("pa-new"), "{typed}: {found}");
        assert!(!found.contains("<script>"), "{typed}");
    }
}

#[tokio::test]
async fn results_are_text_and_stay_in_the_account() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "<b>Tills</b>", "https://till.example/?q=<i>")
        .await;
    let other = app.other_account("other@example.com").await;
    let theirs = app
        .http_monitor(other, "Tills elsewhere", "https://till.example.org/")
        .await;
    for typed in ["till", "pause till", "check", "till.example"] {
        // What was typed is marked in a title, by tags of the page's own.
        let found = search(&app, &owner, typed).await;
        let found = found.replace("<mark>", "").replace("</mark>", "");
        assert!(found.contains("&#60;b&#62;Tills"), "{typed}: {found}");
        assert!(!found.contains("<b>") && !found.contains("<i>"), "{typed}");
        assert!(!found.contains("elsewhere"), "{typed}");
        assert!(
            !entries(&found)
                .iter()
                .any(|entry| entry.ends_with(&format!("-{theirs}"))),
            "{typed}"
        );
        // Viewers find it, and nothing to do with it.
        let seen = search(&app, &viewer, typed).await;
        assert!(!seen.contains("data-act"), "{typed}: {seen}");
        assert!(!seen.contains("/edit\""), "{typed}: {seen}");
        if typed.starts_with("till") {
            assert!(seen.contains(&format!("href=\"/monitors/{id}\"")));
        }
    }
    let nothing = search(&app, &owner, "<script>").await;
    assert!(nothing.contains("Nothing matches “&#60;script&#62;”"));
    // The field names a list that is always there.
    assert!(nothing.contains("id=\"palette-list\""));

    // Longer than storage searches for, in bytes and in characters.
    for long in ["日".repeat(100), "a".repeat(3000)] {
        assert!(
            search(&app, &owner, &long)
                .await
                .contains("Nothing matches")
        );
    }
}

/// The list is a listbox of options under headings, and none of them is a
/// tab stop: focus stays in the field.
#[tokio::test]
async fn the_list_is_a_listbox() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    app.http_monitor(account, "Orders", "https://orders.example/")
        .await;
    for typed in ["", "orders", "pause", "new.example"] {
        let found = search(&app, &owner, typed).await;
        assert_eq!(found.matches("role=\"listbox\"").count(), 1, "{typed}");
        let options = found.matches(" role=\"option\"").count();
        assert!(options > 0, "{typed}");
        assert_eq!(
            found
                .matches(" role=\"option\" tabindex=\"-1\" aria-selected=\"false\"")
                .count(),
            options,
            "{typed}"
        );
        let mut ids = entries(&found);
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), options, "{typed}: each has its own id");
        for group in found.split("role=\"group\" aria-labelledby=\"").skip(1) {
            let label = group.split('"').next().unwrap();
            assert!(group.contains(&format!("id=\"{label}\"")), "{label}");
        }
    }
}

const HTTP: [(&str, &str); 7] = [
    ("type", "http"),
    ("interval", "60"),
    ("timeout", "10"),
    ("failure_threshold", "1"),
    ("method", "GET"),
    ("accepted_status", "200-299"),
    ("follow_redirects", "on"),
];

async fn named(app: &App, account: AccountId, name: &str) -> MonitorId {
    let monitors = app.store.monitors(account).await.unwrap();
    monitors
        .into_iter()
        .find(|record| record.monitor.name == name)
        .unwrap_or_else(|| panic!("no monitor {name}"))
        .monitor
        .id
}

#[tokio::test]
async fn a_copy_has_the_settings_but_not_the_secrets() {
    let app = app_with(|config| config.agents_enabled = true).await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let ops = app.channel(account, "Ops", true).await;
    let other = app.channel(account, "Other", true).await;
    let mut http = HttpCheck::get(Url::parse("https://api.example/health?deep=1").unwrap());
    http.headers = vec![
        ("Accept".into(), "application/json".into()),
        ("Authorization".into(), "Bearer s3cret-token".into()),
        ("X-Api-Key".into(), "s3cret-key".into()),
    ];
    http.accepted_status = vec![StatusRange::single(204)];
    http.follow_redirects = false;
    let id = app.monitor(account, "Orders", Check::Http(http)).await;
    let agent = app
        .store
        .create_agent(account, "Warehouse", app.now())
        .await
        .unwrap()
        .id;
    app.store
        .set_monitor_location(account, id, Some(agent), app.now())
        .await
        .unwrap();
    app.store
        .set_monitor_channels(account, id, &[ops])
        .await
        .unwrap();
    // Its group and tags, through the edit form.
    let mut fields = HTTP.to_vec();
    let agent_id = agent.get().to_string();
    fields.extend([
        ("name", "Orders"),
        ("url", "https://api.example/health?deep=1"),
        ("accepted_status", "204"),
        ("group", "Shop"),
        ("tags", "prod, eu"),
        ("runs_from", &agent_id),
        (
            "headers",
            "Accept: application/json\r\nAuthorization: Bearer s3cret-token\r\nX-Api-Key: s3cret-key",
        ),
    ]);
    let fields: Vec<_> = fields
        .into_iter()
        .filter(|(name, value)| {
            *name != "follow_redirects" && (*name, *value) != ("accepted_status", "200-299")
        })
        .collect();
    let saved = app
        .post(&format!("/monitors/{id}"))
        .cookie(&owner)
        .form(&fields)
        .send()
        .await;
    assert!(saved.redirect().is_some(), "{}", saved.text);

    let copy = app
        .get(&format!("/monitors/new?copy={id}"))
        .cookie(&owner)
        .send()
        .await;
    copy.ok();
    assert_eq!(value(&copy.text, "name"), "Copy of Orders");
    assert_eq!(
        value(&copy.text, "url"),
        "https://api.example/health?deep=1"
    );
    assert_eq!(value(&copy.text, "accepted_status"), "204");
    assert_eq!(value(&copy.text, "group"), "Shop");
    assert!(value(&copy.text, "tags").contains("prod"));
    assert!(value(&copy.text, "tags").contains("eu"));
    assert!(!copy.text.contains(
        "id=\"f-follow_redirects\" name=\"follow_redirects\" type=\"checkbox\" value=\"on\" checked"
    ));
    let ticked = |id| format!("name=\"channel-{id}\" value=\"on\" checked");
    assert!(copy.text.contains(&ticked(ops)));
    assert!(!copy.text.contains(&ticked(other)));
    assert!(
        copy.text
            .contains(&format!("<option value=\"{agent}\" selected>"))
    );
    // What may be secret stays behind, and the form says what that was.
    assert!(!copy.text.contains("s3cret"), "{}", copy.text);
    assert!(copy.text.contains("Accept: application/json"));
    assert!(copy.text.contains("Not copied, as they may be secret"));
    assert!(copy.text.contains("<code>Authorization</code>"));
    assert!(copy.text.contains("<code>X-Api-Key</code>"));
    assert!(copy.text.contains("id=\"advanced\" open"));

    // An error keeps saying so, for what has not been entered since.
    let refused = app
        .post("/monitors")
        .cookie(&owner)
        .form(&[
            ("copy", &id.to_string()),
            ("type", "http"),
            ("name", "Copy of Orders"),
            ("url", "https://api.example/"),
            ("interval", "5"),
            ("headers", "x-api-key: another"),
        ])
        .send()
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(refused.text.contains("<code>Authorization</code>"));
    assert!(!refused.text.contains("<code>X-Api-Key</code>"));
    assert!(!refused.text.contains("s3cret"));

    // Saved as it came, it has no header standing in for the secrets.
    let id_text = id.to_string();
    let mut fields = HTTP.to_vec();
    fields.extend([
        ("copy", id_text.as_str()),
        ("name", "Copy of Orders"),
        ("url", "https://api.example/health"),
        ("headers", "Accept: application/json"),
    ]);
    let created = app
        .post("/monitors")
        .cookie(&owner)
        .form(&fields)
        .send()
        .await;
    assert!(created.redirect().is_some(), "{}", created.text);
    let copied = named(&app, account, "Copy of Orders").await;
    let record = app.store.monitor(account, copied).await.unwrap();
    assert_eq!(
        record.monitor.check.http().unwrap().headers,
        [("Accept".to_owned(), "application/json".to_owned())]
    );
    // The next one gets a name of its own, also from the copy.
    for from in [id, copied] {
        let next = app
            .get(&format!("/monitors/new?copy={from}"))
            .cookie(&owner)
            .send()
            .await;
        assert_eq!(value(&next.text, "name"), "Copy of Orders 2");
    }
}

#[tokio::test]
async fn only_an_admin_copies_only_their_own_monitors() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Orders", "https://orders.example/")
        .await;
    let other = app.other_account("other@example.com").await;
    let theirs = app
        .http_monitor(other, "Their secret", "https://theirs.example/")
        .await;
    for (session, copy, status) in [
        (&owner, id.to_string(), StatusCode::OK),
        (&owner, theirs.to_string(), StatusCode::NOT_FOUND),
        (&owner, "999999".into(), StatusCode::NOT_FOUND),
        (&owner, "x".into(), StatusCode::NOT_FOUND),
        (&owner, String::new(), StatusCode::OK),
        (&viewer, id.to_string(), StatusCode::FORBIDDEN),
    ] {
        let page = app
            .get(&format!("/monitors/new?copy={copy}"))
            .cookie(session)
            .send()
            .await;
        assert_eq!(page.status, status, "{copy}");
        assert!(!page.text.contains("theirs.example"), "{copy}");
    }
    // Nor does a posted id tell anything about it.
    let refused = app
        .post("/monitors")
        .cookie(&owner)
        .form(&[("copy", &theirs.to_string()), ("type", "http"), ("url", "")])
        .send()
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!refused.text.contains("Their secret"));
}

#[tokio::test]
async fn every_type_can_be_copied() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    for (name, check, shown) in [
        (
            "Database",
            Check::Tcp(TcpCheck {
                host: "db.example".into(),
                port: 5432,
            }),
            ("port", "5432"),
        ),
        (
            "Certificate",
            Check::Tls(TlsCheck {
                host: "shop.example".into(),
                port: 8443,
                sni: Some("www.shop.example".into()),
                min_days_remaining: 30,
            }),
            ("sni", "www.shop.example"),
        ),
        (
            "Backup",
            Check::Heartbeat(HeartbeatCheck {
                grace: Duration::from_secs(900),
            }),
            ("grace", "900"),
        ),
    ] {
        let heartbeat = !check.is_active();
        let id = app.monitor(account, name, check).await;
        let copy = app
            .get(&format!("/monitors/new?copy={id}"))
            .cookie(&owner)
            .send()
            .await;
        copy.ok();
        assert_eq!(value(&copy.text, shown.0), shown.1, "{name}");
        assert_eq!(copy.text.contains("its own ping URL"), heartbeat);
        assert!(!copy.text.contains("Not copied"), "{name}");
    }
    // A copied heartbeat has a ping URL of its own, shown once.
    let created = app
        .post("/monitors")
        .cookie(&owner)
        .form(&[
            ("type", "heartbeat"),
            ("name", "Copy of Backup"),
            ("interval", "3600"),
            ("grace", "900"),
            ("failure_threshold", "1"),
        ])
        .send()
        .await;
    created.ok();
    assert!(created.text.contains("https://uptime.example/ping/"));
    assert_eq!(
        notice(&created),
        "good.Copy of Backup is added. It waits for its first ping."
    );
}

#[tokio::test]
async fn saving_says_that_the_check_runs() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let mut fields = HTTP.to_vec();
    fields.extend([
        ("name", "Orders; Path=/x"),
        ("url", "orders.example/health"),
    ]);
    let created = app
        .post("/monitors")
        .cookie(&owner)
        .form(&fields)
        .send()
        .await;
    assert_eq!(
        notice(&created),
        "good.Orders; Path=/x is added. Its first check is running now."
    );
    let id = named(&app, account, "Orders; Path=/x").await;
    let save = async |url: &str, interval: &str| {
        let mut fields = HTTP.to_vec();
        fields.extend([("name", "Orders"), ("url", url)]);
        fields[1].1 = interval;
        let saved = app
            .post(&format!("/monitors/{id}"))
            .cookie(&owner)
            .form(&fields)
            .send()
            .await;
        assert_eq!(saved.redirect(), Some(&*format!("/monitors/{id}")));
        notice(&saved)
    };
    let same = "https://orders.example/health";
    assert_eq!(save(same, "300").await, "good.Orders is saved.");
    let new = "https://orders.example/ready";
    let checked = "good.Orders is saved and being checked now.";
    assert_eq!(save(new, "300").await, checked);
    pause(&app, &owner, id).await;
    assert_eq!(save(same, "300").await, "good.Orders is saved.");
}

/// This server does not check what an agent does, so it does not say so.
#[tokio::test]
async fn an_agents_monitor_waits_for_its_agent() {
    let app = app_with(|config| config.agents_enabled = true).await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let agent = app
        .store
        .create_agent(account, "Warehouse", app.now())
        .await
        .unwrap()
        .id
        .get()
        .to_string();
    let save = async |path: &str, url: &str, from: &str| {
        let mut fields = HTTP.to_vec();
        fields.extend([("name", "Orders"), ("url", url), ("runs_from", from)]);
        let saved = app.post(path).cookie(&owner).form(&fields).send().await;
        assert!(saved.redirect().is_some(), "{}", saved.text);
        notice(&saved)
    };
    assert_eq!(
        save("/monitors", "http://nas.example/", &agent).await,
        "good.Orders is added. Its agent checks it as soon as it next asks for work."
    );
    let path = format!("/monitors/{}", named(&app, account, "Orders").await);
    let new = "http://nas.example/health";
    assert_eq!(save(&path, new, &agent).await, "good.Orders is saved.");
    // Brought back to this server, its last result was seen from elsewhere.
    assert_eq!(
        save(&path, new, "server").await,
        "good.Orders is saved and being checked now."
    );
}

/// What to check, the address and the name come first; the rest is folded
/// away until something in it matters.
#[tokio::test]
async fn the_form_starts_with_what_matters() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let form = async |path: &str| {
        let page = app.get(path).cookie(&owner).send().await;
        page.ok();
        page.text
    };
    let new = form("/monitors/new").await;
    let order: Vec<usize> = [
        "f-type",
        "f-url",
        "f-name",
        "alerts",
        "f-interval",
        "f-failure_threshold",
        "f-group",
        "advanced",
        "f-timeout",
        "f-headers",
    ]
    .iter()
    .map(|id| new.find(&format!("id=\"{id}\"")).expect(id))
    .collect();
    assert!(order.is_sorted(), "{order:?}");
    // A word or a value to look for belongs with the address it is at.
    for (kind, field) in [("keyword", "f-keyword"), ("json", "f-json_pointer")] {
        let page = form(&format!("/monitors/new?type={kind}")).await;
        let order = ["f-url", field, "f-name", "f-interval"]
            .map(|id| page.find(&format!("id=\"{id}\"")).expect(id));
        assert!(order.is_sorted(), "{kind}: {order:?}");
    }
    let closed = "id=\"advanced\">";
    let open = "id=\"advanced\" open>";
    assert!(new.contains(closed));
    for held in [
        "Timeout <span data-holds=\"timeout\">10 s</span>",
        "Headers <span data-holds=\"headers\">none</span>",
    ] {
        assert!(new.contains(held), "{held}");
    }
    for kind in ["tcp", "dns", "tls", "keyword", "json"] {
        let page = form(&format!("/monitors/new?type={kind}")).await;
        assert!(page.contains(closed), "{kind}");
    }
    // Everything a heartbeat has is asked for outright.
    let page = form("/monitors/new?type=heartbeat").await;
    assert!(page.contains("id=\"f-grace\"") && !page.contains("id=\"advanced\""));

    // An address without a scheme is a website there.
    let filled = form("/monitors/new?url=shop.example%2Fhealth").await;
    assert_eq!(value(&filled, "url"), "https://shop.example/health");
    assert!(filled.contains("value=\"\" placeholder=\"shop.example\""));
    let filled = form("/monitors/new?type=tcp&host=db.example&port=5432").await;
    assert_eq!(value(&filled, "port"), "5432");
    assert!(filled.contains("placeholder=\"db.example:5432\""));

    // Open for a value that is not the usual one, and for an error in it.
    let id = app
        .http_monitor(account, "Plain", "https://plain.example/")
        .await;
    assert!(form(&format!("/monitors/{id}/edit")).await.contains(closed));
    let mut head = HttpCheck::get(Url::parse("https://head.example/").unwrap());
    head.headers = vec![("Accept".into(), "text/html".into())];
    let id = app.monitor(account, "Header", Check::Http(head)).await;
    assert!(form(&format!("/monitors/{id}/edit")).await.contains(open));
    for (name, wrong, state) in [
        ("timeout", "soon", open),
        ("accepted_status", "fine", open),
        ("url", "not a url", closed),
    ] {
        let mut fields = HTTP.to_vec();
        fields.retain(|(field, _)| *field != name);
        fields.extend([(name, wrong)]);
        if name != "url" {
            fields.push(("url", "shop.example"));
        }
        let refused = app
            .post("/monitors")
            .cookie(&owner)
            .form(&fields)
            .send()
            .await;
        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY, "{name}");
        assert!(refused.text.contains(state), "{name}");
        assert!(refused.text.contains(&format!("id=\"e-{name}\"")), "{name}");
    }
}

/// A heartbeat that has its ping URL does not get another by being saved.
#[tokio::test]
async fn only_a_new_heartbeat_promises_a_ping_url() {
    let app = app().await;
    let owner = app.setup().await;
    let promise = "Save this monitor to get its ping URL";
    let new = app
        .get("/monitors/new?type=heartbeat")
        .cookie(&owner)
        .send()
        .await;
    let new = &new.ok().text;
    assert!(new.contains(promise));
    // The address stands in for the name of any other type.
    assert!(new.contains("A job has no address, so it needs one."));
    app.post("/monitors")
        .cookie(&owner)
        .form(&[
            ("type", "heartbeat"),
            ("name", "Backup"),
            ("interval", "3600"),
            ("grace", "900"),
            ("failure_threshold", "1"),
        ])
        .send()
        .await
        .ok();
    let account = app.account_of(OWNER).await;
    let id = named(&app, account, "Backup").await;
    let edit = app
        .get(&format!("/monitors/{id}/edit"))
        .cookie(&owner)
        .send()
        .await;
    let edit = &edit.ok().text;
    assert!(!edit.contains(promise));
    // Nor once another type was tried and it is a heartbeat again.
    let fields = "/monitors/check-fields?ping=1";
    assert!(edit.contains(&format!("hx-get=\"{fields}\"")));
    for (path, promised) in [
        (format!("{fields}&type=heartbeat"), false),
        ("/monitors/check-fields?type=heartbeat".to_owned(), true),
    ] {
        let again = app.get(&path).cookie(&owner).send().await;
        assert_eq!(again.ok().text.contains(promise), promised, "{path}");
    }
}

/// Incidents say why and whether they are over, and two monitors with one
/// name are told apart, also by what can be done with them.
#[tokio::test]
async fn results_tell_alike_things_apart() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let one = app
        .http_monitor(account, "Shop", "https://shop.example/one")
        .await;
    let two = app
        .http_monitor(account, "Shop", "https://shop.example/two")
        .await;
    let found = search(&app, &owner, "pause").await;
    assert!(entry(&found, &format!("pa-pause-{one}")).contains("shop.example/one"));
    assert!(entry(&found, &format!("pa-pause-{two}")).contains("shop.example/two"));

    let over = app.incident(one).await.id;
    app.store
        .resolve_incident(one, app.now(), &MonitorState::new(), None)
        .await
        .unwrap();
    let open = app.incident(two).await.id;
    let found = search(&app, &owner, "shop").await;
    let line = entry(&found, &format!("ps-i{}", open.get()));
    assert!(
        line.contains("dot-down") && line.contains("HTTP 503"),
        "{line}"
    );
    assert!(line.contains("Ongoing for 10m"));
    let line = entry(&found, &format!("ps-i{}", over.get()));
    assert!(line.contains("10 minutes ago, lasted 10m"), "{line}");
    assert!(!line.contains("dot-down"));

    // In maintenance, it says so here too.
    let hour = Duration::from_secs(3600);
    let window = uptimefish_storage::MaintenanceInput {
        title: "Move".into(),
        description: String::new(),
        starts_at: app.now(),
        ends_at: app.now().saturating_add(hour),
        monitors: vec![two],
    };
    app.store
        .create_maintenance(account, &window, app.now())
        .await
        .unwrap();
    let found = search(&app, &owner, "shop").await;
    assert!(entry(&found, &format!("ps-m{two}")).contains("In maintenance"));
}

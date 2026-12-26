//! The lists under Settings: channels, users, API tokens and agents.

use axum::http::StatusCode;
use uptimefish_core::Timestamp;
use uptimefish_storage::{NewApiToken, TokenHash};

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
        assert!(row(&list.text, "Old pager").contains("</span>Off</span>"));
        let spare = row(&list.text, "Spare");
        assert!(spare.contains("badge-warn\">No monitor uses it"));
        assert!(!row(&list.text, "Ops").contains("No monitor uses it"));
        assert!(list.text.contains("2 monitors alert nobody."));
        assert!(
            list.text
                .contains(r#"<a class="link" href="/?alerts=none">Monitors without alerts</a>"#)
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
}

#[tokio::test]
async fn a_search_field_appears_over_long_lists_only() {
    let app = app_with(|config| config.agents_enabled = true).await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let pages = ["/channels", "/users", "/tokens", "/settings/agents"];
    let me = app.store.user_by_email(OWNER).await.unwrap().unwrap().id;
    for n in 1..=7 {
        app.channel(account, &format!("Channel {n}"), true).await;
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
    assert!(forever.contains("<dt>Expires</dt><dd>Never</dd>") && forever.contains("Read only"));
    assert!(forever.contains("data-relative>3 hours ago</time>"));
    assert!(forever.contains(" UTC\""), "the exact time is in the title");
    let created = forever.split("<dt>Created</dt><dd>").nth(1).unwrap();
    let created = created.split('<').next().unwrap();
    assert!(
        created.starts_with("20") && created.len() == 10,
        "{created}"
    );
    let year = row(html, "Next year");
    assert!(year.contains("<dt>Last used</dt><dd>Never</dd>") && year.contains(created));
    assert!(year.contains("data-relative=\"ahead\">in 300 days</time>"));
    assert!(!year.contains("badge-warn"));
    let week = row(html, "This week");
    assert!(week.contains("in 5 days</time>") && week.contains("badge-warn\">Expires soon<"));
    let month = row(html, "Last month");
    assert!(month.contains("<dt>Expired</dt>") && month.contains(">30 days ago</time>"));
    assert!(month.contains("badge-warn\">Expired<"));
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
    // The button copies the token beside it, and says so without it.
    let copy = |secret: &str, what: &str| {
        format!(
            "{secret}</code><button type=\"button\" class=\"button small\" data-copy=\"\" data-copied=\"Copied {what}.\""
        )
    };
    assert!(created.text.contains(&copy(&token, "the token")));
    assert!(created.headers.get("set-cookie").is_none());

    let agent = app
        .post("/settings/agents")
        .cookie(&owner)
        .form(&[("name", "Office")])
        .send()
        .await;
    let html = &agent.ok().text;
    let secret = html.split("<code class=\"secret\" tabindex=\"0\">").nth(1);
    let secret = secret.unwrap().split('<').next().unwrap();
    assert!(secret.starts_with("uwa_") && html.contains(&copy(secret, "the token")));
    let (command, _) = html
        .split_once("data-copied=\"Copied the install command.\"")
        .unwrap();
    let command = command.rsplit("<code>").next().unwrap();
    assert!(command.contains("docker run") && !command.contains("uwa_"));
}

#[tokio::test]
async fn names_never_become_markup() {
    let app = app_with(|config| config.agents_enabled = true).await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let bad = "\"><script>x</script>";
    app.channel(account, bad, true).await;
    app.store
        .create_agent(account, bad, app.now())
        .await
        .unwrap();
    for path in ["/channels", "/settings/agents"] {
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

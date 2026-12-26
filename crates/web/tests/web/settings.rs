//! The settings pages: each says what it asks for, says what went wrong
//! beside the field it is about, and shows what an action did in place.

use axum::http::StatusCode;

use crate::harness::{App, OWNER, Response, app, app_with, demo_app};
use crate::transfer::multipart;

/// The first tag that starts with `start`, up to its `>`.
#[track_caller]
fn tag<'a>(html: &'a str, start: &str) -> &'a str {
    let from = html
        .find(start)
        .unwrap_or_else(|| panic!("{start} in {html}"));
    let to = html[from..].find('>').expect("a closed tag");
    &html[from..=from + to]
}

async fn send_test(app: &App, owner: &str, fields: &[(&str, &str)]) -> Response {
    let created = app
        .post("/channels")
        .cookie(owner)
        .form(fields)
        .send()
        .await;
    assert_eq!(created.redirect(), Some("/channels"), "{}", created.text);
    let account = app.account_of(OWNER).await;
    let id = app
        .store
        .channels(account)
        .await
        .unwrap()
        .pop()
        .unwrap()
        .id
        .get();
    app.post(&format!("/channels/{id}/test"))
        .cookie(owner)
        .send()
        .await
}

#[tokio::test]
async fn every_kind_of_channel_is_a_card_and_says_where_to_find_its_details() {
    let app = app().await;
    let owner = app.setup().await;
    let form = app
        .get("/channels/new?kind=slack")
        .cookie(&owner)
        .send()
        .await;
    form.ok();
    let picker = tag(&form.text, "<fieldset class=\"choice\" id=\"f-kind\"");
    assert!(picker.contains("hx-get=\"/channels/fields\""), "{picker}");
    assert!(picker.contains("hx-target=\"#kind-fields\""), "{picker}");
    assert_eq!(form.text.matches("type=\"radio\" name=\"kind\"").count(), 8);
    assert!(form.text.contains("name=\"kind\" value=\"slack\" checked"));

    for (kind, field, help) in [
        ("email", "recipients", "spam"),
        ("slack", "url", "Incoming Webhooks"),
        ("discord", "url", "Integrations"),
        ("telegram", "bot_token", "@BotFather"),
        ("teams", "url", "Workflows"),
        ("pushover", "app_token", "pushover.net"),
        ("ntfy", "topic", "ntfy"),
        ("webhook", "signing_secret", "JSON"),
    ] {
        let fields = app
            .get(&format!("/channels/fields?kind={kind}"))
            .cookie(&owner)
            .send()
            .await;
        fields.ok();
        assert!(
            fields.text.contains(&format!("data-kind=\"{kind}\"")),
            "{kind}"
        );
        assert!(fields.text.contains(&format!("name=\"{field}\"")), "{kind}");
        let howto = fields
            .text
            .split_once("class=\"howto\"")
            .unwrap_or_else(|| panic!("{kind} has no help"))
            .1;
        assert!(howto.contains(help), "{kind}: {howto}");
    }
}

#[tokio::test]
async fn a_channel_with_nothing_filled_in_marks_everything_missing() {
    let app = app().await;
    let owner = app.setup().await;
    for (kind, missing) in [
        ("email", &["name", "recipients"][..]),
        ("telegram", &["name", "bot_token", "chat_id"]),
        ("slack", &["name", "url"]),
    ] {
        let refused = app
            .post("/channels")
            .cookie(&owner)
            .form(&[("kind", kind), ("name", " ")])
            .send()
            .await;
        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
        for field in missing {
            assert!(
                refused.text.contains(&format!("id=\"e-{field}\"")),
                "{kind}: {field}"
            );
        }
        assert!(refused.text.contains("Give it a name."));
        assert!(!refused.text.contains("Required."), "{kind}");
        // The chosen kind is still the chosen one.
        assert!(refused.text.contains(&format!("value=\"{kind}\" checked")));
    }
}

#[tokio::test]
async fn a_test_says_in_the_row_whether_it_was_sent() {
    let app = app().await;
    let owner = app.setup().await;
    let sent = send_test(
        &app,
        &owner,
        &[
            ("name", "Mail"),
            ("kind", "email"),
            ("enabled", "on"),
            ("recipients", "ops@example.com"),
        ],
    )
    .await;
    sent.ok();
    assert!(sent.text.contains("class=\"notice success\""));
    assert!(sent.text.contains("Test sent."));

    // Nothing listens here, so it says so and where to put it right.
    let failed = send_test(
        &app,
        &owner,
        &[
            ("name", "Hook"),
            ("kind", "webhook"),
            ("enabled", "on"),
            ("url", "http://127.0.0.1:9/hook"),
        ],
    )
    .await;
    assert!(failed.text.contains("class=\"notice error\""));
    assert!(failed.text.contains("Not delivered"));
    assert!(failed.text.contains("/edit\">Check its settings</a>"));

    // Each row has the place its result goes to.
    let list = app.get("/channels").cookie(&owner).send().await;
    list.ok();
    assert_eq!(list.text.matches("class=\"test-result\"").count(), 2);
    assert_eq!(list.text.matches(">Send test<").count(), 2);
}

#[tokio::test]
async fn a_demo_test_leads_to_the_inbox() {
    let app = demo_app().await;
    let signed_in = app
        .post("/login")
        .form(&[
            ("email", uptimefish_web::demo::EMAIL),
            ("password", uptimefish_web::demo::PASSWORD),
        ])
        .send()
        .await;
    let session = signed_in.session().expect("the demo login works");
    let list = app.get("/channels").cookie(&session).send().await;
    list.ok();
    let from = list.text.find("action=\"/channels/").unwrap() + "action=\"".len();
    let path = list.text[from..].split('"').next().unwrap();
    assert!(path.ends_with("/test"), "{path}");
    let sent = app.post(path).cookie(&session).send().await;
    sent.ok();
    assert!(sent.text.contains("href=\"/inbox\""), "{}", sent.text);

    let inbox = app.get("/inbox").cookie(&session).send().await;
    inbox.ok();
    // The newest message is open, and any other folded.
    assert_eq!(
        inbox.text.matches("<details class=\"mail\" open>").count(),
        1
    );
}

#[tokio::test]
async fn a_token_form_opens_on_what_is_wrong_with_it() {
    let app = app().await;
    let owner = app.setup().await;
    let page = app.get("/tokens").cookie(&owner).send().await;
    page.ok();
    assert!(page.text.contains("<details class=\"adder\">"));
    assert!(page.text.contains("No tokens yet"));

    for (name, days, field) in [
        ("", "", "name"),
        ("CI", "0", "expires_in_days"),
        ("CI", "3651", "expires_in_days"),
        ("CI", "soon", "expires_in_days"),
    ] {
        let refused = app
            .post("/tokens")
            .cookie(&owner)
            .form(&[("name", name), ("expires_in_days", days)])
            .send()
            .await;
        assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(refused.text.contains("<details class=\"adder\" open>"));
        assert!(
            refused.text.contains(&format!("id=\"e-{field}\"")),
            "{name:?} {days:?}"
        );
        // In words, never by the name of a field of the API.
        assert!(!refused.text.contains("expires_in_days must"));
    }
}

#[tokio::test]
async fn an_expired_token_says_so() {
    let app = app().await;
    let owner = app.setup().await;
    app.post("/tokens")
        .cookie(&owner)
        .form(&[("name", "Old"), ("expires_in_days", "1")])
        .send()
        .await
        .ok();
    let badge = "badge badge-warn\">Expired";
    let before = app.get("/tokens").cookie(&owner).send().await;
    assert!(!before.ok().text.contains(badge));
    app.clock
        .advance(std::time::Duration::from_secs(2 * 86_400));
    let after = app.get("/tokens").cookie(&owner).send().await;
    assert!(after.ok().text.contains(badge), "{}", after.text);
}

#[tokio::test]
async fn roles_are_explained_where_they_are_chosen() {
    let app = app().await;
    let owner = app.setup().await;
    let admin = app.user(&owner, "admin@example.com", "admin").await;
    let form = app.get("/users/new").cookie(&owner).send().await;
    form.ok();
    for words in [
        "Can see everything, and change nothing.",
        "Can change monitors, alerts, status pages and users.",
        "Can change everything, including owners and private networks.",
    ] {
        assert!(form.text.contains(words), "{words}");
    }
    assert!(form.text.contains("name=\"role\" value=\"viewer\" checked"));
    assert!(form.text.contains("autocomplete=\"new-password\""));
    // Only an owner hands that role out.
    let form = app.get("/users/new").cookie(&admin).send().await;
    assert!(!form.ok().text.contains("value=\"owner\""));

    let refused = app
        .post("/users")
        .cookie(&owner)
        .form(&[
            ("email", "new@example.com"),
            ("role", "admin"),
            ("password", "short"),
        ])
        .send()
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(refused.text.contains("id=\"e-password\""));
    assert!(
        refused
            .text
            .contains("name=\"role\" value=\"admin\" checked")
    );
    let refused = app
        .post("/users")
        .cookie(&owner)
        .form(&[
            ("email", "admin@example.com"),
            ("role", "admin"),
            ("password", "long enough"),
        ])
        .send()
        .await;
    assert!(refused.text.contains("id=\"e-email\""), "{}", refused.text);
}

#[tokio::test]
async fn the_account_page_helps_password_managers_and_logs_out() {
    let app = app().await;
    let owner = app.setup().await;
    let page = app.get("/account").cookie(&owner).send().await;
    page.ok();
    assert!(page.text.contains("autocomplete=\"current-password\""));
    assert_eq!(
        page.text.matches("autocomplete=\"new-password\"").count(),
        2
    );
    assert!(page.text.contains("aria-labelledby=\"logout-heading\""));
}

#[tokio::test]
async fn a_viewer_is_not_told_to_do_what_only_admins_can() {
    let app = app_with(|config| config.agents_enabled = true).await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    app.post("/settings/agents")
        .cookie(&owner)
        .form(&[("name", "Office")])
        .send()
        .await
        .ok();
    let list = app.get("/settings/agents").cookie(&owner).send().await;
    let link = "href=\"/settings/agents/";
    let from = list.ok().text.find(link).expect("the agent is listed") + "href=\"".len();
    let path = list.text[from..].split('"').next().unwrap();
    let hint = "Create a new token below";
    let page = app.get(path).cookie(&owner).send().await;
    assert!(page.ok().text.contains(hint));
    let page = app.get(path).cookie(&viewer).send().await;
    assert!(!page.ok().text.contains(hint));
}

#[tokio::test]
async fn an_import_is_previewed_before_it_is_made() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let page = app.get("/settings/transfer").cookie(&owner).send().await;
    page.ok();
    // The first button of a form is the one the Enter key presses.
    let form = page
        .text
        .split_once("action=\"/settings/transfer/import\"")
        .unwrap()
        .1;
    assert!(tag(form, "<button").contains("value=\"preview\""));
    let preview = tag(form, "<button type=\"submit\" class=\"button primary\"");
    assert!(preview.contains("value=\"preview\""), "{preview}");
    assert!(page.text.contains("name=\"mode\" value=\"skip\" checked"));

    let json = r#"{"monitors":[{"id":"1","name":"Shop","type":"http","url":"https://shop.example.com","interval":60}]}"#;
    let (content_type, body) = multipart(&[
        ("action", None, "preview"),
        ("mode", None, "overwrite"),
        ("file", Some("monitors.json"), json),
    ]);
    let previewed = app
        .post("/settings/transfer/import")
        .cookie(&owner)
        .body(&content_type, body)
        .send()
        .await;
    previewed.ok();
    assert!(previewed.text.contains("1 monitor to create"));
    assert!(app.store.monitors(account).await.unwrap().is_empty());
    // Going ahead is now the main button, with what was previewed.
    let import = tag(
        &previewed.text,
        "<button type=\"submit\" class=\"button primary\"",
    );
    assert!(import.contains("value=\"import\""), "{import}");
    assert!(previewed.text.contains("shop.example.com"));
    assert!(
        previewed
            .text
            .contains("name=\"mode\" value=\"overwrite\" checked")
    );
}

#[tokio::test]
async fn a_preview_too_large_to_keep_asks_for_the_file_again() {
    let app = app().await;
    let owner = app.setup().await;
    let padding = " ".repeat(2 * 1024 * 1024 + 1);
    let json = format!(
        r#"{{"monitors":[{{"id":"1","name":"Shop","type":"http","url":"https://shop.example.com","interval":60}}]}}{padding}"#
    );
    let (content_type, body) = multipart(&[
        ("action", None, "preview"),
        ("mode", None, "skip"),
        ("file", Some("monitors.json"), &json),
    ]);
    let previewed = app
        .post("/settings/transfer/import")
        .cookie(&owner)
        .body(&content_type, body)
        .send()
        .await;
    previewed.ok();
    assert!(previewed.text.contains("choose it again below"));
    assert!(!previewed.text.contains("Import now"));
}

/// The list says how many monitors use a channel, and warns where none does.
#[tokio::test]
async fn channels_say_how_many_monitors_use_them() {
    const UNUSED: &str = "No monitor uses it, so it never alerts";
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let ops = app.channel(account, "Ops", true).await;
    let list = async || {
        let page = app.get("/channels").cookie(&owner).send().await;
        page.ok();
        page.text
    };
    assert!(!list().await.contains(UNUSED), "nothing to use it yet");
    let mut ids = Vec::new();
    for name in ["One", "Two"] {
        let id = app.http_monitor(account, name, "https://example.com/");
        ids.push(id.await);
    }
    assert!(list().await.contains(UNUSED));
    for (id, words) in ids
        .iter()
        .zip(["Used by 1 monitor<", "Used by 2 monitors<"])
    {
        let set = app.store.set_monitor_channels(account, *id, &[ops]).await;
        set.unwrap();
        let page = list().await;
        assert!(page.contains(words) && !page.contains(UNUSED), "{page}");
    }
}

/// Channels added at the same moment all alert for the monitors there are.
#[tokio::test]
async fn channels_added_at_once_keep_each_other() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let mut monitors = Vec::new();
    for name in ["One", "Two", "Three"] {
        let id = app.http_monitor(account, name, "https://example.com/");
        monitors.push(id.await);
    }
    let create = async |name: String| {
        app.post("/channels")
            .cookie(&owner)
            .form(&[
                ("kind", "webhook"),
                ("name", &name),
                ("url", "https://hook.example/"),
                ("enabled", "on"),
                ("existing", "on"),
            ])
            .send()
            .await
    };
    for round in 0..10 {
        let (a, b) = tokio::join!(create(format!("A{round}")), create(format!("B{round}")));
        for made in [a, b] {
            assert_eq!(made.redirect(), Some("/channels"), "{}", made.text);
        }
        for monitor in &monitors {
            let alerts = app.alerts(account, *monitor).await;
            assert_eq!(alerts.len(), 2 * (round + 1), "round {round}");
        }
    }
}

/// A new channel can be used for the monitors there are, beside the
/// channels they have.
#[tokio::test]
async fn a_new_channel_can_alert_for_existing_monitors() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let form = async || app.get("/channels/new").cookie(&owner).send().await.text;
    assert!(!form().await.contains("name=\"existing\""), "no monitors");
    let ops = app.channel(account, "Ops", true).await;
    let one = app.http_monitor(account, "One", "https://example.com/");
    let one = one.await;
    let two = app.http_monitor(account, "Two", "https://example.com/");
    let two = two.await;
    let set = app.store.set_monitor_channels(account, one, &[ops]).await;
    set.unwrap();
    let page = form().await;
    assert!(tag(&page, "<input id=\"f-existing\"").contains(" checked"));
    assert!(page.contains("the 2 monitors I already have"), "{page}");

    let create = async |name: &str, extra: &[(&str, &str)]| {
        let mut fields = vec![
            ("kind", "webhook"),
            ("name", name),
            ("url", "https://hook.example/"),
            ("enabled", "on"),
        ];
        fields.extend(extra);
        app.post("/channels")
            .cookie(&owner)
            .form(&fields)
            .send()
            .await
    };
    let apart = create("Apart", &[]).await;
    assert_eq!(apart.redirect(), Some("/channels"), "{}", apart.text);
    assert_eq!(app.alerts(account, one).await, [ops]);
    let both = create("Both", &[("existing", "on")]).await;
    assert!(
        both.header("set-cookie")
            .unwrap()
            .starts_with("uf_notice=good.Channel%20added.%20It%20alerts%20for%202%20monitors.;")
    );
    let channels = app.store.channels(account).await.unwrap();
    let new = channels.iter().find(|c| c.name == "Both").unwrap().id;
    let mut alerts = app.alerts(account, one).await;
    alerts.sort_unstable();
    assert_eq!(alerts, [ops, new], "added to the one it had");
    assert_eq!(app.alerts(account, two).await, [new]);

    // One that is off alerts for nobody, whichever monitors have it.
    let off = [
        ("kind", "webhook"),
        ("name", "Off"),
        ("url", "https://hook.example/"),
        ("existing", "on"),
    ];
    let off = app.post("/channels").cookie(&owner).form(&off).send().await;
    let cookie = off.header("set-cookie").unwrap();
    assert!(
        cookie.starts_with("uf_notice=good.Channel%20added.%20It%20is%20off"),
        "{cookie}"
    );

    // The choice survives a mistake elsewhere on the form.
    let refused = create("", &[]).await.text;
    assert!(!tag(&refused, "<input id=\"f-existing\"").contains(" checked"));
}

#[tokio::test]
async fn a_wrong_recipient_is_named() {
    let app = app().await;
    let owner = app.setup().await;
    let send = async |recipients: &str| {
        let fields = [
            ("kind", "email"),
            ("name", "Us"),
            ("recipients", recipients),
        ];
        let sent = app.post("/channels").cookie(&owner).form(&fields);
        let sent = sent.send().await;
        assert_eq!(sent.status, StatusCode::UNPROCESSABLE_ENTITY);
        sent.text
    };
    let page = send("ana@example.com\nbob.example.com").await;
    assert!(
        page.contains("“bob.example.com” is not an email address."),
        "{page}"
    );
    let many: Vec<String> = (0..21).map(|n| format!("a{n}@example.com")).collect();
    let page = send(&many.join("\n")).await;
    assert!(page.contains("There are 21 addresses here"), "{page}");
}

/// Picking another kind swaps fields in beside the picker: reading all of
/// them out would talk over the choice.
#[tokio::test]
async fn swapped_fields_are_not_live_regions() {
    let app = app().await;
    let owner = app.setup().await;
    for (path, id) in [
        ("/monitors/new", "check-fields"),
        ("/channels/new", "kind-fields"),
    ] {
        let page = app.get(path).cookie(&owner).send().await;
        let fields = tag(&page.ok().text, &format!("<div id=\"{id}\""));
        assert!(!fields.contains("aria-live"), "{fields}");
    }
}

#[tokio::test]
async fn an_import_that_is_not_json_says_so_where_it_came_from() {
    let app = app().await;
    let owner = app.setup().await;
    for (field, file, words) in [
        ("file", Some("a.json"), "This is not a JSON file."),
        ("json", None, "This is not JSON."),
    ] {
        let (content_type, body) = multipart(&[
            ("action", None, "preview"),
            ("mode", None, "skip"),
            (field, file, "PK nonsense"),
        ]);
        let sent = app.post("/settings/transfer/import").cookie(&owner);
        let sent = sent.body(&content_type, body).send().await;
        assert_eq!(sent.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(sent.text.contains(words), "{field}: {}", sent.text);
        assert!(sent.text.contains(&format!("id=\"e-{field}\"")), "{field}");
    }
}

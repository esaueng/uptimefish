//! Forms change data, report errors inline and never echo secrets.

use axum::http::StatusCode;
use uptimefish_core::{Check, DnsCheck, DnsRecordType, MonitorState, Status};
use uptimefish_storage::{ChannelId, Role};

use crate::harness::{OWNER, PASSWORD, app};

#[tokio::test]
async fn invalid_monitor_forms_show_inline_errors() {
    let app = app().await;
    let owner = app.setup().await;
    let response = app
        .post("/monitors")
        .cookie(&owner)
        .form(&[
            ("name", ""),
            ("type", "http"),
            ("interval", "5"),
            ("timeout", "10"),
            ("failure_threshold", "1"),
            ("url", "not a url"),
        ])
        .send()
        .await;
    assert_eq!(response.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        response.text.contains("aria-invalid=\"true\""),
        "{}",
        response.text
    );
    assert!(response.text.contains("not a url"), "keeps what was typed");
    let account = app.account_of(OWNER).await;
    assert!(app.store.monitors(account).await.unwrap().is_empty());
}

#[tokio::test]
async fn pause_resume_and_delete() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Site", "https://example.com/")
        .await;
    let paused = app
        .post(&format!("/monitors/{id}/pause"))
        .cookie(&owner)
        .send()
        .await;
    assert!(paused.redirect().is_some(), "{}", paused.text);
    assert!(app.store.monitor(account, id).await.unwrap().monitor.paused);
    let page = app
        .get(&format!("/monitors/{id}"))
        .cookie(&owner)
        .send()
        .await;
    assert!(page.text.contains("Paused"));
    assert!(page.text.contains("/resume"));
    app.post(&format!("/monitors/{id}/resume"))
        .cookie(&owner)
        .send()
        .await;
    assert!(!app.store.monitor(account, id).await.unwrap().monitor.paused);

    let confirm = app
        .get(&format!("/monitors/{id}/delete"))
        .cookie(&owner)
        .send()
        .await;
    confirm.ok();
    assert!(confirm.text.contains("Site"));
    let deleted = app
        .post(&format!("/monitors/{id}/delete"))
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(deleted.redirect(), Some("/"));
    assert!(app.store.monitor(account, id).await.is_err());
    let gone = app
        .get(&format!("/monitors/{id}"))
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(gone.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn channel_secrets_are_write_only() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let created = app
        .post("/channels")
        .cookie(&owner)
        .form(&[
            ("name", "Ops chat"),
            ("kind", "telegram"),
            ("enabled", "on"),
            ("bot_token", "123456:SECRET-bot-token"),
            ("chat_id", "-100200300"),
        ])
        .send()
        .await;
    assert_eq!(created.redirect(), Some("/channels"), "{}", created.text);
    let channel = app.store.channels(account).await.unwrap().remove(0);
    let id = channel.id;
    for path in ["/channels".to_owned(), format!("/channels/{id}/edit")] {
        let page = app.get(&path).cookie(&owner).send().await;
        page.ok();
        assert!(!page.text.contains("SECRET-bot-token"), "{path}");
    }
    let edit = app
        .get(&format!("/channels/{id}/edit"))
        .cookie(&owner)
        .send()
        .await;
    assert!(
        edit.text.contains("-100200300"),
        "non-secret fields are shown"
    );

    // A blank secret keeps the stored one.
    let updated = app
        .post(&format!("/channels/{id}"))
        .cookie(&owner)
        .form(&[
            ("name", "Ops"),
            ("kind", "telegram"),
            ("enabled", "on"),
            ("bot_token", ""),
            ("chat_id", "-1"),
        ])
        .send()
        .await;
    assert_eq!(updated.redirect(), Some("/channels"), "{}", updated.text);
    let channel = app.store.channel(account, id).await.unwrap();
    assert_eq!(channel.name, "Ops");
    assert_eq!(
        channel.config.expose()["bot_token"],
        "123456:SECRET-bot-token"
    );
    assert_eq!(channel.config.expose()["chat_id"], "-1");

    // Changing kind needs the new kind's secrets; errors don't echo them.
    let invalid = app
        .post(&format!("/channels/{id}"))
        .cookie(&owner)
        .form(&[
            ("name", "Ops"),
            ("kind", "slack"),
            ("url", ""),
            ("bot_token", "another-SECRET"),
        ])
        .send()
        .await;
    assert_eq!(invalid.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(!invalid.text.contains("SECRET"));

    // Link the channel to a monitor.
    let monitor = app
        .http_monitor(account, "Site", "https://example.com/")
        .await;
    let value = id.to_string();
    let linked = app
        .post(&format!("/monitors/{monitor}/channels"))
        .cookie(&owner)
        .form(&[("channel", &value)])
        .send()
        .await;
    assert!(linked.redirect().is_some(), "{}", linked.text);
    let links = app.store.monitor_channels(account, monitor).await.unwrap();
    assert_eq!(
        links.into_iter().map(|c| c.id).collect::<Vec<ChannelId>>(),
        [id]
    );

    let deleted = app
        .post(&format!("/channels/{id}/delete"))
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(deleted.redirect(), Some("/channels"));
    assert!(app.store.channels(account).await.unwrap().is_empty());
}

#[tokio::test]
async fn tokens_are_shown_once() {
    let app = app().await;
    let owner = app.setup().await;
    let created = app
        .post("/tokens")
        .cookie(&owner)
        .form(&[
            ("name", "CI"),
            ("read_only", "on"),
            ("expires_in_days", "30"),
        ])
        .send()
        .await;
    created.ok();
    let token = created.created_token();
    let list = app.get("/tokens").cookie(&owner).send().await;
    list.ok();
    assert!(list.text.contains("CI"));
    assert!(!list.text.contains(&token));
    // The token works for the API.
    let api = app
        .get("/api/v1/monitors")
        .header("authorization", &format!("Bearer {token}"))
        .send()
        .await;
    api.ok();
}

#[tokio::test]
async fn users_and_passwords() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let user = app
        .store
        .user_by_email("viewer@example.com")
        .await
        .unwrap()
        .unwrap();
    let promoted = app
        .post(&format!("/users/{}", user.id))
        .cookie(&owner)
        .form(&[
            ("email", "viewer@example.com"),
            ("role", "admin"),
            ("password", ""),
        ])
        .send()
        .await;
    assert_eq!(promoted.redirect(), Some("/users"), "{}", promoted.text);
    let user = app.store.user(user.account, user.id).await.unwrap();
    assert_eq!(user.role, Role::Admin);

    let wrong = app
        .post("/account/password")
        .cookie(&viewer)
        .form(&[
            ("current_password", "nope"),
            ("new_password", "a brand new passphrase"),
            ("confirm_password", "a brand new passphrase"),
        ])
        .send()
        .await;
    assert_eq!(wrong.status, StatusCode::UNPROCESSABLE_ENTITY);
    let mismatch = app
        .post("/account/password")
        .cookie(&viewer)
        .form(&[
            ("current_password", PASSWORD),
            ("new_password", "a brand new passphrase"),
            ("confirm_password", "something else entirely"),
        ])
        .send()
        .await;
    assert_eq!(mismatch.status, StatusCode::UNPROCESSABLE_ENTITY);
    let changed = app
        .post("/account/password")
        .cookie(&viewer)
        .form(&[
            ("current_password", PASSWORD),
            ("new_password", "a brand new passphrase"),
            ("confirm_password", "a brand new passphrase"),
        ])
        .send()
        .await;
    assert!(changed.redirect().is_some(), "{}", changed.text);
    let login = app
        .post("/login")
        .form(&[
            ("email", "viewer@example.com"),
            ("password", "a brand new passphrase"),
        ])
        .send()
        .await;
    assert_eq!(login.status, StatusCode::NO_CONTENT);

    let deleted = app
        .post(&format!("/users/{}/delete", user.id))
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(deleted.redirect(), Some("/users"), "{}", deleted.text);
    assert!(
        app.store
            .user_by_email("viewer@example.com")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn incident_notes_are_added() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Site", "https://example.com/")
        .await;
    let incident = app.incident(id).await;
    let empty = app
        .post(&format!("/incidents/{}/notes", incident.id))
        .cookie(&owner)
        .form(&[("body", "   ")])
        .send()
        .await;
    assert_eq!(empty.status, StatusCode::UNPROCESSABLE_ENTITY);
    let added = app
        .post(&format!("/incidents/{}/notes", incident.id))
        .cookie(&owner)
        .form(&[("body", "Rolled back the deploy.")])
        .send()
        .await;
    // With a fragment the browser would only scroll, and never show it.
    let back = format!("/incidents/{}", incident.id);
    assert_eq!(added.redirect(), Some(back.as_str()), "{}", added.text);
    let page = app
        .get(&format!("/incidents/{}", incident.id))
        .cookie(&owner)
        .send()
        .await;
    page.ok();
    assert!(page.text.contains("Rolled back the deploy."));
    assert!(page.text.contains(OWNER));
}

/// A new monitor alerts through the channels left ticked: every enabled one,
/// unless someone changes that.
#[tokio::test]
async fn a_new_monitor_gets_its_alert_channels() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let form = app.get("/monitors/new").cookie(&owner).send().await;
    assert!(form.ok().text.contains("No notification channels yet"));

    let ops = app.channel(account, "Ops", true).await;
    let off = app.channel(account, "Old pager", false).await;
    let other = app.other_account("other@example.com").await;
    let theirs = app.channel(other, "Theirs", true).await;
    let form = app.get("/monitors/new").cookie(&owner).send().await;
    let ticked = |id: ChannelId| format!("name=\"channel-{id}\" value=\"on\" checked");
    assert!(form.ok().text.contains(&ticked(ops)), "{}", form.text);
    assert!(form.text.contains(&format!("name=\"channel-{off}\"")));
    assert!(!form.text.contains(&ticked(off)));
    assert!(!form.text.contains("Theirs"));

    let create = async |name: &str, channels: &[ChannelId]| {
        let ticked: Vec<String> = channels.iter().map(|id| format!("channel-{id}")).collect();
        let mut fields = vec![
            ("name", name),
            ("type", "http"),
            ("interval", "60"),
            ("timeout", "10"),
            ("failure_threshold", "1"),
            ("url", "example.com"),
            ("accepted_status", "200-299"),
        ];
        fields.extend(ticked.iter().map(|field| (field.as_str(), "on")));
        let created = app.post("/monitors").cookie(&owner).form(&fields);
        let created = created.send().await;
        assert!(created.redirect().is_some(), "{}", created.text);
        let monitors = app.store.monitors(account).await.unwrap();
        let made = monitors.into_iter().find(|m| m.monitor.name == name);
        app.alerts(account, made.unwrap().monitor.id).await
    };
    assert_eq!(create("With", &[ops]).await, [ops]);
    assert!(create("Without", &[]).await.is_empty());
    assert!(create("Foreign", &[theirs]).await.is_empty());
    // One deleted while the form was open does not cost it the others.
    app.store.delete_channel(account, off).await.unwrap();
    assert_eq!(create("Late", &[ops, off]).await, [ops]);
}

#[tokio::test]
async fn a_monitor_that_alerts_nobody_says_so() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let ops = app.channel(account, "Ops", true).await;
    let off = app.channel(account, "Old pager", false).await;
    let id = app
        .http_monitor(account, "Site", "https://example.com/")
        .await;
    let save = async |channel: ChannelId| {
        let saved = app
            .post(&format!("/monitors/{id}/channels"))
            .cookie(&owner)
            .form(&[("channel", &channel.to_string())])
            .send()
            .await;
        let to = saved.redirect().unwrap().to_owned();
        assert!(!to.contains('#'), "{to}");
        // The next page shows it in its corner, once.
        let notice = saved.header("set-cookie").unwrap();
        assert!(notice.contains("Alerts%20saved."), "{notice}");
        let page = app.get(&to).cookie(&owner).send().await;
        page.ok();
        (notice.contains("Nobody%20is%20told"), page.text)
    };
    let nobody = "nobody is told when this monitor goes down";
    let page = app
        .get(&format!("/monitors/{id}"))
        .cookie(&owner)
        .send()
        .await;
    assert!(page.ok().text.contains(nobody));
    let (warned, page) = save(off).await;
    assert!(warned && page.contains(nobody), "it is disabled");
    let (warned, page) = save(ops).await;
    assert!(!warned && !page.contains(nobody));
}

/// The page brings its own news: soon while there is some to wait for, and
/// now and then otherwise.
#[tokio::test]
async fn a_monitor_page_waits_for_news() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Site", "https://example.com/")
        .await;
    let live = format!("hx-get=\"/monitors/{id}/live\"");
    let get = async |path: &str| {
        let page = app
            .get(&format!("/monitors/{id}{path}"))
            .cookie(&owner)
            .send()
            .await;
        page.ok();
        page.text
    };
    let pending = get("").await;
    assert!(pending.contains(&live) && pending.contains("every 10s"));
    assert!(pending.contains("The first check"), "{pending}");

    app.results(id, 3, false).await;
    app.incident(id).await;
    let down = get("/live").await;
    assert!(down.contains(&live) && down.contains("every 30s"));
    // What the refresh swaps in is there to be found.
    let list = down.split("hx-select-oob=\"").nth(1).unwrap();
    let list = list.split('"').next().unwrap();
    for part in list.split(',') {
        let id = format!("id=\"{}\"", part.trim_start_matches('#'));
        assert_eq!(down.matches(&id).count(), 1, "{part}");
    }

    let at = app.now();
    let up = MonitorState {
        status: Status::Up,
        consecutive_failures: 0,
        since: Some(at),
        outage_since: None,
        last_failure_at: None,
    };
    app.store.resolve_incident(id, at, &up, None).await.unwrap();
    let up = get("").await;
    assert!(up.contains(&live) && up.contains("every 60s"));

    // Deleted meanwhile: the page loads again, and says so.
    app.store.delete_monitor(account, id).await.unwrap();
    let gone = app
        .get(&format!("/monitors/{id}/live"))
        .cookie(&owner)
        .header("hx-request", "true")
        .send()
        .await;
    assert_eq!(gone.header("hx-refresh"), Some("true"));
}

/// Only a form the server filled in carries over all its values when the
/// check type changes; a new one leaves the type's defaults behind.
#[tokio::test]
async fn filled_in_forms_say_so() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Site", "https://example.com/")
        .await;
    let filled = "id=\"check-fields\" data-filled>";
    let new = app.get("/monitors/new").cookie(&owner).send().await;
    assert!(!new.ok().text.contains("data-filled"));
    let edit = format!("/monitors/{id}/edit");
    let edit = app.get(&edit).cookie(&owner).send().await;
    assert!(edit.ok().text.contains(filled));
    let refused = app
        .post("/monitors")
        .cookie(&owner)
        .form(&[("type", "http"), ("url", "example.com"), ("interval", "5")])
        .send()
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(refused.text.contains(filled));
}

/// The edit form, read back as a browser would, saves an unchanged check
/// unchanged, even a TXT value that starts with a line break.
#[tokio::test]
async fn unchanged_edit_form_keeps_the_check() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let check = Check::Dns(DnsCheck {
        name: "example.com".into(),
        record_type: DnsRecordType::Txt,
        expected_values: vec!["\nready".into(), " spaced ".into()],
    });
    let id = app.monitor(account, "TXT", check.clone()).await;
    let edit = app
        .get(&format!("/monitors/{id}/edit"))
        .cookie(&owner)
        .send()
        .await;
    edit.ok();
    // A textarea's content, as an HTML parser reads it: the first newline
    // after the start tag is dropped. The values hold no escaped characters.
    let start = edit.text.find("name=\"expected_values\"").unwrap();
    let open = edit.text[start..].find('>').unwrap() + start + 1;
    let close = edit.text[open..].find("</textarea>").unwrap() + open;
    // Parsers first turn CRLF and CR into LF; templates checked out with
    // CRLF line endings emit `\r\n` after the start tag.
    let shown = edit.text[open..close]
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let shown = shown.strip_prefix('\n').unwrap_or(&shown);
    assert!(!shown.contains('&'), "{shown}");
    // Browsers post line breaks as CRLF.
    let posted = shown.replace('\n', "\r\n");
    let saved = app
        .post(&format!("/monitors/{id}"))
        .cookie(&owner)
        .form(&[
            ("name", "Renamed"),
            ("type", "dns"),
            ("interval", "60"),
            ("timeout", "10"),
            ("failure_threshold", "1"),
            ("dns_name", "example.com"),
            ("record_type", "TXT"),
            ("expected_values", &posted),
        ])
        .send()
        .await;
    assert!(saved.redirect().is_some(), "{}", saved.text);
    let record = app.store.monitor(account, id).await.unwrap();
    assert_eq!(record.monitor.name, "Renamed");
    assert_eq!(record.monitor.check, check);
}

/// Everything wrong with a new user is said at once, in words that help.
#[tokio::test]
async fn a_user_form_marks_every_mistake() {
    let app = app().await;
    let owner = app.setup().await;
    let send = async |email: &str, password: &str| {
        let fields = [("email", email), ("password", password), ("role", "viewer")];
        let sent = app.post("/users").cookie(&owner).form(&fields);
        let sent = sent.send().await;
        assert_eq!(sent.status, StatusCode::UNPROCESSABLE_ENTITY);
        sent.text
    };
    let blank = send(" ", "").await;
    assert!(blank.contains("Enter their email address."));
    assert!(blank.contains("Choose a password for them."));
    let wrong = send("ana", "short").await;
    assert!(wrong.contains("That is not an email address."), "{wrong}");
    assert!(wrong.contains("id=\"e-email\"") && wrong.contains("id=\"e-password\""));
    assert!(wrong.contains("value=\"ana\"") && !wrong.contains("short\""));
    // On an existing user, a blank password is one to keep.
    let id = app.store.user_by_email(OWNER).await.unwrap().unwrap().id;
    let edit = app.post(&format!("/users/{id}")).cookie(&owner);
    let edit = edit.form(&[("email", "ana"), ("password", ""), ("role", "owner")]);
    let edit = edit.send().await.text;
    assert!(edit.contains("id=\"e-email\"") && !edit.contains("id=\"e-password\""));
}

/// In the words of the field's own label, all at once.
#[tokio::test]
async fn an_empty_server_or_domain_says_what_to_enter() {
    let app = app().await;
    let owner = app.setup().await;
    let server = ("e-host", "Enter the server, such as example.com.");
    let domain = ("e-dns_name", "Enter the domain, such as example.com.");
    for (kind, (id, words)) in [("tcp", server), ("tls", server), ("dns", domain)] {
        let sent = app.post("/monitors").cookie(&owner);
        let sent = sent.form(&[("type", kind), ("name", "Database"), ("port", "")]);
        let html = sent.send().await.text;
        assert!(
            html.contains(&format!("id=\"{id}\">{words}<")),
            "{kind}: {html}"
        );
        assert_eq!(html.contains("id=\"e-port\""), kind != "dns", "{kind}");
    }
}

#[tokio::test]
async fn an_address_that_is_none_says_what_one_looks_like() {
    let app = app().await;
    let owner = app.setup().await;
    for (url, words) in [
        ("", "Enter the address, such as example.com."),
        ("http://", "That is not a web address."),
    ] {
        let sent = app.post("/monitors").cookie(&owner);
        let sent = sent.form(&[("type", "http"), ("url", url)]).send().await;
        assert_eq!(sent.status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(sent.text.contains(words), "{url}: {}", sent.text);
    }
}

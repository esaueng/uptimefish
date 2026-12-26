//! Groups and tags, maintenance windows, status-page sections and email
//! subscriptions, through the pages.

use axum::http::StatusCode;
use uptimefish_core::{MonitorState, Status, Timestamp};
use uptimefish_storage::{
    BarWindow, MaintenanceFilter, MaintenanceInput, Page, SectionInput, StatusPageMonitor,
};

use crate::harness::{OWNER, app, app_with, link};

/// `2026-01-01T00:00` plus `minutes`, as a `datetime-local` value.
fn local(minutes: i64) -> String {
    format!("2026-01-01T{:02}:{:02}", minutes / 60, minutes % 60)
}

#[tokio::test]
async fn the_monitor_form_sets_its_group_and_tags() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let created = app
        .post("/monitors")
        .cookie(&owner)
        .form(&[
            ("name", "Checkout"),
            ("type", "http"),
            ("url", "https://shop.example/"),
            ("method", "GET"),
            ("interval", "60"),
            ("timeout", "10"),
            ("failure_threshold", "1"),
            ("accepted_status", "200-299"),
            ("group", " Storefront "),
            ("tags", "prod, eu, Prod"),
        ])
        .send()
        .await;
    let location = created.redirect().expect("saved").to_owned();
    let groups = app.store.groups(account).await.unwrap();
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].name, "Storefront");
    let tags: Vec<String> = app
        .store
        .tags(account)
        .await
        .unwrap()
        .into_iter()
        .map(|t| t.name)
        .collect();
    assert_eq!(tags, ["eu", "prod"]);

    let edit = app
        .get(&format!("{location}/edit"))
        .cookie(&owner)
        .send()
        .await;
    edit.ok();
    assert!(edit.text.contains("value=\"Storefront\""));
    assert!(edit.text.contains("value=\"eu, prod\""));
    let page = app.get(&location).cookie(&owner).send().await;
    assert!(page.text.contains("Storefront"));

    // Grouped on the dashboard, and filterable by tag.
    let other = app
        .http_monitor(account, "Untagged", "https://other.example/")
        .await;
    let dashboard = app.get("/").cookie(&owner).send().await;
    dashboard.ok();
    assert!(
        dashboard
            .text
            .contains("<span class=\"gname\">Storefront</span>")
    );
    assert!(
        dashboard
            .text
            .contains("<span class=\"gname\">Ungrouped</span>")
    );
    let tagged = app.get("/?tag=prod").cookie(&owner).send().await;
    assert!(tagged.text.contains(">Checkout<"));
    assert!(!tagged.text.contains(">Untagged<"));

    // Too many tags is a field error, and nothing changes.
    let many: Vec<String> = (0..21).map(|n| format!("t{n}")).collect();
    let refused = app
        .post(&location)
        .cookie(&owner)
        .form(&[
            ("name", "Checkout"),
            ("type", "http"),
            ("url", "https://shop.example/"),
            ("method", "GET"),
            ("interval", "60"),
            ("timeout", "10"),
            ("failure_threshold", "1"),
            ("accepted_status", "200-299"),
            ("tags", &many.join(",")),
        ])
        .send()
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(app.store.tags(account).await.unwrap().len(), 2);

    // Bulk: move the untagged monitor into the group and tag it.
    let group = groups[0].id.get();
    let prod = app.store.tags(account).await.unwrap()[1].id.get();
    for (action, said) in [
        (
            format!("group:{group}"),
            "good.Moved%20Untagged%20to%20the%20group.",
        ),
        (format!("tag:{prod}"), "good.Tagged%20Untagged."),
    ] {
        let moved = app
            .post("/monitors/bulk")
            .cookie(&owner)
            .form(&[("id", &other.get().to_string()), ("action", &action)])
            .send()
            .await;
        assert_eq!(moved.redirect(), Some("/"), "{}", moved.text);
        let notice = moved.header("set-cookie").unwrap();
        assert!(notice.contains(said), "{notice}");
    }
    let record = app.store.monitor(account, other).await.unwrap();
    assert_eq!(record.group, Some(groups[0].id));
    assert!(
        app.store
            .monitor_tags(account)
            .await
            .unwrap()
            .contains(&(other, groups_tag(&app, account, "prod").await))
    );
    // A tag of another account is not found, and changes nothing.
    let stranger = app.other_account("someone@other.example").await;
    let foreign = app
        .store
        .create_tag(stranger, "theirs", app.now())
        .await
        .unwrap();
    let refused = app
        .post("/monitors/bulk")
        .cookie(&owner)
        .form(&[
            ("id", &other.get().to_string()),
            ("action", &format!("tag:{}", foreign.id.get())),
        ])
        .send()
        .await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);
}

async fn groups_tag(
    app: &crate::harness::App,
    account: uptimefish_storage::AccountId,
    name: &str,
) -> uptimefish_storage::TagId {
    app.store
        .tags(account)
        .await
        .unwrap()
        .into_iter()
        .find(|t| t.name == name)
        .unwrap()
        .id
}

#[tokio::test]
async fn maintenance_windows_are_scheduled_shown_and_ended() {
    let app = app().await;
    let owner = app.setup().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    let account = app.account_of(OWNER).await;
    let db = app
        .http_monitor(account, "Database", "https://db.example/")
        .await;
    let web = app
        .http_monitor(account, "Website", "https://www.example/")
        .await;

    // Ends before it starts: the form says so.
    let backwards = app
        .post("/maintenance")
        .cookie(&owner)
        .form(&[
            ("title", "Upgrade"),
            ("starts_at", &local(60)),
            ("ends_at", &local(30)),
            ("monitor", &db.get().to_string()),
        ])
        .send()
        .await;
    assert_eq!(backwards.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(backwards.text.contains("must end after it starts"));

    // Under a minute: the API's error is shown on the form.
    let short = app
        .post("/maintenance")
        .cookie(&owner)
        .form(&[
            ("title", "Upgrade"),
            ("starts_at", "2026-01-01T01:00:00"),
            ("ends_at", "2026-01-01T01:00:30"),
            ("monitor", &db.get().to_string()),
        ])
        .send()
        .await;
    assert_eq!(short.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        short.text.contains("must last at least 1 minute"),
        "{}",
        short.text
    );

    // Now until an hour from now, covering the database only.
    let saved = app
        .post("/maintenance")
        .cookie(&owner)
        .form(&[
            ("title", "Database upgrade"),
            ("description", "Writes pause."),
            ("starts_at", &local(0)),
            ("ends_at", &local(60)),
            ("monitor", &db.get().to_string()),
        ])
        .send()
        .await;
    assert_eq!(saved.redirect(), Some("/maintenance"), "{}", saved.text);
    let windows = app
        .store
        .maintenance_windows(account, MaintenanceFilter::All, Page::first(10))
        .await
        .unwrap();
    assert_eq!(windows.len(), 1);
    assert_eq!(windows[0].monitors, vec![db]);
    assert_eq!(
        windows[0].starts_at,
        Timestamp::from_unix_millis(crate::harness::START)
    );
    let id = windows[0].id.get();

    let list = app.get("/maintenance").cookie(&owner).send().await;
    list.ok();
    assert!(list.text.contains("Database upgrade") && list.text.contains("In progress"));
    assert!(list.text.contains("End now"));
    let monitor = app
        .get(&format!("/monitors/{}", db.get()))
        .cookie(&owner)
        .send()
        .await;
    assert!(monitor.text.contains("In maintenance"));
    let dashboard = app.get("/").cookie(&owner).send().await;
    assert!(dashboard.text.contains("dot-maint"));
    let only = app.get("/?status=maint").cookie(&owner).send().await;
    assert!(only.text.contains(">Database<") && !only.text.contains(">Website<"));
    let _ = web;

    // Viewers see the list but cannot change it.
    let seen = app.get("/maintenance").cookie(&viewer).send().await;
    seen.ok();
    assert!(!seen.text.contains("Schedule maintenance"));
    for path in [
        "/maintenance".to_owned(),
        format!("/maintenance/{id}/end"),
        format!("/maintenance/{id}/delete"),
    ] {
        let refused = app
            .post(&path)
            .cookie(&viewer)
            .form(&[("title", "x")])
            .send()
            .await;
        assert_eq!(refused.status, StatusCode::FORBIDDEN, "{path}");
    }
    // A plain cross-site form post is refused before anything runs.
    let forged = app
        .post(&format!("/maintenance/{id}/delete"))
        .cookie(&owner)
        .plain()
        .send()
        .await;
    assert_eq!(forged.status, StatusCode::FORBIDDEN);

    // Another account's window is not found.
    let stranger = app.other_account("someone@other.example").await;
    let theirs = app
        .store
        .create_maintenance(
            stranger,
            &MaintenanceInput {
                title: "Their window".into(),
                description: String::new(),
                starts_at: app.now(),
                ends_at: Timestamp::from_unix_millis(app.now().as_unix_millis() + 60_000),
                monitors: vec![],
            },
            app.now(),
        )
        .await
        .unwrap();
    let hidden = app
        .get(&format!("/maintenance/{}/edit", theirs.id.get()))
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(hidden.status, StatusCode::NOT_FOUND);
    assert!(!list.text.contains("Their window"));

    // End it, then delete it.
    app.clock.advance(std::time::Duration::from_secs(600));
    let ended = app
        .post(&format!("/maintenance/{id}/end"))
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(ended.redirect(), Some("/maintenance"), "{}", ended.text);
    let list = app.get("/maintenance").cookie(&owner).send().await;
    assert!(list.text.contains("Completed"));
    let deleted = app
        .post(&format!("/maintenance/{id}/delete"))
        .cookie(&owner)
        .send()
        .await;
    assert_eq!(deleted.redirect(), Some("/maintenance"));
    assert!(
        app.store
            .maintenance_windows(account, MaintenanceFilter::All, Page::first(10))
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn the_status_page_editor_arranges_sections() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let api = app
        .http_monitor(account, "API", "https://api.example/")
        .await;
    let site = app
        .http_monitor(account, "Website", "https://www.example/")
        .await;
    let (api, site) = (api.get().to_string(), site.get().to_string());
    let fields = |op: Option<&str>| {
        let mut fields = vec![
            ("slug", "acme".to_owned()),
            ("title", "Acme".to_owned()),
            ("published", "on".to_owned()),
            ("bar_window", "24h".to_owned()),
            ("subscriptions_enabled", "on".to_owned()),
            ("section_name_1", "Services".to_owned()),
            ("section_name_2", "Websites".to_owned()),
            (format!("listed_{api}").leak(), "on".to_owned()),
            (format!("section_{api}").leak(), "1".to_owned()),
            (format!("listed_{site}").leak(), "on".to_owned()),
            (format!("section_{site}").leak(), "2".to_owned()),
            (
                format!("display_name_{site}").leak(),
                "Our website".to_owned(),
            ),
        ];
        if let Some(op) = op {
            fields.push(("op", op.to_owned()));
        }
        fields
    };
    let as_refs =
        |fields: &[(&'static str, String)]| -> Vec<(&'static str, String)> { fields.to_vec() };

    // A layout button shows the form again and saves nothing.
    let moved = as_refs(&fields(Some("up:2")));
    let pairs: Vec<(&str, &str)> = moved.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let shown = app
        .post("/status-pages")
        .cookie(&owner)
        .form(&pairs)
        .send()
        .await;
    shown.ok();
    let websites = shown.text.find("value=\"Websites\"").unwrap();
    let services = shown.text.find("value=\"Services\"").unwrap();
    assert!(websites < services, "moved up");
    // The page stays where it was scrolled, and the button keeps the focus.
    assert_eq!(shown.header("hx-reswap"), Some("innerHTML show:none"));
    assert!(shown.text.contains("id=\"section-up-2\""));
    assert!(app.store.status_pages(account).await.unwrap().is_empty());

    let saved = fields(None);
    let pairs: Vec<(&str, &str)> = saved.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let created = app
        .post("/status-pages")
        .cookie(&owner)
        .form(&pairs)
        .send()
        .await;
    assert_eq!(
        created.redirect(),
        Some("/status-pages"),
        "{}",
        created.text
    );
    let page = app
        .store
        .status_page_by_slug("acme")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(page.bar_window, BarWindow::Hours24);
    assert!(page.subscriptions_enabled);
    let sections = app
        .store
        .status_page_sections(account, page.id)
        .await
        .unwrap();
    let names: Vec<&str> = sections.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["Services", "Websites"]);

    let edit = app
        .get(&format!("/status-pages/{}/edit", page.id.get()))
        .cookie(&owner)
        .send()
        .await;
    edit.ok();
    assert!(edit.text.contains("value=\"Websites\""));
    assert!(edit.text.contains("value=\"24h\" checked"));

    // Uptime bars that are neither 24h nor 90d are a field error, not
    // a silent switch to the default; the page keeps its bars.
    let mut bad = fields(None);
    for (key, value) in &mut bad {
        if *key == "bar_window" {
            *value = "90".to_owned();
        }
    }
    let pairs: Vec<(&str, &str)> = bad.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let refused = app
        .post(&format!("/status-pages/{}", page.id.get()))
        .cookie(&owner)
        .form(&pairs)
        .send()
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        refused
            .text
            .contains("Choose the last 24 hours or the last 90 days.")
    );
    assert!(refused.text.contains("value=\"24h\" checked"));
    bad.push(("op", "add".to_owned()));
    let pairs: Vec<(&str, &str)> = bad.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let shown = app
        .post(&format!("/status-pages/{}", page.id.get()))
        .cookie(&owner)
        .form(&pairs)
        .send()
        .await;
    shown.ok();
    assert!(
        shown
            .text
            .contains("Choose the last 24 hours or the last 90 days.")
    );
    let kept = app
        .store
        .status_page_by_slug("acme")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kept.bar_window, BarWindow::Hours24);

    let public = app.get("/status/acme").send().await;
    public.ok();
    assert!(public.text.contains("<span>Services</span>"));
    assert!(public.text.contains("Our website"));
    assert!(!public.text.contains(">Website<"));
    assert_eq!(
        public.text.matches("<li class=\"q-").count(),
        48,
        "24 per monitor"
    );
    assert!(public.text.contains("Get notified"));
}

#[tokio::test]
async fn a_full_page_says_it_is_not_taking_subscribers() {
    let app = app_with(|config| config.limits.max_subscribers = Some(0)).await;
    let _owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let api = app
        .http_monitor(account, "API", "https://api.example/")
        .await;
    app.page(account, "acme", true, None, &[(api, None)]).await;
    let page = app
        .store
        .status_page_by_slug("acme")
        .await
        .unwrap()
        .unwrap();
    let input = uptimefish_storage::StatusPageInput {
        slug: page.slug.clone(),
        title: page.title.clone(),
        description: page.description.clone(),
        published: true,
        custom_hostname: None,
        bar_window: Some(page.bar_window),
        subscriptions_enabled: Some(true),
        use_theme: None,
    };
    app.store
        .update_status_page(account, page.id, &input, app.now())
        .await
        .unwrap();

    let full = app
        .post("/status/acme/subscribe")
        .plain()
        .form(&[("email", "reader@example.net")])
        .send()
        .await;
    assert_eq!(full.status, StatusCode::FORBIDDEN);
    assert!(full.text.contains("Not taking new subscribers"));
    assert!(full.text.contains("/status/acme"), "links back to the page");
}

#[tokio::test]
async fn visitors_subscribe_confirm_and_unsubscribe() {
    let app = app().await;
    let _owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let api = app
        .http_monitor(account, "API", "https://api.example/")
        .await;
    app.page(account, "acme", true, None, &[(api, None)]).await;
    let page = app
        .store
        .status_page_by_slug("acme")
        .await
        .unwrap()
        .unwrap();

    // Off by default: no form, and posting is refused.
    let public = app.get("/status/acme").send().await;
    assert!(!public.text.contains("Get notified"));
    let off = app
        .post("/status/acme/subscribe")
        .plain()
        .form(&[("email", "reader@example.net")])
        .send()
        .await;
    assert_eq!(off.status, StatusCode::FORBIDDEN);

    let mut input = uptimefish_storage::StatusPageInput {
        slug: page.slug.clone(),
        title: page.title.clone(),
        description: page.description.clone(),
        published: true,
        custom_hostname: None,
        bar_window: Some(page.bar_window),
        subscriptions_enabled: Some(true),
        use_theme: None,
    };
    app.store
        .update_status_page(account, page.id, &input, app.now())
        .await
        .unwrap();
    let public = app.get("/status/acme").send().await;
    assert!(public.text.contains("action=\"/status/acme/subscribe\""));

    // A plain form post, as the public page sends: no session, no htmx.
    let asked = app
        .post("/status/acme/subscribe")
        .plain()
        .form(&[("email", "reader@example.net")])
        .send()
        .await;
    asked.ok();
    assert!(asked.text.contains("Check your inbox"));
    let bad = app
        .post("/status/acme/subscribe")
        .plain()
        .form(&[("email", "not an address")])
        .send()
        .await;
    assert_eq!(bad.status, StatusCode::UNPROCESSABLE_ENTITY);

    let mail = app.outbox.wait_for(1).await;
    assert!(mail.contains("reader@example.net"));
    let confirm = link(&mail, "subscriptions/confirm/");
    // Opening the link only shows a button.
    let shown = app.get(&confirm).send().await;
    shown.ok();
    assert!(shown.text.contains("Confirm subscription"));
    let subscribers = || async {
        app.store
            .page_subscribers(account, page.id, Page::first(10))
            .await
            .unwrap()
    };
    assert!(!subscribers().await[0].is_confirmed());
    let confirmed = app.post(&confirm).plain().send().await;
    confirmed.ok();
    assert!(confirmed.text.contains("You are subscribed"));
    assert!(subscribers().await[0].is_confirmed());

    // Forged or truncated links do nothing.
    // Change the last character, whatever it is, so the link always differs.
    let (head, last) = confirm.split_at(confirm.len() - 1);
    let forged = format!("{head}{}", if last == "0" { '1' } else { '0' });
    let refused = app.post(&forged).plain().send().await;
    assert_eq!(refused.status, StatusCode::BAD_REQUEST);
    assert!(refused.text.contains("This link does not work"));

    // Unsubscribe with a link signed like the engine's.
    let subscriber = subscribers().await.remove(0);
    let secret = app
        .store
        .server_secret(uptimefish_notify::SUBSCRIBER_LINK_SECRET, &[7; 32])
        .await
        .unwrap();
    let token = uptimefish_notify::LinkSigner::new(&secret).sign(
        uptimefish_notify::LinkPurpose::Unsubscribe,
        subscriber.id.get(),
        &subscriber.token_nonce,
        None,
    );
    let path = format!("/subscriptions/unsubscribe/{token}");
    let shown = app.get(&path).send().await;
    shown.ok();
    assert_eq!(subscribers().await.len(), 1, "a GET changes nothing");
    let gone = app.post(&path).plain().send().await;
    gone.ok();
    assert!(gone.text.contains("You are unsubscribed"));
    assert!(subscribers().await.is_empty());

    // Unpublished pages take no subscriptions.
    input.published = false;
    app.store
        .update_status_page(account, page.id, &input, app.now())
        .await
        .unwrap();
    let hidden = app
        .post("/status/acme/subscribe")
        .plain()
        .form(&[("email", "late@example.net")])
        .send()
        .await;
    assert_eq!(hidden.status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn status_pages_show_their_sections_and_maintenance_only() {
    let app = app().await;
    let _owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let api = app
        .http_monitor(account, "Internal name", "https://secret.internal/")
        .await;
    let unlisted = app
        .http_monitor(account, "Unlisted", "https://unlisted.internal/")
        .await;
    app.results(api, 10, true).await;
    let checkout = app
        .http_monitor(account, "Checkout", "https://checkout.internal/")
        .await;
    app.results(checkout, 5, false).await;
    app.store
        .save_state(
            checkout,
            &MonitorState {
                status: Status::Down,
                consecutive_failures: 5,
                since: Some(app.now()),
                outage_since: Some(app.now()),
                last_failure_at: Some(app.now()),
            },
        )
        .await
        .unwrap();
    app.page(account, "acme", true, None, &[]).await;
    let page = app
        .store
        .status_page_by_slug("acme")
        .await
        .unwrap()
        .unwrap();
    app.store
        .set_status_page_sections(
            account,
            page.id,
            &[SectionInput {
                name: "Platform".into(),
                monitors: vec![
                    StatusPageMonitor {
                        monitor: api,
                        display_name: Some("Public API".into()),
                    },
                    StatusPageMonitor {
                        monitor: checkout,
                        display_name: None,
                    },
                ],
            }],
        )
        .await
        .unwrap();
    let soon =
        |minutes: i64| Timestamp::from_unix_millis(app.now().as_unix_millis() + minutes * 60_000);
    // One window covers a listed monitor, one an unlisted monitor only.
    for (title, monitor) in [("Listed work", api), ("Unlisted work", unlisted)] {
        app.store
            .create_maintenance(
                account,
                &MaintenanceInput {
                    title: title.into(),
                    description: String::new(),
                    starts_at: soon(60),
                    ends_at: soon(120),
                    monitors: vec![monitor],
                },
                app.now(),
            )
            .await
            .unwrap();
    }
    let stranger = app.other_account("someone@other.example").await;
    app.store
        .create_maintenance(
            stranger,
            &MaintenanceInput {
                title: "Other account work".into(),
                description: String::new(),
                starts_at: soon(60),
                ends_at: soon(120),
                monitors: vec![],
            },
            app.now(),
        )
        .await
        .unwrap();

    let public = app.get("/status/acme").send().await;
    public.ok();
    assert!(public.text.contains("<span>Platform</span>"));
    // The section's summary names what is down before what is up.
    assert!(
        public
            .text
            .contains(r#"<span class="sp-count"><span class="t-down">1 down</span> · 0 up</span>"#),
        "{}",
        public.text
    );
    assert!(public.text.contains("Public API"));
    assert!(public.text.contains("Scheduled maintenance"));
    assert!(public.text.contains("Listed work"));
    for hidden in [
        "Internal name",
        "secret.internal",
        "Unlisted",
        "Other account work",
    ] {
        assert!(!public.text.contains(hidden), "{hidden}");
    }
}

/// The fields of a valid HTTP monitor form, plus `extra`.
fn monitor_fields<'a>(name: &'a str, extra: &[(&'a str, &'a str)]) -> Vec<(&'a str, &'a str)> {
    let mut fields = vec![
        ("name", name),
        ("type", "http"),
        ("url", "https://shop.example/"),
        ("method", "GET"),
        ("interval", "60"),
        ("timeout", "10"),
        ("failure_threshold", "1"),
        ("accepted_status", "200-299"),
    ];
    fields.extend_from_slice(extra);
    fields
}

#[tokio::test]
async fn a_full_account_refuses_new_labels_before_saving() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    for n in 0..uptimefish_storage::MAX_LABELS {
        app.store
            .create_tag(account, &format!("tag{n}"), app.now())
            .await
            .unwrap();
    }
    let refused = app
        .post("/monitors")
        .cookie(&owner)
        .form(&monitor_fields("Checkout", &[("tags", "brand-new")]))
        .send()
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(
        refused.text.contains("already has 500 tags"),
        "{}",
        refused.text
    );
    assert!(
        app.store.monitors(account).await.unwrap().is_empty(),
        "nothing saved"
    );
    // Existing tags still work.
    let created = app
        .post("/monitors")
        .cookie(&owner)
        .form(&monitor_fields("Checkout", &[("tags", "TAG7")]))
        .send()
        .await;
    assert!(created.redirect().is_some(), "{}", created.text);
}

#[tokio::test]
async fn editing_other_fields_keeps_a_tag_with_a_comma() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let monitor = app
        .http_monitor(account, "Checkout", "https://shop.example/")
        .await;
    let tag = app
        .store
        .create_tag(account, "East, West", app.now())
        .await
        .unwrap();
    app.store
        .set_monitor_tags(account, monitor, &[tag.id])
        .await
        .unwrap();
    let path = format!("/monitors/{}", monitor.get());
    let edit = app.get(&format!("{path}/edit")).cookie(&owner).send().await;
    assert!(edit.text.contains("value=\"East, West\""));
    let saved = app
        .post(&path)
        .cookie(&owner)
        .form(&monitor_fields(
            "Checkout renamed",
            &[("tags", "East, West")],
        ))
        .send()
        .await;
    assert!(saved.redirect().is_some(), "{}", saved.text);
    assert_eq!(
        app.store.monitor_tags(account).await.unwrap(),
        vec![(monitor, tag.id)]
    );
    assert_eq!(app.store.tags(account).await.unwrap().len(), 1, "not split");
}

#[tokio::test]
async fn unknown_monitors_on_a_form_change_nothing() {
    let app = app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let mine = app
        .http_monitor(account, "Mine", "https://mine.example/")
        .await;
    let stranger = app.other_account("someone@other.example").await;
    let theirs = app
        .http_monitor(stranger, "Theirs", "https://theirs.example/")
        .await;
    let (mine_id, theirs_id) = (mine.get().to_string(), theirs.get().to_string());

    let refused = app
        .post("/maintenance")
        .cookie(&owner)
        .form(&[
            ("title", "Upgrade"),
            ("starts_at", &local(0)),
            ("ends_at", &local(60)),
            ("monitor", &mine_id),
            ("monitor", &theirs_id),
        ])
        .send()
        .await;
    assert_eq!(refused.status, StatusCode::UNPROCESSABLE_ENTITY);
    assert!(refused.text.contains("no longer exists"));
    assert!(
        app.store
            .maintenance_windows(account, MaintenanceFilter::All, Page::first(10))
            .await
            .unwrap()
            .is_empty()
    );

    // An unpublished page listing a monitor: a refused save publishes
    // nothing and keeps the layout.
    app.page(account, "acme", false, None, &[(mine, None)])
        .await;
    let page = app
        .store
        .status_page_by_slug("acme")
        .await
        .unwrap()
        .unwrap();
    let long = "x".repeat(201);
    let listed_theirs = format!("listed_{theirs_id}");
    let path = format!("/status-pages/{}", page.id.get());
    // A layout button saves nothing, but says the monitor is dropped.
    let shown = app
        .post(&path)
        .cookie(&owner)
        .form(&[
            ("slug", "acme"),
            ("title", "Acme"),
            (listed_theirs.as_str(), "on"),
            ("op", "add"),
        ])
        .send()
        .await;
    shown.ok();
    assert!(shown.text.contains("no longer exists"));
    for fields in [
        vec![
            ("slug", "acme"),
            ("title", "Acme"),
            ("published", "on"),
            (listed_theirs.as_str(), "on"),
        ],
        vec![
            ("slug", "acme"),
            ("title", "Acme"),
            ("published", "on"),
            ("section_name_1", long.as_str()),
        ],
    ] {
        let refused = app.post(&path).cookie(&owner).form(&fields).send().await;
        assert_eq!(
            refused.status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{fields:?}"
        );
    }
    let page = app
        .store
        .status_page_by_slug("acme")
        .await
        .unwrap()
        .unwrap();
    assert!(!page.published);
    let sections = app
        .store
        .status_page_sections(account, page.id)
        .await
        .unwrap();
    assert_eq!(sections[0].monitors[0].monitor, mine);
}

/// Labels are made after the monitor is saved, so a monitor the API
/// refuses leaves no new group or tag behind.
#[tokio::test]
async fn a_refused_monitor_leaves_no_labels() {
    let app = crate::harness::app_with(|config| config.limits.max_monitors = Some(1)).await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    app.http_monitor(account, "First", "https://first.example/")
        .await;
    let refused = app
        .post("/monitors")
        .cookie(&owner)
        .form(&monitor_fields(
            "Second",
            &[("group", "Storefront"), ("tags", "prod")],
        ))
        .send()
        .await;
    assert_eq!(
        refused.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        refused.text
    );
    assert!(app.store.groups(account).await.unwrap().is_empty());
    assert!(app.store.tags(account).await.unwrap().is_empty());
}

/// A save whose group or tags could not be applied lands on the monitor's
/// page with a visible warning, not only a log line.
#[tokio::test]
async fn a_monitor_page_warns_when_its_labels_were_not_applied() {
    let app = crate::harness::app().await;
    let owner = app.setup().await;
    let account = app.account_of(OWNER).await;
    let id = app
        .http_monitor(account, "Shop", "https://shop.example/")
        .await;
    let plain = app
        .get(&format!("/monitors/{}", id.get()))
        .cookie(&owner)
        .send()
        .await;
    assert!(!plain.ok().text.contains("could not be applied"));
    let flagged = app
        .get(&format!("/monitors/{}?labels=failed", id.get()))
        .cookie(&owner)
        .send()
        .await;
    assert!(
        flagged.ok().text.contains("could not be applied"),
        "{}",
        flagged.text
    );
}

/// A section whose monitors are all being worked on is not headed "0 up".
#[tokio::test]
async fn a_public_section_in_maintenance_says_so() {
    let app = app().await;
    app.setup().await;
    let account = app.account_of(OWNER).await;
    let mut monitors = Vec::new();
    for name in ["API", "Site"] {
        let id = app
            .http_monitor(account, name, "https://api.internal/")
            .await;
        let state = MonitorState {
            status: Status::Up,
            consecutive_failures: 0,
            since: Some(app.now()),
            outage_since: None,
            last_failure_at: None,
        };
        app.store.save_state(id, &state).await.unwrap();
        monitors.push(StatusPageMonitor {
            monitor: id,
            display_name: None,
        });
    }
    let window = MaintenanceInput {
        title: "Upgrade".into(),
        description: String::new(),
        starts_at: Timestamp::from_unix_millis(app.now().as_unix_millis() - 60_000),
        ends_at: Timestamp::from_unix_millis(app.now().as_unix_millis() + 3_600_000),
        monitors: vec![monitors[0].monitor],
    };
    app.store
        .create_maintenance(account, &window, app.now())
        .await
        .unwrap();
    for (slug, listed, words) in [
        ("one", 1, ">1 in maintenance</span>"),
        ("both", 2, ">1 in maintenance · 1 up</span>"),
    ] {
        app.page(account, slug, true, None, &[]).await;
        let page = app.store.status_page_by_slug(slug).await.unwrap().unwrap();
        let section = SectionInput {
            name: "Platform".into(),
            monitors: monitors[..listed].to_vec(),
        };
        app.store
            .set_status_page_sections(account, page.id, &[section])
            .await
            .unwrap();
        let public = app.get(&format!("/status/{slug}")).send().await;
        let words = format!("<span class=\"sp-count\"{words}");
        assert!(public.ok().text.contains(&words), "{slug}: {}", public.text);
    }
}

//! Status-page sections, the public page and email subscriptions.

use std::time::Duration;

use axum::http::{StatusCode, header};
use serde_json::json;
use uptimefish_api::{EmailPauses, Pause};
use uptimefish_core::Timestamp;
use uptimefish_storage::SubscriberId;

use crate::harness::{App, Auth, Mailbox, START, app, app_with_mail, app_with_pauses};

const HOUR: i64 = 3_600_000;

/// A published page with subscriptions on, listing two monitors in two
/// sections. Returns its id and the monitors.
async fn page(app: &App, owner: &Auth) -> (u64, u64, u64) {
    let api = app.monitor(owner, "internal-api-7").await;
    let web = app.monitor(owner, "web").await;
    let created = app
        .post("/api/v1/status-pages")
        .auth(owner)
        .json(json!({
            "slug": "acme",
            "title": "Acme",
            "published": true,
            "subscriptions_enabled": true,
            "sections": [
                { "name": "APIs", "monitors": [{ "monitor": api, "display_name": "Public API" }] },
                { "name": "Sites", "monitors": [{ "monitor": web }] }
            ]
        }))
        .send()
        .await;
    created.expect(StatusCode::CREATED, "");
    (created.body["id"].as_u64().unwrap(), api, web)
}

/// The token in the first link under `path` in an email.
fn token(message: &str, path: &str) -> String {
    let at = message.find(path).expect(message) + path.len();
    message[at..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '.')
        .collect()
}

async fn subscribe(app: &App, email: &str, ip: &str) -> crate::harness::Response {
    app.post("/api/v1/public/status-pages/acme/subscribe")
        .no_csrf()
        .client_ip(ip)
        .json(json!({ "email": email }))
        .send()
        .await
}

#[tokio::test]
async fn sections_and_settings_round_trip() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let (id, api, web) = page(&app, &owner).await;
    let shown = app
        .get(&format!("/api/v1/status-pages/{id}"))
        .auth(&owner)
        .send()
        .await;
    let body = &shown.body;
    assert_eq!(body["bar_window"], "24h", "new pages show 24 hours");
    assert_eq!(body["subscriptions_enabled"], true);
    assert_eq!(
        body["subscriptions_available"], false,
        "the server cannot send email"
    );
    assert_eq!(body["sections"][0]["name"], "APIs");
    assert_eq!(
        body["sections"][1]["monitors"],
        json!([{ "monitor": web, "display_name": null }])
    );
    assert_eq!(
        body["monitors"],
        json!([
            { "monitor": api, "display_name": "Public API" },
            { "monitor": web, "display_name": null }
        ]),
        "flattened for older clients"
    );

    // A flat update keeps the settings and makes one section.
    let updated = app
        .put(&format!("/api/v1/status-pages/{id}"))
        .auth(&owner)
        .json(json!({ "slug": "acme", "title": "Acme", "monitors": [{ "monitor": web }] }))
        .send()
        .await;
    updated.expect(StatusCode::OK, "");
    assert_eq!(updated.body["bar_window"], "24h");
    assert_eq!(updated.body["subscriptions_enabled"], true);
    assert_eq!(updated.body["sections"].as_array().unwrap().len(), 1);
    assert_eq!(updated.body["sections"][0]["name"], "APIs");

    app.put(&format!("/api/v1/status-pages/{id}"))
        .auth(&owner)
        .json(json!({
            "slug": "acme",
            "title": "Acme",
            "monitors": [{ "monitor": web }],
            "sections": []
        }))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    app.put(&format!("/api/v1/status-pages/{id}"))
        .auth(&owner)
        .json(json!({
            "slug": "acme",
            "title": "Acme",
            "sections": [
                { "name": "A", "monitors": [{ "monitor": web }] },
                { "name": "B", "monitors": [{ "monitor": web }] }
            ]
        }))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    let ninety = app
        .put(&format!("/api/v1/status-pages/{id}"))
        .auth(&owner)
        .json(json!({ "slug": "acme", "title": "Acme", "bar_window": "90d", "subscriptions_enabled": false }))
        .send()
        .await;
    assert_eq!(ninety.body["bar_window"], "90d");
    assert_eq!(ninety.body["subscriptions_enabled"], false);
}

/// Pages once had a choice of looks. Clients that still send `look` get no
/// error, whatever it says, and no answer carries it.
#[tokio::test]
async fn a_pages_old_look_is_ignored() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let created = app
        .post("/api/v1/status-pages")
        .auth(&owner)
        .json(json!({ "slug": "acme", "title": "Acme", "look": "plain" }))
        .send()
        .await;
    created.expect(StatusCode::CREATED, "");
    assert_eq!(created.body.get("look"), None);
    let path = format!("/api/v1/status-pages/{}", created.body["id"]);
    for look in [json!("fish"), json!("plain"), json!("Fish"), json!(null)] {
        let updated = app
            .put(&path)
            .auth(&owner)
            .json(json!({ "slug": "acme", "title": "Acme", "look": look }))
            .send()
            .await;
        updated.expect(StatusCode::OK, "");
        assert_eq!(updated.body.get("look"), None, "{look}");
    }
    // Other unknown fields are still refused.
    app.put(&path)
        .auth(&owner)
        .json(json!({ "slug": "acme", "title": "Acme", "looks": "fish" }))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid_body");
}

#[tokio::test]
async fn a_rejected_layout_changes_nothing() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let web = app.monitor(&owner, "web").await;
    let long = "x".repeat(201);
    let bad = |published: bool| {
        json!({
            "slug": "acme",
            "title": "Acme",
            "published": published,
            "sections": [{ "name": long, "monitors": [{ "monitor": web }] }]
        })
    };

    // Creating: no page is left behind.
    app.post("/api/v1/status-pages")
        .auth(&owner)
        .json(bad(true))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    let listed = app.get("/api/v1/status-pages").auth(&owner).send().await;
    assert_eq!(listed.body["items"], json!([]));

    // Updating: the page stays private.
    let created = app
        .post("/api/v1/status-pages")
        .auth(&owner)
        .json(json!({ "slug": "acme", "title": "Acme", "monitors": [{ "monitor": web }] }))
        .send()
        .await;
    let id = created.body["id"].as_u64().unwrap();
    app.put(&format!("/api/v1/status-pages/{id}"))
        .auth(&owner)
        .json(bad(true))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    let shown = app
        .get(&format!("/api/v1/status-pages/{id}"))
        .auth(&owner)
        .send()
        .await;
    assert_eq!(shown.body["published"], false);
    app.get("/api/v1/public/status-pages/acme")
        .no_csrf()
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
}

#[tokio::test]
async fn public_page_shows_only_what_it_lists() {
    let app = app().await;
    let owner = app.setup_owner().await;
    let (id, api, _) = page(&app, &owner).await;
    app.post("/api/v1/maintenance")
        .auth(&owner)
        .json(json!({
            "title": "DB upgrade",
            "starts_at": START,
            "ends_at": START + HOUR,
            "monitors": [api]
        }))
        .send()
        .await
        .expect(StatusCode::CREATED, "");
    let shown = app.get("/api/v1/public/status-pages/acme").send().await;
    shown.expect(StatusCode::OK, "");
    assert_eq!(
        shown.headers.get(header::CACHE_CONTROL).unwrap(),
        "public, max-age=30"
    );
    let body = &shown.body;
    assert_eq!(body["title"], "Acme");
    assert_eq!(body["status"], "maintenance");
    assert_eq!(body["subscriptions_available"], false);
    let first = &body["sections"][0]["monitors"][0];
    assert_eq!(first["name"], "Public API");
    assert_eq!(first["status"], "maintenance");
    assert_eq!(first["bars"].as_array().unwrap().len(), 24);
    assert_eq!(first["bars"][23]["status"], "no_data");
    assert_eq!(body["maintenance"][0]["title"], "DB upgrade");
    assert_eq!(body["maintenance"][0]["state"], "active");
    assert_eq!(body["maintenance"][0]["monitors"], json!(["Public API"]));
    assert!(!shown.text.contains("internal-api-7"), "no monitor names");
    assert!(!shown.text.contains("example.com/health"), "no targets");
    assert!(body.get("id").is_none());

    app.put(&format!("/api/v1/status-pages/{id}"))
        .auth(&owner)
        .json(
            json!({ "slug": "acme", "title": "Acme", "bar_window": "90d", "published": true,
            "monitors": [{ "monitor": api }] }),
        )
        .send()
        .await
        .expect(StatusCode::OK, "");
    let daily = app.get("/api/v1/public/status-pages/acme").send().await;
    assert_eq!(
        daily.body["sections"][0]["monitors"][0]["bars"]
            .as_array()
            .unwrap()
            .len(),
        90
    );

    app.put(&format!("/api/v1/status-pages/{id}"))
        .auth(&owner)
        .json(json!({ "slug": "acme", "title": "Acme", "published": false }))
        .send()
        .await
        .expect(StatusCode::OK, "");
    app.get("/api/v1/public/status-pages/acme")
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    app.get("/api/v1/public/status-pages/nope")
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
}

async fn mail_app() -> (App, Auth, std::sync::Arc<Mailbox>, u64) {
    let (app, mail) = app_with_mail(|_| {}).await;
    let owner = app.setup_owner().await;
    let (id, ..) = page(&app, &owner).await;
    (app, owner, mail, id)
}

#[tokio::test]
async fn double_opt_in_and_one_click_unsubscribe() {
    let (app, owner, mail, id) = mail_app().await;
    let shown = app.get("/api/v1/public/status-pages/acme").send().await;
    assert_eq!(shown.body["subscriptions_available"], true);

    let asked = subscribe(&app, "Reader@Example.com", "198.51.100.1").await;
    asked.expect(StatusCode::ACCEPTED, "");
    assert_eq!(asked.body, json!({ "status": "pending" }));
    let messages = mail.wait_for(1).await;
    assert_eq!(messages.len(), 1);
    assert!(messages[0].contains("Subject: Confirm your subscription to Acme"));
    assert!(!messages[0].contains("List-Unsubscribe"));
    let confirm = token(
        &messages[0],
        "https://uptime.example/subscriptions/confirm/",
    );
    assert!(confirm.starts_with("c."), "{confirm}");

    // Pending, not yet a subscriber, and listed as unconfirmed.
    let listed = app
        .get(&format!("/api/v1/status-pages/{id}/subscribers"))
        .auth(&owner)
        .send()
        .await;
    assert_eq!(listed.body["items"][0]["email"], "Reader@Example.com");
    assert_eq!(listed.body["items"][0]["confirmed"], false);

    // A tampered or wrong-purpose token does nothing.
    let mut tampered = confirm.clone();
    let last = tampered.pop().unwrap();
    tampered.push(if last == '0' { '1' } else { '0' });
    for bad in [tampered.as_str(), "c.1.0.zz", "", "u.1.0.00"] {
        app.post("/api/v1/public/subscriptions/confirm")
            .no_csrf()
            .json(json!({ "token": bad }))
            .send()
            .await
            .expect(StatusCode::BAD_REQUEST, "invalid_link");
    }
    let confirmed = app
        .post("/api/v1/public/subscriptions/confirm")
        .no_csrf()
        .json(json!({ "token": confirm }))
        .send()
        .await;
    confirmed.expect(StatusCode::OK, "");
    assert_eq!(
        confirmed.body,
        json!({ "status": "confirmed", "page": { "slug": "acme", "title": "Acme" } })
    );
    let listed = app
        .get(&format!("/api/v1/status-pages/{id}/subscribers"))
        .auth(&owner)
        .send()
        .await;
    assert_eq!(listed.body["items"][0]["confirmed"], true);

    // The confirmed address asking again looks the same, and gets nothing.
    let again = subscribe(&app, "reader@example.com", "198.51.100.2").await;
    again.expect(StatusCode::ACCEPTED, "");
    assert_eq!(again.body, asked.body);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(mail.messages().len(), 1);

    // The engine's unsubscribe link: a one-click POST with the form body.
    let subscriber = listed.body["items"][0]["id"].as_u64().unwrap();
    let secret = app
        .store
        .server_secret(uptimefish_notify::SUBSCRIBER_LINK_SECRET, b"unused")
        .await
        .unwrap();
    let stored = app
        .store
        .subscriber(uptimefish_storage::SubscriberId(subscriber))
        .await
        .unwrap()
        .unwrap();
    let leave = uptimefish_notify::LinkSigner::new(&secret).sign(
        uptimefish_notify::LinkPurpose::Unsubscribe,
        subscriber,
        &stored.token_nonce,
        None,
    );
    app.post("/api/v1/public/subscriptions/unsubscribe")
        .no_csrf()
        .json(json!({ "token": confirm }))
        .send()
        .await
        .expect(StatusCode::BAD_REQUEST, "invalid_link");
    let left = app
        .post(&format!("/api/v1/public/subscriptions/unsubscribe/{leave}"))
        .no_csrf()
        .raw(
            "List-Unsubscribe=One-Click",
            Some("application/x-www-form-urlencoded"),
        )
        .send()
        .await;
    left.expect(StatusCode::OK, "");
    assert_eq!(left.body["status"], "unsubscribed");
    assert_eq!(left.body["page"]["slug"], "acme");
    let gone = app
        .get(&format!("/api/v1/status-pages/{id}/subscribers"))
        .auth(&owner)
        .send()
        .await;
    assert_eq!(gone.body["items"], json!([]));
    // Again, and through the JSON endpoint: still fine.
    let twice = app
        .post("/api/v1/public/subscriptions/unsubscribe")
        .no_csrf()
        .json(json!({ "token": leave }))
        .send()
        .await;
    twice.expect(StatusCode::OK, "");
    assert_eq!(twice.body, json!({ "status": "unsubscribed" }));
    // The old confirmation link died with the subscriber.
    app.post("/api/v1/public/subscriptions/confirm")
        .no_csrf()
        .json(json!({ "token": confirm }))
        .send()
        .await
        .expect(StatusCode::BAD_REQUEST, "invalid_link");

    let deliveries = app.store.deliveries(
        uptimefish_storage::AccountId(1),
        uptimefish_storage::Page::first(10),
    );
    let deliveries = deliveries.await.unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].event, "subscriber_confirmation");
    assert_eq!(deliveries[0].channel, None);
    assert!(deliveries[0].ok);
}

#[tokio::test]
async fn confirmation_links_expire_and_resends_are_throttled() {
    let (app, _, mail, _) = mail_app().await;
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::ACCEPTED, "");
    let first = mail.wait_for(1).await;
    let old = token(&first[0], "/subscriptions/confirm/");

    // Asking again soon sends nothing more.
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::ACCEPTED, "");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(mail.messages().len(), 1);

    app.advance(Duration::from_secs(49 * 3600));
    app.post("/api/v1/public/subscriptions/confirm")
        .no_csrf()
        .json(json!({ "token": old }))
        .send()
        .await
        .expect(StatusCode::GONE, "link_expired");

    // Later, a new link, which works.
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::ACCEPTED, "");
    let messages = mail.wait_for(2).await;
    assert_eq!(messages.len(), 2);
    let new = token(&messages[1], "/subscriptions/confirm/");
    assert_ne!(new, old);
    app.post("/api/v1/public/subscriptions/confirm")
        .no_csrf()
        .json(json!({ "token": new }))
        .send()
        .await
        .expect(StatusCode::OK, "");
}

#[tokio::test]
async fn a_resend_follows_the_database_clock() {
    let (app, _, mail, _) = mail_app().await;
    // The database's clock runs 11 minutes ahead of the API's, so the send
    // time it stores is in the API's future.
    app.database_clock.set_skew(Duration::from_secs(11 * 60));
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::ACCEPTED, "");
    assert_eq!(mail.wait_for(1).await.len(), 1);

    // Ten minutes on, the database's clock says the cooldown is over.
    app.advance(Duration::from_secs(10 * 60));
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::ACCEPTED, "");
    assert_eq!(mail.wait_for(2).await.len(), 2);
}

#[tokio::test]
async fn subscribing_is_rate_limited_per_ip_and_page() {
    let (app, ..) = mail_app().await;
    for i in 0..10 {
        subscribe(&app, &format!("s{i}@example.com"), "198.51.100.7")
            .await
            .expect(StatusCode::ACCEPTED, "");
    }
    let limited = subscribe(&app, "late@example.com", "198.51.100.7").await;
    limited.expect(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
    assert!(limited.headers.contains_key(header::RETRY_AFTER));

    // The page's own limit holds across addresses.
    for i in 10..100 {
        let ip = format!("203.0.113.{}", i % 250);
        subscribe(&app, &format!("s{i}@example.com"), &ip)
            .await
            .expect(StatusCode::ACCEPTED, "");
    }
    subscribe(&app, "one-more@example.com", "192.0.2.200")
        .await
        .expect(StatusCode::TOO_MANY_REQUESTS, "rate_limited");
}

#[tokio::test]
async fn subscriptions_need_the_page_setting_and_email() {
    // No SMTP: refused, whatever the page says.
    let app = app().await;
    let owner = app.setup_owner().await;
    page(&app, &owner).await;
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::FORBIDDEN, "subscriptions_unavailable");

    let (app, owner, mail, id) = mail_app().await;
    app.put(&format!("/api/v1/status-pages/{id}"))
        .auth(&owner)
        .json(json!({ "slug": "acme", "title": "Acme", "published": true, "subscriptions_enabled": false }))
        .send()
        .await
        .expect(StatusCode::OK, "");
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::FORBIDDEN, "subscriptions_unavailable");
    app.put(&format!("/api/v1/status-pages/{id}"))
        .auth(&owner)
        .json(json!({ "slug": "acme", "title": "Acme", "published": false, "subscriptions_enabled": true }))
        .send()
        .await
        .expect(StatusCode::OK, "");
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    app.put(&format!("/api/v1/status-pages/{id}"))
        .auth(&owner)
        .json(json!({ "slug": "acme", "title": "Acme", "published": true }))
        .send()
        .await
        .expect(StatusCode::OK, "");
    subscribe(&app, "not an address", "198.51.100.1")
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid");
    app.post("/api/v1/public/status-pages/acme/subscribe")
        .no_csrf()
        .json(json!({ "email": "a@example.com", "extra": 1 }))
        .send()
        .await
        .expect(StatusCode::UNPROCESSABLE_ENTITY, "invalid_body");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(mail.messages().is_empty());
}

#[tokio::test]
async fn confirmation_emails_count_toward_the_monthly_limit() {
    let (app, mail) = app_with_mail(|config| config.limits.monthly_alert_emails = Some(0)).await;
    let owner = app.setup_owner().await;
    page(&app, &owner).await;
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::ACCEPTED, "");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(mail.messages().is_empty());
}

#[tokio::test]
async fn the_subscriber_limit_counts_confirmed_subscribers() {
    let (app, mail) = app_with_mail(|config| config.limits.max_subscribers = Some(1)).await;
    let owner = app.setup_owner().await;
    let (id, ..) = page(&app, &owner).await;
    let confirm = |token: String| {
        app.post("/api/v1/public/subscriptions/confirm")
            .no_csrf()
            .json(json!({ "token": token }))
            .send()
    };
    let link = "https://uptime.example/subscriptions/confirm/";

    // Pending addresses do not count, so both get a link.
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::ACCEPTED, "");
    let first = token(&mail.wait_for(1).await[0], link);
    subscribe(&app, "b@example.com", "198.51.100.2")
        .await
        .expect(StatusCode::ACCEPTED, "");
    let second = token(&mail.wait_for(2).await[1], link);
    confirm(first.clone()).await.expect(StatusCode::OK, "");

    // Full: every address is refused alike, the subscribed one too, and no
    // email goes out.
    for (email, ip) in [
        ("c@example.com", "198.51.100.3"),
        ("a@example.com", "198.51.100.4"),
    ] {
        let refused = subscribe(&app, email, ip).await;
        refused.expect(StatusCode::FORBIDDEN, "subscriptions_full");
        assert!(!refused.text.contains("limit of"), "the limit is not shown");
    }
    let full = confirm(second.clone()).await;
    full.expect(StatusCode::FORBIDDEN, "subscriptions_full");
    // Confirming again still works.
    confirm(first).await.expect(StatusCode::OK, "");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(mail.messages().len(), 2);

    // Room again: the waiting link now works.
    let listed = app
        .get(&format!("/api/v1/status-pages/{id}/subscribers"))
        .auth(&owner)
        .send()
        .await;
    let confirmed = listed.body["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["confirmed"] == true)
        .unwrap()["id"]
        .as_u64()
        .unwrap();
    app.delete(&format!(
        "/api/v1/status-pages/{id}/subscribers/{confirmed}"
    ))
    .auth(&owner)
    .send()
    .await
    .expect(StatusCode::NO_CONTENT, "");
    confirm(second).await.expect(StatusCode::OK, "");
}

#[tokio::test]
async fn a_link_confirmed_twice_at_once_succeeds_twice_at_the_limit() {
    let before_room_check = Pause::closed();
    let (app, mail) = app_with_pauses(
        |config| config.limits.max_subscribers = Some(1),
        EmailPauses {
            before_room_check: Some(before_room_check.clone()),
            ..EmailPauses::default()
        },
    )
    .await;
    let owner = app.setup_owner().await;
    let (id, ..) = page(&app, &owner).await;
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::ACCEPTED, "");
    let link = token(
        &mail.wait_for(1).await[0],
        "https://uptime.example/subscriptions/confirm/",
    );
    let confirm = || {
        app.post("/api/v1/public/subscriptions/confirm")
            .no_csrf()
            .json(json!({ "token": link.clone() }))
            .send()
    };
    // Both read the subscriber as pending; the first takes the last place
    // before the second checks the limit.
    let (first, second, ()) = tokio::join!(confirm(), confirm(), async {
        before_room_check.arrivals(2).await;
        before_room_check.release(1);
        for tries in 0.. {
            let listed = app
                .get(&format!("/api/v1/status-pages/{id}/subscribers"))
                .auth(&owner)
                .send()
                .await;
            if listed.body["items"][0]["confirmed"] == true {
                break;
            }
            assert!(tries < 500, "the first confirmation never committed");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        before_room_check.release(1);
    });
    first.expect(StatusCode::OK, "");
    second.expect(StatusCode::OK, "");
}

#[tokio::test]
async fn subscribers_are_admin_only_and_stay_in_the_account() {
    let (app, owner, _, id) = mail_app().await;
    let viewer = app.user(&owner, "viewer@example.com", "viewer").await;
    app.get(&format!("/api/v1/status-pages/{id}/subscribers"))
        .auth(&viewer)
        .send()
        .await
        .expect(StatusCode::FORBIDDEN, "forbidden");
    app.other_account("other@example.com").await;
    let theirs = app.session("other@example.com").await;
    app.get(&format!("/api/v1/status-pages/{id}/subscribers"))
        .auth(&theirs)
        .send()
        .await
        .expect(StatusCode::NOT_FOUND, "not_found");
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::ACCEPTED, "");
    let listed = app
        .get(&format!("/api/v1/status-pages/{id}/subscribers"))
        .auth(&owner)
        .send()
        .await;
    let subscriber = listed.body["items"][0]["id"].as_u64().unwrap();
    app.delete(&format!(
        "/api/v1/status-pages/{id}/subscribers/{subscriber}"
    ))
    .auth(&theirs)
    .send()
    .await
    .expect(StatusCode::NOT_FOUND, "not_found");
    app.delete(&format!(
        "/api/v1/status-pages/{id}/subscribers/{subscriber}"
    ))
    .auth(&owner)
    .send()
    .await
    .expect(StatusCode::NO_CONTENT, "");
    let listed = app
        .get(&format!("/api/v1/status-pages/{id}/subscribers"))
        .auth(&owner)
        .send()
        .await;
    assert_eq!(listed.body["items"], json!([]));
}

#[tokio::test]
async fn concurrent_confirmations_stay_within_the_monthly_limit() {
    let (app, mail) = app_with_mail(|config| config.limits.monthly_alert_emails = Some(1)).await;
    let owner = app.setup_owner().await;
    page(&app, &owner).await;
    let (a, b) = tokio::join!(
        subscribe(&app, "a@example.com", "198.51.100.1"),
        subscribe(&app, "b@example.com", "198.51.100.2"),
    );
    a.expect(StatusCode::ACCEPTED, "");
    b.expect(StatusCode::ACCEPTED, "");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(mail.messages().len(), 1);
}

#[tokio::test]
async fn one_accounts_limit_does_not_hold_back_another() {
    let (app, mail) = app_with_mail(|config| config.limits.monthly_alert_emails = Some(1)).await;
    let owner = app.setup_owner().await;
    page(&app, &owner).await;
    app.other_account("other@example.com").await;
    let theirs = app.session("other@example.com").await;
    let monitor = app.monitor(&theirs, "theirs").await;
    app.post("/api/v1/status-pages")
        .auth(&theirs)
        .json(json!({
            "slug": "other",
            "title": "Other",
            "published": true,
            "subscriptions_enabled": true,
            "monitors": [{ "monitor": monitor }]
        }))
        .send()
        .await
        .expect(StatusCode::CREATED, "");
    let other = app
        .post("/api/v1/public/status-pages/other/subscribe")
        .no_csrf()
        .client_ip("198.51.100.3")
        .json(json!({ "email": "c@example.com" }));
    let (a, b, c) = tokio::join!(
        subscribe(&app, "a@example.com", "198.51.100.1"),
        subscribe(&app, "b@example.com", "198.51.100.2"),
        other.send(),
    );
    for response in [a, b, c] {
        response.expect(StatusCode::ACCEPTED, "");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let messages = mail.messages();
    assert_eq!(messages.len(), 2, "one for each account");
    assert!(messages.iter().any(|m| m.contains("c@example.com")));
}

#[tokio::test]
async fn a_failed_confirmation_can_be_asked_for_again_at_once() {
    let (app, mail) = app_with_mail(|_| {}).await;
    let owner = app.setup_owner().await;
    page(&app, &owner).await;
    mail.fail(true);
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::ACCEPTED, "");
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(mail.messages().is_empty());

    mail.fail(false);
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::ACCEPTED, "");
    assert_eq!(mail.wait_for(1).await.len(), 1);
}

/// When subscriber 1 was last sent a confirmation.
async fn sent_at(app: &App) -> Option<Timestamp> {
    app.store
        .subscriber(SubscriberId(1))
        .await
        .unwrap()
        .unwrap()
        .confirmation_sent_at
}

#[tokio::test]
async fn a_logged_email_is_not_counted_twice() {
    // Two slots. The second email is reserved after the first is logged
    // and before the first's reservation is given back.
    let reserved = Pause::open();
    let contended = Pause::open();
    let after_log = Pause::closed();
    let finished = Pause::open();
    let (app, mail) = app_with_pauses(
        |config| config.limits.monthly_alert_emails = Some(2),
        EmailPauses {
            reserved: Some(reserved.clone()),
            lock_contended: Some(contended.clone()),
            after_log: Some(after_log.clone()),
            finished: Some(finished.clone()),
            ..EmailPauses::default()
        },
    )
    .await;
    let owner = app.setup_owner().await;
    page(&app, &owner).await;
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::ACCEPTED, "");
    reserved.arrivals(1).await;
    after_log.arrivals(1).await;
    subscribe(&app, "b@example.com", "198.51.100.2")
        .await
        .expect(StatusCode::ACCEPTED, "");
    // It must wait for the first to be given back, not count it twice.
    let waited = tokio::select! {
        () = contended.arrivals(1) => true,
        () = reserved.arrivals(1) => false,
    };
    after_log.release(2);
    finished.arrivals(2).await;
    assert!(waited, "the second reservation did not wait for the first");
    assert_eq!(mail.messages().len(), 2);
}

#[tokio::test]
async fn two_requests_send_one_confirmation() {
    // Both requests get past the cooldown before either send is claimed.
    let before_claim = Pause::closed();
    let finished = Pause::open();
    let (app, mail) = app_with_pauses(
        |_| {},
        EmailPauses {
            before_claim: Some(before_claim.clone()),
            finished: Some(finished.clone()),
            ..EmailPauses::default()
        },
    )
    .await;
    let owner = app.setup_owner().await;
    page(&app, &owner).await;
    mail.fail_call(1);
    for _ in 0..2 {
        subscribe(&app, "a@example.com", "198.51.100.1")
            .await
            .expect(StatusCode::ACCEPTED, "");
    }
    before_claim.arrivals(2).await;
    before_claim.release(2);
    finished.arrivals(2).await;
    assert_eq!(mail.calls(), 1, "only one request sends");
    assert_eq!(mail.messages().len(), 1);
    assert_eq!(
        sent_at(&app).await,
        Some(Timestamp::from_unix_millis(START))
    );
}

#[tokio::test]
async fn a_failed_send_gives_back_only_its_own_claim() {
    let after_claim = Pause::closed();
    let finished = Pause::open();
    let (app, mail) = app_with_pauses(
        |_| {},
        EmailPauses {
            after_claim: Some(after_claim.clone()),
            finished: Some(finished.clone()),
            ..EmailPauses::default()
        },
    )
    .await;
    let owner = app.setup_owner().await;
    page(&app, &owner).await;
    let ask = || subscribe(&app, "a@example.com", "198.51.100.1");
    let minutes = |n: i64| Some(Timestamp::from_unix_millis(START + n * 60_000));

    // The first link goes out.
    ask().await.expect(StatusCode::ACCEPTED, "");
    after_claim.arrivals(1).await;
    after_claim.release(1);
    finished.arrivals(1).await;
    assert_eq!(sent_at(&app).await, minutes(0));

    // Past the cooldown, a send fails: the old time is back.
    app.advance(Duration::from_secs(11 * 60));
    mail.fail_call(1);
    ask().await.expect(StatusCode::ACCEPTED, "");
    after_claim.arrivals(1).await;
    after_claim.release(1);
    finished.arrivals(1).await;
    assert_eq!(sent_at(&app).await, minutes(0));

    // A send claimed at 11 minutes is held; past its cooldown another is
    // claimed at 22. The first then fails: its give-back must not undo the
    // later claim.
    mail.fail_call(2);
    ask().await.expect(StatusCode::ACCEPTED, "");
    after_claim.arrivals(1).await;
    assert_eq!(sent_at(&app).await, minutes(11));
    app.advance(Duration::from_secs(11 * 60));
    ask().await.expect(StatusCode::ACCEPTED, "");
    after_claim.arrivals(1).await;
    assert_eq!(sent_at(&app).await, minutes(22));
    after_claim.release(1);
    finished.arrivals(1).await;
    assert_eq!(sent_at(&app).await, minutes(22));
    after_claim.release(1);
    finished.arrivals(1).await;
    assert_eq!(sent_at(&app).await, minutes(22));
    assert_eq!(mail.calls(), 4);
    assert_eq!(mail.messages().len(), 2);
}

#[tokio::test]
async fn a_resend_in_its_cooldown_holds_no_email() {
    // Two emails a month; the first goes out. Every task is held just after
    // its reservation is taken or refused.
    let reserved = Pause::closed();
    let finished = Pause::open();
    let (app, mail) = app_with_pauses(
        |config| config.limits.monthly_alert_emails = Some(2),
        EmailPauses {
            reserved: Some(reserved.clone()),
            finished: Some(finished.clone()),
            ..EmailPauses::default()
        },
    )
    .await;
    let owner = app.setup_owner().await;
    page(&app, &owner).await;
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::ACCEPTED, "");
    reserved.arrivals(1).await;
    reserved.release(1);
    finished.arrivals(1).await;
    assert_eq!(mail.messages().len(), 1);

    // A resend in its cooldown either ends at its claim, holding nothing,
    // or, had it reserved first, is held with the last email.
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::ACCEPTED, "");
    let held = tokio::select! {
        () = reserved.arrivals(1) => 1,
        () = finished.arrivals(1) => 0,
    };
    // Meanwhile a new address tries to reserve.
    subscribe(&app, "b@example.com", "198.51.100.2")
        .await
        .expect(StatusCode::ACCEPTED, "");
    reserved.arrivals(1).await;
    reserved.release(held + 1);
    finished.arrivals(u32::try_from(held + 1).unwrap()).await;
    assert_eq!(held, 0, "the resend held an email through its claim");
    let messages = mail.messages();
    assert_eq!(messages.len(), 2, "the new address got the last email");
    assert!(messages[1].contains("b@example.com"));
}

#[tokio::test]
async fn a_send_over_the_limit_gives_back_its_claim() {
    let finished = Pause::open();
    let (app, mail) = app_with_pauses(
        |config| config.limits.monthly_alert_emails = Some(1),
        EmailPauses {
            finished: Some(finished.clone()),
            ..EmailPauses::default()
        },
    )
    .await;
    let owner = app.setup_owner().await;
    page(&app, &owner).await;
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::ACCEPTED, "");
    finished.arrivals(1).await;
    subscribe(&app, "b@example.com", "198.51.100.2")
        .await
        .expect(StatusCode::ACCEPTED, "");
    finished.arrivals(1).await;
    assert_eq!(mail.messages().len(), 1);
    let b = app
        .store
        .subscriber(SubscriberId(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        b.confirmation_sent_at, None,
        "not sent, so it can be asked for again"
    );
}

#[tokio::test]
async fn a_failed_give_back_is_retried() {
    let finished = Pause::open();
    let fail = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(2));
    let (app, mail) = app_with_pauses(
        |config| config.limits.monthly_alert_emails = Some(1),
        EmailPauses {
            finished: Some(finished.clone()),
            fail_give_backs: Some(fail.clone()),
            ..EmailPauses::default()
        },
    )
    .await;
    let owner = app.setup_owner().await;
    page(&app, &owner).await;
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::ACCEPTED, "");
    finished.arrivals(1).await;
    // Over the limit, and the first two tries to give the claim back fail.
    subscribe(&app, "b@example.com", "198.51.100.2")
        .await
        .expect(StatusCode::ACCEPTED, "");
    finished.arrivals(1).await;
    assert_eq!(mail.messages().len(), 1);
    assert_eq!(fail.load(std::sync::atomic::Ordering::SeqCst), 0);
    let b = app
        .store
        .subscriber(SubscriberId(2))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(b.confirmation_sent_at, None, "given back on the third try");
}

#[tokio::test]
async fn a_failed_send_holds_no_email_while_it_gives_back_its_claim() {
    // One email a month. Both tasks are held after their claims; the first
    // send fails and every try to give its claim back fails, which takes
    // over a second.
    let after_claim = Pause::closed();
    let finished = Pause::open();
    let fail = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(3));
    let (app, mail) = app_with_pauses(
        |config| config.limits.monthly_alert_emails = Some(1),
        EmailPauses {
            after_claim: Some(after_claim.clone()),
            finished: Some(finished.clone()),
            fail_give_backs: Some(fail.clone()),
            ..EmailPauses::default()
        },
    )
    .await;
    let owner = app.setup_owner().await;
    page(&app, &owner).await;
    mail.fail_call(0);
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::ACCEPTED, "");
    after_claim.arrivals(1).await;
    subscribe(&app, "b@example.com", "198.51.100.2")
        .await
        .expect(StatusCode::ACCEPTED, "");
    after_claim.arrivals(1).await;

    // The first sends, fails, and starts giving back its claim.
    after_claim.release(1);
    while fail.load(std::sync::atomic::Ordering::SeqCst) == 3 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    // Meanwhile the second reserves the account's last email.
    after_claim.release(1);
    finished.arrivals(2).await;
    assert_eq!(fail.load(std::sync::atomic::Ordering::SeqCst), 0);
    let messages = mail.messages();
    assert_eq!(messages.len(), 1, "the failed send held the last email");
    assert!(messages[0].contains("b@example.com"));
}

#[tokio::test]
async fn a_failed_send_gives_back_its_claim_before_it_is_logged() {
    // The failed send is held once logged: by then its claim must already
    // be back, so a locked delivery log never keeps it in cooldown.
    let after_log = Pause::closed();
    let finished = Pause::open();
    let (app, mail) = app_with_pauses(
        |config| config.limits.monthly_alert_emails = Some(1),
        EmailPauses {
            after_log: Some(after_log.clone()),
            finished: Some(finished.clone()),
            ..EmailPauses::default()
        },
    )
    .await;
    let owner = app.setup_owner().await;
    page(&app, &owner).await;
    mail.fail_call(0);
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::ACCEPTED, "");
    after_log.arrivals(1).await;
    assert_eq!(
        sent_at(&app).await,
        None,
        "the claim was not given back before the log"
    );
    after_log.release(1);
    finished.arrivals(1).await;
    assert_eq!(mail.calls(), 1);
}

#[tokio::test]
async fn an_email_whose_log_reply_was_lost_counts_once() {
    // Limit 2. The first confirmation's log write is stored but its reply is
    // lost; counting it as unlogged as well would refuse the second.
    let finished = Pause::open();
    let lost = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(1));
    let (app, mail) = app_with_pauses(
        |config| config.limits.monthly_alert_emails = Some(2),
        EmailPauses {
            finished: Some(finished.clone()),
            lose_log_replies: Some(lost.clone()),
            ..EmailPauses::default()
        },
    )
    .await;
    let owner = app.setup_owner().await;
    page(&app, &owner).await;
    for (email, ip) in [
        ("a@example.com", "198.51.100.1"),
        ("b@example.com", "198.51.100.2"),
    ] {
        subscribe(&app, email, ip)
            .await
            .expect(StatusCode::ACCEPTED, "");
        finished.arrivals(1).await;
    }
    assert_eq!(lost.load(std::sync::atomic::Ordering::SeqCst), 0);
    assert_eq!(mail.messages().len(), 2, "the second is within the limit");
    let deliveries = app
        .store
        .deliveries(
            uptimefish_storage::AccountId(1),
            uptimefish_storage::Page::first(10),
        )
        .await
        .unwrap();
    assert_eq!(deliveries.len(), 2, "the retried write is stored once");
    assert!(deliveries.iter().all(|d| d.ok && d.key.is_some()));
}

#[tokio::test]
async fn a_claim_is_timed_when_it_is_made() {
    // A send held up before its claim stores the time of the claim, not of
    // the request.
    let before_claim = Pause::closed();
    let finished = Pause::open();
    let (app, mail) = app_with_pauses(
        |_| {},
        EmailPauses {
            before_claim: Some(before_claim.clone()),
            finished: Some(finished.clone()),
            ..EmailPauses::default()
        },
    )
    .await;
    let owner = app.setup_owner().await;
    page(&app, &owner).await;
    subscribe(&app, "a@example.com", "198.51.100.1")
        .await
        .expect(StatusCode::ACCEPTED, "");
    before_claim.arrivals(1).await;
    app.advance(Duration::from_secs(15 * 60));
    before_claim.release(1);
    finished.arrivals(1).await;
    assert_eq!(mail.messages().len(), 1);
    assert_eq!(
        sent_at(&app).await,
        Some(Timestamp::from_unix_millis(START + 15 * 60_000))
    );
}

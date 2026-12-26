//! The public demo: everyone who signs in with the published login gets a
//! sandbox of their own to change, and nothing is ever sent: alerts and
//! emails land in the sandbox's inbox.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use uptimefish_api::{AgentResultsHandled, MonitorEvents};
use uptimefish_core::{
    Check, CheckResult, Failure, HttpCheck, MonitorId, Outcome, Status, Timestamp,
};
use uptimefish_storage::{AccountId, Page, SqliteStore, Storage, TimeRange};
use uptimefish_web::demo::{DemoSettings, EMAIL, PASSWORD, made_up_check};
use url::Url;

use crate::harness::{App, BASE, START, app, demo_app, demo_app_with};

/// Signs in with the demo's published login, as its login page does.
async fn sign_in(app: &App) -> String {
    sign_in_from(app, "198.51.100.1").await
}

/// Signs in from the client address `ip`, as the proxy reports it.
async fn sign_in_from(app: &App, ip: &str) -> String {
    let response = app
        .post("/login")
        .header("cf-connecting-ip", ip)
        .form(&[("email", EMAIL), ("password", PASSWORD), ("next", "/")])
        .send()
        .await;
    response.session().expect("the demo login works")
}

/// The account a session belongs to.
async fn account_of_session(app: &App, session: &str) -> AccountId {
    let token = uptimefish_storage::TokenHash::of(session);
    let (_, user) = app
        .store
        .session(&token, app.now())
        .await
        .unwrap()
        .expect("a live session");
    user.account
}

/// A monitor in `account` that is running, not paused.
async fn running_monitor(app: &App, account: AccountId) -> MonitorId {
    app.store
        .monitors(account)
        .await
        .unwrap()
        .into_iter()
        .find(|record| !record.monitor.paused && record.monitor.check.http().is_some())
        .expect("the demo has running monitors")
        .monitor
        .id
}

/// The slug of the account's status page.
async fn slug(app: &App, account: AccountId) -> String {
    let slug = app
        .store
        .status_pages(account)
        .await
        .unwrap()
        .remove(0)
        .slug;
    assert!(slug.starts_with("acme-") && slug.len() > 8, "{slug}");
    slug
}

/// How many of the account's monitors are paused.
async fn paused(app: &App, account: AccountId) -> usize {
    app.store
        .monitors(account)
        .await
        .unwrap()
        .iter()
        .filter(|r| r.monitor.paused)
        .count()
}

/// The login form as the demo draws it: both fields filled in with the
/// demo's login, and the address nowhere else on the page, since a proxy
/// that hides email addresses in page text leaves attributes alone.
fn assert_login_filled_in(page: &str) {
    assert!(
        page.contains(&format!("name=\"email\" type=\"email\" value=\"{EMAIL}\"")),
        "{page}"
    );
    assert!(
        page.contains(&format!(
            "name=\"password\" type=\"password\" value=\"{PASSWORD}\""
        )),
        "{page}"
    );
    assert_eq!(page.matches(EMAIL).count(), 1, "{page}");
    assert!(page.contains("autocomplete=\"off\""), "{page}");
}

#[tokio::test]
async fn the_login_page_fills_in_the_demo_login_and_every_page_says_it_is_a_demo() {
    let app = demo_app().await;
    let login = app.get("/login").send().await;
    login.ok();
    assert_login_filled_in(&login.text);
    assert!(login.text.contains("id=\"demo-notice\""));

    let session = sign_in(&app).await;
    let home = app.get("/").cookie(&session).send().await;
    home.ok();
    assert!(home.text.contains("id=\"demo-notice\""));
    assert!(home.text.contains("href=\"/inbox\""), "the inbox is linked");
}

/// Cloudflare's Email Obfuscation would hide every address in the page's
/// text behind a script the Content-Security-Policy blocks.
#[track_caller]
fn assert_email_off(page: &str) {
    let (on, off) = (
        page.find("<!--email_off-->").expect("an email_off marker"),
        page.find("<!--/email_off-->").expect("its end"),
    );
    assert!(
        on < page.find("<main").unwrap_or(on + 1) && off > on,
        "{page}"
    );
}

#[tokio::test]
async fn pages_with_addresses_are_kept_from_email_obfuscation() {
    let app = demo_app().await;
    let session = sign_in(&app).await;
    let account = account_of_session(&app, &session).await;
    for path in ["/", "/inbox", "/channels", "/users", "/account"] {
        let page = app.get(path).cookie(&session).send().await;
        page.ok();
        assert_email_off(&page.text);
    }
    let public = app
        .get(&format!("/status/{}", slug(&app, account).await))
        .send()
        .await;
    public.ok();
    assert_email_off(&public.text);
}

#[tokio::test]
async fn every_visitor_gets_a_sandbox_of_their_own_to_change() {
    let app = demo_app().await;
    let first = sign_in_from(&app, "198.51.100.1").await;
    let second = sign_in_from(&app, "198.51.100.2").await;
    let (a, b) = (
        account_of_session(&app, &first).await,
        account_of_session(&app, &second).await,
    );
    assert_ne!(a, b, "each visitor has an account of their own");
    let monitors = app.store.monitors(a).await.unwrap().len();
    assert!(monitors >= 25, "seeded with made-up monitors: {monitors}");
    assert_eq!(app.store.monitors(b).await.unwrap().len(), monitors);

    // A change in one sandbox stays there.
    let before = paused(&app, b).await;
    let id = running_monitor(&app, a).await;
    let pause = app
        .post(&format!("/monitors/{id}/pause"))
        .cookie(&first)
        .send()
        .await;
    assert!(
        pause.status.is_success() || pause.status.is_redirection(),
        "{}: {}",
        pause.status,
        pause.text
    );
    assert!(app.store.monitor(a, id).await.unwrap().monitor.paused);
    assert_eq!(paused(&app, b).await, before);
    // One visitor cannot reach the other's monitor.
    let theirs = app
        .get(&format!("/monitors/{id}"))
        .cookie(&second)
        .send()
        .await;
    assert_eq!(theirs.status, StatusCode::NOT_FOUND);

    // Each has a status page of their own.
    let (page_a, page_b) = (slug(&app, a).await, slug(&app, b).await);
    assert_ne!(page_a, page_b);
    app.get(&format!("/status/{page_a}")).send().await.ok();
    app.get(&format!("/status/{page_b}")).send().await.ok();
}

#[tokio::test]
async fn the_published_login_is_never_a_user_and_setup_is_never_offered() {
    let app = demo_app().await;
    let setup = app.get("/setup").send().await;
    assert_eq!(setup.redirect(), Some("/login"), "{}", setup.status);
    app.get("/login").send().await.ok();

    // A visitor cannot take the published login for a user of theirs.
    let session = sign_in(&app).await;
    app.post("/users")
        .cookie(&session)
        .form(&[
            ("email", EMAIL),
            ("password", "another password"),
            ("role", "admin"),
        ])
        .send()
        .await;
    let user = app.store.user_by_email(EMAIL).await.unwrap().unwrap();
    assert_ne!(user.account, account_of_session(&app, &session).await);
}

#[tokio::test]
async fn a_test_notification_lands_in_the_inbox_of_its_sandbox_alone() {
    let app = demo_app().await;
    let first = sign_in_from(&app, "198.51.100.1").await;
    let second = sign_in_from(&app, "198.51.100.2").await;
    let account = account_of_session(&app, &first).await;
    let channel = app.store.channels(account).await.unwrap().remove(0);

    let empty = app.get("/inbox").cookie(&first).send().await;
    empty.ok();
    assert!(empty.text.contains("Nothing yet"), "{}", empty.text);

    let sent = app
        .post(&format!("/channels/{}/test", channel.id))
        .cookie(&first)
        .send()
        .await;
    assert!(sent.status.is_success(), "{}: {}", sent.status, sent.text);
    let inbox = app.get("/inbox").cookie(&first).send().await;
    inbox.ok();
    assert!(
        inbox.text.contains("Uptime Fish test notification"),
        "{}",
        inbox.text
    );
    assert!(inbox.text.contains("oncall@acme.test"), "{}", inbox.text);

    let other = app.get("/inbox").cookie(&second).send().await;
    other.ok();
    assert!(!other.text.contains("Uptime Fish test notification"));
}

#[tokio::test]
async fn subscribing_to_the_status_page_works_through_the_inbox() {
    let app = demo_app().await;
    let session = sign_in(&app).await;
    let account = account_of_session(&app, &session).await;
    let slug = slug(&app, account).await;

    let asked = app
        .post(&format!("/status/{slug}/subscribe"))
        .plain()
        .form(&[("email", "reader@example.net")])
        .send()
        .await;
    asked.ok();

    // The confirmation is sent in the background.
    let mut confirm = None;
    for _ in 0..200 {
        let inbox = app.get("/inbox").cookie(&session).send().await;
        let marker = format!("href=\"{BASE}/subscriptions/confirm/");
        if let Some(start) = inbox.text.find(&marker) {
            let rest = &inbox.text[start + "href=\"".len() + BASE.len()..];
            confirm = Some(rest[..rest.find('"').unwrap()].to_owned());
            assert!(inbox.text.contains("reader@example.net"));
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let confirm = confirm.expect("a confirmation link in the inbox");
    app.get(&confirm).send().await.ok();
    app.post(&confirm).plain().send().await.ok();
    let page = app.store.status_page_by_slug(&slug).await.unwrap().unwrap();
    let subscribers = app
        .store
        .page_subscribers(account, page.id, Page::first(10))
        .await
        .unwrap();
    assert!(subscribers[0].is_confirmed());
}

#[tokio::test]
async fn sandboxes_are_limited_per_address_and_in_all() {
    let app = demo_app_with(DemoSettings {
        starts_per_hour: 1,
        max_sandboxes: 2,
        ..DemoSettings::default()
    })
    .await;
    sign_in_from(&app, "198.51.100.1").await;
    let again = app
        .post("/login")
        .header("cf-connecting-ip", "198.51.100.1")
        .form(&[("email", EMAIL), ("password", PASSWORD), ("next", "/")])
        .send()
        .await;
    assert_eq!(again.status, StatusCode::TOO_MANY_REQUESTS);
    assert!(again.text.contains("several demos"), "{}", again.text);
    assert_login_filled_in(&again.text);

    sign_in_from(&app, "198.51.100.2").await;
    let full = app
        .post("/login")
        .header("cf-connecting-ip", "198.51.100.3")
        .form(&[("email", EMAIL), ("password", PASSWORD), ("next", "/")])
        .send()
        .await;
    assert_eq!(full.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(full.text.contains("The demo is full"), "{}", full.text);
}

/// Records what the demo tells the engine.
#[derive(Default)]
struct Events {
    removed: Mutex<Vec<MonitorId>>,
    beats: Mutex<Vec<MonitorId>>,
}

impl MonitorEvents for Events {
    fn monitor_changed(&self, _id: MonitorId) {}
    fn monitor_removed(&self, id: MonitorId) {
        self.removed.lock().unwrap().push(id);
    }
    fn heartbeat(&self, id: MonitorId, _at: Timestamp) {
        self.beats.lock().unwrap().push(id);
    }
    fn agent_results(&self, _results: Vec<CheckResult>) -> AgentResultsHandled {
        Box::pin(std::future::ready(false))
    }
}

#[tokio::test]
async fn made_up_cron_jobs_report_and_expired_sandboxes_are_deleted() {
    let app = demo_app_with(DemoSettings {
        lifetime: Duration::from_secs(600),
        ..DemoSettings::default()
    })
    .await;
    let demo = app.demo.clone().unwrap();
    let session = sign_in(&app).await;
    let account = account_of_session(&app, &session).await;
    let mut monitors: Vec<MonitorId> = app
        .store
        .monitors(account)
        .await
        .unwrap()
        .iter()
        .map(|r| r.monitor.id)
        .collect();

    let events = Events::default();
    demo.tick(Timestamp::from_unix_millis(START + 60_000), &events)
        .await;
    let beats = events.beats.lock().unwrap().clone();
    assert!(!beats.is_empty(), "the made-up cron jobs report");
    for id in &beats {
        let record = app.store.monitor(account, *id).await.unwrap();
        assert!(matches!(record.monitor.check, Check::Heartbeat(_)));
        assert!(!record.monitor.paused);
    }
    assert!(events.removed.lock().unwrap().is_empty());

    demo.tick(Timestamp::from_unix_millis(START + 601_000), &events)
        .await;
    let mut removed = events.removed.lock().unwrap().clone();
    removed.sort();
    monitors.sort();
    assert_eq!(removed, monitors, "the engine hears of every monitor");
    assert!(app.store.monitors(account).await.unwrap().is_empty());
    assert!(app.store.account(account).await.is_err());
    let home = app.get("/").cookie(&session).send().await;
    assert!(home.status.is_redirection(), "signed out: {}", home.status);
    // A new visit starts afresh.
    sign_in_from(&app, "198.51.100.9").await;
}

#[tokio::test]
async fn made_up_monitors_get_made_up_results_until_their_check_changes() {
    let app = demo_app().await;
    let demo = app.demo.clone().unwrap();
    let session = sign_in(&app).await;
    let account = account_of_session(&app, &session).await;
    let orders = app
        .store
        .monitors(account)
        .await
        .unwrap()
        .into_iter()
        .find(|r| r.monitor.name == "Orders API")
        .expect("the monitor that is down")
        .monitor;

    let at = |minutes: i64| Timestamp::from_unix_millis(START + minutes * 60_000);
    let down = demo.simulate(&orders, at(5)).expect("made up");
    assert!(matches!(down.outcome, Outcome::Down { .. }));
    let up = demo.simulate(&orders, at(13)).expect("made up");
    assert!(matches!(up.outcome, Outcome::Up { .. }), "it recovers");

    let mut changed = orders.clone();
    changed.check = Check::Http(HttpCheck::get(Url::parse("https://example.com/").unwrap()));
    assert!(
        demo.simulate(&changed, at(13)).is_none(),
        "checked for real"
    );

    // A monitor the visitor adds is checked for real.
    let mut theirs = changed;
    theirs.id = MonitorId(u64::MAX);
    assert!(demo.simulate(&theirs, at(1)).is_none());
}

/// Two checks in the same minute, a scheduled one and one asked for, do not
/// look like one result shown twice.
#[tokio::test]
async fn made_up_results_differ_within_a_minute() {
    let app = demo_app().await;
    let demo = app.demo.clone().unwrap();
    let session = sign_in(&app).await;
    let account = account_of_session(&app, &session).await;
    let monitors = app.store.monitors(account).await.unwrap();
    let steady = &monitors
        .iter()
        .find(|r| r.monitor.name == "Inventory API")
        .unwrap()
        .monitor;
    let elapsed: std::collections::HashSet<Duration> = (0..10)
        .map(|second| {
            let at = Timestamp::from_unix_millis(START + second * 1000);
            demo.simulate(steady, at).unwrap().elapsed
        })
        .collect();
    assert!(elapsed.len() > 5, "{elapsed:?}");
}

/// What `examples/demo.rs` answers a check asked for with.
#[tokio::test]
async fn a_made_up_check_agrees_with_the_monitors_state_and_is_stored() {
    let store: Arc<dyn Storage> = Arc::new(SqliteStore::open_in_memory().await.unwrap());
    uptimefish_web::demo::seed(&store, START).await.unwrap();
    let account = store.default_account().await.unwrap().unwrap().id;
    let records = store.monitors(account).await.unwrap();
    let at = Timestamp::from_unix_millis(START + 5_000);
    let day = TimeRange::new(
        Timestamp::from_unix_millis(START - 86_400_000),
        Timestamp::from_unix_millis(START + 60_000),
    );
    let incidents = store.incidents(account, Page::first(100)).await.unwrap();
    let (mut down, mut up, mut none) = (0, 0, 0);
    for record in &records {
        let monitor = &record.monitor;
        let before = store.monitor_state(account, monitor.id).await.unwrap();
        let recent = store
            .results(account, monitor.id, day, Page::first(15))
            .await
            .unwrap();
        let result = made_up_check(&store, monitor.id, at).await.unwrap();
        let after = store.monitor_state(account, monitor.id).await.unwrap();
        if monitor.paused || matches!(monitor.check, Check::Heartbeat(_)) {
            assert_eq!(result, None, "{}", monitor.name);
            assert_eq!(after, before);
            none += 1;
            continue;
        }
        let result = result.unwrap_or_else(|| panic!("{} was not checked", monitor.name));
        let latest = store.results(account, monitor.id, day, Page::first(1));
        assert_eq!(latest.await.unwrap(), std::slice::from_ref(&result));
        let after = after.expect("a state");
        if before.is_some_and(|state| state.status == Status::Down) {
            if monitor.check.http().is_some() {
                let failure = Failure::Status { code: 503 };
                assert_eq!(result.outcome, Outcome::Down { failure });
            }
            assert_eq!(after.status, Status::Down);
            down += 1;
        } else {
            assert!(result.outcome.is_up(), "{}: {result:?}", monitor.name);
            assert_eq!(after.status, Status::Up);
            let times = || {
                recent
                    .iter()
                    .filter(|r| r.outcome.is_up())
                    .map(|r| r.elapsed)
            };
            if let (Some(least), Some(most)) = (times().min(), times().max()) {
                assert!(result.elapsed >= least.mul_f64(0.8), "{}", monitor.name);
                assert!(result.elapsed <= most.mul_f64(1.2), "{}", monitor.name);
            }
            up += 1;
        }
    }
    assert!(down > 0 && up > 0 && none > 0, "{down} {up} {none}");
    let unchanged = store.incidents(account, Page::first(100)).await.unwrap();
    assert_eq!(unchanged, incidents);
    let unknown = made_up_check(&store, MonitorId(u64::MAX >> 1), at).await;
    assert_eq!(unknown.unwrap(), None);
}

#[tokio::test]
async fn a_login_typed_over_is_filled_in_again() {
    let app = demo_app().await;
    let wrong = app
        .post("/login")
        .form(&[
            ("email", "someone@else.test"),
            ("password", "not it"),
            ("next", "/"),
        ])
        .send()
        .await;
    assert_eq!(
        wrong.status,
        StatusCode::UNPROCESSABLE_ENTITY,
        "{}",
        wrong.text
    );
    assert_login_filled_in(&wrong.text);
    assert_eq!(
        wrong
            .text
            .matches("The email or password is incorrect")
            .count(),
        1,
        "{}",
        wrong.text
    );
    assert!(!wrong.text.contains("someone@else.test"), "{}", wrong.text);
}

#[tokio::test]
async fn wrong_passwords_from_one_visitor_never_lock_out_another() {
    let app = demo_app().await;
    let mut limited = false;
    // Past both limits: 5 failures per account, 20 attempts per address.
    for _ in 0..21 {
        let wrong = app
            .post("/login")
            .header("cf-connecting-ip", "203.0.113.7")
            .form(&[
                ("email", EMAIL),
                ("password", "a wrong guess"),
                ("next", "/"),
            ])
            .send()
            .await;
        limited |= wrong.status == StatusCode::TOO_MANY_REQUESTS;
    }
    assert!(limited, "the guessing visitor is still limited by address");
    sign_in_from(&app, "198.51.100.2").await;
}

#[tokio::test]
async fn signing_out_still_works() {
    let app = demo_app().await;
    let session = sign_in(&app).await;
    let out = app.post("/logout").cookie(&session).send().await;
    assert!(
        out.status.is_redirection() || out.status.is_success(),
        "{}",
        out.status
    );
    let home = app.get("/").cookie(&session).send().await;
    assert!(
        home.status.is_redirection(),
        "still signed in: {}",
        home.status
    );
}

#[tokio::test]
async fn outside_a_demo_there_is_no_inbox_or_notice() {
    let app = app().await;
    let session = app.setup().await;
    let missing = app.get("/inbox").cookie(&session).send().await;
    assert_eq!(missing.status, StatusCode::NOT_FOUND);
    let home = app.get("/").cookie(&session).send().await;
    assert!(!home.text.contains("href=\"/inbox\""));
    let login = app.get("/login").send().await;
    assert!(!login.text.contains("demo-notice"));
    assert!(!login.text.contains(PASSWORD));
    assert!(!login.text.contains(EMAIL));
}

/// A visitor's status page, which they may share, gives nobody their
/// login: a sandbox's owner has an address apart from its page and a
/// password of their own, so the published one signs nobody in to it.
#[tokio::test]
async fn nobody_signs_in_to_a_sandbox_but_its_visitor() {
    let app = demo_app().await;
    let session = sign_in(&app).await;
    let account = account_of_session(&app, &session).await;
    let page = slug(&app, account).await;
    let owner = app.store.users(account).await.unwrap().remove(0);
    let tag = page.trim_start_matches("acme-");
    assert!(!owner.email.contains(tag), "{} and {page}", owner.email);
    let login = app
        .post("/login")
        .header("cf-connecting-ip", "198.51.100.9")
        .form(&[
            ("email", &owner.email),
            ("password", PASSWORD),
            ("next", "/"),
        ])
        .send()
        .await;
    assert!(login.session().is_none(), "{}", login.status);
    assert_eq!(login.status, StatusCode::UNPROCESSABLE_ENTITY);
}

/// One IPv6 client usually holds a whole /64, so its addresses share one
/// allowance of new sandboxes.
#[tokio::test]
async fn ipv6_visitors_count_by_their_64() {
    let app = demo_app_with(DemoSettings {
        starts_per_hour: 1,
        ..DemoSettings::default()
    })
    .await;
    sign_in_from(&app, "2001:db8:1:2::1").await;
    let again = app
        .post("/login")
        .header("cf-connecting-ip", "2001:db8:1:2:ffff:ffff:ffff:ffff")
        .form(&[("email", EMAIL), ("password", PASSWORD), ("next", "/")])
        .send()
        .await;
    assert_eq!(again.status, StatusCode::TOO_MANY_REQUESTS);
    sign_in_from(&app, "2001:db8:1:3::1").await;
}

fn new_monitor(name: &str) -> [(&str, &str); 8] {
    [
        ("name", name),
        ("type", "http"),
        ("url", "https://example.com"),
        ("interval", "60"),
        ("timeout", "10"),
        ("failure_threshold", "1"),
        ("method", "GET"),
        ("accepted_status", "200-299"),
    ]
}

/// A sandbox's writes are made one at a time, so many at once cannot
/// slip past its monitor limit together.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn writes_at_once_never_pass_the_monitor_limit() {
    let app = std::sync::Arc::new(demo_app().await);
    let session = sign_in(&app).await;
    let account = account_of_session(&app, &session).await;
    let limit = DemoSettings::default().limits.max_monitors.unwrap() as usize;
    let room = limit - app.store.monitors(account).await.unwrap().len();
    let mut writes = tokio::task::JoinSet::new();
    for n in 0..room + 6 {
        let (app, session) = (app.clone(), session.clone());
        writes.spawn(async move {
            app.post("/monitors")
                .cookie(&session)
                .form(&new_monitor(&format!("Mine {n}")))
                .send()
                .await
                .status
        });
    }
    let statuses = writes.join_all().await;
    assert_eq!(
        app.store.monitors(account).await.unwrap().len(),
        limit,
        "{statuses:?}"
    );
}

/// A sandbox's visitor may make a few writes an hour, so no sandbox can
/// fill the database; and none may be large.
#[tokio::test]
async fn a_sandbox_writes_a_limited_amount() {
    let app = demo_app_with(DemoSettings {
        writes_per_hour: 2,
        ..DemoSettings::default()
    })
    .await;
    let session = sign_in(&app).await;
    let account = account_of_session(&app, &session).await;
    let id = running_monitor(&app, account).await;
    for _ in 0..2 {
        let pause = app
            .post(&format!("/monitors/{id}/pause"))
            .cookie(&session)
            .send()
            .await;
        assert!(
            pause.status.is_success() || pause.status.is_redirection(),
            "{}",
            pause.status
        );
    }
    let third = app
        .post(&format!("/monitors/{id}/resume"))
        .cookie(&session)
        .send()
        .await;
    assert_eq!(third.status, StatusCode::TOO_MANY_REQUESTS);
    app.clock.advance(Duration::from_secs(61 * 60));
    let later = app
        .post(&format!("/monitors/{id}/resume"))
        .cookie(&session)
        .send()
        .await;
    assert_ne!(later.status, StatusCode::TOO_MANY_REQUESTS);

    let big = "x".repeat(uptimefish_web::demo::WRITE_BODY_BYTES + 1);
    let large = app
        .post("/monitors")
        .cookie(&session)
        .form(&new_monitor(&big))
        .send()
        .await;
    assert_eq!(large.status, StatusCode::PAYLOAD_TOO_LARGE);
}

/// A visitor who used up their writes can still sign out.
#[tokio::test]
async fn signing_out_is_never_refused() {
    let app = demo_app_with(DemoSettings {
        writes_per_hour: 1,
        ..DemoSettings::default()
    })
    .await;
    let session = sign_in(&app).await;
    let account = account_of_session(&app, &session).await;
    let id = running_monitor(&app, account).await;
    for _ in 0..2 {
        app.post(&format!("/monitors/{id}/pause"))
            .cookie(&session)
            .send()
            .await;
    }
    let out = app.post("/logout").cookie(&session).send().await;
    assert_ne!(out.status, StatusCode::TOO_MANY_REQUESTS);
    let home = app.get("/").cookie(&session).send().await;
    assert!(
        home.status.is_redirection(),
        "still signed in: {}",
        home.status
    );
}

/// Anyone may subscribe to a sandbox's status page, signed out, so the
/// subscriptions taken have a budget across the whole demo; those refused
/// for other reasons do not use it up, and heartbeat pings have none.
#[tokio::test]
async fn signed_out_subscriptions_have_a_budget_across_the_demo() {
    let app = demo_app_with(DemoSettings {
        subscriptions_per_hour: 1,
        ..DemoSettings::default()
    })
    .await;
    let session = sign_in(&app).await;
    let account = account_of_session(&app, &session).await;
    let slug = slug(&app, account).await;
    let subscribe = |page: String, ip: &'static str, email: &'static str| {
        let app = &app;
        async move {
            app.post(&format!("/status/{page}/subscribe"))
                .plain()
                .header("cf-connecting-ip", ip)
                .form(&[("email", email)])
                .send()
                .await
                .status
        }
    };
    for _ in 0..3 {
        let refused = subscribe("no-such-page".into(), "198.51.100.30", "x@example.net").await;
        assert_eq!(refused, StatusCode::NOT_FOUND);
        let ping = app.get("/ping/not-a-token").send().await;
        assert_ne!(ping.status, StatusCode::TOO_MANY_REQUESTS);
    }
    let first = subscribe(slug.clone(), "198.51.100.20", "a@example.net").await;
    assert!(first.is_success() || first.is_redirection(), "{first}");
    let second = app
        .post(&format!("/status/{slug}/subscribe"))
        .plain()
        .header("cf-connecting-ip", "198.51.100.21")
        .form(&[("email", "b@example.net")])
        .send()
        .await;
    assert_eq!(second.status, StatusCode::TOO_MANY_REQUESTS);
    let retry: u64 = second.header("retry-after").unwrap().parse().unwrap();
    assert!(retry > 50 * 60, "{retry}");

    app.clock.advance(Duration::from_secs(61 * 60));
    let later = subscribe(slug, "198.51.100.22", "c@example.net").await;
    assert_ne!(later, StatusCode::TOO_MANY_REQUESTS);
}

/// One client, an IPv6 one by its /64, takes only its share of the demo's
/// subscriptions, and many at once cannot pass the demo's together.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn subscriptions_are_shared_out_and_held_while_handled() {
    let app = std::sync::Arc::new(
        demo_app_with(DemoSettings {
            subscriptions_per_hour: 3,
            subscriptions_per_client: 2,
            ..DemoSettings::default()
        })
        .await,
    );
    let session = sign_in(&app).await;
    let account = account_of_session(&app, &session).await;
    let slug = slug(&app, account).await;
    let subscribe = |ip: String, email: String| {
        let (app, slug) = (app.clone(), slug.clone());
        async move {
            app.post(&format!("/status/{slug}/subscribe"))
                .plain()
                .header("cf-connecting-ip", &ip)
                .form(&[("email", email.as_str())])
                .send()
                .await
                .status
        }
    };
    let taken = |status: StatusCode| status.is_success() || status.is_redirection();
    assert!(taken(
        subscribe("2001:db8:5:6::1".into(), "a@example.net".into()).await
    ));
    assert!(taken(
        subscribe("2001:db8:5:6::2".into(), "b@example.net".into()).await
    ));
    let third = subscribe("2001:db8:5:6::3".into(), "c@example.net".into()).await;
    assert_eq!(third, StatusCode::TOO_MANY_REQUESTS);

    // One slot left in the demo's; many clients ask at once.
    let mut asks = tokio::task::JoinSet::new();
    for n in 0..8 {
        asks.spawn(subscribe(
            format!("198.51.100.{}", 40 + n),
            format!("m{n}@example.net"),
        ));
    }
    let statuses = asks.join_all().await;
    assert_eq!(
        statuses.iter().filter(|s| taken(**s)).count(),
        1,
        "{statuses:?}"
    );
}

/// A cron job's ping is never refused, even with its visitor's cookie
/// past their write budget.
#[tokio::test]
async fn pings_are_never_refused_by_the_demo() {
    let app = demo_app_with(DemoSettings {
        writes_per_hour: 0,
        ..DemoSettings::default()
    })
    .await;
    let session = sign_in(&app).await;
    let ping = app.post("/ping/not-a-token").cookie(&session).send().await;
    assert_ne!(ping.status, StatusCode::TOO_MANY_REQUESTS);
}

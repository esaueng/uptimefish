//! Status-page subscribers and server secrets.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use uptimefish_core::{MonitorId, Timestamp};
use uptimefish_storage::{
    AccountId, ClaimClock, MaintenanceInput, Page, StatusPage, StatusPageMonitor, Storage,
    StorageError, SubscriberId, Subscription,
};

use crate::harness::{BASE, Backend, HOUR, account, backend_suite, monitor, suite, ts};
use crate::labels::not_found;
use crate::sections::page;

suite!(
    subscribe_confirm_and_leave,
    engine_finds_confirmed_subscribers,
    subscribers_stay_in_their_account,
    unconfirmed_subscribers_are_pruned,
    server_secrets_keep_the_first_value
);

backend_suite!(
    a_claim_on_the_database_clock_keeps_its_cooldown,
    a_lock_wait_does_not_shorten_the_cooldown
);

fn ms(n: i64) -> Duration {
    Duration::from_millis(u64::try_from(n).unwrap())
}

fn wall_clock() -> Timestamp {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    ts(i64::try_from(since.as_millis()).unwrap())
}

async fn setup(store: &dyn Storage, name: &str) -> (AccountId, MonitorId, StatusPage) {
    let account = account(store, name).await.id;
    let id = store
        .create_monitor(account, &monitor("api"), None, ts(0))
        .await
        .unwrap()
        .monitor
        .id;
    let mut input = page(&name.to_lowercase());
    input.subscriptions_enabled = Some(true);
    let page = store
        .create_status_page(account, &input, ts(0))
        .await
        .unwrap();
    store
        .set_status_page_monitors(
            account,
            page.id,
            &[StatusPageMonitor {
                monitor: id,
                display_name: Some("Public API".into()),
            }],
        )
        .await
        .unwrap();
    (account, id, page)
}

async fn subscribe_confirm_and_leave(store: Arc<dyn Storage>) {
    let (acme, _, page) = setup(&*store, "Acme").await;
    let created = match store
        .subscribe(acme, page.id, "Ann@Example.com", b"nonce-1", ts(1))
        .await
        .unwrap()
    {
        Subscription::Created(s) => s,
        other => panic!("{other:?}"),
    };
    assert_eq!(created.email, "Ann@Example.com");
    assert_eq!(created.token_nonce, b"nonce-1");
    assert_eq!(created.page, page.id);
    assert_eq!(created.account, acme);
    assert!(!created.is_confirmed());
    assert_eq!(created.confirmation_sent_at, None);

    // Asking again, in any case, finds the same pending subscriber and
    // keeps its nonce.
    let again = store
        .subscribe(acme, page.id, "ann@example.COM", b"nonce-2", ts(2))
        .await
        .unwrap();
    assert!(
        matches!(&again, Subscription::Pending(s) if s.id == created.id && s.token_nonce == b"nonce-1")
    );

    // One claim wins until its cooldown has passed, and stores its time; a
    // failed send gives it back only if no later claim replaced it.
    let claim = |at: i64, cooldown: i64| {
        store.claim_confirmation(created.id, ClaimClock::Fixed(ts(at)), ms(cooldown))
    };
    assert_eq!(claim(3, 3).await.unwrap(), Some(ts(3)));
    assert_eq!(claim(3, 3).await.unwrap(), None);
    store
        .unclaim_confirmation(created.id, ts(2), None)
        .await
        .unwrap();
    assert_eq!(
        store
            .subscriber(created.id)
            .await
            .unwrap()
            .unwrap()
            .confirmation_sent_at,
        Some(ts(3)),
        "another claim's time stays"
    );
    store
        .unclaim_confirmation(created.id, ts(3), None)
        .await
        .unwrap();
    assert_eq!(claim(3, 3).await.unwrap(), Some(ts(3)));
    assert_eq!(
        claim(3, 0).await.unwrap(),
        Some(ts(3)),
        "a send a whole cooldown ago is old enough"
    );
    assert_eq!(
        store.count_subscribers(acme).await.unwrap(),
        0,
        "a pending subscriber is not counted"
    );
    let confirmed = store.confirm_subscriber(created.id, ts(4)).await.unwrap();
    assert_eq!(store.count_subscribers(acme).await.unwrap(), 1);
    assert_eq!(confirmed.confirmation_sent_at, Some(ts(3)));
    assert_eq!(confirmed.confirmed_at, Some(ts(4)));
    let twice = store.confirm_subscriber(created.id, ts(5)).await.unwrap();
    assert_eq!(
        twice.confirmed_at,
        Some(ts(4)),
        "the first confirmation counts"
    );
    assert!(matches!(
        store
            .subscribe(acme, page.id, "ANN@example.com", b"n", ts(6))
            .await
            .unwrap(),
        Subscription::Confirmed(_)
    ));
    assert!(matches!(
        store
            .subscribe(acme, page.id, "not an email", b"n", ts(6))
            .await,
        Err(StorageError::Invalid(_))
    ));

    let other = store
        .subscribe(acme, page.id, "bob@example.com", b"n", ts(7))
        .await
        .unwrap()
        .subscriber()
        .clone();
    let listed: Vec<SubscriberId> = store
        .page_subscribers(acme, page.id, Page::first(10))
        .await
        .unwrap()
        .into_iter()
        .map(|s| s.id)
        .collect();
    assert_eq!(listed, vec![other.id, created.id], "newest first");
    assert_eq!(
        store
            .page_subscribers(acme, page.id, Page::new(1, 1))
            .await
            .unwrap()[0]
            .id,
        created.id
    );

    assert_eq!(store.subscriber(created.id).await.unwrap(), Some(twice));
    assert!(store.delete_subscriber(created.id).await.unwrap());
    assert!(!store.delete_subscriber(created.id).await.unwrap());
    assert_eq!(store.subscriber(created.id).await.unwrap(), None);
    store
        .remove_page_subscriber(acme, page.id, other.id)
        .await
        .unwrap();
    not_found(store.remove_page_subscriber(acme, page.id, other.id).await);

    // Deleting the page deletes its subscribers.
    let third = store
        .subscribe(acme, page.id, "cy@example.com", b"n", ts(8))
        .await
        .unwrap()
        .subscriber()
        .id;
    store.delete_status_page(acme, page.id).await.unwrap();
    assert_eq!(store.subscriber(third).await.unwrap(), None);
}

async fn engine_finds_confirmed_subscribers(store: Arc<dyn Storage>) {
    let (acme, id, page) = setup(&*store, "Acme").await;
    let pending = store
        .subscribe(acme, page.id, "pending@example.com", b"n", ts(1))
        .await
        .unwrap()
        .subscriber()
        .id;
    let confirmed = store
        .subscribe(acme, page.id, "yes@example.com", b"n", ts(1))
        .await
        .unwrap()
        .subscriber()
        .id;
    store.confirm_subscriber(confirmed, ts(2)).await.unwrap();
    let targets = store.monitor_subscribers(id).await.unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].subscriber.id, confirmed);
    assert_eq!(targets[0].page_title, page.title);
    assert_eq!(targets[0].page_slug, page.slug);
    assert_eq!(targets[0].monitor_name.as_deref(), Some("Public API"));
    let _ = pending;

    let window = store
        .create_maintenance(
            acme,
            &MaintenanceInput {
                title: "Upgrade".into(),
                description: String::new(),
                starts_at: ts(BASE),
                ends_at: ts(BASE + HOUR),
                monitors: vec![id],
            },
            ts(1),
        )
        .await
        .unwrap();
    let targets = store.maintenance_subscribers(window.id).await.unwrap();
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].subscriber.id, confirmed);

    // Nobody hears from a page that turns subscriptions off or unpublishes.
    let mut input = page_input(&page);
    input.subscriptions_enabled = Some(false);
    store
        .update_status_page(acme, page.id, &input, ts(3))
        .await
        .unwrap();
    assert!(store.monitor_subscribers(id).await.unwrap().is_empty());
    assert!(
        store
            .maintenance_subscribers(window.id)
            .await
            .unwrap()
            .is_empty()
    );
    input.subscriptions_enabled = Some(true);
    input.published = false;
    store
        .update_status_page(acme, page.id, &input, ts(4))
        .await
        .unwrap();
    assert!(store.monitor_subscribers(id).await.unwrap().is_empty());
    // Or once the monitor is off the page.
    input.published = true;
    store
        .update_status_page(acme, page.id, &input, ts(5))
        .await
        .unwrap();
    assert_eq!(store.monitor_subscribers(id).await.unwrap().len(), 1);
    store
        .set_status_page_monitors(acme, page.id, &[])
        .await
        .unwrap();
    assert!(store.monitor_subscribers(id).await.unwrap().is_empty());
}

fn page_input(page: &StatusPage) -> uptimefish_storage::StatusPageInput {
    uptimefish_storage::StatusPageInput {
        slug: page.slug.clone(),
        title: page.title.clone(),
        description: page.description.clone(),
        published: page.published,
        custom_hostname: page.custom_hostname.clone(),
        bar_window: Some(page.bar_window),
        look: Some(page.look),
        subscriptions_enabled: Some(page.subscriptions_enabled),
        use_theme: Some(page.use_theme),
    }
}

async fn subscribers_stay_in_their_account(store: Arc<dyn Storage>) {
    let (acme, _, ours) = setup(&*store, "Acme").await;
    let (other, theirs_monitor, theirs) = setup(&*store, "Other").await;
    not_found(
        store
            .subscribe(acme, theirs.id, "ann@example.com", b"n", ts(1))
            .await,
    );
    let theirs_sub = store
        .subscribe(other, theirs.id, "ann@example.com", b"n", ts(1))
        .await
        .unwrap()
        .subscriber()
        .id;
    store.confirm_subscriber(theirs_sub, ts(2)).await.unwrap();
    assert_eq!(store.count_subscribers(other).await.unwrap(), 1);
    assert_eq!(store.count_subscribers(acme).await.unwrap(), 0);
    not_found(
        store
            .page_subscribers(acme, theirs.id, Page::first(10))
            .await,
    );
    not_found(
        store
            .remove_page_subscriber(acme, theirs.id, theirs_sub)
            .await,
    );
    not_found(
        store
            .remove_page_subscriber(acme, ours.id, theirs_sub)
            .await,
    );
    assert!(store.subscriber(theirs_sub).await.unwrap().is_some());
    assert!(
        store
            .page_subscribers(acme, ours.id, Page::first(10))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .monitor_subscribers(theirs_monitor)
            .await
            .unwrap()
            .len(),
        1
    );
}

async fn unconfirmed_subscribers_are_pruned(store: Arc<dyn Storage>) {
    let (acme, _, page) = setup(&*store, "Acme").await;
    let old = store
        .subscribe(acme, page.id, "old@example.com", b"n", ts(1))
        .await
        .unwrap()
        .subscriber()
        .id;
    let kept = store
        .subscribe(acme, page.id, "kept@example.com", b"n", ts(1))
        .await
        .unwrap()
        .subscriber()
        .id;
    store.confirm_subscriber(kept, ts(2)).await.unwrap();
    let new = store
        .subscribe(acme, page.id, "new@example.com", b"n", ts(100))
        .await
        .unwrap()
        .subscriber()
        .id;
    // Made long ago, but just sent a new link.
    let resent = store
        .subscribe(acme, page.id, "resent@example.com", b"n", ts(1))
        .await
        .unwrap()
        .subscriber()
        .id;
    assert!(
        store
            .claim_confirmation(resent, ClaimClock::Fixed(ts(60)), ms(60))
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        store.prune_unconfirmed_subscribers(ts(50)).await.unwrap(),
        1
    );
    assert_eq!(store.subscriber(old).await.unwrap(), None);
    assert!(store.subscriber(kept).await.unwrap().is_some());
    assert!(store.subscriber(new).await.unwrap().is_some());
    assert!(store.subscriber(resent).await.unwrap().is_some());
    // Gone or confirmed subscribers cannot be claimed, so no link is sent.
    for gone_or_confirmed in [old, kept] {
        let claimed = store
            .claim_confirmation(gone_or_confirmed, ClaimClock::Fixed(ts(70)), ms(0))
            .await
            .unwrap();
        assert_eq!(claimed, None);
    }
}

async fn server_secrets_keep_the_first_value(store: Arc<dyn Storage>) {
    let first = store.server_secret("links", b"first").await.unwrap();
    assert_eq!(first, b"first");
    assert_eq!(
        store.server_secret("links", b"second").await.unwrap(),
        b"first"
    );
    assert_eq!(store.server_secret("other", b"x").await.unwrap(), b"x");
    assert!(store.server_secret("", b"x").await.is_err());
}

async fn a_claim_on_the_database_clock_keeps_its_cooldown(backend: &Backend) {
    let store = &*backend.store;
    let (acme, _, page) = setup(store, "acme").await;
    let id = store
        .subscribe(acme, page.id, "ann@example.com", b"n", ts(1))
        .await
        .unwrap()
        .subscriber()
        .id;
    let cooldown = Duration::from_secs(600);
    // The database runs on this machine's clock (Postgres in CI too), so its
    // reading falls between these, give or take a second.
    let before = wall_clock();
    let at = store
        .claim_confirmation(id, ClaimClock::Database, cooldown)
        .await
        .unwrap()
        .expect("the first claim wins");
    let after = wall_clock();
    assert!(
        at.as_unix_millis() >= before.as_unix_millis() - 1_000
            && at.as_unix_millis() <= after.as_unix_millis() + 1_000,
        "{at:?} not between {before:?} and {after:?}"
    );
    let stored = store.subscriber(id).await.unwrap().unwrap();
    assert_eq!(
        stored.confirmation_sent_at,
        Some(at),
        "returns what it stored"
    );
    assert_eq!(
        store
            .claim_confirmation(id, ClaimClock::Database, cooldown)
            .await
            .unwrap(),
        None,
        "within the cooldown"
    );
    let again = store
        .claim_confirmation(id, ClaimClock::Database, Duration::ZERO)
        .await
        .unwrap()
        .expect("no cooldown left");
    assert!(again >= at);
}

async fn a_lock_wait_does_not_shorten_the_cooldown(backend: &Backend) {
    let store = backend.store.clone();
    let (acme, _, page) = setup(&*store, "acme").await;
    let id = store
        .subscribe(acme, page.id, "ann@example.com", b"n", ts(1))
        .await
        .unwrap()
        .subscriber()
        .id;

    // Another connection holds the row (in SQLite, the write lock) while
    // the claim waits for it.
    let mut holder = backend.hold_row("status_page_subscribers", id.0).await;
    let claim = tokio::spawn(async move {
        store
            .claim_confirmation(id, ClaimClock::Database, Duration::ZERO)
            .await
    });
    holder.wait_for_waiter().await;
    assert!(!claim.is_finished(), "the claim waits for the lock");
    let released = holder.release().await;

    // The claim's time is read after the wait, so the next cooldown runs
    // from when the claim took effect, not from before it waited.
    let at = claim.await.unwrap().unwrap().expect("the claim wins");
    assert!(
        at >= released,
        "claimed at {at:?}, before the lock was released at {released:?}"
    );
    let stored = backend.store.subscriber(id).await.unwrap().unwrap();
    assert_eq!(stored.confirmation_sent_at, Some(at));
}

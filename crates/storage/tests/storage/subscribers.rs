//! Status-page subscribers and server secrets.

use std::sync::Arc;

use uptimeworker_core::MonitorId;
use uptimeworker_storage::{
    AccountId, MaintenanceInput, Page, StatusPage, StatusPageMonitor, Storage, StorageError,
    SubscriberId, Subscription,
};

use crate::harness::{BASE, HOUR, account, monitor, suite, ts};
use crate::labels::not_found;
use crate::sections::page;

suite!(
    subscribe_confirm_and_leave,
    engine_finds_confirmed_subscribers,
    subscribers_stay_in_their_account,
    unconfirmed_subscribers_are_pruned,
    server_secrets_keep_the_first_value
);

async fn setup(store: &dyn Storage, name: &str) -> (AccountId, MonitorId, StatusPage) {
    let account = account(store, name).await.id;
    let id = store
        .create_monitor(account, &monitor("api"), None, ts(0))
        .await
        .unwrap()
        .monitor
        .id;
    let mut input = page(&name.to_lowercase());
    input.subscriptions_enabled = true;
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

    // One claim wins until `since` passes it; a failed send gives it back
    // only if no later claim replaced it.
    assert!(
        store
            .claim_confirmation(created.id, ts(3), ts(0))
            .await
            .unwrap()
    );
    assert!(
        !store
            .claim_confirmation(created.id, ts(3), ts(0))
            .await
            .unwrap()
    );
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
    assert!(
        store
            .claim_confirmation(created.id, ts(3), ts(0))
            .await
            .unwrap()
    );
    assert!(
        store
            .claim_confirmation(created.id, ts(3), ts(3))
            .await
            .unwrap(),
        "a claim at or before `since` is old enough"
    );
    let confirmed = store.confirm_subscriber(created.id, ts(4)).await.unwrap();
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
    input.subscriptions_enabled = false;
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
    input.subscriptions_enabled = true;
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

fn page_input(page: &StatusPage) -> uptimeworker_storage::StatusPageInput {
    uptimeworker_storage::StatusPageInput {
        slug: page.slug.clone(),
        title: page.title.clone(),
        description: page.description.clone(),
        published: page.published,
        custom_hostname: page.custom_hostname.clone(),
        bar_window: page.bar_window,
        subscriptions_enabled: page.subscriptions_enabled,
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
            .claim_confirmation(resent, ts(60), ts(0))
            .await
            .unwrap()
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
    assert!(!store.claim_confirmation(old, ts(70), ts(70)).await.unwrap());
    assert!(
        !store
            .claim_confirmation(kept, ts(70), ts(70))
            .await
            .unwrap()
    );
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

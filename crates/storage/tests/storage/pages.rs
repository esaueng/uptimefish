//! Status pages and their monitors.

use std::sync::Arc;

use uptimefish_core::MonitorId;
use uptimefish_storage::{ConflictKind, StatusPageInput, StatusPageMonitor, Storage, StorageError};

use crate::harness::{account, monitor, now, suite, ts};

suite!(
    pages_round_trip,
    the_theme_choice_is_kept_unless_given,
    the_theme_and_its_pages_are_read_together,
    slugs_and_hostnames_are_unique,
    page_monitors
);

fn page(slug: &str, host: Option<&str>) -> StatusPageInput {
    StatusPageInput {
        slug: slug.into(),
        title: "Acme status".into(),
        description: "Live status of Acme services.".into(),
        published: true,
        custom_hostname: host.map(Into::into),
        bar_window: Some(uptimefish_storage::BarWindow::Days90),
        look: Default::default(),
        subscriptions_enabled: Some(false),
        use_theme: None,
    }
}

async fn pages_round_trip(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let created = store
        .create_status_page(acme.id, &page("acme", Some("Status.Acme.io")), ts(1))
        .await
        .unwrap();
    assert_eq!(created.account, acme.id);
    assert_eq!(created.custom_hostname.as_deref(), Some("status.acme.io"));
    assert_eq!(
        store.status_page(acme.id, created.id).await.unwrap(),
        created
    );
    assert_eq!(
        store.status_pages(acme.id).await.unwrap(),
        std::slice::from_ref(&created)
    );
    assert_eq!(
        store.status_page_by_slug("acme").await.unwrap(),
        Some(created.clone())
    );
    assert_eq!(
        store
            .status_page_by_hostname("STATUS.acme.io.")
            .await
            .unwrap(),
        Some(created.clone())
    );
    assert_eq!(store.status_page_by_slug("nope").await.unwrap(), None);
    assert_eq!(store.status_page_by_slug("Not A Slug").await.unwrap(), None);
    assert_eq!(
        store.status_page_by_hostname("bad host").await.unwrap(),
        None
    );

    let mut change = page("acme-status", None);
    change.published = false;
    let updated = store
        .update_status_page(acme.id, created.id, &change, ts(2))
        .await
        .unwrap();
    assert_eq!(updated.slug, "acme-status");
    assert!(!updated.published);
    assert_eq!(updated.custom_hostname, None);
    assert_eq!(store.status_page_by_slug("acme").await.unwrap(), None);
    assert_eq!(
        store.status_page_by_slug("acme-status").await.unwrap(),
        Some(updated),
        "unpublished pages are returned; the web crate checks the flag"
    );

    for bad in [
        page("Acme", None),
        page("-acme", None),
        page("a", Some("localhost")),
    ] {
        assert!(matches!(
            store.create_status_page(acme.id, &bad, now()).await,
            Err(StorageError::Invalid(_))
        ));
    }

    store.delete_status_page(acme.id, created.id).await.unwrap();
    assert!(matches!(
        store.status_page(acme.id, created.id).await,
        Err(StorageError::NotFound)
    ));
    assert!(matches!(
        store.delete_status_page(acme.id, created.id).await,
        Err(StorageError::NotFound)
    ));
}

async fn the_theme_choice_is_kept_unless_given(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let plain = store
        .create_status_page(acme.id, &page("plain", None), ts(1))
        .await
        .unwrap();
    assert!(!plain.use_theme);
    let mut input = page("acme", None);
    input.use_theme = Some(true);
    let created = store
        .create_status_page(acme.id, &input, ts(1))
        .await
        .unwrap();
    assert!(created.use_theme);
    input.use_theme = None;
    input.title = "Renamed".into();
    let kept = store
        .update_status_page(acme.id, created.id, &input, ts(2))
        .await
        .unwrap();
    assert!(kept.use_theme);
    assert_eq!(kept.title, "Renamed");
    input.use_theme = Some(false);
    let off = store
        .update_status_page(acme.id, created.id, &input, ts(3))
        .await
        .unwrap();
    assert!(!off.use_theme);
    assert_eq!(store.status_page(acme.id, created.id).await.unwrap(), off);
}

async fn the_theme_and_its_pages_are_read_together(store: Arc<dyn Storage>) {
    let key = "appearance.theme";
    let acme = account(&*store, "Acme").await;
    let other = account(&*store, "Other").await;
    assert_eq!(
        store.setting_and_theme_shown(acme.id, key).await.unwrap(),
        (None, false)
    );
    let pack = serde_json::json!({ "schema": 1, "name": "Square", "radius": 0 });
    store.set_setting(acme.id, key, &pack).await.unwrap();
    assert_eq!(
        store.setting_and_theme_shown(acme.id, key).await.unwrap(),
        (Some(pack.clone()), false)
    );
    // Only a published page with the theme on and the fish look shows it.
    let mut input = page("acme", None);
    input.look = Some(uptimefish_storage::PageLook::Fish);
    input.use_theme = Some(true);
    input.published = false;
    let created = store
        .create_status_page(acme.id, &input, ts(1))
        .await
        .unwrap();
    let mut basic = page("basic", None);
    basic.use_theme = Some(true);
    store
        .create_status_page(acme.id, &basic, ts(1))
        .await
        .unwrap();
    let mut off = page("off", None);
    off.look = Some(uptimefish_storage::PageLook::Fish);
    store
        .create_status_page(acme.id, &off, ts(1))
        .await
        .unwrap();
    // Another account's page shows only its own theme.
    let mut theirs = page("theirs", None);
    theirs.look = Some(uptimefish_storage::PageLook::Fish);
    theirs.use_theme = Some(true);
    store
        .create_status_page(other.id, &theirs, ts(1))
        .await
        .unwrap();
    assert!(!store.setting_and_theme_shown(acme.id, key).await.unwrap().1);
    input.published = true;
    store
        .update_status_page(acme.id, created.id, &input, ts(2))
        .await
        .unwrap();
    assert_eq!(
        store.setting_and_theme_shown(acme.id, key).await.unwrap(),
        (Some(pack), true)
    );
    assert_eq!(
        store.setting_and_theme_shown(other.id, key).await.unwrap(),
        (None, true)
    );
}

async fn slugs_and_hostnames_are_unique(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let other = account(&*store, "Other").await;
    store
        .create_status_page(acme.id, &page("acme", Some("status.acme.io")), now())
        .await
        .unwrap();
    assert!(matches!(
        store
            .create_status_page(other.id, &page("acme", None), now())
            .await,
        Err(StorageError::Conflict(ConflictKind::Slug))
    ));
    assert!(matches!(
        store
            .create_status_page(other.id, &page("other", Some("STATUS.ACME.IO")), now())
            .await,
        Err(StorageError::Conflict(ConflictKind::Hostname))
    ));
    // Pages without a hostname do not clash with each other.
    let a = store
        .create_status_page(other.id, &page("other", None), now())
        .await
        .unwrap();
    store
        .create_status_page(other.id, &page("other-2", None), now())
        .await
        .unwrap();
    assert!(matches!(
        store
            .update_status_page(other.id, a.id, &page("acme", None), now())
            .await,
        Err(StorageError::Conflict(ConflictKind::Slug))
    ));
}

async fn page_monitors(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let other = account(&*store, "Other").await;
    let created = store
        .create_status_page(acme.id, &page("acme", None), now())
        .await
        .unwrap();
    let mut ids = Vec::new();
    for name in ["api", "web", "db"] {
        ids.push(
            store
                .create_monitor(acme.id, &monitor(name), None, now())
                .await
                .unwrap()
                .monitor
                .id,
        );
    }
    let foreign = store
        .create_monitor(other.id, &monitor("theirs"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    let entry = |monitor: MonitorId, name: Option<&str>| StatusPageMonitor {
        monitor,
        display_name: name.map(Into::into),
    };

    let order = [
        entry(ids[2], Some("Database")),
        entry(ids[0], None),
        entry(ids[1], Some("Website")),
    ];
    store
        .set_status_page_monitors(acme.id, created.id, &order)
        .await
        .unwrap();
    assert_eq!(
        store
            .status_page_monitors(acme.id, created.id)
            .await
            .unwrap(),
        order
    );

    // Refused changes leave the list as it was.
    assert!(matches!(
        store
            .set_status_page_monitors(
                acme.id,
                created.id,
                &[entry(ids[0], None), entry(foreign, None)]
            )
            .await,
        Err(StorageError::NotFound)
    ));
    assert!(matches!(
        store
            .set_status_page_monitors(
                acme.id,
                created.id,
                &[entry(ids[0], None), entry(ids[0], None)]
            )
            .await,
        Err(StorageError::Invalid(_))
    ));
    assert_eq!(
        store
            .status_page_monitors(acme.id, created.id)
            .await
            .unwrap(),
        order
    );

    // Deleting a monitor removes it from the page.
    store.delete_monitor(acme.id, ids[2]).await.unwrap();
    assert_eq!(
        store
            .status_page_monitors(acme.id, created.id)
            .await
            .unwrap(),
        order[1..]
    );
    store
        .set_status_page_monitors(acme.id, created.id, &[])
        .await
        .unwrap();
    assert!(
        store
            .status_page_monitors(acme.id, created.id)
            .await
            .unwrap()
            .is_empty()
    );
}

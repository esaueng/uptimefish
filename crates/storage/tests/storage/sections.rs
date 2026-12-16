//! Status-page sections and page settings.

use std::sync::Arc;

use uptimefish_core::MonitorId;
use uptimefish_storage::{
    BarWindow, PageLayout, SectionInput, StatusPageInput, StatusPageMonitor, Storage, StorageError,
};

use crate::harness::{account, monitor, suite, ts};
use crate::labels::not_found;

suite!(
    new_pages_get_one_section,
    sections_round_trip,
    page_settings_round_trip,
    sections_stay_in_their_account,
    replace_changes_all_or_nothing
);

pub fn page(slug: &str) -> StatusPageInput {
    StatusPageInput {
        slug: slug.into(),
        title: format!("{slug} status"),
        description: String::new(),
        published: true,
        custom_hostname: None,
        bar_window: Some(BarWindow::Hours24),
        look: Default::default(),
        subscriptions_enabled: Some(false),
        use_theme: None,
    }
}

fn listed(monitor: MonitorId, name: Option<&str>) -> StatusPageMonitor {
    StatusPageMonitor {
        monitor,
        display_name: name.map(Into::into),
    }
}

async fn monitors(store: &dyn Storage, account: uptimefish_storage::AccountId) -> Vec<MonitorId> {
    let mut ids = Vec::new();
    for name in ["a", "b", "c"] {
        ids.push(
            store
                .create_monitor(account, &monitor(name), None, ts(0))
                .await
                .unwrap()
                .monitor
                .id,
        );
    }
    ids
}

async fn new_pages_get_one_section(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let ids = monitors(&*store, acme).await;
    let created = store
        .create_status_page(acme, &page("acme"), ts(1))
        .await
        .unwrap();
    let sections = store.status_page_sections(acme, created.id).await.unwrap();
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0].name, "");
    assert!(sections[0].monitors.is_empty());

    // A flat list fills that one section and keeps its name.
    store
        .set_status_page_sections(
            acme,
            created.id,
            &[SectionInput {
                name: "Core".into(),
                monitors: vec![listed(ids[0], None)],
            }],
        )
        .await
        .unwrap();
    store
        .set_status_page_monitors(
            acme,
            created.id,
            &[listed(ids[1], Some("Web")), listed(ids[0], None)],
        )
        .await
        .unwrap();
    let sections = store.status_page_sections(acme, created.id).await.unwrap();
    assert_eq!(sections.len(), 1);
    assert_eq!(sections[0].name, "Core");
    assert_eq!(
        sections[0].monitors,
        vec![listed(ids[1], Some("Web")), listed(ids[0], None)]
    );
}

async fn sections_round_trip(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let ids = monitors(&*store, acme).await;
    let created = store
        .create_status_page(acme, &page("acme"), ts(1))
        .await
        .unwrap();
    let input = [
        SectionInput {
            name: "APIs".into(),
            monitors: vec![listed(ids[2], Some("Public API")), listed(ids[0], None)],
        },
        SectionInput {
            name: String::new(),
            monitors: vec![],
        },
        SectionInput {
            name: "Websites".into(),
            monitors: vec![listed(ids[1], None)],
        },
    ];
    store
        .set_status_page_sections(acme, created.id, &input)
        .await
        .unwrap();
    let sections = store.status_page_sections(acme, created.id).await.unwrap();
    let shape: Vec<(String, Vec<StatusPageMonitor>)> = sections
        .iter()
        .map(|s| (s.name.clone(), s.monitors.clone()))
        .collect();
    let expected: Vec<(String, Vec<StatusPageMonitor>)> = input
        .iter()
        .map(|s| (s.name.clone(), s.monitors.clone()))
        .collect();
    assert_eq!(shape, expected);
    assert_eq!(
        store.status_page_monitors(acme, created.id).await.unwrap(),
        vec![
            listed(ids[2], Some("Public API")),
            listed(ids[0], None),
            listed(ids[1], None)
        ],
        "flattened in display order"
    );

    // A monitor appears once across sections.
    let twice = [
        SectionInput {
            name: "A".into(),
            monitors: vec![listed(ids[0], None)],
        },
        SectionInput {
            name: "B".into(),
            monitors: vec![listed(ids[0], None)],
        },
    ];
    assert!(matches!(
        store
            .set_status_page_sections(acme, created.id, &twice)
            .await,
        Err(StorageError::Invalid(_))
    ));
    // Deleting a monitor takes it off the page.
    store.delete_monitor(acme, ids[0]).await.unwrap();
    let sections = store.status_page_sections(acme, created.id).await.unwrap();
    assert_eq!(sections.len(), 3, "unchanged by the failed write");
    assert_eq!(
        sections[0].monitors,
        vec![listed(ids[2], Some("Public API"))]
    );
}

async fn page_settings_round_trip(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let mut input = page("acme");
    input.bar_window = Some(BarWindow::Days90);
    input.subscriptions_enabled = Some(true);
    let created = store.create_status_page(acme, &input, ts(1)).await.unwrap();
    assert_eq!(created.bar_window, BarWindow::Days90);
    assert!(created.subscriptions_enabled);
    input.bar_window = Some(BarWindow::Hours24);
    input.subscriptions_enabled = Some(false);
    let updated = store
        .update_status_page(acme, created.id, &input, ts(2))
        .await
        .unwrap();
    assert_eq!(updated.bar_window, BarWindow::Hours24);
    assert!(!updated.subscriptions_enabled);
    assert_eq!(
        store.status_page_by_slug("acme").await.unwrap(),
        Some(updated.clone())
    );

    // Another admin changes both settings; an update made from a read taken
    // before that leaves them out, and their change stands.
    let mut other = input.clone();
    other.bar_window = Some(BarWindow::Days90);
    other.subscriptions_enabled = Some(true);
    store
        .update_status_page(acme, created.id, &other, ts(3))
        .await
        .unwrap();
    input.bar_window = None;
    input.subscriptions_enabled = None;
    input.title = "Acme Inc".into();
    let kept = store
        .update_status_page(acme, created.id, &input, ts(4))
        .await
        .unwrap();
    assert_eq!(kept.title, "Acme Inc");
    assert_eq!(kept.bar_window, BarWindow::Days90);
    assert!(kept.subscriptions_enabled);

    // Left out of a new page, they take the defaults.
    let mut blank = page("blank");
    blank.bar_window = None;
    blank.subscriptions_enabled = None;
    let blank = store.create_status_page(acme, &blank, ts(5)).await.unwrap();
    assert_eq!(blank.bar_window, BarWindow::Hours24);
    assert!(!blank.subscriptions_enabled);
}

async fn sections_stay_in_their_account(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let other = account(&*store, "Other").await.id;
    let ours = monitors(&*store, acme).await;
    let theirs = monitors(&*store, other).await;
    let mine = store
        .create_status_page(acme, &page("mine"), ts(1))
        .await
        .unwrap();
    let section = |monitor| SectionInput {
        name: "x".into(),
        monitors: vec![listed(monitor, None)],
    };
    not_found(
        store
            .set_status_page_sections(acme, mine.id, &[section(theirs[0])])
            .await,
    );
    not_found(
        store
            .set_status_page_sections(other, mine.id, &[section(theirs[0])])
            .await,
    );
    not_found(store.status_page_sections(other, mine.id).await);
    store
        .set_status_page_sections(acme, mine.id, &[section(ours[0])])
        .await
        .unwrap();
    assert_eq!(
        store.status_page_monitors(acme, mine.id).await.unwrap(),
        vec![listed(ours[0], None)]
    );
}

async fn replace_changes_all_or_nothing(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let other = account(&*store, "Other").await.id;
    let ours = monitors(&*store, acme).await;
    let theirs = monitors(&*store, other).await;
    let private = StatusPageInput {
        published: false,
        ..page("acme")
    };
    let made = store
        .create_status_page(acme, &private, ts(1))
        .await
        .unwrap();
    store
        .set_status_page_monitors(acme, made.id, &[listed(ours[0], None)])
        .await
        .unwrap();
    let public = StatusPageInput {
        title: "Public".into(),
        ..page("acme")
    };
    let sections = |monitor, name: &str| {
        PageLayout::Sections(vec![SectionInput {
            name: name.into(),
            monitors: vec![listed(monitor, None)],
        }])
    };

    // Another account's monitor, a name too long, or another account's
    // page: nothing changes.
    not_found(
        store
            .replace_status_page(acme, made.id, &public, &sections(theirs[0], "x"), ts(2))
            .await,
    );
    assert!(matches!(
        store
            .replace_status_page(
                acme,
                made.id,
                &public,
                &sections(ours[1], &"x".repeat(201)),
                ts(2)
            )
            .await,
        Err(StorageError::Invalid(_))
    ));
    not_found(
        store
            .replace_status_page(other, made.id, &public, &sections(theirs[0], "x"), ts(2))
            .await,
    );
    assert_eq!(store.status_page(acme, made.id).await.unwrap(), made);
    assert_eq!(
        store.status_page_monitors(acme, made.id).await.unwrap(),
        vec![listed(ours[0], None)]
    );

    let replaced = store
        .replace_status_page(acme, made.id, &public, &sections(ours[1], "Sites"), ts(3))
        .await
        .unwrap();
    assert!(replaced.published);
    assert_eq!(replaced.title, "Public");
    let shown = store.status_page_sections(acme, made.id).await.unwrap();
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].name, "Sites");
    assert_eq!(shown[0].monitors, vec![listed(ours[1], None)]);

    // A flat list keeps the first section's name.
    store
        .replace_status_page(
            acme,
            made.id,
            &public,
            &PageLayout::Monitors(vec![listed(ours[0], None)]),
            ts(4),
        )
        .await
        .unwrap();
    let shown = store.status_page_sections(acme, made.id).await.unwrap();
    assert_eq!(shown[0].name, "Sites");
    assert_eq!(shown[0].monitors, vec![listed(ours[0], None)]);
}

//! Maintenance windows, and how their checks are kept out of uptime.

use std::sync::Arc;
use std::time::Duration;

use uptimeworker_core::{CheckResult, Failure, LocationId, MonitorId, Outcome};
use uptimeworker_storage::{
    MaintenanceFilter, MaintenanceInput, Page, StatusPageMonitor, Storage, TimeRange,
};

use crate::harness::{BASE, HOUR, MINUTE, account, monitor, suite, ts};
use crate::labels::not_found;
use crate::sections::page;

suite!(
    windows_round_trip,
    windows_by_time,
    maintenance_checks_leave_uptime_alone,
    windows_stay_in_their_account
);

fn window(title: &str, from: i64, to: i64, monitors: &[MonitorId]) -> MaintenanceInput {
    MaintenanceInput {
        title: title.into(),
        description: "Database upgrade".into(),
        starts_at: ts(from),
        ends_at: ts(to),
        monitors: monitors.to_vec(),
    }
}

fn result(monitor: MonitorId, at: i64, up: bool) -> CheckResult {
    CheckResult {
        monitor,
        location: LocationId(1),
        started_at: ts(at),
        elapsed: Duration::from_millis(100),
        outcome: if up {
            Outcome::Up { status: Some(200) }
        } else {
            Outcome::Down {
                failure: Failure::Status { code: 503 },
            }
        },
        tls_days_remaining: None,
    }
}

async fn windows_round_trip(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let a = store
        .create_monitor(acme, &monitor("a"), None, ts(0))
        .await
        .unwrap()
        .monitor
        .id;
    let b = store
        .create_monitor(acme, &monitor("b"), None, ts(0))
        .await
        .unwrap()
        .monitor
        .id;
    let created = store
        .create_maintenance(
            acme,
            &window("Upgrade", BASE, BASE + HOUR, &[b, a, b]),
            ts(1),
        )
        .await
        .unwrap();
    assert_eq!(created.title, "Upgrade");
    assert_eq!(created.monitors, vec![a, b], "sorted, without duplicates");
    assert!(!created.start_notified);
    assert_eq!(store.maintenance(acme, created.id).await.unwrap(), created);

    // A claim made on stale times fails, and only the first claim wins.
    assert!(
        !store
            .claim_maintenance_start(created.id, ts(BASE), ts(BASE + 2 * HOUR))
            .await
            .unwrap(),
        "moved since it was read"
    );
    assert!(
        !store
            .maintenance(acme, created.id)
            .await
            .unwrap()
            .start_notified
    );
    let claim = || store.claim_maintenance_start(created.id, ts(BASE), ts(BASE + HOUR));
    assert!(claim().await.unwrap());
    assert!(!claim().await.unwrap());
    // Editing the window keeps it.
    let same_start = store
        .update_maintenance(
            acme,
            created.id,
            &window("Upgrade v2", BASE, BASE + 2 * HOUR, &[a]),
            ts(2),
        )
        .await
        .unwrap();
    assert_eq!(same_start.monitors, vec![a]);
    assert_eq!(same_start.title, "Upgrade v2");
    assert!(same_start.start_notified);
    // Running, moved and extended: still announced.
    let moved = store
        .update_maintenance(
            acme,
            created.id,
            &window("Upgrade v2", BASE - 10 * MINUTE, BASE + 3 * HOUR, &[a]),
            ts(BASE + 30 * MINUTE),
        )
        .await
        .unwrap();
    assert!(
        moved.start_notified,
        "an announced window is not re-announced"
    );
    // Ended early, then reopened: its start can be announced again.
    let ended = store
        .update_maintenance(
            acme,
            created.id,
            &window("Upgrade v2", BASE - 10 * MINUTE, BASE + HOUR, &[a]),
            ts(BASE + HOUR),
        )
        .await
        .unwrap();
    assert!(ended.start_notified);
    let reopened = store
        .update_maintenance(
            acme,
            created.id,
            &window("Upgrade v3", BASE - 10 * MINUTE, BASE + 5 * HOUR, &[a]),
            ts(BASE + 2 * HOUR),
        )
        .await
        .unwrap();
    assert!(!reopened.start_notified);
    // A window entered after it ended is not announced until it reopens:
    // the engine only announces windows while they run.
    let history = store
        .create_maintenance(
            acme,
            &window("Last week", BASE - HOUR, BASE, &[a]),
            ts(BASE),
        )
        .await
        .unwrap();
    assert!(!history.start_notified);
    store.delete_maintenance(acme, history.id).await.unwrap();

    for bad in [
        window("", BASE, BASE + HOUR, &[]),
        window("x", BASE, BASE, &[]),
        window("x", BASE, BASE - 1, &[]),
    ] {
        assert!(store.create_maintenance(acme, &bad, ts(4)).await.is_err());
    }

    // Deleting a monitor takes it out of its windows.
    store.delete_monitor(acme, a).await.unwrap();
    assert!(
        store
            .maintenance(acme, created.id)
            .await
            .unwrap()
            .monitors
            .is_empty()
    );
    store.delete_maintenance(acme, created.id).await.unwrap();
    not_found(store.maintenance(acme, created.id).await);
    not_found(store.delete_maintenance(acme, created.id).await);
}

async fn windows_by_time(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let other = account(&*store, "Other").await.id;
    let a = store
        .create_monitor(acme, &monitor("a"), None, ts(0))
        .await
        .unwrap()
        .monitor
        .id;
    let b = store
        .create_monitor(acme, &monitor("b"), None, ts(0))
        .await
        .unwrap()
        .monitor
        .id;
    let now = BASE;
    let past = store
        .create_maintenance(
            acme,
            &window("past", now - 2 * HOUR, now - HOUR, &[a]),
            ts(1),
        )
        .await
        .unwrap();
    let ends_now = store
        .create_maintenance(acme, &window("ends now", now - HOUR, now, &[a]), ts(1))
        .await
        .unwrap();
    let active = store
        .create_maintenance(
            acme,
            &window("active", now - MINUTE, now + HOUR, &[a]),
            ts(1),
        )
        .await
        .unwrap();
    let upcoming = store
        .create_maintenance(
            acme,
            &window("upcoming", now + HOUR, now + 2 * HOUR, &[b]),
            ts(1),
        )
        .await
        .unwrap();
    let theirs = store
        .create_maintenance(other, &window("theirs", now, now + HOUR, &[]), ts(1))
        .await
        .unwrap();

    let titles = |windows: Vec<uptimeworker_storage::MaintenanceWindow>| {
        windows.into_iter().map(|w| w.title).collect::<Vec<_>>()
    };
    let page = Page::first(100);
    assert_eq!(
        titles(
            store
                .maintenance_windows(acme, MaintenanceFilter::Current(ts(now)), page)
                .await
                .unwrap()
        ),
        ["active", "upcoming"],
        "soonest start first; a window ends at its end"
    );
    assert_eq!(
        titles(
            store
                .maintenance_windows(acme, MaintenanceFilter::Past(ts(now)), page)
                .await
                .unwrap()
        ),
        ["ends now", "past"],
        "latest end first"
    );
    assert_eq!(
        titles(
            store
                .maintenance_windows(acme, MaintenanceFilter::All, page)
                .await
                .unwrap()
        ),
        ["upcoming", "active", "ends now", "past"],
        "newest start first"
    );
    assert_eq!(
        titles(
            store
                .maintenance_windows(acme, MaintenanceFilter::All, Page::new(2, 1))
                .await
                .unwrap()
        ),
        ["active", "ends now"]
    );
    let mut current: Vec<_> = store
        .current_maintenance(ts(now))
        .await
        .unwrap()
        .into_iter()
        .map(|w| w.id)
        .collect();
    current.sort();
    let mut expected = vec![active.id, upcoming.id, theirs.id];
    expected.sort();
    assert_eq!(current, expected, "every account's, for the engine");
    let _ = (past, ends_now);

    // A page sees windows covering its monitors, with only those.
    let shown = store
        .create_status_page(acme, &page_input("shown"), ts(1))
        .await
        .unwrap();
    store
        .set_status_page_monitors(
            acme,
            shown.id,
            &[StatusPageMonitor {
                monitor: b,
                display_name: None,
            }],
        )
        .await
        .unwrap();
    let mixed = store
        .create_maintenance(acme, &window("mixed", now, now + HOUR, &[a, b]), ts(1))
        .await
        .unwrap();
    let on_page = store
        .status_page_maintenance(acme, shown.id, ts(now))
        .await
        .unwrap();
    assert_eq!(
        on_page
            .iter()
            .map(|w| (w.title.as_str(), w.monitors.clone()))
            .collect::<Vec<_>>(),
        [("mixed", vec![b]), ("upcoming", vec![b])]
    );
    let _ = mixed;
    not_found(
        store
            .status_page_maintenance(other, shown.id, ts(now))
            .await,
    );
}

fn page_input(slug: &str) -> uptimeworker_storage::StatusPageInput {
    page(slug)
}

async fn maintenance_checks_leave_uptime_alone(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let id = store
        .create_monitor(acme, &monitor("api"), None, ts(0))
        .await
        .unwrap()
        .monitor
        .id;
    store
        .append_results(&[result(id, BASE, true), result(id, BASE + MINUTE, true)])
        .await
        .unwrap();
    store
        .append_maintenance_results(&[
            result(id, BASE + 2 * MINUTE, false),
            result(id, BASE + 3 * MINUTE, false),
        ])
        .await
        .unwrap();
    let range = TimeRange::new(ts(BASE), ts(BASE + HOUR));
    let uptime = store.uptime(acme, id, range).await.unwrap();
    assert_eq!((uptime.checks, uptime.up), (2, 2));
    // Raw results keep them.
    assert_eq!(
        store
            .results(acme, id, range, Page::first(10))
            .await
            .unwrap()
            .len(),
        4
    );
    let buckets = store
        .hourly_buckets(acme, &[id], 1, ts(BASE + 10 * MINUTE))
        .await
        .unwrap();
    assert_eq!(buckets.len(), 1);
    let bucket = buckets[0].1[0];
    assert_eq!((bucket.uptime.checks, bucket.uptime.up), (2, 2));
    assert_eq!(bucket.maintenance, 2);
    let day = store
        .daily_uptime(acme, id, 1, ts(BASE + 10 * MINUTE))
        .await
        .unwrap();
    assert_eq!((day[0].uptime.checks, day[0].uptime.up), (2, 2));
}

async fn windows_stay_in_their_account(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let other = account(&*store, "Other").await.id;
    let ours = store
        .create_monitor(acme, &monitor("ours"), None, ts(0))
        .await
        .unwrap()
        .monitor
        .id;
    let theirs = store
        .create_monitor(other, &monitor("theirs"), None, ts(0))
        .await
        .unwrap()
        .monitor
        .id;
    not_found(
        store
            .create_maintenance(
                acme,
                &window("x", BASE, BASE + HOUR, &[ours, theirs]),
                ts(1),
            )
            .await,
    );
    assert!(
        store
            .maintenance_windows(acme, MaintenanceFilter::All, Page::first(10))
            .await
            .unwrap()
            .is_empty()
    );
    let mine = store
        .create_maintenance(acme, &window("x", BASE, BASE + HOUR, &[ours]), ts(1))
        .await
        .unwrap();
    not_found(store.maintenance(other, mine.id).await);
    not_found(
        store
            .update_maintenance(other, mine.id, &window("y", BASE, BASE + HOUR, &[]), ts(2))
            .await,
    );
    not_found(
        store
            .update_maintenance(
                acme,
                mine.id,
                &window("y", BASE, BASE + HOUR, &[theirs]),
                ts(2),
            )
            .await,
    );
    not_found(store.delete_maintenance(other, mine.id).await);
    assert_eq!(store.maintenance(acme, mine.id).await.unwrap(), mine);
    assert!(
        store
            .maintenance_windows(other, MaintenanceFilter::All, Page::first(10))
            .await
            .unwrap()
            .is_empty()
    );
}

//! Maintenance windows, and how their checks are kept out of uptime.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use uptimefish_core::{CheckResult, Failure, LocationId, MonitorId, Outcome};
use uptimefish_storage::{
    ClaimClock, MaintenanceFilter, MaintenanceInput, Page, StatusPageMonitor, Storage, TimeRange,
};

use crate::harness::{BASE, Backend, HOUR, MINUTE, account, backend_suite, monitor, suite, ts};
use crate::labels::not_found;
use crate::sections::page;

suite!(
    windows_round_trip,
    windows_by_time,
    maintenance_checks_leave_uptime_alone,
    windows_stay_in_their_account,
    a_postponed_start_refuses_a_stale_claim
);

backend_suite!(a_claim_after_a_lock_wait_past_the_end_is_refused);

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

    // A claim made on stale times fails, as does one made before the start
    // or at the end, and only the first claim wins.
    let at = |t: i64| ClaimClock::Fixed(ts(t));
    assert!(
        !store
            .claim_maintenance_start(created.id, ts(BASE), ts(BASE + 2 * HOUR), at(BASE))
            .await
            .unwrap(),
        "moved since it was read"
    );
    for (when, why) in [
        (BASE - 1, "before its start"),
        (BASE + HOUR, "once it has ended"),
    ] {
        assert!(
            !store
                .claim_maintenance_start(created.id, ts(BASE), ts(BASE + HOUR), at(when))
                .await
                .unwrap(),
            "{why}"
        );
    }
    assert!(
        !store
            .maintenance(acme, created.id)
            .await
            .unwrap()
            .start_notified
    );
    let claim = || store.claim_maintenance_start(created.id, ts(BASE), ts(BASE + HOUR), at(BASE));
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

    let titles = |windows: Vec<uptimefish_storage::MaintenanceWindow>| {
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

    // The monitors a window covers now: started, not ended, this account's.
    let covered = |at: i64| {
        let store = store.clone();
        async move {
            let mut ids = store.monitors_in_maintenance(acme, ts(at)).await.unwrap();
            ids.sort();
            ids
        }
    };
    assert_eq!(
        covered(now).await,
        [a],
        "the active window, not the upcoming one"
    );
    assert_eq!(
        covered(now + HOUR + MINUTE).await,
        [b],
        "the upcoming one, started"
    );
    assert!(covered(now + 3 * HOUR).await.is_empty(), "all ended");
    assert!(
        store
            .monitors_in_maintenance(other, ts(now))
            .await
            .unwrap()
            .is_empty()
    );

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
    // Two windows covering `a` count it once.
    let mut both = vec![a, b];
    both.sort();
    assert_eq!(covered(now).await, both);
    not_found(
        store
            .status_page_maintenance(other, shown.id, ts(now))
            .await,
    );
}

fn page_input(slug: &str) -> uptimefish_storage::StatusPageInput {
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

async fn a_postponed_start_refuses_a_stale_claim(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let a = store
        .create_monitor(acme, &monitor("a"), None, ts(0))
        .await
        .unwrap()
        .monitor
        .id;
    let created = store
        .create_maintenance(acme, &window("Upgrade", BASE, BASE + HOUR, &[a]), ts(1))
        .await
        .unwrap();
    // Postponed by half an hour after the engine read it; the end stays.
    let postponed = BASE + 30 * MINUTE;
    store
        .update_maintenance(
            acme,
            created.id,
            &window("Upgrade", postponed, BASE + HOUR, &[a]),
            ts(2),
        )
        .await
        .unwrap();
    // Running by its new times, but claimed on the old start.
    let during = ClaimClock::Fixed(ts(postponed + 10 * MINUTE));
    assert!(
        !store
            .claim_maintenance_start(created.id, ts(BASE), ts(BASE + HOUR), during)
            .await
            .unwrap(),
        "claimed on the start it had before it was postponed"
    );
    assert!(
        !store
            .maintenance(acme, created.id)
            .await
            .unwrap()
            .start_notified
    );
    assert!(
        store
            .claim_maintenance_start(created.id, ts(postponed), ts(BASE + HOUR), during)
            .await
            .unwrap()
    );
}

fn wall_clock() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    i64::try_from(since.as_millis()).unwrap()
}

async fn a_claim_after_a_lock_wait_past_the_end_is_refused(backend: &Backend) {
    let store = backend.store.clone();
    let acme = account(&*store, "Acme").await.id;
    let a = store
        .create_monitor(acme, &monitor("a"), None, ts(0))
        .await
        .unwrap()
        .monitor
        .id;
    let now = wall_clock();
    // On the database's clock, one window runs for an hour more, and one
    // for only a second more.
    let long = store
        .create_maintenance(acme, &window("Long", now - MINUTE, now + HOUR, &[a]), ts(1))
        .await
        .unwrap();
    assert!(
        store
            .claim_maintenance_start(long.id, long.starts_at, long.ends_at, ClaimClock::Database)
            .await
            .unwrap(),
        "running on the database's clock"
    );
    let short = store
        .create_maintenance(
            acme,
            &window("Short", now - MINUTE, now + 1_000, &[a]),
            ts(1),
        )
        .await
        .unwrap();

    // The engine saw it running, but its claim waits behind another
    // connection's lock until the window has ended.
    let mut holder = backend
        .hold_row("maintenance_windows", short.id.get())
        .await;
    let claim = tokio::spawn({
        let store = store.clone();
        let (starts_at, ends_at) = (short.starts_at, short.ends_at);
        async move {
            store
                .claim_maintenance_start(short.id, starts_at, ends_at, ClaimClock::Database)
                .await
        }
    });
    holder.wait_for_waiter().await;
    let left = (now + 1_200 - wall_clock()).max(0);
    tokio::time::sleep(Duration::from_millis(u64::try_from(left).unwrap())).await;
    assert!(!claim.is_finished(), "the claim waits for the lock");
    let released = holder.release().await;
    assert!(released.as_unix_millis() > now + 1_000, "{released:?}");

    assert!(
        !claim.await.unwrap().unwrap(),
        "claimed after the window ended"
    );
    assert!(
        !store
            .maintenance(acme, short.id)
            .await
            .unwrap()
            .start_notified
    );
}

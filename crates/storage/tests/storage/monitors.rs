//! Monitors, ping tokens and monitor state.

use std::sync::Arc;
use std::time::Duration;

use uptimefish_core::{Check, HeartbeatCheck, Interval, Monitor, MonitorId, MonitorState, Status};
use uptimefish_storage::{ConflictKind, Storage, StorageError, TokenHash};

use crate::harness::{account, json_monitor, keyword_monitor, monitor, now, suite, ts};

suite!(
    monitors_round_trip,
    ping_tokens,
    active_monitors_span_accounts,
    state_is_saved_and_loaded,
    a_change_of_check_kind_starts_the_state_over,
    active_monitors_come_with_their_states,
);

async fn monitors_round_trip(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let mut created = Vec::new();
    for m in [monitor("api"), keyword_monitor(), json_monitor()] {
        let record = store
            .create_monitor(acme.id, &m, None, ts(7))
            .await
            .unwrap();
        assert_ne!(record.monitor.id, MonitorId(0), "storage assigns ids");
        assert_eq!(
            record.monitor,
            uptimefish_core::Monitor {
                id: record.monitor.id,
                ..m
            }
        );
        assert_eq!(record.account, acme.id);
        assert_eq!((record.created_at, record.updated_at), (ts(7), ts(7)));
        assert!(!record.has_ping_token);
        assert_eq!(
            store.monitor(acme.id, record.monitor.id).await.unwrap(),
            record
        );
        created.push(record);
    }
    assert_eq!(store.monitors(acme.id).await.unwrap(), created);
    assert_eq!(store.count_monitors(acme.id).await.unwrap(), 3);

    let mut changed = created[0].monitor.clone();
    changed.name = "api v2".into();
    changed.interval = Interval::from_secs(300).unwrap();
    changed.timeout = Duration::from_millis(2_500);
    changed.paused = true;
    changed.check = json_monitor().check;
    let updated = store
        .update_monitor(acme.id, &changed, ts(9))
        .await
        .unwrap();
    assert_eq!(updated.monitor, changed);
    assert_eq!((updated.created_at, updated.updated_at), (ts(7), ts(9)));

    let mut missing = changed.clone();
    missing.id = MonitorId(999_999);
    assert!(matches!(
        store.update_monitor(acme.id, &missing, now()).await,
        Err(StorageError::NotFound)
    ));
    let huge = MonitorId(u64::MAX);
    assert!(matches!(
        store.monitor(acme.id, huge).await,
        Err(StorageError::NotFound)
    ));

    store.delete_monitor(acme.id, changed.id).await.unwrap();
    assert!(matches!(
        store.monitor(acme.id, changed.id).await,
        Err(StorageError::NotFound)
    ));
    assert!(matches!(
        store.delete_monitor(acme.id, changed.id).await,
        Err(StorageError::NotFound)
    ));
    assert_eq!(store.count_monitors(acme.id).await.unwrap(), 2);
}

async fn ping_tokens(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let token = TokenHash::of("ping-1");
    let beat = store
        .create_monitor(acme.id, &monitor("cron"), Some(&token), now())
        .await
        .unwrap();
    assert!(beat.has_ping_token);
    let id = beat.monitor.id;
    assert_eq!(
        store
            .monitor_by_ping_token(&token)
            .await
            .unwrap()
            .map(|r| r.monitor.id),
        Some(id)
    );
    assert_eq!(
        store
            .monitor_by_ping_token(&TokenHash::of("nope"))
            .await
            .unwrap(),
        None
    );

    store.record_ping(id, ts(5_000)).await.unwrap();
    store.record_ping(id, ts(4_000)).await.unwrap();
    assert_eq!(
        store.monitor(acme.id, id).await.unwrap().last_ping_at,
        Some(ts(5_000)),
        "a late ping does not move the time back"
    );
    assert!(matches!(
        store.record_ping(MonitorId(999_999), ts(1)).await,
        Err(StorageError::NotFound)
    ));

    assert!(matches!(
        store
            .create_monitor(acme.id, &monitor("dup"), Some(&token), now())
            .await,
        Err(StorageError::Conflict(ConflictKind::Token))
    ));

    let rotated = TokenHash::of("ping-2");
    store
        .set_ping_token(acme.id, id, Some(&rotated), now())
        .await
        .unwrap();
    assert_eq!(store.monitor_by_ping_token(&token).await.unwrap(), None);
    assert!(
        store
            .monitor_by_ping_token(&rotated)
            .await
            .unwrap()
            .is_some()
    );
    store
        .set_ping_token(acme.id, id, None, now())
        .await
        .unwrap();
    assert!(!store.monitor(acme.id, id).await.unwrap().has_ping_token);
    assert_eq!(store.monitor_by_ping_token(&rotated).await.unwrap(), None);
}

async fn active_monitors_span_accounts(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let other = account(&*store, "Other").await;
    let a = store
        .create_monitor(acme.id, &monitor("a"), None, now())
        .await
        .unwrap();
    let mut paused = monitor("paused");
    paused.paused = true;
    let paused = store
        .create_monitor(acme.id, &paused, None, now())
        .await
        .unwrap();
    let b = store
        .create_monitor(other.id, &monitor("b"), None, now())
        .await
        .unwrap();
    let active = store.active_monitors().await.unwrap();
    assert_eq!(active, [a, b.clone()]);
    let one = |id| store.active_monitor(id);
    assert_eq!(one(b.monitor.id).await.unwrap(), Some(b));
    assert_eq!(one(paused.monitor.id).await.unwrap(), None);
    assert_eq!(one(MonitorId(u64::MAX >> 1)).await.unwrap(), None);
}

async fn state_is_saved_and_loaded(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let other = account(&*store, "Other").await;
    let a = store
        .create_monitor(acme.id, &monitor("a"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    let b = store
        .create_monitor(other.id, &monitor("b"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    let down = MonitorState {
        status: Status::Down,
        consecutive_failures: 3,
        since: Some(ts(10)),
        outage_since: Some(ts(10)),
        last_failure_at: Some(ts(10)),
    };
    store.save_state(a, &MonitorState::new()).await.unwrap();
    store.save_state(a, &down).await.unwrap();
    assert_eq!(store.monitor_state(other.id, b).await.unwrap(), None);
    store.save_state(b, &MonitorState::new()).await.unwrap();
    assert_eq!(
        store.states().await.unwrap(),
        [(a, down), (b, MonitorState::new())]
    );
    assert_eq!(store.account_states(acme.id).await.unwrap(), [(a, down)]);
    assert_eq!(store.monitor_state(acme.id, a).await.unwrap(), Some(down));
    assert_eq!(store.monitor_state(other.id, a).await.unwrap(), None);
    assert!(matches!(
        store.save_state(MonitorId(999_999), &down).await,
        Err(StorageError::NotFound)
    ));
    store.delete_monitor(acme.id, a).await.unwrap();
    assert_eq!(store.states().await.unwrap(), [(b, MonitorState::new())]);
}

fn heartbeat(name: &str) -> Monitor {
    Monitor {
        check: Check::Heartbeat(HeartbeatCheck {
            grace: Duration::ZERO,
        }),
        ..monitor(name)
    }
}

/// Regression for #87: a change between a heartbeat and an active check
/// starts the saved state over and forgets the last ping, with the change;
/// any other change keeps both.
async fn a_change_of_check_kind_starts_the_state_over(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let created = store
        .create_monitor(acme.id, &heartbeat("job"), None, ts(0))
        .await
        .unwrap();
    let id = created.monitor.id;
    let state = |status, failures, at: i64| MonitorState {
        status,
        consecutive_failures: failures,
        since: Some(ts(at)),
        outage_since: (status == Status::Down).then(|| ts(at)),
        last_failure_at: Some(ts(at)),
    };
    let saved = || async { store.account_states(acme.id).await.unwrap()[0].1 };
    let edit = |mut monitor: Monitor, at: i64| {
        monitor.id = id;
        let store = store.clone();
        async move {
            store
                .update_monitor(acme.id, &monitor, ts(at))
                .await
                .unwrap()
        }
    };

    // A heartbeat that stays one keeps its counted miss and its ping.
    store
        .save_state(id, &state(Status::Up, 1, 100))
        .await
        .unwrap();
    store.record_ping(id, ts(90)).await.unwrap();
    let renamed = edit(heartbeat("nightly job"), 110).await;
    assert_eq!(renamed.last_ping_at, Some(ts(90)));
    assert_eq!(saved().await, state(Status::Up, 1, 100));

    // Down, with a ping stored after the outage began: becoming an HTTP
    // monitor forgets both the misses and the ping, and keeps the outage.
    store
        .save_state(id, &state(Status::Down, 2, 200))
        .await
        .unwrap();
    store.record_ping(id, ts(210)).await.unwrap();
    let http = edit(monitor("job"), 220).await;
    assert_eq!(http.last_ping_at, None);
    assert_eq!(store.monitor(acme.id, id).await.unwrap().last_ping_at, None);
    let expected = MonitorState {
        status: Status::Pending,
        consecutive_failures: 0,
        since: Some(ts(220)),
        outage_since: Some(ts(200)),
        last_failure_at: None,
    };
    assert_eq!(saved().await, expected);
    assert_eq!(
        store.active_monitors_with_states().await.unwrap(),
        [(http, Some(expected))]
    );

    // Back to a heartbeat, paused by the same change: saved as paused.
    store
        .save_state(id, &state(Status::Up, 1, 300))
        .await
        .unwrap();
    let mut paused = heartbeat("job");
    paused.paused = true;
    edit(paused, 310).await;
    let after = saved().await;
    assert_eq!(after.status, Status::Paused);
    assert_eq!(after.since, Some(ts(310)));
    assert_eq!(after.consecutive_failures, 0);
    assert_eq!(after.last_failure_at, None);

    // A monitor with no saved state gets none.
    let fresh = store
        .create_monitor(acme.id, &monitor("fresh"), None, ts(0))
        .await
        .unwrap()
        .monitor
        .id;
    let mut changed = heartbeat("fresh");
    changed.id = fresh;
    store
        .update_monitor(acme.id, &changed, ts(400))
        .await
        .unwrap();
    assert_eq!(store.account_states(acme.id).await.unwrap().len(), 1);
}

async fn active_monitors_come_with_their_states(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let other = account(&*store, "Other").await;
    let a = store
        .create_monitor(acme.id, &monitor("a"), None, now())
        .await
        .unwrap();
    let mut paused = monitor("paused");
    paused.paused = true;
    let paused = store
        .create_monitor(acme.id, &paused, None, now())
        .await
        .unwrap();
    let b = store
        .create_monitor(other.id, &monitor("b"), None, now())
        .await
        .unwrap();
    let mut down = MonitorState::new();
    down.pause(ts(5));
    store.save_state(paused.monitor.id, &down).await.unwrap();
    store
        .save_state(b.monitor.id, &MonitorState::new())
        .await
        .unwrap();
    assert_eq!(
        store.active_monitors_with_states().await.unwrap(),
        [(a, None), (b, Some(MonitorState::new()))]
    );
}

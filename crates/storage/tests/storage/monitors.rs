//! Monitors, ping tokens and monitor state.

use std::sync::Arc;
use std::time::Duration;

use uptimeworker_core::{Interval, MonitorId, MonitorState, Status};
use uptimeworker_storage::{ConflictKind, Storage, StorageError, TokenHash};

use crate::harness::{account, json_monitor, keyword_monitor, monitor, now, suite, ts};

suite!(
    monitors_round_trip,
    ping_tokens,
    active_monitors_span_accounts,
    state_is_saved_and_loaded,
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
            uptimeworker_core::Monitor {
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
    store
        .create_monitor(acme.id, &paused, None, now())
        .await
        .unwrap();
    let b = store
        .create_monitor(other.id, &monitor("b"), None, now())
        .await
        .unwrap();
    let active = store.active_monitors().await.unwrap();
    assert_eq!(active, [a, b]);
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
    store.save_state(b, &MonitorState::new()).await.unwrap();
    assert_eq!(
        store.states().await.unwrap(),
        [(a, down), (b, MonitorState::new())]
    );
    assert_eq!(store.account_states(acme.id).await.unwrap(), [(a, down)]);
    assert!(matches!(
        store.save_state(MonitorId(999_999), &down).await,
        Err(StorageError::NotFound)
    ));
    store.delete_monitor(acme.id, a).await.unwrap();
    assert_eq!(store.states().await.unwrap(), [(b, MonitorState::new())]);
}

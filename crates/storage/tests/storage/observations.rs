//! A check result and the monitor state it led to, written together.

use std::sync::Arc;
use std::time::Duration;

use uptimeworker_core::{
    CheckResult, Failure, LocationId, MonitorId, MonitorState, Outcome, Status,
};
use uptimeworker_storage::{AccountId, Page, Storage, StorageError, TimeRange, Uptime};

use crate::harness::{BASE, Backend, MINUTE, account, backend_suite, monitor, now, suite, ts};

suite!(
    an_observation_stores_the_result_and_the_state,
    an_observation_for_a_deleted_monitor_writes_nothing,
);

backend_suite!(a_failed_state_write_also_drops_the_result);

fn missed(monitor: MonitorId, at: i64) -> CheckResult {
    CheckResult {
        monitor,
        location: LocationId(1),
        started_at: ts(at),
        elapsed: Duration::ZERO,
        outcome: Outcome::Down {
            failure: Failure::HeartbeatOverdue,
        },
        tls_days_remaining: None,
    }
}

/// The state after `failures` misses, the last at `at`, below the threshold.
fn counting(failures: u32, at: i64) -> MonitorState {
    MonitorState {
        status: Status::Up,
        consecutive_failures: failures,
        since: Some(ts(BASE)),
        outage_since: None,
        last_failure_at: Some(ts(at)),
    }
}

async fn setup(store: &dyn Storage) -> (AccountId, MonitorId) {
    let acme = account(store, "Acme").await;
    let id = store
        .create_monitor(acme.id, &monitor("api"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    (acme.id, id)
}

async fn stored(store: &dyn Storage, account: AccountId, id: MonitorId) -> Vec<CheckResult> {
    let all = TimeRange::new(ts(0), ts(BASE + 60 * MINUTE));
    store
        .results(account, id, all, Page::first(100))
        .await
        .unwrap()
}

async fn checks(store: &dyn Storage, account: AccountId, id: MonitorId) -> Uptime {
    let hour = TimeRange::new(ts(BASE), ts(BASE + 60 * MINUTE));
    store.uptime(account, id, hour).await.unwrap()
}

async fn an_observation_stores_the_result_and_the_state(store: Arc<dyn Storage>) {
    let (acme, id) = setup(&*store).await;
    let first = missed(id, BASE + MINUTE);
    store
        .record_observation(&first, &counting(1, BASE + MINUTE))
        .await
        .unwrap();
    assert_eq!(
        stored(&*store, acme, id).await,
        std::slice::from_ref(&first)
    );
    assert_eq!(
        store.states().await.unwrap(),
        [(id, counting(1, BASE + MINUTE))]
    );

    // A second one adds its result and replaces the state.
    let second = missed(id, BASE + 2 * MINUTE);
    store
        .record_observation(&second, &counting(2, BASE + 2 * MINUTE))
        .await
        .unwrap();
    assert_eq!(stored(&*store, acme, id).await, [second, first]);
    assert_eq!(
        store.states().await.unwrap(),
        [(id, counting(2, BASE + 2 * MINUTE))]
    );
    // The hourly rollup counts both, like `append_results`.
    assert_eq!(checks(&*store, acme, id).await, Uptime { checks: 2, up: 0 });
}

async fn an_observation_for_a_deleted_monitor_writes_nothing(store: Arc<dyn Storage>) {
    let (acme, id) = setup(&*store).await;
    store.delete_monitor(acme, id).await.unwrap();
    assert!(matches!(
        store
            .record_observation(&missed(id, BASE), &counting(1, BASE))
            .await,
        Err(StorageError::NotFound)
    ));
    assert!(store.states().await.unwrap().is_empty());
}

async fn a_failed_state_write_also_drops_the_result(backend: &Backend) {
    let store = &*backend.store;
    let (acme, id) = setup(store).await;
    let kept = missed(id, BASE + MINUTE);
    store
        .record_observation(&kept, &counting(1, BASE + MINUTE))
        .await
        .unwrap();

    // The result is inserted first, then saving the state fails.
    backend.fail_writes_to("monitor_states").await;
    let failed = store
        .record_observation(
            &missed(id, BASE + 2 * MINUTE),
            &counting(2, BASE + 2 * MINUTE),
        )
        .await;
    assert!(
        matches!(failed, Err(StorageError::Backend(_))),
        "{failed:?}"
    );

    // Neither the result, nor its rollup, nor the state was written.
    assert_eq!(stored(store, acme, id).await, [kept]);
    assert_eq!(checks(store, acme, id).await, Uptime { checks: 1, up: 0 });
    assert_eq!(
        store.states().await.unwrap(),
        [(id, counting(1, BASE + MINUTE))]
    );
    // Results alone can still be appended.
    let alone = missed(id, BASE + 3 * MINUTE);
    store
        .append_results(std::slice::from_ref(&alone))
        .await
        .unwrap();
    assert_eq!(stored(store, acme, id).await.len(), 2);
}

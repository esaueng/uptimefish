//! Concurrent writers. Postgres runs these under read committed, where a
//! transaction cannot see another's uncommitted rows, so these check the row
//! locks that serialise read-then-write changes. SQLite serialises write
//! transactions anyway; the tests run there too.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use uptimefish_core::{
    CheckResult, Failure, Incident, LocationId, MonitorId, MonitorState, Outcome, Status,
};
use uptimefish_storage::{
    ChannelConfig, ChannelInput, Page, StatusPageInput, StatusPageMonitor, Storage, TimeRange,
};

use crate::harness::{BASE, DAY, account, monitor, now, suite, ts};

suite!(
    open_and_resolve_race_keeps_state_and_incident_in_step,
    concurrent_link_replacements_do_not_merge,
    results_survive_a_concurrent_monitor_delete,
);

const ROUNDS: i64 = 20;

fn state(status: Status, at: i64) -> MonitorState {
    MonitorState {
        status,
        consecutive_failures: 0,
        since: Some(ts(at)),
        outage_since: (status == Status::Down).then(|| ts(at)),
        last_failure_at: None,
    }
}

async fn open_and_resolve_race_keeps_state_and_incident_in_step(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let id = store
        .create_monitor(acme.id, &monitor("api"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    for round in 0..ROUNDS {
        let at = BASE + round * 1_000;
        let opener = {
            let store = store.clone();
            tokio::spawn(async move {
                let incident = Incident {
                    monitor: id,
                    started_at: ts(at),
                    resolved_at: None,
                    cause: Failure::Timeout,
                };
                store
                    .open_incident(&incident, &state(Status::Down, at))
                    .await
                    .unwrap();
            })
        };
        let resolver = {
            let store = store.clone();
            tokio::spawn(async move {
                store
                    .resolve_incident(id, ts(at + 1), &state(Status::Up, at + 1))
                    .await
                    .unwrap();
            })
        };
        opener.await.unwrap();
        resolver.await.unwrap();

        // Whichever ran last, the saved state agrees with the incident.
        let open = store.open_incident_for(acme.id, id).await.unwrap();
        let saved = store.account_states(acme.id).await.unwrap()[0].1;
        assert_eq!(
            saved.status == Status::Down,
            open.is_some(),
            "round {round}: state {saved:?}, open incident {open:?}"
        );
        store
            .resolve_incident(id, ts(at + 2), &state(Status::Up, at + 2))
            .await
            .unwrap();
    }
}

async fn concurrent_link_replacements_do_not_merge(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let channel = |name: &str| ChannelInput {
        name: name.into(),
        kind: "webhook".into(),
        config: ChannelConfig::new(json!({})),
        enabled: true,
    };
    let first = store
        .create_channel(acme.id, &channel("one"), now())
        .await
        .unwrap()
        .id;
    let second = store
        .create_channel(acme.id, &channel("two"), now())
        .await
        .unwrap()
        .id;
    let shown = |monitor: MonitorId| StatusPageMonitor {
        monitor,
        display_name: None,
    };
    for round in 0..ROUNDS {
        let id = store
            .create_monitor(acme.id, &monitor(&format!("m{round}")), None, now())
            .await
            .unwrap()
            .monitor
            .id;
        let tasks: Vec<_> = [first, second]
            .into_iter()
            .map(|channel| {
                let store = store.clone();
                tokio::spawn(async move {
                    store
                        .set_monitor_channels(acme.id, id, &[channel])
                        .await
                        .unwrap();
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(
            store.monitor_channels(acme.id, id).await.unwrap().len(),
            1,
            "round {round}: one replacement must win"
        );

        let page = store
            .create_status_page(
                acme.id,
                &StatusPageInput {
                    slug: format!("page-{round}"),
                    title: "Status".into(),
                    description: String::new(),
                    published: true,
                    custom_hostname: None,
                    bar_window: Some(uptimefish_storage::BarWindow::Days90),
                    look: Default::default(),
                    subscriptions_enabled: Some(false),
                },
                now(),
            )
            .await
            .unwrap()
            .id;
        let other = store
            .create_monitor(acme.id, &monitor("other"), None, now())
            .await
            .unwrap()
            .monitor
            .id;
        let tasks: Vec<_> = [id, other]
            .into_iter()
            .map(|monitor| {
                let store = store.clone();
                tokio::spawn(async move {
                    store
                        .set_status_page_monitors(acme.id, page, &[shown(monitor)])
                        .await
                        .unwrap();
                })
            })
            .collect();
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(
            store
                .status_page_monitors(acme.id, page)
                .await
                .unwrap()
                .len(),
            1,
            "round {round}: one replacement must win"
        );
    }
}

async fn results_survive_a_concurrent_monitor_delete(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let result = |monitor: MonitorId, at: i64| CheckResult {
        monitor,
        location: LocationId(1),
        started_at: ts(at),
        elapsed: Duration::from_millis(5),
        outcome: Outcome::Up { status: None },
        tls_days_remaining: None,
    };
    for round in 0..ROUNDS {
        let doomed = store
            .create_monitor(acme.id, &monitor("doomed"), None, now())
            .await
            .unwrap()
            .monitor
            .id;
        let kept = store
            .create_monitor(acme.id, &monitor("kept"), None, now())
            .await
            .unwrap()
            .monitor
            .id;
        let at = BASE + round;
        let deleter = {
            let store = store.clone();
            tokio::spawn(async move { store.delete_monitor(acme.id, doomed).await.unwrap() })
        };
        let appender = {
            let store = store.clone();
            tokio::spawn(async move {
                store
                    .append_results(&[result(doomed, at), result(kept, at)])
                    .await
            })
        };
        deleter.await.unwrap();
        appender
            .await
            .unwrap()
            .unwrap_or_else(|e| panic!("round {round}: batch failed: {e}"));
        let kept_results = store
            .results(
                acme.id,
                kept,
                TimeRange::new(ts(BASE), ts(BASE + DAY)),
                Page::first(10),
            )
            .await
            .unwrap();
        assert_eq!(kept_results.len(), 1, "round {round}");
    }
}

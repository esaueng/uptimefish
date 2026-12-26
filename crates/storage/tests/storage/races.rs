//! Concurrent writers. Postgres runs these under read committed, where a
//! transaction cannot see another's uncommitted rows, so these check the row
//! locks that serialise read-then-write changes. SQLite serialises write
//! transactions anyway; the tests run there too.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use uptimefish_core::{
    Check, CheckResult, Failure, HeartbeatCheck, Incident, LocationId, MonitorId, MonitorState,
    Outcome, Status,
};
use uptimefish_storage::{
    ChannelConfig, ChannelInput, Page, StatusPageInput, StatusPageMonitor, Storage, StorageError,
    TimeRange,
};

use crate::harness::{BASE, Backend, DAY, account, backend_suite, monitor, now, suite, ts};

suite!(
    open_and_resolve_race_keeps_state_and_incident_in_step,
    concurrent_link_replacements_do_not_merge,
    results_survive_a_concurrent_monitor_delete,
    concurrent_agent_results_keep_one_per_slot,
    batches_over_several_agent_monitors_do_not_deadlock,
    agent_writes_do_not_deadlock_with_bulk_pauses,
    a_mixed_batch_does_not_deadlock_with_an_agent_write,
    an_unguarded_observation_keeps_one_agent_result_per_slot,
    node_batches_in_opposite_orders_do_not_deadlock,
    node_batches_over_several_hours_do_not_deadlock,
    a_change_of_check_kind_keeps_an_outage_opened_meanwhile,
    bulk_tagging_does_not_deadlock_with_bulk_deletes,
    rollup_pruning_does_not_deadlock_with_batches,
    channels_added_at_once_keep_each_other,
);

backend_suite!(a_bulk_delete_does_not_deadlock_with_a_batch);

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
                    .open_incident(&incident, &state(Status::Down, at), None)
                    .await
                    .unwrap();
            })
        };
        let resolver = {
            let store = store.clone();
            tokio::spawn(async move {
                store
                    .resolve_incident(id, ts(at + 1), &state(Status::Up, at + 1), None)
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
            .resolve_incident(id, ts(at + 2), &state(Status::Up, at + 2), None)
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
                    subscriptions_enabled: Some(false),
                    use_theme: None,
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

/// An agent's results for one slot, written at once through both paths
/// that store them (the guarded write and the append after a committed
/// transition), from separate connections: storage keeps one.
async fn concurrent_agent_results_keep_one_per_slot(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let agent = store.create_agent(acme.id, "NAS", now()).await.unwrap();
    let id = store
        .create_monitor_at(acme.id, &monitor("printer"), None, Some(agent.id), now())
        .await
        .unwrap()
        .monitor
        .id;
    let minute = uptimefish_core::Interval::from_secs(60).unwrap();
    for round in 0..ROUNDS {
        let slot = uptimefish_core::schedule::slot_start(id, minute, ts(BASE + round * 60_000))
            .as_unix_millis();
        let writers: Vec<_> = (0..8)
            .map(|i| {
                let store = store.clone();
                let result = CheckResult {
                    monitor: id,
                    location: agent.id,
                    started_at: ts(slot + i),
                    elapsed: Duration::from_millis(5),
                    outcome: Outcome::Up { status: Some(200) },
                    tls_days_remaining: None,
                };
                tokio::spawn(async move {
                    if i % 2 == 0 {
                        store.append_agent_result(&result, false).await.unwrap();
                    } else {
                        store
                            .append_results(std::slice::from_ref(&result))
                            .await
                            .unwrap();
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.await.unwrap();
        }
    }
    let all = TimeRange::new(ts(BASE - DAY), ts(BASE + DAY));
    let stored = store
        .results(acme.id, id, all, Page::first(1000))
        .await
        .unwrap();
    assert_eq!(stored.len(), ROUNDS as usize, "one per slot");
}

/// Each agent result locks its monitor until its batch commits. Batches that
/// list the same monitors in opposite orders, in different hours so they
/// share no other rows, must still both commit.
async fn batches_over_several_agent_monitors_do_not_deadlock(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let agent = store.create_agent(acme.id, "NAS", now()).await.unwrap();
    let mut ids = Vec::new();
    for name in ["a", "b", "c"] {
        let created = store
            .create_monitor_at(acme.id, &monitor(name), None, Some(agent.id), now())
            .await
            .unwrap();
        ids.push(created.monitor.id);
    }
    let result = |id: MonitorId, at: i64| CheckResult {
        monitor: id,
        location: agent.id,
        started_at: ts(at),
        elapsed: Duration::from_millis(5),
        outcome: Outcome::Up { status: Some(200) },
        tls_days_remaining: None,
    };
    for round in 0..ROUNDS {
        let writers: Vec<_> = (0..4_i64)
            .map(|i| {
                let store = store.clone();
                let at = BASE + (round * 4 + i) * 3_600_000;
                let mut batch: Vec<CheckResult> = ids.iter().map(|&id| result(id, at)).collect();
                if i % 2 == 1 {
                    batch.reverse();
                }
                tokio::spawn(async move { store.append_results(&batch).await })
            })
            .collect();
        for writer in writers {
            writer.await.unwrap().unwrap();
        }
    }
    let all = TimeRange::new(ts(BASE - DAY), ts(BASE + 400 * DAY));
    for &id in &ids {
        let stored = store
            .results(acme.id, id, all, Page::first(1000))
            .await
            .unwrap();
        assert_eq!(stored.len(), (ROUNDS * 4) as usize);
    }
}

/// Agent result batches over several monitors, written while a bulk pause
/// of the same monitors updates their rows: every write commits.
async fn agent_writes_do_not_deadlock_with_bulk_pauses(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let agent = store.create_agent(acme.id, "NAS", now()).await.unwrap();
    let mut ids = Vec::new();
    for name in ["a", "b", "c", "d"] {
        let created = store
            .create_monitor_at(acme.id, &monitor(name), None, Some(agent.id), now())
            .await
            .unwrap();
        ids.push(created.monitor.id);
    }
    for round in 0..ROUNDS {
        let mut tasks = Vec::new();
        for i in 0..4_i64 {
            let store = store.clone();
            let ids = ids.clone();
            let at = BASE + (round * 4 + i) * 3_600_000;
            let agent = agent.id;
            tasks.push(tokio::spawn(async move {
                let mut batch: Vec<CheckResult> = ids
                    .iter()
                    .map(|&id| CheckResult {
                        monitor: id,
                        location: agent,
                        started_at: ts(at),
                        elapsed: Duration::from_millis(5),
                        outcome: Outcome::Up { status: Some(200) },
                        tls_days_remaining: None,
                    })
                    .collect();
                if i % 2 == 1 {
                    batch.reverse();
                }
                store.append_results(&batch).await.unwrap();
            }));
        }
        for paused in [true, false] {
            let store = store.clone();
            let mut ids = ids.clone();
            if paused {
                ids.reverse();
            }
            let account = acme.id;
            tasks.push(tokio::spawn(async move {
                store
                    .set_monitors_paused(account, &ids, paused, now())
                    .await
                    .unwrap();
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
    }
}

/// A batch with a node result and then an agent result for one monitor, in
/// the same hour as a concurrent guarded agent write for it: both commit.
async fn a_mixed_batch_does_not_deadlock_with_an_agent_write(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let agent = store.create_agent(acme.id, "NAS", now()).await.unwrap();
    let id = store
        .create_monitor_at(acme.id, &monitor("printer"), None, Some(agent.id), now())
        .await
        .unwrap()
        .monitor
        .id;
    let result = |location: LocationId, at: i64| CheckResult {
        monitor: id,
        location,
        started_at: ts(at),
        elapsed: Duration::from_millis(5),
        outcome: Outcome::Up { status: Some(200) },
        tls_days_remaining: None,
    };
    for round in 0..ROUNDS {
        // Three slots in one hour: the node's, and two of the agent's.
        let hour = BASE + round * 3_600_000;
        let mixed = vec![result(LocationId(1), hour), result(agent.id, hour + 60_000)];
        let single = result(agent.id, hour + 120_000);
        let batch = {
            let store = store.clone();
            tokio::spawn(async move { store.append_results(&mixed).await.unwrap() })
        };
        let guarded = {
            let store = store.clone();
            tokio::spawn(async move { store.append_agent_result(&single, false).await.unwrap() })
        };
        batch.await.unwrap();
        guarded.await.unwrap();
    }
}

/// `record_observation` with an agent's result, racing a guarded write of
/// another result in the same slot: one is stored.
async fn an_unguarded_observation_keeps_one_agent_result_per_slot(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let agent = store.create_agent(acme.id, "NAS", now()).await.unwrap();
    let id = store
        .create_monitor_at(acme.id, &monitor("printer"), None, Some(agent.id), now())
        .await
        .unwrap()
        .monitor
        .id;
    let minute = uptimefish_core::Interval::from_secs(60).unwrap();
    let result = |at: i64| CheckResult {
        monitor: id,
        location: agent.id,
        started_at: ts(at),
        elapsed: Duration::from_millis(5),
        outcome: Outcome::Up { status: Some(200) },
        tls_days_remaining: None,
    };
    for round in 0..ROUNDS {
        let slot = uptimefish_core::schedule::slot_start(id, minute, ts(BASE + round * 60_000))
            .as_unix_millis();
        let observed = {
            let store = store.clone();
            let result = result(slot);
            tokio::spawn(async move {
                store
                    .record_observation(&result, &state(Status::Up, slot))
                    .await
                    .unwrap();
            })
        };
        let guarded = {
            let store = store.clone();
            let result = result(slot + 1);
            tokio::spawn(async move { store.append_agent_result(&result, false).await.unwrap() })
        };
        observed.await.unwrap();
        guarded.await.unwrap();
    }
    let all = TimeRange::new(ts(BASE - DAY), ts(BASE + DAY));
    let stored = store
        .results(acme.id, id, all, Page::first(1000))
        .await
        .unwrap();
    assert_eq!(stored.len(), ROUNDS as usize, "one per slot");
}

/// Node result batches for the same monitors and hour, in opposite orders,
/// each update the hourly rollups of both: both commit.
async fn node_batches_in_opposite_orders_do_not_deadlock(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let mut ids = Vec::new();
    for name in ["a", "b", "c"] {
        let created = store
            .create_monitor(acme.id, &monitor(name), None, now())
            .await
            .unwrap();
        ids.push(created.monitor.id);
    }
    for round in 0..ROUNDS {
        let hour = BASE + round * 3_600_000;
        let writers: Vec<_> = (0..4_i64)
            .map(|i| {
                let store = store.clone();
                let mut batch: Vec<CheckResult> = ids
                    .iter()
                    .map(|&id| CheckResult {
                        monitor: id,
                        location: LocationId(1),
                        started_at: ts(hour + i * 1_000),
                        elapsed: Duration::from_millis(5),
                        outcome: Outcome::Up { status: Some(200) },
                        tls_days_remaining: None,
                    })
                    .collect();
                if i % 2 == 1 {
                    batch.reverse();
                }
                tokio::spawn(async move { store.append_results(&batch).await })
            })
            .collect();
        for writer in writers {
            writer.await.unwrap().unwrap();
        }
    }
}

/// Node result batches that share a first row, then write one monitor's
/// rollups for two hours in opposite orders: both commit.
async fn node_batches_over_several_hours_do_not_deadlock(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let mut ids = Vec::new();
    for name in ["a", "b"] {
        let created = store
            .create_monitor(acme.id, &monitor(name), None, now())
            .await
            .unwrap();
        ids.push(created.monitor.id);
    }
    let (low, high) = (ids[0].min(ids[1]), ids[0].max(ids[1]));
    let result = |id: MonitorId, at: i64| CheckResult {
        monitor: id,
        location: LocationId(1),
        started_at: ts(at),
        elapsed: Duration::from_millis(5),
        outcome: Outcome::Up { status: Some(200) },
        tls_days_remaining: None,
    };
    for round in 0..ROUNDS {
        let nine = BASE + round * 2 * 3_600_000;
        let ten = nine + 3_600_000;
        let writers: Vec<_> = (0..4_i64)
            .map(|i| {
                let store = store.clone();
                let mut later = vec![result(low, nine + i), result(low, ten + i)];
                if i % 2 == 1 {
                    later.reverse();
                }
                let mut batch = vec![result(high, nine + i)];
                batch.extend(later);
                tokio::spawn(async move { store.append_results(&batch).await })
            })
            .collect();
        for writer in writers {
            writer.await.unwrap().unwrap();
        }
    }
}

/// Regression for #87's review: a change of check kind starts the saved
/// state over from the state as it stands when the change commits, so an
/// outage the engine opens at the same moment, as its last check of the
/// old kind fails, is never lost, and its incident can still be closed.
async fn a_change_of_check_kind_keeps_an_outage_opened_meanwhile(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    for round in 0..ROUNDS {
        let created = store
            .create_monitor(acme.id, &monitor(&format!("m{round}")), None, now())
            .await
            .unwrap();
        let id = created.monitor.id;
        let at = BASE + round * 1_000;
        store.save_state(id, &state(Status::Up, at)).await.unwrap();
        let opener = {
            let store = store.clone();
            tokio::spawn(async move {
                let incident = Incident {
                    monitor: id,
                    started_at: ts(at + 1),
                    resolved_at: None,
                    cause: Failure::Timeout,
                };
                store
                    .open_incident(&incident, &state(Status::Down, at + 1), None)
                    .await
                    .unwrap();
            })
        };
        let switcher = {
            let store = store.clone();
            let mut heartbeat = created.monitor.clone();
            heartbeat.check = Check::Heartbeat(HeartbeatCheck {
                grace: Duration::ZERO,
            });
            tokio::spawn(async move {
                store
                    .update_monitor(acme.id, &heartbeat, ts(at + 2))
                    .await
                    .unwrap();
            })
        };
        opener.await.unwrap();
        switcher.await.unwrap();

        let saved = store
            .account_states(acme.id)
            .await
            .unwrap()
            .into_iter()
            .find_map(|(monitor, state)| (monitor == id).then_some(state))
            .unwrap();
        assert!(
            store
                .open_incident_for(acme.id, id)
                .await
                .unwrap()
                .is_some(),
            "round {round}"
        );
        assert_eq!(
            saved.outage_since,
            Some(ts(at + 1)),
            "round {round}: {saved:?}"
        );
    }
}

/// Four new monitors of `account`, in id order. The first two are then
/// paused, which on Postgres moves their rows after the others in the
/// table, so a statement that scans it finds them last, out of id order.
async fn shuffled_monitors(
    store: &dyn Storage,
    account: uptimefish_storage::AccountId,
) -> Vec<MonitorId> {
    let mut ids = Vec::new();
    for name in ["a", "b", "c", "d"] {
        let created = store
            .create_monitor(account, &monitor(name), None, now())
            .await
            .unwrap();
        ids.push(created.monitor.id);
    }
    ids.sort();
    store
        .set_monitors_paused(account, &ids[..2], true, now())
        .await
        .unwrap();
    ids
}

/// A node result for every monitor in `ids`, in each of `hours` hours from
/// `from`, by monitor and then time, as batches are written.
fn hourly_results(ids: &[MonitorId], from: i64, hours: i64) -> Vec<CheckResult> {
    ids.iter()
        .flat_map(|&id| {
            (0..hours).map(move |hour| CheckResult {
                monitor: id,
                location: LocationId(1),
                started_at: ts(from + hour * 3_600_000),
                elapsed: Duration::from_millis(5),
                outcome: Outcome::Up { status: Some(200) },
                tls_days_remaining: None,
            })
        })
        .collect()
}

/// Regression for #79: tagging monitors whose rows lie out of id order
/// (which locks each against deletion), racing a bulk delete of them:
/// neither deadlocks. The tagging finds them gone or tags them first.
async fn bulk_tagging_does_not_deadlock_with_bulk_deletes(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let tag = store.create_tag(acme.id, "prod", now()).await.unwrap();
    for _ in 0..ROUNDS {
        let ids = shuffled_monitors(&*store, acme.id).await;
        let tagging = {
            let store = store.clone();
            let ids = ids.clone();
            tokio::spawn(async move { store.tag_monitors(acme.id, &ids, tag.id).await })
        };
        let delete = {
            let store = store.clone();
            let ids = ids.clone();
            tokio::spawn(async move { store.delete_monitors(acme.id, &ids).await })
        };
        match tagging.await.unwrap() {
            Ok(()) | Err(StorageError::NotFound) => {}
            Err(other) => panic!("tagging failed: {other}"),
        }
        delete.await.unwrap().unwrap();
    }
}

/// Regression for #79: rollup pruning, which finds a monitor's hourly
/// rollups newest first here, racing a batch that adds to each of them
/// oldest first: both commit.
async fn rollup_pruning_does_not_deadlock_with_batches(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let id = store
        .create_monitor(acme.id, &monitor("api"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    const HOURS: i64 = 12;
    for round in 0..ROUNDS {
        let from = BASE + round * DAY;
        // One result an hour, newest hour first, so Postgres stores the
        // rollup rows in that order and pruning finds them so.
        for hour in (0..HOURS).rev() {
            store
                .append_results(&hourly_results(&[id], from + hour * 3_600_000, 1))
                .await
                .unwrap();
        }
        let batch = {
            let store = store.clone();
            let batch = hourly_results(&[id], from + 1_000, HOURS);
            tokio::spawn(async move { store.append_results(&batch).await })
        };
        let prune = {
            let store = store.clone();
            tokio::spawn(async move { store.prune_rollups(ts(from + DAY)).await })
        };
        batch.await.unwrap().unwrap();
        prune.await.unwrap().unwrap();
    }
}

/// Regression for #79: a bulk delete of two monitors, the lower of which
/// Postgres finds second, while a batch has written the lower one and is
/// about to write the higher. The batch holds the lower monitor against
/// deletion; a delete that took the higher one first would wait for the
/// lower one while the batch waits for the higher: a deadlock. Locking in
/// id order, the delete waits for the batch first. Both commit, and the
/// higher monitor's result is skipped or kept with the monitor gone.
async fn a_bulk_delete_does_not_deadlock_with_a_batch(backend: &Backend) {
    let store = backend.store.clone();
    let acme = account(&*store, "Acme").await;
    let group = store.create_group(acme.id, "Edge", now()).await.unwrap();
    let mut ids = Vec::new();
    for name in ["low", "high"] {
        let created = store
            .create_monitor(acme.id, &monitor(name), None, now())
            .await
            .unwrap();
        ids.push(created.monitor.id);
    }
    ids.sort();
    let (low, high) = (ids[0], ids[1]);
    // Changing an indexed column moves the low monitor's row, and its index
    // entries, after the high one's, so a scan for both finds it second.
    store
        .set_monitors_group(acme.id, &[low], Some(group.id), now())
        .await
        .unwrap();

    // Holding the rollups stops the batch after it has taken the low
    // monitor and written its result, before its rollup.
    let mut rollups = backend.hold_table("check_rollups", "").await;
    let batch = {
        let store = store.clone();
        let batch = hourly_results(&[low, high], BASE, 1);
        tokio::spawn(async move { store.append_results(&batch).await })
    };
    rollups.wait_for_waiter().await;
    let delete = {
        let store = store.clone();
        tokio::spawn(async move { store.delete_monitors(acme.id, &[low, high]).await })
    };
    // The delete now waits for the low monitor, which the batch holds.
    rollups.wait_for_chain().await;
    rollups.release().await;
    batch.await.unwrap().unwrap();
    delete.await.unwrap().unwrap();
    assert!(store.monitors(acme.id).await.unwrap().is_empty());
}

/// Channels added to a monitor at the same moment all stay, also while its
/// set is replaced by one that holds them.
async fn channels_added_at_once_keep_each_other(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let input = monitor("api");
    let created = store.create_monitor(acme.id, &input, None, now()).await;
    let id = created.unwrap().monitor.id;
    let mut channels = Vec::new();
    for n in 0..4 {
        let input = ChannelInput {
            name: format!("Channel {n}"),
            kind: "slack".into(),
            config: ChannelConfig::new(json!({"webhook": "https://hooks.example/x"})),
            enabled: true,
        };
        let channel = store.create_channel(acme.id, &input, now()).await;
        channels.push(channel.unwrap().id);
    }
    for _ in 0..ROUNDS {
        store.set_monitor_channels(acme.id, id, &[]).await.unwrap();
        let mut adding: Vec<_> = channels
            .iter()
            .map(|&channel| {
                let store = store.clone();
                tokio::spawn(async move {
                    store
                        .add_monitor_channel(acme.id, id, channel)
                        .await
                        .map(|_| ())
                })
            })
            .collect();
        let (all, replacing) = (channels.clone(), store.clone());
        adding.push(tokio::spawn(async move {
            replacing.set_monitor_channels(acme.id, id, &all).await
        }));
        for added in adding {
            added.await.unwrap().unwrap();
        }
        let linked = store.monitor_channels(acme.id, id).await.unwrap();
        assert_eq!(linked.len(), channels.len());
    }
}

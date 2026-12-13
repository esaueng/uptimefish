//! Push agents: their ids, tokens, liveness and batch ids, the monitors
//! assigned to them, and isolation between accounts.

use std::sync::Arc;

use std::time::Duration;

use uptimefish_core::schedule::slot_start;
use uptimefish_core::{
    AGENT_LOCATION_MIN, CheckResult, Failure, Incident, Interval, LocationId, MonitorId,
    MonitorState, Outcome, Timestamp,
};
use uptimefish_storage::{
    AgentMark, AgentTokenId, ConflictKind, MAX_ACTIVE_AGENT_TOKENS, Page, Storage, StorageError,
    TimeRange, TokenHash,
};

use crate::harness::{BASE, DAY, HOUR, MINUTE, account, monitor, now, suite, ts};

suite!(
    agents_round_trip,
    agent_tokens_rotate,
    monitors_run_from_agents,
    batch_ids_are_remembered,
    liveness_and_offline_marks,
    agents_are_isolated_between_accounts,
    concurrent_tokens_respect_the_cap,
    agent_results_are_stored_once,
    agent_results_are_stored_once_per_slot,
    a_stale_liveness_read_does_not_mark_a_live_agent_offline,
    an_agents_writes_are_refused_once_its_monitor_moves,
);

fn not_assigned<T: std::fmt::Debug>(result: Result<T, StorageError>) {
    assert!(
        matches!(
            result,
            Err(StorageError::Conflict(ConflictKind::NotAssigned))
        ),
        "expected Conflict(NotAssigned), got {result:?}"
    );
}

fn not_found<T: std::fmt::Debug>(result: Result<T, StorageError>) {
    assert!(
        matches!(result, Err(StorageError::NotFound)),
        "expected NotFound, got {result:?}"
    );
}

async fn agents_round_trip(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let first = store
        .create_agent(acme.id, "Office NAS", ts(5))
        .await
        .unwrap();
    let second = store.create_agent(acme.id, "Lab", ts(6)).await.unwrap();
    // Agent ids are location ids above every node's.
    assert_eq!(first.id, LocationId(AGENT_LOCATION_MIN));
    assert!(first.id.is_agent() && second.id.is_agent());
    assert!(second.id > first.id);
    assert_eq!(first.account, acme.id);
    assert_eq!(first.name, "Office NAS");
    assert_eq!(first.created_at, ts(5));
    assert_eq!((first.last_seen_at, first.offline_since), (None, None));
    assert_eq!(store.agent(acme.id, first.id).await.unwrap(), first);
    assert_eq!(
        store.agents(acme.id).await.unwrap(),
        vec![first.clone(), second.clone()]
    );
    assert_eq!(store.count_agents(acme.id).await.unwrap(), 2);

    assert!(matches!(
        store.create_agent(acme.id, "  ", ts(7)).await,
        Err(StorageError::Invalid(_))
    ));

    store.delete_agent(acme.id, first.id).await.unwrap();
    not_found(store.agent(acme.id, first.id).await);
    not_found(store.delete_agent(acme.id, first.id).await);
    assert_eq!(store.agents(acme.id).await.unwrap(), vec![second.clone()]);
    // Ids are never reused.
    let third = store.create_agent(acme.id, "Third", ts(8)).await.unwrap();
    assert!(third.id > second.id);
}

async fn agent_tokens_rotate(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let agent = store.create_agent(acme.id, "NAS", now()).await.unwrap();
    let a = store
        .create_agent_token(acme.id, agent.id, &TokenHash::of("a"), ts(1))
        .await
        .unwrap();
    assert_eq!(a.agent, agent.id);
    assert_eq!(
        (a.created_at, a.last_used_at, a.revoked_at),
        (ts(1), None, None)
    );
    let b = store
        .create_agent_token(acme.id, agent.id, &TokenHash::of("b"), ts(2))
        .await
        .unwrap();
    assert_eq!(MAX_ACTIVE_AGENT_TOKENS, 2);
    assert!(matches!(
        store
            .create_agent_token(acme.id, agent.id, &TokenHash::of("c"), ts(3))
            .await,
        Err(StorageError::Conflict(ConflictKind::TooManyTokens))
    ));
    assert_eq!(
        store.agent_tokens(acme.id, agent.id).await.unwrap(),
        vec![a.clone(), b.clone()]
    );

    // A token finds its agent until it is revoked.
    let (found, by) = store
        .agent_by_token(&TokenHash::of("a"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!((found, by), (a.clone(), agent.clone()));
    assert_eq!(
        store.agent_by_token(&TokenHash::of("x")).await.unwrap(),
        None
    );
    store
        .revoke_agent_token(acme.id, agent.id, a.id, ts(4))
        .await
        .unwrap();
    assert_eq!(
        store.agent_by_token(&TokenHash::of("a")).await.unwrap(),
        None
    );
    // Revoking again keeps the first time.
    store
        .revoke_agent_token(acme.id, agent.id, a.id, ts(9))
        .await
        .unwrap();
    let tokens = store.agent_tokens(acme.id, agent.id).await.unwrap();
    assert_eq!(tokens[0].revoked_at, Some(ts(4)));
    assert_eq!(tokens[1].revoked_at, None);
    not_found(
        store
            .revoke_agent_token(acme.id, agent.id, AgentTokenId(999_999), ts(4))
            .await,
    );

    // Revoking made room for one more.
    let c = store
        .create_agent_token(acme.id, agent.id, &TokenHash::of("c"), ts(5))
        .await
        .unwrap();
    assert!(
        store
            .agent_by_token(&TokenHash::of("c"))
            .await
            .unwrap()
            .is_some()
    );
    // The same secret cannot be stored twice, even for another agent.
    let other = store.create_agent(acme.id, "Other", now()).await.unwrap();
    assert!(matches!(
        store
            .create_agent_token(acme.id, other.id, &TokenHash::of("c"), ts(5))
            .await,
        Err(StorageError::Conflict(ConflictKind::Token))
    ));

    // Calls move the last-seen and last-used times forward only.
    store.touch_agent(agent.id, c.id, ts(100)).await.unwrap();
    store.touch_agent(agent.id, c.id, ts(50)).await.unwrap();
    assert_eq!(
        store.agent(acme.id, agent.id).await.unwrap().last_seen_at,
        Some(ts(100))
    );
    let tokens = store.agent_tokens(acme.id, agent.id).await.unwrap();
    assert_eq!(tokens[2].last_used_at, Some(ts(100)));
    assert_eq!(tokens[1].last_used_at, None);
    not_found(store.touch_agent(LocationId(1), c.id, ts(1)).await);

    // Deleting the agent deletes its tokens.
    store.delete_agent(acme.id, agent.id).await.unwrap();
    assert_eq!(
        store.agent_by_token(&TokenHash::of("c")).await.unwrap(),
        None
    );
}

async fn monitors_run_from_agents(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let agent = store.create_agent(acme.id, "NAS", now()).await.unwrap();
    let local = store
        .create_monitor(acme.id, &monitor("local"), None, ts(1))
        .await
        .unwrap();
    assert_eq!(local.location, None);
    let remote = store
        .create_monitor_at(acme.id, &monitor("remote"), None, Some(agent.id), ts(2))
        .await
        .unwrap();
    assert_eq!(remote.location, Some(agent.id));
    assert_eq!(
        store.monitor(acme.id, remote.monitor.id).await.unwrap(),
        remote
    );
    let active = store.active_monitors().await.unwrap();
    assert_eq!(active, vec![local.clone(), remote.clone()]);
    assert_eq!(
        store.agent_monitors(acme.id, agent.id).await.unwrap(),
        vec![remote.clone()]
    );

    // An unknown agent stores nothing.
    not_found(
        store
            .create_monitor_at(acme.id, &monitor("x"), None, Some(LocationId(1)), ts(2))
            .await,
    );
    assert_eq!(store.count_monitors(acme.id).await.unwrap(), 2);

    // Moving a monitor, and back.
    let moved = store
        .set_monitor_location(acme.id, local.monitor.id, Some(agent.id), ts(3))
        .await
        .unwrap();
    assert_eq!((moved.location, moved.updated_at), (Some(agent.id), ts(3)));
    assert_eq!(moved.monitor, local.monitor);
    assert_eq!(
        store.agent_monitors(acme.id, agent.id).await.unwrap().len(),
        2
    );
    let back = store
        .set_monitor_location(acme.id, local.monitor.id, None, ts(4))
        .await
        .unwrap();
    assert_eq!(back.location, None);
    not_found(
        store
            .set_monitor_location(acme.id, MonitorId(999_999), None, ts(4))
            .await,
    );

    // Editing a monitor keeps where it runs.
    let mut changed = remote.monitor.clone();
    changed.name = "remote v2".into();
    let updated = store
        .update_monitor(acme.id, &changed, ts(5))
        .await
        .unwrap();
    assert_eq!(updated.location, Some(agent.id));

    // An agent with monitors cannot be deleted.
    assert!(matches!(
        store.delete_agent(acme.id, agent.id).await,
        Err(StorageError::Conflict(ConflictKind::InUse))
    ));
    store
        .delete_monitor(acme.id, remote.monitor.id)
        .await
        .unwrap();
    store.delete_agent(acme.id, agent.id).await.unwrap();
}

async fn batch_ids_are_remembered(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let a = store.create_agent(acme.id, "A", now()).await.unwrap();
    let b = store.create_agent(acme.id, "B", now()).await.unwrap();
    assert!(
        store
            .record_agent_batch(a.id, "batch-1", ts(10))
            .await
            .unwrap()
    );
    assert!(
        !store
            .record_agent_batch(a.id, "batch-1", ts(11))
            .await
            .unwrap()
    );
    // Ids are per agent.
    assert!(
        store
            .record_agent_batch(b.id, "batch-1", ts(12))
            .await
            .unwrap()
    );
    assert!(
        store
            .record_agent_batch(a.id, "batch-2", ts(20))
            .await
            .unwrap()
    );
    assert!(store.agent_batch_seen(a.id, "batch-1").await.unwrap());
    assert!(store.agent_batch_seen(b.id, "batch-1").await.unwrap());
    assert!(!store.agent_batch_seen(b.id, "batch-2").await.unwrap());

    assert_eq!(store.prune_agent_batches(ts(12)).await.unwrap(), 1);
    // Once pruned, an id is new again.
    assert!(
        store
            .record_agent_batch(a.id, "batch-1", ts(30))
            .await
            .unwrap()
    );
    assert!(
        !store
            .record_agent_batch(b.id, "batch-1", ts(30))
            .await
            .unwrap()
    );
    assert!(
        !store
            .record_agent_batch(a.id, "batch-2", ts(30))
            .await
            .unwrap()
    );
}

async fn liveness_and_offline_marks(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let other = account(&*store, "Other").await;
    let idle = store.create_agent(acme.id, "idle", now()).await.unwrap();
    let busy = store.create_agent(other.id, "busy", now()).await.unwrap();
    let secs = |s| Interval::from_secs(s).unwrap();
    for (interval, paused) in [(300, false), (120, false), (20, true)] {
        let mut m = monitor("m");
        m.interval = secs(interval);
        m.paused = paused;
        store
            .create_monitor_at(other.id, &m, None, Some(busy.id), now())
            .await
            .unwrap();
    }
    let liveness = store.agent_liveness().await.unwrap();
    assert_eq!(liveness.len(), 2);
    assert_eq!(liveness[0].agent, idle);
    assert_eq!(liveness[0].shortest_interval, None);
    assert_eq!(liveness[1].agent, busy);
    assert_eq!(
        liveness[1].shortest_interval,
        Some(secs(120)),
        "paused monitors do not count"
    );

    // Last heard from at 10; offline marks need that contact unchanged.
    let token = store
        .create_agent_token(acme.id, idle.id, &TokenHash::of("idle"), ts(1))
        .await
        .unwrap();
    store.touch_agent(idle.id, token.id, ts(10)).await.unwrap();
    // Only the first mark of each change wins.
    assert!(
        store
            .set_agent_offline(idle.id, offline(ts(10), ts(50)))
            .await
            .unwrap()
    );
    assert!(
        !store
            .set_agent_offline(idle.id, offline(ts(10), ts(60)))
            .await
            .unwrap()
    );
    assert_eq!(
        store.agent(acme.id, idle.id).await.unwrap().offline_since,
        Some(ts(50))
    );
    assert!(
        store
            .set_agent_offline(idle.id, AgentMark::Online)
            .await
            .unwrap()
    );
    assert!(
        !store
            .set_agent_offline(idle.id, AgentMark::Online)
            .await
            .unwrap()
    );
    assert_eq!(
        store.agent(acme.id, idle.id).await.unwrap().offline_since,
        None
    );
    assert!(
        !store
            .set_agent_offline(LocationId(1), offline(ts(1), ts(2)))
            .await
            .unwrap()
    );
}

async fn agents_are_isolated_between_accounts(store: Arc<dyn Storage>) {
    let a = account(&*store, "A").await;
    let b = account(&*store, "B").await;
    let a_agent = store.create_agent(a.id, "A agent", now()).await.unwrap();
    let a_token = store
        .create_agent_token(a.id, a_agent.id, &TokenHash::of("a-agent"), now())
        .await
        .unwrap();
    let a_monitor = store
        .create_monitor_at(a.id, &monitor("A"), None, Some(a_agent.id), now())
        .await
        .unwrap();
    let b_monitor = store
        .create_monitor(b.id, &monitor("B"), None, now())
        .await
        .unwrap();

    // B sees none of A's agent.
    not_found(store.agent(b.id, a_agent.id).await);
    assert!(store.agents(b.id).await.unwrap().is_empty());
    assert_eq!(store.count_agents(b.id).await.unwrap(), 0);
    not_found(store.delete_agent(b.id, a_agent.id).await);
    not_found(
        store
            .create_agent_token(b.id, a_agent.id, &TokenHash::of("b-into-a"), now())
            .await,
    );
    not_found(store.agent_tokens(b.id, a_agent.id).await);
    not_found(
        store
            .revoke_agent_token(b.id, a_agent.id, a_token.id, now())
            .await,
    );
    not_found(store.agent_monitors(b.id, a_agent.id).await);

    // B cannot assign its monitors to A's agent, nor move A's monitor.
    not_found(
        store
            .create_monitor_at(b.id, &monitor("sneaky"), None, Some(a_agent.id), now())
            .await,
    );
    not_found(
        store
            .set_monitor_location(b.id, b_monitor.monitor.id, Some(a_agent.id), now())
            .await,
    );
    not_found(
        store
            .set_monitor_location(b.id, a_monitor.monitor.id, None, now())
            .await,
    );

    // A's agent, token and monitor are unchanged.
    assert_eq!(store.agent(a.id, a_agent.id).await.unwrap(), a_agent);
    assert_eq!(
        store.agent_tokens(a.id, a_agent.id).await.unwrap(),
        vec![a_token]
    );
    assert_eq!(
        store.agent_monitors(a.id, a_agent.id).await.unwrap(),
        vec![a_monitor]
    );
    assert_eq!(
        store
            .monitor(b.id, b_monitor.monitor.id)
            .await
            .unwrap()
            .location,
        None
    );
}

async fn concurrent_tokens_respect_the_cap(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let agent = store.create_agent(acme.id, "NAS", now()).await.unwrap();
    let attempts = (0..8).map(|i| {
        let store = store.clone();
        tokio::spawn(async move {
            store
                .create_agent_token(acme.id, agent.id, &TokenHash::of(&format!("t{i}")), now())
                .await
        })
    });
    let mut created = 0;
    for attempt in attempts {
        match attempt.await.unwrap() {
            Ok(_) => created += 1,
            Err(StorageError::Conflict(ConflictKind::TooManyTokens)) => {}
            Err(error) => panic!("unexpected error: {error:?}"),
        }
    }
    assert_eq!(created, MAX_ACTIVE_AGENT_TOKENS);
    assert_eq!(
        store.agent_tokens(acme.id, agent.id).await.unwrap().len(),
        2
    );
}

fn result(monitor: MonitorId, location: LocationId, at: i64, up: bool) -> CheckResult {
    CheckResult {
        monitor,
        location,
        started_at: ts(at),
        elapsed: Duration::from_millis(30),
        outcome: if up {
            Outcome::Up { status: Some(200) }
        } else {
            Outcome::Down {
                failure: uptimefish_core::Failure::Timeout,
            }
        },
        tls_days_remaining: None,
    }
}

/// An agent may send a batch again when the server could not confirm it,
/// so its results are stored once however they arrive; node results keep
/// every row as before.
async fn agent_results_are_stored_once(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let agent = store.create_agent(acme.id, "NAS", now()).await.unwrap();
    let id = store
        .create_monitor_at(acme.id, &monitor("printer"), None, Some(agent.id), now())
        .await
        .unwrap()
        .monitor
        .id;
    assert_eq!(store.newest_result_at(id).await.unwrap(), None);

    let first = result(id, agent.id, BASE + MINUTE, true);
    let second = result(id, agent.id, BASE + 2 * MINUTE, false);
    store
        .append_results(&[first.clone(), second.clone()])
        .await
        .unwrap();
    // The same results again, by every path that stores one.
    store
        .append_results(std::slice::from_ref(&first))
        .await
        .unwrap();
    store
        .append_maintenance_results(std::slice::from_ref(&second))
        .await
        .unwrap();
    let mut state = MonitorState::new();
    state.observe(&second.outcome, second.started_at, 1.try_into().unwrap());
    store.record_observation(&second, &state).await.unwrap();
    assert_eq!(
        store.account_states(acme.id).await.unwrap(),
        vec![(id, state)]
    );

    let all = TimeRange::new(ts(BASE - DAY), ts(BASE + DAY));
    let stored = store
        .results(acme.id, id, all, Page::first(100))
        .await
        .unwrap();
    assert_eq!(stored.len(), 2, "{stored:?}");
    let day = store
        .daily_uptime(acme.id, id, 1, ts(BASE + HOUR))
        .await
        .unwrap();
    assert_eq!(
        day.last().unwrap().uptime.checks,
        2,
        "the rollup counts each once"
    );
    assert_eq!(day.last().unwrap().uptime.up, 1);
    assert_eq!(
        store.newest_result_at(id).await.unwrap(),
        Some(ts(BASE + 2 * MINUTE))
    );

    // Another agent's result at the same time is another result.
    let other = store.create_agent(acme.id, "Lab", now()).await.unwrap();
    store
        .append_results(&[result(id, other.id, BASE + MINUTE, true)])
        .await
        .unwrap();
    // Node results are never merged, even at the same time.
    let node = result(id, LocationId(1), BASE + 3 * MINUTE, true);
    store
        .append_results(&[node.clone(), node.clone()])
        .await
        .unwrap();
    let stored = store
        .results(acme.id, id, all, Page::first(100))
        .await
        .unwrap();
    assert_eq!(stored.len(), 5, "{stored:?}");
    assert_eq!(
        store.newest_result_at(id).await.unwrap(),
        Some(ts(BASE + 3 * MINUTE))
    );
}

/// An agent runs a monitor once per schedule slot, so storage keeps one of
/// its results per slot, by every path, whatever times a leaked token puts
/// on more; rollups count only those kept. Node results are not limited.
async fn agent_results_are_stored_once_per_slot(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let agent = store.create_agent(acme.id, "NAS", now()).await.unwrap();
    let id = store
        .create_monitor_at(acme.id, &monitor("printer"), None, Some(agent.id), now())
        .await
        .unwrap()
        .monitor
        .id;
    let interval = Interval::from_secs(60).unwrap();
    let slot = slot_start(id, interval, ts(BASE + HOUR)).as_unix_millis();

    // One slot, many results a millisecond apart, by every path.
    let at = |i: i64| result(id, agent.id, slot + i, i % 2 == 0);
    store.append_results(&[at(0), at(1), at(2)]).await.unwrap();
    store.append_agent_result(&at(3), false).await.unwrap();
    store.append_agent_result(&at(4), true).await.unwrap();
    store.append_maintenance_results(&[at(5)]).await.unwrap();
    let mut state = MonitorState::new();
    state.observe(&at(6).outcome, at(6).started_at, 1.try_into().unwrap());
    store
        .record_agent_observation(&at(6), &state)
        .await
        .unwrap();
    // The slot's last millisecond too.
    store
        .append_agent_result(&at(interval_ms(interval) - 1), false)
        .await
        .unwrap();
    // The next slot and the one before are other slots.
    store
        .append_agent_result(&at(interval_ms(interval)), false)
        .await
        .unwrap();
    store.append_agent_result(&at(-1), false).await.unwrap();

    let all = TimeRange::new(ts(BASE - DAY), ts(BASE + DAY));
    let stored = store
        .results(acme.id, id, all, Page::first(100))
        .await
        .unwrap();
    let mut times: Vec<i64> = stored
        .iter()
        .map(|r| r.started_at.as_unix_millis())
        .collect();
    times.sort_unstable();
    assert_eq!(times, [slot - 1, slot, slot + interval_ms(interval)]);
    let day = store
        .daily_uptime(acme.id, id, 1, ts(BASE + 2 * HOUR))
        .await
        .unwrap();
    assert_eq!(
        day.iter().map(|d| d.uptime.checks).sum::<u64>(),
        3,
        "the rollups count the kept ones only"
    );

    // Node results in the same slot are all kept.
    let node = |i: i64| result(id, LocationId(1), slot + i, true);
    store.append_results(&[node(0), node(1)]).await.unwrap();
    let stored = store
        .results(acme.id, id, all, Page::first(100))
        .await
        .unwrap();
    assert_eq!(stored.len(), 5, "{stored:?}");
}

fn interval_ms(interval: Interval) -> i64 {
    i64::from(interval.as_secs()) * 1000
}

fn offline(seen: Timestamp, since: Timestamp) -> AgentMark {
    AgentMark::Offline { seen, since }
}

/// The watcher reads an agent's last contact, finds it silent and marks it
/// offline since the time that silence crossed the limit. If the agent
/// called in between, the mark must not be written, even when that call's
/// time is itself still before the mark (a clock behind, or a slow commit).
async fn a_stale_liveness_read_does_not_mark_a_live_agent_offline(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let agent = store.create_agent(acme.id, "NAS", now()).await.unwrap();
    let token = store
        .create_agent_token(acme.id, agent.id, &TokenHash::of("nas"), ts(1))
        .await
        .unwrap();
    store
        .touch_agent(agent.id, token.id, ts(10_000))
        .await
        .unwrap();

    // The watcher's read.
    let read = store.agent_liveness().await.unwrap();
    let seen = read[0].agent.last_seen_at.unwrap();
    assert_eq!(seen, ts(10_000));
    let since = ts(seen.as_unix_millis() + 120_000);
    // The agent calls before the watcher writes, at a time still before
    // the mark.
    store
        .touch_agent(agent.id, token.id, ts(20_000))
        .await
        .unwrap();
    assert!(
        !store
            .set_agent_offline(agent.id, offline(seen, since))
            .await
            .unwrap()
    );
    assert_eq!(
        store.agent(acme.id, agent.id).await.unwrap().offline_since,
        None
    );

    // Silent since: the next read's mark is written.
    let seen = store
        .agent(acme.id, agent.id)
        .await
        .unwrap()
        .last_seen_at
        .unwrap();
    assert_eq!(seen, ts(20_000));
    let since = ts(seen.as_unix_millis() + 120_000);
    assert!(
        store
            .set_agent_offline(agent.id, offline(seen, since))
            .await
            .unwrap()
    );
    assert_eq!(
        store.agent(acme.id, agent.id).await.unwrap().offline_since,
        Some(since)
    );

    // An agent never seen is never marked offline.
    let never = store.create_agent(acme.id, "New", now()).await.unwrap();
    assert!(
        !store
            .set_agent_offline(never.id, offline(ts(0), ts(1)))
            .await
            .unwrap()
    );
}

/// The engine writes an agent's result after reading that the monitor runs
/// from the agent. If the monitor moves in between, every write for that
/// result is refused and leaves state, incidents and history as they were.
/// A result whose transition committed before the move is still appended.
async fn an_agents_writes_are_refused_once_its_monitor_moves(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let agent = store.create_agent(acme.id, "NAS", now()).await.unwrap();
    let other = store.create_agent(acme.id, "Lab", now()).await.unwrap();
    let id = store
        .create_monitor_at(acme.id, &monitor("printer"), None, Some(agent.id), now())
        .await
        .unwrap()
        .monitor
        .id;
    let threshold = 1.try_into().unwrap();
    let all = TimeRange::new(ts(BASE - DAY), ts(BASE + DAY));
    let history = async || {
        store
            .results(acme.id, id, all, Page::first(100))
            .await
            .unwrap()
            .len()
    };
    let incident = |at| Incident {
        monitor: id,
        started_at: ts(at),
        resolved_at: None,
        cause: Failure::Timeout,
    };

    // While it runs from the agent, each write goes through.
    let up = result(id, agent.id, BASE + MINUTE, true);
    let mut state = MonitorState::new();
    state.observe(&up.outcome, up.started_at, threshold);
    store.record_agent_observation(&up, &state).await.unwrap();
    store
        .append_agent_result(&result(id, agent.id, BASE + 2 * MINUTE, true), false)
        .await
        .unwrap();
    let down = result(id, agent.id, BASE + 3 * MINUTE, false);
    state.observe(&down.outcome, down.started_at, threshold);
    store
        .open_agent_incident(agent.id, &incident(BASE + 3 * MINUTE), &state, None)
        .await
        .unwrap();
    assert_eq!(history().await, 2);
    let saved = store.account_states(acme.id).await.unwrap();
    assert_eq!(saved, vec![(id, state)]);

    // The engine's read: still on the agent.
    let read = store.monitor(acme.id, id).await.unwrap();
    assert_eq!(read.location, Some(agent.id));
    // Moved before the engine writes, to another agent and to the server.
    for moved_to in [Some(other.id), None] {
        store
            .set_monitor_location(acme.id, id, moved_to, now())
            .await
            .unwrap();
        let mut next = state;
        let later = result(id, agent.id, BASE + 4 * MINUTE, true);
        next.observe(&later.outcome, later.started_at, threshold);
        not_assigned(store.record_agent_observation(&later, &next).await);
        not_assigned(store.append_agent_result(&later, false).await);
        not_assigned(store.append_agent_result(&later, true).await);
        not_assigned(
            store
                .resolve_agent_incident(agent.id, id, later.started_at, &next, None)
                .await,
        );
        not_assigned(
            store
                .open_agent_incident(agent.id, &incident(BASE + 5 * MINUTE), &next, None)
                .await,
        );
        assert_eq!(history().await, 2, "no result written");
        assert_eq!(store.account_states(acme.id).await.unwrap(), saved);
        let open = store.open_incident_for(acme.id, id).await.unwrap();
        assert_eq!(open.unwrap().incident.started_at, ts(BASE + 3 * MINUTE));
    }

    // The failure whose incident committed before the move is still
    // appended, without the check, as the engine does after a transition:
    // once, however often.
    for _ in 0..2 {
        store
            .append_results(std::slice::from_ref(&down))
            .await
            .unwrap();
    }
    assert_eq!(history().await, 3);

    // Node results are written as before.
    let node = result(id, LocationId(1), BASE + 6 * MINUTE, true);
    store
        .append_results(std::slice::from_ref(&node))
        .await
        .unwrap();
    assert_eq!(history().await, 4);

    // A monitor that is gone: its result is skipped, the rest not found.
    store.delete_monitor(acme.id, id).await.unwrap();
    store.append_agent_result(&up, false).await.unwrap();
    not_found(store.record_agent_observation(&up, &state).await);
    not_found(
        store
            .open_agent_incident(agent.id, &incident(BASE), &state, None)
            .await,
    );
}

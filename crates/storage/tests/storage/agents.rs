//! Push agents: their ids, tokens, liveness and batch ids, the monitors
//! assigned to them, and isolation between accounts.

use std::sync::Arc;

use uptimefish_core::{AGENT_LOCATION_MIN, Interval, LocationId, MonitorId};
use uptimefish_storage::{
    AgentTokenId, ConflictKind, MAX_ACTIVE_AGENT_TOKENS, Storage, StorageError, TokenHash,
};

use crate::harness::{account, monitor, now, suite, ts};

suite!(
    agents_round_trip,
    agent_tokens_rotate,
    monitors_run_from_agents,
    batch_ids_are_remembered,
    liveness_and_offline_marks,
    agents_are_isolated_between_accounts,
    concurrent_tokens_respect_the_cap,
);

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

    // Only the first mark of each change wins.
    assert!(
        store
            .set_agent_offline(idle.id, Some(ts(50)))
            .await
            .unwrap()
    );
    assert!(
        !store
            .set_agent_offline(idle.id, Some(ts(60)))
            .await
            .unwrap()
    );
    assert_eq!(
        store.agent(acme.id, idle.id).await.unwrap().offline_since,
        Some(ts(50))
    );
    assert!(store.set_agent_offline(idle.id, None).await.unwrap());
    assert!(!store.set_agent_offline(idle.id, None).await.unwrap());
    assert_eq!(
        store.agent(acme.id, idle.id).await.unwrap().offline_since,
        None
    );
    assert!(
        !store
            .set_agent_offline(LocationId(1), Some(ts(1)))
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

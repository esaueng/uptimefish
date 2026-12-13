//! The alert outbox: rows written with incident transitions, claims and
//! their ownership rules, the fence, marking sent, progress from the
//! delivery log, and pruning.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use uptimefish_core::{Failure, Incident, MonitorId, MonitorState, Status};
use uptimefish_storage::{
    AccountId, ChannelConfig, ChannelId, ChannelInput, ConflictKind, DeliveryKey, EMAIL_KIND,
    NewDelivery, NewOutbox, OUTBOX_CLAIM_PAGE, OUTBOX_REPLAY_WINDOW, OutboxEntry, OutboxEvent,
    OutboxId, Page, SenderId, Storage, StorageError, SubscriberId,
};

use crate::harness::{
    BASE, Backend, HOUR, MINUTE, account, backend_suite, monitor, now, suite, ts,
};

suite!(
    a_row_commits_with_its_incident,
    a_recovery_row_starts_with_its_incident,
    a_refused_transition_writes_no_row,
    claims_take_only_what_is_due,
    claims_follow_the_epochs,
    claims_come_in_pages_by_id,
    unsent_rows_past_the_window_expire_once,
    only_the_owner_passes_the_fence_and_marks_sent,
    progress_comes_from_successful_deliveries,
    deliveries_carry_the_outbox_fields,
    pruning_keeps_the_delivery_log,
    deleting_a_monitor_deletes_its_rows,
);

backend_suite!(
    a_failed_state_save_writes_no_row,
    one_row_per_incident_and_event,
    concurrent_claims_take_disjoint_rows,
    a_claim_skips_a_row_being_marked_sent,
    a_fence_waiting_on_a_claim_sees_the_new_owner,
);

fn sender(id: &str) -> SenderId {
    SenderId::new(id).unwrap()
}

fn draft(owner: &SenderId, epoch: Option<u64>, at: i64) -> NewOutbox {
    NewOutbox {
        monitor_name: "api".into(),
        monitor_target: "https://example.com/health".into(),
        down_since: ts(at),
        created_at: ts(at),
        raised_epoch: epoch,
        owner: owner.clone(),
    }
}

fn incident(monitor: MonitorId, at: i64) -> Incident {
    Incident {
        monitor,
        started_at: ts(at),
        resolved_at: None,
        cause: Failure::Status { code: 503 },
    }
}

fn state(status: Status, at: i64) -> MonitorState {
    MonitorState {
        status,
        consecutive_failures: u32::from(status == Status::Down),
        since: Some(ts(at)),
        outage_since: (status == Status::Down).then(|| ts(at)),
        last_failure_at: (status == Status::Down).then(|| ts(at)),
    }
}

async fn new_monitor(store: &dyn Storage, account: AccountId, name: &str) -> MonitorId {
    store
        .create_monitor(account, &monitor(name), None, now())
        .await
        .unwrap()
        .monitor
        .id
}

/// Opens and resolves an incident on `monitor` at `at`, writing a down row
/// and a recovery row owned by `owner`. Returns their ids.
async fn outage(
    store: &dyn Storage,
    monitor: MonitorId,
    owner: &SenderId,
    epoch: Option<u64>,
    at: i64,
) -> (OutboxId, OutboxId) {
    let (_, down) = store
        .open_incident(
            &incident(monitor, at),
            &state(Status::Down, at),
            Some(&draft(owner, epoch, at)),
        )
        .await
        .unwrap();
    let (_, up) = store
        .resolve_incident(
            monitor,
            ts(at + 1),
            &state(Status::Up, at + 1),
            Some(&draft(owner, epoch, at + 1)),
        )
        .await
        .unwrap();
    (down.unwrap(), up.unwrap())
}

async fn rows(store: &dyn Storage, monitor: MonitorId) -> Vec<OutboxEntry> {
    let mut rows = store
        .monitor_outbox(monitor, Page::first(100))
        .await
        .unwrap();
    rows.reverse();
    rows
}

fn ids(entries: &[OutboxEntry]) -> Vec<OutboxId> {
    entries.iter().map(|e| e.id).collect()
}

async fn a_row_commits_with_its_incident(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let owner = sender("a:0123456789abcdef0123456789abcdef");

    let (record, outbox) = store
        .open_incident(
            &incident(id, BASE),
            &state(Status::Down, BASE),
            Some(&draft(&owner, Some(7), BASE + 5)),
        )
        .await
        .unwrap();
    let outbox = outbox.expect("a row was written");
    assert_eq!(
        rows(&*store, id).await,
        [OutboxEntry {
            id: outbox,
            account: acme.id,
            monitor: id,
            incident: Some(record.id),
            event: OutboxEvent::Down {
                cause: Failure::Status { code: 503 }
            },
            monitor_name: "api".into(),
            monitor_target: "https://example.com/health".into(),
            started_at: ts(BASE),
            created_at: ts(BASE + 5),
            raised_epoch: Some(7),
            owner: owner.clone(),
            owner_epoch: Some(7),
            claimed_at: ts(BASE + 5),
            claims: 1,
            sent_at: None,
            expired_at: None,
        }]
    );
    // The state was saved in the same transaction.
    assert_eq!(
        store.account_states(acme.id).await.unwrap(),
        [(id, state(Status::Down, BASE))]
    );

    // Without a draft, no row, as before the outbox.
    let (_, none) = store
        .resolve_incident(
            id,
            ts(BASE + MINUTE),
            &state(Status::Up, BASE + MINUTE),
            None,
        )
        .await
        .unwrap();
    assert_eq!(none, None);
    let (_, none) = store
        .open_incident(&incident(id, BASE + HOUR), &state(Status::Down, BASE), None)
        .await
        .unwrap();
    assert_eq!(none, None);
    assert_eq!(rows(&*store, id).await.len(), 1);
}

async fn a_recovery_row_starts_with_its_incident(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let owner = sender("b:1");
    let (opened, _) = store
        .open_incident(&incident(id, BASE), &state(Status::Down, BASE), None)
        .await
        .unwrap();

    // The draft's own start, from the engine's state, differs: the
    // incident's wins.
    let mut recovery = draft(&owner, None, BASE + 10 * MINUTE);
    recovery.down_since = ts(BASE + 2 * MINUTE);
    let (resolved, first) = store
        .resolve_incident(
            id,
            ts(BASE + 9 * MINUTE),
            &state(Status::Up, BASE + 9 * MINUTE),
            Some(&recovery),
        )
        .await
        .unwrap();
    assert_eq!(resolved.unwrap().id, opened.id);
    // With nothing open, the row has no incident and starts at the draft's
    // start.
    let (resolved, second) = store
        .resolve_incident(
            id,
            ts(BASE + 11 * MINUTE),
            &state(Status::Up, BASE + 11 * MINUTE),
            Some(&recovery),
        )
        .await
        .unwrap();
    assert_eq!(resolved, None);

    let found = rows(&*store, id).await;
    assert_eq!(ids(&found), [first.unwrap(), second.unwrap()]);
    assert_eq!(found[0].incident, Some(opened.id));
    assert_eq!(found[0].started_at, ts(BASE));
    assert_eq!(
        found[0].event,
        OutboxEvent::Recovered {
            resolved_at: ts(BASE + 9 * MINUTE)
        }
    );
    assert_eq!(found[0].raised_epoch, None);
    assert_eq!(found[0].owner_epoch, None);
    assert_eq!(found[1].incident, None);
    assert_eq!(found[1].started_at, ts(BASE + 2 * MINUTE));
    assert_eq!(
        found[1].event,
        OutboxEvent::Recovered {
            resolved_at: ts(BASE + 11 * MINUTE)
        }
    );
}

async fn a_refused_transition_writes_no_row(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let owner = sender("a:1");
    let with = draft(&owner, Some(3), BASE);
    store
        .open_incident(&incident(id, BASE), &state(Status::Down, BASE), Some(&with))
        .await
        .unwrap();

    // An incident is already open: the second alert is not owed.
    let again = store
        .open_incident(
            &incident(id, BASE + MINUTE),
            &state(Status::Down, BASE + MINUTE),
            Some(&with),
        )
        .await;
    assert!(
        matches!(
            again,
            Err(StorageError::Conflict(ConflictKind::OpenIncident))
        ),
        "{again:?}"
    );
    assert_eq!(rows(&*store, id).await.len(), 1);

    // A monitor that is gone.
    let gone = store
        .open_incident(
            &incident(MonitorId(999_999), BASE),
            &MonitorState::new(),
            Some(&with),
        )
        .await;
    assert!(matches!(gone, Err(StorageError::NotFound)), "{gone:?}");
    let gone = store
        .resolve_incident(
            MonitorId(999_999),
            ts(BASE),
            &MonitorState::new(),
            Some(&with),
        )
        .await;
    assert!(matches!(gone, Err(StorageError::NotFound)), "{gone:?}");

    // An agent's monitor that moved to another agent.
    let agent = store.create_agent(acme.id, "NAS", now()).await.unwrap();
    let other = store.create_agent(acme.id, "Lab", now()).await.unwrap();
    let moved = store
        .create_monitor_at(acme.id, &monitor("printer"), None, Some(agent.id), now())
        .await
        .unwrap()
        .monitor
        .id;
    store
        .set_monitor_location(acme.id, moved, Some(other.id), now())
        .await
        .unwrap();
    let refused = store
        .open_agent_incident(
            agent.id,
            &incident(moved, BASE),
            &state(Status::Down, BASE),
            Some(&with),
        )
        .await;
    assert!(
        matches!(
            refused,
            Err(StorageError::Conflict(ConflictKind::NotAssigned))
        ),
        "{refused:?}"
    );
    let refused = store
        .resolve_agent_incident(
            agent.id,
            moved,
            ts(BASE),
            &state(Status::Up, BASE),
            Some(&with),
        )
        .await;
    assert!(
        matches!(
            refused,
            Err(StorageError::Conflict(ConflictKind::NotAssigned))
        ),
        "{refused:?}"
    );
    assert!(rows(&*store, moved).await.is_empty());

    // From the agent it now runs on, both go through, each with its row.
    store
        .open_agent_incident(
            other.id,
            &incident(moved, BASE),
            &state(Status::Down, BASE),
            Some(&with),
        )
        .await
        .unwrap();
    store
        .resolve_agent_incident(
            other.id,
            moved,
            ts(BASE + 1),
            &state(Status::Up, BASE + 1),
            Some(&with),
        )
        .await
        .unwrap();
    let found = rows(&*store, moved).await;
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].event.name(), "down");
    assert_eq!(found[1].event.name(), "recovered");
}

/// A write after the row's, in the same transaction, fails: the row is
/// rolled back with the incident.
async fn a_failed_state_save_writes_no_row(backend: &Backend) {
    let store = &*backend.store;
    let acme = account(store, "Acme").await;
    let id = new_monitor(store, acme.id, "api").await;
    let owner = sender("a:1");
    backend.fail_writes_to("monitor_states").await;
    let failed = store
        .open_incident(
            &incident(id, BASE),
            &state(Status::Down, BASE),
            Some(&draft(&owner, None, BASE)),
        )
        .await;
    assert!(failed.is_err());
    assert!(rows(store, id).await.is_empty());
    assert_eq!(store.open_incident_for(acme.id, id).await.unwrap(), None);
    let failed = store
        .resolve_incident(
            id,
            ts(BASE),
            &state(Status::Up, BASE),
            Some(&draft(&owner, None, BASE)),
        )
        .await;
    assert!(failed.is_err());
    assert!(rows(store, id).await.is_empty());
}

/// The database keeps one alert per incident and event, even from a writer
/// that bypasses the store.
async fn one_row_per_incident_and_event(backend: &Backend) {
    let store = &*backend.store;
    let acme = account(store, "Acme").await;
    let id = new_monitor(store, acme.id, "api").await;
    let (down, _) = outage(store, id, &sender("a:1"), None, BASE).await;
    // A copy of a row, by another sender, with `incident` as its incident.
    let copy = |incident: &str| {
        format!(
            "INSERT INTO alert_outbox (account_id, monitor_id, incident_id, event, \
             monitor_name, monitor_target, started_at, resolved_at, cause, created_at, \
             raised_epoch, owner, owner_epoch, claimed_at) \
             SELECT account_id, monitor_id, {incident}, event, monitor_name, monitor_target, \
             started_at, resolved_at, cause, created_at, raised_epoch, 'b:1', owner_epoch, \
             claimed_at FROM alert_outbox WHERE id = {}",
            down.get()
        )
    };
    assert!(backend.execute(&copy("incident_id")).await.is_err());
    // Rows without an incident, as for a recovery with none open, may
    // repeat.
    backend.execute(&copy("NULL")).await.unwrap();
    backend.execute(&copy("NULL")).await.unwrap();
    assert_eq!(rows(store, id).await.len(), 4);
}

async fn claims_take_only_what_is_due(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let a = sender("a:1");
    let b = sender("b:1");
    let (down, up) = outage(&*store, id, &a, None, BASE).await;
    let at = BASE + 10 * MINUTE;

    // Its own process's rows are left to it: its older engine may still be
    // sending them.
    let claim = store
        .claim_outbox(&a, None, ts(at), OUTBOX_CLAIM_PAGE)
        .await
        .unwrap();
    assert!(claim.claimed.is_empty() && claim.expired.is_empty());

    // Another process takes both, oldest first.
    let claim = store
        .claim_outbox(&b, Some(4), ts(at), OUTBOX_CLAIM_PAGE)
        .await
        .unwrap();
    assert_eq!(ids(&claim.claimed), [down, up]);
    for entry in &claim.claimed {
        assert_eq!(entry.owner, b);
        assert_eq!(entry.owner_epoch, Some(4));
        assert_eq!(entry.claimed_at, ts(at));
        assert_eq!(entry.claims, 2);
        assert_eq!(entry.raised_epoch, None, "the raising epoch stays");
    }
    assert!(claim.expired.is_empty());
    assert_eq!(rows(&*store, id).await, claim.claimed);

    // Sent rows are never claimed.
    assert!(store.outbox_sent(down, &b, ts(at + 1)).await.unwrap());
    let claim = store
        .claim_outbox(&a, Some(5), ts(at + 2), OUTBOX_CLAIM_PAGE)
        .await
        .unwrap();
    assert_eq!(ids(&claim.claimed), [up]);
}

async fn claims_follow_the_epochs(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let at = ts(BASE + MINUTE);
    let (down, up) = outage(&*store, id, &sender("a:1"), Some(5), BASE).await;
    let claim = |owner: &'static str, epoch| {
        let store = store.clone();
        async move {
            ids(&store
                .claim_outbox(&sender(owner), epoch, at, OUTBOX_CLAIM_PAGE)
                .await
                .unwrap()
                .claimed)
        }
    };

    // A lower or equal epoch leaves them.
    assert!(claim("b:1", Some(4)).await.is_empty());
    assert!(claim("b:1", Some(5)).await.is_empty());
    // A higher epoch takes them.
    assert_eq!(claim("b:1", Some(6)).await, [down, up]);
    // An engine without a lease may take a row under any epoch...
    assert_eq!(claim("n:1", None).await, [down, up]);
    // ...and any epoch may take a row its owner holds without one.
    assert_eq!(claim("a:2", Some(1)).await, [down, up]);
    let found = rows(&*store, id).await;
    assert!(
        found
            .iter()
            .all(|e| e.owner_epoch == Some(1) && e.claims == 4)
    );
}

async fn claims_come_in_pages_by_id(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let a = sender("a:1");
    let mut all = Vec::new();
    for (n, name) in ["one", "two", "three"].into_iter().enumerate() {
        let id = new_monitor(&*store, acme.id, name).await;
        let (down, up) = outage(&*store, id, &a, None, BASE + n as i64 * 10).await;
        all.extend([down, up]);
    }
    let b = sender("b:1");
    let at = ts(BASE + MINUTE);
    let mut claimed = Vec::new();
    loop {
        let page = store.claim_outbox(&b, Some(1), at, 4).await.unwrap();
        let full = page.claimed.len() == 4;
        claimed.extend(ids(&page.claimed));
        if !full {
            break;
        }
    }
    assert_eq!(claimed, all);
    assert_eq!(OUTBOX_CLAIM_PAGE, 1000);
}

async fn unsent_rows_past_the_window_expire_once(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let a = sender("a:1");
    let window = i64::try_from(OUTBOX_REPLAY_WINDOW.as_millis()).unwrap();
    assert_eq!(window, HOUR);
    let (old_down, old_up) = outage(&*store, id, &a, None, BASE).await;
    let (sent, sent_up) = outage(&*store, id, &a, None, BASE + 2).await;
    assert!(store.outbox_sent(sent, &a, ts(BASE + 3)).await.unwrap());
    let (edge, _) = outage(&*store, id, &a, None, BASE + 10).await;
    let now = BASE + 10 + window;

    // The owner's own claim expires nothing: it may still be sending.
    let claim = store.claim_outbox(&a, None, ts(now), 10).await.unwrap();
    assert!(claim.expired.is_empty());

    // Another process expires the old unsent rows, once, and takes what is
    // exactly at the window's edge.
    let b = sender("b:1");
    let claim = store.claim_outbox(&b, None, ts(now), 10).await.unwrap();
    let expired: Vec<_> = claim
        .expired
        .iter()
        .map(|e| (e.id, e.monitor, e.event, e.created_at))
        .collect();
    let at = |n| ts(BASE + n);
    assert_eq!(
        expired.iter().map(|e| e.0).collect::<BTreeSet<_>>(),
        [old_down, old_up, sent_up].into_iter().collect()
    );
    assert!(expired.contains(&(old_down, id, "down", at(0))));
    assert!(expired.contains(&(old_up, id, "recovered", at(1))));
    assert_eq!(ids(&claim.claimed)[0], edge);
    let again = store
        .claim_outbox(&sender("c:1"), None, ts(now), 10)
        .await
        .unwrap();
    assert!(again.expired.is_empty(), "reported once");

    let found = rows(&*store, id).await;
    let row = |id| found.iter().find(|e| e.id == id).unwrap();
    assert_eq!(row(old_down).expired_at, Some(ts(now)));
    assert_eq!(row(old_down).owner, a, "an expired row keeps its owner");
    assert_eq!(row(sent).expired_at, None);
    assert_eq!(row(edge).expired_at, None);
}

async fn only_the_owner_passes_the_fence_and_marks_sent(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let a = sender("a:1");
    let b = sender("b:1");
    let (down, up) = outage(&*store, id, &a, Some(1), BASE).await;

    assert!(store.fence_outbox(down, &a, ts(BASE + 5)).await.unwrap());
    assert_eq!(rows(&*store, id).await[0].claimed_at, ts(BASE + 5));
    assert!(!store.fence_outbox(down, &b, ts(BASE + 6)).await.unwrap());
    assert!(!store.outbox_sent(down, &b, ts(BASE + 6)).await.unwrap());

    // Once b claims it, a's next attempt stops at the fence.
    store
        .claim_outbox(&b, Some(2), ts(BASE + 7), OUTBOX_CLAIM_PAGE)
        .await
        .unwrap();
    assert!(!store.fence_outbox(down, &a, ts(BASE + 8)).await.unwrap());
    assert!(!store.outbox_sent(down, &a, ts(BASE + 8)).await.unwrap());
    assert!(store.fence_outbox(down, &b, ts(BASE + 8)).await.unwrap());
    assert!(store.outbox_sent(down, &b, ts(BASE + 9)).await.unwrap());
    // Sent once; then the fence fails too.
    assert!(!store.outbox_sent(down, &b, ts(BASE + 10)).await.unwrap());
    assert!(!store.fence_outbox(down, &b, ts(BASE + 10)).await.unwrap());

    let found = rows(&*store, id).await;
    assert_eq!(found[0].sent_at, Some(ts(BASE + 9)));
    assert_eq!(found[1].id, up);
    assert_eq!(found[1].sent_at, None);
    // An unknown row.
    let unknown = OutboxId(up.get() + 1_000);
    assert!(!store.fence_outbox(unknown, &b, now()).await.unwrap());
    assert!(!store.outbox_sent(unknown, &b, now()).await.unwrap());
}

fn channel(name: &str) -> ChannelInput {
    ChannelInput {
        name: name.into(),
        kind: "webhook".into(),
        config: ChannelConfig::new(json!({"url": "https://hooks.example.com/"})),
        enabled: true,
    }
}

fn attempt(
    account: AccountId,
    channel: Option<ChannelId>,
    outbox: OutboxId,
    subscriber: Option<SubscriberId>,
    ok: bool,
) -> NewDelivery {
    NewDelivery {
        account,
        channel,
        incident: None,
        channel_kind: if channel.is_some() {
            "webhook"
        } else {
            EMAIL_KIND
        }
        .into(),
        event: "down".into(),
        at: now(),
        ok,
        error_code: (!ok).then(|| "http_500".into()),
        key: DeliveryKey::random(),
        outbox: Some(outbox),
        lease_epoch: Some(1_800_000_000_000_000),
        subscriber,
    }
}

async fn progress_comes_from_successful_deliveries(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let (down, up) = outage(&*store, id, &sender("a:1"), None, BASE).await;
    let ok = store
        .create_channel(acme.id, &channel("ok"), now())
        .await
        .unwrap();
    let failed = store
        .create_channel(acme.id, &channel("failed"), now())
        .await
        .unwrap();
    for delivery in [
        attempt(acme.id, Some(ok.id), down, None, false),
        attempt(acme.id, Some(ok.id), down, None, true),
        attempt(acme.id, Some(failed.id), down, None, false),
        attempt(acme.id, None, down, Some(SubscriberId(41)), true),
        attempt(acme.id, None, down, Some(SubscriberId(42)), false),
        attempt(acme.id, Some(failed.id), up, None, true),
    ] {
        store.record_delivery(&delivery).await.unwrap();
    }
    let progress = store.outbox_progress(down).await.unwrap();
    assert_eq!(progress.channels, [ok.id].into_iter().collect());
    assert_eq!(
        progress.subscribers,
        [SubscriberId(41)].into_iter().collect()
    );
    let progress = store.outbox_progress(up).await.unwrap();
    assert_eq!(progress.channels, [failed.id].into_iter().collect());
    assert!(progress.subscribers.is_empty());
}

async fn deliveries_carry_the_outbox_fields(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let other = account(&*store, "Other").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let (down, _) = outage(&*store, id, &sender("a:1"), None, BASE).await;
    let mut sent = attempt(acme.id, None, down, Some(SubscriberId(7)), true);
    sent.key = Some(DeliveryKey::from_bytes([3; 16]));

    let logged = store.record_delivery(&sent).await.unwrap();
    assert_eq!(logged.outbox, Some(down));
    assert_eq!(logged.lease_epoch, Some(1_800_000_000_000_000));
    assert_eq!(logged.subscriber, Some(SubscriberId(7)));
    let log = store.deliveries(acme.id, Page::first(10)).await.unwrap();
    assert_eq!(log, std::slice::from_ref(&logged));

    // A retried write with the same fields finds the first; one that
    // differs in any new field reused the key.
    assert_eq!(store.record_delivery(&sent).await.unwrap(), logged);
    for changed in [
        NewDelivery {
            lease_epoch: Some(1),
            ..sent.clone()
        },
        NewDelivery {
            lease_epoch: None,
            ..sent.clone()
        },
        NewDelivery {
            subscriber: Some(SubscriberId(8)),
            ..sent.clone()
        },
        NewDelivery {
            outbox: None,
            ..sent.clone()
        },
    ] {
        let reused = store.record_delivery(&changed).await;
        assert!(
            matches!(reused, Err(StorageError::Conflict(ConflictKind::Other))),
            "{reused:?}"
        );
    }

    // The outbox row must be the delivery's account's.
    let theirs = NewDelivery {
        account: other.id,
        key: None,
        ..sent.clone()
    };
    let refused = store.record_delivery(&theirs).await;
    assert!(
        matches!(refused, Err(StorageError::NotFound)),
        "{refused:?}"
    );
    // An epoch too large to store is refused, not wrapped.
    let huge = NewDelivery {
        lease_epoch: Some(u64::MAX),
        key: None,
        ..sent
    };
    assert!(matches!(
        store.record_delivery(&huge).await,
        Err(StorageError::Invalid(_))
    ));
}

async fn pruning_keeps_the_delivery_log(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let a = sender("a:1");
    let (old_down, _) = outage(&*store, id, &a, None, BASE).await;
    assert!(store.outbox_sent(old_down, &a, ts(BASE + 2)).await.unwrap());
    let (kept, _) = outage(&*store, id, &a, None, BASE + HOUR).await;
    let logged = store
        .record_delivery(&attempt(acme.id, None, old_down, None, true))
        .await
        .unwrap();

    let pruned = store.prune_outbox(ts(BASE + HOUR)).await.unwrap();
    assert_eq!((pruned.deleted, pruned.unsent), (2, 1));
    assert_eq!(rows(&*store, id).await[0].id, kept);
    assert_eq!(rows(&*store, id).await.len(), 2);
    // The log entry stays, without its link.
    let log = store.deliveries(acme.id, Page::first(10)).await.unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].id, logged.id);
    assert_eq!(log[0].outbox, None);
    assert_eq!(log[0].subscriber, logged.subscriber);
    assert_eq!(
        store.prune_outbox(ts(BASE + HOUR)).await.unwrap().deleted,
        0
    );
}

async fn deleting_a_monitor_deletes_its_rows(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let kept = new_monitor(&*store, acme.id, "kept").await;
    let a = sender("a:1");
    let (down, _) = outage(&*store, id, &a, None, BASE).await;
    let (other, _) = outage(&*store, kept, &a, None, BASE).await;
    store.delete_monitor(acme.id, id).await.unwrap();
    assert!(rows(&*store, id).await.is_empty());
    // Its owner's next attempt stops at the fence.
    assert!(!store.fence_outbox(down, &a, now()).await.unwrap());
    assert!(store.fence_outbox(other, &a, now()).await.unwrap());
    let claim = store
        .claim_outbox(&sender("b:1"), None, ts(BASE + MINUTE), OUTBOX_CLAIM_PAGE)
        .await
        .unwrap();
    assert_eq!(claim.claimed.len(), 2);
    assert!(claim.claimed.iter().all(|e| e.monitor == kept));
}

/// Two processes claiming at once each take a share, never the same row.
async fn concurrent_claims_take_disjoint_rows(backend: &Backend) {
    let store = backend.store.clone();
    let acme = account(&*store, "Acme").await;
    let a = sender("a:1");
    let mut all = BTreeSet::new();
    for n in 0..20 {
        let id = new_monitor(&*store, acme.id, &format!("m{n}")).await;
        let (down, up) = outage(&*store, id, &a, Some(1), BASE + n).await;
        all.extend([down, up]);
    }
    for round in 0..5u64 {
        let epoch = 2 + round;
        let claims: Vec<_> = ["b", "c"]
            .into_iter()
            .map(|prefix| {
                let store = store.clone();
                let owner = sender(&format!("{prefix}:{round}"));
                tokio::spawn(async move {
                    let mut taken = Vec::new();
                    loop {
                        let page = store
                            .claim_outbox(&owner, Some(epoch), ts(BASE + MINUTE), 3)
                            .await
                            .unwrap();
                        let full = page.claimed.len() == 3;
                        taken.extend(ids(&page.claimed));
                        if !full {
                            return taken;
                        }
                    }
                })
            })
            .collect();
        let mut seen = BTreeSet::new();
        for task in claims {
            for id in task.await.unwrap() {
                assert!(seen.insert(id), "round {round}: {id} claimed twice");
            }
        }
        // A row one claimer skips, the other holds and takes: between them
        // they took every row.
        assert_eq!(seen, all, "round {round}");
    }
}

/// A claim does not take a row whose owner is marking it sent: on
/// Postgres it skips the held row without waiting; SQLite waits for the
/// write and then finds it sent.
async fn a_claim_skips_a_row_being_marked_sent(backend: &Backend) {
    let store = backend.store.clone();
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let a = sender("a:1");
    let (down, up) = outage(&*store, id, &a, None, BASE).await;
    let holder = backend
        .hold_row_with(
            "alert_outbox",
            down.get(),
            &format!(
                "UPDATE alert_outbox SET sent_at = {} WHERE id = {} AND owner = 'a:1'",
                BASE + 5,
                down.get()
            ),
        )
        .await;
    let claim = {
        let store = store.clone();
        tokio::spawn(async move {
            store
                .claim_outbox(&sender("b:1"), None, ts(BASE + MINUTE), OUTBOX_CLAIM_PAGE)
                .await
                .unwrap()
        })
    };
    if backend.is_postgres() {
        let claim = tokio::time::timeout(Duration::from_secs(10), claim)
            .await
            .expect("the claim waited for the held row")
            .unwrap();
        assert_eq!(ids(&claim.claimed), [up]);
        holder.release().await;
    } else {
        tokio::time::sleep(Duration::from_millis(300)).await;
        holder.release().await;
        assert_eq!(ids(&claim.await.unwrap().claimed), [up]);
    }
    let found = rows(&*store, id).await;
    assert_eq!(found[0].sent_at, Some(ts(BASE + 5)));
    assert_eq!(found[0].owner, a);
}

/// An attempt's fence that waits behind a claim of its row fails once the
/// claim commits, so the old owner stops.
async fn a_fence_waiting_on_a_claim_sees_the_new_owner(backend: &Backend) {
    let store = backend.store.clone();
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let (down, _) = outage(&*store, id, &sender("a:1"), Some(1), BASE).await;
    let mut holder = backend
        .hold_row_with(
            "alert_outbox",
            down.get(),
            &format!(
                "UPDATE alert_outbox SET owner = 'b:1', owner_epoch = 2, claimed_at = {}, \
                 claims = claims + 1 WHERE id = {}",
                BASE + MINUTE,
                down.get()
            ),
        )
        .await;
    let fence = {
        let store = store.clone();
        tokio::spawn(async move {
            store
                .fence_outbox(down, &sender("a:1"), ts(BASE + MINUTE))
                .await
                .unwrap()
        })
    };
    holder.wait_for_waiter().await;
    holder.release().await;
    assert!(!fence.await.unwrap(), "the old owner passed the fence");
    let found = rows(&*store, id).await;
    assert_eq!(found[0].owner, sender("b:1"));
    assert_eq!(found[0].claims, 2);
    assert_eq!(found[0].claimed_at, ts(BASE + MINUTE));
}

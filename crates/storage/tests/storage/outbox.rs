//! The alert outbox: rows written with incident transitions, claims and
//! their ownership rules, the fence, marking sent, progress from the
//! delivery log, and pruning.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use uptimefish_core::{Failure, Incident, LocationId, MonitorId, MonitorState, Status};
use uptimefish_storage::{
    AccountId, ChannelConfig, ChannelId, ChannelInput, ClaimToken, ConflictKind, DeliveryKey,
    EMAIL_KIND, NewDelivery, NewOutbox, OUTBOX_CLAIM_PAGE, OUTBOX_REPLAY_WINDOW, OutboxEntry,
    OutboxEvent, OutboxId, Page, SenderId, Storage, StorageError, SubscriberId,
};

use crate::harness::{
    BASE, Backend, DAY, HOUR, MINUTE, account, backend_suite, monitor, now, suite, ts,
};

suite!(
    a_row_commits_with_its_incident,
    a_recovery_row_starts_with_its_incident,
    a_recovery_with_nothing_open_writes_no_row,
    a_recovery_after_a_legacy_resolve_writes_no_row,
    an_agent_recovery_with_nothing_open_writes_no_row,
    a_refused_transition_writes_no_row,
    claims_take_only_what_is_due,
    claims_follow_the_epochs,
    claims_come_in_pages_by_id,
    a_down_whose_incident_is_resolved_is_superseded,
    unsent_rows_past_the_window_expire_once,
    an_expired_row_is_never_sent,
    only_the_owner_passes_the_fence_and_marks_sent,
    a_hand_back_stops_the_jobs_of_an_earlier_claim,
    a_claim_whose_outcome_was_lost_is_found_again,
    a_claim_token_is_refused_to_another_claimant,
    progress_comes_from_successful_deliveries,
    deliveries_carry_the_outbox_fields,
    pruning_keeps_the_delivery_log,
    pruning_keeps_a_claim_while_it_holds_rows,
    deleting_a_monitor_deletes_its_rows,
);

backend_suite!(
    a_failed_state_save_writes_no_row,
    one_row_per_incident_and_event,
    concurrent_claims_take_disjoint_rows,
    a_claim_skips_a_row_being_marked_sent,
    a_claim_reports_a_row_it_skipped,
    an_incident_resolved_during_a_claim,
    a_down_taken_before_its_incident_resolves_stays_taken,
    a_fence_waiting_on_a_claim_sees_the_new_owner,
    an_overlapping_retry_of_a_claim_is_replayed,
);

fn sender(id: &str) -> SenderId {
    SenderId::new(id).unwrap()
}

/// The token of the engine of `owner` that raised the rows in these tests.
fn raised(owner: &SenderId) -> ClaimToken {
    ClaimToken::new(format!("raise.{owner}")).unwrap()
}

/// A fresh token for one claim.
fn fresh() -> ClaimToken {
    ClaimToken::random().unwrap()
}

fn draft(owner: &SenderId, epoch: Option<u64>, at: i64) -> NewOutbox {
    NewOutbox {
        monitor_name: "api".into(),
        monitor_target: "https://example.com/health".into(),
        down_since: ts(at),
        created_at: ts(at),
        raised_epoch: epoch,
        owner: owner.clone(),
        claim: raised(owner),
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

/// Opens an incident on `monitor` at `at`, writing its down row, owned by
/// `owner`. Returns the row's id.
async fn opened(
    store: &dyn Storage,
    monitor: MonitorId,
    owner: &SenderId,
    epoch: Option<u64>,
    at: i64,
) -> OutboxId {
    let (_, down) = store
        .open_incident(
            &incident(monitor, at),
            &state(Status::Down, at),
            Some(&draft(owner, epoch, at)),
        )
        .await
        .unwrap();
    down.unwrap()
}

/// Two rows owned by `owner` that a claim takes, by id: the recovery of an
/// outage at `at` whose down was sent, then the down of a new incident at
/// `at + 2`, still open. (A down whose incident is resolved is never
/// taken.) The sent down comes first in [`rows`].
async fn alerts(
    store: &dyn Storage,
    monitor: MonitorId,
    owner: &SenderId,
    epoch: Option<u64>,
    at: i64,
) -> (OutboxId, OutboxId) {
    let (sent, up) = outage(store, monitor, owner, epoch, at).await;
    assert!(
        store
            .outbox_sent(sent, owner, &raised(owner), ts(at))
            .await
            .unwrap()
    );
    (up, opened(store, monitor, owner, epoch, at + 2).await)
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
            claim: raised(&owner),
            claimed_at: ts(BASE + 5),
            claims: 1,
            sent_at: None,
            expired_at: None,
            superseded_at: None,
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

    let found = rows(&*store, id).await;
    assert_eq!(ids(&found), [first.unwrap()]);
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
}

/// Regression: a recovery that finds no incident open writes no row, but
/// still saves the state. The outage's recovery was written by whatever
/// resolved its incident, such as this same call whose commit's reply was
/// lost; a second row, with no incident to tie it to the first, would
/// announce the recovery twice.
async fn a_recovery_with_nothing_open_writes_no_row(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let owner = sender("b:1");
    store
        .open_incident(&incident(id, BASE), &state(Status::Down, BASE), None)
        .await
        .unwrap();
    let recovery = draft(&owner, Some(3), BASE + 10 * MINUTE);
    let resolve = |minutes| {
        let store = store.clone();
        let recovery = recovery.clone();
        async move {
            let at = BASE + minutes * MINUTE;
            store
                .resolve_incident(id, ts(at), &state(Status::Up, at), Some(&recovery))
                .await
                .unwrap()
        }
    };
    let (resolved, first) = resolve(9).await;
    let resolved = resolved.unwrap();
    // The same recovery again, as an engine retries one whose reply it
    // never heard.
    let (none, second) = resolve(11).await;
    assert_eq!((none, second), (None, None));

    let found = rows(&*store, id).await;
    assert_eq!(ids(&found), [first.unwrap()]);
    assert_eq!(found[0].incident, Some(resolved.id));
    // The second call's state was saved all the same.
    assert_eq!(
        store.account_states(acme.id).await.unwrap(),
        [(id, state(Status::Up, BASE + 11 * MINUTE))]
    );
    // And a monitor that never had an incident gets no row either.
    let other = new_monitor(&*store, acme.id, "web").await;
    let (none, row) = store
        .resolve_incident(other, ts(BASE), &state(Status::Up, BASE), Some(&recovery))
        .await
        .unwrap();
    assert_eq!((none, row), (None, None));
    assert!(rows(&*store, other).await.is_empty());
}

/// Regression: an incident that an engine without the outbox resolved has no
/// recovery row, as that engine sends from memory, if it sends at all. An
/// outbox engine that still holds the monitor down must not write one for
/// it: it cannot tell whether that recovery was sent, and writing a row
/// could announce it twice.
async fn a_recovery_after_a_legacy_resolve_writes_no_row(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let owner = sender("b:1");
    store
        .open_incident(&incident(id, BASE), &state(Status::Down, BASE), None)
        .await
        .unwrap();
    let (legacy, row) = store
        .resolve_incident(
            id,
            ts(BASE + 9 * MINUTE),
            &state(Status::Up, BASE + 9 * MINUTE),
            None,
        )
        .await
        .unwrap();
    assert!(legacy.is_some());
    assert_eq!(row, None);

    // The outbox engine's draft dates the outage from its start, so the
    // legacy resolve falls inside it.
    let recovery = NewOutbox {
        down_since: ts(BASE),
        ..draft(&owner, Some(3), BASE + 10 * MINUTE)
    };
    let at = BASE + 11 * MINUTE;
    let (none, row) = store
        .resolve_incident(id, ts(at), &state(Status::Up, at), Some(&recovery))
        .await
        .unwrap();
    assert_eq!((none, row), (None, None));
    assert!(rows(&*store, id).await.is_empty());
}

/// Regression: the same for an agent's monitor. The retry finds the
/// incident resolved, with its row, and writes none of its own.
async fn an_agent_recovery_with_nothing_open_writes_no_row(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let owner = sender("b:1");
    let agent = store.create_agent(acme.id, "NAS", now()).await.unwrap();
    let id = agent_monitor(&*store, acme.id, agent.id).await;
    store
        .open_agent_incident(
            agent.id,
            &incident(id, BASE),
            &state(Status::Down, BASE),
            None,
        )
        .await
        .unwrap();
    let recovery = draft(&owner, Some(3), BASE + 10 * MINUTE);
    let resolve = |minutes| {
        let store = store.clone();
        let recovery = recovery.clone();
        async move {
            let at = BASE + minutes * MINUTE;
            store
                .resolve_agent_incident(
                    agent.id,
                    id,
                    ts(at),
                    &state(Status::Up, at),
                    Some(&recovery),
                )
                .await
                .unwrap()
        }
    };
    let (resolved, first) = resolve(9).await;
    let resolved = resolved.unwrap();
    let (none, second) = resolve(11).await;
    assert_eq!((none, second), (None, None));

    let found = rows(&*store, id).await;
    assert_eq!(ids(&found), [first.unwrap()]);
    assert_eq!(found[0].incident, Some(resolved.id));
    assert_eq!(
        store.account_states(acme.id).await.unwrap(),
        [(id, state(Status::Up, BASE + 11 * MINUTE))]
    );
}

/// A monitor that runs from `agent`.
async fn agent_monitor(store: &dyn Storage, account: AccountId, agent: LocationId) -> MonitorId {
    store
        .create_monitor_at(account, &monitor("printer"), None, Some(agent), now())
        .await
        .unwrap()
        .monitor
        .id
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
             raised_epoch, owner, owner_epoch, claim_token, claimed_at) \
             SELECT account_id, monitor_id, {incident}, event, monitor_name, monitor_target, \
             started_at, resolved_at, cause, created_at, raised_epoch, 'b:1', owner_epoch, \
             'raise.b:1', claimed_at FROM alert_outbox WHERE id = {}",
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
    let (up, down) = alerts(&*store, id, &a, None, BASE).await;
    let at = BASE + 10 * MINUTE;

    // Its own process's rows are left to it: its older engine may still be
    // sending them.
    let claim = store
        .claim_outbox(&a, None, &fresh(), ts(at), OUTBOX_CLAIM_PAGE)
        .await
        .unwrap();
    assert!(claim.claimed.is_empty() && claim.expired.is_empty());
    assert!(!claim.more_pending, "its own rows are not pending for it");

    // Another process takes both, oldest first.
    let token = fresh();
    let claim = store
        .claim_outbox(&b, Some(4), &token, ts(at), OUTBOX_CLAIM_PAGE)
        .await
        .unwrap();
    assert_eq!(ids(&claim.claimed), [up, down]);
    for entry in &claim.claimed {
        assert_eq!(entry.owner, b);
        assert_eq!(entry.owner_epoch, Some(4));
        assert_eq!(entry.claim, token);
        assert_eq!(entry.claimed_at, ts(at));
        assert_eq!(entry.claims, 2);
        assert_eq!(entry.raised_epoch, None, "the raising epoch stays");
    }
    assert!(claim.expired.is_empty());
    assert!(!claim.more_pending);
    assert_eq!(rows(&*store, id).await[1..], claim.claimed);

    // Sent rows are never claimed.
    assert!(store.outbox_sent(up, &b, &token, ts(at + 1)).await.unwrap());
    let claim = store
        .claim_outbox(&a, Some(5), &fresh(), ts(at + 2), OUTBOX_CLAIM_PAGE)
        .await
        .unwrap();
    assert_eq!(ids(&claim.claimed), [down]);
    assert!(!claim.more_pending);
}

async fn claims_follow_the_epochs(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let at = ts(BASE + MINUTE);
    let (up, down) = alerts(&*store, id, &sender("a:1"), Some(5), BASE).await;
    let claim = |owner: &'static str, epoch| {
        let store = store.clone();
        async move {
            ids(&store
                .claim_outbox(&sender(owner), epoch, &fresh(), at, OUTBOX_CLAIM_PAGE)
                .await
                .unwrap()
                .claimed)
        }
    };

    // A lower or equal epoch leaves them.
    assert!(claim("b:1", Some(4)).await.is_empty());
    assert!(claim("b:1", Some(5)).await.is_empty());
    // A higher epoch takes them.
    assert_eq!(claim("b:1", Some(6)).await, [up, down]);
    // An engine without a lease may take a row under any epoch...
    assert_eq!(claim("n:1", None).await, [up, down]);
    // ...and any epoch may take a row its owner holds without one.
    assert_eq!(claim("a:2", Some(1)).await, [up, down]);
    let found = rows(&*store, id).await;
    assert!(
        found[1..]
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
        let (up, down) = alerts(&*store, id, &a, None, BASE + n as i64 * 10).await;
        all.extend([up, down]);
    }
    let b = sender("b:1");
    let at = ts(BASE + MINUTE);
    let mut claimed = Vec::new();
    let mut pending = Vec::new();
    loop {
        let page = store
            .claim_outbox(&b, Some(1), &fresh(), at, 3)
            .await
            .unwrap();
        claimed.extend(ids(&page.claimed));
        pending.push(page.more_pending);
        if !page.more_pending {
            break;
        }
    }
    assert_eq!(claimed, all);
    // Two full pages: the second says nothing is left, so no third call.
    assert_eq!(pending, [true, false]);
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
    assert!(
        store
            .outbox_sent(sent, &a, &raised(&a), ts(BASE + 3))
            .await
            .unwrap()
    );
    let edge = opened(&*store, id, &a, None, BASE + 10).await;
    let now = BASE + 10 + window;

    // The owner's own claim expires nothing: it may still be sending.
    let claim = store
        .claim_outbox(&a, None, &fresh(), ts(now), 10)
        .await
        .unwrap();
    assert!(claim.expired.is_empty());
    assert!(!claim.more_pending);

    // Another process expires the old unsent rows, once, and takes what is
    // exactly at the window's edge.
    let b = sender("b:1");
    let claim = store
        .claim_outbox(&b, None, &fresh(), ts(now), 10)
        .await
        .unwrap();
    assert!(!claim.more_pending);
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
        .claim_outbox(&sender("c:1"), None, &fresh(), ts(now), 10)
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

/// A down whose incident is resolved is never taken over, however its
/// recovery stands: sent, given up after every retry, unsent and held by
/// the claiming process, by another process under a higher epoch, or by
/// the process that left the down, in which case the claim takes the
/// recovery and it is sent. The down is marked superseded and sent
/// instead, its holder stops, and a retry of the claim reports it again.
/// A down whose incident is still open is taken.
async fn a_down_whose_incident_is_resolved_is_superseded(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let a = sender("a:1");
    let b = sender("b:1");
    let c = sender("c:1");
    let open = |monitor, owner: &SenderId, at| {
        let store = store.clone();
        let owner = owner.clone();
        async move {
            let (record, down) = store
                .open_incident(
                    &incident(monitor, at),
                    &state(Status::Down, at),
                    Some(&draft(&owner, Some(1), at)),
                )
                .await
                .unwrap();
            (record.id, down.unwrap())
        }
    };
    let resolve = |monitor, owner: &SenderId, epoch, at| {
        let store = store.clone();
        let owner = owner.clone();
        async move {
            let (_, up) = store
                .resolve_incident(
                    monitor,
                    ts(at),
                    &state(Status::Up, at),
                    Some(&draft(&owner, Some(epoch), at)),
                )
                .await
                .unwrap();
            up.unwrap()
        }
    };
    // a's down, adopted and recovered by b, whose recovery is unsent.
    let one = new_monitor(&*store, acme.id, "one").await;
    let (_, down_one) = open(one, &a, BASE).await;
    let up_one = resolve(one, &b, 3, BASE + MINUTE).await;
    // a's down, recovered by c, which sent it.
    let two = new_monitor(&*store, acme.id, "two").await;
    let (incident_two, down_two) = open(two, &a, BASE).await;
    let up_two = resolve(two, &c, 2, BASE + MINUTE).await;
    assert!(
        store
            .outbox_sent(up_two, &c, &raised(&c), ts(BASE + MINUTE))
            .await
            .unwrap()
    );
    // a's down, recovered by c, whose every attempt failed: c gave up and
    // marked it handled.
    let three = new_monitor(&*store, acme.id, "three").await;
    let (_, down_three) = open(three, &a, BASE).await;
    let up_three = resolve(three, &c, 2, BASE + MINUTE).await;
    let hook = store
        .create_channel(acme.id, &channel("hook"), now())
        .await
        .unwrap();
    store
        .record_delivery(&attempt(acme.id, Some(hook.id), up_three, None, false))
        .await
        .unwrap();
    assert!(
        store
            .outbox_sent(up_three, &c, &raised(&c), ts(BASE + MINUTE))
            .await
            .unwrap()
    );
    // a's down, recovered by c, which still holds it under a higher epoch.
    let four = new_monitor(&*store, acme.id, "four").await;
    let (_, down_four) = open(four, &a, BASE).await;
    let up_four = resolve(four, &c, 9, BASE + MINUTE).await;
    // a's down and recovery, both unsent.
    let five = new_monitor(&*store, acme.id, "five").await;
    let (_, down_five) = open(five, &a, BASE).await;
    let up_five = resolve(five, &a, 2, BASE + MINUTE).await;
    // a's down, still open.
    let six = new_monitor(&*store, acme.id, "six").await;
    let (_, down_six) = open(six, &a, BASE).await;

    let token = fresh();
    let now = ts(BASE + 2 * MINUTE);
    // Superseded downs do not count against the page.
    let claim = store
        .claim_outbox(&b, Some(3), &token, now, 2)
        .await
        .unwrap();
    let superseded: Vec<_> = claim.superseded.iter().map(|s| s.id).collect();
    assert_eq!(
        superseded,
        [down_one, down_two, down_three, down_four, down_five]
    );
    assert_eq!(claim.superseded[1].incident, incident_two);
    assert_eq!(claim.superseded[1].monitor, two);
    assert_eq!(claim.superseded[1].created_at, ts(BASE));
    assert_eq!(
        ids(&claim.claimed),
        [up_five, down_six],
        "the unsent recovery, and the open incident's down"
    );
    assert!(!claim.more_pending);
    for (monitor, down) in [
        (one, down_one),
        (two, down_two),
        (three, down_three),
        (four, down_four),
        (five, down_five),
    ] {
        let row = rows(&*store, monitor).await.remove(0);
        assert_eq!(row.id, down);
        assert_eq!(row.sent_at, Some(now), "handled");
        assert_eq!(row.superseded_at, Some(now));
        assert_eq!(row.expired_at, None);
        assert_eq!((&row.owner, &row.claim), (&a, &token), "not taken over");
        assert!(
            !store
                .fence_outbox(down, &a, &raised(&a), now)
                .await
                .unwrap(),
            "its holder stops"
        );
    }
    // b's own recovery is untouched, for b to send, and c's for c.
    let row = rows(&*store, one).await.remove(1);
    assert_eq!(
        (row.id, row.owner.clone(), row.sent_at),
        (up_one, b.clone(), None)
    );
    let row = rows(&*store, four).await.remove(1);
    assert_eq!(
        (row.id, row.owner.clone(), row.sent_at),
        (up_four, c.clone(), None)
    );
    // The retry reports the same.
    let retry = store
        .claim_outbox(&b, Some(3), &token, now, 2)
        .await
        .unwrap();
    assert_eq!(retry, claim);
    // Nothing superseded was lost: only the rows still held are unsent.
    let pruned = store.prune_outbox(ts(BASE + DAY)).await.unwrap();
    assert_eq!(pruned.unsent, 4, "b's and c's recoveries, and b's two");
}

async fn only_the_owner_passes_the_fence_and_marks_sent(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let a = sender("a:1");
    let b = sender("b:1");
    let (up, down) = alerts(&*store, id, &a, Some(1), BASE).await;
    let ra = raised(&a);

    assert!(
        store
            .fence_outbox(down, &a, &ra, ts(BASE + 5))
            .await
            .unwrap()
    );
    assert_eq!(rows(&*store, id).await[2].claimed_at, ts(BASE + 5));
    assert!(
        !store
            .fence_outbox(down, &b, &ra, ts(BASE + 6))
            .await
            .unwrap()
    );
    assert!(
        !store
            .outbox_sent(down, &b, &ra, ts(BASE + 6))
            .await
            .unwrap()
    );
    // The owner with a token that is not the row's.
    let other = fresh();
    assert!(
        !store
            .fence_outbox(down, &a, &other, ts(BASE + 6))
            .await
            .unwrap()
    );
    assert!(
        !store
            .outbox_sent(down, &a, &other, ts(BASE + 6))
            .await
            .unwrap()
    );

    // Once b claims it, a's next attempt stops at the fence.
    let tb = fresh();
    store
        .claim_outbox(&b, Some(2), &tb, ts(BASE + 7), OUTBOX_CLAIM_PAGE)
        .await
        .unwrap();
    assert!(
        !store
            .fence_outbox(down, &a, &ra, ts(BASE + 8))
            .await
            .unwrap()
    );
    assert!(
        !store
            .outbox_sent(down, &a, &ra, ts(BASE + 8))
            .await
            .unwrap()
    );
    assert!(
        store
            .fence_outbox(down, &b, &tb, ts(BASE + 8))
            .await
            .unwrap()
    );
    assert!(
        store
            .outbox_sent(down, &b, &tb, ts(BASE + 9))
            .await
            .unwrap()
    );
    // Sent once; then the fence fails too.
    assert!(
        !store
            .outbox_sent(down, &b, &tb, ts(BASE + 10))
            .await
            .unwrap()
    );
    assert!(
        !store
            .fence_outbox(down, &b, &tb, ts(BASE + 10))
            .await
            .unwrap()
    );

    let found = rows(&*store, id).await;
    assert_eq!(found[2].sent_at, Some(ts(BASE + 9)));
    assert_eq!(found[1].id, up);
    assert_eq!(found[1].sent_at, None);
    // An unknown row.
    let unknown = OutboxId(down.get() + 1_000);
    assert!(!store.fence_outbox(unknown, &b, &tb, now()).await.unwrap());
    assert!(!store.outbox_sent(unknown, &b, &tb, now()).await.unwrap());
}

/// A raises an alert at epoch 1, B claims it at epoch 2, and the same
/// process A claims it back at epoch 3. A's job from epoch 1 is still
/// retrying: it must stop at the fence and never mark the row sent, though
/// its process owns the row again. Only the epoch-3 claim's jobs pass.
async fn a_hand_back_stops_the_jobs_of_an_earlier_claim(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let a = sender("a:1");
    let b = sender("b:1");
    let (up, down) = alerts(&*store, id, &a, Some(1), BASE).await;
    let ra = raised(&a);
    let tb = fresh();
    let claim = store
        .claim_outbox(&b, Some(2), &tb, ts(BASE + MINUTE), OUTBOX_CLAIM_PAGE)
        .await
        .unwrap();
    assert_eq!(ids(&claim.claimed), [up, down]);
    let ta = fresh();
    let claim = store
        .claim_outbox(&a, Some(3), &ta, ts(BASE + 2 * MINUTE), OUTBOX_CLAIM_PAGE)
        .await
        .unwrap();
    assert_eq!(ids(&claim.claimed), [up, down]);
    assert!(claim.claimed.iter().all(|e| e.owner == a && e.claim == ta));

    let at = ts(BASE + 3 * MINUTE);
    // The epoch-1 job of process a.
    assert!(!store.fence_outbox(down, &a, &ra, at).await.unwrap());
    assert!(!store.outbox_sent(down, &a, &ra, at).await.unwrap());
    // b's jobs, under its own token or a's.
    assert!(!store.fence_outbox(down, &b, &tb, at).await.unwrap());
    assert!(!store.outbox_sent(down, &b, &ta, at).await.unwrap());
    // The row is still unsent, and the epoch-3 claim's jobs finish it.
    let found = rows(&*store, id).await;
    assert_eq!(found[2].sent_at, None);
    assert_eq!(found[2].claimed_at, ts(BASE + 2 * MINUTE));
    assert_eq!(found[2].claims, 3);
    assert!(store.fence_outbox(down, &a, &ta, at).await.unwrap());
    assert!(store.outbox_sent(down, &a, &ta, at).await.unwrap());
    assert_eq!(rows(&*store, id).await[2].sent_at, Some(at));
}

/// B's claim commits, but the connection drops before B hears so. Its
/// retry with the same token gets the same rows and expiries back, and
/// changes nothing; a claim with another token finds the rows taken.
async fn a_claim_whose_outcome_was_lost_is_found_again(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let a = sender("a:1");
    let b = sender("b:1");
    let one = new_monitor(&*store, acme.id, "one").await;
    let two = new_monitor(&*store, acme.id, "two").await;
    // Old enough to expire at `now`.
    let (old_down, old_up) = outage(&*store, one, &a, Some(1), BASE).await;
    let now = BASE + HOUR + MINUTE;
    let (up, down) = alerts(&*store, two, &a, Some(1), now - MINUTE).await;

    let token = fresh();
    let first = store
        .claim_outbox(&b, Some(2), &token, ts(now), OUTBOX_CLAIM_PAGE)
        .await
        .unwrap();
    assert_eq!(ids(&first.claimed), [up, down]);
    let expired = |claim: &uptimefish_storage::OutboxClaim| {
        claim.expired.iter().map(|e| e.id).collect::<Vec<_>>()
    };
    assert_eq!(expired(&first), [old_down, old_up]);
    // The outcome is lost. Later, the retry gets the same page back.
    let retry = store
        .claim_outbox(&b, Some(2), &token, ts(now + 5), OUTBOX_CLAIM_PAGE)
        .await
        .unwrap();
    assert_eq!(retry, first, "the retry changed or missed the claim");
    let found = rows(&*store, two).await;
    assert!(
        found[1..]
            .iter()
            .all(|e| e.claims == 2 && e.claimed_at == ts(now))
    );

    // A new claim of the same process finds nothing, as b owns the rows.
    let again = store
        .claim_outbox(&b, Some(2), &fresh(), ts(now + 6), OUTBOX_CLAIM_PAGE)
        .await
        .unwrap();
    assert!(again.claimed.is_empty() && again.expired.is_empty());
    assert!(!again.more_pending);

    // Once a later claim takes a row over, the retry no longer returns it.
    let c = sender("c:1");
    let taken = store
        .claim_outbox(&c, Some(3), &fresh(), ts(now + 7), 1)
        .await
        .unwrap();
    assert_eq!(ids(&taken.claimed), [up]);
    let retry = store
        .claim_outbox(&b, Some(2), &token, ts(now + 8), OUTBOX_CLAIM_PAGE)
        .await
        .unwrap();
    assert_eq!(ids(&retry.claimed), [down]);
    assert_eq!(expired(&retry), [old_down, old_up]);
    assert!(!retry.more_pending, "c's row is c's, under a higher epoch");
}

/// Whether `result` is the refusal of a claim token used by another
/// claimant.
fn refused(result: Result<uptimefish_storage::OutboxClaim, StorageError>) {
    assert!(
        matches!(
            result,
            Err(StorageError::Conflict(ConflictKind::ClaimToken))
        ),
        "{result:?}"
    );
}

/// A claim's token replays its claim only for the process and epoch that
/// made it. The same process under a new epoch, another process, or a
/// claim given an engine's token is refused, changing nothing: it neither
/// gets that claim's rows and expiries nor makes a claim of its own under
/// the token.
async fn a_claim_token_is_refused_to_another_claimant(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let a = sender("a:1");
    let b = sender("b:1");
    let c = sender("c:1");
    let one = new_monitor(&*store, acme.id, "one").await;
    let two = new_monitor(&*store, acme.id, "two").await;
    let three = new_monitor(&*store, acme.id, "three").await;
    // Old enough to expire at `now`.
    let (old_down, _) = outage(&*store, one, &a, Some(1), BASE).await;
    let now = BASE + HOUR + MINUTE;
    let (up, down) = alerts(&*store, two, &a, Some(1), now - MINUTE).await;

    let token = fresh();
    let first = store
        .claim_outbox(&b, Some(2), &token, ts(now), OUTBOX_CLAIM_PAGE)
        .await
        .unwrap();
    assert_eq!(ids(&first.claimed), [up, down]);
    assert_eq!(first.expired.len(), 2);
    assert_eq!(first.expired[0].id, old_down);
    let before = (rows(&*store, one).await, rows(&*store, two).await);

    // b again after its lease epoch changed, c under b's epoch, c with
    // none: none of them may reuse the token. A row due to a later claim
    // stays due.
    alerts(&*store, three, &a, Some(1), now).await;
    refused(
        store
            .claim_outbox(&b, Some(3), &token, ts(now + 1), OUTBOX_CLAIM_PAGE)
            .await,
    );
    refused(
        store
            .claim_outbox(&b, None, &token, ts(now + 1), OUTBOX_CLAIM_PAGE)
            .await,
    );
    refused(
        store
            .claim_outbox(&c, Some(2), &token, ts(now + 1), OUTBOX_CLAIM_PAGE)
            .await,
    );
    refused(
        store
            .claim_outbox(&c, None, &token, ts(now + 1), OUTBOX_CLAIM_PAGE)
            .await,
    );
    assert_eq!(
        (rows(&*store, one).await, rows(&*store, two).await),
        before,
        "a refused claim changed rows"
    );
    let still = rows(&*store, three).await;
    assert!(still.iter().all(|e| e.owner == a && e.claim == raised(&a)));

    // b's own retry still gets its claim back.
    let retry = store
        .claim_outbox(&b, Some(2), &token, ts(now + 2), OUTBOX_CLAIM_PAGE)
        .await
        .unwrap();
    assert_eq!(retry.claimed, first.claimed);
    assert_eq!(retry.expired, first.expired);

    // A claim that took nothing still owns its token.
    let empty = fresh();
    let nothing = store
        .claim_outbox(&c, Some(9), &empty, ts(now + 3), 0)
        .await
        .unwrap();
    assert!(nothing.claimed.is_empty() && nothing.expired.is_empty());
    refused(
        store
            .claim_outbox(&b, Some(9), &empty, ts(now + 4), OUTBOX_CLAIM_PAGE)
            .await,
    );
    assert!(
        store
            .claim_outbox(&c, Some(9), &empty, ts(now + 4), OUTBOX_CLAIM_PAGE)
            .await
            .unwrap()
            .claimed
            .is_empty(),
        "the retry of a claim that took nothing took something"
    );

    // The engine's token of the rows it raised on three, as a claim token,
    // even by its own process and epoch.
    refused(
        store
            .claim_outbox(&a, Some(1), &raised(&a), ts(now + 5), OUTBOX_CLAIM_PAGE)
            .await,
    );
    assert_eq!(rows(&*store, three).await, still);
}

/// A row reported expired is never also sent: its holder, waiting out a
/// long Retry-After, fails the fence and cannot mark it sent. A row sent
/// before the window ran out is never expired.
async fn an_expired_row_is_never_sent(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let a = sender("a:1");
    let b = sender("b:1");
    let (up, down) = alerts(&*store, id, &a, None, BASE).await;
    let tb = fresh();
    store
        .claim_outbox(&b, None, &tb, ts(BASE + MINUTE), OUTBOX_CLAIM_PAGE)
        .await
        .unwrap();
    assert!(
        store
            .outbox_sent(up, &b, &tb, ts(BASE + 2 * MINUTE))
            .await
            .unwrap()
    );

    let now = BASE + HOUR + MINUTE;
    let claim = store
        .claim_outbox(&sender("c:1"), None, &fresh(), ts(now), OUTBOX_CLAIM_PAGE)
        .await
        .unwrap();
    assert_eq!(
        claim.expired.iter().map(|e| e.id).collect::<Vec<_>>(),
        [down]
    );
    assert!(claim.claimed.is_empty());

    // b's retry wakes up after the expiry.
    assert!(
        !store
            .fence_outbox(down, &b, &tb, ts(now + 1))
            .await
            .unwrap()
    );
    assert!(!store.outbox_sent(down, &b, &tb, ts(now + 1)).await.unwrap());
    let found = rows(&*store, id).await;
    assert_eq!(found[2].expired_at, Some(ts(now)));
    assert_eq!(found[2].sent_at, None);
    assert_eq!(found[1].sent_at, Some(ts(BASE + 2 * MINUTE)));
    assert_eq!(found[1].expired_at, None);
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
    let blocked = store
        .create_channel(acme.id, &channel("blocked"), now())
        .await
        .unwrap();
    for (channel, subscriber) in [(Some(blocked.id), None), (None, Some(SubscriberId(43)))] {
        let mut refusal = attempt(acme.id, channel, down, subscriber, false);
        refusal.channel_kind = EMAIL_KIND.into();
        refusal.error_code = Some("standby_email_limit".into());
        store.record_delivery(&refusal).await.unwrap();
    }
    let progress = store.outbox_progress(down).await.unwrap();
    assert_eq!(progress.channels, [ok.id, blocked.id].into_iter().collect());
    assert_eq!(
        progress.subscribers,
        [SubscriberId(41), SubscriberId(43)].into_iter().collect()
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
    assert!(
        store
            .outbox_sent(old_down, &a, &raised(&a), ts(BASE + 2))
            .await
            .unwrap()
    );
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

/// A claim can take rows created after it, as from a server whose clock
/// runs ahead. Pruning past the claim, but not past its rows, keeps the
/// claim's record, so its retry still gets the rows back rather than being
/// refused; once they are sent, the record goes.
async fn pruning_keeps_a_claim_while_it_holds_rows(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let a = sender("a:1");
    let b = sender("b:1");
    let now = BASE + HOUR;
    // Raised by a clock an hour ahead of b's.
    let (up, down) = alerts(&*store, id, &a, Some(1), now + HOUR).await;
    let token = fresh();
    let first = store
        .claim_outbox(&b, Some(2), &token, ts(now), OUTBOX_CLAIM_PAGE)
        .await
        .unwrap();
    assert_eq!(ids(&first.claimed), [up, down]);

    let pruned = store.prune_outbox(ts(now + 1)).await.unwrap();
    assert_eq!((pruned.deleted, pruned.unsent), (0, 0));
    let retry = store
        .claim_outbox(&b, Some(2), &token, ts(now + 2), OUTBOX_CLAIM_PAGE)
        .await
        .expect("the claim's record was pruned while it held rows");
    assert_eq!(retry, first);

    for row in [up, down] {
        assert!(
            store
                .outbox_sent(row, &b, &token, ts(now + 3))
                .await
                .unwrap()
        );
    }
    store.prune_outbox(ts(now + 1)).await.unwrap();
    // The record is gone: the token no longer belongs to b's claim, so
    // another claimant is not refused it.
    let after = store
        .claim_outbox(&sender("c:1"), None, &token, ts(now + 4), OUTBOX_CLAIM_PAGE)
        .await
        .expect("the claim's record outlived its rows");
    assert!(after.claimed.is_empty() && after.expired.is_empty());
}

async fn deleting_a_monitor_deletes_its_rows(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let kept = new_monitor(&*store, acme.id, "kept").await;
    let a = sender("a:1");
    let (_, down) = alerts(&*store, id, &a, None, BASE).await;
    let (_, other) = alerts(&*store, kept, &a, None, BASE).await;
    store.delete_monitor(acme.id, id).await.unwrap();
    assert!(rows(&*store, id).await.is_empty());
    // Its owner's next attempt stops at the fence.
    assert!(
        !store
            .fence_outbox(down, &a, &raised(&a), now())
            .await
            .unwrap()
    );
    assert!(
        store
            .fence_outbox(other, &a, &raised(&a), now())
            .await
            .unwrap()
    );
    let claim = store
        .claim_outbox(
            &sender("b:1"),
            None,
            &fresh(),
            ts(BASE + MINUTE),
            OUTBOX_CLAIM_PAGE,
        )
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
        let (up, down) = alerts(&*store, id, &a, Some(1), BASE + n * 10).await;
        all.extend([up, down]);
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
                            .claim_outbox(&owner, Some(epoch), &fresh(), ts(BASE + MINUTE), 3)
                            .await
                            .unwrap();
                        taken.extend(ids(&page.claimed));
                        // Rows the other claimer holds count as pending
                        // until it commits; then they are its, under the
                        // same epoch, and no longer pending.
                        if !page.more_pending {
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
/// Postgres it skips the held row without waiting, and reports it pending
/// until it is sent; SQLite waits for the write and then finds it sent.
async fn a_claim_skips_a_row_being_marked_sent(backend: &Backend) {
    let store = backend.store.clone();
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let a = sender("a:1");
    let (up, down) = alerts(&*store, id, &a, None, BASE).await;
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
                .claim_outbox(
                    &sender("b:1"),
                    None,
                    &fresh(),
                    ts(BASE + MINUTE),
                    OUTBOX_CLAIM_PAGE,
                )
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
        assert!(claim.more_pending, "the held row was not reported");
        holder.release().await;
    } else {
        tokio::time::sleep(Duration::from_millis(300)).await;
        holder.release().await;
        let claim = claim.await.unwrap();
        assert_eq!(ids(&claim.claimed), [up]);
        assert!(!claim.more_pending);
    }
    let found = rows(&*store, id).await;
    assert_eq!(found[2].sent_at, Some(ts(BASE + 5)));
    assert_eq!(found[2].owner, a);
    // Once sent, nothing is pending.
    let again = store
        .claim_outbox(
            &sender("b:1"),
            None,
            &fresh(),
            ts(BASE + MINUTE),
            OUTBOX_CLAIM_PAGE,
        )
        .await
        .unwrap();
    assert!(again.claimed.is_empty() && !again.more_pending);
}

/// A row its owner holds for a fence that does not end in sending it: a
/// claim on Postgres skips it, returns a short page, and says the row is
/// still pending, so a later claim takes it. Without that, the row would be
/// stranded until the next engine start. SQLite waits, then takes it.
async fn a_claim_reports_a_row_it_skipped(backend: &Backend) {
    let store = backend.store.clone();
    let acme = account(&*store, "Acme").await;
    let id = new_monitor(&*store, acme.id, "api").await;
    let a = sender("a:1");
    let (up, down) = alerts(&*store, id, &a, Some(1), BASE).await;
    // a's fence, caught before it commits.
    let holder = backend
        .hold_row_with(
            "alert_outbox",
            down.get(),
            &format!(
                "UPDATE alert_outbox SET claimed_at = {} WHERE id = {} AND owner = 'a:1'",
                BASE + 5,
                down.get()
            ),
        )
        .await;
    let b = sender("b:1");
    let claim = {
        let store = store.clone();
        let b = b.clone();
        tokio::spawn(async move {
            store
                .claim_outbox(&b, Some(2), &fresh(), ts(BASE + MINUTE), OUTBOX_CLAIM_PAGE)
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
        assert!(claim.more_pending, "the skipped row was not reported");
        holder.release().await;
        // The caller claims again, and takes it.
        let again = store
            .claim_outbox(
                &b,
                Some(2),
                &fresh(),
                ts(BASE + 2 * MINUTE),
                OUTBOX_CLAIM_PAGE,
            )
            .await
            .unwrap();
        assert_eq!(ids(&again.claimed), [down]);
        assert!(!again.more_pending);
    } else {
        tokio::time::sleep(Duration::from_millis(300)).await;
        holder.release().await;
        let claim = claim.await.unwrap();
        assert_eq!(ids(&claim.claimed), [up, down]);
        assert!(!claim.more_pending);
    }
    let found = rows(&*store, id).await;
    assert!(
        found[1..]
            .iter()
            .all(|e| e.owner == b && e.sent_at.is_none())
    );
}

/// The writes of `monitor`'s recovery from `incident`, a's, as its
/// transaction makes them: the incident resolved, and the recovery's row,
/// unsent.
fn resolution(monitor: MonitorId, incident: u64) -> String {
    let at = BASE + 1;
    format!(
        "UPDATE incidents SET resolved_at = {at} WHERE id = {incident}; \
         INSERT INTO alert_outbox (account_id, monitor_id, incident_id, event, monitor_name, \
         monitor_target, started_at, resolved_at, cause, created_at, raised_epoch, owner, \
         owner_epoch, claim_token, claimed_at) \
         SELECT account_id, id, {incident}, 'recovered', 'api', 'https://example.com/health', \
         {BASE}, {at}, NULL, {at}, 1, 'a:1', 1, 'raise.a:1', {at} \
         FROM monitors WHERE id = {monitor};",
        monitor = monitor.get(),
    )
}

/// An incident resolved while a claim runs, before the claim reads it.
/// The claim reads the incident once, in the statement that picks and
/// locks the rows it takes, so it never takes a down after it has seen its
/// incident resolved: the down is superseded and the recovery, unsent,
/// taken.
async fn an_incident_resolved_during_a_claim(backend: &Backend) {
    let store = backend.store.clone();
    let acme = account(&*store, "Acme").await;
    let a = sender("a:1");
    let id = new_monitor(&*store, acme.id, "api").await;
    let (record, down) = store
        .open_incident(
            &incident(id, BASE),
            &state(Status::Down, BASE),
            Some(&draft(&a, Some(1), BASE)),
        )
        .await
        .unwrap();
    let down = down.unwrap();

    // The resolution holds the incidents table, so the claim, once begun,
    // waits to read it, and reads it resolved.
    let mut holder = backend
        .hold_table("incidents", &resolution(id, record.id.get()))
        .await;
    let claimed = {
        let store = store.clone();
        tokio::spawn(async move {
            store
                .claim_outbox(
                    &sender("b:1"),
                    Some(2),
                    &fresh(),
                    ts(BASE + MINUTE),
                    OUTBOX_CLAIM_PAGE,
                )
                .await
                .unwrap()
        })
    };
    holder.wait_for_waiter().await;
    holder.release().await;
    let claimed = tokio::time::timeout(Duration::from_secs(10), claimed)
        .await
        .expect("the claim never finished")
        .unwrap();
    let found = rows(&*store, id).await;
    let up = found[1].id;
    assert_eq!(found[1].event.name(), "recovered");
    let superseded: Vec<_> = claimed.superseded.iter().map(|s| s.id).collect();
    assert_eq!(superseded, [down], "seen resolved, so not taken");
    assert_eq!(ids(&claimed.claimed), [up], "its recovery is taken");
    assert_eq!(found[0].owner, a);
    assert_eq!(found[0].sent_at, Some(ts(BASE + MINUTE)));
}

/// On Postgres, an incident resolved after a claim's takeover read it open,
/// but before the claim commits: the down stays taken, and is never then
/// superseded. Its recovery, whose id is higher, goes to a later claim, so
/// the down is sent ahead of it.
async fn a_down_taken_before_its_incident_resolves_stays_taken(backend: &Backend) {
    if !backend.is_postgres() {
        return;
    }
    let store = backend.store.clone();
    let acme = account(&*store, "Acme").await;
    let a = sender("a:1");
    let b = sender("b:1");
    let id = new_monitor(&*store, acme.id, "api").await;
    let down = opened(&*store, id, &a, Some(1), BASE).await;

    // The claim stops right after its takeover, on a row the test holds.
    backend
        .execute(
            "CREATE TABLE claim_gate (id BIGINT PRIMARY KEY); \
             INSERT INTO claim_gate VALUES (1); \
             CREATE FUNCTION pause_claim() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN IF EXISTS (SELECT 1 FROM taken WHERE owner = 'b:1') THEN \
             PERFORM 1 FROM claim_gate WHERE id = 1 FOR UPDATE; END IF; RETURN NULL; END $$; \
             CREATE TRIGGER pause_claim AFTER UPDATE ON alert_outbox \
             REFERENCING NEW TABLE AS taken FOR EACH STATEMENT EXECUTE FUNCTION pause_claim();",
        )
        .await
        .unwrap();
    let mut gate = backend.hold_row("claim_gate", 1).await;
    let claim = |token: ClaimToken| {
        let store = store.clone();
        let b = b.clone();
        tokio::spawn(async move {
            store
                .claim_outbox(&b, Some(2), &token, ts(BASE + MINUTE), OUTBOX_CLAIM_PAGE)
                .await
                .unwrap()
        })
    };
    let token = fresh();
    let claimed = claim(token.clone());
    gate.wait_for_waiter().await;
    // The incident is resolved, and commits, while the claim waits.
    let (_, up) = tokio::time::timeout(
        Duration::from_secs(10),
        store.resolve_incident(
            id,
            ts(BASE + 1),
            &state(Status::Up, BASE + 1),
            Some(&draft(&a, Some(1), BASE + 1)),
        ),
    )
    .await
    .expect("the resolution waited for the claim")
    .unwrap();
    let up = up.unwrap();
    gate.release().await;
    let claimed = tokio::time::timeout(Duration::from_secs(10), claimed)
        .await
        .expect("the claim never finished")
        .unwrap();
    assert_eq!(ids(&claimed.claimed), [down], "seen open, so taken");
    assert!(claimed.superseded.is_empty());
    let found = rows(&*store, id).await;
    assert_eq!((found[0].id, &found[0].claim), (down, &token));
    assert_eq!((found[0].sent_at, found[0].superseded_at), (None, None));

    // The recovery comes after its down, to the next claim.
    let later = claim(fresh()).await.unwrap();
    assert_eq!(ids(&later.claimed), [up]);
    assert!(later.superseded.is_empty());
    assert!(down < up);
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
                "UPDATE alert_outbox SET owner = 'b:1', owner_epoch = 2, claim_token = 'c:b', \
                 claimed_at = {}, claims = claims + 1 WHERE id = {}",
                BASE + MINUTE,
                down.get()
            ),
        )
        .await;
    let fence = {
        let store = store.clone();
        tokio::spawn(async move {
            store
                .fence_outbox(
                    down,
                    &sender("a:1"),
                    &raised(&sender("a:1")),
                    ts(BASE + MINUTE),
                )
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

/// A retry of a claim that starts while the first attempt is still
/// committing: it misses the first's record, then meets it at its own
/// insert, which waits for the first to commit. It then gets the first's
/// page back, rows and expiries, and writes nothing. Postgres only: SQLite
/// runs one write transaction at a time, so there a retry starts after the
/// first attempt ends and finds its record.
async fn an_overlapping_retry_of_a_claim_is_replayed(backend: &Backend) {
    if !backend.is_postgres() {
        return;
    }
    let store = backend.store.clone();
    let acme = account(&*store, "Acme").await;
    let a = sender("a:1");
    let b = sender("b:1");
    let one = new_monitor(&*store, acme.id, "one").await;
    let two = new_monitor(&*store, acme.id, "two").await;
    // Old enough to expire at `now`.
    let (old_down, old_up) = outage(&*store, one, &a, Some(1), BASE).await;
    let now = BASE + HOUR + MINUTE;
    let (up, down) = alerts(&*store, two, &a, Some(1), now - MINUTE).await;

    // The first attempt stops just after recording its token, on a row the
    // test holds, before it takes or expires anything.
    backend
        .execute(
            "CREATE TABLE claim_gate (id BIGINT PRIMARY KEY); \
             INSERT INTO claim_gate VALUES (1); \
             CREATE FUNCTION pause_claim() RETURNS trigger LANGUAGE plpgsql AS \
             $$ BEGIN PERFORM 1 FROM claim_gate WHERE id = 1 FOR UPDATE; RETURN NULL; END $$; \
             CREATE TRIGGER pause_claim AFTER INSERT ON alert_outbox_claims \
             FOR EACH ROW EXECUTE FUNCTION pause_claim();",
        )
        .await
        .unwrap();
    let mut gate = backend.hold_row("claim_gate", 1).await;
    let token = fresh();
    let attempt = |at: i64| {
        let store = store.clone();
        let b = b.clone();
        let token = token.clone();
        tokio::spawn(async move {
            store
                .claim_outbox(&b, Some(2), &token, ts(at), OUTBOX_CLAIM_PAGE)
                .await
        })
    };
    let first = attempt(now);
    gate.wait_for_waiter().await;
    // The retry waits at its insert for the first attempt, which waits for
    // the gate.
    let retry = attempt(now + 5);
    gate.wait_for_chain().await;
    gate.release().await;

    let bound = Duration::from_secs(10);
    let first = tokio::time::timeout(bound, first)
        .await
        .expect("the first attempt did not finish")
        .unwrap()
        .unwrap();
    let retry = tokio::time::timeout(bound, retry)
        .await
        .expect("the retry did not finish")
        .unwrap()
        .expect("the overlapping retry was refused");
    assert_eq!(ids(&first.claimed), [up, down]);
    let expired: Vec<_> = first.expired.iter().map(|e| e.id).collect();
    assert_eq!(expired, [old_down, old_up]);
    assert_eq!(retry, first, "the retry changed or missed the claim");
    let found = rows(&*store, two).await;
    assert!(
        found[1..]
            .iter()
            .all(|e| e.owner == b && e.claim == token && e.claims == 2 && e.claimed_at == ts(now)),
        "the retry wrote to the rows"
    );
}
mod reconciliation;

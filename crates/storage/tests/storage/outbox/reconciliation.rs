use super::*;
use uptimefish_spool::{Body, Header, Key, Record, Ref, Standby};

suite!(
    replay_overlap_clamped_resolution,
    replay_overlap_prefers_exact_open_start,
    replay_overlap_reserves_later_exact_match,
    replay_overlap_keeps_newer_down_pending,
    replay_overlap_finds_unused_recovery,
    replay_overlap_searches_past_already_mapped_row,
    replay_unfinished_alert_is_claimable_once_in_the_raising_epoch,
    replay_links_progress_for_overlapping_observations,
    replay_clock_regression_keeps_distinct_outages,
    replay_clock_regression_after_standby_recovery,
    replay_preserves_newer_live_outage,
    replay_deleted_monitor_keeps_delivery_without_links,
    replay_standalone_completion_is_idempotent,
    replay_reset_preserves_standby_status_and_since,
    replay_adopts_overlap_without_extending_resolution,
    replay_commits_history_and_recipient_progress_once,
    replay_skips_changed_state_but_retains_delivery,
    replay_adopts_primary_incident_and_alert,
    replay_ignores_torn_preparations,
    replay_expires_old_alerts,
    replay_handles_legacy_order_and_database_completion,
);
backend_suite!(replay_rolls_back_on_delivery_failure);

fn key(n: u8) -> Key {
    Key::from_bytes([n; 16])
}

async fn journal(store: &dyn Storage) -> (Header, AccountId, MonitorId, Vec<Record>) {
    let account = account(store, "replay").await.id;
    let id = new_monitor(store, account, "api").await;
    let header = Header::new(
        "b",
        Some(8),
        ts(BASE),
        "test",
        store.spool_cluster_id().await.unwrap(),
        Standby {
            replay_lsn: "0/1".into(),
            replay_at: ts(BASE),
        },
    )
    .unwrap();
    let reference = Ref::Journal(key(1));
    let records = [
        Body::Alert {
            key: key(2),
            monitor: id,
            event: "down".into(),
            incident: Some(reference),
            outbox: reference,
            account: account.get(),
            name: "api".into(),
            target: "https://example.com".into(),
            started_at: ts(BASE),
            resolved_at: None,
            cause: Some(Failure::Timeout),
        },
        Body::IncidentOpen {
            key: key(1),
            monitor: id,
            started_at: ts(BASE),
            cause: Failure::Timeout,
            local_id: 42,
            state: state(Status::Down, BASE),
        },
        Body::Delivery {
            key: key(3),
            alert: reference,
            channel: None,
            subscriber: Some(5),
            kind: EMAIL_KIND.into(),
            event: "down".into(),
            ok: true,
            error_code: None,
            epoch: Some(8),
        },
        Body::AlertDone { alert: key(2) },
        Body::Alert {
            key: key(4),
            monitor: id,
            event: "recovered".into(),
            incident: Some(reference),
            outbox: Ref::Journal(key(5)),
            account: account.get(),
            name: "api".into(),
            target: "https://example.com".into(),
            started_at: ts(BASE),
            resolved_at: Some(ts(BASE + 5)),
            cause: None,
        },
        Body::IncidentResolve {
            key: key(5),
            monitor: id,
            target: reference,
            resolved_at: ts(BASE + 5),
            state: state(Status::Up, BASE + 5),
        },
    ]
    .into_iter()
    .enumerate()
    .map(|(n, body)| Record {
        seq: n as u64 + 1,
        at: ts(BASE + n as i64),
        body,
    })
    .collect();
    (header, account, id, records)
}

async fn replay_commits_history_and_recipient_progress_once(store: Arc<dyn Storage>) {
    let (header, account, id, records) = journal(&*store).await;
    let run = || store.replay_transitions(&header, &records, ts(BASE + 10));
    let (first, retry) = tokio::join!(run(), run());
    assert!(first.unwrap().is_empty());
    assert!(retry.unwrap().is_empty());
    let history = store.incidents(account, Page::first(10)).await.unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].incident.resolved_at, Some(ts(BASE + 5)));
    assert_eq!(
        store.states().await.unwrap(),
        [(id, state(Status::Up, BASE + 5))]
    );
    let alerts = store.monitor_outbox(id, Page::first(10)).await.unwrap();
    assert_eq!(alerts.len(), 2);
    assert_eq!(alerts[1].sent_at, Some(ts(BASE + 3)));
    assert_eq!(alerts[0].sent_at, None);
    assert_eq!(alerts[0].expired_at, None);
    assert_eq!(alerts[0].incident, Some(history[0].id));
    let deliveries = store.deliveries(account, Page::first(10)).await.unwrap();
    assert_eq!(deliveries.len(), 1);
    assert_eq!(deliveries[0].outbox, Some(alerts[1].id));
    assert_eq!(deliveries[0].incident, Some(history[0].id));
    assert_eq!(deliveries[0].lease_epoch, Some(8));
    assert!(
        store
            .outbox_progress(alerts[1].id)
            .await
            .unwrap()
            .subscribers
            .contains(&SubscriberId(5))
    );
}

async fn replay_skips_changed_state_but_retains_delivery(store: Arc<dyn Storage>) {
    let (header, account, id, records) = journal(&*store).await;
    let live = state(Status::Up, BASE + 99);
    store.save_state(id, &live).await.unwrap();
    for _ in 0..2 {
        assert_eq!(
            store
                .replay_transitions(&header, &records, ts(BASE + 100))
                .await
                .unwrap(),
            [id]
        );
    }
    assert_eq!(store.states().await.unwrap(), [(id, live)]);
    assert!(
        store
            .incidents(account, Page::first(10))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(rows(&*store, id).await.is_empty());
    let log = store.deliveries(account, Page::first(10)).await.unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].outbox, None);
}

async fn replay_adopts_primary_incident_and_alert(store: Arc<dyn Storage>) {
    let (mut header, account, id, records) = journal(&*store).await;
    let existing = opened(&*store, id, &sender("a"), Some(7), BASE - 1).await;
    header.base_states.insert(id, state(Status::Down, BASE - 1));
    assert!(
        store
            .replay_transitions(&header, &records, ts(BASE + 10))
            .await
            .unwrap()
            .is_empty()
    );
    let history = store.incidents(account, Page::first(10)).await.unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].incident.started_at, ts(BASE - 1));
    assert_eq!(history[0].incident.resolved_at, Some(ts(BASE + 5)));
    let alerts = rows(&*store, id).await;
    assert_eq!(alerts.len(), 2);
    assert!(
        alerts
            .iter()
            .any(|a| a.id == existing && a.sent_at == Some(ts(BASE + 3)))
    );
}

async fn replay_ignores_torn_preparations(store: Arc<dyn Storage>) {
    let (header, _, id, records) = journal(&*store).await;
    let at = ts(BASE + HOUR + 1);
    store
        .replay_transitions(&header, &records[..5], at)
        .await
        .unwrap();
    let alerts = rows(&*store, id).await;
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].sent_at, Some(ts(BASE + 3)));
}

async fn replay_expires_old_alerts(store: Arc<dyn Storage>) {
    let at = ts(BASE + HOUR + 1);
    let (header, _, id, records) = journal(&*store).await;
    store
        .replay_transitions(&header, &records[..2], at)
        .await
        .unwrap();
    assert_eq!(rows(&*store, id).await[0].expired_at, Some(at));
}

async fn replay_handles_legacy_order_and_database_completion(store: Arc<dyn Storage>) {
    let (header, _, id, mut records) = journal(&*store).await;
    records.swap(0, 1);
    records[0].seq = 1;
    records[1].seq = 2;
    if let Body::Alert { outbox, .. } = &mut records[1].body {
        *outbox = Ref::Journal(key(2));
    }
    store
        .replay_transitions(&header, &records[..2], ts(BASE + HOUR))
        .await
        .unwrap();
    let alert = rows(&*store, id).await.remove(0);
    assert_eq!(alert.expired_at, None);
    let mut other = header.clone();
    other.session = uptimefish_spool::SessionId::new("b", Some(9), ts(BASE + 11)).unwrap();
    if let Body::Alert {
        key: alert_key,
        outbox,
        incident,
        ..
    } = &mut records[1].body
    {
        *alert_key = key(10);
        *outbox = Ref::Db(alert.id.get());
        *incident = Some(Ref::Db(alert.incident.unwrap().get()));
    }
    records[2].body = Body::OutboxSent {
        outbox_id: alert.id.get(),
    };
    store
        .replay_transitions(&other, &records[1..3], ts(BASE + 12))
        .await
        .unwrap();
    assert_eq!(rows(&*store, id).await[0].sent_at, Some(records[2].at));
}

async fn replay_rolls_back_on_delivery_failure(backend: &Backend) {
    let store = &backend.store;
    let (header, account, id, records) = journal(&**store).await;
    backend.fail_writes_to("deliveries").await;
    assert!(
        store
            .replay_transitions(&header, &records, now())
            .await
            .is_err()
    );
    assert!(store.states().await.unwrap().is_empty());
    assert!(
        store
            .incidents(account, Page::first(10))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(rows(&**store, id).await.is_empty());
    backend
        .execute(if backend.is_postgres() {
            "DROP TRIGGER fail_write_deliveries ON deliveries"
        } else {
            "DROP TRIGGER fail_INSERT_deliveries; DROP TRIGGER fail_UPDATE_deliveries"
        })
        .await
        .unwrap();
    store
        .replay_transitions(&header, &records, now())
        .await
        .unwrap();
    assert_eq!(
        store
            .deliveries(account, Page::first(10))
            .await
            .unwrap()
            .len(),
        1
    );
}

async fn replay_preserves_newer_live_outage(store: Arc<dyn Storage>) {
    let (header, _, id, records) = journal(&*store).await;
    let existing = opened(&*store, id, &sender("a"), Some(9), BASE + 20).await;
    assert_eq!(
        store
            .replay_transitions(&header, &records, ts(BASE + 25))
            .await
            .unwrap(),
        [id]
    );
    let alerts = rows(&*store, id).await;
    assert_eq!(alerts.len(), 1);
    assert_eq!(alerts[0].id, existing);
    assert_eq!(alerts[0].sent_at, None);
    assert_eq!(
        store.states().await.unwrap(),
        [(id, state(Status::Down, BASE + 20))]
    );
}

async fn replay_deleted_monitor_keeps_delivery_without_links(store: Arc<dyn Storage>) {
    let (header, account, id, records) = journal(&*store).await;
    store.delete_monitor(account, id).await.unwrap();
    assert_eq!(
        store
            .replay_transitions(&header, &records, ts(BASE + 25))
            .await
            .unwrap(),
        [id]
    );
    let log = store.deliveries(account, Page::first(10)).await.unwrap();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0].incident, None);
    assert_eq!(log[0].outbox, None);
    assert!(store.states().await.unwrap().is_empty());
}

async fn replay_standalone_completion_is_idempotent(store: Arc<dyn Storage>) {
    let (header, _, id, _) = journal(&*store).await;
    let existing = opened(&*store, id, &sender("a"), Some(7), BASE).await;
    let records = [Record {
        seq: 1,
        at: ts(BASE + 3),
        body: Body::OutboxSent {
            outbox_id: existing.get(),
        },
    }];
    let mut foreign = header.clone();
    foreign.cluster_id.clear();
    assert!(
        store
            .replay_transitions(&foreign, &records, now())
            .await
            .is_err()
    );
    assert_eq!(rows(&*store, id).await[0].sent_at, None);
    for _ in 0..2 {
        store
            .replay_transitions(&header, &records, now())
            .await
            .unwrap();
    }
    assert_eq!(rows(&*store, id).await[0].sent_at, Some(ts(BASE + 3)));
}

async fn replay_reset_preserves_standby_status_and_since(store: Arc<dyn Storage>) {
    let (mut header, _, id, _) = journal(&*store).await;
    let mut saved = state(Status::Up, BASE);
    saved.consecutive_failures = 1;
    saved.last_failure_at = Some(ts(BASE + 4));
    header.base_states.insert(id, saved);
    store.save_state(id, &saved).await.unwrap();
    let records = [Record {
        seq: 1,
        at: ts(BASE + 5),
        body: Body::Gap {
            reason: format!("dropped failure reset for monitor {}", id.get()),
        },
    }];
    store
        .replay_transitions(&header, &records, now())
        .await
        .unwrap();
    assert_eq!(
        store.states().await.unwrap(),
        [(id, state(Status::Up, BASE))]
    );
    store.save_state(id, &saved).await.unwrap();
    store
        .replay_transitions(&header, &records, now())
        .await
        .unwrap();
    assert_eq!(store.states().await.unwrap(), [(id, saved)]);
}

async fn replay_adopts_overlap_without_extending_resolution(store: Arc<dyn Storage>) {
    let (mut header, account, id, records) = journal(&*store).await;
    outage(&*store, id, &sender("a"), Some(7), BASE + 1).await;
    header.base_states.insert(id, state(Status::Up, BASE + 2));
    store
        .replay_transitions(&header, &records, now())
        .await
        .unwrap();
    let history = store.incidents(account, Page::first(10)).await.unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].incident.resolved_at, Some(ts(BASE + 2)));
    assert_eq!(rows(&*store, id).await.len(), 2);
}

async fn replay_unfinished_alert_is_claimable_once_in_the_raising_epoch(store: Arc<dyn Storage>) {
    let (header, _, id, records) = journal(&*store).await;
    let at = ts(BASE + 10);
    store
        .replay_transitions(&header, &records[..2], at)
        .await
        .unwrap();
    let alert = rows(&*store, id).await.remove(0);
    assert_eq!(alert.raised_epoch, Some(8));
    assert_eq!(alert.owner_epoch, None);
    for (name, epoch, expected) in [
        ("stale", 7, false),
        ("current", 8, true),
        ("other", 8, false),
    ] {
        let page = store
            .claim_outbox(&sender(name), Some(epoch), &fresh(), at, 10)
            .await
            .unwrap();
        assert!(!page.more_pending);
        assert_eq!(
            ids(&page.claimed),
            if expected { vec![alert.id] } else { vec![] }
        );
    }
}

async fn replay_links_progress_for_overlapping_observations(store: Arc<dyn Storage>) {
    let (header, account, id, records) = journal(&*store).await;
    let existing = opened(&*store, id, &sender("a"), Some(7), BASE - MINUTE).await;
    assert_eq!(
        store
            .replay_transitions(&header, &records[..3], ts(BASE + 10))
            .await
            .unwrap(),
        [id]
    );
    let log = store.deliveries(account, Page::first(10)).await.unwrap();
    assert_eq!(log[0].outbox, Some(existing));
    assert!(
        store
            .outbox_progress(existing)
            .await
            .unwrap()
            .subscribers
            .contains(&SubscriberId(5))
    );
    assert_eq!(rows(&*store, id).await[0].sent_at, None);
}

async fn replay_clock_regression_keeps_distinct_outages(store: Arc<dyn Storage>) {
    let (header, account, id, mut records) = journal(&*store).await;
    let second = ts(BASE + 2);
    let reference = Ref::Journal(key(6));
    records.push(Record {
        seq: 7,
        at: second,
        body: Body::Alert {
            key: key(7),
            monitor: id,
            event: "down".into(),
            incident: Some(reference),
            outbox: reference,
            account: account.get(),
            name: "api".into(),
            target: "https://example.com".into(),
            started_at: second,
            resolved_at: None,
            cause: Some(Failure::Timeout),
        },
    });
    records.push(Record {
        seq: 8,
        at: second,
        body: Body::IncidentOpen {
            key: key(6),
            monitor: id,
            local_id: 43,
            started_at: second,
            cause: Failure::Timeout,
            state: state(Status::Down, BASE + 2),
        },
    });
    for _ in 0..2 {
        store
            .replay_transitions(&header, &records, ts(BASE + 10))
            .await
            .unwrap();
    }
    let history = store.incidents(account, Page::first(10)).await.unwrap();
    assert_eq!(history.len(), 2);
    let current = store.open_incident_for(account, id).await.unwrap().unwrap();
    assert_eq!(current.incident.started_at, second);
    let alerts = rows(&*store, id).await;
    assert_eq!(alerts.len(), 3);
    assert_eq!(alerts[2].incident, Some(current.id));
    assert_eq!(alerts[2].sent_at, None);
}

async fn replay_clock_regression_after_standby_recovery(store: Arc<dyn Storage>) {
    let (mut header, account, id, records) = journal(&*store).await;
    let down = state(Status::Down, BASE - 1);
    let (prior, _) = store
        .open_incident(&incident(id, BASE - 1), &down, None)
        .await
        .unwrap();
    header.base_states.insert(id, down);
    let mut next = records[1].clone();
    next.seq = 2;
    let records = [
        Record {
            seq: 1,
            at: ts(BASE + 5),
            body: Body::IncidentResolve {
                key: key(8),
                monitor: id,
                target: Ref::Db(prior.id.get()),
                resolved_at: ts(BASE + 5),
                state: state(Status::Up, BASE + 5),
            },
        },
        next,
    ];
    store
        .replay_transitions(&header, &records, ts(BASE + 10))
        .await
        .unwrap();
    let current = store.open_incident_for(account, id).await.unwrap().unwrap();
    assert_ne!(current.id, prior.id);
    assert_eq!(current.incident.started_at, ts(BASE));
    assert_eq!(
        store
            .incidents(account, Page::first(10))
            .await
            .unwrap()
            .len(),
        2
    );
}

async fn primary_outage(
    store: &dyn Storage,
    id: MonitorId,
    start: i64,
    end: i64,
) -> (OutboxId, OutboxId) {
    let owner = sender("primary");
    let down = opened(store, id, &owner, Some(7), start).await;
    let (_, recovery) = store
        .resolve_incident(
            id,
            ts(end),
            &state(Status::Up, end),
            Some(&draft(&owner, Some(7), end)),
        )
        .await
        .unwrap();
    (down, recovery.unwrap())
}

async fn replay_overlap_keeps_newer_down_pending(store: Arc<dyn Storage>) {
    let (header, account, id, records) = journal(&*store).await;
    let (old, _) = primary_outage(&*store, id, BASE, BASE + 5).await;
    let new = opened(&*store, id, &sender("primary"), Some(9), BASE + 2).await;
    for _ in 0..2 {
        assert_eq!(
            store
                .replay_transitions(&header, &records, ts(BASE + 10))
                .await
                .unwrap(),
            [id]
        );
    }
    let alerts = rows(&*store, id).await;
    assert_eq!(alerts.iter().find(|a| a.id == new).unwrap().sent_at, None);
    assert_eq!(
        alerts.iter().find(|a| a.id == old).unwrap().sent_at,
        Some(ts(BASE + 3))
    );
    let log = store.deliveries(account, Page::first(10)).await.unwrap();
    assert_eq!(log[0].outbox, Some(old));
}

async fn replay_overlap_clamped_resolution(store: Arc<dyn Storage>) {
    let (header, account, id, mut records) = journal(&*store).await;
    let (old, _) = primary_outage(&*store, id, BASE, BASE).await;
    let new = opened(&*store, id, &sender("primary"), Some(9), BASE - 2).await;
    if let Body::Alert { resolved_at, .. } = &mut records[4].body {
        *resolved_at = Some(ts(BASE));
    }
    if let Body::IncidentResolve {
        resolved_at,
        state: saved,
        ..
    } = &mut records[5].body
    {
        *resolved_at = ts(BASE);
        *saved = state(Status::Up, BASE);
    }
    check_completion(&*store, &header, &records, account, id, old, new).await;
}

async fn replay_overlap_prefers_exact_open_start(store: Arc<dyn Storage>) {
    let (header, account, id, records) = journal(&*store).await;
    let (old, _) = primary_outage(&*store, id, BASE - 5, BASE + 1).await;
    let new = opened(&*store, id, &sender("primary"), Some(9), BASE).await;
    check_completion(&*store, &header, &records, account, id, new, old).await;
}

async fn check_completion(
    store: &dyn Storage,
    header: &Header,
    records: &[Record],
    account: AccountId,
    id: MonitorId,
    sent: OutboxId,
    pending: OutboxId,
) {
    assert_eq!(
        store
            .replay_transitions(header, records, ts(BASE + 10))
            .await
            .unwrap(),
        [id]
    );
    let alerts = rows(store, id).await;
    assert_eq!(
        alerts.iter().find(|a| a.id == pending).unwrap().sent_at,
        None
    );
    assert_eq!(
        alerts.iter().find(|a| a.id == sent).unwrap().sent_at,
        Some(ts(BASE + 3))
    );
    let log = store.deliveries(account, Page::first(10)).await.unwrap();
    assert_eq!(log[0].outbox, Some(sent));
}

async fn replay_overlap_reserves_later_exact_match(store: Arc<dyn Storage>) {
    check_second_recovery(
        store,
        BASE + 2,
        BASE + 6,
        (BASE - 5, BASE + 1),
        (BASE + 2, BASE + 6),
    )
    .await;
}

async fn replay_overlap_finds_unused_recovery(store: Arc<dyn Storage>) {
    check_second_recovery(
        store,
        BASE - 5,
        BASE + 2,
        (BASE, BASE + 5),
        (BASE - 5, BASE - 1),
    )
    .await;
}

async fn replay_overlap_searches_past_already_mapped_row(store: Arc<dyn Storage>) {
    // Both observations differ from the second database interval.
    // The higher-ranked first incident is already in use.
    check_second_recovery(
        store,
        BASE - 4,
        BASE + 2,
        (BASE, BASE + 5),
        (BASE - 5, BASE - 1),
    )
    .await;
}

async fn check_second_recovery(
    store: Arc<dyn Storage>,
    start: i64,
    end: i64,
    a: (i64, i64),
    b: (i64, i64),
) {
    let (header, account, id, mut records) = journal(&*store).await;
    let (first, _) = primary_outage(&*store, id, a.0, a.1).await;
    let (_, second) = primary_outage(&*store, id, b.0, b.1).await;
    let target = Ref::Journal(key(6));
    let alert = Ref::Journal(key(8));
    for body in [
        Body::IncidentOpen {
            key: key(6),
            monitor: id,
            started_at: ts(start),
            cause: Failure::Timeout,
            local_id: 43,
            state: state(Status::Down, start),
        },
        Body::Alert {
            key: key(7),
            monitor: id,
            event: "recovered".into(),
            incident: Some(target),
            outbox: alert,
            account: account.get(),
            name: "api".into(),
            target: "https://example.com".into(),
            started_at: ts(start),
            resolved_at: Some(ts(end)),
            cause: None,
        },
        Body::IncidentResolve {
            key: key(8),
            monitor: id,
            target,
            resolved_at: ts(end),
            state: state(Status::Up, end),
        },
        Body::Delivery {
            key: key(9),
            alert,
            channel: None,
            subscriber: Some(6),
            kind: EMAIL_KIND.into(),
            event: "recovered".into(),
            ok: true,
            error_code: None,
            epoch: Some(8),
        },
    ] {
        records.push(Record {
            seq: records.len() as u64 + 1,
            at: ts(end),
            body,
        });
    }
    assert_eq!(
        store
            .replay_transitions(&header, &records, ts(BASE + 10))
            .await
            .unwrap(),
        [id]
    );
    let log = store.deliveries(account, Page::first(10)).await.unwrap();
    assert_eq!(log.len(), 2);
    assert!(log.iter().any(|d| d.outbox == Some(first)));
    assert!(log.iter().any(|d| d.outbox == Some(second)));
    assert!(
        store
            .outbox_progress(second)
            .await
            .unwrap()
            .subscribers
            .contains(&SubscriberId(6))
    );
}

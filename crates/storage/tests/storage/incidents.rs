//! Incidents, the one-open-incident rule, and notes.

use std::sync::Arc;

use uptimefish_core::{Failure, Incident, MonitorId, MonitorState, Status};
use uptimefish_storage::{ConflictKind, Page, Storage, StorageError};

use crate::harness::{account, monitor, now, suite, ts};

suite!(
    one_open_incident_per_monitor,
    racing_opens_leave_one_incident,
    incidents_are_listed_newest_first,
    notes,
    recent_incidents_come_with_their_notes,
);

fn incident(monitor: MonitorId, at: i64) -> Incident {
    Incident {
        monitor,
        started_at: ts(at),
        resolved_at: None,
        cause: Failure::Timeout,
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

async fn one_open_incident_per_monitor(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let a = store
        .create_monitor(acme.id, &monitor("a"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    let b = store
        .create_monitor(acme.id, &monitor("b"), None, now())
        .await
        .unwrap()
        .monitor
        .id;

    let opened = store
        .open_incident(&incident(a, 1_000), &state(Status::Down, 1_000), None)
        .await
        .unwrap()
        .0;
    assert_eq!(opened.account, acme.id);
    assert_eq!(opened.incident, incident(a, 1_000));
    assert_eq!(
        store.states().await.unwrap(),
        [(a, state(Status::Down, 1_000))]
    );

    // A second open incident is refused, and its state is not saved.
    assert!(matches!(
        store
            .open_incident(&incident(a, 2_000), &state(Status::Down, 2_000), None)
            .await,
        Err(StorageError::Conflict(ConflictKind::OpenIncident))
    ));
    assert_eq!(
        store.states().await.unwrap(),
        [(a, state(Status::Down, 1_000))]
    );
    // Another monitor may have its own.
    store
        .open_incident(&incident(b, 2_000), &state(Status::Down, 2_000), None)
        .await
        .unwrap();
    assert!(matches!(
        store
            .open_incident(&incident(MonitorId(999_999), 1), &MonitorState::new(), None)
            .await,
        Err(StorageError::NotFound)
    ));

    assert_eq!(
        store.open_incident_for(acme.id, a).await.unwrap(),
        Some(opened)
    );
    let resolved = store
        .resolve_incident(a, ts(5_000), &state(Status::Up, 5_000), None)
        .await
        .unwrap()
        .0
        .unwrap();
    assert_eq!(resolved.id, opened.id);
    assert_eq!(resolved.incident.resolved_at, Some(ts(5_000)));
    assert_eq!(store.open_incident_for(acme.id, a).await.unwrap(), None);

    // Nothing open: the state is still saved.
    assert_eq!(
        store
            .resolve_incident(a, ts(6_000), &state(Status::Up, 6_000), None)
            .await
            .unwrap()
            .0,
        None
    );
    assert_eq!(
        store.account_states(acme.id).await.unwrap()[0],
        (a, state(Status::Up, 6_000))
    );

    // After resolving, a new outage opens a new incident.
    let (again, _) = store
        .open_incident(&incident(a, 7_000), &state(Status::Down, 7_000), None)
        .await
        .unwrap();
    assert_ne!(again.id, opened.id);
    // Clock skew: a resolution before the start is moved up to the start.
    let skewed = store
        .resolve_incident(a, ts(6_500), &state(Status::Up, 6_500), None)
        .await
        .unwrap()
        .0
        .unwrap();
    assert_eq!(skewed.incident.resolved_at, Some(ts(7_000)));
}

async fn racing_opens_leave_one_incident(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let id = store
        .create_monitor(acme.id, &monitor("a"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    let tasks: Vec<_> = (0..8)
        .map(|n| {
            let store = store.clone();
            tokio::spawn(async move {
                store
                    .open_incident(
                        &incident(id, 1_000 + n),
                        &state(Status::Down, 1_000 + n),
                        None,
                    )
                    .await
            })
        })
        .collect();
    let mut opened = 0;
    for task in tasks {
        match task.await.unwrap() {
            Ok(_) => opened += 1,
            Err(StorageError::Conflict(ConflictKind::OpenIncident)) => {}
            Err(other) => panic!("unexpected error: {other}"),
        }
    }
    assert_eq!(opened, 1);
    assert_eq!(
        store
            .monitor_incidents(acme.id, id, Page::first(10))
            .await
            .unwrap()
            .len(),
        1
    );
}

async fn incidents_are_listed_newest_first(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let a = store
        .create_monitor(acme.id, &monitor("a"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    let b = store
        .create_monitor(acme.id, &monitor("b"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    let mut ids = Vec::new();
    for (monitor, start) in [(a, 1_000), (b, 2_000), (a, 3_000)] {
        let record = store
            .open_incident(&incident(monitor, start), &MonitorState::new(), None)
            .await
            .unwrap()
            .0;
        store
            .resolve_incident(monitor, ts(start + 500), &MonitorState::new(), None)
            .await
            .unwrap();
        ids.push(record.id);
    }
    let all = store.incidents(acme.id, Page::first(10)).await.unwrap();
    assert_eq!(
        all.iter().map(|r| r.id).collect::<Vec<_>>(),
        [ids[2], ids[1], ids[0]]
    );
    let page = store.incidents(acme.id, Page::new(1, 1)).await.unwrap();
    assert_eq!(page[0].id, ids[1]);
    let for_a = store
        .monitor_incidents(acme.id, a, Page::first(10))
        .await
        .unwrap();
    assert_eq!(
        for_a.iter().map(|r| r.id).collect::<Vec<_>>(),
        [ids[2], ids[0]]
    );
    let one = store.incident(acme.id, ids[1]).await.unwrap();
    assert_eq!(one.incident.monitor, b);
    assert_eq!(one.incident.resolved_at, Some(ts(2_500)));
}

async fn notes(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await;
    let a = store
        .create_monitor(acme.id, &monitor("a"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    let record = store
        .open_incident(&incident(a, 1_000), &MonitorState::new(), None)
        .await
        .unwrap()
        .0;
    let second = store
        .add_incident_note(acme.id, record.id, ts(3_000), "Fixed, monitoring.")
        .await
        .unwrap();
    let first = store
        .add_incident_note(acme.id, record.id, ts(2_000), "Investigating.")
        .await
        .unwrap();
    assert_eq!(first.incident, record.id);
    assert_eq!(
        store.incident_notes(acme.id, record.id).await.unwrap(),
        [first.clone(), second.clone()]
    );
    assert!(matches!(
        store
            .add_incident_note(acme.id, record.id, now(), "  ")
            .await,
        Err(StorageError::Invalid(_))
    ));
    store.delete_incident_note(acme.id, first.id).await.unwrap();
    assert!(matches!(
        store.delete_incident_note(acme.id, first.id).await,
        Err(StorageError::NotFound)
    ));
    assert_eq!(
        store.incident_notes(acme.id, record.id).await.unwrap(),
        [second]
    );
}

/// What a status page shows: open ones first, however old, then the newest.
async fn recent_incidents_come_with_their_notes(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let other = account(&*store, "Other").await.id;
    let mut ids = Vec::new();
    for (account, name) in [(acme, "a"), (acme, "b"), (acme, "c"), (other, "d")] {
        let monitor = monitor(name);
        let created = store.create_monitor(account, &monitor, None, now()).await;
        ids.push(created.unwrap().monitor.id);
    }
    let [a, b, c, theirs] = ids[..] else {
        unreachable!()
    };
    let open = async |monitor, at| {
        let opened = store
            .open_incident(&incident(monitor, at), &state(Status::Down, at), None)
            .await;
        opened.unwrap().0.id
    };
    let past = async |monitor, at| {
        let id = open(monitor, at).await;
        store
            .resolve_incident(monitor, ts(at + 10), &state(Status::Up, at + 10), None)
            .await
            .unwrap();
        id
    };
    past(a, 1_000).await;
    let a_new = past(a, 6_000).await;
    let b_edge = past(b, 5_000).await;
    let b_new = past(b, 7_000).await;
    let c_open = open(c, 2_000).await;
    past(theirs, 8_000).await;
    for (incident, at, body) in [
        (c_open, 2_200, "second"),
        (c_open, 2_100, "first"),
        (b_new, 7_100, "fixed"),
    ] {
        store
            .add_incident_note(acme, incident, ts(at), body)
            .await
            .unwrap();
    }

    let recent = async |monitors: &[MonitorId], limit| {
        let recent = store.recent_incidents(acme, monitors, ts(5_000), limit);
        recent
            .await
            .unwrap()
            .into_iter()
            .map(|(record, notes)| {
                let notes: Vec<String> = notes.into_iter().map(|note| note.body).collect();
                (record.id, notes.join(", "))
            })
            .collect::<Vec<_>>()
    };
    let shown = [
        (c_open, "first, second".to_owned()),
        (b_new, "fixed".to_owned()),
        (a_new, String::new()),
        (b_edge, String::new()),
    ];
    assert_eq!(recent(&[a, b, c, theirs], 20).await, shown);
    assert_eq!(recent(&[a, b, c], 2).await, shown[..2]);
    assert_eq!(recent(&[a], 20).await, shown[2..3]);
    assert!(recent(&[], 20).await.is_empty());
}

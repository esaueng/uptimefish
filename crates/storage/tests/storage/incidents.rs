//! Incidents, the one-open-incident rule, and notes.

use std::sync::Arc;

use uptimefish_core::{Failure, Incident, MonitorId, MonitorState, Status};
use uptimefish_storage::{
    AccountId, ConflictKind, IncidentCounts, IncidentFilter, IncidentId, Page, Storage,
    StorageError,
};

use crate::harness::{account, monitor, now, suite, ts};

suite!(
    one_open_incident_per_monitor,
    racing_opens_leave_one_incident,
    incidents_are_listed_newest_first,
    notes,
    recent_incidents_come_with_their_notes,
    filters_select_incidents_and_count_them,
    text_matches_names_and_shown_causes_literally,
    filtered_incidents_page_in_the_same_order,
    filters_stay_in_the_account,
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

/// Creates a monitor and gives it incidents of `cause`, each from its start
/// to its end, or still open.
async fn with_incidents(
    store: &dyn Storage,
    account: AccountId,
    name: &str,
    cause: Failure,
    spans: &[(i64, Option<i64>)],
) -> (MonitorId, Vec<IncidentId>) {
    let created = store
        .create_monitor(account, &monitor(name), None, now())
        .await;
    let id = created.unwrap().monitor.id;
    let mut ids = Vec::new();
    for &(start, end) in spans {
        let opened = Incident {
            cause,
            ..incident(id, start)
        };
        let opened = store
            .open_incident(&opened, &MonitorState::new(), None)
            .await;
        ids.push(opened.unwrap().0.id);
        if let Some(end) = end {
            store
                .resolve_incident(id, ts(end), &MonitorState::new(), None)
                .await
                .unwrap();
        }
    }
    (id, ids)
}

async fn select(
    store: &dyn Storage,
    account: AccountId,
    filter: &IncidentFilter,
) -> Vec<IncidentId> {
    let found = store
        .filtered_incidents(account, filter, Page::first(u32::MAX))
        .await
        .unwrap();
    assert!(found.iter().all(|record| record.account == account));
    found.into_iter().map(|record| record.id).collect()
}

fn text(text: &str) -> IncidentFilter {
    IncidentFilter {
        text: Some(text.into()),
        ..IncidentFilter::default()
    }
}

async fn filters_select_incidents_and_count_them(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let (a, a_ids) = with_incidents(
        &*store,
        acme,
        "a",
        Failure::Timeout,
        &[
            (1_000, Some(2_000)),
            (3_000, Some(6_000)),
            (7_000, Some(8_000)),
        ],
    )
    .await;
    let (b, b_ids) = with_incidents(&*store, acme, "b", Failure::Dns, &[(500, None)]).await;
    let ([early, across, late], [ongoing]) =
        (a_ids[..].try_into().unwrap(), b_ids[..].try_into().unwrap());

    let all = IncidentFilter::default();
    assert_eq!(
        select(&*store, acme, &all).await,
        [late, across, early, ongoing]
    );
    let unresolved = IncidentFilter {
        open: Some(true),
        ..all.clone()
    };
    assert_eq!(select(&*store, acme, &unresolved).await, [ongoing]);
    let resolved = IncidentFilter {
        open: Some(false),
        ..all.clone()
    };
    assert_eq!(
        select(&*store, acme, &resolved).await,
        [late, across, early]
    );
    let of_a = IncidentFilter {
        monitor: Some(a),
        ..all.clone()
    };
    assert_eq!(select(&*store, acme, &of_a).await, [late, across, early]);
    let nobody = IncidentFilter {
        monitor: Some(MonitorId(u64::MAX)),
        ..all.clone()
    };
    assert_eq!(select(&*store, acme, &nobody).await, []);

    // An incident that began before the period counts if it ran into it, to
    // the millisecond, and an unresolved one always does.
    let since = |at| IncidentFilter {
        since: Some(ts(at)),
        ..IncidentFilter::default()
    };
    for (at, expected) in [
        (2_000, vec![late, across, early, ongoing]),
        (2_001, vec![late, across, ongoing]),
        (6_000, vec![late, across, ongoing]),
        (6_001, vec![late, ongoing]),
        (8_001, vec![ongoing]),
        (i64::MAX, vec![ongoing]),
        (i64::MIN, vec![late, across, early, ongoing]),
    ] {
        assert_eq!(select(&*store, acme, &since(at)).await, expected, "{at}");
    }

    // Every field narrows the list.
    let combined = IncidentFilter {
        open: Some(false),
        monitor: Some(a),
        since: Some(ts(5_000)),
        text: Some("timed".into()),
        monitors: vec![b, a],
    };
    assert_eq!(select(&*store, acme, &combined).await, [late, across]);
    let others = IncidentFilter {
        monitor: None,
        monitors: vec![b],
        ..combined.clone()
    };
    assert_ne!(select(&*store, acme, &others).await, [late, across]);
    let conflicting = IncidentFilter {
        monitor: Some(b),
        ..combined.clone()
    };
    assert_eq!(select(&*store, acme, &conflicting).await, []);

    // Counts ignore `open` and nothing else.
    let counts = async |filter: IncidentFilter| store.incident_counts(acme, &filter).await.unwrap();
    let everything = IncidentCounts {
        open: 1,
        resolved: 3,
    };
    assert_eq!(counts(all).await, everything);
    assert_eq!(counts(unresolved).await, everything);
    assert_eq!(counts(resolved).await, everything);
    assert_eq!(
        counts(since(6_001)).await,
        IncidentCounts {
            open: 1,
            resolved: 1
        }
    );
    assert_eq!(
        counts(combined).await,
        IncidentCounts {
            open: 0,
            resolved: 2
        }
    );
    assert_eq!(counts(conflicting).await, IncidentCounts::default());
    assert_eq!(
        counts(text("dns")).await,
        IncidentCounts {
            open: 1,
            resolved: 0
        }
    );
}

async fn text_matches_names_and_shown_causes_literally(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let mut ids = Vec::new();
    for (at, (name, cause)) in [
        ("100% API", Failure::Timeout),
        ("db_main", Failure::DnsMismatch),
        (r"C:\share", Failure::Status { code: 503 }),
        ("Österreich", Failure::Status { code: 500 }),
        ("dbXmain", Failure::TlsExpiringSoon),
    ]
    .into_iter()
    .enumerate()
    {
        let span = [(at as i64, None)];
        let (_, opened) = with_incidents(&*store, acme, name, cause, &span).await;
        ids.push(opened[0]);
    }
    let [percent, underscore, backslash, umlaut, plain] = ids[..].try_into().unwrap();
    for (query, expected) in [
        // Names, whatever the case and the space around the text.
        ("api", vec![percent]),
        ("  Api ", vec![percent]),
        ("MAIN", vec![plain, underscore]),
        // A name matches itself, also where LOWER leaves a letter alone.
        ("Österreich", vec![umlaut]),
        ("ÖSTERREICH", vec![umlaut]),
        // LIKE's wildcards and its escape stand for themselves.
        ("%", vec![percent]),
        ("0% a", vec![percent]),
        ("_", vec![underscore]),
        ("db_main", vec![underscore]),
        ("\\", vec![backslash]),
        (r"c:\s", vec![backslash]),
        ("a%i", vec![]),
        // Causes, as people see them.
        ("timed OUT", vec![percent]),
        ("DNS answer", vec![underscore]),
        ("tls certificate", vec![plain]),
        ("http", vec![umlaut, backslash]),
        ("HTTP 503", vec![backslash]),
        ("p 50", vec![umlaut, backslash]),
        ("HTTP_503", vec![]),
        ("50%", vec![]),
        // Not the words they are stored with.
        ("dns_mismatch", vec![]),
        ("status", vec![]),
        ("kind", vec![]),
        ("'", vec![]),
        // Blank text is no filter.
        ("", vec![plain, umlaut, backslash, underscore, percent]),
        ("  ", vec![plain, umlaut, backslash, underscore, percent]),
    ] {
        assert_eq!(
            select(&*store, acme, &text(query)).await,
            expected,
            "{query:?}"
        );
        let counts = store.incident_counts(acme, &text(query)).await.unwrap();
        assert_eq!(counts.open, expected.len() as u64, "{query:?}");
    }

    assert_eq!(select(&*store, acme, &text(&"é".repeat(100))).await, []);
    for refused in ["é".repeat(101), "a\0b".to_owned()] {
        let refused = text(&refused);
        assert!(matches!(
            store
                .filtered_incidents(acme, &refused, Page::first(1))
                .await,
            Err(StorageError::Invalid(_))
        ));
        assert!(matches!(
            store.incident_counts(acme, &refused).await,
            Err(StorageError::Invalid(_))
        ));
    }

    // Every cause can be found by the words shown for it.
    for cause in Failure::FIXED {
        let (monitor, opened) = with_incidents(&*store, acme, "x", cause, &[(9_000, None)]).await;
        let filter = IncidentFilter {
            monitor: Some(monitor),
            ..text(&cause.to_string())
        };
        assert_eq!(select(&*store, acme, &filter).await, opened, "{cause}");
    }
}

async fn filtered_incidents_page_in_the_same_order(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    // Three monitors whose incidents start together, so ids break the ties.
    for name in ["a", "b", "c"] {
        let spans: Vec<_> = (0..4).map(|i| (i * 100, Some(i * 100 + 50))).collect();
        with_incidents(&*store, acme, name, Failure::Timeout, &spans).await;
    }
    let everything = store.incidents(acme, Page::first(100)).await.unwrap();
    assert_eq!(everything.len(), 12);
    let resolved = IncidentFilter {
        open: Some(false),
        text: Some("timed out".into()),
        ..IncidentFilter::default()
    };
    for filter in [IncidentFilter::default(), resolved] {
        let mut paged = Vec::new();
        for offset in (0..15).step_by(5) {
            let page = Page::new(5, offset);
            let page = store.filtered_incidents(acme, &filter, page).await.unwrap();
            paged.extend(page);
        }
        assert_eq!(paged, everything);
    }
    assert!(everything.is_sorted_by_key(|r| { std::cmp::Reverse((r.incident.started_at, r.id)) }));
}

async fn filters_stay_in_the_account(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let other = account(&*store, "Other").await.id;
    let spans = [(1_000, Some(2_000)), (3_000, None)];
    let (ours, our_ids) = with_incidents(&*store, acme, "api", Failure::Timeout, &spans).await;
    let (theirs, _) = with_incidents(&*store, other, "api", Failure::Timeout, &spans).await;
    let of_theirs = IncidentFilter {
        monitor: Some(theirs),
        ..IncidentFilter::default()
    };
    assert_eq!(select(&*store, acme, &of_theirs).await, []);
    assert_eq!(
        store.incident_counts(acme, &of_theirs).await.unwrap(),
        IncidentCounts::default()
    );
    // A condition with alternatives must not let another account's through.
    for filter in [
        text("api"),
        text("timed out"),
        IncidentFilter {
            since: Some(ts(0)),
            ..text("api")
        },
    ] {
        let selected = select(&*store, acme, &filter).await;
        assert_eq!(selected, [our_ids[1], our_ids[0]]);
        assert_eq!(
            store.incident_counts(acme, &filter).await.unwrap(),
            IncidentCounts {
                open: 1,
                resolved: 1
            }
        );
    }
    let down = IncidentFilter {
        open: Some(true),
        ..IncidentFilter::default()
    };
    let down = store.filtered_incidents(acme, &down, Page::first(u32::MAX));
    let down = down.await.unwrap();
    assert_eq!(down.len(), 1);
    assert_eq!(down[0].incident, incident(ours, 3_000));
}

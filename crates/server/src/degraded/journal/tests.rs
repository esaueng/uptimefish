use super::*;
use uptimefish_core::{Failure, Status};
use uptimefish_spool::{Header, Limits, Spool, Standby, SystemDisk};
use uptimefish_storage::{ClaimToken, SenderId};

fn at(ms: i64) -> Timestamp {
    Timestamp::from_unix_millis(ms)
}

fn session() -> (tempfile::TempDir, Spool, Header, Writer) {
    let tmp = tempfile::tempdir().unwrap();
    let spool = Spool::open(tmp.path().join("spool")).unwrap();
    let header = Header::new(
        "b",
        Some(7),
        at(0),
        "test",
        "abcd",
        Standby {
            replay_lsn: "0/100".into(),
            replay_at: at(0),
        },
    )
    .unwrap();
    let writer = spool
        .create(&header, Limits::default(), SystemDisk)
        .unwrap();
    (tmp, spool, header, writer)
}

fn outage(id: u64) -> Incident {
    Incident {
        monitor: MonitorId(id),
        started_at: at(1),
        resolved_at: None,
        cause: Failure::Timeout,
    }
}

fn row(ms: i64) -> NewOutbox {
    NewOutbox {
        monitor_name: "site".into(),
        monitor_target: "example.com".into(),
        down_since: at(1),
        created_at: at(ms),
        raised_epoch: Some(7),
        owner: SenderId::new("b").unwrap(),
        claim: ClaimToken::new("one").unwrap(),
    }
}

fn down(id: u64) -> Transition {
    let state = MonitorState {
        status: Status::Down,
        outage_since: Some(at(1)),
        since: Some(at(1)),
        consecutive_failures: 1,
        last_failure_at: Some(at(1)),
    };
    Transition::open(
        outage(id),
        (1 << 62) | id,
        state,
        AccountId(3),
        Some(&row(10)),
    )
    .unwrap()
}

fn alert_key(change: &Transition) -> Key {
    let Some((_, Body::Alert { key, .. })) = change.prepared else {
        panic!()
    };
    key
}

#[tokio::test]
async fn torn_commit_never_dispatches_even_after_reopen() {
    let (_tmp, spool, header, writer) = session();
    let first = down(1);
    first.append(&writer, at(12)).await.unwrap();
    let path = writer.dir().join("transitions.jsonl");
    writer.close().await.unwrap();
    let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_len(file.metadata().unwrap().len() - 5).unwrap();
    drop(file);
    let snapshot = Recovery::read(&spool.read(&header.session).unwrap(), at(13)).unwrap();
    assert!(snapshot.pending.is_empty() && snapshot.open.is_empty() && snapshot.states.is_empty());
    let writer = spool
        .reopen(&header.session, Limits::default(), SystemDisk)
        .unwrap();
    let retry = down(1);
    retry.append(&writer, at(14)).await.unwrap();
    writer.seal().await.unwrap();
    let snapshot = Recovery::read(&spool.read(&header.session).unwrap(), at(15)).unwrap();
    assert_eq!(snapshot.pending.len(), 1);
    assert!(matches!(snapshot.pending[0].body, Body::Alert {key, ..} if key == alert_key(&retry)));
    assert_eq!(snapshot.states[&MonitorId(1)].status, Status::Down);
}

#[tokio::test]
async fn restart_uses_creation_time_and_skips_completed_alerts() {
    let (_tmp, spool, header, writer) = session();
    let first = down(1);
    first.append(&writer, at(100)).await.unwrap();
    down(2).append(&writer, at(200)).await.unwrap();
    writer
        .append(
            at(300),
            Body::AlertDone {
                alert: alert_key(&first),
            },
        )
        .await
        .unwrap();
    writer.close().await.unwrap();
    let session = spool.read(&header.session).unwrap();
    let snapshot = Recovery::read(&session, at(3_600_010)).unwrap();
    assert_eq!(snapshot.open.len(), 2);
    assert_eq!(snapshot.pending.len(), 1);
    assert!(matches!(
        snapshot.pending[0].body,
        Body::Alert {
            monitor: MonitorId(2),
            ..
        }
    ));
    assert!(
        Recovery::read(&session, at(3_600_011))
            .unwrap()
            .pending
            .is_empty()
    );
}

#[tokio::test]
async fn resolution_suppresses_down_and_keeps_database_incident_closed() {
    let (_tmp, spool, header, writer) = session();
    let first = down(1);
    let Body::IncidentOpen { key, .. } = first.change else {
        panic!()
    };
    first.append(&writer, at(10)).await.unwrap();
    for (monitor, target) in [(1, Ref::Journal(key)), (2, Ref::Db(45))] {
        let state = MonitorState {
            status: Status::Up,
            since: Some(at(20)),
            ..MonitorState::new()
        };
        Transition::resolve(
            outage(monitor),
            target,
            at(20),
            state,
            AccountId(3),
            Some(&row(22)),
        )
        .unwrap()
        .append(&writer, at(23))
        .await
        .unwrap();
    }
    writer.seal().await.unwrap();
    let snapshot = Recovery::read(&spool.read(&header.session).unwrap(), at(30)).unwrap();
    assert!(snapshot.open.is_empty());
    assert!(snapshot.resolved.contains(&Ref::Db(45)));
    assert_eq!(snapshot.pending.len(), 2);
    assert!(snapshot.pending.iter().all(|row| matches!(&row.body, Body::Alert {event, resolved_at: Some(t), ..} if event == "recovered" && *t == at(20))));
}

#[tokio::test]
async fn interleaved_writers_match_by_commit_key_and_allow_suppression() {
    let (_tmp, spool, header, writer) = session();
    let a = down(1);
    let b = down(2);
    for tx in [&a, &b] {
        let (time, prep) = tx.prepared.clone().unwrap();
        writer.append(time, prep).await.unwrap();
    }
    writer.append(at(11), b.change).await.unwrap();
    writer.append(at(12), a.change).await.unwrap();
    let mut suppressed = down(3);
    suppressed.prepared = None;
    suppressed.append(&writer, at(13)).await.unwrap();
    writer.close().await.unwrap();
    let snapshot = Recovery::read(&spool.read(&header.session).unwrap(), at(14)).unwrap();
    assert_eq!(snapshot.open.len(), 3);
    assert_eq!(snapshot.pending.len(), 2);
    assert!(matches!(
        snapshot.pending[0].body,
        Body::Alert {
            monitor: MonitorId(2),
            ..
        }
    ));
}

#[tokio::test]
async fn standby_retries_keep_successful_recipients_and_skip_finished_rows() {
    let (_tmp, spool, header, writer) = session();
    for id in [11, 11, 12, 13] {
        let (_, mut body) = down(id).prepared.unwrap();
        let Body::Alert {
            key,
            outbox,
            incident,
            ..
        } = &mut body
        else {
            panic!()
        };
        *outbox = Ref::Db(id);
        *incident = Some(Ref::Db(100 + id));
        let alert = *key;
        writer.append(at(10), body).await.unwrap();
        match id {
            12 => {
                writer
                    .append(at(20), Body::AlertDone { alert })
                    .await
                    .unwrap();
            }
            13 => {
                writer
                    .append(at(20), Body::OutboxSent { outbox_id: id })
                    .await
                    .unwrap();
            }
            _ => {}
        }
    }
    for (channel, subscriber, ok) in [
        (Some(1), None, true),
        (None, Some(2), true),
        (Some(3), None, false),
        (Some(4), None, false),
    ] {
        drop(writer.append(
            at(30),
            Body::Delivery {
                key: key().unwrap(),
                alert: Ref::Db(11),
                channel,
                subscriber,
                kind: "email".into(),
                event: "down".into(),
                ok,
                error_code: (channel == Some(4)).then(|| "standby_email_limit".into()),
                epoch: Some(7),
            },
        ));
    }
    writer.close().await.unwrap();
    let snapshot = Recovery::read(&spool.read(&header.session).unwrap(), at(40)).unwrap();
    assert_eq!(snapshot.sent, HashSet::from([12, 13]));
    assert_eq!(snapshot.pending.len(), 1);
    assert!(matches!(
        snapshot.pending[0].body,
        Body::Alert {
            outbox: Ref::Db(11),
            ..
        }
    ));
    let progress = &snapshot.progress[&Ref::Db(11)];
    assert_eq!(progress.channels, [ChannelId(1), ChannelId(4)].into());
    assert_eq!(progress.subscribers, [SubscriberId(2)].into());
}

#[tokio::test]
async fn restart_recovers_v1_incident_first_alerts_with_self_references() {
    let (_tmp, spool, header, writer) = session();
    for id in 1..=3 {
        let tx = if id == 3 {
            Transition::resolve(
                outage(id),
                Ref::Db(75),
                at(8),
                MonitorState::new(),
                AccountId(3),
                Some(&row(10)),
            )
            .unwrap()
        } else {
            down(id)
        };
        let alert = alert_key(&tx);
        writer.append(at(9), tx.change).await.unwrap();
        let (_, mut body) = tx.prepared.unwrap();
        let Body::Alert { outbox, .. } = &mut body else {
            panic!()
        };
        *outbox = Ref::Journal(alert);
        writer.append(at(10), body).await.unwrap();
        if id == 2 {
            writer
                .append(at(11), Body::AlertDone { alert })
                .await
                .unwrap();
        }
    }
    writer.close().await.unwrap();
    let snapshot = Recovery::read(&spool.read(&header.session).unwrap(), at(12)).unwrap();
    assert_eq!(snapshot.pending.len(), 2);
    assert!(matches!(
        snapshot.pending[0].body,
        Body::Alert {
            monitor: MonitorId(1),
            ..
        }
    ));
    assert!(
        matches!(&snapshot.pending[1].body, Body::Alert { monitor: MonitorId(3), event, .. } if event == "recovered")
    );
}

#[tokio::test]
async fn restart_only_overlays_monitors_changed_since_the_header() {
    let (_tmp, spool, mut header, writer) = session();
    writer.seal().await.unwrap();
    header = Header::new("b", Some(8), at(1), "test", "abcd", header.standby).unwrap();
    let up = MonitorState {
        status: Status::Up,
        ..MonitorState::new()
    };
    header.base_states.insert(MonitorId(1), up);
    header.base_states.insert(MonitorId(2), up);
    let writer = spool
        .create(&header, Limits::default(), SystemDisk)
        .unwrap();
    down(2).append(&writer, at(10)).await.unwrap();
    writer.close().await.unwrap();
    let snapshot = Recovery::read(&spool.read(&header.session).unwrap(), at(12)).unwrap();
    assert!(!snapshot.states.contains_key(&MonitorId(1)));
    assert_eq!(snapshot.states[&MonitorId(2)].status, Status::Down);
}

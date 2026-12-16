//! Tests of the spool as a whole: writing, reading back, repair and limits.

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use uptimefish_core::{
    CheckResult, Failure, LocationId, MonitorId, MonitorState, Outcome, Status, Timestamp,
};

use crate::durable::{self, Fs, Hook, Op};
use crate::session::{SEALED, SESSIONS, TRANSITIONS, segment_name};
use crate::writer::Event;
use crate::{frame, record, *};

fn at(millis: i64) -> Timestamp {
    Timestamp::from_unix_millis(millis)
}

/// Limits for tests: no timer-driven syncs, so only appends, flushes and
/// closes sync, and plenty of free space is not required.
fn limits() -> Limits {
    Limits {
        sync_interval: Duration::from_secs(3600),
        min_free_bytes: 0,
        min_free_percent: 0,
        ..Limits::default()
    }
}

/// Free space the test sets.
#[derive(Clone)]
struct FakeDisk(Arc<Mutex<io::Result<Space>>>);

impl FakeDisk {
    fn new(available: u64, total: u64) -> Self {
        Self(Arc::new(Mutex::new(Ok(Space { available, total }))))
    }

    fn set(&self, space: io::Result<Space>) {
        *self.0.lock().unwrap() = space;
    }
}

impl DiskSpace for FakeDisk {
    fn space(&self, _path: &Path) -> io::Result<Space> {
        match &*self.0.lock().unwrap() {
            Ok(space) => Ok(*space),
            Err(e) => Err(io::Error::new(e.kind(), e.to_string())),
        }
    }
}

fn plenty() -> FakeDisk {
    FakeDisk::new(1 << 40, 1 << 41)
}

fn header(started_at: i64) -> Header {
    let mut header = Header::new(
        "b",
        Some(7),
        at(started_at),
        "0.9.0",
        "00112233445566778899aabbccddeeff",
        Standby {
            replay_lsn: "0/5A3F2C8".into(),
            replay_at: at(started_at - 500),
        },
    )
    .unwrap();
    header.base_states.insert(MonitorId(1), MonitorState::new());
    header.base_states.insert(
        MonitorId(22),
        MonitorState {
            status: Status::Down,
            consecutive_failures: 3,
            since: Some(at(10)),
            outage_since: Some(at(10)),
            last_failure_at: Some(at(30)),
        },
    );
    header.suspended = vec![MonitorId(5), MonitorId(6)];
    header
}

fn key(n: u8) -> Key {
    Key::from_bytes([n; 16])
}

fn down_state() -> MonitorState {
    MonitorState {
        status: Status::Down,
        consecutive_failures: 2,
        since: Some(at(1_000)),
        outage_since: Some(at(1_000)),
        last_failure_at: Some(at(1_000)),
    }
}

/// One of every record type.
fn every_body() -> Vec<Body> {
    vec![
        Body::IncidentOpen {
            key: key(1),
            monitor: MonitorId(1),
            started_at: at(1_000),
            cause: Failure::Timeout,
            local_id: (1 << 62) | 1,
            state: down_state(),
        },
        Body::State {
            monitor: MonitorId(2),
            state: MonitorState {
                consecutive_failures: 1,
                ..MonitorState::new()
            },
        },
        Body::Alert {
            key: key(2),
            monitor: MonitorId(1),
            event: "down".into(),
            incident: Some(Ref::Journal(key(1))),
            outbox: Ref::Journal(key(2)),
            account: 9,
            name: "API \"prod\"\twith tab".into(),
            target: "https://example.com/health".into(),
            started_at: at(1_000),
            resolved_at: None,
            cause: Some(Failure::Timeout),
        },
        Body::Delivery {
            key: key(3),
            alert: Ref::Journal(key(2)),
            channel: Some(4),
            subscriber: None,
            kind: "webhook".into(),
            event: "down".into(),
            ok: false,
            error_code: Some("http_503".into()),
            epoch: Some(7),
        },
        Body::AlertDone { alert: key(2) },
        Body::OutboxSent { outbox_id: 77 },
        Body::IncidentResolve {
            key: key(4),
            monitor: MonitorId(1),
            resolved_at: at(2_000),
            target: Ref::Db(123),
            state: MonitorState {
                status: Status::Up,
                since: Some(at(2_000)),
                ..MonitorState::new()
            },
        },
        Body::ResultsDropped {
            from: at(1_000),
            to: at(1_500),
            count: 12,
            reason: DropReason::FreeSpace,
        },
        Body::Gap {
            reason: "disk full".into(),
        },
    ]
}

fn result(n: i64) -> CheckResult {
    CheckResult {
        monitor: MonitorId(1),
        location: LocationId(2),
        started_at: at(n),
        elapsed: Duration::from_millis(120),
        outcome: if n % 2 == 0 {
            Outcome::Up { status: Some(200) }
        } else {
            Outcome::Down {
                failure: Failure::Connect,
            }
        },
        tls_days_remaining: (n % 3 == 0).then_some(30),
    }
}

/// The length of a framed result line.
fn result_len(n: i64) -> u64 {
    frame::encode(&record::ResultLineRef::Result {
        result: &result(n),
        maintenance: false,
    })
    .unwrap()
    .len() as u64
}

fn records(session: &Session) -> Vec<Record> {
    session
        .transitions()
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn results(session: &Session) -> Vec<ResultEntry> {
    session
        .results()
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Appends a record and waits for it, flushing so a batched record does
/// not wait for the sync interval.
fn append_now(writer: &Writer, at: Timestamp, body: Body) -> Result<u64, AppendError> {
    let pending = writer.append(at, body);
    let _ = writer.flush().wait();
    pending.wait()
}

fn append_raw(path: &Path, bytes: &[u8]) {
    OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

#[test]
fn every_record_type_and_results_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    let header = header(1_765_500_000_000);
    let writer = spool.create(&header, limits(), plenty()).unwrap();
    let mut seqs = Vec::new();
    for (i, body) in every_body().into_iter().enumerate() {
        seqs.push(writer.append(at(1_000 + i as i64), body));
    }
    for n in 0..5 {
        writer.append_result(&result(n)).unwrap();
    }
    writer.flush().wait().unwrap();
    let seqs: Vec<u64> = seqs.into_iter().map(|p| p.wait().unwrap()).collect();
    assert_eq!(seqs, (1..=9).collect::<Vec<_>>());
    writer.seal().wait().unwrap();

    let id = header.session.clone();
    assert_eq!(spool.pending().unwrap(), vec![id.clone()]);
    let session = spool.read(&id).unwrap();
    assert!(session.is_sealed());
    assert_eq!(session.header(), &header);
    let read = records(&session);
    let expected: Vec<Record> = every_body()
        .into_iter()
        .enumerate()
        .map(|(i, body)| Record {
            seq: i as u64 + 1,
            at: at(1_000 + i as i64),
            body,
        })
        .collect();
    assert_eq!(read, expected);

    let read = results(&session);
    assert_eq!(read.len(), 5);
    let mut offset = 0;
    for (n, entry) in read.iter().enumerate() {
        assert_eq!(entry.segment, 1);
        assert_eq!(entry.offset, offset);
        assert_eq!(entry.result, result(n as i64));
        offset += result_len(n as i64);
    }
}

#[test]
fn records_have_the_designed_json_shape() {
    let record = Record {
        seq: 3,
        at: at(5),
        body: Body::IncidentResolve {
            key: key(0xab),
            monitor: MonitorId(1),
            resolved_at: at(4),
            target: Ref::Db(12),
            state: MonitorState::new(),
        },
    };
    let json: serde_json::Value = serde_json::to_value(&record).unwrap();
    assert_eq!(json["t"], "incident_resolve");
    assert_eq!(json["seq"], 3);
    assert_eq!(json["at"], 5);
    assert_eq!(json["key"], "abababababababababababababababab");
    assert_eq!(json["target"], serde_json::json!({"db": 12}));

    let dropped = Record {
        seq: 4,
        at: at(9),
        body: Body::ResultsDropped {
            from: at(6),
            to: at(9),
            count: 2,
            reason: DropReason::Io,
        },
    };
    let json: serde_json::Value = serde_json::to_value(&dropped).unwrap();
    assert_eq!(json["t"], "results_dropped");
    assert_eq!(json["count"], 2);
    assert_eq!(json["reason"], "io");
    for (reason, name) in [
        (DropReason::ResultCap, "result_cap"),
        (DropReason::FreeSpace, "free_space"),
        (DropReason::FreeSpaceUnknown, "free_space_unknown"),
    ] {
        assert_eq!(serde_json::to_value(reason).unwrap(), name);
    }

    let journal = serde_json::to_value(Ref::Journal(key(1))).unwrap();
    assert_eq!(
        journal,
        serde_json::json!({"journal": "01010101010101010101010101010101"})
    );

    let line = frame::encode(&record::ResultLineRef::Result {
        result: &result(2),
        maintenance: false,
    })
    .unwrap();
    let json: serde_json::Value =
        serde_json::from_slice(frame::decode(&line[..line.len() - 1]).unwrap()).unwrap();
    assert_eq!(json["t"], "result");
    assert_eq!(json["monitor"], 1);
    assert_eq!(json["elapsed"], 120);

    let header = serde_json::to_value(header(1_000)).unwrap();
    assert_eq!(header["v"], 1);
    assert_eq!(header["session"], "b-7-1000");
    assert_eq!(header["base_states"]["22"]["consecutive_failures"], 3);
    assert_eq!(header["suspended"], serde_json::json!([5, 6]));
}

#[test]
fn keys() {
    let key = Key::random().unwrap();
    assert_eq!(key.to_string().parse::<Key>().unwrap(), key);
    assert_ne!(Key::random().unwrap(), key);
    for bad in [
        "",
        "ab",
        &"A".repeat(32),
        &"0".repeat(31),
        &"0".repeat(33),
        &"g".repeat(32),
    ] {
        assert!(bad.parse::<Key>().is_err(), "{bad}");
    }
}

#[test]
fn a_synced_record_is_on_disk_before_its_ack() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    let header = header(1_000);
    let writer = spool.create(&header, limits(), plenty()).unwrap();
    let [open, state, alert, ..] = <[Body; 9]>::try_from(every_body()).unwrap();
    assert!(open.is_synced() && alert.is_synced() && !state.is_synced());

    assert_eq!(writer.append(at(1), open.clone()).wait().unwrap(), 1);
    assert_eq!(
        writer.events(),
        [Event::Write(1), Event::SyncTransitions, Event::Ack(1)]
    );
    // Durable: another reader sees it while the writer still runs.
    let session = spool.read(&header.session).unwrap();
    assert_eq!(records(&session).len(), 1);

    // A batched record waits for the next synced one, and is acknowledged
    // with it, after the sync.
    let batched = writer.append(at(2), state);
    assert_eq!(writer.append(at(3), alert).wait().unwrap(), 3);
    assert_eq!(batched.wait().unwrap(), 2);
    assert_eq!(
        writer.events()[3..],
        [
            Event::Write(2),
            Event::Write(3),
            Event::SyncTransitions,
            Event::Ack(2),
            Event::Ack(3),
        ]
    );
    writer.close().wait().unwrap();
}

#[test]
fn a_flush_or_close_syncs_batched_records() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    let header = header(1_000);
    let writer = spool.create(&header, limits(), plenty()).unwrap();
    let state = every_body().swap_remove(1);
    let pending = writer.append(at(1), state.clone());
    writer.flush().wait().unwrap();
    assert_eq!(pending.wait().unwrap(), 1);
    assert_eq!(
        writer.events(),
        [Event::Write(1), Event::SyncTransitions, Event::Ack(1)]
    );

    // Unawaited, then closed: still written.
    drop(writer.append(at(2), state));
    writer.append_result(&result(1)).unwrap();
    writer.close().wait().unwrap();
    let session = spool.read(&header.session).unwrap();
    assert!(!session.is_sealed());
    assert_eq!(records(&session).len(), 2);
    assert_eq!(results(&session).len(), 1);
}

#[test]
fn the_sync_interval_syncs_batched_records() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    let limits = Limits {
        sync_interval: Duration::from_millis(20),
        ..limits()
    };
    let writer = spool.create(&header(1_000), limits, plenty()).unwrap();
    let state = every_body().swap_remove(1);
    assert_eq!(writer.append(at(1), state).wait().unwrap(), 1);
    writer.append_result(&result(1)).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !writer.events().contains(&Event::SyncResults) {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(5));
    }
    writer.close().wait().unwrap();
}

#[tokio::test]
async fn acknowledgements_can_be_awaited() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    let writer = spool.create(&header(1_000), limits(), plenty()).unwrap();
    let open = every_body().swap_remove(0);
    assert_eq!(writer.append(at(1), open).await.unwrap(), 1);
    writer.flush().await.unwrap();
    writer.seal().await.unwrap();
}

#[test]
fn a_torn_tail_is_ignored_and_cut_off_on_reopen() {
    for tail in [
        &b"{\"seq\":4,\"at\":1,\"t\":\"gap\",\"rea"[..],
        b"{\"seq\":4,\"at\":1,\"t\":\"gap\",\"reason\":\"x\"}\t00000000\n",
        b"\0\0\0\0\0\0",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::open(dir.path()).unwrap();
        let header = header(1_000);
        let id = header.session.clone();
        let writer = spool.create(&header, limits(), plenty()).unwrap();
        for body in every_body().into_iter().take(3) {
            append_now(&writer, at(1), body).unwrap();
        }
        writer.append_result(&result(1)).unwrap();
        writer.append_result(&result(2)).unwrap();
        writer.close().wait().unwrap();

        let path = spool.session_dir(&id).join(TRANSITIONS);
        let good = fs::metadata(&path).unwrap().len();
        append_raw(&path, tail);
        let segment = spool.session_dir(&id).join(segment_name(1));
        let good_results = fs::metadata(&segment).unwrap().len();
        append_raw(&segment, b"{\"t\":\"result\",");

        let session = spool.read(&id).unwrap();
        let mut transitions = session.transitions().unwrap();
        assert_eq!(transitions.by_ref().map(Result::unwrap).count(), 3);
        assert_eq!(transitions.torn_tail(), Some(good));
        let mut read = session.results().unwrap();
        assert_eq!(read.by_ref().map(Result::unwrap).count(), 2);
        assert_eq!(read.torn_tail(), Some((1, good_results)));

        let writer = spool.reopen(&id, limits(), plenty()).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len(), good);
        assert_eq!(fs::metadata(&segment).unwrap().len(), good_results);
        let gap = Body::Gap {
            reason: "restart".into(),
        };
        assert_eq!(append_now(&writer, at(9), gap.clone()).unwrap(), 4);
        writer.append_result(&result(3)).unwrap();
        writer.seal().wait().unwrap();

        let session = spool.read(&id).unwrap();
        let read = records(&session);
        assert_eq!(read.iter().map(|r| r.seq).collect::<Vec<_>>(), [1, 2, 3, 4]);
        assert_eq!(read[3].body, gap);
        let read = results(&session);
        assert_eq!(read.len(), 3);
        assert_eq!(read[2].offset, good_results);
        assert_eq!(read[2].result, result(3));
    }
}

#[test]
fn corruption_before_the_tail_is_reported_and_can_be_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    let header = header(1_000);
    let id = header.session.clone();
    let writer = spool.create(&header, limits(), plenty()).unwrap();
    for body in every_body().into_iter().take(3) {
        append_now(&writer, at(1), body).unwrap();
    }
    writer.close().wait().unwrap();

    // Change one byte of the second line.
    let path = spool.session_dir(&id).join(TRANSITIONS);
    let mut bytes = fs::read(&path).unwrap();
    let second = bytes.iter().position(|&b| b == b'\n').unwrap() + 1;
    bytes[second + 5] ^= 1;
    fs::write(&path, &bytes).unwrap();

    let session = spool.read(&id).unwrap();
    let read: Vec<_> = session.transitions().unwrap().collect();
    assert_eq!(read.len(), 3);
    assert_eq!(read[0].as_ref().unwrap().seq, 1);
    match &read[1] {
        Err(ReadError::Corrupt { line, offset, .. }) => {
            assert_eq!((*line, *offset), (2, second as u64));
        }
        other => panic!("expected corruption, got {other:?}"),
    }
    // Skipping it reads on.
    assert_eq!(read[2].as_ref().unwrap().seq, 3);

    // A writer does not append after damage it cannot repair.
    match spool.reopen(&id, limits(), plenty()) {
        Err(SpoolError::Read(ReadError::Corrupt { line: 2, .. })) => {}
        other => panic!("expected corruption, got {other:?}"),
    }
}

#[test]
fn a_well_formed_unknown_record_is_a_decode_error() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    let header = header(1_000);
    let id = header.session.clone();
    spool
        .create(&header, limits(), plenty())
        .unwrap()
        .close()
        .wait()
        .unwrap();
    let path = spool.session_dir(&id).join(TRANSITIONS);
    let line = frame::encode(&serde_json::json!({"seq":1,"at":1,"t":"from_the_future"})).unwrap();
    append_raw(&path, &line);
    let line = frame::encode(&Record {
        seq: 2,
        at: at(1),
        body: Body::OutboxSent { outbox_id: 1 },
    })
    .unwrap();
    append_raw(&path, &line);

    let read: Vec<_> = spool.read(&id).unwrap().transitions().unwrap().collect();
    assert!(matches!(read[0], Err(ReadError::Decode { line: 1, .. })));
    assert_eq!(read[1].as_ref().unwrap().seq, 2);
    assert!(matches!(
        spool.reopen(&id, limits(), plenty()),
        Err(SpoolError::Read(ReadError::Decode { .. }))
    ));
}

#[test]
fn result_segments_rotate_at_the_size_limit() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    let header = header(1_000);
    let id = header.session.clone();
    // Room for three results a segment, all close to the same length.
    let limits = Limits {
        segment_bytes: result_len(0) * 3 + 2,
        ..limits()
    };
    let writer = spool.create(&header, limits.clone(), plenty()).unwrap();
    for n in 0..10 {
        writer.append_result(&result(n)).unwrap();
    }
    writer.close().wait().unwrap();

    let dir = spool.session_dir(&id);
    let mut sizes = Vec::new();
    for n in 1..=4 {
        sizes.push(fs::metadata(dir.join(segment_name(n))).unwrap().len());
    }
    assert!(!dir.join(segment_name(5)).exists());
    assert!(sizes.iter().all(|&size| size <= limits.segment_bytes));

    let read = results(&spool.read(&id).unwrap());
    assert_eq!(
        read.iter().map(|e| e.segment).collect::<Vec<_>>(),
        [1, 1, 1, 2, 2, 2, 3, 3, 3, 4]
    );
    assert_eq!(
        read.iter().map(|e| e.result.clone()).collect::<Vec<_>>(),
        (0..10).map(result).collect::<Vec<_>>()
    );
    assert_eq!(read[3].offset, 0);

    // A torn tail in a segment that is not the last is corruption.
    append_raw(&dir.join(segment_name(2)), b"{\"t\":");
    let read: Vec<_> = spool.read(&id).unwrap().results().unwrap().collect();
    assert!(read.iter().any(|entry| matches!(
        entry,
        Err(ReadError::Corrupt { file, .. }) if file.ends_with(segment_name(2))
    )));
    let damaged = fs::read(dir.join(segment_name(2))).unwrap();
    assert!(matches!(spool.reopen(&id, limits.clone(), plenty()),
        Err(SpoolError::Read(ReadError::Corrupt { file, .. })) if file.ends_with(segment_name(2))));
    let writer = spool.reopen_for_monitoring(&id, limits, plenty()).unwrap();
    assert!(writer.stats().results_failed);
    writer.append(at(10), incident_open()).wait().unwrap();
    assert!(matches!(writer.seal().wait(), Err(AppendError::Results(_))));
    assert!(!spool.read(&id).unwrap().is_sealed());
    assert_eq!(fs::read(dir.join(segment_name(2))).unwrap(), damaged);
}

#[test]
fn a_reopened_writer_keeps_filling_the_last_segment_then_rotates() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    let header = header(1_000);
    let id = header.session.clone();
    let limits = Limits {
        segment_bytes: result_len(0) * 3 + 2,
        ..limits()
    };
    let writer = spool.create(&header, limits.clone(), plenty()).unwrap();
    for n in 0..2 {
        writer.append_result(&result(n)).unwrap();
    }
    writer.close().wait().unwrap();
    let writer = spool.reopen(&id, limits, plenty()).unwrap();
    for n in 2..5 {
        writer.append_result(&result(n)).unwrap();
    }
    writer.close().wait().unwrap();
    let read = results(&spool.read(&id).unwrap());
    assert_eq!(
        read.iter().map(|e| e.segment).collect::<Vec<_>>(),
        [1, 1, 1, 2, 2]
    );
}

#[test]
fn the_result_cap_drops_results_and_reports_them() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    let first = header(1_000);
    let limits = Limits {
        max_result_bytes: result_len(0) * 3 + 2,
        ..limits()
    };
    let writer = spool.create(&first, limits.clone(), plenty()).unwrap();
    for n in 0..3 {
        writer.append_result(&result(n)).unwrap();
    }
    for n in [10, 12, 11] {
        assert_eq!(writer.append_result(&result(n)), Err(DropReason::ResultCap));
    }
    assert_eq!(writer.stats().results_dropped, 3);
    writer.flush().wait().unwrap();
    writer.close().wait().unwrap();

    let read = records(&spool.read(&first.session).unwrap());
    assert_eq!(
        read.last().unwrap().body,
        Body::ResultsDropped {
            from: at(10),
            to: at(12),
            count: 3,
            reason: DropReason::ResultCap,
        }
    );

    // The cap covers every pending session.
    let second = header(2_000);
    let writer = spool.create(&second, limits, plenty()).unwrap();
    assert_eq!(writer.append_result(&result(0)), Err(DropReason::ResultCap));
    writer.close().wait().unwrap();
    let read = records(&spool.read(&second.session).unwrap());
    assert!(matches!(
        read[0].body,
        Body::ResultsDropped { count: 1, .. }
    ));
}

#[test]
fn no_result_journal_at_a_zero_cap() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    let limits = Limits {
        max_result_bytes: 0,
        ..limits()
    };
    let header = header(1_000);
    let writer = spool.create(&header, limits, plenty()).unwrap();
    assert_eq!(writer.append_result(&result(1)), Err(DropReason::ResultCap));
    writer.seal().wait().unwrap();
    let session = spool.read(&header.session).unwrap();
    assert!(results(&session).is_empty());
    assert!(matches!(
        records(&session)[0].body,
        Body::ResultsDropped { count: 1, .. }
    ));
}

#[test]
fn the_free_space_floor_stops_results_until_space_returns() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    let limits = Limits {
        min_free_bytes: 1_000,
        min_free_percent: 10,
        ..limits()
    };
    let disk = FakeDisk::new(999, 1_000_000);
    let header = header(1_000);
    let writer = spool.create(&header, limits, disk.clone()).unwrap();
    assert_eq!(writer.append_result(&result(1)), Err(DropReason::FreeSpace));

    // Over the byte floor, under 10 %.
    disk.set(Ok(Space {
        available: 5_000,
        total: 100_000,
    }));
    writer.flush().wait().unwrap();
    assert_eq!(writer.append_result(&result(2)), Err(DropReason::FreeSpace));

    disk.set(Err(io::Error::other("statvfs failed")));
    writer.flush().wait().unwrap();
    assert_eq!(
        writer.append_result(&result(3)),
        Err(DropReason::FreeSpaceUnknown)
    );

    disk.set(Ok(Space {
        available: 50_000,
        total: 100_000,
    }));
    writer.flush().wait().unwrap();
    writer.append_result(&result(4)).unwrap();
    writer.seal().wait().unwrap();

    let session = spool.read(&header.session).unwrap();
    let dropped: Vec<_> = records(&session)
        .into_iter()
        .filter_map(|r| match r.body {
            Body::ResultsDropped {
                from,
                to,
                count,
                reason,
            } => Some((from, to, count, reason)),
            _ => None,
        })
        .collect();
    // Each flush reports what it has seen.
    assert_eq!(
        dropped,
        [
            (at(1), at(1), 1, DropReason::FreeSpace),
            (at(2), at(2), 1, DropReason::FreeSpace),
            (at(3), at(3), 1, DropReason::FreeSpaceUnknown)
        ]
    );
    let read = results(&session);
    assert_eq!(read.len(), 1);
    assert_eq!(read[0].result, result(4));
}

#[test]
fn a_full_transition_journal_keeps_transitions_and_alerts_only() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    let limits = Limits {
        transitions_warn_bytes: 300,
        transitions_max_bytes: 600,
        ..limits()
    };
    let header = header(1_000);
    let writer = spool.create(&header, limits, plenty()).unwrap();
    let bodies = every_body();
    let state = bodies[1].clone();
    let delivery = bodies[3].clone();
    append_now(&writer, at(1), state.clone()).unwrap();
    assert!(!writer.stats().transitions_warning);
    while !writer.stats().transitions_full {
        writer.append(at(1), bodies[0].clone()).wait().unwrap();
    }
    assert!(writer.stats().transitions_warning);
    assert!(matches!(
        writer.append(at(2), state).wait(),
        Err(AppendError::TransitionsFull)
    ));
    assert!(matches!(
        writer.append(at(2), delivery).wait(),
        Err(AppendError::TransitionsFull)
    ));
    assert_eq!(writer.stats().records_dropped, 2);
    let mut refusal = bodies[3].clone();
    if let Body::Delivery {
        kind, error_code, ..
    } = &mut refusal
    {
        *kind = "email".into();
        *error_code = Some("standby_email_limit".into());
    }
    assert!(refusal.is_synced());
    writer.append(at(2), refusal).wait().unwrap();
    for body in [&bodies[2], &bodies[4], &bodies[5], &bodies[6], &bodies[8]] {
        append_now(&writer, at(3), body.clone()).unwrap();
    }
    writer.seal().wait().unwrap();

    let read = records(&spool.read(&header.session).unwrap());
    // Sequence numbers have no holes: dropped records never got one.
    for (i, record) in read.iter().enumerate() {
        assert_eq!(record.seq, i as u64 + 1);
    }
    assert_eq!(
        read.iter()
            .filter(|r| matches!(r.body, Body::State { .. }))
            .count(),
        1
    );
}

#[test]
fn the_lock_refuses_a_second_writer() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    assert!(matches!(
        Spool::open(dir.path()),
        Err(SpoolError::Locked { .. })
    ));
    // A writer keeps the lock after the spool is dropped.
    let header = header(1_000);
    let writer = spool.create(&header, limits(), plenty()).unwrap();
    drop(spool);
    assert!(matches!(
        Spool::open(dir.path()),
        Err(SpoolError::Locked { .. })
    ));
    writer.close().wait().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    assert_eq!(spool.pending().unwrap(), vec![header.session]);
}

#[test]
fn one_writer_per_session_and_none_once_sealed() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    let header = header(1_000);
    let id = header.session.clone();
    let writer = spool.create(&header, limits(), plenty()).unwrap();
    assert!(matches!(
        spool.create(&header, limits(), plenty()),
        Err(SpoolError::SessionBusy(_))
    ));
    assert!(matches!(
        spool.reopen(&id, limits(), plenty()),
        Err(SpoolError::SessionBusy(_))
    ));
    assert!(matches!(
        spool.finish(&id, Finish::Replayed),
        Err(SpoolError::SessionBusy(_))
    ));
    writer.close().wait().unwrap();
    assert!(matches!(
        spool.create(&header, limits(), plenty()),
        Err(SpoolError::SessionExists(_))
    ));

    let writer = spool.reopen(&id, limits(), plenty()).unwrap();
    writer.seal().wait().unwrap();
    assert!(matches!(
        spool.reopen(&id, limits(), plenty()),
        Err(SpoolError::Sealed(_))
    ));
}

#[test]
fn sessions_are_listed_oldest_first_and_moved_when_finished() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    let mut ids = Vec::new();
    // 900 sorts after 10_000 as text; the list goes by start time.
    for started_at in [10_000, 900, 5_000] {
        let header = header(started_at);
        ids.push(header.session.clone());
        spool
            .create(&header, limits(), plenty())
            .unwrap()
            .seal()
            .wait()
            .unwrap();
    }
    // A session half created by a crash is not listed, and a new create
    // of it starts over.
    let stale = dir.path().join(SESSIONS).join(".b-7-1.tmp");
    fs::create_dir(&stale).unwrap();
    fs::write(stale.join("header.json"), b"{").unwrap();
    assert_eq!(
        spool.pending().unwrap(),
        [ids[1].clone(), ids[2].clone(), ids[0].clone()]
    );
    spool
        .create(&header(1), limits(), plenty())
        .unwrap()
        .close()
        .wait()
        .unwrap();
    assert!(!stale.exists());

    spool.finish(&ids[1], Finish::Replayed).unwrap();
    spool.finish(&ids[2], Finish::Discarded).unwrap();
    assert_eq!(
        spool.pending().unwrap(),
        [header(1).session, ids[0].clone()]
    );
    let replayed = dir.path().join("replayed").join(ids[1].as_str());
    assert!(Session::open(&replayed).unwrap().is_sealed());
    assert!(dir.path().join("discarded").join(ids[2].as_str()).is_dir());
}

#[test]
fn a_header_must_match_its_directory_and_version() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    let mut header = header(1_000);
    header.v = 2;
    assert!(matches!(
        spool.create(&header, limits(), plenty()),
        Err(SpoolError::UnsupportedVersion(2))
    ));

    header.v = 1;
    spool
        .create(&header, limits(), plenty())
        .unwrap()
        .close()
        .wait()
        .unwrap();
    let path = spool.session_dir(&header.session).join("header.json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    json["v"] = 2.into();
    fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
    assert!(matches!(
        spool.read(&header.session),
        Err(SpoolError::UnsupportedVersion(2))
    ));

    json["v"] = 1.into();
    json["session"] = "b-7-2".into();
    fs::write(&path, serde_json::to_vec(&json).unwrap()).unwrap();
    assert!(matches!(
        spool.read(&header.session),
        Err(SpoolError::HeaderMismatch { .. })
    ));
}

#[cfg(unix)]
#[test]
fn the_spool_directory_is_not_world_readable() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("spool");
    let spool = Spool::open(&root).unwrap();
    let header = header(1_000);
    spool
        .create(&header, limits(), plenty())
        .unwrap()
        .close()
        .wait()
        .unwrap();
    for path in [root.clone(), spool.session_dir(&header.session)] {
        let mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o007, 0, "{}", path.display());
    }
}

#[test]
fn handles_can_be_shared_across_threads_and_tasks() {
    fn shared<T: Send + Sync>() {}
    fn sent<T: Send>() {}
    shared::<Spool>();
    shared::<Writer>();
    sent::<Pending<u64>>();
    sent::<SpoolError>();
}

/// A spool whose syncs and segment creations go through `hook`.
fn hooked(root: &Path, hook: &Arc<Hook>) -> Spool {
    Spool::open_with(root.to_owned(), Fs::hooked(Arc::clone(hook))).unwrap()
}

fn is_segment(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with("results-"))
}

fn incident_open() -> Body {
    every_body().swap_remove(0)
}

fn bodies(session: &Session) -> Vec<Body> {
    records(session).into_iter().map(|r| r.body).collect()
}

fn sync_dirs(dirs: &[&Path]) -> Vec<(Op, PathBuf)> {
    dirs.iter()
        .map(|dir| (Op::SyncDir, dir.to_path_buf()))
        .collect()
}

#[test]
fn opening_a_new_spool_syncs_every_directory_it_creates() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_owned();
    let root = base.join("spool");
    let sessions = root.join(SESSIONS);
    let hook = Hook::recorder();
    let spool = hooked(&root, &hook);
    // The root's parent, the root and `sessions/`, so a power loss cannot
    // drop the session that a durable acknowledgement is about to vouch for.
    assert_eq!(hook.take(), sync_dirs(&[&base, &root, &sessions]));

    // Opening it again syncs the same chain again, in case an earlier open
    // or create crashed before it could.
    drop(spool);
    let spool = hooked(&root, &hook);
    assert_eq!(hook.take(), sync_dirs(&[&base, &root, &sessions]));

    // `finish` creates `replayed/`, and syncs the root for it first.
    let header = header(1_000);
    spool
        .create(&header, limits(), plenty())
        .unwrap()
        .seal()
        .wait()
        .unwrap();
    hook.take();
    spool.finish(&header.session, Finish::Replayed).unwrap();
    assert_eq!(
        hook.take(),
        [
            (Op::SyncDir, root.clone()),
            (Op::SyncDir, root.join("replayed")),
            (Op::SyncDir, root.join(SESSIONS)),
        ]
    );
}

#[test]
fn opening_a_spool_whose_parent_is_missing_fails_and_creates_nothing() {
    // A missing ancestor would be an entry no later open knows to sync, so
    // the spool refuses to create one.
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("a/b/spool");
    assert!(matches!(
        Spool::open(&root),
        Err(SpoolError::Io {
            action: "opening",
            ..
        })
    ));
    assert!(!dir.path().join("a").exists());
}

#[test]
fn opening_never_recreates_a_parent_removed_after_the_check() {
    // The root's parent passes the check, then disappears before the root
    // is created, as a cleanup racing the open would make it. Creating the
    // root must fail rather than recreate the parent, which nothing syncs.
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("a");
    fs::create_dir(&parent).unwrap();
    let root = parent.join("spool");
    durable::create_dir(&root).unwrap();
    durable::create_dir(&root).unwrap();
    fs::remove_dir(&root).unwrap();
    fs::remove_dir(&parent).unwrap();
    let err = durable::create_dir(&root).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound);
    assert!(!parent.exists());
}

#[test]
fn a_root_ending_in_a_dot_opens_like_the_plain_path() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path().join("spool/.")).unwrap();
    assert_eq!(spool.root(), dir.path().join("spool"));
    assert!(dir.path().join("spool").join(SESSIONS).is_dir());
}

#[cfg(unix)]
#[test]
fn a_dangling_link_where_a_directory_goes_keeps_its_already_exists_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("replayed");
    std::os::unix::fs::symlink(dir.path().join("nowhere"), &path).unwrap();
    let err = durable::create_dir(&path).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
}

#[test]
fn finishing_again_syncs_what_a_crashed_finish_created() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_owned();
    let replayed = root.join("replayed");
    // The first `finish` creates `replayed/` and dies before syncing the
    // root, so the session never moves.
    let crash = Arc::new(AtomicBool::new(false));
    let hook = Hook::with({
        let crash = Arc::clone(&crash);
        let root = root.clone();
        move |op, path| {
            if op == Op::SyncDir && path == root && crash.load(Ordering::Relaxed) {
                Err(io::Error::other("injected crash"))
            } else {
                Ok(())
            }
        }
    });
    let spool = hooked(&root, &hook);
    let header = header(1_000);
    spool
        .create(&header, limits(), plenty())
        .unwrap()
        .seal()
        .wait()
        .unwrap();
    crash.store(true, Ordering::Relaxed);
    assert!(spool.finish(&header.session, Finish::Replayed).is_err());
    assert!(replayed.is_dir());

    // The retry finds `replayed/` there, and still syncs the root for it.
    crash.store(false, Ordering::Relaxed);
    hook.take();
    spool.finish(&header.session, Finish::Replayed).unwrap();
    assert_eq!(
        hook.take(),
        [
            (Op::SyncDir, root.clone()),
            (Op::SyncDir, replayed.clone()),
            (Op::SyncDir, root.join(SESSIONS)),
        ]
    );
}

#[test]
fn opening_again_syncs_what_a_crashed_open_created() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_owned();
    let root = base.join("spool");
    let sessions = root.join(SESSIONS);
    // The first open creates every directory and dies before syncing any.
    let crash = Hook::with(|op, _| {
        if op == Op::SyncDir {
            Err(io::Error::other("injected crash"))
        } else {
            Ok(())
        }
    });
    assert!(Spool::open_with(root.clone(), Fs::hooked(Arc::clone(&crash))).is_err());
    assert!(sessions.is_dir());

    // The retry finds them all there, and still syncs the whole chain.
    let hook = Hook::recorder();
    let _spool = hooked(&root, &hook);
    assert_eq!(hook.take(), sync_dirs(&[&base, &root, &sessions]));
}

#[test]
fn reopening_syncs_a_session_a_crashed_create_never_synced() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join(SESSIONS);
    // Fails the sync of `sessions/` that follows the session's rename, as
    // a crash right after the rename would skip it.
    let crash = Arc::new(AtomicBool::new(false));
    let hook = Hook::with({
        let crash = Arc::clone(&crash);
        let sessions = sessions.clone();
        move |op, path| {
            if op == Op::SyncDir && path == sessions && crash.swap(false, Ordering::Relaxed) {
                Err(io::Error::other("injected crash"))
            } else {
                Ok(())
            }
        }
    });
    let spool = hooked(dir.path(), &hook);
    let header = header(1_000);
    crash.store(true, Ordering::Relaxed);
    assert!(spool.create(&header, limits(), plenty()).is_err());
    assert_eq!(
        spool.pending().unwrap(),
        std::slice::from_ref(&header.session)
    );

    hook.take();
    let writer = spool.reopen(&header.session, limits(), plenty()).unwrap();
    // `sessions/` is synced before the writer can acknowledge anything.
    assert_eq!(
        hook.take().last(),
        Some(&(Op::SyncDir, sessions)),
        "reopen syncs the directory holding the session's name"
    );
    assert_eq!(writer.append(at(1), incident_open()).wait().unwrap(), 1);
    writer.seal().wait().unwrap();
}

#[test]
fn reopening_syncs_lines_a_crashed_writer_never_synced() {
    let dir = tempfile::tempdir().unwrap();
    let hook = Hook::recorder();
    let spool = hooked(dir.path(), &hook);
    let header = header(1_000);
    let id = header.session.clone();
    let writer = spool.create(&header, limits(), plenty()).unwrap();
    writer.append_result(&result(1)).unwrap();
    writer.close().wait().unwrap();

    // Whole lines that a crashed writer left in the page cache, unsynced.
    let session = spool.session_dir(&id);
    let transitions = session.join(TRANSITIONS);
    let segment = session.join(segment_name(1));
    let gap = Record {
        seq: 1,
        at: at(5),
        body: Body::Gap {
            reason: "test".into(),
        },
    };
    append_raw(&transitions, &frame::encode(&gap).unwrap());
    append_raw(
        &segment,
        &frame::encode(&record::ResultLineRef::Result {
            result: &result(2),
            maintenance: false,
        })
        .unwrap(),
    );

    hook.take();
    let writer = spool.reopen(&id, limits(), plenty()).unwrap();
    // Nothing was cut off, and still both files, the session's directory
    // and `sessions/` are synced before the writer starts: a seal at once
    // would otherwise find nothing of its own to sync and vouch for
    // unsynced lines.
    assert_eq!(
        hook.take(),
        [
            (Op::SyncFile, transitions),
            (Op::SyncFile, segment),
            (Op::SyncDir, session),
            (Op::SyncDir, dir.path().join(SESSIONS)),
        ]
    );
    writer.seal().wait().unwrap();
    let read = spool.read(&id).unwrap();
    assert_eq!(records(&read), [gap]);
    assert_eq!(results(&read).len(), 2);
}

#[test]
fn a_failed_result_sync_is_reported_and_transitions_go_on() {
    let dir = tempfile::tempdir().unwrap();
    // Fails the first sync of a segment; the one after the cut succeeds.
    let failed = AtomicBool::new(false);
    let hook = Hook::with(move |op, path| {
        if op == Op::SyncFile && is_segment(path) && !failed.swap(true, Ordering::Relaxed) {
            Err(io::Error::other("injected sync failure"))
        } else {
            Ok(())
        }
    });
    let spool = hooked(dir.path(), &hook);
    let header = header(1_000);
    let writer = spool.create(&header, limits(), plenty()).unwrap();
    writer.append_result(&result(1)).unwrap();
    writer.append_result(&result(2)).unwrap();

    // The flush cannot sync the queued results, and says so.
    assert!(matches!(
        writer.flush().wait(),
        Err(AppendError::Results(_))
    ));
    assert!(writer.stats().results_failed);
    assert!(!writer.stats().failed);
    assert_eq!(writer.append_result(&result(3)), Err(DropReason::Io));
    // Transition records are still written and synced.
    assert_eq!(
        writer.append(at(4), incident_open()).wait().unwrap(),
        3,
        "after the gap and results_dropped records"
    );
    assert_eq!(writer.stats().results_dropped, 3);
    assert_eq!(
        writer.stats().results_bytes,
        0,
        "the dropped results' bytes are given back"
    );
    assert!(matches!(writer.seal().wait(), Err(AppendError::Results(_))));

    let session = spool.read(&header.session).unwrap();
    assert!(
        session.is_sealed(),
        "transitions are whole, so it is sealed"
    );
    // The two results were flushed before the sync failed, and are cut
    // off, so they are not both on disk and counted as dropped.
    let segment = spool.session_dir(&header.session).join(segment_name(1));
    assert_eq!(fs::metadata(&segment).unwrap().len(), 0);
    assert!(results(&session).is_empty());
    let read = bodies(&session);
    assert!(matches!(
        &read[0],
        Body::Gap { reason } if reason.contains("injected sync failure")
    ));
    assert_eq!(
        read[1..],
        [
            Body::ResultsDropped {
                from: at(1),
                to: at(2),
                count: 2,
                reason: DropReason::Io,
            },
            incident_open(),
            Body::ResultsDropped {
                from: at(3),
                to: at(3),
                count: 1,
                reason: DropReason::Io,
            },
        ]
    );
}

#[test]
fn results_queued_behind_a_failed_segment_are_counted() {
    let dir = tempfile::tempdir().unwrap();
    let hook = Hook::with(|op, path| {
        if op == Op::Create && path.ends_with(segment_name(2)) {
            Err(io::Error::other("injected create failure"))
        } else {
            Ok(())
        }
    });
    let spool = hooked(dir.path(), &hook);
    let header = header(1_000);
    let limits = Limits {
        segment_bytes: result_len(0) * 3 + 2,
        ..limits()
    };
    let writer = spool.create(&header, limits, plenty()).unwrap();
    // 3 rotates to segment 2, which cannot be created; 4 and 5 are queued
    // behind it, or refused once the failure is seen.
    for n in 0..6 {
        let _ = writer.append_result(&result(n));
    }
    assert!(matches!(
        writer.flush().wait(),
        Err(AppendError::Results(_))
    ));
    assert_eq!(writer.stats().results_dropped, 3);
    // Result 3 reserved its bytes, then was dropped when its segment could
    // not be created; 4 and 5 were refused or dropped too.
    assert_eq!(
        writer.stats().results_bytes,
        (0..3).map(result_len).sum::<u64>()
    );
    assert!(matches!(
        writer.close().wait(),
        Err(AppendError::Results(_))
    ));

    let session = spool.read(&header.session).unwrap();
    assert_eq!(
        results(&session)
            .into_iter()
            .map(|e| e.result)
            .collect::<Vec<_>>(),
        (0..3).map(result).collect::<Vec<_>>()
    );
    let read = bodies(&session);
    assert!(matches!(&read[0], Body::Gap { .. }));
    assert_eq!(
        read[1..],
        [Body::ResultsDropped {
            from: at(3),
            to: at(5),
            count: 3,
            reason: DropReason::Io,
        }]
    );
}

#[test]
fn one_session_of_a_spool_is_written_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    let first = header(1_000);
    let second = header(2_000);
    let writer = spool.create(&first, limits(), plenty()).unwrap();
    // A second writer would count the result cap from its own snapshot of
    // the spool, and the two together could pass it.
    assert!(matches!(
        spool.create(&second, limits(), plenty()),
        Err(SpoolError::WriterOpen(open)) if open == first.session
    ));
    assert!(spool.pending().unwrap() == [first.session.clone()]);
    writer.close().wait().unwrap();

    let writer = spool.create(&second, limits(), plenty()).unwrap();
    assert!(matches!(
        spool.reopen(&first.session, limits(), plenty()),
        Err(SpoolError::WriterOpen(_))
    ));
    // A session that is not being written can still be moved on.
    spool.finish(&first.session, Finish::Discarded).unwrap();
    writer.close().wait().unwrap();
    spool
        .reopen(&second.session, limits(), plenty())
        .unwrap()
        .seal()
        .wait()
        .unwrap();
}

#[test]
fn results_queued_before_the_space_ran_low_are_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let header = header(1_000);
    let transitions = dir
        .path()
        .join(SESSIONS)
        .join(header.session.as_str())
        .join(TRANSITIONS);
    // Holds the writer in its first sync of `transitions.jsonl`, so results
    // queue up behind it.
    let (entered_tx, entered) = mpsc::channel();
    let (release, release_rx) = mpsc::channel::<()>();
    let gate = Mutex::new(Some((entered_tx, release_rx)));
    let hook = Hook::with(move |op, path| {
        if op == Op::SyncFile
            && path == transitions
            && let Some((entered, release)) = gate.lock().unwrap().take()
        {
            entered.send(()).unwrap();
            release.recv().unwrap();
        }
        Ok(())
    });
    let spool = hooked(dir.path(), &hook);
    let limits = Limits {
        min_free_bytes: 1_000,
        ..limits()
    };
    let disk = plenty();
    let writer = spool.create(&header, limits, disk.clone()).unwrap();
    let open = writer.append(at(1), incident_open());
    entered.recv().unwrap();

    // There was room when they were queued.
    for n in 1..=5 {
        writer.append_result(&result(n)).unwrap();
    }
    assert_eq!(
        writer.stats().results_bytes,
        (1..=5).map(result_len).sum::<u64>()
    );
    // And none by the time the writer gets to them.
    disk.set(Ok(Space {
        available: 999,
        total: 1 << 41,
    }));
    release.send(()).unwrap();
    assert_eq!(open.wait().unwrap(), 1);
    writer.flush().wait().unwrap();
    let stats = writer.stats();
    assert_eq!(stats.results_dropped, 5);
    assert_eq!(stats.results_bytes, 0, "their reservations are given back");
    writer.seal().wait().unwrap();

    let session = spool.read(&header.session).unwrap();
    assert!(results(&session).is_empty());
    assert_eq!(
        bodies(&session),
        [
            incident_open(),
            Body::ResultsDropped {
                from: at(1),
                to: at(5),
                count: 5,
                reason: DropReason::FreeSpace,
            },
        ]
    );
}

/// A hook that, once `fail` is set, fails every write to a result segment
/// partway, and every cut too if `fail_cut` is.
fn failing_writes(fail: &Arc<AtomicBool>, fail_cut: bool) -> Arc<Hook> {
    let fail = Arc::clone(fail);
    Hook::with(move |op, path| {
        let failing = fail.load(Ordering::Relaxed) && is_segment(path);
        if failing && (op == Op::Write || (fail_cut && op == Op::SetLen)) {
            Err(io::Error::other("injected write failure"))
        } else {
            Ok(())
        }
    })
}

#[test]
fn a_partial_result_write_is_cut_off_before_the_seal() {
    let dir = tempfile::tempdir().unwrap();
    let fail = Arc::new(AtomicBool::new(false));
    let hook = failing_writes(&fail, false);
    let spool = hooked(dir.path(), &hook);
    let header = header(1_000);
    let writer = spool.create(&header, limits(), plenty()).unwrap();
    writer.append_result(&result(1)).unwrap();
    writer.flush().wait().unwrap();

    // The flush writes half of the buffer holding 2 and 3, then fails.
    fail.store(true, Ordering::Relaxed);
    writer.append_result(&result(2)).unwrap();
    writer.append_result(&result(3)).unwrap();
    assert!(matches!(
        writer.flush().wait(),
        Err(AppendError::Results(_))
    ));
    let stats = writer.stats();
    assert_eq!(stats.results_dropped, 2);
    assert_eq!(stats.results_bytes, result_len(1));
    assert!(matches!(writer.seal().wait(), Err(AppendError::Results(_))));

    // The torn line is gone, so the seal vouches only for whole lines.
    let segment = spool.session_dir(&header.session).join(segment_name(1));
    assert_eq!(fs::metadata(&segment).unwrap().len(), result_len(1));
    // And the cut was synced before the seal, so a power loss cannot bring
    // the torn line back under it.
    let log = hook.take();
    let cut = log
        .iter()
        .position(|entry| *entry == (Op::SetLen, segment.clone()))
        .expect("the segment was cut");
    let synced = log[cut..]
        .iter()
        .position(|entry| *entry == (Op::SyncFile, segment.clone()))
        .expect("the cut was synced")
        + cut;
    let marker = spool.session_dir(&header.session).join(SEALED);
    let sealed = log
        .iter()
        .position(|entry| *entry == (Op::SyncFile, marker.clone()))
        .expect("the seal synced its marker");
    assert!(synced < sealed);
    // Then the session directory, so the marker's entry is durable too.
    assert!(
        log[sealed..]
            .iter()
            .any(|entry| *entry == (Op::SyncDir, spool.session_dir(&header.session))),
        "the seal synced the session directory after its marker"
    );
    let session = spool.read(&header.session).unwrap();
    assert!(session.is_sealed());
    let mut read = session.results().unwrap();
    assert_eq!(
        read.by_ref()
            .map(|entry| entry.unwrap().result)
            .collect::<Vec<_>>(),
        [result(1)]
    );
    assert_eq!(read.torn_tail(), None);
    let read = bodies(&session);
    assert!(matches!(
        &read[0],
        Body::Gap { reason } if reason.contains("injected write failure")
    ));
    assert_eq!(
        read[1..],
        [Body::ResultsDropped {
            from: at(2),
            to: at(3),
            count: 2,
            reason: DropReason::Io,
        }]
    );
}

#[test]
fn a_segment_that_cannot_be_cut_back_is_not_sealed() {
    let dir = tempfile::tempdir().unwrap();
    let fail = Arc::new(AtomicBool::new(false));
    let hook = failing_writes(&fail, true);
    let spool = hooked(dir.path(), &hook);
    let header = header(1_000);
    let id = header.session.clone();
    let writer = spool.create(&header, limits(), plenty()).unwrap();
    writer.append_result(&result(1)).unwrap();
    writer.flush().wait().unwrap();
    fail.store(true, Ordering::Relaxed);
    writer.append_result(&result(2)).unwrap();
    assert!(matches!(
        writer.flush().wait(),
        Err(AppendError::Results(_))
    ));
    assert!(matches!(writer.seal().wait(), Err(AppendError::Results(_))));

    // Unsealed, so the torn line reads as a crash's torn tail.
    let session = spool.read(&id).unwrap();
    assert!(!session.is_sealed());
    let mut read = session.results().unwrap();
    assert_eq!(read.by_ref().map(Result::unwrap).count(), 1);
    assert_eq!(read.torn_tail(), Some((1, result_len(1))));
    let read = bodies(&session);
    assert!(matches!(&read[0], Body::Gap { .. }));
    assert!(matches!(
        &read[1],
        Body::Gap { reason } if reason.contains("not sealed")
    ));

    // And a reopen repairs it.
    fail.store(false, Ordering::Relaxed);
    spool
        .reopen(&id, limits(), plenty())
        .unwrap()
        .seal()
        .wait()
        .unwrap();
    let mut read = spool.read(&id).unwrap().results().unwrap();
    assert_eq!(read.by_ref().map(Result::unwrap).count(), 1);
    assert_eq!(read.torn_tail(), None);
}

#[test]
fn a_torn_tail_in_a_sealed_session_is_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    let header = header(1_000);
    let id = header.session.clone();
    let writer = spool.create(&header, limits(), plenty()).unwrap();
    append_now(&writer, at(1), incident_open()).unwrap();
    writer.append_result(&result(1)).unwrap();
    writer.seal().wait().unwrap();

    let session_dir = spool.session_dir(&id);
    append_raw(
        &session_dir.join(TRANSITIONS),
        b"{\"seq\":2,\"at\":1,\"t\":\"ga",
    );
    append_raw(&session_dir.join(segment_name(1)), b"{\"t\":\"result\",");

    // Everything in a sealed session was synced before `SEALED`, so a bad
    // last line is damage, not a clean end.
    let session = spool.read(&id).unwrap();
    let mut transitions = session.transitions().unwrap();
    assert!(transitions.next().unwrap().is_ok());
    assert!(matches!(
        transitions.next(),
        Some(Err(ReadError::Corrupt { line: 2, .. }))
    ));
    assert!(transitions.next().is_none());
    assert_eq!(transitions.torn_tail(), None);
    let mut results = session.results().unwrap();
    assert!(results.next().unwrap().is_ok());
    assert!(matches!(
        results.next(),
        Some(Err(ReadError::Corrupt { line: 2, .. }))
    ));
    assert!(results.next().is_none());
    assert_eq!(results.torn_tail(), None);
}

#[test]
fn full_journal_records_each_lost_counter_reset_once_even_without_a_waiter() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    let header = header(1_000);
    let writer = spool
        .create(
            &header,
            Limits {
                transitions_max_bytes: 0,
                ..limits()
            },
            plenty(),
        )
        .unwrap();
    for id in [1, 1, 2, 1, 2] {
        drop(writer.append(
            at(1),
            Body::State {
                monitor: MonitorId(id),
                state: MonitorState::new(),
            },
        ));
    }
    writer.flush().wait().unwrap();
    assert_eq!(writer.stats().records_dropped, 5);
    writer.close().wait().unwrap();
    let read = records(&spool.read(&header.session).unwrap());
    assert_eq!(read.len(), 2);
    for (record, id) in read.iter().zip([1, 2]) {
        assert_eq!(
            record.body,
            Body::Gap {
                reason: format!("dropped failure reset for monitor {id}")
            }
        );
    }
}

#[test]
fn monitoring_reopen_keeps_damaged_results_and_requires_valid_transitions() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    let header = header(1000);
    let writer = spool.create(&header, limits(), plenty()).unwrap();
    let path = writer.dir().join(segment_name(1));
    writer.append_result(&result(1)).unwrap();
    writer.close().wait().unwrap();
    append_raw(&path, b"bad checksum\nmore data\n");
    let damaged = fs::read(&path).unwrap();
    assert!(matches!(
        spool.reopen(&header.session, limits(), plenty()),
        Err(SpoolError::Read(_))
    ));
    for cap in [0, limits().max_result_bytes] {
        let writer = spool
            .reopen_for_monitoring(
                &header.session,
                Limits {
                    max_result_bytes: cap,
                    ..limits()
                },
                plenty(),
            )
            .unwrap();
        assert!(writer.stats().results_failed);
        assert_eq!(writer.append_result(&result(2)), Err(DropReason::Io));
        writer.append(at(3), incident_open()).wait().unwrap();
        assert!(matches!(writer.seal().wait(), Err(AppendError::Results(_))));
        assert_eq!(fs::read(&path).unwrap(), damaged);
        let session = spool.read(&header.session).unwrap();
        assert!(!session.is_sealed());
        let rows = records(&session);
        assert!(
            rows.iter()
                .any(|r| matches!(r.body, Body::IncidentOpen { .. }))
        );
        assert!(rows.iter().any(|r| matches!(
            r.body,
            Body::ResultsDropped {
                count: 1,
                reason: DropReason::Io,
                ..
            }
        )));
    }
    append_raw(
        &spool.session_dir(&header.session).join(TRANSITIONS),
        b"bad checksum\nmore data\n",
    );
    assert!(matches!(
        spool.reopen_for_monitoring(&header.session, limits(), plenty()),
        Err(SpoolError::Read(_))
    ));
}

#[test]
fn failed_gap_sync_does_not_hide_the_result_error() {
    let dir = tempfile::tempdir().unwrap();
    let spool = spool_with_failed_result_and_gap_sync(dir.path());
    let writer = spool.create(&header(1000), limits(), plenty()).unwrap();
    assert!(writer.result_error().is_none());
    writer.append_result(&result(1)).unwrap();
    assert!(
        matches!(writer.flush().wait(), Err(AppendError::Failed(e)) if e.to_string() == "gap sync failed")
    );
    assert_eq!(
        writer.result_error().unwrap().to_string(),
        "result sync failed"
    );
    assert!(writer.stats().failed && writer.stats().results_failed);
    assert!(matches!(writer.close().wait(), Err(AppendError::Failed(_))));
}

#[test]
fn maintenance_results_round_trip_alongside_original_v1_lines() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::open(dir.path()).unwrap();
    let header = header(1000);
    let writer = spool.create(&header, limits(), plenty()).unwrap();
    writer.append_result(&result(1)).unwrap();
    writer.append_maintenance_result(&result(2)).unwrap();
    writer.close().wait().unwrap();
    let writer = spool.reopen(&header.session, limits(), plenty()).unwrap();
    writer.seal().wait().unwrap();
    let entries = results(&spool.read(&header.session).unwrap());
    assert_eq!(entries.len(), 2);
    assert!(!entries[0].maintenance);
    assert!(entries[1].maintenance);
    assert_eq!(entries[1].result, result(2));
}

#[test]
fn reopening_retries_directory_sync_after_archive_rename() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let archive = root.join("replayed");
    let hook = Hook::with({
        let archive = archive.clone();
        move |op, path| {
            if op == Op::SyncDir && path == archive {
                return Err(io::Error::other("archive sync failed"));
            }
            Ok(())
        }
    });
    let spool = hooked(root, &hook);
    let header = header(1_000);
    spool
        .create(&header, limits(), plenty())
        .unwrap()
        .seal()
        .wait()
        .unwrap();
    assert!(spool.finish(&header.session, Finish::Replayed).is_err());
    assert!(archive.join(header.session.as_str()).is_dir());
    drop(spool);
    let hook = Hook::with(|_, _| Ok(()));
    let reopened = hooked(root, &hook);
    assert!(reopened.pending().unwrap().is_empty());
    assert!(
        hook.take()
            .ends_with(&sync_dirs(&[&archive, &root.join(SESSIONS)]))
    );
}

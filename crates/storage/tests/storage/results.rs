//! Check results, aggregates against hand-computed values, and retention.

use std::sync::Arc;
use std::time::Duration;

use uptimefish_core::{CheckResult, Failure, LocationId, MonitorId, Outcome};
use uptimefish_storage::{
    AccountId, Bucket, DayUptime, Page, Storage, StorageError, TimeRange, Uptime,
};

use crate::harness::{BASE, DAY, HOUR, MINUTE, account, monitor, now, suite, ts};

suite!(
    results_are_listed_newest_first,
    aggregates_match_hand_computed_values,
    retention_prunes_raw_rows_and_keeps_rollups,
    pruning_a_backlog_leaves_no_gap_behind,
    a_deleted_monitors_results_go_with_it,
    uptime_ignores_latency_totals,
    rebuilt_rollup_does_not_hide_raw_rows,
    raw_retention_mark_picks_the_edge_source,
);

fn up(monitor: MonitorId, at: i64, latency_ms: u64) -> CheckResult {
    CheckResult {
        monitor,
        location: LocationId(1),
        started_at: ts(at),
        elapsed: Duration::from_millis(latency_ms),
        outcome: Outcome::Up { status: Some(200) },
        tls_days_remaining: None,
    }
}

fn down(monitor: MonitorId, at: i64) -> CheckResult {
    CheckResult {
        monitor,
        location: LocationId(2),
        started_at: ts(at),
        elapsed: Duration::from_millis(10_000),
        tls_days_remaining: None,
        outcome: Outcome::Down {
            failure: Failure::Status { code: 503 },
        },
    }
}

async fn setup(store: &dyn Storage) -> (AccountId, MonitorId) {
    let acme = account(store, "Acme").await;
    let id = store
        .create_monitor(acme.id, &monitor("api"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    (acme.id, id)
}

fn range(from: i64, to: i64) -> TimeRange {
    TimeRange::new(ts(from), ts(to))
}

fn uptime(checks: u64, up: u64) -> Uptime {
    Uptime { checks, up }
}

async fn results_are_listed_newest_first(store: Arc<dyn Storage>) {
    let (acme, id) = setup(&*store).await;
    let mut batch: Vec<CheckResult> = (0..5)
        .map(|i| {
            if i == 2 {
                down(id, BASE + i * MINUTE)
            } else {
                up(id, BASE + i * MINUTE, 100 + i as u64)
            }
        })
        .collect();
    // TLS days remaining round-trips, including the largest value.
    batch[3].tls_days_remaining = Some(42);
    batch[4].tls_days_remaining = Some(u32::MAX);
    // A result for a deleted monitor is dropped, not an error.
    let mut with_stale = batch.clone();
    with_stale.push(up(MonitorId(999_999), BASE, 1));
    store.append_results(&with_stale).await.unwrap();
    store.append_results(&[]).await.unwrap();

    let all = store
        .results(acme, id, range(BASE, BASE + HOUR), Page::first(100))
        .await
        .unwrap();
    let mut expected = batch.clone();
    expected.reverse();
    assert_eq!(all, expected);

    let page = store
        .results(acme, id, range(BASE, BASE + HOUR), Page::new(2, 1))
        .await
        .unwrap();
    assert_eq!(page, expected[1..3]);

    let window = store
        .results(
            acme,
            id,
            range(BASE + MINUTE, BASE + 3 * MINUTE),
            Page::first(100),
        )
        .await
        .unwrap();
    assert_eq!(window, [batch[2].clone(), batch[1].clone()]);

    assert!(matches!(
        store
            .results(acme, id, range(BASE + 1, BASE), Page::first(1))
            .await,
        Err(StorageError::Invalid(_))
    ));
}

/// Results used by the aggregate test, as (offset from BASE, latency or down):
///
/// | hour      | results                              | checks | up | latency sum, max |
/// |-----------|--------------------------------------|--------|----|------------------|
/// | 00:00     | 00:10 up 100, 00:20 up 300, 00:30 dn | 3      | 2  | 400, 300         |
/// | 01:00     | 01:05 up 200                         | 1      | 1  | 200, 200         |
/// | 02:00     | 02:59 down                           | 1      | 0  | 0, none          |
/// | +1d 01:00 | +1d 01:00 up 50                      | 1      | 1  | 50, 50           |
async fn aggregates_match_hand_computed_values(store: Arc<dyn Storage>) {
    let (acme, id) = setup(&*store).await;
    store
        .append_results(&[
            up(id, BASE + 10 * MINUTE, 100),
            up(id, BASE + 20 * MINUTE, 300),
            down(id, BASE + 30 * MINUTE),
            up(id, BASE + HOUR + 5 * MINUTE, 200),
        ])
        .await
        .unwrap();
    store
        .append_results(&[down(id, BASE + 2 * HOUR + 59 * MINUTE)])
        .await
        .unwrap();
    store
        .append_results(&[up(id, BASE + DAY + HOUR, 50)])
        .await
        .unwrap();

    // Whole hours: rollups only.
    let whole = store
        .uptime(acme, id, range(BASE, BASE + 3 * HOUR))
        .await
        .unwrap();
    assert_eq!(whole, uptime(5, 3));
    assert_eq!(whole.ratio(), Some(0.6));
    // Partial hours at both ends: [00:15, 01:00) raw, [01:00, 02:00) rollup,
    // [02:00, 02:30) raw.
    assert_eq!(
        store
            .uptime(
                acme,
                id,
                range(BASE + 15 * MINUTE, BASE + 2 * HOUR + 30 * MINUTE)
            )
            .await
            .unwrap(),
        uptime(3, 2)
    );
    // Inside one hour: raw only.
    assert_eq!(
        store
            .uptime(acme, id, range(BASE + 15 * MINUTE, BASE + 25 * MINUTE))
            .await
            .unwrap(),
        uptime(1, 1)
    );
    assert_eq!(
        store
            .uptime(acme, id, range(BASE - DAY, BASE))
            .await
            .unwrap()
            .ratio(),
        None
    );

    let ms = Duration::from_millis;
    let bucket = |start, checks, up, avg: Option<u64>, max: Option<u64>| Bucket {
        start: ts(start),
        uptime: uptime(checks, up),
        latency_avg: avg.map(ms),
        latency_max: max.map(ms),
    };

    // Hourly buckets from rollups.
    assert_eq!(
        store
            .series(
                acme,
                id,
                range(BASE, BASE + 3 * HOUR),
                Duration::from_secs(3_600)
            )
            .await
            .unwrap(),
        [
            bucket(BASE, 3, 2, Some(200), Some(300)),
            bucket(BASE + HOUR, 1, 1, Some(200), Some(200)),
            bucket(BASE + 2 * HOUR, 1, 0, None, None),
        ]
    );
    // Two-hour buckets from rollups, leaving out empty ones.
    assert_eq!(
        store
            .series(
                acme,
                id,
                range(BASE, BASE + DAY + 2 * HOUR),
                Duration::from_secs(7_200)
            )
            .await
            .unwrap(),
        [
            bucket(BASE, 4, 3, Some(200), Some(300)),
            bucket(BASE + 2 * HOUR, 1, 0, None, None),
            bucket(BASE + DAY, 1, 1, Some(50), Some(50)),
        ]
    );
    // Fifteen-minute buckets from raw rows, aligned to the quarter hour.
    assert_eq!(
        store
            .series(
                acme,
                id,
                range(BASE + 5 * MINUTE, BASE + HOUR),
                Duration::from_secs(900)
            )
            .await
            .unwrap(),
        [
            bucket(BASE, 1, 1, Some(100), Some(100)),
            bucket(BASE + 15 * MINUTE, 1, 1, Some(300), Some(300)),
            bucket(BASE + 30 * MINUTE, 1, 0, None, None),
        ]
    );
    // Hourly buckets count only checks inside the range, at both ends:
    // [00:15, 01:00) raw, [01:00, 02:00) rollup, [02:00, 02:30) raw, which
    // leaves out 00:10 and 02:59.
    let hourly = Duration::from_secs(3_600);
    assert_eq!(
        store
            .series(
                acme,
                id,
                range(BASE + 15 * MINUTE, BASE + 2 * HOUR + 30 * MINUTE),
                hourly
            )
            .await
            .unwrap(),
        [
            bucket(BASE, 2, 1, Some(300), Some(300)),
            bucket(BASE + HOUR, 1, 1, Some(200), Some(200)),
        ]
    );
    // Inside one hour: raw rows only, and nothing after the end.
    assert_eq!(
        store
            .series(acme, id, range(BASE, BASE + 15 * MINUTE), hourly)
            .await
            .unwrap(),
        [bucket(BASE, 1, 1, Some(100), Some(100))]
    );
    assert!(
        store
            .series(
                acme,
                id,
                range(BASE + 15 * MINUTE, BASE + 15 * MINUTE),
                hourly
            )
            .await
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        store
            .series(
                acme,
                id,
                range(BASE, BASE + DAY),
                Duration::from_millis(500)
            )
            .await,
        Err(StorageError::Invalid(_))
    ));

    // Status-page bars: three days ending today, including an empty day.
    assert_eq!(
        store
            .daily_uptime(acme, id, 3, ts(BASE + DAY + 5 * HOUR))
            .await
            .unwrap(),
        [
            DayUptime {
                day: ts(BASE - DAY),
                uptime: uptime(0, 0)
            },
            DayUptime {
                day: ts(BASE),
                uptime: uptime(5, 3)
            },
            DayUptime {
                day: ts(BASE + DAY),
                uptime: uptime(1, 1)
            },
        ]
    );
    assert!(matches!(
        store.daily_uptime(acme, id, 0, now()).await,
        Err(StorageError::Invalid(_))
    ));
}

async fn retention_prunes_raw_rows_and_keeps_rollups(store: Arc<dyn Storage>) {
    let (acme, id) = setup(&*store).await;
    store
        .append_results(&[
            up(id, BASE, 10),
            down(id, BASE + 30 * MINUTE),
            up(id, BASE + DAY, 10),
            up(id, BASE + 2 * DAY, 10),
        ])
        .await
        .unwrap();

    // While raw rows are kept, partial edge hours are exact: from 00:20 the
    // 00:00 check is left out.
    let edge = range(BASE + 20 * MINUTE, BASE + 3 * DAY);
    let hourly = Duration::from_secs(3_600);
    let first_bucket = |checks, up, latency: Option<u64>| Bucket {
        start: ts(BASE),
        uptime: uptime(checks, up),
        latency_avg: latency.map(Duration::from_millis),
        latency_max: latency.map(Duration::from_millis),
    };
    let inside = range(BASE + 20 * MINUTE, BASE + 40 * MINUTE);
    assert_eq!(store.uptime(acme, id, edge).await.unwrap(), uptime(3, 2));
    assert_eq!(store.uptime(acme, id, inside).await.unwrap(), uptime(1, 0));
    assert_eq!(
        store
            .series(acme, id, range(BASE + 20 * MINUTE, BASE + 2 * HOUR), hourly)
            .await
            .unwrap(),
        [first_bucket(1, 0, None)]
    );

    assert_eq!(store.prune_results(ts(BASE + DAY)).await.unwrap(), 2);

    // Once an edge hour's raw rows are pruned, its rollup counts whole
    // rather than the hour dropping out.
    assert_eq!(store.uptime(acme, id, edge).await.unwrap(), uptime(4, 3));
    assert_eq!(store.uptime(acme, id, inside).await.unwrap(), uptime(2, 1));
    assert_eq!(
        store
            .series(acme, id, range(BASE + 20 * MINUTE, BASE + 2 * HOUR), hourly)
            .await
            .unwrap(),
        [first_bucket(2, 1, Some(10))]
    );
    assert_eq!(store.prune_results(ts(BASE + DAY)).await.unwrap(), 0);
    let left = store
        .results(acme, id, range(BASE, BASE + 3 * DAY), Page::first(10))
        .await
        .unwrap();
    assert_eq!(left.len(), 2);
    assert!(left.iter().all(|r| r.started_at >= ts(BASE + DAY)));

    // Rollups still cover the pruned day.
    assert_eq!(
        store
            .uptime(acme, id, range(BASE, BASE + 3 * DAY))
            .await
            .unwrap(),
        uptime(4, 3)
    );
    assert_eq!(
        store.prune_rollups(ts(BASE + 2 * DAY)).await.unwrap(),
        2,
        "the two hours with results before day 2"
    );
    assert_eq!(
        store
            .uptime(acme, id, range(BASE, BASE + 3 * DAY))
            .await
            .unwrap(),
        uptime(1, 1)
    );
}

/// A backlog goes in slices, past a row from a wrong clock and past gaps.
async fn pruning_a_backlog_leaves_no_gap_behind(store: Arc<dyn Storage>) {
    let (acme, id) = setup(&*store).await;
    let other = store
        .create_monitor(acme, &monitor("other"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    let cutoff = BASE + 20 * DAY;
    store
        .append_results(&[
            up(id, 5, 10),
            up(id, BASE, 10),
            up(other, BASE + 59 * MINUTE, 10),
            up(other, BASE + 3 * HOUR, 10),
            up(id, BASE + 19 * DAY, 10),
            up(id, cutoff - 1, 10),
            up(id, cutoff, 10),
            up(other, cutoff + MINUTE, 10),
        ])
        .await
        .unwrap();
    assert_eq!(store.prune_results(ts(cutoff)).await.unwrap(), 6);
    for (monitor, left) in [(id, cutoff), (other, cutoff + MINUTE)] {
        let results = store
            .results(acme, monitor, range(0, cutoff + DAY), Page::first(10))
            .await
            .unwrap();
        let starts: Vec<_> = results.iter().map(|r| r.started_at).collect();
        assert_eq!(starts, [ts(left)]);
    }
    assert_eq!(store.prune_results(ts(cutoff)).await.unwrap(), 0);
}

/// However many there are: SQLite deletes 2,000 of them at a time.
async fn a_deleted_monitors_results_go_with_it(store: Arc<dyn Storage>) {
    let (acme, id) = setup(&*store).await;
    let kept = store
        .create_monitor(acme, &monitor("kept"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    let theirs = account(&*store, "Other").await.id;
    let all = range(BASE, BASE + 30 * DAY);
    let mut results: Vec<CheckResult> = (0..4_100).map(|n| up(id, BASE + n * MINUTE, 10)).collect();
    results.push(up(kept, BASE, 10));
    store.append_results(&results).await.unwrap();

    // Refused deletes delete nothing.
    let count = async || {
        let uptime = store.uptime(acme, id, range(BASE, BASE + 30 * MINUTE));
        uptime.await.unwrap().checks
    };
    for refused in [
        store.delete_monitor(theirs, id).await,
        store.delete_monitors(theirs, &[id]).await,
        store.delete_monitors(acme, &[id, MonitorId(999_999)]).await,
    ] {
        assert!(matches!(refused, Err(StorageError::NotFound)));
        assert_eq!(count().await, 30);
    }

    store.delete_monitors(acme, &[id]).await.unwrap();
    assert!(matches!(
        store.results(acme, id, all, Page::first(1)).await,
        Err(StorageError::NotFound)
    ));
    let left = store.results(acme, kept, all, Page::first(10)).await;
    assert_eq!(left.unwrap().len(), 1);
    assert_eq!(
        store.prune_results(ts(BASE + 30 * DAY)).await.unwrap(),
        1,
        "only the kept monitor had results left"
    );
    store.delete_monitor(acme, kept).await.unwrap();
}

/// A rollup pruned while its raw rows are kept, then rebuilt by a late result,
/// counts fewer checks than the raw rows, which stay the source for the edge.
async fn rebuilt_rollup_does_not_hide_raw_rows(store: Arc<dyn Storage>) {
    let (acme, id) = setup(&*store).await;
    store
        .append_results(&[up(id, BASE + 15 * MINUTE, 40)])
        .await
        .unwrap();
    assert_eq!(store.prune_rollups(ts(BASE + HOUR)).await.unwrap(), 1);
    store
        .append_results(&[down(id, BASE + 30 * MINUTE)])
        .await
        .unwrap();
    let edge = range(BASE + 10 * MINUTE, BASE + 40 * MINUTE);
    assert_eq!(store.uptime(acme, id, edge).await.unwrap(), uptime(2, 1));
    assert_eq!(
        store
            .series(acme, id, edge, Duration::from_secs(3_600))
            .await
            .unwrap(),
        [Bucket {
            start: ts(BASE),
            uptime: uptime(2, 1),
            latency_avg: Some(Duration::from_millis(40)),
            latency_max: Some(Duration::from_millis(40)),
        }]
    );
}

/// Whether an edge hour reads raw rows or its rollup follows the highest
/// `prune_results` cutoff, not a comparison of counts: here the rebuilt
/// rollup holds only the late 00:15 check while two later raw rows survive.
async fn raw_retention_mark_picks_the_edge_source(store: Arc<dyn Storage>) {
    let (acme, id) = setup(&*store).await;
    store
        .append_results(&[
            up(id, BASE + 45 * MINUTE, 10),
            up(id, BASE + 50 * MINUTE, 10),
        ])
        .await
        .unwrap();
    assert_eq!(store.prune_rollups(ts(BASE + HOUR)).await.unwrap(), 1);
    store
        .append_results(&[down(id, BASE + 15 * MINUTE)])
        .await
        .unwrap();
    assert_eq!(
        store.prune_results(ts(BASE + 30 * MINUTE)).await.unwrap(),
        1
    );

    let edge = range(BASE + 10 * MINUTE, BASE + 20 * MINUTE);
    let hourly = Duration::from_secs(3_600);
    let down_bucket = [Bucket {
        start: ts(BASE),
        uptime: uptime(1, 0),
        latency_avg: None,
        latency_max: None,
    }];
    assert_eq!(store.uptime(acme, id, edge).await.unwrap(), uptime(1, 0));
    assert_eq!(
        store.series(acme, id, edge, hourly).await.unwrap(),
        down_bucket
    );
    // A later prune with an earlier cutoff does not lower the mark.
    assert_eq!(store.prune_results(ts(BASE)).await.unwrap(), 0);
    assert_eq!(store.uptime(acme, id, edge).await.unwrap(), uptime(1, 0));
    // Edges starting at or after the mark still read raw rows exactly.
    assert_eq!(
        store
            .uptime(acme, id, range(BASE + 40 * MINUTE, BASE + 48 * MINUTE))
            .await
            .unwrap(),
        uptime(1, 1)
    );
}

/// Uptime sums counts only, so huge latencies in a whole hour and an edge
/// hour cannot overflow a latency total it never returns.
async fn uptime_ignores_latency_totals(store: Arc<dyn Storage>) {
    let (acme, id) = setup(&*store).await;
    let mut slow = up(id, BASE + HOUR + 10 * MINUTE, 0);
    slow.elapsed = Duration::from_millis(u64::MAX);
    store
        .append_results(&[up(id, BASE + 10 * MINUTE, 1), slow])
        .await
        .unwrap();
    assert_eq!(
        store
            .uptime(acme, id, range(BASE + 5 * MINUTE, BASE + 2 * HOUR))
            .await
            .unwrap(),
        uptime(2, 2)
    );
}

/// SQLite deletes the results in many transactions, so a monitor of the
/// selection can go meanwhile. The rest must not stay without their history.
#[tokio::test]
async fn a_bulk_delete_ends_what_it_began() {
    let backend = crate::harness::Backend::sqlite().await;
    let store = &backend.store;
    let (acme, id) = setup(&**store).await;
    let other = store
        .create_monitor(acme, &monitor("other"), None, now())
        .await
        .unwrap()
        .monitor
        .id;
    store.append_results(&[up(id, BASE, 10)]).await.unwrap();
    let steal = format!(
        "CREATE TRIGGER steal AFTER DELETE ON check_results \
         BEGIN DELETE FROM monitors WHERE id = {}; END",
        other.get()
    );
    backend.execute(&steal).await.unwrap();
    store.delete_monitors(acme, &[id, other]).await.unwrap();
    assert_eq!(store.count_monitors(acme).await.unwrap(), 0);
    backend.finish().await;
}

crate::harness::backend_suite!(
    replay_finish_is_idempotent_across_restart,
    replay_receipts_survive_restart_and_concurrent_retries,
    replay_rolls_back_positions_with_failed_rollups,
    replay_refuses_missing_or_foreign_lineage
);

async fn journal(
    store: &dyn Storage,
) -> (
    uptimefish_spool::Header,
    AccountId,
    MonitorId,
    Vec<uptimefish_spool::ResultEntry>,
) {
    use uptimefish_spool::{Header, ResultEntry, Standby};
    let (account, id) = setup(store).await;
    let cluster = store.spool_cluster_id().await.unwrap();
    assert_eq!(cluster.len(), 32);
    let header = Header::new(
        "b",
        Some(7),
        now(),
        "test",
        cluster,
        Standby {
            replay_lsn: "0/10".into(),
            replay_at: now(),
        },
    )
    .unwrap();
    let entries = vec![
        ResultEntry {
            segment: 1,
            offset: 0,
            result: down(id, BASE),
            maintenance: false,
        },
        ResultEntry {
            segment: 1,
            offset: 130,
            result: down(id, BASE + MINUTE),
            maintenance: true,
        },
        ResultEntry {
            segment: 2,
            offset: 0,
            result: up(id, BASE + 2 * MINUTE, 42),
            maintenance: false,
        },
    ];
    (header, account, id, entries)
}

async fn replay_receipts_survive_restart_and_concurrent_retries(backend: &crate::harness::Backend) {
    let store = &backend.store;
    let (header, account, id, batch) = journal(&**store).await;
    let second = backend.reopen().await;
    assert_eq!(header.cluster_id, second.spool_cluster_id().await.unwrap());
    let mut reversed = batch.clone();
    reversed.reverse();
    let (a, b) = tokio::join!(
        store.replay_results(&header, &batch, now()),
        second.replay_results(&header, &reversed, now())
    );
    assert_eq!(a.unwrap() + b.unwrap(), 3);
    let again = backend.reopen().await;
    assert_eq!(
        again.replay_results(&header, &batch, now()).await.unwrap(),
        0
    );
    let hour = range(BASE, BASE + HOUR);
    assert_eq!(
        again
            .results(account, id, hour, Page::first(10))
            .await
            .unwrap()
            .len(),
        3
    );
    assert_eq!(again.uptime(account, id, hour).await.unwrap(), uptime(2, 1));
    assert_eq!(
        again
            .uptime(account, id, range(BASE, BASE + 3 * MINUTE))
            .await
            .unwrap(),
        uptime(2, 1)
    );
}

async fn replay_rolls_back_positions_with_failed_rollups(backend: &crate::harness::Backend) {
    let store = &backend.store;
    let (header, account, id, batch) = journal(&**store).await;
    backend.fail_writes_to("check_rollups").await;
    assert!(store.replay_results(&header, &batch, now()).await.is_err());
    assert!(
        store
            .results(account, id, range(BASE, BASE + HOUR), Page::first(10))
            .await
            .unwrap()
            .is_empty()
    );
    backend
        .execute(if backend.is_postgres() {
            "DROP TRIGGER fail_write_check_rollups ON check_rollups"
        } else {
            "DROP TRIGGER fail_INSERT_check_rollups; DROP TRIGGER fail_UPDATE_check_rollups"
        })
        .await
        .unwrap();
    assert_eq!(
        store.replay_results(&header, &batch, now()).await.unwrap(),
        3
    );
    assert_eq!(
        store
            .uptime(account, id, range(BASE, BASE + HOUR))
            .await
            .unwrap(),
        uptime(2, 1)
    );
}

async fn replay_refuses_missing_or_foreign_lineage(backend: &crate::harness::Backend) {
    let store = &backend.store;
    let (header, _, id, batch) = journal(&**store).await;
    let mut foreign = header.clone();
    foreign.cluster_id = "00".repeat(16);
    assert!(store.replay_results(&foreign, &batch, now()).await.is_err());
    assert!(store.newest_result_at(id).await.unwrap().is_none());
    backend
        .execute("DELETE FROM server_secrets WHERE name = 'cluster_id'")
        .await
        .unwrap();
    assert!(store.spool_cluster_id().await.is_err());
    assert!(store.replay_results(&header, &batch, now()).await.is_err());
    assert!(store.newest_result_at(id).await.unwrap().is_none());
}

async fn replay_finish_is_idempotent_across_restart(backend: &crate::harness::Backend) {
    let store = &backend.store;
    let (mut header, _, _, _) = journal(&**store).await;
    let mut foreign = header.clone();
    foreign.cluster_id.clear();
    assert!(store.finish_replay(&foreign, ts(BASE)).await.is_err());
    assert_eq!(store.heartbeats_resume_at().await.unwrap(), None);
    assert!(!store.replay_finished(&header.session).await.unwrap());
    store.finish_replay(&header, ts(BASE)).await.unwrap();
    let second = backend.reopen().await;
    second
        .finish_replay(&header, ts(BASE + MINUTE))
        .await
        .unwrap();
    assert_eq!(second.heartbeats_resume_at().await.unwrap(), Some(ts(BASE)));
    assert!(second.replay_finished(&header.session).await.unwrap());
    header.session = uptimefish_spool::SessionId::new("b", Some(9), ts(BASE + 1)).unwrap();
    assert!(!second.replay_finished(&header.session).await.unwrap());
    second
        .finish_replay(&header, ts(BASE + MINUTE))
        .await
        .unwrap();
    assert_eq!(
        store.heartbeats_resume_at().await.unwrap(),
        Some(ts(BASE + MINUTE))
    );
}

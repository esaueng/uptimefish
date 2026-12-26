//! Check results, aggregates against hand-computed values, and retention.

use std::sync::Arc;
use std::time::Duration;

use uptimefish_core::{CheckResult, Failure, LocationId, MonitorId, Outcome};
use uptimefish_storage::{
    AccountId, Bucket, DayUptime, Page, PostgresStore, Storage, StorageError, TimeRange, Uptime,
};

use crate::harness::{
    BASE, DAY, HOUR, MINUTE, POSTGRES_URL, account, drop_schema, fresh_schema, monitor, now,
    postgres_pool, postgres_store, postgres_url, suite, ts,
};

suite!(
    results_are_listed_newest_first,
    aggregates_match_hand_computed_values,
    retention_prunes_raw_rows_and_keeps_rollups,
    pruning_a_backlog_leaves_no_gap_behind,
    a_deleted_monitors_results_go_with_it,
    uptime_ignores_latency_totals,
    extra_checks_leave_the_figures_alone,
    rebuilt_rollup_does_not_hide_raw_rows,
    raw_retention_mark_picks_the_edge_source,
    failed_results_are_the_down_results,
    failed_results_do_without_rollups,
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

/// Checks beyond the schedule are listed, failures among them too, and
/// change no figure, whether it comes from rollups or from raw rows.
async fn extra_checks_leave_the_figures_alone(store: Arc<dyn Storage>) {
    let (acme, id) = setup(&*store).await;
    store
        .append_results(&[up(id, BASE, 40), up(id, BASE + HOUR, 60)])
        .await
        .unwrap();
    let extra: Vec<_> = (1..=10)
        .flat_map(|i| {
            [
                down(id, BASE + i * MINUTE),
                up(id, BASE + HOUR + i * MINUTE, 900),
            ]
        })
        // An hour with nothing else.
        .chain([down(id, BASE + 2 * HOUR)])
        .collect();
    store.append_extra_results(&extra).await.unwrap();
    for (from, to, counted) in [
        (BASE, BASE + 3 * HOUR, 2),
        (BASE, BASE + 30 * MINUTE, 1),
        (BASE + 5 * MINUTE, BASE + 30 * MINUTE, 0),
    ] {
        let range = range(from, to);
        assert_eq!(
            store.uptime(acme, id, range).await.unwrap(),
            uptime(counted, counted)
        );
        for width in [60, 3_600] {
            let width = Duration::from_secs(width);
            let buckets = store.series(acme, id, range, width).await.unwrap();
            assert_eq!(buckets.len() as u64, counted);
            let slowest = buckets.iter().filter_map(|b| b.latency_max).max();
            assert!(slowest <= Some(Duration::from_millis(60)));
        }
    }
    let day = store.daily_uptime(acme, id, 1, ts(BASE + 3 * HOUR)).await;
    assert_eq!(day.unwrap()[0].uptime, uptime(2, 2));
    let all = range(BASE, BASE + 3 * HOUR);
    let listed = store.results(acme, id, all, Page::first(50)).await.unwrap();
    assert_eq!(listed.len(), 23);
    assert_eq!(assert_failed_matches(&*store, acme, id).await, 11);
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

/// `failed_results` must be `results` without the up ones, whatever the
/// range and the page.
async fn assert_failed_matches(store: &dyn Storage, account: AccountId, id: MonitorId) -> usize {
    let mut most = 0;
    for (from, to) in [
        (BASE - DAY, BASE + 3 * DAY),
        (BASE, BASE + HOUR),
        // Bounds inside an hour, on a failure and just after one.
        (BASE + 10 * MINUTE, BASE + 5 * HOUR + 10 * MINUTE),
        (BASE + 10 * MINUTE + 1, BASE + 5 * HOUR + 10 * MINUTE + 1),
        (BASE + 5 * MINUTE, BASE + 15 * MINUTE),
        (BASE + 20 * MINUTE, BASE + 30 * MINUTE),
        (BASE, BASE),
        (i64::MIN, i64::MAX),
    ] {
        let all = store.results(account, id, range(from, to), Page::first(1_000));
        let mut down = all.await.unwrap();
        down.retain(|result| !result.outcome.is_up());
        most = most.max(down.len());
        for page in [Page::first(1_000), Page::new(3, 0), Page::new(3, 2)] {
            let failed = store.failed_results(account, id, range(from, to), page);
            let expected: Vec<_> = down
                .iter()
                .skip(page.offset as usize)
                .take(page.limit as usize)
                .cloned()
                .collect();
            assert_eq!(failed.await.unwrap(), expected, "{from}..{to} {page:?}");
        }
    }
    most
}

/// A result at each of these times: several failures in one hour, two at
/// once from different locations, hours with none, and one on an hour.
fn mixed(id: MonitorId) -> Vec<CheckResult> {
    let mut elsewhere = down(id, BASE + 10 * MINUTE);
    elsewhere.location = LocationId(3);
    vec![
        up(id, BASE, 100),
        down(id, BASE + 10 * MINUTE),
        elsewhere,
        up(id, BASE + 20 * MINUTE, 100),
        down(id, BASE + 40 * MINUTE),
        up(id, BASE + HOUR, 100),
        up(id, BASE + 2 * HOUR + 30 * MINUTE, 100),
        down(id, BASE + 5 * HOUR),
        down(id, BASE + 5 * HOUR + 10 * MINUTE),
        up(id, BASE + 5 * HOUR + 11 * MINUTE, 100),
        down(id, BASE + 2 * DAY),
    ]
}

async fn failed_results_are_the_down_results(store: Arc<dyn Storage>) {
    let (acme, id) = setup(&*store).await;
    assert_eq!(assert_failed_matches(&*store, acme, id).await, 0);
    store.append_results(&mixed(id)).await.unwrap();
    // Checks during maintenance are listed too, and only a rollup's
    // maintenance count tells of their hour.
    store
        .append_maintenance_results(&[
            down(id, BASE + 3 * HOUR + 10 * MINUTE),
            up(id, BASE + 3 * HOUR + 11 * MINUTE, 100),
            up(id, BASE + 4 * HOUR, 100),
        ])
        .await
        .unwrap();
    assert_eq!(assert_failed_matches(&*store, acme, id).await, 7);

    // A monitor that never failed, and one that did nothing else.
    for (name, result) in [("up", up(id, BASE, 1)), ("down", down(id, BASE))] {
        let created = store
            .create_monitor(acme, &monitor(name), None, now())
            .await;
        let monitor = created.unwrap().monitor.id;
        let results: Vec<_> = (0..200)
            .map(|i| CheckResult {
                monitor,
                started_at: ts(BASE + i * MINUTE),
                ..result.clone()
            })
            .collect();
        store.append_results(&results).await.unwrap();
        let failures = if name == "up" { 0 } else { 200 };
        assert_eq!(
            assert_failed_matches(&*store, acme, monitor).await,
            failures
        );
    }
    assert_eq!(assert_failed_matches(&*store, acme, id).await, 7);

    // Once raw results are pruned their failures are gone, as in `results`.
    store.prune_results(ts(BASE + 4 * HOUR)).await.unwrap();
    assert_eq!(assert_failed_matches(&*store, acme, id).await, 3);

    assert!(matches!(
        store
            .failed_results(acme, id, range(BASE + 1, BASE), Page::first(1))
            .await,
        Err(StorageError::Invalid(_))
    ));
    let other = account(&*store, "Other").await.id;
    for (account, id) in [(other, id), (acme, MonitorId(999_999))] {
        assert!(matches!(
            store
                .failed_results(account, id, range(BASE, BASE + DAY), Page::first(1))
                .await,
            Err(StorageError::NotFound)
        ));
    }
}

/// Retention may keep rollups for less time than raw results.
async fn failed_results_do_without_rollups(store: Arc<dyn Storage>) {
    let (acme, id) = setup(&*store).await;
    store.append_results(&mixed(id)).await.unwrap();
    store.prune_rollups(ts(BASE + HOUR)).await.unwrap();
    assert_eq!(assert_failed_matches(&*store, acme, id).await, 6);
    store.prune_rollups(ts(BASE + 10 * DAY)).await.unwrap();
    assert_eq!(assert_failed_matches(&*store, acme, id).await, 6);
}

/// Postgres plans the join of hours and results from guesses, and must not
/// end up reading a monitor's whole history for a page of failures, neither
/// when it plans for the values given nor when it plans for any.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn postgres_reads_only_the_hours_with_a_failure() {
    const HOURS: i64 = 40;
    const PER_HOUR: i64 = 100;
    let Some(url) = postgres_url() else {
        eprintln!("{POSTGRES_URL} is not set; skipping");
        return;
    };
    let schema = fresh_schema(&url).await;
    let store = postgres_store(&url, &schema).await;
    let (acme, id) = setup(&store).await;
    let failure = down(id, BASE + (HOURS - 2) * HOUR + 1);
    let mut results: Vec<_> = (0..HOURS * PER_HOUR)
        .map(|i| up(id, BASE + i * (HOUR / PER_HOUR), 100))
        .collect();
    results.push(failure.clone());
    store.append_results(&results).await.unwrap();
    let admin = postgres_pool(&url, &schema).await;
    sqlx::query("ANALYZE").execute(&admin).await.unwrap();
    let rows_read = async || -> i64 {
        sqlx::query_scalar(
            "SELECT seq_tup_read + idx_tup_fetch FROM pg_stat_user_tables \
             WHERE relname = 'check_results' AND schemaname = current_schema()",
        )
        .fetch_one(&admin)
        .await
        .unwrap()
    };

    let end = BASE + HOURS * HOUR;
    for mode in ["force_custom_plan", "force_generic_plan"] {
        for from in [end - 4 * HOUR, BASE] {
            let before = rows_read().await;
            let mut url = url::Url::parse(&url).unwrap();
            url.query_pairs_mut()
                .append_pair("options", &format!("-c plan_cache_mode={mode}"));
            let pool = postgres_pool(url.as_str(), &schema).await;
            let store = PostgresStore::from_pool(pool.clone()).await.unwrap();
            let failed = store
                .failed_results(acme, id, range(from, end), Page::first(50))
                .await
                .unwrap();
            assert_eq!(failed, std::slice::from_ref(&failure));
            // A session reports what it read by the time it has ended.
            pool.close().await;
            let mut read = 0;
            for _ in 0..500 {
                read = rows_read().await - before;
                if read >= PER_HOUR {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(
                (PER_HOUR..2 * PER_HOUR).contains(&read),
                "read {read} results from {from} with {mode}"
            );
        }
    }
    admin.close().await;
    drop(store);
    drop_schema(&url, &schema).await;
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

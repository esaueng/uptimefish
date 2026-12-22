//! Batched dashboard figures, status-page buckets and search, against
//! values worked out by hand.

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use uptimefish_core::{CheckResult, Failure, Interval, LocationId, MonitorId, Outcome};
use uptimefish_storage::{
    BarStatus, ChannelConfig, ChannelInput, CheckStatus, MaintenanceInput, SearchKind, Storage,
};

use crate::harness::{BASE, DAY, HOUR, MINUTE, account, monitor, suite, ts};
use crate::sections::page;

suite!(
    summaries_match_hand_computed_values,
    strips_follow_each_monitors_interval,
    buckets_are_dense_and_scoped,
    search_escapes_wildcards_and_stays_in_the_account
);

fn result(monitor: MonitorId, at: i64, up: bool, latency_ms: u64) -> CheckResult {
    CheckResult {
        monitor,
        location: LocationId(1),
        started_at: ts(at),
        elapsed: Duration::from_millis(latency_ms),
        outcome: if up {
            Outcome::Up { status: Some(200) }
        } else {
            Outcome::Down {
                failure: Failure::Timeout,
            }
        },
        tls_days_remaining: None,
    }
}

async fn summaries_match_hand_computed_values(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let other = account(&*store, "Other").await.id;
    // 60-second interval.
    let api = store
        .create_monitor(acme, &monitor("api"), None, ts(0))
        .await
        .unwrap()
        .monitor
        .id;
    let idle = store
        .create_monitor(acme, &monitor("idle"), None, ts(0))
        .await
        .unwrap()
        .monitor
        .id;
    let theirs = store
        .create_monitor(other, &monitor("theirs"), None, ts(0))
        .await
        .unwrap()
        .monitor
        .id;
    let now = BASE + 30 * MINUTE;
    store
        .append_results(&[
            // Over 30 days ago: in neither window.
            result(api, now - 31 * DAY, false, 0),
            // In 30 days, not 24 hours.
            result(api, now - 3 * DAY, true, 50),
            result(api, now - 3 * DAY + MINUTE, false, 0),
            // In 24 hours.
            result(api, now - 2 * HOUR, true, 300),
            result(api, now - 20 * MINUTE, false, 0),
            result(api, now - 10 * MINUTE, true, 100),
            result(theirs, now - 5 * MINUTE, false, 0),
        ])
        .await
        .unwrap();
    store
        .append_maintenance_results(&[result(api, now - 5 * MINUTE, false, 0)])
        .await
        .unwrap();
    let enabled = store
        .create_channel(
            acme,
            &ChannelInput {
                name: "hook".into(),
                kind: "webhook".into(),
                config: ChannelConfig::new(json!({"kind": "webhook", "url": "https://h.example/"})),
                enabled: true,
            },
            ts(0),
        )
        .await
        .unwrap();
    let disabled = store
        .create_channel(
            acme,
            &ChannelInput {
                name: "off".into(),
                kind: "webhook".into(),
                config: ChannelConfig::new(json!({"kind": "webhook", "url": "https://o.example/"})),
                enabled: false,
            },
            ts(0),
        )
        .await
        .unwrap();
    store
        .set_monitor_channels(acme, api, &[enabled.id])
        .await
        .unwrap();
    store
        .set_monitor_channels(acme, idle, &[disabled.id])
        .await
        .unwrap();

    let summaries = store.monitor_summaries(acme, 70, ts(now)).await.unwrap();
    assert_eq!(
        summaries.iter().map(|s| s.monitor).collect::<Vec<_>>(),
        vec![api, idle],
        "only the account's, by id"
    );
    let s = &summaries[0];
    assert_eq!((s.uptime_24h.checks, s.uptime_24h.up), (3, 2));
    assert_eq!((s.uptime_30d.checks, s.uptime_30d.up), (5, 3));
    assert_eq!(
        s.latency_avg_24h,
        Some(Duration::from_millis(200)),
        "the mean of up checks"
    );
    assert!(s.alerts_enabled);
    // The last 70 intervals (70 minutes), oldest first, maintenance shown.
    let strip: Vec<(i64, CheckStatus, u64)> = s
        .recent
        .iter()
        .map(|c| {
            (
                c.at.as_unix_millis(),
                c.status,
                c.latency.as_millis() as u64,
            )
        })
        .collect();
    assert_eq!(
        strip,
        vec![
            (now - 20 * MINUTE, CheckStatus::Down, 0),
            (now - 10 * MINUTE, CheckStatus::Up, 100),
            (now - 5 * MINUTE, CheckStatus::Maintenance, 0),
        ]
    );
    let s = &summaries[1];
    assert_eq!((s.uptime_24h.checks, s.uptime_30d.checks), (0, 0));
    assert_eq!(s.latency_avg_24h, None);
    assert!(s.recent.is_empty());
    assert!(!s.alerts_enabled, "its only channel is disabled");

    // The strip keeps the newest `recent` checks.
    let short = store.monitor_summaries(acme, 2, ts(now)).await.unwrap();
    assert!(short[0].recent.is_empty(), "two intervals hold none");
    let none = store.monitor_summaries(acme, 0, ts(now)).await.unwrap();
    assert!(none[0].recent.is_empty());
    assert!(store.monitor_summaries(acme, 201, ts(now)).await.is_err());

    let theirs_summary = store.monitor_summaries(other, 70, ts(now)).await.unwrap();
    assert_eq!(theirs_summary.len(), 1);
    assert_eq!(theirs_summary[0].uptime_24h.checks, 1);
}

/// Each strip covers the last checks' worth of its own monitor's interval.
async fn strips_follow_each_monitors_interval(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let mut ids = Vec::new();
    for (name, secs) in [("minute", 60), ("daily", 86_400), ("minute too", 60)] {
        let mut monitor = monitor(name);
        monitor.interval = Interval::from_secs(secs).unwrap();
        let created = store.create_monitor(acme, &monitor, None, ts(0)).await;
        ids.push(created.unwrap().monitor.id);
    }
    let now = BASE + 30 * DAY;
    let mut results = Vec::new();
    for &id in &ids {
        for ago in [40 * DAY, 9 * DAY, DAY, 9 * MINUTE, MINUTE] {
            results.push(result(id, now - ago, true, 10));
        }
    }
    store.append_results(&results).await.unwrap();
    let ago = |recent| {
        let store = &store;
        async move {
            let summaries = store.monitor_summaries(acme, recent, ts(now)).await;
            summaries
                .unwrap()
                .into_iter()
                .map(|s| {
                    s.recent
                        .iter()
                        .map(|c| now - c.at.as_unix_millis())
                        .collect()
                })
                .collect::<Vec<Vec<i64>>>()
        }
    };
    let minute = vec![9 * MINUTE, MINUTE];
    let daily = vec![9 * DAY, DAY, 9 * MINUTE, MINUTE];
    assert_eq!(ago(10).await, [minute.clone(), daily, minute]);
    // The newest ones, when an interval's worth of time holds more.
    assert_eq!(ago(3).await[1], [DAY, 9 * MINUTE, MINUTE]);
}

async fn buckets_are_dense_and_scoped(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let other = account(&*store, "Other").await.id;
    let api = store
        .create_monitor(acme, &monitor("api"), None, ts(0))
        .await
        .unwrap()
        .monitor
        .id;
    let theirs = store
        .create_monitor(other, &monitor("theirs"), None, ts(0))
        .await
        .unwrap()
        .monitor
        .id;
    let now = BASE + 30 * MINUTE;
    store
        .append_results(&[
            result(api, BASE - 3 * HOUR, true, 10),
            result(api, BASE - HOUR, true, 10),
            result(api, BASE - HOUR + MINUTE, false, 0),
            result(api, BASE, false, 0),
            result(api, BASE - 2 * DAY, true, 10),
            result(theirs, BASE, true, 10),
        ])
        .await
        .unwrap();
    store
        .append_maintenance_results(&[result(api, BASE - 2 * HOUR, false, 0)])
        .await
        .unwrap();

    let hourly = store
        .hourly_buckets(acme, &[api, theirs, api], 24, ts(now))
        .await
        .unwrap();
    assert_eq!(hourly.len(), 1, "another account's monitor is left out");
    let (id, bars) = &hourly[0];
    assert_eq!(*id, api);
    assert_eq!(bars.len(), 24);
    assert_eq!(bars[23].start, ts(BASE));
    assert_eq!(bars[0].start, ts(BASE - 23 * HOUR));
    let statuses: Vec<BarStatus> = bars[19..].iter().map(|b| b.status()).collect();
    assert_eq!(
        statuses,
        vec![
            BarStatus::NoData,
            BarStatus::Up,
            BarStatus::Maintenance,
            BarStatus::Partial,
            BarStatus::Down
        ]
    );
    assert_eq!(bars[22].uptime.checks, 2);
    assert_eq!(bars[21].maintenance, 1);

    let daily = store.daily_buckets(acme, &[api], 3, ts(now)).await.unwrap();
    let days = &daily[0].1;
    assert_eq!(
        days.iter().map(|d| d.start).collect::<Vec<_>>(),
        vec![ts(BASE - 2 * DAY), ts(BASE - DAY), ts(BASE)]
    );
    assert_eq!(
        days.iter()
            .map(|d| (d.uptime.checks, d.uptime.up, d.maintenance))
            .collect::<Vec<_>>(),
        vec![(1, 1, 0), (3, 2, 1), (1, 0, 0)]
    );
    assert!(
        store
            .hourly_buckets(acme, &[api], 0, ts(now))
            .await
            .is_err()
    );
    assert!(
        store
            .hourly_buckets(acme, &[], 24, ts(now))
            .await
            .unwrap()
            .is_empty()
    );
}

async fn search_escapes_wildcards_and_stays_in_the_account(store: Arc<dyn Storage>) {
    let acme = account(&*store, "Acme").await.id;
    let other = account(&*store, "Other").await.id;
    let percent = store
        .create_monitor(acme, &monitor("100% API"), None, ts(0))
        .await
        .unwrap()
        .monitor
        .id;
    let plain = store
        .create_monitor(acme, &monitor("Billing api"), None, ts(0))
        .await
        .unwrap()
        .monitor
        .id;
    store
        .create_monitor(acme, &monitor("db_main"), None, ts(0))
        .await
        .unwrap();
    store
        .create_monitor(other, &monitor("Their API"), None, ts(0))
        .await
        .unwrap();
    let group = store
        .create_group(acme, "API servers", ts(0))
        .await
        .unwrap();
    let mut input = page("api-status");
    input.title = "Public API status".into();
    let status_page = store.create_status_page(acme, &input, ts(0)).await.unwrap();
    store
        .create_maintenance(
            acme,
            &MaintenanceInput {
                title: "API upgrade".into(),
                description: String::new(),
                starts_at: ts(BASE),
                ends_at: ts(BASE + HOUR),
                monitors: vec![],
            },
            ts(0),
        )
        .await
        .unwrap();

    let hits = store.search(acme, "api", 10).await.unwrap();
    let mut found: Vec<(SearchKind, String)> =
        hits.iter().map(|h| (h.kind, h.title.clone())).collect();
    found.sort_by(|a, b| a.1.cmp(&b.1));
    assert_eq!(
        found,
        vec![
            (SearchKind::Monitor, "100% API".to_owned()),
            (SearchKind::Group, "API servers".to_owned()),
            (SearchKind::Maintenance, "API upgrade".to_owned()),
            (SearchKind::Monitor, "Billing api".to_owned()),
            (SearchKind::StatusPage, "Public API status".to_owned()),
        ]
    );
    assert!(
        hits.iter()
            .any(|h| h.kind == SearchKind::Group && h.id == group.id.get())
    );
    assert!(
        hits.iter()
            .any(|h| h.kind == SearchKind::StatusPage && h.id == status_page.id.get())
    );

    let ids = |hits: Vec<uptimefish_storage::SearchHit>| -> Vec<u64> {
        hits.into_iter().map(|h| h.id).collect()
    };
    assert_eq!(
        ids(store.search(acme, "%", 10).await.unwrap()),
        vec![percent.get()]
    );
    let underscore: Vec<String> = store
        .search(acme, "_", 10)
        .await
        .unwrap()
        .into_iter()
        .map(|h| h.title)
        .collect();
    assert_eq!(underscore, vec!["db_main".to_owned()]);
    assert!(store.search(acme, "\\", 10).await.unwrap().is_empty());
    assert_eq!(
        store.search(acme, "api", 1).await.unwrap().len(),
        4,
        "one per kind"
    );
    assert!(store.search(acme, "  ", 10).await.unwrap().is_empty());
    let _ = plain;
}

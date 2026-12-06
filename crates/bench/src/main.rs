//! Measures how many checks a machine sustains.
//!
//! It schedules monitors on the same jittered grid hosted nodes use, runs
//! them with the real checker against a mock target, and prints a JSON report
//! of throughput, start lag, check latency, CPU and peak memory.
//!
//! ```text
//! uptimeworker-bench run [--monitors N] [--interval SECS] [--duration SECS]
//!                        [--concurrency N] [--timeout MS]
//!                        [--check http|keyword|json] [--target URL]
//! uptimeworker-bench mock [--listen ADDR]
//! ```
//!
//! Without `--target`, `run` starts a mock in the same process on its own
//! two threads, whose CPU then counts in the report. For a clean CPU figure,
//! run `mock` on another machine and pass its URL as `--target`. Each check
//! opens a connection, so raise `ulimit -n` above twice the concurrency.

mod mock;
mod proc;
mod stats;

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc};
use tokio::time::Instant;
use uptimeworker_checker::{Checker, Config, Network};
use uptimeworker_core::schedule::{first_due, next_due};
use uptimeworker_core::{
    Check, CheckResult, HttpCheck, Interval, JsonExpect, JsonMatch, KeywordMatch, LocationId,
    Monitor, MonitorId, Timestamp,
};
use url::Url;

use crate::stats::Samples;

const USAGE: &str = "usage:
  uptimeworker-bench run [--monitors N] [--interval SECS] [--duration SECS]
                         [--concurrency N] [--timeout MS]
                         [--check http|keyword|json] [--target URL]
  uptimeworker-bench mock [--listen ADDR]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Http,
    Keyword,
    Json,
}

#[derive(Debug, Clone)]
struct RunArgs {
    monitors: u64,
    interval: Interval,
    duration: Duration,
    concurrency: usize,
    timeout: Duration,
    kind: Kind,
    target: Option<Url>,
}

impl Default for RunArgs {
    fn default() -> Self {
        Self {
            monitors: 1_000,
            interval: Interval::from_secs(60).expect("60 s is a valid interval"),
            duration: Duration::from_secs(120),
            concurrency: 256,
            timeout: Duration::from_secs(10),
            kind: Kind::Http,
            target: None,
        }
    }
}

fn parse_run(args: &[String]) -> Result<RunArgs, String> {
    let mut run = RunArgs::default();
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let value = it
            .next()
            .ok_or_else(|| format!("{flag} needs a value"))?
            .as_str();
        let number = || {
            value
                .parse::<u64>()
                .map_err(|_| format!("{flag}: not a number: {value}"))
        };
        match flag.as_str() {
            "--monitors" => run.monitors = number()?,
            "--interval" => {
                let secs = u32::try_from(number()?).map_err(|_| "--interval too large")?;
                run.interval = Interval::from_secs(secs).map_err(|e| e.to_string())?;
            }
            "--duration" => run.duration = Duration::from_secs(number()?),
            "--concurrency" => {
                run.concurrency = usize::try_from(number()?)
                    .ok()
                    .filter(|&n| n > 0)
                    .ok_or("--concurrency must be at least 1")?;
            }
            "--timeout" => run.timeout = Duration::from_millis(number()?),
            "--check" => {
                run.kind = match value {
                    "http" => Kind::Http,
                    "keyword" => Kind::Keyword,
                    "json" => Kind::Json,
                    other => return Err(format!("--check: unknown type {other}")),
                }
            }
            "--target" => {
                run.target = Some(Url::parse(value).map_err(|e| format!("--target: {e}"))?);
            }
            other => return Err(format!("unknown option {other}")),
        }
    }
    Ok(run)
}

fn now() -> Timestamp {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    Timestamp::from_unix_millis(millis)
}

fn make_check(kind: Kind, target: &Url) -> Check {
    let http = HttpCheck::get(target.clone());
    match kind {
        Kind::Http => Check::Http(http),
        Kind::Keyword => Check::Keyword {
            http,
            keyword: KeywordMatch {
                text: "ok".into(),
                case_sensitive: true,
                present: true,
            },
        },
        Kind::Json => Check::Json {
            http,
            json: JsonMatch {
                pointer: "/status".into(),
                expect: JsonExpect::Equals("ok".into()),
            },
        },
    }
}

/// Starts the mock on its own runtime, so it does not compete for the
/// checker's worker threads.
fn spawn_mock() -> Result<SocketAddr, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("mock".into())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(e) => {
                    let _ = tx.send(Err(e.to_string()));
                    return;
                }
            };
            runtime.block_on(async move {
                let bound = mock::serve(SocketAddr::from(([127, 0, 0, 1], 0)))
                    .await
                    .map_err(|e| e.to_string());
                let ok = bound.is_ok();
                let _ = tx.send(bound);
                if ok {
                    std::future::pending::<()>().await;
                }
            });
        })
        .map_err(|e| e.to_string())?;
    rx.recv().map_err(|e| e.to_string())?
}

/// One finished check and how late it started.
struct Sample {
    lag: Duration,
    result: CheckResult,
}

#[derive(Default)]
struct Totals {
    up: u64,
    failures: BTreeMap<String, u64>,
    lag: Samples,
    latency: Samples,
}

impl Totals {
    fn add(&mut self, sample: Sample) {
        self.lag.push(sample.lag);
        self.latency.push(sample.result.elapsed);
        match sample.result.outcome.failure() {
            None => self.up += 1,
            Some(failure) => {
                let kind = serde_json::to_value(failure)
                    .ok()
                    .and_then(|v| v["kind"].as_str().map(str::to_owned))
                    .unwrap_or_else(|| "unknown".into());
                *self.failures.entry(kind).or_default() += 1;
            }
        }
    }
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

async fn run(args: RunArgs) -> Result<Value, String> {
    let (target, target_label) = match &args.target {
        Some(url) => (url.clone(), url.to_string()),
        None => {
            let addr = spawn_mock()?;
            let url = Url::parse(&format!("http://{addr}/")).map_err(|e| e.to_string())?;
            (url, "in-process mock".to_owned())
        }
    };
    let monitors: Arc<Vec<Monitor>> = Arc::new(
        (0..args.monitors)
            .map(|i| Monitor {
                id: MonitorId(i),
                name: format!("bench-{i}"),
                check: make_check(args.kind, &target),
                interval: args.interval,
                timeout: args.timeout,
                failure_threshold: NonZeroU32::MIN,
                paused: false,
            })
            .collect(),
    );
    if let Some(m) = monitors.first() {
        m.validate().map_err(|e| e.to_string())?;
    }
    let checker =
        Checker::new(Config::new(LocationId(0), Network::Any)).map_err(|e| e.to_string())?;

    let (tx, mut rx) = mpsc::unbounded_channel::<Sample>();
    let collector = tokio::spawn(async move {
        let mut totals = Totals::default();
        while let Some(sample) = rx.recv().await {
            totals.add(sample);
        }
        totals
    });

    let cpu_before = proc::cpu_seconds();
    let start_instant = Instant::now();
    let start = now();
    let end = start.saturating_add(args.duration);
    let at = |ts: Timestamp| start_instant + ts.duration_since(start).unwrap_or_default();
    let step = i64::from(args.interval.as_secs()) * 1000;

    let mut queue: BinaryHeap<Reverse<(Timestamp, usize)>> = monitors
        .iter()
        .enumerate()
        .map(|(i, m)| Reverse((first_due(m.id, args.interval, start), i)))
        .collect();
    let permits = Arc::new(Semaphore::new(args.concurrency));
    let mut started = 0u64;
    let mut skipped_slots = 0u64;
    while let Some(Reverse((due, i))) = queue.pop() {
        if due >= end {
            break;
        }
        tokio::time::sleep_until(at(due)).await;
        let permit = permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| e.to_string())?;
        let started_at = now();
        let lag = started_at.duration_since(due).unwrap_or_default();
        started += 1;
        let (checker, all, tx) = (checker.clone(), monitors.clone(), tx.clone());
        tokio::spawn(async move {
            let result = checker.check(&all[i], started_at).await;
            drop(permit);
            let _ = tx.send(Sample { lag, result });
        });
        let next = next_due(monitors[i].id, args.interval, due, now());
        let gap = next.as_unix_millis() - due.as_unix_millis();
        skipped_slots += u64::try_from(gap / step - 1).unwrap_or(0);
        queue.push(Reverse((next, i)));
    }
    drop(tx);
    let mut totals = collector.await.map_err(|e| e.to_string())?;
    let wall = start_instant.elapsed().as_secs_f64();
    let cpu = cpu_before.zip(proc::cpu_seconds()).map(|(a, b)| b - a);
    let completed = totals.up + totals.failures.values().sum::<u64>();
    let round = |x: f64| (x * 100.0).round() / 100.0;

    Ok(json!({
        "config": {
            "monitors": args.monitors,
            "interval_s": args.interval.as_secs(),
            "duration_s": args.duration.as_secs(),
            "concurrency": args.concurrency,
            "timeout_ms": millis(args.timeout),
            "check": format!("{:?}", args.kind).to_lowercase(),
            "target": target_label,
        },
        "wall_s": round(wall),
        "checks": {
            "started": started,
            "completed": completed,
            "up": totals.up,
            "failures": totals.failures,
            "skipped_slots": skipped_slots,
        },
        "throughput_per_s": round(completed as f64 / wall),
        "scheduled_per_s": round(args.monitors as f64 / f64::from(args.interval.as_secs())),
        "start_lag": totals.lag.summary(),
        "check_latency": totals.latency.summary(),
        "cpu_s": cpu.map(round),
        "cpu_percent_of_one_core": cpu.map(|c| round(c / wall * 100.0)),
        "peak_rss_mib": proc::peak_rss_mib().map(round),
    }))
}

async fn serve_mock(args: &[String]) -> Result<(), String> {
    let mut listen = SocketAddr::from(([0, 0, 0, 0], 8080));
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        match (flag.as_str(), it.next()) {
            ("--listen", Some(addr)) => {
                listen = addr.parse().map_err(|e| format!("--listen: {e}"))?;
            }
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    let bound = mock::serve(listen).await.map_err(|e| e.to_string())?;
    eprintln!("mock target listening on http://{bound}/");
    std::future::pending::<()>().await;
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("run") => match parse_run(&args[1..]) {
            Ok(run_args) => run(run_args).await.map(|report| {
                println!("{report:#}");
            }),
            Err(e) => Err(format!("{e}\n{USAGE}")),
        },
        Some("mock") => serve_mock(&args[1..]).await,
        _ => Err(USAGE.to_owned()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn parses_options() {
        let run = parse_run(&strings(&[
            "--monitors",
            "50",
            "--interval",
            "30",
            "--check",
            "json",
            "--target",
            "http://10.0.0.5:8080/",
        ]))
        .unwrap();
        assert_eq!(run.monitors, 50);
        assert_eq!(run.interval.as_secs(), 30);
        assert_eq!(run.kind, Kind::Json);
        assert_eq!(run.target.unwrap().as_str(), "http://10.0.0.5:8080/");
        assert!(parse_run(&strings(&["--interval", "5"])).is_err());
        assert!(parse_run(&strings(&["--concurrency", "0"])).is_err());
        assert!(parse_run(&strings(&["--monitors"])).is_err());
        assert!(parse_run(&strings(&["--bogus", "1"])).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn short_run_against_the_mock() {
        // 400 monitors on a 20 s grid: about 20 fall due per second.
        for kind in [Kind::Http, Kind::Json] {
            let report = run(RunArgs {
                monitors: 400,
                interval: Interval::from_secs(20).unwrap(),
                duration: Duration::from_secs(2),
                concurrency: 32,
                timeout: Duration::from_secs(5),
                kind,
                target: None,
            })
            .await
            .unwrap();
            let checks = &report["checks"];
            assert!(checks["started"].as_u64().unwrap() > 5, "{report:#}");
            assert_eq!(checks["started"], checks["completed"], "{report:#}");
            assert_eq!(checks["started"], checks["up"], "{report:#}");
            assert_eq!(checks["skipped_slots"], 0, "{report:#}");
        }
    }
}

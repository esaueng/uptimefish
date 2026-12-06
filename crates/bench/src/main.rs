//! Measures how many checks a machine sustains.
//!
//! It schedules monitors on the same jittered grid hosted nodes use, runs
//! them with the real checker against a mock target, and prints a JSON report
//! of throughput, start lag, check latency, CPU and peak memory.
//!
//! ```text
//! uptimeworker-bench run [--monitors N] [--interval SECS] [--duration SECS]
//!                        [--concurrency N] [--timeout MS]
//!                        [--check http|keyword|json|tcp] [--target URL]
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
    Monitor, MonitorId, TcpCheck, Timestamp,
};
use url::{Host, Url};

use crate::stats::Samples;

const USAGE: &str = "usage:
  uptimeworker-bench run [--monitors N] [--interval SECS] [--duration SECS]
                         [--concurrency N] [--timeout MS]
                         [--check http|keyword|json|tcp] [--target URL]
  uptimeworker-bench mock [--listen ADDR]";

/// Longest run, which keeps every deadline far from overflow.
const MAX_DURATION: Duration = Duration::from_secs(7 * 24 * 3600);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Http,
    Keyword,
    Json,
    Tcp,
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
            "--duration" => {
                run.duration = Duration::from_secs(number()?);
                if run.duration.is_zero() || run.duration > MAX_DURATION {
                    return Err("--duration must be between 1 and 604800 (7 days)".into());
                }
            }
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
                    "tcp" => Kind::Tcp,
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

fn make_check(kind: Kind, target: Url) -> Result<Check, String> {
    Ok(match kind {
        Kind::Http => Check::Http(HttpCheck::get(target)),
        Kind::Keyword => Check::Keyword {
            http: HttpCheck::get(target),
            keyword: KeywordMatch {
                text: "ok".into(),
                case_sensitive: true,
                present: true,
            },
        },
        Kind::Json => Check::Json {
            http: HttpCheck::get(target),
            json: JsonMatch {
                pointer: "/status".into(),
                expect: JsonExpect::Equals("ok".into()),
            },
        },
        Kind::Tcp => {
            let host = match target.host().ok_or("TCP --target needs a host")? {
                Host::Domain(domain) => domain.to_owned(),
                Host::Ipv4(ip) => ip.to_string(),
                Host::Ipv6(ip) => ip.to_string(),
            };
            let port = target
                .port_or_known_default()
                .ok_or("TCP --target needs a port")?;
            Check::Tcp(TcpCheck { host, port })
        }
    })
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

/// What a dispatched check task reports.
enum Event {
    Ran(Sample),
    /// The task first ran after the window closed, so it did not check.
    Late,
}

#[derive(Default)]
struct Totals {
    up: u64,
    late: u64,
    failures: BTreeMap<String, u64>,
    lag: Samples,
    latency: Samples,
}

impl Totals {
    fn add(&mut self, event: Event) {
        let sample = match event {
            Event::Ran(sample) => sample,
            Event::Late => {
                self.late += 1;
                return;
            }
        };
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
    let check = make_check(args.kind, target)?;
    let monitors: Arc<Vec<Monitor>> = Arc::new(
        (0..args.monitors)
            .map(|i| Monitor {
                id: MonitorId(i),
                name: format!("bench-{i}"),
                check: check.clone(),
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

    let (tx, mut rx) = mpsc::unbounded_channel::<Event>();
    let collector = tokio::spawn(async move {
        let mut totals = Totals::default();
        while let Some(event) = rx.recv().await {
            totals.add(event);
        }
        totals
    });

    let cpu_before = proc::cpu_seconds();
    let clock = Clock {
        origin: Instant::now(),
        start: now(),
    };
    let end = clock.start.saturating_add(args.duration);
    let step = i64::from(args.interval.as_secs()) * 1000;

    let mut queue: BinaryHeap<Reverse<(Timestamp, usize)>> = monitors
        .iter()
        .enumerate()
        .map(|(i, m)| Reverse((first_due(m.id, args.interval, clock.start), i)))
        .collect();
    let scheduled: u64 = queue
        .iter()
        .map(|Reverse((due, _))| slots_before(*due, end, step))
        .sum();
    let permits = Arc::new(Semaphore::new(args.concurrency));
    let mut skipped_slots = 0u64;
    while let Some(Reverse((due, i))) = queue.pop() {
        if due >= end {
            break;
        }
        tokio::time::sleep_until(clock.at(due)).await;
        let permit = permits
            .clone()
            .acquire_owned()
            .await
            .map_err(|e| e.to_string())?;
        if clock.now() >= end {
            // Too late to start inside the window: this slot and every queued
            // one before the end were missed.
            skipped_slots += slots_before(due, end, step)
                + queue
                    .drain()
                    .map(|Reverse((due, _))| slots_before(due, end, step))
                    .sum::<u64>();
            break;
        }
        let (checker, all, tx) = (checker.clone(), monitors.clone(), tx.clone());
        tokio::spawn(async move {
            let Some(lag) = admit(clock, due, end) else {
                drop(permit);
                let _ = tx.send(Event::Late);
                return;
            };
            let result = checker.check(&all[i], clock.now()).await;
            drop(permit);
            let _ = tx.send(Event::Ran(Sample { lag, result }));
        });
        let next = next_due(monitors[i].id, args.interval, due, clock.now());
        skipped_slots += slots_before(
            due.saturating_add(args.interval.duration()),
            next.min(end),
            step,
        );
        queue.push(Reverse((next, i)));
    }
    // Rates are per second of the window, so idle time at its end counts.
    tokio::time::sleep_until(clock.origin + args.duration).await;
    drop(tx);
    let mut totals = collector.await.map_err(|e| e.to_string())?;
    let wall = clock.origin.elapsed().as_secs_f64();
    let window = args.duration.as_secs_f64();
    let cpu = cpu_before.zip(proc::cpu_seconds()).map(|(a, b)| b - a);
    // Every admitted check reports once it finishes.
    let completed = totals.up + totals.failures.values().sum::<u64>();
    let started = completed;
    let skipped_slots = skipped_slots + totals.late;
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
        // The window plus the time for checks in flight at its end to finish.
        "wall_s": round(wall),
        "checks": {
            "scheduled": scheduled,
            "started": started,
            "skipped_slots": skipped_slots,
            "completed": completed,
            "up": totals.up,
            "failures": totals.failures,
        },
        "scheduled_per_s": round(scheduled as f64 / window),
        "started_per_s": round(started as f64 / window),
        "start_lag": totals.lag.summary(),
        "check_latency": totals.latency.summary(),
        "cpu_s": cpu.map(round),
        "cpu_percent_of_one_core": cpu.map(|c| round(c / wall * 100.0)),
        "peak_rss_mib": proc::peak_rss_mib().map(round),
    }))
}

/// Decides, when a dispatched check task first runs, whether it may still
/// start: `Some(lag)` inside the window, `None` once it has closed. Measuring
/// here counts time spent waiting for a worker thread as lag.
fn admit(clock: Clock, due: Timestamp, end: Timestamp) -> Option<Duration> {
    let now = Instant::now();
    if clock.now() >= end {
        return None;
    }
    Some(now.saturating_duration_since(clock.at(due)))
}

/// Scheduling time, read from the monotonic clock and expressed as a
/// [`Timestamp`] from the wall-clock time the run began, so wall-clock steps
/// during a run move neither the schedule nor the measured lag.
#[derive(Debug, Clone, Copy)]
struct Clock {
    origin: Instant,
    start: Timestamp,
}

impl Clock {
    fn now(self) -> Timestamp {
        self.start.saturating_add(self.origin.elapsed())
    }

    fn at(self, ts: Timestamp) -> Instant {
        self.origin + ts.duration_since(self.start).unwrap_or_default()
    }
}

/// How many slots `from`, `from + step`, ... fall before `to`.
fn slots_before(from: Timestamp, to: Timestamp, step: i64) -> u64 {
    let span = to.as_unix_millis() - from.as_unix_millis();
    if span <= 0 {
        0
    } else {
        u64::try_from((span - 1) / step + 1).unwrap_or(0)
    }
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
        assert!(parse_run(&strings(&["--duration", "0"])).is_err());
        assert!(parse_run(&strings(&["--duration", "604801"])).is_err());
        assert!(parse_run(&strings(&["--duration", "18446744073709551615"])).is_err());
        assert!(parse_run(&strings(&["--duration", "604800"])).is_ok());
        assert!(parse_run(&strings(&["--monitors"])).is_err());
        assert!(parse_run(&strings(&["--bogus", "1"])).is_err());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn short_run_against_the_mock() {
        // 400 monitors on a 20 s grid: about 20 fall due per second.
        for kind in [Kind::Http, Kind::Json, Kind::Tcp] {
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
            assert_eq!(checks["scheduled"], checks["started"], "{report:#}");
            assert_eq!(checks["started"], checks["completed"], "{report:#}");
            assert_eq!(checks["started"], checks["up"], "{report:#}");
            assert_eq!(checks["skipped_slots"], 0, "{report:#}");
        }
    }

    #[test]
    fn tcp_target_uses_the_url_host_and_port() {
        let run = parse_run(&strings(&[
            "--check",
            "tcp",
            "--target",
            "tcp://[::1]:8080/",
        ]))
        .unwrap();
        assert_eq!(
            make_check(run.kind, run.target.unwrap()).unwrap(),
            Check::Tcp(TcpCheck {
                host: "::1".into(),
                port: 8080
            }),
        );
        assert!(make_check(Kind::Tcp, "tcp://example.com".parse().unwrap()).is_err());
    }

    /// A target that answers after `delay`.
    async fn slow_target(delay: Duration) -> Url {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                tokio::spawn(async move {
                    use tokio::io::{AsyncReadExt, AsyncWriteExt};
                    let mut buf = [0u8; 1024];
                    let _ = socket.read(&mut buf).await;
                    tokio::time::sleep(delay).await;
                    let _ = socket
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await;
                });
            }
        });
        Url::parse(&format!("http://{addr}/")).unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn saturation_shows_as_skipped_slots_not_late_checks() {
        // About 20 slots fall due in the 1 s window, but one check at a time
        // taking 350 ms fits only about 3 of them.
        let report = run(RunArgs {
            monitors: 400,
            interval: Interval::from_secs(20).unwrap(),
            duration: Duration::from_secs(1),
            concurrency: 1,
            timeout: Duration::from_secs(5),
            kind: Kind::Http,
            target: Some(slow_target(Duration::from_millis(350)).await),
        })
        .await
        .unwrap();
        let checks = &report["checks"];
        let n = |key: &str| checks[key].as_u64().unwrap();
        assert_eq!(
            n("scheduled"),
            n("started") + n("skipped_slots"),
            "{report:#}"
        );
        assert!(n("started") <= 4, "{report:#}");
        assert!(n("skipped_slots") > 0, "{report:#}");
        // Nothing starts after the window, so the run ends within one check
        // of it.
        assert!(report["wall_s"].as_f64().unwrap() < 1.5, "{report:#}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rates_are_per_second_of_the_window() {
        let report = run(RunArgs {
            monitors: 1,
            interval: Interval::from_secs(20).unwrap(),
            duration: Duration::from_secs(2),
            concurrency: 1,
            timeout: Duration::from_secs(5),
            kind: Kind::Http,
            target: None,
        })
        .await
        .unwrap();
        let scheduled = report["checks"]["scheduled"].as_u64().unwrap();
        assert!(scheduled <= 1, "{report:#}");
        assert_eq!(
            report["started_per_s"].as_f64().unwrap(),
            scheduled as f64 / 2.0,
            "{report:#}"
        );
        assert!(report["wall_s"].as_f64().unwrap() >= 2.0, "{report:#}");
    }

    #[test]
    fn a_task_that_first_runs_after_the_window_does_not_check() {
        let ts = Timestamp::from_unix_millis;
        let origin = Instant::now();
        let clock = Clock {
            origin: origin
                .checked_sub(Duration::from_millis(50))
                .unwrap_or(origin),
            start: ts(0),
        };
        // The window ended at 10 ms; the task runs about 50 ms in.
        assert_eq!(admit(clock, ts(5), ts(10)), None);
        // Inside the window it runs, with the time since its slot as lag.
        let lag = admit(clock, ts(5), ts(60_000)).unwrap();
        assert!(lag >= Duration::from_millis(40), "{lag:?}");
    }

    #[test]
    fn counts_slots_in_a_window() {
        let ts = Timestamp::from_unix_millis;
        assert_eq!(slots_before(ts(0), ts(0), 10), 0);
        assert_eq!(slots_before(ts(0), ts(1), 10), 1);
        assert_eq!(slots_before(ts(0), ts(10), 10), 1);
        assert_eq!(slots_before(ts(0), ts(11), 10), 2);
        assert_eq!(slots_before(ts(5), ts(0), 10), 0);
    }
}

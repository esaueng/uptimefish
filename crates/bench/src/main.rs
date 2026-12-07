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
//!                        [--ca-cert FILE]
//! uptimeworker-bench mock [--listen ADDR] [--delay-ms MS]
//!                         [--tls-name NAME]... [--cert-out FILE]
//!                         [--tls-chain ecdsa|rsa|self-p256|self-p384]
//! ```
//!
//! Without `--target`, `run` starts a mock in the same process on its own
//! two threads, whose CPU then counts in the report. For a clean CPU figure,
//! run `mock` on another machine and pass its URL as `--target`. Each check
//! opens a connection, so raise `ulimit -n` above twice the concurrency.
//!
//! To look more like real sites, `mock --delay-ms` waits before answering,
//! and `mock --tls-name` serves HTTPS with a fresh certificate chain for
//! those names, its root written in DER to `--cert-out`. Pass that file to
//! `run --ca-cert` so the checker trusts it, and use an `https://` target.
//!
//! A `{i}` in `--target` becomes each monitor's number, so monitors can
//! check distinct host names (`https://m{i}.bench.test:8443/`) and pay for
//! a name lookup each, as monitors of different sites do.
//! `--tls-chain` picks the chain; the default, `ecdsa`, is shaped like the
//! Let's Encrypt chain most sites serve.

mod mock;
mod proc;
mod stats;

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::PathBuf;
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

use crate::stats::{Samples, Timeline};

const USAGE: &str = "usage:
  uptimeworker-bench run [--monitors N] [--interval SECS] [--duration SECS]
                         [--concurrency N] [--timeout MS]
                         [--check http|keyword|json|tcp] [--target URL]
                         [--ca-cert FILE]
  uptimeworker-bench mock [--listen ADDR] [--delay-ms MS]
                          [--tls-name NAME]... [--cert-out FILE]
                          [--tls-chain ecdsa|rsa|self-p256|self-p384]";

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
    /// `--target` as given when it holds `{i}`, which each monitor replaces
    /// with its number, so monitors can check distinct host names.
    target_template: Option<String>,
    /// A DER certificate the checker trusts in addition to the built-in
    /// roots, such as the one `mock --cert-out` writes.
    ca_cert: Option<PathBuf>,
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
            target_template: None,
            ca_cert: None,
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
                // Validated with monitor 0 standing in for `{i}`.
                let first = value.replace(TARGET_INDEX, "0");
                run.target = Some(Url::parse(&first).map_err(|e| format!("--target: {e}"))?);
                run.target_template = value.contains(TARGET_INDEX).then(|| value.to_owned());
            }
            "--ca-cert" => run.ca_cert = Some(PathBuf::from(value)),
            other => return Err(format!("unknown option {other}")),
        }
    }
    Ok(run)
}

/// Replaced in `--target` by each monitor's number.
const TARGET_INDEX: &str = "{i}";

/// The target of monitor `i`: `--target` with `{i}` replaced, or as given.
fn target_for(args: &RunArgs, base: &Url, i: u64) -> Result<Url, String> {
    match &args.target_template {
        Some(template) => Url::parse(&template.replace(TARGET_INDEX, &i.to_string()))
            .map_err(|e| format!("--target for monitor {i}: {e}")),
        None => Ok(base.clone()),
    }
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
                let bound = mock::serve(
                    SocketAddr::from(([127, 0, 0, 1], 0)),
                    mock::Options::default(),
                )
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

/// One finished check, when it started into the window and how late.
struct Sample {
    at: Duration,
    lag: Duration,
    result: CheckResult,
}

/// What a dispatched check task reports.
enum Event {
    Ran(Sample),
    /// The task for the slot due then first ran after the window closed, so
    /// it did not check.
    Late(Timestamp),
}

struct Totals {
    up: u64,
    late: u64,
    /// The earliest slot a [`Event::Late`] task was due at.
    first_late: Option<Timestamp>,
    failures: BTreeMap<String, u64>,
    lag: Samples,
    latency: Samples,
    timeline: Timeline,
}

impl Totals {
    fn new(window: Duration) -> Self {
        Self {
            up: 0,
            late: 0,
            first_late: None,
            failures: BTreeMap::new(),
            lag: Samples::default(),
            latency: Samples::default(),
            timeline: Timeline::new(window),
        }
    }

    fn add(&mut self, event: Event) {
        let sample = match event {
            Event::Ran(sample) => sample,
            Event::Late(due) => {
                self.late += 1;
                keep_earliest(&mut self.first_late, due);
                return;
            }
        };
        self.lag.push(sample.lag);
        self.latency.push(sample.result.elapsed);
        self.timeline.push(
            sample.at,
            sample.lag,
            sample.result.elapsed,
            sample.result.outcome.failure().is_some(),
        );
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
    run_traced(args).await.map(|(report, _)| report)
}

/// What a run's report leaves out: where in the window its slots were skipped.
#[derive(Debug, Clone, Copy)]
#[cfg_attr(not(test), expect(dead_code, reason = "only tests read the trace"))]
struct Trace {
    /// When the window began.
    start: Timestamp,
    /// The earliest due time of a skipped slot, if any was skipped.
    first_skipped: Option<Timestamp>,
}

fn keep_earliest(earliest: &mut Option<Timestamp>, ts: Timestamp) {
    *earliest = Some(earliest.map_or(ts, |e| e.min(ts)));
}

/// [`run`], also returning its [`Trace`].
async fn run_traced(args: RunArgs) -> Result<(Value, Trace), String> {
    let (target, target_label) = match (&args.target, &args.target_template) {
        (Some(_), Some(template)) => (args.target.clone().unwrap(), template.clone()),
        (Some(url), None) => (url.clone(), url.to_string()),
        (None, _) => {
            let addr = spawn_mock()?;
            let url = Url::parse(&format!("http://{addr}/")).map_err(|e| e.to_string())?;
            (url, "in-process mock".to_owned())
        }
    };
    // A TCP check only connects, so it never handshakes even on https.
    let tls = target.scheme() == "https" && !matches!(args.kind, Kind::Tcp);
    let shared = make_check(args.kind, target.clone())?;
    let monitors: Arc<Vec<Monitor>> = Arc::new(
        (0..args.monitors)
            .map(|i| {
                let check = if args.target_template.is_some() {
                    make_check(args.kind, target_for(&args, &target, i)?)?
                } else {
                    shared.clone()
                };
                Ok(Monitor {
                    id: MonitorId(i),
                    name: format!("bench-{i}"),
                    check,
                    interval: args.interval,
                    timeout: args.timeout,
                    failure_threshold: NonZeroU32::MIN,
                    paused: false,
                })
            })
            .collect::<Result<_, String>>()?,
    );
    if let Some(m) = monitors.first() {
        m.validate().map_err(|e| e.to_string())?;
    }
    let mut config = Config::new(LocationId(0), Network::Any);
    if let Some(path) = &args.ca_cert {
        let der = std::fs::read(path).map_err(|e| format!("--ca-cert {}: {e}", path.display()))?;
        config.extra_root_certs.push(der);
    }
    let checker = Checker::new(config).map_err(|e| e.to_string())?;

    let (tx, mut rx) = mpsc::unbounded_channel::<Event>();
    let span = args.duration;
    let collector = tokio::spawn(async move {
        let mut totals = Totals::new(span);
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
    let mut first_skipped = None;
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
            keep_earliest(&mut first_skipped, due);
            skipped_slots += slots_before(due, end, step);
            for Reverse((due, _)) in queue.drain() {
                if due < end {
                    keep_earliest(&mut first_skipped, due);
                    skipped_slots += slots_before(due, end, step);
                }
            }
            break;
        }
        let (checker, all, tx) = (checker.clone(), monitors.clone(), tx.clone());
        tokio::spawn(async move {
            let Some(lag) = admit(clock, due, end) else {
                drop(permit);
                let _ = tx.send(Event::Late(due));
                return;
            };
            // When it started, from the same clock read as `lag`.
            let at = (clock.at(due) + lag).saturating_duration_since(clock.origin);
            let result = checker.check(&all[i], clock.now()).await;
            drop(permit);
            let _ = tx.send(Event::Ran(Sample { at, lag, result }));
        });
        let next = next_due(monitors[i].id, args.interval, due, clock.now());
        let missed_from = due.saturating_add(args.interval.duration());
        let missed = slots_before(missed_from, next.min(end), step);
        if missed > 0 {
            keep_earliest(&mut first_skipped, missed_from);
        }
        skipped_slots += missed;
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
    if let Some(due) = totals.first_late {
        keep_earliest(&mut first_skipped, due);
    }
    let round = |x: f64| (x * 100.0).round() / 100.0;

    let report = json!({
        "config": {
            "monitors": args.monitors,
            "interval_s": args.interval.as_secs(),
            "duration_s": args.duration.as_secs(),
            "concurrency": args.concurrency,
            "timeout_ms": millis(args.timeout),
            "check": format!("{:?}", args.kind).to_lowercase(),
            "target": target_label,
            "distinct_targets": args.target_template.is_some(),
            "tls": tls,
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
        "timeline": totals.timeline.summary(),
        "cpu_s": cpu.map(round),
        "cpu_percent_of_one_core": cpu.map(|c| round(c / wall * 100.0)),
        "peak_rss_mib": proc::peak_rss_mib().map(round),
    });
    let trace = Trace {
        start: clock.start,
        first_skipped,
    };
    Ok((report, trace))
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct MockArgs {
    listen: SocketAddr,
    delay: Duration,
    /// Names for the TLS certificate; empty serves plain HTTP.
    tls_names: Vec<String>,
    cert_out: Option<PathBuf>,
    chain: Option<mock::Chain>,
}

fn parse_mock(args: &[String]) -> Result<MockArgs, String> {
    let mut mock = MockArgs {
        listen: SocketAddr::from(([0, 0, 0, 0], 8080)),
        delay: Duration::ZERO,
        tls_names: Vec::new(),
        cert_out: None,
        chain: None,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        match (flag.as_str(), it.next()) {
            ("--listen", Some(addr)) => {
                mock.listen = addr.parse().map_err(|e| format!("--listen: {e}"))?;
            }
            ("--delay-ms", Some(ms)) => {
                let ms = ms
                    .parse::<u64>()
                    .ok()
                    .filter(|&ms| ms <= 60_000)
                    .ok_or("--delay-ms must be between 0 and 60000")?;
                mock.delay = Duration::from_millis(ms);
            }
            ("--tls-name", Some(name)) => mock.tls_names.push(name.clone()),
            ("--cert-out", Some(path)) => mock.cert_out = Some(PathBuf::from(path)),
            ("--tls-chain", Some(name)) => {
                mock.chain = Some(
                    mock::Chain::parse(name)
                        .ok_or(format!("--tls-chain must be {}", mock::Chain::NAMES))?,
                );
            }
            _ => return Err(format!("unknown option {flag}")),
        }
    }
    // A certificate nobody can read is one no checker can trust.
    if mock.tls_names.is_empty() != mock.cert_out.is_none() {
        return Err("--tls-name and --cert-out go together".into());
    }
    if mock.chain.is_some() && mock.tls_names.is_empty() {
        return Err("--tls-chain needs --tls-name and --cert-out".into());
    }
    Ok(mock)
}

async fn serve_mock(args: MockArgs) -> Result<(), String> {
    let mut options = mock::Options {
        delay: args.delay,
        tls: None,
    };
    let mut cert = None;
    let chain = args.chain.unwrap_or(mock::Chain::Ecdsa);
    if args.cert_out.is_some() {
        let (config, der) = mock::tls_config(chain, args.tls_names.clone())?;
        options.tls = Some(config);
        cert = Some(der);
    }
    let scheme = if options.tls.is_some() {
        "https"
    } else {
        "http"
    };
    let bound = mock::serve(args.listen, options)
        .await
        .map_err(|e| e.to_string())?;
    // Written only once the port is ours, so a second mock that fails to
    // bind cannot replace the certificate of the one already serving.
    if let (Some(path), Some(der)) = (&args.cert_out, &cert) {
        std::fs::write(path, der).map_err(|e| format!("--cert-out {}: {e}", path.display()))?;
    }
    let chain = if cert.is_some() {
        format!(" with the {} chain", chain.name())
    } else {
        String::new()
    };
    eprintln!(
        "mock target listening on {scheme}://{bound}/{chain}, answering after {} ms",
        args.delay.as_millis()
    );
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
        Some("mock") => match parse_mock(&args[1..]) {
            Ok(mock_args) => serve_mock(mock_args).await,
            Err(e) => Err(format!("{e}\n{USAGE}")),
        },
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
            "https://10.0.0.5:8080/",
            "--ca-cert",
            "/tmp/mock.der",
        ]))
        .unwrap();
        assert_eq!(run.monitors, 50);
        assert_eq!(run.interval.as_secs(), 30);
        assert_eq!(run.kind, Kind::Json);
        assert_eq!(run.target.unwrap().as_str(), "https://10.0.0.5:8080/");
        assert_eq!(run.ca_cert, Some(PathBuf::from("/tmp/mock.der")));
        assert!(parse_run(&strings(&["--interval", "5"])).is_err());
        assert!(parse_run(&strings(&["--concurrency", "0"])).is_err());
        assert!(parse_run(&strings(&["--duration", "0"])).is_err());
        assert!(parse_run(&strings(&["--duration", "604801"])).is_err());
        assert!(parse_run(&strings(&["--duration", "18446744073709551615"])).is_err());
        assert!(parse_run(&strings(&["--duration", "604800"])).is_ok());
        assert!(parse_run(&strings(&["--monitors"])).is_err());
        assert!(parse_run(&strings(&["--bogus", "1"])).is_err());
    }

    /// The last stretch of a window, in which a slot can miss the window's
    /// end only because the scheduler's timer woke late. Windows wakes timers
    /// on a 15.6 ms tick, and a loaded CI runner can be later still.
    const EDGE: Duration = Duration::from_millis(50);

    /// Checks that a run with capacity to spare skipped no slot, except ones
    /// due within [`EDGE`] of the window's end. Such a slot can wake after
    /// the window closes. The bench counts it as skipped, as it should; the
    /// tests let it go.
    fn assert_skips_only_at_the_edge(report: &Value, trace: Trace, duration: Duration) {
        let end = trace.start.saturating_add(duration);
        if let Some(first) = trace.first_skipped {
            assert!(
                end.duration_since(first).is_some_and(|d| d <= EDGE),
                "skipped a slot {:?} before the end: {report:#}",
                end.duration_since(first),
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn short_run_against_the_mock() {
        // 400 monitors on a 20 s grid: about 20 fall due per second.
        for kind in [Kind::Http, Kind::Json, Kind::Tcp] {
            let args = RunArgs {
                monitors: 400,
                interval: Interval::from_secs(20).unwrap(),
                duration: Duration::from_secs(2),
                concurrency: 32,
                timeout: Duration::from_secs(5),
                kind,
                target: None,
                target_template: None,
                ca_cert: None,
            };
            let (report, trace) = run_traced(args.clone()).await.unwrap();
            let checks = &report["checks"];
            let n = |key: &str| checks[key].as_u64().unwrap();
            assert!(n("started") > 5, "{report:#}");
            assert_eq!(
                n("scheduled"),
                n("started") + n("skipped_slots"),
                "{report:#}"
            );
            assert_eq!(n("started"), n("completed"), "{report:#}");
            assert_eq!(n("started"), n("up"), "{report:#}");
            assert_skips_only_at_the_edge(&report, trace, args.duration);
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
        let (report, trace) = run_traced(RunArgs {
            monitors: 400,
            interval: Interval::from_secs(20).unwrap(),
            duration: Duration::from_secs(1),
            concurrency: 1,
            timeout: Duration::from_secs(5),
            kind: Kind::Http,
            target: Some(slow_target(Duration::from_millis(350)).await),
            target_template: None,
            ca_cert: None,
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
        // The backlog builds well before the window's end, and the trace
        // says so, which is what lets the short run tell such skips from
        // those at the window's edge.
        let end = trace.start.saturating_add(Duration::from_secs(1));
        let first = trace.first_skipped.expect("a skipped slot");
        assert!(
            end.duration_since(first).is_some_and(|d| d > EDGE),
            "first skip {first:?}, window end {end:?}: {report:#}",
        );
        // Nothing starts after the window, so the run ends within one check
        // of it.
        assert!(report["wall_s"].as_f64().unwrap() < 1.5, "{report:#}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn rates_are_per_second_of_the_window() {
        let args = RunArgs {
            monitors: 1,
            interval: Interval::from_secs(20).unwrap(),
            duration: Duration::from_secs(2),
            concurrency: 1,
            timeout: Duration::from_secs(5),
            kind: Kind::Http,
            target: None,
            target_template: None,
            ca_cert: None,
        };
        let (report, trace) = run_traced(args.clone()).await.unwrap();
        let n = |key: &str| report["checks"][key].as_u64().unwrap();
        assert!(n("scheduled") <= 1, "{report:#}");
        assert_eq!(
            n("scheduled"),
            n("started") + n("skipped_slots"),
            "{report:#}"
        );
        assert_skips_only_at_the_edge(&report, trace, args.duration);
        let rate = |key: &str| report[key].as_f64().unwrap();
        assert_eq!(
            rate("scheduled_per_s"),
            n("scheduled") as f64 / 2.0,
            "{report:#}"
        );
        assert_eq!(
            rate("started_per_s"),
            n("started") as f64 / 2.0,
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

    #[test]
    fn parses_mock_options() {
        let mock = parse_mock(&strings(&[
            "--listen",
            "0.0.0.0:8443",
            "--delay-ms",
            "200",
            "--tls-name",
            "10.0.0.5",
            "--tls-name",
            "mock.internal",
            "--cert-out",
            "/tmp/mock.der",
        ]))
        .unwrap();
        assert_eq!(mock.listen, SocketAddr::from(([0, 0, 0, 0], 8443)));
        assert_eq!(mock.delay, Duration::from_millis(200));
        assert_eq!(mock.tls_names, ["10.0.0.5", "mock.internal"]);
        assert_eq!(mock.cert_out, Some(PathBuf::from("/tmp/mock.der")));
        assert_eq!(mock.chain, None);
        let rsa = parse_mock(&strings(&[
            "--tls-name",
            "x",
            "--cert-out",
            "/tmp/x",
            "--tls-chain",
            "rsa",
        ]))
        .unwrap();
        assert_eq!(rsa.chain, Some(mock::Chain::Rsa));
        assert!(parse_mock(&strings(&["--tls-chain", "rsa"])).is_err());
        assert!(
            parse_mock(&strings(&[
                "--tls-name",
                "x",
                "--cert-out",
                "/tmp/x",
                "--tls-chain",
                "dsa"
            ]))
            .is_err()
        );
        let plain = parse_mock(&[]).unwrap();
        assert!(plain.tls_names.is_empty() && plain.delay.is_zero());
        assert!(parse_mock(&strings(&["--tls-name", "x"])).is_err());
        assert!(parse_mock(&strings(&["--cert-out", "/tmp/x"])).is_err());
        assert!(parse_mock(&strings(&["--delay-ms", "60001"])).is_err());
        assert!(parse_mock(&strings(&["--delay-ms", "-1"])).is_err());
        assert!(parse_mock(&strings(&["--bogus", "1"])).is_err());
    }

    /// Starts the mock on 127.0.0.1 over TLS with `delay`, writes its
    /// certificate to a temporary file, and returns its URL and that file.
    async fn tls_mock(delay: Duration) -> (Url, PathBuf) {
        tls_mock_with(mock::Chain::Ecdsa, delay).await
    }

    async fn tls_mock_with(chain: mock::Chain, delay: Duration) -> (Url, PathBuf) {
        let (config, der) = mock::tls_config(chain, vec!["127.0.0.1".to_owned()]).unwrap();
        let addr = mock::serve(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            mock::Options {
                delay,
                tls: Some(config),
            },
        )
        .await
        .unwrap();
        let path = std::env::temp_dir().join(format!(
            "uptimeworker-bench-{}-{}-{}.der",
            std::process::id(),
            chain.name(),
            addr.port()
        ));
        std::fs::write(&path, der).unwrap();
        (Url::parse(&format!("https://{addr}/")).unwrap(), path)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn short_run_against_a_tls_mock_with_latency() {
        let (target, cert) = tls_mock(Duration::from_millis(50)).await;
        let args = |ca_cert| RunArgs {
            monitors: 400,
            interval: Interval::from_secs(20).unwrap(),
            duration: Duration::from_secs(2),
            concurrency: 32,
            timeout: Duration::from_secs(5),
            kind: Kind::Json,
            target: Some(target.clone()),
            target_template: None,
            ca_cert,
        };

        let report = run(args(Some(cert.clone()))).await.unwrap();
        let checks = &report["checks"];
        assert!(checks["started"].as_u64().unwrap() > 5, "{report:#}");
        assert_eq!(checks["started"], checks["up"], "{report:#}");
        assert_eq!(report["config"]["tls"], true, "{report:#}");
        // Every check waits for the mock's delay.
        assert!(
            report["check_latency"]["p50_ms"].as_f64().unwrap() >= 50.0,
            "{report:#}"
        );

        // Without the certificate, every check fails on TLS.
        let report = run(args(None)).await.unwrap();
        let checks = &report["checks"];
        assert_eq!(checks["up"], 0, "{report:#}");
        assert_eq!(checks["failures"]["tls"], checks["started"], "{report:#}");

        let _ = std::fs::remove_file(cert);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_chain_verifies_with_only_its_root_trusted() {
        use mock::Chain;
        for chain in [Chain::Ecdsa, Chain::Rsa, Chain::SelfP256, Chain::SelfP384] {
            let (target, cert) = tls_mock_with(chain, Duration::ZERO).await;
            let report = run(RunArgs {
                monitors: 100,
                interval: Interval::from_secs(20).unwrap(),
                duration: Duration::from_secs(1),
                concurrency: 16,
                timeout: Duration::from_secs(5),
                kind: Kind::Http,
                target: Some(target),
                target_template: None,
                ca_cert: Some(cert.clone()),
            })
            .await
            .unwrap();
            let checks = &report["checks"];
            assert!(
                checks["started"].as_u64().unwrap() > 0,
                "{chain:?}: {report:#}"
            );
            assert_eq!(checks["started"], checks["up"], "{chain:?}: {report:#}");
            let _ = std::fs::remove_file(cert);
        }
    }

    #[test]
    fn a_target_template_gives_each_monitor_its_own_url() {
        let run = parse_run(&strings(&["--target", "https://m{i}.bench.test:8443/x"])).unwrap();
        assert_eq!(
            run.target.as_ref().unwrap().as_str(),
            "https://m0.bench.test:8443/x"
        );
        let base = run.target.clone().unwrap();
        assert_eq!(
            target_for(&run, &base, 42).unwrap().as_str(),
            "https://m42.bench.test:8443/x"
        );
        let plain = parse_run(&strings(&["--target", "https://a.test/"])).unwrap();
        assert!(plain.target_template.is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn short_run_with_distinct_targets_resolves_names() {
        let addr = mock::serve(
            SocketAddr::from(([127, 0, 0, 1], 0)),
            mock::Options::default(),
        )
        .await
        .unwrap();
        // localhost goes through the resolver, as a real host name does.
        let template = format!("http://localhost:{}/m{{i}}", addr.port());
        let mut args = parse_run(&strings(&[
            "--monitors",
            "200",
            "--interval",
            "20",
            "--duration",
            "1",
            "--target",
            &template,
        ]))
        .unwrap();
        args.concurrency = 16;
        let report = run(args).await.unwrap();
        let checks = &report["checks"];
        assert!(checks["started"].as_u64().unwrap() > 0, "{report:#}");
        assert_eq!(checks["started"], checks["up"], "{report:#}");
        assert_eq!(report["config"]["distinct_targets"], true, "{report:#}");
        assert_eq!(report["config"]["target"], template, "{report:#}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_missing_ca_cert_file_is_an_error() {
        let result = run(RunArgs {
            duration: Duration::from_secs(1),
            ca_cert: Some(PathBuf::from("/nonexistent/uptimeworker-bench.der")),
            ..RunArgs::default()
        })
        .await;
        assert!(result.unwrap_err().contains("--ca-cert"));
    }
}

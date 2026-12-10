//! Runs each monitor on the core schedule grid.
//!
//! Every monitor gets a task that sleeps until its next slot,
//! `phase + k * interval` as [`first_due`] and [`next_due`] define them,
//! runs one check, and hands the result on. The slots are the same as a
//! server node's for the same monitor, so an agent's results line up with
//! the rest. A semaphore caps how many checks run at once; a check that
//! waits past its next slot skips the missed ones rather than bursting.
//!
//! [`Scheduler::apply`] takes each new monitor list: tasks of removed
//! monitors stop, changed ones restart with their new settings, and added
//! ones start, all without disturbing the rest.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use uptimefish_checker::Checker;
use uptimefish_core::schedule::{first_due, next_due};
use uptimefish_core::{CheckResult, Interval, Monitor, MonitorId, Timestamp};

use crate::clock::Clock;

/// Longest single sleep. The task wakes at least this often to read the
/// clock again, so a wall-clock step delays a check by about the step
/// rather than by a whole interval.
const MAX_NAP: Duration = Duration::from_secs(60);

/// Runs one check. The [`Checker`] in production; tests use their own.
pub(crate) trait Probe: Send + Sync + 'static {
    fn check(
        &self,
        monitor: &Monitor,
        started_at: Timestamp,
    ) -> impl Future<Output = CheckResult> + Send;
}

impl Probe for Checker {
    fn check(
        &self,
        monitor: &Monitor,
        started_at: Timestamp,
    ) -> impl Future<Output = CheckResult> + Send {
        Checker::check(self, monitor, started_at)
    }
}

/// Where results go.
pub(crate) type Sink = Arc<dyn Fn(CheckResult) + Send + Sync>;

/// How the running set changed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Changes {
    pub added: usize,
    pub changed: usize,
    pub removed: usize,
}

impl Changes {
    #[cfg(test)]
    pub fn any(&self) -> bool {
        self.added + self.changed + self.removed > 0
    }
}

pub(crate) struct Scheduler<P: Probe> {
    probe: Arc<P>,
    clock: Arc<dyn Clock>,
    permits: Arc<Semaphore>,
    sink: Sink,
    running: HashMap<MonitorId, (Monitor, JoinHandle<()>)>,
}

impl<P: Probe> Scheduler<P> {
    /// Runs at most `max_concurrent` checks at once.
    pub fn new(probe: Arc<P>, clock: Arc<dyn Clock>, max_concurrent: usize, sink: Sink) -> Self {
        Self {
            probe,
            clock,
            permits: Arc::new(Semaphore::new(max_concurrent.max(1))),
            sink,
            running: HashMap::new(),
        }
    }

    /// Runs exactly `monitors` from now on, which must already be accepted
    /// (see [`crate::monitors::accept`]).
    pub fn apply(&mut self, monitors: Vec<Monitor>) -> Changes {
        let mut changes = Changes::default();
        let mut next: HashMap<MonitorId, Monitor> =
            monitors.into_iter().map(|m| (m.id, m)).collect();
        self.running
            .retain(|id, (current, task)| match next.get(id) {
                Some(monitor) if monitor == current => {
                    next.remove(id);
                    true
                }
                Some(_) => {
                    task.abort();
                    changes.changed += 1;
                    false
                }
                None => {
                    task.abort();
                    changes.removed += 1;
                    false
                }
            });
        for (id, monitor) in next {
            if !self.running.contains_key(&id) {
                changes.added += 1;
            }
            let task = tokio::spawn(run(
                monitor.clone(),
                self.probe.clone(),
                self.clock.clone(),
                self.permits.clone(),
                self.sink.clone(),
            ));
            self.running.insert(id, (monitor, task));
        }
        // Changed monitors were counted as added too.
        changes.added -= changes.changed;
        changes
    }

    /// How many monitors are running.
    pub fn len(&self) -> usize {
        self.running.len()
    }

    /// Stops every check, including any in progress.
    pub fn stop(&mut self) {
        for (_, (_, task)) in self.running.drain() {
            task.abort();
        }
    }
}

impl<P: Probe> Drop for Scheduler<P> {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn run<P: Probe>(
    monitor: Monitor,
    probe: Arc<P>,
    clock: Arc<dyn Clock>,
    permits: Arc<Semaphore>,
    sink: Sink,
) {
    let (id, interval) = (monitor.id, monitor.interval);
    let mut due = first_due(id, interval, clock.now());
    loop {
        due = wait_for(&*clock, id, interval, due).await;
        let Ok(permit) = permits.acquire().await else {
            return;
        };
        let started_at = clock.now();
        let result = probe.check(&monitor, started_at).await;
        drop(permit);
        sink(result);
        due = next_due(id, interval, due, clock.now());
    }
}

/// Sleeps until `clock` reads `due`, and returns the slot it waited for.
/// If the clock stepped back by more than an interval, waiting for `due`
/// would skip checks for that long, so the slot is worked out again.
async fn wait_for(
    clock: &dyn Clock,
    id: MonitorId,
    interval: Interval,
    mut due: Timestamp,
) -> Timestamp {
    loop {
        let now = clock.now();
        let Some(wait) = due.duration_since(now).filter(|wait| !wait.is_zero()) else {
            return due;
        };
        if wait > interval.duration() {
            due = first_due(id, interval, now);
            continue;
        }
        let nap = clock.real(wait.min(MAX_NAP)).max(Duration::from_millis(1));
        tokio::time::sleep(nap).await;
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};

    use tokio::time::Instant;
    use uptimefish_core::schedule::phase;
    use uptimefish_core::{Check, LocationId, Outcome, TcpCheck};

    use super::*;

    const START: i64 = 1_800_000_000_000;

    /// Follows Tokio's clock, which the tests pause and advance, plus an
    /// offset for wall-clock steps.
    struct TestClock {
        origin: Instant,
        step: AtomicI64,
    }

    impl TestClock {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                origin: Instant::now(),
                step: AtomicI64::new(0),
            })
        }
    }

    impl Clock for TestClock {
        fn now(&self) -> Timestamp {
            let elapsed = self.origin.elapsed().as_millis() as i64;
            Timestamp::from_unix_millis(START + elapsed + self.step.load(Ordering::SeqCst))
        }
    }

    /// Records each check and takes `busy` to run it.
    #[derive(Default)]
    struct FakeProbe {
        checks: Mutex<Vec<(MonitorId, String, Timestamp)>>,
        busy: Duration,
        running: AtomicUsize,
        most: AtomicUsize,
    }

    impl Probe for FakeProbe {
        fn check(
            &self,
            monitor: &Monitor,
            started_at: Timestamp,
        ) -> impl Future<Output = CheckResult> + Send {
            let host = match &monitor.check {
                Check::Tcp(tcp) => tcp.host.clone(),
                _ => String::new(),
            };
            self.checks
                .lock()
                .unwrap()
                .push((monitor.id, host, started_at));
            let id = monitor.id;
            async move {
                let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
                self.most.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(self.busy).await;
                self.running.fetch_sub(1, Ordering::SeqCst);
                CheckResult {
                    monitor: id,
                    location: LocationId(0),
                    started_at,
                    elapsed: self.busy,
                    outcome: Outcome::Up { status: None },
                    tls_days_remaining: None,
                }
            }
        }
    }

    fn monitor(id: u64, interval: u32, host: &str) -> Monitor {
        Monitor {
            id: MonitorId(id),
            name: format!("m{id}"),
            check: Check::Tcp(TcpCheck {
                host: host.into(),
                port: 80,
            }),
            interval: Interval::from_secs(interval).unwrap(),
            timeout: Duration::from_secs(10),
            failure_threshold: NonZeroU32::MIN,
            paused: false,
        }
    }

    struct Setup {
        probe: Arc<FakeProbe>,
        clock: Arc<TestClock>,
        scheduler: Scheduler<FakeProbe>,
        results: Arc<Mutex<Vec<CheckResult>>>,
    }

    fn setup(busy: Duration, max_concurrent: usize) -> Setup {
        let probe = Arc::new(FakeProbe {
            busy,
            ..FakeProbe::default()
        });
        let clock = TestClock::new();
        let results = Arc::new(Mutex::new(Vec::new()));
        let sink_results = results.clone();
        let scheduler = Scheduler::new(
            probe.clone(),
            clock.clone(),
            max_concurrent,
            Arc::new(move |result| sink_results.lock().unwrap().push(result)),
        );
        Setup {
            probe,
            clock,
            scheduler,
            results,
        }
    }

    fn checks_of(probe: &FakeProbe, id: u64) -> Vec<Timestamp> {
        probe
            .checks
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _, _)| m.0 == id)
            .map(|(_, _, at)| *at)
            .collect()
    }

    fn on_grid(id: u64, interval: u32, at: Timestamp) -> bool {
        let interval = Interval::from_secs(interval).unwrap();
        let phase = phase(MonitorId(id), interval).as_millis() as i64;
        (at.as_unix_millis() - phase) % (i64::from(interval.as_secs()) * 1000) == 0
    }

    #[tokio::test(start_paused = true)]
    async fn checks_run_on_the_grid() {
        let mut s = setup(Duration::from_millis(5), 8);
        let changes = s
            .scheduler
            .apply(vec![monitor(7, 20, "a"), monitor(8, 60, "b")]);
        assert_eq!(
            changes,
            Changes {
                added: 2,
                changed: 0,
                removed: 0
            }
        );
        tokio::time::sleep(Duration::from_secs(120)).await;
        let seven = checks_of(&s.probe, 7);
        assert_eq!(seven.len(), 6, "{seven:?}");
        assert!(seven.iter().all(|at| on_grid(7, 20, *at)), "{seven:?}");
        for pair in seven.windows(2) {
            assert_eq!(pair[1].as_unix_millis() - pair[0].as_unix_millis(), 20_000);
        }
        let eight = checks_of(&s.probe, 8);
        assert_eq!(eight.len(), 2, "{eight:?}");
        assert!(eight.iter().all(|at| on_grid(8, 60, *at)));
        assert_eq!(s.results.lock().unwrap().len(), 8);
    }

    #[tokio::test(start_paused = true)]
    async fn added_changed_and_removed_monitors_apply_at_once() {
        let mut s = setup(Duration::from_millis(5), 8);
        s.scheduler
            .apply(vec![monitor(1, 20, "a"), monitor(2, 20, "b")]);
        tokio::time::sleep(Duration::from_secs(40)).await;
        assert_eq!(checks_of(&s.probe, 1).len(), 2);
        assert_eq!(checks_of(&s.probe, 2).len(), 2);

        // The same list changes nothing.
        let same = s
            .scheduler
            .apply(vec![monitor(2, 20, "b"), monitor(1, 20, "a")]);
        assert!(!same.any());

        let changes = s.scheduler.apply(vec![
            monitor(1, 30, "a2"), // changed
            monitor(3, 20, "c"),  // added
        ]);
        assert_eq!(
            changes,
            Changes {
                added: 1,
                changed: 1,
                removed: 1
            }
        );
        assert_eq!(s.scheduler.len(), 2);
        let mark = s.clock.now();
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(checks_of(&s.probe, 2).len(), 2, "removed: no more checks");
        assert_eq!(checks_of(&s.probe, 3).len(), 3);
        let one: Vec<_> = s
            .probe
            .checks
            .lock()
            .unwrap()
            .iter()
            .filter(|(m, _, at)| m.0 == 1 && *at >= mark)
            .map(|(_, host, at)| (host.clone(), *at))
            .collect();
        assert_eq!(one.len(), 2, "{one:?}");
        assert!(
            one.iter()
                .all(|(host, at)| host == "a2" && on_grid(1, 30, *at))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn concurrency_is_capped_and_late_checks_skip_slots() {
        // Ten monitors whose checks take 15 s of every 20, with room for
        // three at a time.
        let mut s = setup(Duration::from_secs(15), 3);
        s.scheduler
            .apply((1..=10).map(|id| monitor(id, 20, "x")).collect());
        tokio::time::sleep(Duration::from_secs(200)).await;
        assert_eq!(s.probe.most.load(Ordering::SeqCst), 3);
        for id in 1..=10 {
            let checks = checks_of(&s.probe, id);
            assert!(!checks.is_empty(), "monitor {id} starved");
            // Each one started late, but no two closer than an interval:
            // missed slots are skipped, not caught up.
            for pair in checks.windows(2) {
                assert!(
                    pair[1].as_unix_millis() - pair[0].as_unix_millis() >= 20_000,
                    "{checks:?}"
                );
            }
        }
        // About 200 s * 3 lanes / 15 s per check.
        let total = s.probe.checks.lock().unwrap().len();
        assert!((36..=42).contains(&total), "{total}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_wall_clock_step_back_does_not_stall_a_monitor() {
        let mut s = setup(Duration::from_millis(5), 8);
        s.scheduler.apply(vec![monitor(4, 20, "a")]);
        tokio::time::sleep(Duration::from_secs(25)).await;
        let before = checks_of(&s.probe, 4).len();
        assert!(before >= 1);
        s.clock.step.store(-3_600_000, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(120)).await;
        let checks = checks_of(&s.probe, 4);
        assert!(checks.len() >= before + 5, "{checks:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn stopping_ends_every_task() {
        let mut s = setup(Duration::from_secs(1), 8);
        s.scheduler.apply(vec![monitor(1, 20, "a")]);
        s.scheduler.stop();
        assert_eq!(s.scheduler.len(), 0);
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert!(s.probe.checks.lock().unwrap().is_empty());
    }
}

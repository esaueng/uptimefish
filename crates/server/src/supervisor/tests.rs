//! The supervisor against a witness state the test sets and fake engines,
//! under Tokio's paused clock.

use std::sync::Mutex;
use std::time::Duration;

use tokio::task::JoinHandle;
use uptimefish_storage::StorageError;

use super::*;
use crate::witness::{Lease, Role};

const SEC: Duration = Duration::from_secs(1);

/// What the fake engines did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Log {
    starts: usize,
    /// Engines started and not yet stopped.
    live: usize,
    max_live: usize,
    graceful: usize,
    abandoned: usize,
}

/// Engines that run until told to stop, and take a while to stop: as long
/// as `graceful` for a graceful stop, which an abandon cuts short, and
/// `abandoning` for an abandon.
#[derive(Clone)]
struct Fake {
    log: Arc<Mutex<Log>>,
    graceful: Duration,
    abandoning: Duration,
    /// The next engine fails as it starts.
    fail: Arc<AtomicBool>,
}

impl Fake {
    fn new() -> Self {
        Self {
            log: Arc::default(),
            graceful: 5 * SEC,
            abandoning: Duration::ZERO,
            fail: Arc::default(),
        }
    }

    fn log(&self) -> Log {
        self.log.lock().unwrap().clone()
    }
}

impl Engines for Fake {
    fn start(&mut self, shutdown: CancellationToken, abandon: CancellationToken) -> Run {
        {
            let mut log = self.log.lock().unwrap();
            log.starts += 1;
            log.live += 1;
            log.max_live = log.max_live.max(log.live);
        }
        let (log, graceful, abandoning) = (self.log.clone(), self.graceful, self.abandoning);
        let fail = self.fail.swap(false, Ordering::SeqCst);
        Box::pin(async move {
            let abandoned = if fail {
                false
            } else {
                tokio::select! {
                    () = shutdown.cancelled() => tokio::select! {
                        () = tokio::time::sleep(graceful) => false,
                        () = abandon.cancelled() => true,
                    },
                    () = abandon.cancelled() => true,
                }
            };
            if abandoned {
                tokio::time::sleep(abandoning).await;
            }
            let mut log = log.lock().unwrap();
            log.live -= 1;
            if abandoned {
                log.abandoned += 1;
            } else {
                log.graceful += 1;
            }
            if fail {
                return Err(EngineError::Startup(StorageError::NotFound));
            }
            Ok(())
        })
    }
}

struct Harness {
    fake: Fake,
    witness: watch::Sender<WitnessState>,
    running: Arc<AtomicBool>,
    shutdown: CancellationToken,
    task: JoinHandle<Result<(), EngineError>>,
}

impl Harness {
    fn start(fake: Fake) -> Self {
        let (witness, state) = watch::channel(WitnessState::START);
        let running = Arc::new(AtomicBool::new(false));
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(supervise(
            state,
            fake.clone(),
            running.clone(),
            shutdown.clone(),
        ));
        Self {
            fake,
            witness,
            running,
            shutdown,
            task,
        }
    }

    fn set(&self, state: WitnessState) {
        self.witness.send_replace(state);
    }

    fn running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    fn log(&self) -> Log {
        self.fake.log()
    }

    fn role(&self) -> Role {
        self.witness.borrow().role(Instant::now())
    }
}

/// Lets the supervisor and its engine act on what changed.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(1)).await;
}

/// A grant whose deadline is `for_` from now, as the witness client
/// publishes it after a `200`.
fn granted(epoch: u64, for_: Duration) -> WitnessState {
    WitnessState {
        lease: Lease::Held {
            epoch,
            until: Instant::now() + for_,
        },
        reachable: Some(true),
        takeover_at: None,
    }
}

/// After a `409`.
fn refused() -> WitnessState {
    WitnessState {
        lease: Lease::NotHeld,
        reachable: Some(true),
        takeover_at: None,
    }
}

/// `state` after a request that got no definite answer, the first of its
/// run having started `since` ago.
fn unreachable(state: WitnessState, since: Duration) -> WitnessState {
    WitnessState {
        reachable: Some(false),
        takeover_at: Some(Instant::now() - since + crate::witness::TAKEOVER_AFTER),
        ..state
    }
}

#[tokio::test(start_paused = true)]
async fn no_engine_runs_before_a_grant() {
    let h = Harness::start(Fake::new());
    tokio::time::sleep(60 * SEC).await;
    assert_eq!(h.log().starts, 0);
    assert!(!h.running());
    // A refusal keeps it that way.
    h.set(refused());
    tokio::time::sleep(600 * SEC).await;
    assert_eq!(h.log().starts, 0);
    // Shutdown while passive returns at once.
    let stopping = Instant::now();
    h.shutdown.cancel();
    h.task.await.unwrap().unwrap();
    assert_eq!(Instant::now(), stopping);
}

#[tokio::test(start_paused = true)]
async fn a_grant_starts_the_engine_at_once_and_a_conflict_stops_it_at_once() {
    let h = Harness::start(Fake::new());
    settle().await;
    let granted_at = Instant::now();
    h.set(granted(1, 55 * SEC));
    settle().await;
    assert_eq!(h.log().starts, 1);
    assert!(h.running());
    assert!(Instant::now() - granted_at <= Duration::from_millis(1));

    // Renewals keep it running past the first deadline.
    for _ in 0..5 {
        tokio::time::sleep(20 * SEC).await;
        h.set(granted(1, 55 * SEC));
    }
    settle().await;
    assert_eq!(h.log().starts, 1);
    assert!(h.running());

    let refused_at = Instant::now();
    h.set(refused());
    settle().await;
    let log = h.log();
    assert_eq!(
        (log.live, log.abandoned, log.graceful),
        (0, 1, 0),
        "{log:?}"
    );
    assert!(!h.running());
    assert!(Instant::now() - refused_at <= Duration::from_millis(1));
    tokio::time::sleep(600 * SEC).await;
    assert_eq!(h.log().starts, 1);
    h.shutdown.cancel();
    h.task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_deadline_passing_without_a_renewal_stops_the_engine() {
    let h = Harness::start(Fake::new());
    h.set(granted(1, 55 * SEC));
    tokio::time::sleep(55 * SEC - Duration::from_millis(2)).await;
    assert!(h.running());
    assert_eq!(h.log().live, 1);
    tokio::time::sleep(Duration::from_millis(3)).await;
    let log = h.log();
    assert_eq!((log.live, log.abandoned), (0, 1), "{log:?}");
    assert!(!h.running());
    h.shutdown.cancel();
    h.task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_regrant_starts_a_new_engine() {
    let h = Harness::start(Fake::new());
    h.set(granted(1, 55 * SEC));
    settle().await;
    h.set(refused());
    tokio::time::sleep(30 * SEC).await;
    assert!(!h.running());
    h.set(granted(2, 55 * SEC));
    settle().await;
    let log = h.log();
    assert_eq!((log.starts, log.live, log.max_live), (2, 1, 1), "{log:?}");
    assert!(h.running());
    h.shutdown.cancel();
    let log = h.fake.clone();
    h.task.await.unwrap().unwrap();
    let log = log.log();
    assert_eq!(
        (log.abandoned, log.graceful, log.live),
        (1, 1, 0),
        "{log:?}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_grant_during_a_stop_never_runs_two_engines() {
    let mut fake = Fake::new();
    // An abandoned engine still takes a while to wind down.
    fake.abandoning = 5 * SEC;
    let h = Harness::start(fake);
    h.set(granted(1, 55 * SEC));
    settle().await;
    h.set(refused());
    tokio::time::sleep(SEC).await;
    // The lease comes back while the first engine is still stopping.
    h.set(granted(2, 55 * SEC));
    tokio::time::sleep(SEC).await;
    let log = h.log();
    assert_eq!((log.starts, log.live), (1, 1), "{log:?}");
    // Only once it has stopped does the next one start.
    tokio::time::sleep(3 * SEC + Duration::from_millis(1)).await;
    let log = h.log();
    assert_eq!(
        (log.starts, log.live, log.max_live, log.abandoned),
        (2, 1, 1, 1),
        "{log:?}"
    );
    assert!(h.running());
    h.shutdown.cancel();
    h.task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_lease_regained_and_lost_again_during_a_stop_starts_nothing() {
    let mut fake = Fake::new();
    fake.abandoning = 5 * SEC;
    let h = Harness::start(fake);
    h.set(granted(1, 55 * SEC));
    settle().await;
    h.set(refused());
    settle().await;
    h.set(granted(2, 55 * SEC));
    settle().await;
    h.set(refused());
    tokio::time::sleep(10 * SEC).await;
    let log = h.log();
    assert_eq!((log.starts, log.live), (1, 0), "{log:?}");
    h.shutdown.cancel();
    h.task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn shutdown_stops_the_engine_gracefully_unless_the_lease_is_lost_meanwhile() {
    let h = Harness::start(Fake::new());
    h.set(granted(1, 55 * SEC));
    settle().await;
    let stopping = Instant::now();
    h.shutdown.cancel();
    let fake = h.fake.clone();
    h.task.await.unwrap().unwrap();
    assert_eq!(Instant::now() - stopping, 5 * SEC);
    let log = fake.log();
    assert_eq!(
        (log.graceful, log.abandoned, log.live),
        (1, 0, 0),
        "{log:?}"
    );

    // The lease lost during the graceful stop cuts it short.
    let h = Harness::start(Fake::new());
    h.set(granted(1, 55 * SEC));
    settle().await;
    let stopping = Instant::now();
    h.shutdown.cancel();
    tokio::time::sleep(SEC).await;
    h.set(refused());
    let fake = h.fake.clone();
    h.task.await.unwrap().unwrap();
    assert!(Instant::now() - stopping <= SEC + Duration::from_millis(1));
    let log = fake.log();
    assert_eq!(
        (log.graceful, log.abandoned, log.live),
        (0, 1, 0),
        "{log:?}"
    );
}

/// Rule 5: a node that held the lease at its last answer keeps checking
/// while the witness cannot be reached, past its deadline, until a
/// definite answer.
#[tokio::test(start_paused = true)]
async fn a_holder_stays_active_while_the_witness_is_unreachable() {
    let h = Harness::start(Fake::new());
    let grant = granted(1, 55 * SEC);
    h.set(grant);
    tokio::time::sleep(20 * SEC).await;
    // The renewal fails, and so does every request after it.
    h.set(unreachable(grant, Duration::ZERO));
    tokio::time::sleep(60 * SEC).await;
    assert_eq!(h.role(), Role::ActiveWithoutLease);
    tokio::time::sleep(600 * SEC).await;
    let log = h.log();
    assert_eq!((log.starts, log.live, log.abandoned), (1, 1, 0), "{log:?}");
    assert!(h.running());
    // Its first definite answer is a refusal: it stops.
    h.set(refused());
    settle().await;
    assert_eq!(h.log().abandoned, 1);
    assert!(!h.running());
    h.shutdown.cancel();
    h.task.await.unwrap().unwrap();
}

/// Rule 5 with no peer: a node that did not hold the lease, whether it
/// never had an answer or was refused, starts once the witness has been
/// unreachable for two minutes, keeps running when the witness grants it
/// the lease, and stops at its first `409`.
#[tokio::test(start_paused = true)]
async fn a_node_without_the_lease_takes_over_after_two_minutes_unreachable() {
    for before in [WitnessState::START, refused()] {
        let h = Harness::start(Fake::new());
        h.set(before);
        settle().await;
        // The first request without an answer started now.
        h.set(unreachable(before, Duration::ZERO));
        tokio::time::sleep(120 * SEC - Duration::from_millis(2)).await;
        assert_eq!(h.log().starts, 0, "{before:?}");
        // Later requests fail too; the run of failures is unbroken.
        let same = *h.witness.borrow();
        h.set(same);
        tokio::time::sleep(Duration::from_millis(3)).await;
        assert_eq!(h.log().starts, 1, "{before:?}");
        assert!(h.running());
        assert_eq!(h.role(), Role::ActiveWithoutLease);
        tokio::time::sleep(600 * SEC).await;
        assert_eq!(h.log().live, 1);

        // The witness answers with a grant: the same engine runs on.
        h.set(granted(4, 55 * SEC));
        settle().await;
        assert_eq!((h.log().starts, h.log().live), (1, 1));
        // Unreachable again while holding, then a refusal: it stops.
        h.set(unreachable(granted(4, 55 * SEC), Duration::ZERO));
        tokio::time::sleep(300 * SEC).await;
        assert_eq!(h.log().live, 1);
        h.set(refused());
        settle().await;
        let log = h.log();
        assert_eq!((log.starts, log.live, log.abandoned), (1, 0, 1), "{log:?}");
        h.shutdown.cancel();
        h.task.await.unwrap().unwrap();
    }
}

#[tokio::test(start_paused = true)]
async fn a_node_active_without_the_lease_stops_at_its_first_conflict() {
    let h = Harness::start(Fake::new());
    h.set(unreachable(WitnessState::START, 121 * SEC));
    settle().await;
    assert!(h.running());
    h.set(refused());
    settle().await;
    assert!(!h.running());
    assert_eq!(h.log().abandoned, 1);
    h.shutdown.cancel();
    h.task.await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn an_engine_that_fails_ends_the_supervisor_with_its_error() {
    let fake = Fake::new();
    fake.fail.store(true, Ordering::SeqCst);
    let h = Harness::start(fake);
    h.set(granted(1, 55 * SEC));
    let result = h.task.await.unwrap();
    assert!(matches!(result, Err(EngineError::Startup(_))), "{result:?}");
    assert!(!h.running.load(Ordering::Relaxed));
}

/// The gate deliveries ask follows the role, deadline included.
#[tokio::test(start_paused = true)]
async fn the_alert_gate_follows_the_lease() {
    let (tx, rx) = watch::channel(WitnessState::START);
    let gate = LeaseGate(rx);
    assert!(!gate.may_send(), "starting");
    tx.send_replace(granted(1, 55 * SEC));
    assert!(gate.may_send());
    tokio::time::sleep(55 * SEC).await;
    assert!(
        !gate.may_send(),
        "past the deadline, with the witness reachable"
    );
    tx.send_replace(unreachable(granted(1, Duration::ZERO), Duration::ZERO));
    assert!(gate.may_send(), "rule 5, as the holder");
    tx.send_replace(refused());
    assert!(!gate.may_send());
    tx.send_replace(unreachable(refused(), 119 * SEC));
    assert!(!gate.may_send(), "rule 5, before two minutes");
    tx.send_replace(unreachable(refused(), 120 * SEC));
    assert!(gate.may_send(), "rule 5, after two minutes");
}

//! The supervisor against a witness state the test sets and fake engines,
//! under Tokio's paused clock.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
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
    standby_starts: usize,
    /// Engines started that have not stopped checking.
    checking: usize,
    max_checking: usize,
    /// Engines whose run has not ended: checking or still delivering.
    running: usize,
    graceful: usize,
    handed_over: usize,
    /// The epoch each engine started under, in order.
    epochs: Vec<Option<u64>>,
}

/// Engines that check until told to stop, then take a while to stop: as
/// long as `graceful` for a shutdown, or `finishing` for a hand-over, after
/// which they deliver for `delivering` more, cut off `graceful` after a
/// shutdown.
#[derive(Clone)]
struct Fake {
    signal: Option<Signal>,
    log: Arc<Mutex<Log>>,
    graceful: Duration,
    finishing: Duration,
    delivering: Duration,
    /// Engines load until stopped or handed over, never scheduling.
    stuck_loading: Arc<AtomicBool>,
    /// The next engine fails as it starts.
    fail: Arc<AtomicBool>,
    backend_down: Arc<AtomicBool>,
}

impl Fake {
    fn new() -> Self {
        Self {
            signal: None,
            log: Arc::default(),
            graceful: 5 * SEC,
            finishing: Duration::ZERO,
            delivering: Duration::ZERO,
            stuck_loading: Arc::default(),
            fail: Arc::default(),
            backend_down: Arc::default(),
        }
    }

    fn log(&self) -> Log {
        self.log.lock().unwrap().clone()
    }
}

impl Engines for Fake {
    fn signal(&self) -> Option<Signal> {
        self.signal.clone()
    }
    fn start(
        &mut self,
        shutdown: CancellationToken,
        hand_over: CancellationToken,
        epoch: Option<u64>,
        degraded: bool,
    ) -> Started {
        {
            let mut log = self.log.lock().unwrap();
            log.epochs.push(epoch);
            log.starts += 1;
            log.standby_starts += usize::from(degraded);
            log.checking += 1;
            log.running += 1;
            log.max_checking = log.max_checking.max(log.checking);
        }
        let (log, graceful, finishing, delivering) = (
            self.log.clone(),
            self.graceful,
            self.finishing,
            self.delivering,
        );
        let unavailable = self.backend_down.load(Ordering::SeqCst);
        let fail = self.fail.swap(false, Ordering::SeqCst);
        let stuck_loading = self.stuck_loading.load(Ordering::SeqCst);
        let checks_stopped = CancellationToken::new();
        let stopped = checks_stopped.clone();
        let run = Box::pin(async move {
            let handed_over = if fail || unavailable {
                false
            } else if stuck_loading {
                tokio::select! {
                    () = shutdown.cancelled() => false,
                    () = hand_over.cancelled() => true,
                }
            } else {
                let handed_over = tokio::select! {
                    () = shutdown.cancelled() => false,
                    () = hand_over.cancelled() => true,
                };
                let wait = if handed_over { finishing } else { graceful };
                tokio::time::sleep(wait).await;
                handed_over
            };
            {
                let mut log = log.lock().unwrap();
                log.checking -= 1;
                if handed_over {
                    log.handed_over += 1;
                } else {
                    log.graceful += 1;
                }
            }
            stopped.cancel();
            if handed_over {
                tokio::select! {
                    () = tokio::time::sleep(delivering) => {}
                    () = async {
                        shutdown.cancelled().await;
                        tokio::time::sleep(graceful).await;
                    } => {}
                }
            }
            log.lock().unwrap().running -= 1;
            if unavailable {
                return Err(EngineError::Startup(StorageError::Backend(
                    "offline".into(),
                )));
            }
            if fail {
                return Err(EngineError::Startup(StorageError::NotFound));
            }
            Ok(())
        });
        Started {
            run,
            checks_stopped: Box::pin(checks_stopped.cancelled_owned()),
        }
    }
}

struct Harness {
    contact: crate::events::PeerContact,
    fake: Fake,
    witness: watch::Sender<WitnessState>,
    shutdown: CancellationToken,
    task: JoinHandle<Result<(), EngineError>>,
    /// What the supervisor says about whether an engine checks.
    says_checking: watch::Receiver<bool>,
}

impl Harness {
    fn start(fake: Fake) -> Self {
        let (witness, state) = watch::channel(WitnessState::START);
        let shutdown = CancellationToken::new();
        let (checking, says_checking) = watch::channel(false);
        let contact = crate::events::PeerContact::default();
        let task = tokio::spawn(supervise(
            state,
            fake.clone(),
            shutdown.clone(),
            checking,
            contact.clone(),
        ));
        Self {
            contact,
            fake,
            witness,
            shutdown,
            task,
            says_checking,
        }
    }

    fn set(&self, state: WitnessState) {
        self.witness.send_replace(state);
    }

    /// Whether an engine is checking.
    fn checking(&self) -> bool {
        self.log().checking > 0
    }

    fn log(&self) -> Log {
        self.fake.log()
    }

    fn role(&self) -> Role {
        self.witness.borrow().role(Instant::now())
    }

    /// Shuts down and waits for the supervisor, returning the final log.
    async fn shut_down(self) -> Log {
        self.shutdown.cancel();
        self.task.await.unwrap().unwrap();
        self.fake.log()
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
        ..WitnessState::START
    }
}

/// After a `409`.
fn refused() -> WitnessState {
    WitnessState {
        lease: Lease::NotHeld,
        reachable: Some(true),
        takeover_at: None,
        ..WitnessState::START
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
    // A refusal keeps it that way.
    h.set(refused());
    tokio::time::sleep(600 * SEC).await;
    assert_eq!(h.log().starts, 0);
    // Shutdown while passive returns at once.
    let stopping = Instant::now();
    h.shut_down().await;
    assert_eq!(Instant::now(), stopping);
}

#[tokio::test(start_paused = true)]
async fn a_grant_starts_the_engine_at_once_and_a_conflict_hands_it_over_at_once() {
    let h = Harness::start(Fake::new());
    settle().await;
    let granted_at = Instant::now();
    h.set(granted(1, 55 * SEC));
    settle().await;
    assert_eq!(h.log().starts, 1);
    assert!(h.checking());
    assert!(Instant::now() - granted_at <= Duration::from_millis(1));

    // Renewals keep it running past the first deadline.
    for _ in 0..5 {
        tokio::time::sleep(20 * SEC).await;
        h.set(granted(1, 55 * SEC));
    }
    settle().await;
    assert_eq!(h.log().starts, 1);
    assert!(h.checking());

    let refused_at = Instant::now();
    h.set(refused());
    settle().await;
    let log = h.log();
    assert_eq!(
        (log.checking, log.handed_over, log.graceful),
        (0, 1, 0),
        "{log:?}"
    );
    assert!(Instant::now() - refused_at <= Duration::from_millis(1));
    tokio::time::sleep(600 * SEC).await;
    assert_eq!(h.log().starts, 1);
    h.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn the_deadline_passing_without_a_renewal_hands_the_engine_over() {
    let h = Harness::start(Fake::new());
    h.set(granted(1, 55 * SEC));
    tokio::time::sleep(55 * SEC - Duration::from_millis(2)).await;
    assert!(h.checking());
    tokio::time::sleep(Duration::from_millis(3)).await;
    let log = h.log();
    assert_eq!((log.checking, log.handed_over), (0, 1), "{log:?}");
    h.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_regrant_starts_a_new_engine() {
    let h = Harness::start(Fake::new());
    h.set(granted(1, 55 * SEC));
    settle().await;
    h.set(refused());
    tokio::time::sleep(30 * SEC).await;
    assert!(!h.checking());
    h.set(granted(2, 55 * SEC));
    settle().await;
    let log = h.log();
    assert_eq!(
        (log.starts, log.checking, log.max_checking),
        (2, 1, 1),
        "{log:?}"
    );
    let log = h.shut_down().await;
    assert_eq!(
        (log.handed_over, log.graceful, log.running),
        (1, 1, 0),
        "{log:?}"
    );
}

/// The next engine starts once the last has stopped checking, not before,
/// while the last may still be delivering.
#[tokio::test(start_paused = true)]
async fn a_grant_during_a_hand_over_never_runs_two_checking_engines() {
    let mut fake = Fake::new();
    // Its checks in flight take a while to finish, then its alerts.
    fake.finishing = 5 * SEC;
    fake.delivering = 60 * SEC;
    let h = Harness::start(fake);
    h.set(granted(1, 55 * SEC));
    settle().await;
    h.set(refused());
    tokio::time::sleep(SEC).await;
    // The lease comes back while the first engine is still finishing.
    h.set(granted(2, 55 * SEC));
    tokio::time::sleep(SEC).await;
    let log = h.log();
    assert_eq!((log.starts, log.checking), (1, 1), "{log:?}");
    // Once its checks have stopped, the next one starts, while the first
    // is still delivering.
    tokio::time::sleep(3 * SEC + Duration::from_millis(1)).await;
    let log = h.log();
    assert_eq!(
        (
            log.starts,
            log.checking,
            log.max_checking,
            log.handed_over,
            log.running
        ),
        (2, 1, 1, 1, 2),
        "{log:?}"
    );
    tokio::time::sleep(60 * SEC).await;
    assert_eq!(h.log().running, 1);
    h.shut_down().await;
}

/// Regression: the witness state keeps only the latest answer, so a
/// refusal followed at once by a grant under a new epoch can reach the
/// supervisor as the grant alone. A new epoch hands the engine over and
/// starts a fresh one, which reloads the saved state.
#[tokio::test(start_paused = true)]
async fn a_grant_under_a_new_epoch_restarts_the_engine() {
    let mut fake = Fake::new();
    fake.finishing = 2 * SEC;
    let h = Harness::start(fake);
    h.set(granted(1, 55 * SEC));
    settle().await;
    tokio::time::sleep(20 * SEC).await;
    // Renewed under the same epoch: nothing changes.
    h.set(granted(1, 55 * SEC));
    settle().await;
    assert_eq!((h.log().starts, h.log().handed_over), (1, 0));
    // The refusal is never seen; only the new grant is.
    h.set(granted(2, 55 * SEC));
    settle().await;
    let log = h.log();
    assert_eq!(
        (log.starts, log.checking, log.handed_over),
        (1, 1, 0),
        "{log:?}"
    );
    // Once the old engine's checks have stopped, the next one starts.
    tokio::time::sleep(2 * SEC).await;
    let log = h.log();
    assert_eq!(
        (log.starts, log.checking, log.max_checking, log.handed_over),
        (2, 1, 1, 1),
        "{log:?}"
    );
    // It runs on under its own epoch.
    tokio::time::sleep(20 * SEC).await;
    h.set(granted(2, 55 * SEC));
    settle().await;
    assert_eq!(h.log().starts, 2);
    // Each engine was started under the epoch of its grant.
    assert_eq!(h.log().epochs, [Some(1), Some(2)]);
    h.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_lease_regained_and_lost_again_during_a_hand_over_starts_nothing() {
    let mut fake = Fake::new();
    fake.finishing = 5 * SEC;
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
    assert_eq!((log.starts, log.checking), (1, 0), "{log:?}");
    h.shut_down().await;
}

/// Regression: an engine stuck loading its monitors is handed over at
/// once, and the next grant starts a new one.
#[tokio::test(start_paused = true)]
async fn an_engine_stuck_loading_is_handed_over_and_the_next_grant_starts_another() {
    let fake = Fake::new();
    fake.stuck_loading.store(true, Ordering::SeqCst);
    let h = Harness::start(fake);
    h.set(granted(1, 55 * SEC));
    tokio::time::sleep(30 * SEC).await;
    h.set(refused());
    settle().await;
    let log = h.log();
    assert_eq!(
        (log.starts, log.checking, log.running, log.handed_over),
        (1, 0, 0, 1),
        "{log:?}"
    );
    h.fake.stuck_loading.store(false, Ordering::SeqCst);
    h.set(granted(2, 55 * SEC));
    settle().await;
    let log = h.log();
    assert_eq!((log.starts, log.checking), (2, 1), "{log:?}");
    h.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn shutdown_stops_the_engine_gracefully_even_if_the_lease_is_lost_meanwhile() {
    let h = Harness::start(Fake::new());
    h.set(granted(1, 55 * SEC));
    settle().await;
    let stopping = Instant::now();
    let log = h.shut_down().await;
    assert_eq!(Instant::now() - stopping, 5 * SEC);
    assert_eq!(
        (log.graceful, log.handed_over, log.running),
        (1, 0, 0),
        "{log:?}"
    );

    // The lease lost during the graceful stop does not cut it short.
    let h = Harness::start(Fake::new());
    h.set(granted(1, 55 * SEC));
    settle().await;
    let stopping = Instant::now();
    h.shutdown.cancel();
    tokio::time::sleep(SEC).await;
    h.set(refused());
    let fake = h.fake.clone();
    h.task.await.unwrap().unwrap();
    assert_eq!(Instant::now() - stopping, 5 * SEC);
    let log = fake.log();
    assert_eq!((log.graceful, log.running), (1, 0), "{log:?}");
}

/// Shutdown waits for an engine still delivering after a hand-over, for
/// its grace, and no longer.
#[tokio::test(start_paused = true)]
async fn shutdown_waits_for_an_engine_still_delivering_within_its_grace() {
    let mut fake = Fake::new();
    fake.delivering = 600 * SEC;
    let h = Harness::start(fake);
    h.set(granted(1, 55 * SEC));
    settle().await;
    h.set(refused());
    tokio::time::sleep(10 * SEC).await;
    assert_eq!(h.log().running, 1);
    let stopping = Instant::now();
    let log = h.shut_down().await;
    assert_eq!(Instant::now() - stopping, 5 * SEC);
    assert_eq!(log.running, 0);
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
    assert_eq!(
        (log.starts, log.checking, log.handed_over),
        (1, 1, 0),
        "{log:?}"
    );
    // Its first definite answer is a refusal: it hands over.
    h.set(refused());
    settle().await;
    assert_eq!(h.log().handed_over, 1);
    assert!(!h.checking());
    h.shut_down().await;
}

/// Rule 5 with no peer: a node that did not hold the lease, whether it
/// never had an answer or was refused, starts once the witness has been
/// unreachable for two minutes, keeps running when the witness grants it
/// the lease, and hands over at its first `409`.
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
        assert!(h.checking());
        assert_eq!(h.role(), Role::ActiveWithoutLease);
        tokio::time::sleep(600 * SEC).await;
        assert_eq!(h.log().checking, 1);

        // The witness answers with a grant: the other node may have been
        // active meanwhile, so a new engine starts, reloading the state.
        h.set(granted(4, 55 * SEC));
        settle().await;
        let log = h.log();
        assert_eq!(
            (log.starts, log.checking, log.handed_over, log.max_checking),
            (2, 1, 1, 1),
            "{log:?}"
        );
        // Unreachable again while holding: the same engine runs on, under
        // the same epoch, renewed.
        h.set(unreachable(granted(4, 55 * SEC), Duration::ZERO));
        tokio::time::sleep(300 * SEC).await;
        h.set(granted(4, 55 * SEC));
        settle().await;
        assert_eq!((h.log().starts, h.log().checking), (2, 1));
        // Then a refusal: it hands over.
        h.set(refused());
        settle().await;
        let log = h.log();
        assert_eq!(
            (log.starts, log.checking, log.handed_over),
            (2, 0, 2),
            "{log:?}"
        );
        // Rule 5's engine ran without an epoch; the grant's, under it.
        assert_eq!(log.epochs, [None, Some(4)], "{before:?}");
        h.shut_down().await;
    }
}

/// Rule 5 after a grant lapsed: the lease's deadline passed while the
/// witness counted as reachable, which hands the engine over, and then the
/// witness became unreachable. The node still remembers the lapsed grant,
/// but the engine rule 5 starts runs without a lease, so under no epoch,
/// and the next grant starts another under its own.
#[tokio::test(start_paused = true)]
async fn an_engine_started_by_rule_5_runs_under_no_epoch_after_a_grant_lapsed() {
    let h = Harness::start(Fake::new());
    let grant = granted(1, 55 * SEC);
    h.set(grant);
    settle().await;
    tokio::time::sleep(60 * SEC).await;
    assert_eq!(h.role(), Role::Passive);
    assert!(!h.checking());

    h.set(unreachable(grant, Duration::ZERO));
    settle().await;
    assert_eq!(h.role(), Role::ActiveWithoutLease);
    assert!(h.checking());
    tokio::time::sleep(300 * SEC).await;
    let log = h.log();
    assert_eq!((log.starts, log.handed_over), (2, 1), "{log:?}");

    h.set(granted(2, 55 * SEC));
    settle().await;
    let log = h.log();
    assert_eq!(
        (log.starts, log.checking, log.handed_over),
        (3, 1, 2),
        "{log:?}"
    );
    assert_eq!(log.epochs, [Some(1), None, Some(2)]);
    h.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn a_node_active_without_the_lease_hands_over_at_its_first_conflict() {
    let h = Harness::start(Fake::new());
    h.set(unreachable(WitnessState::START, 121 * SEC));
    settle().await;
    assert!(h.checking());
    h.set(refused());
    settle().await;
    assert!(!h.checking());
    assert_eq!(h.log().handed_over, 1);
    h.shut_down().await;
}

fn offline() -> Harness {
    let fake = Fake::new();
    fake.backend_down.store(true, Ordering::SeqCst);
    let h = Harness::start(fake);
    h.set(granted(1, 55 * SEC));
    h
}

#[tokio::test(start_paused = true)]
async fn backend_outage_retries_start_without_claiming_to_check() {
    let h = offline();
    settle().await;
    assert_eq!(h.log().starts, 1);
    assert!(!*h.says_checking.borrow());
    tokio::time::sleep(4 * SEC).await;
    h.set(granted(1, 55 * SEC));
    settle().await;
    assert_eq!(h.log().starts, 1);
    tokio::time::sleep(SEC).await;
    assert_eq!(h.log().starts, 2);
    assert!(!*h.says_checking.borrow());
    h.fake.backend_down.store(false, Ordering::SeqCst);
    tokio::time::sleep(5 * SEC).await;
    assert!(h.checking());
    assert!(*h.says_checking.borrow());
    assert_eq!(h.log().epochs, [Some(1), Some(1), Some(1)]);
    assert_eq!(h.shut_down().await.max_checking, 1);
}

#[tokio::test(start_paused = true)]
async fn backend_outage_rechecks_the_lease_before_retrying() {
    let h = offline();
    settle().await;
    h.set(refused());
    h.fake.backend_down.store(false, Ordering::SeqCst);
    tokio::time::sleep(10 * SEC).await;
    assert_eq!(h.log().starts, 1);
    assert!(!h.checking());
    h.set(granted(2, 55 * SEC));
    settle().await;
    assert_eq!(h.log().epochs, [Some(1), Some(2)]);
    h.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn shutdown_interrupts_a_backend_retry() {
    let h = offline();
    settle().await;
    let now = Instant::now();
    assert_eq!(h.shut_down().await.starts, 1);
    assert_eq!(Instant::now(), now);
}

#[tokio::test(start_paused = true)]
async fn an_engine_that_fails_ends_the_supervisor_with_its_error() {
    let fake = Fake::new();
    fake.fail.store(true, Ordering::SeqCst);
    let h = Harness::start(fake);
    h.set(granted(1, 55 * SEC));
    let result = h.task.await.unwrap();
    assert!(matches!(result, Err(EngineError::Startup(_))), "{result:?}");
    assert_eq!(h.fake.log().running, 0);
}

/// The supervisor says an engine checks from before it starts until it has
/// stopped checking, after the drain of a hand-over, which is what node B
/// waits for before it releases a lease it hands back.
#[tokio::test(start_paused = true)]
async fn it_says_while_an_engine_checks() {
    let fake = Fake {
        finishing: 7 * SEC,
        ..Fake::new()
    };
    let h = Harness::start(fake);
    settle().await;
    assert!(!*h.says_checking.borrow());
    h.set(granted(1, 55 * SEC));
    settle().await;
    assert!(h.checking());
    assert!(*h.says_checking.borrow());

    // Handed over: still checking until the drain is done.
    h.set(refused());
    tokio::time::sleep(6 * SEC).await;
    assert!(h.checking());
    assert!(*h.says_checking.borrow());
    tokio::time::sleep(2 * SEC).await;
    assert!(!h.checking());
    assert!(!*h.says_checking.borrow());

    // Never set while the role does not allow sending.
    let mut says = h.says_checking.clone();
    says.mark_unchanged();
    h.set(refused());
    tokio::time::sleep(60 * SEC).await;
    assert!(!says.has_changed().unwrap());
    h.shut_down().await;
}

#[tokio::test(start_paused = true)]
async fn idle_b_does_not_restart_between_a_taking_over_and_the_next_peer_poll() {
    use crate::witness::{Node, PeerState, Seen, peer::Answer};
    let h = offline();
    settle().await;
    assert_eq!(h.log().starts, 1);
    let mut expired = WitnessState {
        reachable: Some(false),
        peer: Some(PeerState {
            seen: Seen::Answered(Answer {
                sending: false,
                holds_lease: false,
                ready: false,
                witness_reachable: false,
                epoch: None,
            }),
            ..PeerState::new(Node::B)
        }),
        ..granted(1, Duration::ZERO)
    };
    h.set(expired);
    // A sees idle B and takes over. Storage recovers just before B's
    // retry, but B still has the earlier answer from passive A.
    h.fake.backend_down.store(false, Ordering::SeqCst);
    tokio::time::sleep(6 * SEC).await;
    assert_eq!(h.log().starts, 1);
    assert!(!h.checking());
    // Without inbound contact, losing A permits an immediate start.
    expired.peer.as_mut().unwrap().seen = Seen::NoAnswer;
    h.set(expired);
    settle().await;
    assert!(h.checking());
    assert_eq!(h.shut_down().await.epochs, [Some(1), None]);
}

#[tokio::test(start_paused = true)]
async fn idle_b_waits_for_loss_of_contact_in_both_directions() {
    use crate::witness::{Node, PeerState, Seen};
    let h = offline();
    settle().await;
    let expired = WitnessState {
        reachable: Some(false),
        peer: Some(PeerState {
            seen: Seen::NoAnswer,
            ..PeerState::new(Node::B)
        }),
        ..granted(1, Duration::ZERO)
    };
    h.fake.backend_down.store(false, Ordering::SeqCst);
    // Outgoing polls fail but A still polls B. Each inbound request
    // extends the wait, even after the first deadline passes.
    h.contact.note();
    h.set(expired);
    // A receives B's reply after 2.8 s, then its next request takes
    // another 2.8 s to reach B. Both calls fit their 3 s timeouts.
    for gap_ms in [5600, 2000, 5990] {
        tokio::time::sleep(Duration::from_millis(gap_ms)).await;
        assert!(!h.checking(), "B restarted during a {gap_ms} ms gap");
        h.contact.note();
    }
    // Once both directions fail, wake even without another state change.
    tokio::time::sleep(Duration::from_millis(7900)).await;
    assert!(!h.checking());
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(h.checking());
    assert_eq!(h.shut_down().await.epochs, [Some(1), None]);
}

async fn with_outage() -> (Harness, watch::Sender<Option<Instant>>, Signal) {
    use crate::witness::peer::Poller;
    let (tx, samples) = watch::channel(None);
    let signal = Signal {
        samples,
        silence: Default::default(),
        contact: Default::default(),
    };
    let fake = Fake {
        signal: Some(signal.clone()),
        finishing: SEC,
        delivering: 2 * SEC,
        ..Fake::new()
    };
    let h = Harness::start(fake);
    h.set(granted(7, 200 * SEC));
    settle().await;
    for _ in 0..18 {
        signal.silence.observe(Poller::Regular, false);
        tokio::time::advance(5 * SEC).await;
    }
    signal.silence.observe(Poller::Regular, false);
    (h, tx, signal)
}

#[tokio::test(start_paused = true)]
async fn activation_waits_for_primary_drain_and_stops_on_lease_loss() {
    let (h, tx, _) = with_outage().await;
    tx.send_replace(Some(Instant::now()));
    settle().await;
    tokio::time::sleep(2 * SEC).await;
    assert_eq!(h.log().standby_starts, 0);
    tokio::time::sleep(2 * SEC).await;
    assert_eq!(h.log().standby_starts, 1);
    assert_eq!(h.log().epochs, vec![Some(7), Some(7)]);
    tx.send_replace(None);
    settle().await;
    assert!(h.checking());
    h.set(refused());
    tokio::time::sleep(4 * SEC).await;
    assert!(!h.checking());
    let log = h.shut_down().await;
    assert_eq!(log.max_checking, 1);
    assert_eq!(log.handed_over, 2);
}

#[tokio::test(start_paused = true)]
async fn activation_rechecks_contact_and_permission_after_drain() {
    for lost_lease in [true, false] {
        let (h, tx, signal) = with_outage().await;
        tx.send_replace(Some(Instant::now()));
        settle().await;
        if lost_lease {
            h.set(refused());
        } else {
            signal.contact.note();
        }
        tokio::time::sleep(4 * SEC).await;
        assert_eq!(h.log().standby_starts, 0);
        assert_eq!(h.checking(), !lost_lease);
        h.shut_down().await;
    }
}

#[tokio::test(start_paused = true)]
async fn stale_or_closed_observations_never_activate() {
    let (h, tx, signal) = with_outage().await;
    tx.send_replace(Some(Instant::now() - 9 * SEC));
    settle().await;
    assert!(!signal.eligible());
    tx.send_replace(Some(Instant::now()));
    drop(tx);
    settle().await;
    assert!(!signal.eligible());
    assert_eq!(h.shut_down().await.starts, 1);
}

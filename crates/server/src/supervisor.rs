//! Runs the check engine only while this node may send alerts.
//!
//! With a `[witness]` section, two nodes share one database, and the alert
//! lease decides which of them is active. Only the active node runs the
//! engine: its checks, state changes, incidents, alerts, heartbeat
//! deadlines, pruning and agent-offline marks. Gating the sending alone
//! would not do: a node that only checked could open an incident first,
//! which the sending node would then adopt without alerting, and both
//! would overwrite the same monitor states.
//!
//! The supervisor follows [`WitnessState::role`]. A confirmed outage on
//! paired B drains the primary engine before loading the journal engine.
//! While a session is pending, B cannot start another primary engine.
//! Both engines follow the same three states:
//!
//! - **Idle**, with no engine, while the role is starting or passive. When
//!   the role allows sending, after a grant or by rule 5, it builds a new
//!   engine, which loads every monitor and its saved state as it does when
//!   the server starts, and goes to running. A grant at startup starts the
//!   engine as soon as its reply arrives. An engine runs under the epoch
//!   of the lease this node holds as it starts, and one started by rule 5
//!   under none, even when the node still remembers a grant whose deadline
//!   has passed.
//! - **Retrying** after a backend error loading monitors. No engine
//!   checks during the five-second wait. The witness client continues
//!   independently. The supervisor returns to idle to check the latest
//!   role and epoch before starting another engine.
//! - **Running** one engine. When the role no longer allows sending, on a
//!   `409` or another definite refusal, or once the lease's deadline passes
//!   while the witness counts as reachable, it hands the engine over
//!   ([`Engine::run_with`]): no new check, heartbeat deadline, maintenance
//!   claim, prune or agent mark starts. What is under way is not lost,
//!   because a missed alert is worse than a duplicate: checks in flight
//!   finish and go through the whole pipeline, storage writes included,
//!   and every alert and notice of a committed transition or claim is
//!   delivered, with its retries. The supervisor goes back to idle once
//!   the engine has stopped checking ([`Engine::checks_stopped`]), which
//!   is at most [`HAND_OVER_DRAIN`](uptimefish_engine::HAND_OVER_DRAIN)
//!   later, as a check stuck longer is aborted, so a
//!   grant that arrives during a hand-over starts the next engine only
//!   then, and two engines never check at once. The old engine's last
//!   deliveries may still be going out as the next one starts. The next
//!   engine on this node leaves them to it, as an engine never takes over
//!   its own process's outbox rows, though it does finish a claim the old
//!   engine made and never learned the outcome of; the other node's next
//!   engine takes over, as it starts, those still unsent, and they stop at
//!   their next attempt (see the engine crate's docs on takeover).
//!
//!   It also hands the engine over when the lease is granted under an
//!   epoch other than the one the engine started under, including a first
//!   grant to an engine started by rule 5 without one, and then starts a
//!   new engine. A new epoch means the lease changed hands, or lapsed, since
//!   the engine started: the other node may have been active meanwhile,
//!   and a refusal in between may never have been seen, as the witness
//!   state keeps only the latest answer. A new engine reloads the saved
//!   state; one that ran on would act on what it held in memory.
//!
//! While an engine checks, from just before it starts until it has stopped
//! checking, the supervisor says so on a `watch` channel. With a peer,
//! node B's witness client reads it to release a lease it hands back only
//! once its engine has stopped checking, so the other node never starts
//! while it still checks (see [`crate::witness::peer`]).
//!
//! On shutdown every engine, running or still delivering, gets the
//! server's shutdown grace, as without a witness.
//!
//! Any other engine failure or unexpected stop ends the supervisor, and the
//! server stops, as it does without a witness.
//!
//! Without a `[witness]` section there is no supervisor: the engine starts
//! at once and runs until shutdown.
//!
//! # While no engine runs
//!
//! The API's change notifications go to
//! [`CurrentEngine`], the engine that runs
//! now or ran last. One that has stopped, or is handing over, drops what
//! it is sent:
//!
//! - edits, pauses, removals and maintenance changes are ignored. They are
//!   in the database, and the next engine loads them as it starts;
//! - a heartbeat ping is stored by the API before the engine hears of it.
//!   The next engine applies the stored ping when it loads the monitor, and
//!   an engine reads the last ping again at each deadline before it counts
//!   one missed, so a ping that reached the passive node counts too;
//! - a push agent's results are not taken: the API answers `503` with
//!   `Retry-After`, and the agent keeps them and sends them again;
//! - a check a person asks for is not run: the API answers `503`. So it
//!   does while an engine is loading.
//!
//! None of this queues anything: an engine's queue closes when it stops.
//!
//! Nor does the API here reach an engine running on the other node, which
//! hears nothing of what this node commits. That engine reads the active
//! monitors again every [`MONITOR_RESYNC`](uptimefish_engine::MONITOR_RESYNC),
//! so edits, new monitors, pauses and deletions made here reach it within
//! 30 s plus the time that read takes; it reloads maintenance windows on
//! its own refresh, and reads a stored ping at the monitor's next deadline.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use tokio::sync::watch;
use tokio::task::{JoinError, JoinSet};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use uptimefish_engine::Probe;
use uptimefish_engine::{Clock, Engine, EngineConfig, EngineError};
use uptimefish_notify::Notifier;
use uptimefish_storage::{Storage, StorageError};

use crate::degraded::{activation::Replica, detect::Signal, recovery::Recovery};
use crate::events::CurrentEngine;
use crate::witness::{Role, WitnessState};

/// An engine's run, until it stops.
pub(crate) type Run = Pin<Box<dyn Future<Output = Result<(), EngineError>> + Send>>;

/// An engine that has started.
pub(crate) struct Started {
    /// Its run, until it stops, deliveries included.
    pub run: Run,
    /// Resolves once it has stopped checking.
    pub checks_stopped: Pin<Box<dyn Future<Output = ()> + Send>>,
}

/// Builds engines, a new one for each start.
pub(crate) trait Engines: Send + 'static {
    fn recovery(&self) -> Option<Recovery> {
        None
    }

    fn signal(&self) -> Option<Signal> {
        None
    }

    /// A new engine, which loads every monitor and its saved state as it
    /// starts, and runs until `shutdown` is cancelled, or is handed over
    /// once `hand_over` is. It runs under the lease `epoch`, `None` when
    /// it runs without a grant, which it records on the alerts it raises
    /// and the deliveries it logs.
    fn start(
        &mut self,
        shutdown: CancellationToken,
        hand_over: CancellationToken,
        epoch: Option<u64>,
        degraded: bool,
    ) -> Started;
}

/// Recheck at each delivery attempt, including while a former holder
/// drains its notification queue. A grant may change before the supervisor
/// next polls the witness channel.
pub(crate) struct Permit {
    pub witness: watch::Receiver<WitnessState>,
    pub hand_over: CancellationToken,
    pub epoch: Option<u64>,
}

impl Permit {
    pub fn valid(&self) -> bool {
        let state = *self.witness.borrow();
        let role = state.role(Instant::now());
        !self.hand_over.is_cancelled()
            && self.witness.has_changed().is_ok()
            && role.may_send()
            && current_epoch(role, &state).is_none_or(|epoch| Some(epoch) == self.epoch)
    }
}

/// Builds the server's engines over its storage, checker and dispatcher.
pub(crate) struct Builder {
    pub witness: watch::Receiver<WitnessState>,
    /// Every engine's settings, the process's one
    /// [`sender`](EngineConfig::sender) included, apart from the epoch.
    pub config: EngineConfig,
    pub storage: Arc<dyn Storage>,
    pub checker: Arc<dyn Probe>,
    pub dispatcher: Arc<dyn Notifier>,
    pub standby_notifier: Option<crate::server::StandbyNotifier>,
    pub clock: Arc<dyn Clock>,
    pub current: CurrentEngine,
    pub standby: Option<(Replica, Signal)>,
}

impl Engines for Builder {
    fn recovery(&self) -> Option<Recovery> {
        self.standby.as_ref().map(|(replica, _)| {
            replica.recovery(self.current.journal.clone(), self.storage.clone())
        })
    }

    fn signal(&self) -> Option<Signal> {
        self.standby.as_ref().map(|(_, signal)| signal.clone())
    }

    fn start(
        &mut self,
        shutdown: CancellationToken,
        hand_over: CancellationToken,
        epoch: Option<u64>,
        degraded: bool,
    ) -> Started {
        let mut config = self.config.clone();
        config.lease_epoch = epoch;
        if degraded || self.current.journal.pending() {
            let current = self.current.clone();
            let standby = self.standby.clone();
            let permit = Permit {
                witness: self.witness.clone(),
                hand_over: hand_over.clone(),
                epoch,
            };
            let clock = self.clock.clone();
            let probe = self.checker.clone();
            let notifier = self.dispatcher.clone();
            let standby_notifier = self.standby_notifier.clone();
            // Do not detach deliveries from the owner of a journal. A new
            // writer may start only after the previous one has sealed.
            return Started {
                checks_stopped: Box::pin(std::future::pending()),
                run: Box::pin(async move {
                    let retry =
                        |msg: &'static str| EngineError::Startup(StorageError::Backend(msg.into()));
                    let Some((replica, signal)) = standby else {
                        return Err(retry("journal awaits replay"));
                    };
                    if !degraded || !signal.eligible() {
                        return Err(retry("journal awaits replay or a fresh standby sample"));
                    }
                    let failed =
                        |e: StorageError| EngineError::Startup(StorageError::Backend(Box::new(e)));
                    let prepared = tokio::select! {
                        biased;
                        () = shutdown.cancelled() => return Ok(()),
                        () = hand_over.cancelled() => return Ok(()),
                        result = replica.prepare(epoch, clock) => result.map_err(failed)?,
                    };
                    let allowed = || !shutdown.is_cancelled() && permit.valid();
                    let Some(mut store) = prepared
                        .open(&current.journal, allowed, || signal.eligible())
                        .await
                        .map_err(failed)?
                    else {
                        if hand_over.is_cancelled() || shutdown.is_cancelled() {
                            return Ok(());
                        }
                        return Err(retry("outage or grant changed during journal preparation"));
                    };
                    store.permit = Some(permit);
                    let notifier = match standby_notifier {
                        Some(make) => make(store.standby.clone()),
                        None => notifier,
                    };
                    let store = Arc::new(store);
                    let engine = store
                        .engine(config, probe, notifier)
                        .expect("engine settings were checked at startup");
                    current.set(engine.handle());
                    let result = {
                        let run = engine.run_with(shutdown, hand_over);
                        tokio::pin!(run);
                        tokio::select! {
                            result = &mut run => result,
                            () = store.watch_results() => run.await,
                        }
                    };
                    // A failed load can retry the same unsealed session.
                    if result.is_ok() {
                        let store = Arc::try_unwrap(store)
                            .map_err(|_| retry("journal still has active users"))?;
                        store.seal().await.map_err(EngineError::Startup)?;
                    }
                    result
                }),
            };
        }
        let current = self.current.clone();
        let gate = current.journal.clone();
        let checker = self.checker.clone();
        let dispatcher = self.dispatcher.clone();
        let clock = self.clock.clone();
        let (stop_tx, stop_rx) =
            tokio::sync::oneshot::channel::<Pin<Box<dyn Future<Output = ()> + Send>>>();
        let db = self.storage.clone();
        let run = Box::pin(async move {
            // Capture before loading monitors or claiming alerts. A passive
            // peer can commit either while we start, even under our lease.
            let revision = tokio::select! {
                () = shutdown.cancelled() => return Ok(()),
                () = hand_over.cancelled() => return Ok(()),
                result = db.replay_revision() => result.map_err(EngineError::Startup)?,
            };
            let scoped = db
                .at_replay_revision(revision)
                .unwrap_or_else(|| db.clone());
            let engine = Engine::with_probe(config, scoped, checker, dispatcher, clock)
                .expect("engine settings were checked at startup");
            let handle = engine.handle();
            current.set(handle.clone());
            let _ = stop_tx.send(Box::pin(engine.checks_stopped()));
            let run = engine.run_with(shutdown.clone(), hand_over.clone());
            tokio::pin!(run);
            let changed = async {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                    match db.replay_revision().await {
                        Ok(current) if current != revision => return,
                        Ok(_) => {}
                        Err(error) => tracing::warn!(%error, "could not refresh replay revision"),
                    }
                }
            };
            tokio::pin!(changed);
            loop {
                tokio::select! {
                    biased;
                    result = &mut run => return result,
                    () = &mut changed, if !shutdown.is_cancelled() && !hand_over.is_cancelled() => {
                        tracing::info!("journal replay committed; reloading monitor state and claiming alerts");
                        // Wake the normal hand-over path. It waits for checks
                        // and lets outstanding deliveries finish independently.
                        hand_over.cancel();
                        return run.await;
                    }
                    () = tokio::time::sleep(std::time::Duration::from_millis(100)), if gate.hold_lease() => {
                        if handle.scheduling() && handle.replay_claimed() {
                            gate.started();
                        }
                    }
                }
            }
        });
        Started {
            checks_stopped: Box::pin(async move {
                if let Ok(stopped) = stop_rx.await {
                    stopped.await;
                }
            }),
            run,
        }
    }
}

/// Runs an engine from `engines` whenever `witness` allows this node to
/// send, until `shutdown`, then waits for every engine to stop. Sets
/// `checking` while an engine checks. See the [module docs](self).
pub(crate) async fn supervise(
    mut witness: watch::Receiver<WitnessState>,
    mut engines: impl Engines,
    shutdown: CancellationToken,
    checking: watch::Sender<bool>,
    contact: crate::events::PeerContact,
) -> Result<(), EngineError> {
    // Engines handed over, still delivering their last notifications.
    let mut delivering = JoinSet::new();
    let mut witness_open = true;
    let mut waited = false;
    let mut signal = engines.signal();
    let recovery = engines.recovery();
    let mut replayed_at = None;
    let eligible = |signal: &Option<Signal>, after: Option<Instant>| {
        signal.as_ref().is_some_and(|s| {
            s.eligible()
                && after.is_none_or(|at| s.samples.borrow().is_some_and(|sample| sample > at))
        })
    };
    'supervise: loop {
        if shutdown.is_cancelled() {
            return finish(delivering).await;
        }
        // Reconciliation also runs while passive. Never start a normal
        // engine on a pending journal or detach a still-running writer.
        if let Some(recovery) = recovery.as_ref().filter(|r| r.gate.pending()) {
            match recovery.reconcile(shutdown.clone()).await {
                Ok(true) => replayed_at = Some(Instant::now()),
                Ok(false) if eligible(&signal, replayed_at) => {}
                outcome => {
                    if let Err(error) = outcome {
                        tracing::error!(error = %crate::report(&error), "automatic replay failed; keeping journal pending");
                    }
                    tokio::select! {
                        () = shutdown.cancelled() => return finish(delivering).await,
                        () = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
                    }
                    continue;
                }
            }
        }
        // Idle: wait until this node may send.
        let (role, epoch) = loop {
            let now = Instant::now();
            let state = *witness.borrow_and_update();
            let until = contact.until(now);
            let role = state.engine_role(now, false, until.is_some());
            if role.may_send() {
                // Set before a last look at the role, so that a witness
                // client that hands the lease back, and then finds no
                // engine checking, never has one start behind it.
                checking.send_replace(true);
                let state = *witness.borrow_and_update();
                let now = Instant::now();
                let role = state.engine_role(now, false, contact.until(now).is_some());
                if role.may_send() {
                    break (role, current_epoch(role, &state));
                }
                checking.send_replace(false);
                continue;
            }
            if recovery.as_ref().is_some_and(|r| r.gate.pending()) {
                tokio::select! {
                    () = shutdown.cancelled() => return finish(delivering).await,
                    () = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
                }
                continue 'supervise;
            }
            if !waited {
                tracing::info!(
                    role = role.as_str(),
                    "not checking until this node may send alerts"
                );
                waited = true;
            }
            tokio::select! {
                biased;
                () = shutdown.cancelled() => return finish(delivering).await,
                Some(joined) = delivering.join_next() => delivered(joined)?,
                changed = witness.changed(), if witness_open => {
                    witness_open = changed.is_ok();
                }
                () = sleep_until(state.next_change(now)) => {}
                () = sleep_until(until) => {}
            }
        };
        if shutdown.is_cancelled() {
            return finish(delivering).await;
        }

        // An older run may still be delivering a standby outbox row.
        // Finish it before taking claims, then recheck permission.
        if !delivering.is_empty() && eligible(&signal, replayed_at) {
            if let Some(joined) = delivering.join_next().await {
                delivered(joined)?;
            }
            checking.send_replace(false);
            continue;
        }

        // Running: one engine, until this node may no longer send.
        tracing::info!(
            role = role.as_str(),
            epoch,
            "this node may send alerts; starting the engine"
        );
        let degraded = eligible(&signal, replayed_at);
        let hand_over = CancellationToken::new();
        let Started {
            mut run,
            mut checks_stopped,
        } = engines.start(shutdown.clone(), hand_over.clone(), epoch, degraded);
        let recovered = async {
            if let Some(recovery) = &recovery {
                recovery.stable().await;
            } else {
                std::future::pending().await
            }
        };
        tokio::pin!(recovered);
        let mut switching = false;
        let ended = loop {
            let now = Instant::now();
            let state = *witness.borrow_and_update();
            let role = state.role(now);
            if !hand_over.is_cancelled() {
                if !role.may_send() {
                    tracing::warn!(
                        role = role.as_str(),
                        "this node may no longer send alerts; handing the engine over"
                    );
                    hand_over.cancel();
                } else if let Some(granted) =
                    current_epoch(role, &state).filter(|&e| Some(e) != epoch)
                {
                    // A grant this engine did not start under. Updates can
                    // coalesce, so a refusal in between may never have
                    // been seen; and before it, another node may have been
                    // active. Either way the saved state may have moved on.
                    tracing::warn!(
                        epoch = granted,
                        started_under = epoch,
                        "the lease was granted anew; handing the engine over to reload the saved state"
                    );
                    hand_over.cancel();
                }
            }
            let wake = if hand_over.is_cancelled() {
                None
            } else {
                state.next_change(now)
            };
            tokio::select! {
                biased;
                result = &mut run => break Some(result),
                () = hand_over.cancelled(), if !hand_over.is_cancelled() => {},
                () = &mut checks_stopped, if hand_over.is_cancelled() && !switching && !degraded => break None,
                () = &mut recovered, if degraded && !hand_over.is_cancelled() && !shutdown.is_cancelled() => {
                    tracing::info!("primary stable for 30 seconds; draining standby before replay");
                    switching = true;
                    hand_over.cancel();
                }
                () = Signal::changed(&mut signal), if !degraded && !hand_over.is_cancelled() => {
                    if eligible(&signal, replayed_at) {
                        tracing::warn!("outage confirmed; draining primary engine before standby activation");
                        switching = true;
                        hand_over.cancel();
                    }
                }
                Some(joined) = delivering.join_next() => delivered(joined)?,
                changed = witness.changed(), if witness_open => {
                    witness_open = changed.is_ok();
                }
                () = sleep_until(wake) => {}
            }
        };
        checking.send_replace(false);
        match ended {
            // Stopped checking; it may still be delivering.
            None => {
                delivering.spawn(run.in_current_span());
            }
            Some(Err(EngineError::Startup(StorageError::Backend(cause)))) => {
                // A reboot of the primary can coincide with taking the lease.
                // Keep the witness client alive. Never reuse this attempt's
                // role or epoch, and do not let renewals reset the delay.
                tracing::warn!(
                    error = %crate::report(cause.as_ref()),
                    "could not load monitors from storage; retrying in five seconds if still active"
                );
                let retry = Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    tokio::select! {
                        biased;
                        () = shutdown.cancelled() => return finish(delivering).await,
                        Some(joined) = delivering.join_next() => delivered(joined)?,
                        () = tokio::time::sleep_until(retry) => break,
                    }
                }
                continue;
            }
            Some(result) => {
                result?;
                if !hand_over.is_cancelled() && !shutdown.is_cancelled() {
                    // Stopped by itself: the server treats this as a failure.
                    return finish(delivering).await;
                }
            }
        }
        if shutdown.is_cancelled() {
            return finish(delivering).await;
        }
        tracing::info!("engine stopped checking; waiting until this node may send alerts again");
        waited = true;
    }
}

/// The epoch of the lease this node holds now, by `role`: `None` unless it
/// is [`Role::Active`]. A node active by rule 5 may still remember the
/// grant whose deadline passed, but runs without a current lease, so an
/// engine started then runs under none, and that stale epoch never counts
/// as a grant the engine did not start under.
fn current_epoch(role: Role, state: &WitnessState) -> Option<u64> {
    if role == Role::Active {
        state.held_epoch()
    } else {
        None
    }
}

/// Waits for the engines still delivering. The server bounds this with
/// its shutdown deadline, which each engine keeps too.
async fn finish(mut delivering: JoinSet<Result<(), EngineError>>) -> Result<(), EngineError> {
    while let Some(joined) = delivering.join_next().await {
        delivered(joined)?;
    }
    Ok(())
}

/// The result of an engine that ended while delivering.
fn delivered(joined: Result<Result<(), EngineError>, JoinError>) -> Result<(), EngineError> {
    match joined {
        Ok(result) => result,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        // Only aborted when the supervisor itself is dropped.
        Err(_) => Ok(()),
    }
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests;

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
//! The supervisor follows [`WitnessState::role`]. It has two states:
//!
//! - **Idle**, with no engine, while the role is starting or passive. When
//!   the role allows sending, after a grant or by rule 5, it builds a new
//!   engine, which loads every monitor and its saved state as it does when
//!   the server starts, and goes to running. A grant at startup starts the
//!   engine as soon as its reply arrives.
//! - **Running** one engine. When the role no longer allows sending, on a
//!   `409`, or once the lease's deadline passes while the witness counts as
//!   reachable, it abandons the engine: checks in flight and pending
//!   notifications are dropped at once, so nothing more lands after another
//!   node may have taken over. On shutdown it stops the engine gracefully,
//!   as without a witness, unless the role is lost meanwhile. Either way it
//!   waits until the engine has stopped completely before it goes back to
//!   idle, so a grant that arrives during a stop starts the next engine only
//!   then, and there is never more than one.
//!
//! An engine that fails, or stops by itself, ends the supervisor, and the
//! server stops, as it does without a witness.
//!
//! Without a `[witness]` section there is no supervisor: the engine starts
//! at once and runs until shutdown.
//!
//! # While no engine runs
//!
//! The API's change notifications go to
//! [`CurrentEngine`](crate::events::CurrentEngine), the engine that runs
//! now or ran last. One that has stopped drops what it is sent:
//!
//! - edits, pauses, removals and maintenance changes are ignored. They are
//!   in the database, and the next engine loads them as it starts;
//! - a heartbeat ping is stored by the API before the engine hears of it,
//!   and the next engine applies the stored ping when it loads the monitor;
//! - a push agent's results are not taken: the API answers `503` with
//!   `Retry-After`, and the agent keeps them and sends them again.
//!
//! None of this queues anything: an engine's queue closes when it stops.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::watch;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uptimefish_checker::Checker;
use uptimefish_engine::{AlertGate, Clock, Engine, EngineConfig, EngineError};
use uptimefish_notify::Dispatcher;
use uptimefish_storage::Storage;

use crate::events::CurrentEngine;
use crate::witness::WitnessState;

/// An engine's run, until it stops.
pub(crate) type Run = Pin<Box<dyn Future<Output = Result<(), EngineError>> + Send>>;

/// Builds engines, a new one for each start.
pub(crate) trait Engines: Send + 'static {
    /// A new engine, which loads every monitor and its saved state as it
    /// starts, and runs until `shutdown` is cancelled, gracefully, or
    /// `abandon`, at once.
    fn start(&mut self, shutdown: CancellationToken, abandon: CancellationToken) -> Run;
}

/// Answers the engine's alert gate from the alert lease.
#[derive(Debug, Clone)]
pub(crate) struct LeaseGate(pub watch::Receiver<WitnessState>);

impl AlertGate for LeaseGate {
    fn may_send(&self) -> bool {
        self.0.borrow().role(Instant::now()).may_send()
    }
}

/// Builds the server's engines over its storage, checker and dispatcher.
pub(crate) struct Builder {
    pub config: EngineConfig,
    pub storage: Arc<dyn Storage>,
    pub checker: Checker,
    pub dispatcher: Arc<Dispatcher>,
    pub clock: Arc<dyn Clock>,
    pub current: CurrentEngine,
}

impl Engines for Builder {
    fn start(&mut self, shutdown: CancellationToken, abandon: CancellationToken) -> Run {
        let engine = Engine::new(
            self.config.clone(),
            self.storage.clone(),
            self.checker.clone(),
            self.dispatcher.clone(),
            self.clock.clone(),
        )
        // The server built an engine with these settings as it started.
        .expect("engine settings were checked at startup");
        // Before it runs, so changes reported while it loads are queued.
        self.current.set(engine.handle());
        Box::pin(engine.run_with(shutdown, abandon))
    }
}

/// Runs an engine from `engines` whenever `witness` allows this node to
/// send, until `shutdown`. `running` is true while an engine runs. See the
/// [module docs](self).
pub(crate) async fn supervise(
    mut witness: watch::Receiver<WitnessState>,
    mut engines: impl Engines,
    running: Arc<AtomicBool>,
    shutdown: CancellationToken,
) -> Result<(), EngineError> {
    let mut witness_open = true;
    let mut waited = false;
    loop {
        // Idle: wait until this node may send.
        let role = loop {
            let now = Instant::now();
            let state = *witness.borrow_and_update();
            let role = state.role(now);
            if role.may_send() {
                break role;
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
                () = shutdown.cancelled() => return Ok(()),
                changed = witness.changed(), if witness_open => {
                    witness_open = changed.is_ok();
                }
                () = sleep_until(state.next_change(now)) => {}
            }
        };
        if shutdown.is_cancelled() {
            return Ok(());
        }

        // Running: one engine, until this node may no longer send.
        tracing::info!(
            role = role.as_str(),
            "this node may send alerts; starting the engine"
        );
        let stop = CancellationToken::new();
        let abandon = CancellationToken::new();
        let mut run = engines.start(stop.clone(), abandon.clone());
        running.store(true, Ordering::Relaxed);
        let result = loop {
            let now = Instant::now();
            let state = *witness.borrow_and_update();
            let role = state.role(now);
            if !role.may_send() && !abandon.is_cancelled() {
                tracing::warn!(
                    role = role.as_str(),
                    "this node may no longer send alerts; stopping the engine at once"
                );
                abandon.cancel();
            }
            let wake = if abandon.is_cancelled() {
                None
            } else {
                state.next_change(now)
            };
            tokio::select! {
                biased;
                result = &mut run => break result,
                () = shutdown.cancelled(), if !stop.is_cancelled() => stop.cancel(),
                changed = witness.changed(), if witness_open => {
                    witness_open = changed.is_ok();
                }
                () = sleep_until(wake) => {}
            }
        };
        running.store(false, Ordering::Relaxed);
        result?;
        if shutdown.is_cancelled() {
            return Ok(());
        }
        if !abandon.is_cancelled() {
            // Stopped by itself: the server treats this as a failure.
            return Ok(());
        }
        tracing::info!("engine stopped; waiting until this node may send alerts again");
        waited = true;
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

//! The engine: startup, routing changes to monitor tasks, and shutdown.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use thiserror::Error;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::{self, JoinHandle, JoinSet};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;
use tracing::Instrument;
use uptimefish_checker::Checker;
use uptimefish_core::MonitorId;
use uptimefish_notify::Notifier;
use uptimefish_storage::{MaintenanceWindow, Storage, StorageError};

use crate::agents;
use crate::alert::Alerts;
use crate::clock::Clock;
use crate::config::{ConfigError, EngineConfig};
use crate::handle::{Command, Counters, EngineHandle};
use crate::ledger::Ledger;
use crate::maintenance;
use crate::monitor_task::{Loaded, MonitorSender, MonitorTask, Msg};
use crate::outbox::Raiser;
use crate::ports::Probe;
use crate::resync::{Plan, Resync};
use crate::store::{StorageStore, Store};
use crate::takeover::{Claimer, Next};
use crate::windows::{self, Windows};

/// The longest a hand-over waits for the checks in flight to go through the
/// pipeline before it aborts them, so that the next engine can start. It
/// covers the longest check, [`MAX_TIMEOUT`](uptimefish_core::monitor::MAX_TIMEOUT)
/// (60 s), and as long again for the writes that follow it, which take
/// milliseconds against a healthy database. A check still running then is
/// stuck, as on a write that waits on a lock an idle transaction holds.
///
/// Aborting one has a residual risk: a write stalled past this bound that
/// commits after its task was aborted, such as an incident whose
/// transaction the database completes anyway, never has its alert sent by
/// this engine. The next engine loads that state and adopts the transition
/// without alerting; the alert's outbox row, owned by this process, waits
/// for an engine of another process to take it over as it starts: the
/// other node's next engine, or this node's after a restart. It is not sent
/// if that start comes more than an hour later.
pub const HAND_OVER_DRAIN: Duration = Duration::from_secs(120);

/// One in this many of the checks that may run at once may be on request,
/// ahead of its slot.
const REQUEST_SHARE: usize = 4;

/// The engine could not run.
#[derive(Debug, Error)]
pub enum EngineError {
    /// Loading monitors and states at startup failed.
    #[error("could not load monitors at startup")]
    Startup(#[source] StorageError),
}

/// What every monitor task shares.
pub(crate) struct Shared {
    pub heartbeats_resume_at: std::sync::OnceLock<uptimefish_core::Timestamp>,
    pub config: EngineConfig,
    pub store: Arc<dyn Store>,
    pub probe: Arc<dyn Probe>,
    pub clock: Arc<dyn Clock>,
    pub counters: Arc<Counters>,
    pub ledger: Arc<Ledger>,
    pub permits: Arc<Semaphore>,
    /// Held besides one of `permits` by a check on request that runs ahead
    /// of its slot, so that many at once leave room for the schedule.
    pub request_permits: Arc<Semaphore>,
    pub alerts: Arc<Alerts>,
    pub windows: Arc<Windows>,
    /// Who this engine's alerts are written to the outbox as; `None` sends
    /// them from memory only.
    pub raiser: Option<Raiser>,
}

/// Runs checks, tracks state, raises incidents and sends alerts.
///
/// Build it with [`Engine::new`], take an [`EngineHandle`] for the API with
/// [`Engine::handle`], then call [`Engine::run`].
pub struct Engine {
    shared: Arc<Shared>,
    commands: mpsc::UnboundedReceiver<Command>,
    handle: EngineHandle,
    /// Cancelled once the engine has stopped checking.
    checks_stopped: CancellationToken,
}

impl fmt::Debug for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Engine")
            .field("config", &self.shared.config)
            .finish_non_exhaustive()
    }
}

impl Engine {
    /// An engine over `storage`, running checks with `checker` and sending
    /// alerts with `notifier`, normally a
    /// [`Dispatcher`](uptimefish_notify::Dispatcher). Use a
    /// [`MonotonicClock`](crate::MonotonicClock).
    pub fn new(
        config: EngineConfig,
        storage: Arc<dyn Storage>,
        checker: Checker,
        notifier: Arc<dyn Notifier>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, ConfigError> {
        Self::with_probe(config, storage, Arc::new(checker), notifier, clock)
    }

    /// Like [`Engine::new`], with checks run by `probe` rather than a
    /// [`Checker`]: the public demo's makes up results for its made-up
    /// monitors and checks everything else.
    pub fn with_probe(
        config: EngineConfig,
        storage: Arc<dyn Storage>,
        probe: Arc<dyn Probe>,
        notifier: Arc<dyn Notifier>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, ConfigError> {
        Self::with_store(
            config,
            Arc::new(StorageStore(storage)),
            probe,
            notifier,
            clock,
        )
    }

    /// Build an engine with a custom [`crate::EngineStore`] and [`Probe`].
    /// Pass an `Arc<Checker>` for the normal network checks.
    pub fn with_store(
        config: EngineConfig,
        store: Arc<dyn crate::EngineStore>,
        probe: Arc<dyn Probe>,
        notifier: Arc<dyn Notifier>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, ConfigError> {
        config.validate()?;
        let raiser = Raiser::new(&config);
        if raiser.is_none() {
            tracing::warn!(
                "no sender id or no randomness for the alert outbox; alerts are sent from memory, \
                 and one whose engine stops before it goes out is lost"
            );
        }
        let counters = Arc::new(Counters::default());
        let ledger = Arc::new(Ledger::new(clock.clone()));
        let alerts = Arc::new(Alerts::new(
            store.clone(),
            notifier,
            clock.clone(),
            config.clone(),
            counters.clone(),
        ));
        let suspend = config.suspend;
        let (tx, commands) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            heartbeats_resume_at: std::sync::OnceLock::new(),
            permits: Arc::new(Semaphore::new(config.max_concurrent_checks)),
            request_permits: Arc::new(Semaphore::new(
                (config.max_concurrent_checks / REQUEST_SHARE).max(1),
            )),
            config,
            store,
            probe,
            clock,
            counters: counters.clone(),
            ledger: ledger.clone(),
            alerts,
            windows: Arc::new(Windows::default()),
            raiser,
        });
        Ok(Self {
            shared,
            commands,
            handle: EngineHandle::new(tx, counters, ledger, suspend),
            checks_stopped: CancellationToken::new(),
        })
    }

    /// What its monitor tasks share, for tests that drive [`Tasks`]
    /// directly.
    #[cfg(test)]
    pub(crate) fn shared(&self) -> Arc<Shared> {
        self.shared.clone()
    }

    /// A handle for reporting changes and reading stats. Changes reported
    /// before [`Engine::run`] starts are queued.
    pub fn handle(&self) -> EngineHandle {
        self.handle.clone()
    }

    /// Resolves once this engine has stopped checking for good: it was
    /// stopped, its checks in flight have gone through the whole pipeline,
    /// storage writes included, or been aborted at the hand-over or
    /// shutdown deadline,
    /// and its maintenance-window, pruning and agent tasks have ended. Or it
    /// stopped before it started scheduling. Notifications it raised may
    /// still be on their way; [`Engine::run`] returns once they are done.
    ///
    /// Never resolves for an engine that is dropped without running.
    pub fn checks_stopped(&self) -> impl Future<Output = ()> + Send + 'static {
        self.checks_stopped.clone().cancelled_owned()
    }

    /// Runs until `shutdown` is cancelled, then stops gracefully: no new
    /// checks start, and checks in flight and pending notifications get
    /// [`EngineConfig::shutdown_grace`] to finish.
    ///
    /// Fails only if the monitors cannot be loaded at startup.
    pub async fn run(self, shutdown: CancellationToken) -> Result<(), EngineError> {
        self.run_with(shutdown, CancellationToken::new()).await
    }

    /// Like [`Engine::run`], with a second way to stop, for when this node
    /// hands its work over to another. Once `hand_over` is cancelled, the
    /// engine stops scheduling at once: no check, heartbeat deadline,
    /// maintenance claim, prune, agent mark or reconcile with storage
    /// starts after it, a reconcile's read under way is dropped, and changes
    /// reported after it are dropped. An engine still loading stops loading,
    /// and a maintenance start claim under way is dropped; one the database
    /// commits anyway loses its notice (see the `windows` module). What is
    /// already under way is not lost: checks in flight finish and go
    /// through the whole pipeline, storage writes included, and every alert
    /// and notice raised by a committed transition or claim is delivered,
    /// with its retries, unless another process's engine takes its outbox
    /// row over, when it stops at its next attempt. Checks still in flight
    /// [`HAND_OVER_DRAIN`] after the hand-over are aborted, and their
    /// monitors logged. Notifications are not cut short until `shutdown` is
    /// cancelled too, which gives them, and the checks if sooner,
    /// [`EngineConfig::shutdown_grace`] from then.
    ///
    /// [`Engine::checks_stopped`] resolves once the checks are done; this
    /// returns once the notifications are too.
    pub async fn run_with(
        self,
        shutdown: CancellationToken,
        hand_over: CancellationToken,
    ) -> Result<(), EngineError> {
        let span = tracing::info_span!("engine", location = %self.shared.config.location);
        self.run_inner(shutdown, hand_over).instrument(span).await
    }

    async fn run_inner(
        self,
        shutdown: CancellationToken,
        hand_over: CancellationToken,
    ) -> Result<(), EngineError> {
        let Self {
            shared,
            mut commands,
            handle,
            checks_stopped,
        } = self;
        // Commands only come from handles; this one is not needed to keep the
        // channel open, and dropping it lets `recv` end when the server drops
        // its own.
        drop(handle);
        // Cancelled however this returns, so nobody waits on it for ever.
        let checks_stopped = checks_stopped.drop_guard();
        // What the engine's own tasks stop on, cancelled once the engine
        // stops either way.
        let stop = shutdown.child_token();
        let grace = Grace::new(shutdown, shared.config.shutdown_grace);

        let starting = async {
            // Settings and states are read together: a monitor's settings
            // read with a state from before or after them could pair a
            // heartbeat with the failures of the check it replaced.
            let mut monitors = shared
                .store
                .active_monitors_with_states()
                .await
                .map_err(EngineError::Startup)?;
            if !shared.config.suspend.heartbeats
                && let Some(at) = shared
                    .store
                    .heartbeats_resume_at()
                    .await
                    .map_err(EngineError::Startup)?
            {
                shared.heartbeats_resume_at.get_or_init(|| at);
            }
            monitors.retain(|(record, _)| !shared.config.suspend.includes(record));
            tracing::info!(monitors = monitors.len(), "engine starting");
            // Read before any check, so none runs outside a window it is
            // in; whether a monitor is in maintenance comes from this read
            // alone. Starts are claimed by the windows task, after the
            // monitors are scheduled, and it retries a read that failed.
            let loaded = windows::read(&shared, &stop).await;
            Ok::<_, EngineError>((monitors, loaded))
        };
        let started = tokio::select! {
            biased;
            () = stop.cancelled() => None,
            () = hand_over.cancelled() => None,
            started = starting => Some(started?),
        };
        // Alerts other processes left unsent are taken over and queued
        // before any monitor is scheduled, so each goes out ahead of what
        // this engine's checks raise. Out of the select above: a claim
        // under way finishes, so the rows it took are not dropped unsent.
        let mut claims = None;
        if started.is_some()
            && let Some(mut claimer) = Claimer::new(&shared)
        {
            claims = claimer
                .at_startup(&stop, &hand_over)
                .await
                .map(|next| (claimer, next));
        }
        let started = started.filter(|_| !stop.is_cancelled() && !hand_over.is_cancelled());
        match started {
            Some((monitors, loaded)) => {
                let mut resync = Resync::new(
                    shared.store.clone(),
                    shared.config.monitor_resync,
                    &monitors,
                );
                let mut tasks = Tasks::new(shared.clone(), stop.clone(), hand_over.clone());
                for (record, state) in monitors {
                    let id = record.monitor.id;
                    let state = state.unwrap_or_default();
                    tasks.spawn(id, Some(Loaded { record, state }));
                }
                shared.ledger.start();
                let mut background = Background::spawn(&shared, &stop, loaded, claims);
                let mut commands_open = true;
                loop {
                    tokio::select! {
                        biased;
                        () = stop.cancelled() => break,
                        () = hand_over.cancelled() => break,
                        command = commands.recv(), if commands_open => match command {
                            Some(command) => {
                                if let Command::Removed(id) = command {
                                    resync.removed(id);
                                }
                                tasks.route(command);
                            }
                            None => commands_open = false,
                        },
                        Some(joined) = tasks.set.join_next_with_id() => tasks.reap(joined),
                        mut monitors = resync.read() => {
                            // Checked again, so a hand-over that began
                            // while the read ran starts nothing.
                            if stop.is_cancelled() || hand_over.is_cancelled() {
                                break;
                            }
                            monitors.retain(|(record, _)| !shared.config.suspend.includes(record));
                            let plan =
                                resync.plan(monitors, |id| tasks.has_task(id), tasks.active());
                            tasks.resync(plan);
                        }
                    }
                }
                if hand_over.is_cancelled() {
                    tracing::info!("handing over: no new checks; finishing the checks in flight");
                } else {
                    tracing::info!("engine stopping");
                }
                // Changes reported from now on are dropped, not queued.
                drop(commands);
                stop.cancel();
                shared.ledger.stop();
                background.stop_pruning_and_agents().await;
                let limit = DrainLimit::new(&grace, &hand_over);
                tasks.drain(&limit).await;
                background.finish_windows_and_claims(&limit).await;
            }
            None => {
                tracing::info!("engine stopped before it started");
                drop(commands);
            }
        }
        drop(checks_stopped);
        shared.alerts.shut_down(&grace).await;
        tracing::info!("engine stopped");
        Ok(())
    }
}

/// The engine's tasks besides the monitors'.
struct Background {
    maintenance: JoinHandle<()>,
    windows: JoinHandle<()>,
    agents: Option<JoinHandle<()>>,
    /// The claims at startup still unfinished, retried or continued from
    /// the background until they are done. Aborted if dropped, as when
    /// [`Engine::run`] is, so they never outlive the engine.
    claims: Option<AbortOnDropHandle<()>>,
}

impl Background {
    fn spawn(
        shared: &Arc<Shared>,
        stop: &CancellationToken,
        loaded: Option<Vec<MaintenanceWindow>>,
        claims: Option<(Claimer, Next)>,
    ) -> Self {
        Self {
            claims: claims.map(|(claimer, next)| {
                AbortOnDropHandle::new(tokio::spawn(
                    claimer.run(next, stop.clone()).in_current_span(),
                ))
            }),
            maintenance: tokio::spawn(
                maintenance::run(shared.clone(), stop.clone()).in_current_span(),
            ),
            windows: tokio::spawn(
                windows::run(shared.clone(), stop.clone(), loaded).in_current_span(),
            ),
            agents: (shared.config.agents_enabled && !shared.config.suspend.agents)
                .then(|| tokio::spawn(agents::run(shared.clone(), stop.clone()).in_current_span())),
        }
    }

    /// Stops pruning and the agent watch at once: they can wait for the
    /// next engine.
    async fn stop_pruning_and_agents(&mut self) {
        self.maintenance.abort();
        let _ = (&mut self.maintenance).await;
        if let Some(agents) = &mut self.agents {
            agents.abort();
            let _ = agents.await;
        }
    }

    /// Waits for the windows and claim tasks, already told to stop, until
    /// `limit` expires. A claim under way finishes, and its alerts are
    /// queued, unless the limit cuts it short.
    async fn finish_windows_and_claims(mut self, limit: &DrainLimit<'_>) {
        let finished = tokio::select! {
            biased;
            _ = &mut self.windows => true,
            () = limit.expired() => false,
        };
        if !finished {
            self.windows.abort();
            let _ = self.windows.await;
        }
        if let Some(mut claims) = self.claims {
            let finished = tokio::select! {
                biased;
                _ = &mut claims => true,
                () = limit.expired() => false,
            };
            if !finished {
                claims.abort();
                let _ = claims.await;
            }
        }
    }
}

/// How long a stop waits for work under way: as long as it takes, until
/// the server's shutdown begins, then [`EngineConfig::shutdown_grace`]
/// from then. Shared by the steps of one stop, so they share one deadline.
pub(crate) struct Grace {
    shutdown: CancellationToken,
    grace: Duration,
    deadline: OnceLock<Instant>,
}

impl Grace {
    fn new(shutdown: CancellationToken, grace: Duration) -> Self {
        Self {
            shutdown,
            grace,
            deadline: OnceLock::new(),
        }
    }

    /// Resolves once the grace has run out.
    pub async fn expired(&self) {
        self.shutdown.cancelled().await;
        let deadline = *self.deadline.get_or_init(|| Instant::now() + self.grace);
        tokio::time::sleep_until(deadline).await;
    }
}

/// How long a stop waits for the checks in flight: until its [`Grace`]
/// expires, or [`HAND_OVER_DRAIN`] after a hand-over, whichever comes
/// first. Notifications are not bound by it: they have the grace alone.
struct DrainLimit<'a> {
    grace: &'a Grace,
    hand_over: &'a CancellationToken,
    deadline: OnceLock<Instant>,
}

impl<'a> DrainLimit<'a> {
    fn new(grace: &'a Grace, hand_over: &'a CancellationToken) -> Self {
        Self {
            grace,
            hand_over,
            deadline: OnceLock::new(),
        }
    }

    /// Resolves once the limit has been reached.
    async fn expired(&self) {
        let handed_over = async {
            self.hand_over.cancelled().await;
            let deadline = *self
                .deadline
                .get_or_init(|| Instant::now() + HAND_OVER_DRAIN);
            tokio::time::sleep_until(deadline).await;
        };
        tokio::select! {
            () = self.grace.expired() => {}
            () = handed_over => {}
        }
    }
}

/// The monitor tasks and how to reach them.
pub(crate) struct Tasks {
    shared: Arc<Shared>,
    stop: CancellationToken,
    hand_over: CancellationToken,
    pub(crate) set: JoinSet<()>,
    /// The current task of each monitor. A monitor has at most one: a new
    /// one replaces it only once it has ended, or is ending.
    senders: HashMap<MonitorId, Sender>,
    ids: HashMap<task::Id, MonitorId>,
}

/// How to reach a monitor's task.
struct Sender {
    tx: MonitorSender,
    /// The task, which tells one start from the next, so a task that ended
    /// is never taken for the one that replaced it.
    task: task::Id,
    /// Whether the task holds the monitor as active: not paused, and found.
    active: Arc<AtomicBool>,
}

impl Tasks {
    pub(crate) fn new(
        shared: Arc<Shared>,
        stop: CancellationToken,
        hand_over: CancellationToken,
    ) -> Self {
        Self {
            shared,
            stop,
            hand_over,
            set: JoinSet::new(),
            senders: HashMap::new(),
            ids: HashMap::new(),
        }
    }

    /// Starts a task for `id`, replacing any it had. Without `loaded`, it
    /// loads the monitor itself.
    pub(crate) fn spawn(&mut self, id: MonitorId, loaded: Option<Loaded>) -> &MonitorSender {
        let (tx, rx) = MonitorSender::channel();
        let active = Arc::new(AtomicBool::new(false));
        let task = MonitorTask::new(id, self.shared.clone(), loaded, active.clone());
        let span = tracing::info_span!("monitor", id = %id);
        let run = task.run(rx, self.stop.clone(), self.hand_over.clone());
        let handle = self.set.spawn(run.instrument(span));
        self.ids.insert(handle.id(), id);
        let sender = Sender {
            tx,
            task: handle.id(),
            active,
        };
        &self.senders.entry(id).insert_entry(sender).into_mut().tx
    }

    /// Whether the monitor has a task that has not ended.
    pub(crate) fn has_task(&self, id: MonitorId) -> bool {
        self.senders.get(&id).is_some_and(|s| !s.tx.is_closed())
    }

    /// The monitors whose tasks, not ended, hold them as active.
    pub(crate) fn active(&self) -> impl Iterator<Item = MonitorId> + '_ {
        self.senders
            .iter()
            .filter(|(_, s)| !s.tx.is_closed() && s.active.load(Ordering::Relaxed))
            .map(|(&id, _)| id)
    }

    /// Carries out a reconcile's [`Plan`]: tells the tasks of monitors
    /// updated in storage, which reload them and their state unless they
    /// hold that update already, starts the monitors without a task from
    /// what was read, as at startup, and has the tasks of monitors no
    /// longer active reload them. Does nothing once the engine stops or
    /// hands over.
    pub(crate) fn resync(&mut self, plan: Plan) {
        if self.stop.is_cancelled() || self.hand_over.is_cancelled() {
            return;
        }
        for (record, state) in plan.changed {
            let id = record.monitor.id;
            if let Some(sender) = self.senders.get(&id)
                && sender.tx.send(Msg::Updated(record.updated_at)).is_ok()
            {
                continue;
            }
            tracing::debug!(%id, "monitor found in storage; scheduling it");
            let state = state.unwrap_or_default();
            self.spawn(id, Some(Loaded { record, state }));
        }
        for id in plan.gone {
            if let Some(sender) = self.senders.get(&id) {
                // If it has ended, the reap cleans up after it.
                let _ = sender.tx.send(Msg::Gone);
            }
        }
    }

    /// Sends `msg` to the monitor's task, starting one if it has none.
    fn send(&mut self, id: MonitorId, msg: Msg) {
        let msg = match self.senders.get(&id).map(|s| &s.tx) {
            Some(tx) => match tx.send(msg) {
                Ok(()) => return,
                Err(mpsc::error::SendError(msg)) => msg,
            },
            None => msg,
        };
        // A new task loads the monitor first, so a reload is implied.
        let tx = self.spawn(id, None);
        if !matches!(msg, Msg::Reload) {
            let _ = tx.send(msg);
        }
    }

    pub(crate) fn route(&mut self, command: Command) {
        tracing::debug!(?command, "change reported");
        match command {
            Command::Changed(id) => self.send(id, Msg::Reload),
            Command::Heartbeat(id, at) => self.send(id, Msg::Heartbeat(at)),
            Command::MaintenanceChanged => self.shared.windows.changed(),
            Command::AgentResult(result, ack) => {
                self.send(result.monitor, Msg::AgentResult(result, ack));
            }
            Command::CheckNow(id, request) => {
                // A monitor without a task is one this engine does not
                // check: paused, suspended or gone. A request must not start
                // a task for it, so it is dropped, which answers it.
                if let Some(sender) = self.senders.get(&id) {
                    let _ = sender.tx.send(Msg::CheckNow(request));
                }
            }
            Command::Removed(id) => {
                if let Some(sender) = self.senders.remove(&id) {
                    let _ = sender.tx.send(Msg::Remove);
                }
            }
        }
    }

    /// Cleans up after a task that ended, restarting it if it panicked.
    /// Only the monitor's current task is cleaned up or restarted: one
    /// already replaced, as when a reconcile or a change started a new task
    /// before this one was reaped, leaves the new one alone.
    pub(crate) fn reap(&mut self, joined: Result<(task::Id, ()), task::JoinError>) {
        let task_id = match &joined {
            Ok((id, ())) => *id,
            Err(error) => error.id(),
        };
        let Some(monitor) = self.ids.remove(&task_id) else {
            return;
        };
        if self.senders.get(&monitor).is_none_or(|s| s.task != task_id) {
            return;
        }
        if let Err(error) = joined
            && error.is_panic()
        {
            tracing::error!(%monitor, "monitor task panicked; restarting it");
            self.spawn(monitor, None);
            return;
        }
        if self.senders.get(&monitor).is_some_and(|s| s.tx.is_closed()) {
            self.senders.remove(&monitor);
        }
    }

    /// Lets tasks finish their current check until `grace` expires, then
    /// aborts them.
    async fn drain(&mut self, limit: &DrainLimit<'_>) {
        self.senders.clear();
        let (set, ids) = (&mut self.set, &mut self.ids);
        let finished = tokio::select! {
            biased;
            () = async {
                while let Some(joined) = set.join_next_with_id().await {
                    let id = match joined {
                        Ok((id, ())) => id,
                        Err(error) => error.id(),
                    };
                    ids.remove(&id);
                }
            } => true,
            () = limit.expired() => false,
        };
        if !finished {
            let mut monitors: Vec<MonitorId> = self.ids.values().copied().collect();
            monitors.sort_unstable();
            let monitors: Vec<String> = monitors.iter().map(ToString::to_string).collect();
            let monitors = monitors.join(", ");
            if limit.hand_over.is_cancelled() && !limit.grace.shutdown.is_cancelled() {
                tracing::warn!(
                    %monitors,
                    "checks still running at the hand-over deadline; abandoning them"
                );
            } else {
                tracing::warn!(
                    %monitors,
                    "checks still running at the shutdown deadline; abandoning them"
                );
            }
            self.set.shutdown().await;
        }
    }
}

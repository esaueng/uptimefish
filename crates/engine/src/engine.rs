//! The engine: startup, routing changes to monitor tasks, and shutdown.

use std::collections::HashMap;
use std::fmt;
use std::sync::Arc;

use thiserror::Error;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::{self, JoinSet};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use tracing::Instrument;
use uptimefish_checker::Checker;
use uptimefish_core::MonitorId;
use uptimefish_notify::Dispatcher;
use uptimefish_storage::{Storage, StorageError};

use crate::agents;
use crate::alert::Alerts;
use crate::clock::Clock;
use crate::config::{ConfigError, EngineConfig};
use crate::handle::{Command, Counters, EngineHandle};
use crate::ledger::Ledger;
use crate::maintenance;
use crate::monitor_task::{Loaded, MonitorTask, Msg};
use crate::ports::{Notifier, Probe};
use crate::store::{StorageStore, Store};
use crate::windows::{self, Windows};

/// The engine could not run.
#[derive(Debug, Error)]
pub enum EngineError {
    /// Loading monitors and states at startup failed.
    #[error("could not load monitors at startup")]
    Startup(#[source] StorageError),
}

/// What every monitor task shares.
pub(crate) struct Shared {
    pub config: EngineConfig,
    pub store: Arc<dyn Store>,
    pub probe: Arc<dyn Probe>,
    pub clock: Arc<dyn Clock>,
    pub counters: Arc<Counters>,
    pub ledger: Arc<Ledger>,
    pub permits: Arc<Semaphore>,
    pub alerts: Arc<Alerts>,
    pub windows: Arc<Windows>,
}

/// Runs checks, tracks state, raises incidents and sends alerts.
///
/// Build it with [`Engine::new`], take an [`EngineHandle`] for the API with
/// [`Engine::handle`], then call [`Engine::run`].
pub struct Engine {
    shared: Arc<Shared>,
    commands: mpsc::UnboundedReceiver<Command>,
    handle: EngineHandle,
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
    /// alerts with `dispatcher`. Use a [`MonotonicClock`](crate::MonotonicClock).
    pub fn new(
        config: EngineConfig,
        storage: Arc<dyn Storage>,
        checker: Checker,
        dispatcher: Arc<Dispatcher>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, ConfigError> {
        Self::from_parts(
            config,
            Arc::new(StorageStore(storage)),
            Arc::new(checker),
            dispatcher,
            clock,
        )
    }

    pub(crate) fn from_parts(
        config: EngineConfig,
        store: Arc<dyn Store>,
        probe: Arc<dyn Probe>,
        notifier: Arc<dyn Notifier>,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, ConfigError> {
        config.validate()?;
        let counters = Arc::new(Counters::default());
        let ledger = Arc::new(Ledger::new(clock.clone()));
        let alerts = Arc::new(Alerts::new(
            store.clone(),
            notifier,
            clock.clone(),
            config.clone(),
            counters.clone(),
        ));
        let (tx, commands) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            permits: Arc::new(Semaphore::new(config.max_concurrent_checks)),
            config,
            store,
            probe,
            clock,
            counters: counters.clone(),
            ledger: ledger.clone(),
            alerts,
            windows: Arc::new(Windows::default()),
        });
        Ok(Self {
            shared,
            commands,
            handle: EngineHandle::new(tx, counters, ledger),
        })
    }

    /// A handle for reporting changes and reading stats. Changes reported
    /// before [`Engine::run`] starts are queued.
    pub fn handle(&self) -> EngineHandle {
        self.handle.clone()
    }

    /// Runs until `shutdown` is cancelled, then stops gracefully: no new
    /// checks start, and checks in flight and pending notifications get
    /// [`EngineConfig::shutdown_grace`] to finish.
    ///
    /// Fails only if the monitors cannot be loaded at startup.
    pub async fn run(self, shutdown: CancellationToken) -> Result<(), EngineError> {
        self.run_with(shutdown, CancellationToken::new()).await
    }

    /// Like [`Engine::run`], with a second way to stop that cannot wait.
    /// Once `abandon` is cancelled, before `shutdown` or during its grace,
    /// the engine stops as it would for `shutdown`, but at once: checks in
    /// flight are dropped before they store anything more, and so are
    /// pending notifications. Cancelling `shutdown` as well is not needed.
    ///
    /// The server abandons when this node may no longer send alerts, so
    /// that no state, incident or alert from it lands after another node
    /// may have taken over.
    pub async fn run_with(
        self,
        shutdown: CancellationToken,
        abandon: CancellationToken,
    ) -> Result<(), EngineError> {
        let span = tracing::info_span!("engine", location = %self.shared.config.location);
        self.run_inner(shutdown, abandon).instrument(span).await
    }

    async fn run_inner(
        self,
        shutdown: CancellationToken,
        abandon: CancellationToken,
    ) -> Result<(), EngineError> {
        let Self {
            shared,
            mut commands,
            handle,
        } = self;
        // Commands only come from handles; this one is not needed to keep the
        // channel open, and dropping it lets `recv` end when the server drops
        // its own.
        drop(handle);
        // What the engine's own tasks stop on, cancelled once the engine
        // stops either way.
        let stop = shutdown.child_token();

        let loading = async {
            tokio::try_join!(shared.store.active_monitors(), shared.store.states())
                .map_err(EngineError::Startup)
        };
        let (monitors, states) = tokio::select! {
            biased;
            () = stop.cancelled() => return Ok(()),
            () = abandon.cancelled() => return Ok(()),
            loaded = loading => loaded?,
        };
        let mut states: HashMap<_, _> = states.into_iter().collect();
        tracing::info!(monitors = monitors.len(), "engine starting");
        // Before any check, so none runs outside a window it is in.
        // The windows task retries what this could not do.
        let loaded = windows::reload(&shared).await;

        let mut tasks = Tasks::new(shared.clone(), stop.clone());
        for record in monitors {
            let id = record.monitor.id;
            let state = states.remove(&id).unwrap_or_default();
            tasks.spawn(id, Some(Loaded { record, state }));
        }
        shared.ledger.start();
        let maintenance =
            tokio::spawn(maintenance::run(shared.clone(), stop.clone()).in_current_span());
        let windows =
            tokio::spawn(windows::run(shared.clone(), stop.clone(), loaded).in_current_span());
        let agents = shared
            .config
            .agents_enabled
            .then(|| tokio::spawn(agents::run(shared.clone(), stop.clone()).in_current_span()));

        let mut commands_open = true;
        loop {
            tokio::select! {
                biased;
                () = stop.cancelled() => break,
                () = abandon.cancelled() => break,
                command = commands.recv(), if commands_open => match command {
                    Some(command) => tasks.route(command),
                    None => commands_open = false,
                },
                Some(joined) = tasks.set.join_next_with_id() => tasks.reap(joined),
            }
        }

        tracing::info!("engine stopping");
        stop.cancel();
        shared.ledger.stop();
        let deadline = Instant::now() + shared.config.shutdown_grace;
        tasks.drain(deadline, &abandon).await;
        shared.alerts.shut_down(deadline, &abandon).await;
        maintenance.abort();
        let _ = maintenance.await;
        windows.abort();
        let _ = windows.await;
        if let Some(agents) = agents {
            agents.abort();
            let _ = agents.await;
        }
        tracing::info!("engine stopped");
        Ok(())
    }
}

/// The monitor tasks and how to reach them.
struct Tasks {
    shared: Arc<Shared>,
    stop: CancellationToken,
    set: JoinSet<()>,
    senders: HashMap<MonitorId, mpsc::UnboundedSender<Msg>>,
    ids: HashMap<task::Id, MonitorId>,
}

impl Tasks {
    fn new(shared: Arc<Shared>, stop: CancellationToken) -> Self {
        Self {
            shared,
            stop,
            set: JoinSet::new(),
            senders: HashMap::new(),
            ids: HashMap::new(),
        }
    }

    /// Starts a task for `id`. Without `loaded`, it loads the monitor itself.
    fn spawn(&mut self, id: MonitorId, loaded: Option<Loaded>) -> &mpsc::UnboundedSender<Msg> {
        let (tx, rx) = mpsc::unbounded_channel();
        let task = MonitorTask::new(id, self.shared.clone(), loaded);
        let span = tracing::info_span!("monitor", id = %id);
        let handle = self
            .set
            .spawn(task.run(rx, self.stop.clone()).instrument(span));
        self.ids.insert(handle.id(), id);
        self.senders.entry(id).insert_entry(tx).into_mut()
    }

    /// Sends `msg` to the monitor's task, starting one if it has none.
    fn send(&mut self, id: MonitorId, msg: Msg) {
        let msg = match self.senders.get(&id) {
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

    fn route(&mut self, command: Command) {
        tracing::debug!(?command, "change reported");
        match command {
            Command::Changed(id) => self.send(id, Msg::Reload),
            Command::Heartbeat(id, at) => self.send(id, Msg::Heartbeat(at)),
            Command::MaintenanceChanged => self.shared.windows.changed(),
            Command::AgentResult(result, ack) => {
                self.send(result.monitor, Msg::AgentResult(result, ack));
            }
            Command::Removed(id) => {
                if let Some(tx) = self.senders.remove(&id) {
                    let _ = tx.send(Msg::Remove);
                }
            }
        }
    }

    /// Cleans up after a task that ended, restarting it if it panicked.
    fn reap(&mut self, joined: Result<(task::Id, ()), task::JoinError>) {
        let task_id = match &joined {
            Ok((id, ())) => *id,
            Err(error) => error.id(),
        };
        let Some(monitor) = self.ids.remove(&task_id) else {
            return;
        };
        if let Err(error) = joined
            && error.is_panic()
        {
            tracing::error!(%monitor, "monitor task panicked; restarting it");
            if self.senders.contains_key(&monitor) {
                self.spawn(monitor, None);
            }
            return;
        }
        if self.senders.get(&monitor).is_some_and(|tx| tx.is_closed()) {
            self.senders.remove(&monitor);
        }
    }

    /// Lets tasks finish their current check until `deadline`, or until
    /// `abandon` is cancelled, then aborts them.
    async fn drain(&mut self, deadline: Instant, abandon: &CancellationToken) {
        self.senders.clear();
        let set = &mut self.set;
        let finished = tokio::select! {
            biased;
            () = abandon.cancelled() => false,
            waited = tokio::time::timeout_at(deadline, async {
                while set.join_next().await.is_some() {}
            }) => waited.is_ok(),
        };
        if !finished {
            if abandon.is_cancelled() {
                tracing::info!(running = self.set.len(), "abandoning checks in flight");
            } else {
                tracing::warn!(
                    running = self.set.len(),
                    "checks still running at the shutdown deadline; abandoning them"
                );
            }
            self.set.shutdown().await;
        }
    }
}

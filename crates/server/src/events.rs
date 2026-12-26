//! Connects the API's change notifications to the engine.
//!
//! Without a `[witness]` section one engine runs from start to shutdown.
//! With one, the [`supervisor`](crate::supervisor) starts a new engine each
//! time this node becomes active, and none runs while it is passive, so
//! the API reaches whichever engine is current.

use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use uptimefish_api::{AgentResultsHandled, CheckNowFinished, MonitorEvents};
use uptimefish_core::{CheckResult, MonitorId, Timestamp};
use uptimefish_engine::{EngineHandle, EngineStats, Throughput};

use crate::witness::{Figures, PEER_POLL_EVERY, PEER_REQUEST_TIMEOUT};
use tokio::sync::watch;
use tokio::time::Instant;

/// An authenticated request proves the peer can still reach us even
/// when we cannot poll it. The previous reply and the next request can
/// each spend nearly a full timeout in transit. Reserve the poll interval
/// as well, so starting the next request need not be instantaneous.
#[derive(Debug, Clone, Default)]
pub(crate) struct PeerContact(Arc<RwLock<Option<Instant>>>);

impl PeerContact {
    pub fn note(&self) {
        let mut deadline = self.0.write().unwrap_or_else(PoisonError::into_inner);
        *deadline = Some(Instant::now() + PEER_POLL_EVERY + 2 * PEER_REQUEST_TIMEOUT);
    }

    pub fn until(&self, now: Instant) -> Option<Instant> {
        self.0
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .filter(|&at| at > now)
    }
}

/// The engine that runs now, or ran last. Cheap to clone.
#[derive(Debug, Clone, Default)]
pub struct CurrentEngine {
    handle: Arc<RwLock<Option<EngineHandle>>>,
    checking: Option<watch::Receiver<bool>>,
    pub(crate) contact: PeerContact,
    pub(crate) journal: crate::degraded::activation::Gate,
}

impl CurrentEngine {
    pub(crate) fn supervised(checking: watch::Receiver<bool>) -> Self {
        Self {
            checking: Some(checking),
            ..Self::default()
        }
    }

    /// Without a supervisor signal, do not infer idleness while loading.
    pub(crate) fn checking(&self) -> bool {
        self.checking.as_ref().is_none_or(|rx| *rx.borrow())
    }

    /// The handle of the engine that runs now or ran last; `None` before
    /// the first one starts.
    pub fn get(&self) -> Option<EngineHandle> {
        self.handle
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    pub(crate) fn set(&self, handle: EngineHandle) {
        *self.handle.write().unwrap_or_else(PoisonError::into_inner) = Some(handle);
    }

    /// Whether the current engine schedules checks: it has loaded its
    /// monitors and has not begun to stop or hand over.
    pub fn scheduling(&self) -> bool {
        self.get().is_some_and(|engine| engine.scheduling())
    }

    /// The engine's counters, counted since it started; all zero before
    /// the first engine starts.
    pub fn stats(&self) -> EngineStats {
        self.get().map(|engine| engine.stats()).unwrap_or_default()
    }
}

/// Forwards what the API commits to the current engine. See the
/// [supervisor's docs](crate::supervisor) for what happens while none runs.
impl MonitorEvents for CurrentEngine {
    fn monitor_changed(&self, id: MonitorId) {
        if let Some(engine) = self.get() {
            engine.monitor_changed(id);
        }
    }

    fn monitor_removed(&self, id: MonitorId) {
        if let Some(engine) = self.get() {
            engine.monitor_removed(id);
        }
    }

    fn heartbeat(&self, id: MonitorId, at: Timestamp) {
        if let Some(engine) = self.get() {
            engine.heartbeat(id, at);
        }
    }

    fn maintenance_changed(&self) {
        if let Some(engine) = self.get() {
            engine.maintenance_changed();
        }
    }

    fn agent_results(&self, results: Vec<CheckResult>) -> AgentResultsHandled {
        match self.get() {
            Some(engine) => Box::pin(engine.agent_results(results)),
            None => Box::pin(std::future::ready(false)),
        }
    }

    /// Only an engine that is scheduling is asked. One still loading would
    /// keep the request until it is done, which a database that does not
    /// answer can put off for good, and a person is waiting.
    fn check_now(&self, id: MonitorId) -> CheckNowFinished {
        match self.get() {
            Some(engine) if engine.scheduling() => Box::pin(engine.check_now(id)),
            _ => Box::pin(std::future::ready(None)),
        }
    }
}

/// The current engine's figures. Before the first engine starts they read
/// as not started, so none are sent; a passive node sends `0 / 0` instead
/// (see [`crate::witness`]). Each engine has its own ledger, whose window
/// starts when that engine does, so no slot is ever expected of an engine
/// that was stopped.
impl Figures for CurrentEngine {
    fn throughput(&self, window: Duration) -> Throughput {
        match self.get() {
            Some(engine) => engine.throughput(window),
            None => Throughput {
                started: false,
                span: Duration::ZERO,
                expected: 0,
                stored: 0,
                booked_per_minute: 0.0,
            },
        }
    }
}

/// A new engine over an empty in-memory database, with the default
/// settings.
#[cfg(test)]
pub(crate) async fn test_engine() -> uptimefish_engine::Engine {
    use crate::config::{Config, DatabaseUrl, NOTIFICATION_TIMEOUT};
    use crate::database::Database;

    let config = Config::from_sources(
        None,
        Vec::new(),
        |_| unreachable!(),
        || DatabaseUrl::SqliteMemory,
    )
    .unwrap();
    let store = uptimefish_storage::SqliteStore::open_in_memory()
        .await
        .unwrap();
    let checker = uptimefish_checker::Checker::new(config.checker_config()).unwrap();
    let dispatcher = uptimefish_notify::Dispatcher::new(
        config.checks.network.clone(),
        NOTIFICATION_TIMEOUT,
        None,
    )
    .unwrap();
    uptimefish_engine::Engine::new(
        config.engine_config(),
        Database::Sqlite(store).storage(),
        checker,
        Arc::new(dispatcher),
        Arc::new(uptimefish_engine::MonotonicClock::new()),
    )
    .unwrap()
}

#[cfg(test)]
mod tests {
    use tokio_util::sync::CancellationToken;
    use uptimefish_core::LocationId;

    use super::*;

    const WINDOW: Duration = Duration::from_secs(300);

    /// Before any engine, after one stops, and before the next has started,
    /// the figures read as not started, so no slot counts while none runs,
    /// and what the API reports is dropped rather than queued.
    #[tokio::test]
    async fn no_engine_and_a_stopped_engine_count_nothing_and_take_nothing() {
        let current = CurrentEngine::default();
        assert!(!current.throughput(WINDOW).started);
        assert_eq!(current.stats(), EngineStats::default());
        current.monitor_changed(MonitorId(1));
        assert!(!current.agent_results(Vec::new()).await);
        assert_eq!(current.check_now(MonitorId(1)).await, None);

        let first = test_engine().await;
        current.set(first.handle());
        // One that has not started scheduling is not waited for.
        assert_eq!(current.check_now(MonitorId(1)).await, None);
        let stop = CancellationToken::new();
        let run = tokio::spawn(first.run(stop.clone()));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        assert!(!current.scheduling());
        while !current.throughput(WINDOW).started {
            assert!(tokio::time::Instant::now() < deadline, "never started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(current.scheduling());
        stop.cancel();
        run.await.unwrap().unwrap();
        assert!(!current.throughput(WINDOW).started);
        assert!(!current.scheduling());
        // Its queue is closed: changes are dropped, results not taken.
        current.monitor_changed(MonitorId(1));
        current.heartbeat(MonitorId(1), Timestamp::from_unix_millis(1));
        current.maintenance_changed();
        let pushed = CheckResult {
            monitor: MonitorId(1),
            location: LocationId(uptimefish_core::AGENT_LOCATION_MIN),
            started_at: Timestamp::from_unix_millis(1),
            elapsed: Duration::from_millis(1),
            outcome: uptimefish_core::Outcome::Up { status: None },
            tls_days_remaining: None,
        };
        assert!(!current.agent_results(vec![pushed]).await);
        assert_eq!(current.check_now(MonitorId(1)).await, None);

        // The next engine counts from its own start.
        let second = test_engine().await;
        current.set(second.handle());
        assert!(!current.throughput(WINDOW).started);
        let stop = CancellationToken::new();
        let run = tokio::spawn(second.run(stop.clone()));
        while !current.throughput(WINDOW).started {
            assert!(tokio::time::Instant::now() < deadline, "never started");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let counts = current.throughput(WINDOW);
        assert_eq!((counts.span, counts.expected), (Duration::ZERO, 0));
        stop.cancel();
        run.await.unwrap().unwrap();
    }
}

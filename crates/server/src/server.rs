//! Starting the service and stopping it gracefully.

use std::future::IntoFuture;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uptimefish_api::mesh::{Tailscale, Twingate};
use uptimefish_api::{ApiState, Clock as ApiClock, SystemClock};
use uptimefish_checker::Checker;
use uptimefish_engine::{Clock as EngineClock, Engine, EngineError, EngineHandle, MonotonicClock};
use uptimefish_notify::{Dispatcher, Notifier};
use uptimefish_storage::{Storage, StorageError};

use crate::app::{self, Health};
use crate::config::{Config, NOTIFICATION_TIMEOUT, SHUTDOWN_GRACE};
use crate::database::Database;
use crate::events::CurrentEngine;
use crate::supervisor::{self, Builder};
use crate::witness::peer::PeerEndpoint;
use crate::witness::{self, Timing, Witness, WitnessState};

/// Extra time, beyond [`SHUTDOWN_GRACE`], before shutdown stops waiting for
/// the engine and open connections.
const SHUTDOWN_MARGIN: Duration = Duration::from_secs(2);
/// Longest wait for database connections still in use to be returned at
/// shutdown, for example by a request stuck on a lock.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

/// Replacements for the clocks and the witness client's timings, for tests
/// that move time forward. The defaults are the system clock for the API, a
/// [`MonotonicClock`] for the engine, and [`Timing::DEFAULT`].
#[derive(Default)]
pub struct Hooks {
    pub api_clock: Option<Arc<dyn ApiClock>>,
    pub engine_clock: Option<Arc<dyn EngineClock>>,
    pub witness_timing: Option<Timing>,
    /// Isolate standby journal files in server integration tests.
    pub spool_root: Option<std::path::PathBuf>,
}

/// The service could not start.
#[derive(Debug, Error)]
pub enum StartError {
    #[error("could not open the database")]
    Database(#[source] StorageError),
    #[error("could not prepare the database")]
    Setup(#[source] StorageError),
    /// With `[database] migrate = false` the server never writes as it
    /// starts, so it cannot make the default account.
    #[error(
        "the database has no account yet, and with [database] migrate = false this node never creates one; \
         start a server with migrate = true against the primary first, or run `uptimefish create-user` there"
    )]
    NoAccount,
    #[error("could not build the checker")]
    Checker(#[from] uptimefish_checker::BuildError),
    #[error("could not build the notification dispatcher")]
    Dispatcher(#[from] uptimefish_notify::BuildError),
    #[error("invalid engine settings")]
    Engine(#[from] uptimefish_engine::ConfigError),
    #[error("could not build the witness client")]
    Witness(#[from] witness::BuildError),
    #[error("could not listen on {addr}")]
    Listen {
        addr: SocketAddr,
        #[source]
        source: io::Error,
    },
}

/// The service stopped because something failed.
#[derive(Debug, Error)]
pub enum ServeError {
    #[error("paired node A lost PostgreSQL connectivity for 90 seconds")]
    PrimaryUnavailable,
    #[error("the HTTP server failed")]
    Http(#[source] io::Error),
    #[error("the engine failed")]
    Engine(#[source] EngineError),
    #[error("the engine stopped unexpectedly")]
    EngineStopped,
    #[error("a server task panicked")]
    Panicked(#[source] tokio::task::JoinError),
}

/// A started service.
#[derive(Debug)]
pub struct Running {
    addr: SocketAddr,
    peer_addr: Option<SocketAddr>,
    shutdown: CancellationToken,
    engine: CurrentEngine,
    witness: Option<watch::Receiver<WitnessState>>,
    task: JoinHandle<Result<(), ServeError>>,
}

impl Running {
    /// The address the server listens on.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// The address the peer listener listens on, with a peer.
    pub fn peer_addr(&self) -> Option<SocketAddr> {
        self.peer_addr
    }

    /// Cancelling this token starts a graceful shutdown.
    pub fn shutdown_token(&self) -> CancellationToken {
        self.shutdown.clone()
    }

    /// The handle of the engine that runs now, or ran last, for its stats.
    /// `None` with a `[witness]` section until this node first becomes
    /// active.
    pub fn engine(&self) -> Option<EngineHandle> {
        self.engine.get()
    }

    /// The alert lease as the witness client last saw it, when a
    /// `[witness]` section is configured.
    pub fn witness(&self) -> Option<watch::Receiver<WitnessState>> {
        self.witness.clone()
    }

    /// Waits until the service has stopped, after a shutdown or a failure,
    /// and the database is closed.
    pub async fn wait(self) -> Result<(), ServeError> {
        self.task.await.map_err(ServeError::Panicked)?
    }

    /// Starts a graceful shutdown and waits for it.
    pub async fn shutdown(self) -> Result<(), ServeError> {
        self.shutdown.cancel();
        self.wait().await
    }
}

/// Overrides for embedding the server. The normal API and engine share
/// `notifier`. Only a journal-backed engine calls `standby_notifier`, with
/// the replica it actually loaded. The factory must not block or send.
/// The server still owns lease checks, journal replay and readiness.
pub struct Integration {
    /// Replace the API and web routes. Provide /healthz and leave /readyz
    /// to the server. Use the supplied state for engine events and storage.
    pub routes: Box<dyn FnOnce(ApiState) -> axum::Router + Send>,
    /// Replaces the built-in dispatcher, including its SMTP configuration.
    pub notifier: Arc<dyn Notifier>,
    /// Build a notifier for each standby run, including after recovery.
    pub standby_notifier: StandbyNotifier,
}

/// The argument is the verified standby, not the unavailable primary.
pub type StandbyNotifier = Arc<dyn Fn(Arc<dyn Storage>) -> Arc<dyn Notifier> + Send + Sync>;

/// Opens storage, builds the engine and API, and starts serving.
///
/// Returns once the server listens; checks and requests run in the
/// background until [`Running::shutdown`] or a failure.
pub async fn start(config: &Config, hooks: Hooks) -> Result<Running, StartError> {
    start_inner(config, hooks, None, None).await
}

/// Like [`start`], with application routes and notification delivery supplied
/// by the caller. This does not change database migration settings.
pub async fn start_with(
    config: &Config,
    hooks: Hooks,
    integration: Integration,
) -> Result<Running, StartError> {
    start_inner(config, hooks, Some(integration), None).await
}

/// Like [`start_with`], with one engine limits source shared across
/// normal scheduling, lease changes and journal-backed standby runs.
/// API limits remain the responsibility of the supplied routes.
pub async fn start_with_limits(
    config: &Config,
    hooks: Hooks,
    integration: Integration,
    limits: Arc<dyn uptimefish_engine::LimitsSource>,
) -> Result<Running, StartError> {
    start_inner(config, hooks, Some(integration), Some(limits)).await
}

async fn start_inner(
    config: &Config,
    hooks: Hooks,
    integration: Option<Integration>,
    limits: Option<Arc<dyn uptimefish_engine::LimitsSource>>,
) -> Result<Running, StartError> {
    let api_clock = hooks.api_clock.unwrap_or_else(|| Arc::new(SystemClock));
    let engine_clock = hooks
        .engine_clock
        .unwrap_or_else(|| Arc::new(MonotonicClock::new()));

    // Cold starts can read from the standby. The API, peer and normal engine
    // must never write to it, even if the primary is still down.
    if let Some(standby) = &config.standby_url {
        crate::config::validate_standby(
            &config.database,
            standby,
            config.migrate,
            config.witness.as_ref(),
        )
        .map_err(|reason| StartError::Database(StorageError::Invalid(reason)))?;
    }
    let root = hooks
        .spool_root
        .unwrap_or_else(|| std::path::Path::new(crate::config::DATA_DIR).join("spool"));
    // A pending journal needs only its verified primary. Do not wait
    // for a failed local standby before making replay possible.
    let recovery_primary = if config.standby_url.is_some() {
        crate::degraded::recovery::bootstrap(&root, &config.database)
            .await
            .map_err(StartError::Setup)?
    } else {
        None
    };
    let (database, bootstrap, primary_cluster) = match recovery_primary {
        Some((db, cluster)) => (Database::Postgres(db), &config.database, Some(cluster)),
        None => {
            let url = config.standby_url.as_ref().unwrap_or(&config.database);
            (
                Database::open(url, config.migrate)
                    .await
                    .map_err(StartError::Database)?,
                url,
                None,
            )
        }
    };
    if config.migrate {
        tracing::info!(database = %config.database, "database open and migrated");
    } else {
        tracing::info!(
            database = %bootstrap,
            "database open; not migrating, and its migrations match this build"
        );
    }
    let storage = database.storage();
    let account = if config.migrate {
        storage
            .ensure_default_account(api_clock.now())
            .await
            .map_err(StartError::Setup)?
    } else {
        // Reads only: the schema and its first rows belong to the server
        // that migrates.
        storage
            .default_account()
            .await
            .map_err(StartError::Setup)?
            .ok_or(StartError::NoAccount)?
    };
    tracing::debug!(account = account.id.get(), "default account ready");
    if storage.count_users().await.map_err(StartError::Setup)? == 0 {
        tracing::info!(
            "no users yet: open {} to create the owner account, or run `uptimefish create-user --role owner`",
            config.server.base_url
        );
    }

    // An A that keeps answering peers while it cannot reach PostgreSQL
    // prevents B from qualifying even after the lease expires.
    let primary_watch = match (
        &config.database,
        config.witness.as_ref().and_then(|w| w.peer.as_ref()),
    ) {
        (crate::config::DatabaseUrl::Postgres(url), Some(peer))
            if peer.node == witness::Node::A =>
        {
            Some(
                crate::degraded::detect::Endpoint::new(url.expose())
                    .map_err(StartError::Database)?,
            )
        }
        _ => None,
    };
    let probes = match (&config.database, &config.standby_url) {
        (
            crate::config::DatabaseUrl::Postgres(primary),
            Some(crate::config::DatabaseUrl::Postgres(standby)),
        ) => Some(
            crate::degraded::detect::Databases::new(primary.expose(), standby.expose())
                .map_err(StartError::Database)?,
        ),
        _ => None,
    };
    let database = if config.standby_url.is_some() && primary_cluster.is_none() {
        database.close().await;
        let crate::config::DatabaseUrl::Postgres(primary) = &config.database else {
            return Err(StartError::Database(StorageError::Invalid(
                "standby needs a Postgres primary",
            )));
        };
        Database::Postgres(
            uptimefish_storage::PostgresStore::connect_lazy_verified(primary.expose())
                .map_err(StartError::Database)?,
        )
    } else {
        database
    };
    let storage = database.storage();
    let checker = Checker::new(config.checker_config())?;
    let dispatcher: Arc<dyn Notifier> = match &integration {
        Some(custom) => custom.notifier.clone(),
        None => Arc::new(Dispatcher::new(
            config.checks.network.clone(),
            NOTIFICATION_TIMEOUT,
            config.smtp.as_ref(),
        )?),
    };
    // The engine's clock, so the start and the engine's times compare.
    let started_at = engine_clock.now();
    let (checking, checking_rx) = watch::channel(false);
    let current = CurrentEngine::supervised(checking_rx.clone());
    let replica = match &config.standby_url {
        Some(crate::config::DatabaseUrl::Postgres(url)) => {
            crate::degraded::activation::Replica::configure(
                url.expose(),
                root,
                &current.journal,
                config.spool.limits(),
                primary_cluster,
            )
            .await
            .map_err(StartError::Setup)?
        }
        _ => {
            crate::degraded::recovery::startup(root, storage.clone())
                .await
                .map_err(StartError::Setup)?;
            None
        }
    };
    // With a witness, the lease decides when an engine runs.
    let lease = config
        .witness
        .as_ref()
        .map(|_| watch::channel(WitnessState::START));
    // Once: every engine this process builds shares its alerts' sender.
    let mut engine_config = config.engine_config();
    if let Some(limits) = limits {
        engine_config.limits = limits;
    }
    // Built here either way, so bad settings stop the start. With a
    // witness the supervisor builds the engines it runs, and this one,
    // never run, is dropped.
    let engine = Engine::new(
        engine_config.clone(),
        storage.clone(),
        checker.clone(),
        dispatcher.clone(),
        engine_clock.clone(),
    )?;
    if lease.is_none() {
        current.set(engine.handle());
    }

    let mut api = ApiState::new(storage.clone(), dispatcher.clone(), config.api_config())
        .with_clock(api_clock.clone())
        .with_events(Arc::new(current.clone()));
    let shutdown = CancellationToken::new();
    let tailscale = config.checks.tailscale_socket.as_ref().map(|socket| {
        let tailscale = Tailscale::new();
        api = api.clone().with_tailscale(tailscale.clone());
        (socket.clone(), tailscale)
    });
    let twingate = config.checks.twingate_interface.as_ref().map(|interface| {
        let twingate = Twingate::new(interface.clone(), config.checks.twingate_key_path.clone());
        api = api.clone().with_twingate(twingate.clone());
        twingate
    });
    let listen = config.server.listen;
    let listener = TcpListener::bind(listen)
        .await
        .map_err(|source| StartError::Listen {
            addr: listen,
            source,
        })?;
    let addr = listener.local_addr().map_err(|source| StartError::Listen {
        addr: listen,
        source,
    })?;
    tracing::info!(
        %addr,
        base_url = %config.server.base_url,
        location = %config.checks.location_name,
        "listening"
    );
    // The other node's questions, on their own listener.
    let peer = match config.witness.as_ref().and_then(|w| w.peer.as_ref()) {
        Some(peer) => {
            let listener =
                TcpListener::bind(peer.listen)
                    .await
                    .map_err(|source| StartError::Listen {
                        addr: peer.listen,
                        source,
                    })?;
            let addr = listener.local_addr().map_err(|source| StartError::Listen {
                addr: peer.listen,
                source,
            })?;
            if addr.ip().is_unspecified() {
                tracing::warn!(
                    %addr,
                    "the peer listener is on every address; bind it to the private link's, \
                     such as the WireGuard address, so only the other node can reach it"
                );
            }
            tracing::info!(%addr, node = %peer.node, peer = %peer.url, "listening for the other node");
            Some((listener, addr, peer))
        }
        None => None,
    };

    // Finish caller code and route merging before any background client
    // can acquire the lease. Even a conflicting /readyz can panic here.
    let (routes, standby_notifier) = match integration {
        Some(custom) => ((custom.routes)(api), Some(custom.standby_notifier)),
        None => (app::default_routes(api), None),
    };
    let app = app::server_router(
        routes,
        Health {
            storage: storage.clone(),
            engine: current.clone(),
            shutdown: shutdown.clone(),
            email_configured: dispatcher.email_configured(),
            started_at,
            started: tokio::time::Instant::now(),
            witness: lease.as_ref().map(|(_, state)| state.clone()),
        },
        config.standby_url.is_some(),
    );

    let (witness, lease) = match (&config.witness, lease) {
        (Some(witness), Some((publish, state))) => {
            tracing::info!(url = %witness.url, "polling the witness for the alert lease");
            let client = Witness::spawn_reporting(
                witness,
                Arc::new(current.clone()),
                hooks.witness_timing.unwrap_or_default(),
                publish,
                checking_rx,
                // A hand-back stops at once when the service starts
                // shutting down, not once the engine has drained.
                shutdown.clone(),
                Some(current.clone()),
            )?;
            (Some(client), Some(state))
        }
        _ => (None, None),
    };
    let (samples, observations) = watch::channel(None);
    let standby = replica
        .zip(witness.as_ref().and_then(|w| w.peer_client.as_ref()))
        .map(|(replica, peer)| {
            (
                replica,
                crate::degraded::detect::Signal {
                    samples: observations,
                    silence: peer.silence.clone(),
                    contact: current.contact.clone(),
                },
            )
        });
    let witness_state = witness.as_ref().map(Witness::state);
    let peer = match (peer, &witness_state) {
        (Some((listener, addr, peer)), Some(state)) => {
            let app = witness::peer::router(PeerEndpoint {
                node: peer.node,
                token: peer.token.clone(),
                witness: state.clone(),
                engine: current.clone(),
                shutdown: shutdown.clone(),
                storage: storage.clone(),
            });
            Some((listener, addr, app))
        }
        _ => None,
    };

    // Started once nothing else can fail, so a failed start leaves no
    // watcher behind to open the network to a mesh. They end at shutdown,
    // closing the network again; shutdown waits for them.
    let tailscale_watch = tailscale.map(|(socket, tailscale)| {
        tracing::info!(socket = %socket.display(), "watching tailscaled");
        tokio::spawn(crate::tailscale::watch(
            socket,
            config.checks.network.clone(),
            tailscale,
            api_clock.clone(),
            shutdown.clone(),
        ))
    });
    let twingate_watch = twingate.map(|twingate| {
        tracing::info!(interface = %twingate.view().interface, "following twingate's routes");
        tokio::spawn(crate::twingate::watch(
            crate::twingate::Tables::default(),
            config.checks.network.clone(),
            twingate,
            api_clock,
            shutdown.clone(),
        ))
    });

    let http = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown.clone().cancelled_owned())
    .into_future();
    let peer_addr = peer.as_ref().map(|(_, addr, _)| *addr);
    let peer_http = peer.map(|(listener, _, app)| {
        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown.clone().cancelled_owned())
            .into_future()
    });
    let observer = probes.zip(witness.as_ref()).and_then(|(db, client)| {
        Some(crate::degraded::detect::observe(
            db,
            client.peer_client.clone()?,
            client.state(),
            current.contact.clone(),
            hooks.witness_timing.unwrap_or_default(),
            samples,
        ))
    });
    // Either listener failing stops the server.
    let http = async move {
        match peer_http {
            Some(peer_http) => tokio::try_join!(http, peer_http).map(|_| ()),
            None => http.await,
        }
    };
    let http = serve_with_observer(http, observer, shutdown.clone());
    let engine_task = match lease {
        None => {
            let shutdown = shutdown.clone();
            tokio::spawn(engine.run(shutdown))
        }
        Some(lease) => {
            drop(engine);
            let builder = Builder {
                witness: lease.clone(),
                standby,
                config: engine_config,
                storage,
                checker: Arc::new(checker),
                dispatcher,
                standby_notifier,
                clock: engine_clock,
                current: current.clone(),
            };
            tokio::spawn(supervisor::supervise(
                lease,
                builder,
                shutdown.clone(),
                checking,
                current.contact.clone(),
            ))
        }
    };
    let task = tokio::spawn(supervise(
        tokio::spawn(http),
        engine_task,
        [tailscale_watch, twingate_watch],
        shutdown.clone(),
        witness,
        database,
        crate::degraded::detect::primary_outage(primary_watch),
    ));
    Ok(Running {
        addr,
        peer_addr,
        shutdown,
        engine: current,
        witness: witness_state,
        task,
    })
}

/// Stop sampling before draining either listener. The witness can still
/// hold a grant while existing HTTP connections finish.
async fn serve_with_observer(
    http: impl Future<Output = io::Result<()>>,
    observer: Option<impl Future<Output = ()>>,
    shutdown: CancellationToken,
) -> io::Result<()> {
    if let Some(observer) = observer {
        tokio::pin!(http);
        tokio::select! {
            biased;
            () = shutdown.cancelled() => http.await,
            result = &mut http => result,
            () = observer => Err(io::Error::other("outage observer stopped")),
        }
    } else {
        http.await
    }
}

/// Runs until shutdown or a failure, then stops everything: the listener
/// closes, requests and checks in flight get [`SHUTDOWN_GRACE`] to finish,
/// the witness client releases the alert lease once no more alerts can go
/// out, and the database is closed.
async fn supervise(
    mut http: JoinHandle<io::Result<()>>,
    mut engine: JoinHandle<Result<(), EngineError>>,
    mesh_watches: [Option<JoinHandle<()>>; 2],
    shutdown: CancellationToken,
    witness: Option<Witness>,
    database: Database,
    primary_outage: impl Future<Output = ()>,
) -> Result<(), ServeError> {
    let mut http_done = None;
    let mut engine_done = None;
    let mut unavailable = false;
    tokio::select! {
        // A requested shutdown wins over a task that ended because of it.
        biased;
        () = shutdown.cancelled() => tracing::info!("shutting down"),
        () = primary_outage => {
            tracing::error!("paired A lost PostgreSQL for 90s; draining before lease release");
            unavailable = true;
        }
        joined = &mut http => http_done = Some(joined),
        joined = &mut engine => engine_done = Some(joined),
    }
    let engine_ended_first = engine_done.is_some();
    shutdown.cancel();

    let deadline = tokio::time::Instant::now() + SHUTDOWN_GRACE + SHUTDOWN_MARGIN;
    let (http_done, engine_done) = tokio::join!(
        finish(http, http_done, deadline, "HTTP connections"),
        finish(engine, engine_done, deadline, "engine"),
    );
    // The engine has stopped, so alerts have too; the lease can go.
    if let Some(witness) = witness {
        witness.shut_down().await;
    }
    for watch in mesh_watches.into_iter().flatten() {
        // Each stops at once on cancellation, clearing its mesh's ranges.
        if let Err(error) = watch.await {
            tracing::error!(%error, "a VPN mesh watcher panicked");
        }
    }
    close_within(database.close(), CLOSE_TIMEOUT).await;

    let http_result = match http_done {
        Some(Ok(Ok(()))) | None => Ok(()),
        Some(Ok(Err(error))) => Err(ServeError::Http(error)),
        Some(Err(error)) => Err(ServeError::Panicked(error)),
    };
    let engine_result = match engine_done {
        // The engine returns early only on a failure; a clean return before
        // shutdown is still a stop nobody asked for.
        Some(Ok(Ok(()))) if engine_ended_first => Err(ServeError::EngineStopped),
        Some(Ok(Ok(()))) | None => Ok(()),
        Some(Ok(Err(error))) => Err(ServeError::Engine(error)),
        Some(Err(error)) => Err(ServeError::Panicked(error)),
    };
    let result = engine_result.and(http_result).and(if unavailable {
        Err(ServeError::PrimaryUnavailable)
    } else {
        Ok(())
    });
    match &result {
        Ok(()) => tracing::info!("stopped"),
        Err(error) => tracing::error!(error = %crate::report(error), "stopped after a failure"),
    }
    result
}

/// Closes the database, giving up after `timeout` on connections a stuck
/// request still holds. They are dropped when the process exits.
async fn close_within(closing: impl Future<Output = ()>, timeout: Duration) -> bool {
    let closed = tokio::time::timeout(timeout, closing).await.is_ok();
    if !closed {
        tracing::warn!("database connections still in use; exiting without waiting for them");
    }
    closed
}

/// The task's result: `done` if it already finished, else what it returns
/// by `deadline`. A task still running then is aborted and reported as
/// `None`.
async fn finish<T>(
    mut task: JoinHandle<T>,
    done: Option<Result<T, tokio::task::JoinError>>,
    deadline: tokio::time::Instant,
    what: &str,
) -> Option<Result<T, tokio::task::JoinError>> {
    if done.is_some() {
        return done;
    }
    match tokio::time::timeout_at(deadline, &mut task).await {
        Ok(joined) => Some(joined),
        Err(_) => {
            tracing::warn!("{what} did not stop in time; closing them");
            task.abort();
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use tokio::time::Instant;
    use uptimefish_engine::Throughput;

    use super::*;
    use crate::witness::peer::{PeerApi, PeerError, Reply as PeerReply};
    use crate::witness::{Figures, LeaseApi, Node, RELEASE_TIMEOUT, Reply, Stats, StatusReply};

    #[tokio::test(start_paused = true)]
    async fn shutdown_cancels_observation_before_http_drains() {
        let shutdown = CancellationToken::new();
        let drain = async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            Ok(())
        };
        let observer = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            panic!("observer still running during drain");
        };
        let task = tokio::spawn(serve_with_observer(drain, Some(observer), shutdown.clone()));
        tokio::time::sleep(Duration::from_secs(4)).await;
        shutdown.cancel();
        assert!(!task.is_finished());
        task.await.unwrap().unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn closing_gives_up_on_connections_still_in_use() {
        // A pool close that never finishes, as with a request stuck on a lock.
        assert!(!close_within(std::future::pending(), CLOSE_TIMEOUT).await);
        assert!(close_within(async {}, CLOSE_TIMEOUT).await);
    }

    /// An engine that stopped because shutdown was requested is a clean
    /// stop, even when the supervisor first sees both at once. Unbiased,
    /// the select picked either about half the time.
    #[tokio::test]
    async fn a_requested_shutdown_is_clean_even_if_the_engine_finished_first() {
        for _ in 0..20 {
            let shutdown = CancellationToken::new();
            shutdown.cancel();
            let http = tokio::spawn(async { Ok(()) });
            let engine = tokio::spawn(async { Ok(()) });
            // Let both tasks finish before the supervisor looks.
            tokio::task::yield_now().await;
            while !(http.is_finished() && engine.is_finished()) {
                tokio::task::yield_now().await;
            }
            let store = uptimefish_storage::SqliteStore::open_in_memory()
                .await
                .unwrap();
            let result = supervise(
                http,
                engine,
                [None, None],
                shutdown,
                None,
                Database::Sqlite(store),
                std::future::pending(),
            )
            .await;
            assert!(result.is_ok(), "{result:?}");
        }
    }

    #[tokio::test]
    async fn an_engine_that_stops_on_its_own_is_a_failure() {
        let shutdown = CancellationToken::new();
        let http = {
            let shutdown = shutdown.clone();
            tokio::spawn(async move {
                shutdown.cancelled().await;
                Ok(())
            })
        };
        let engine = tokio::spawn(async { Ok(()) });
        let store = uptimefish_storage::SqliteStore::open_in_memory()
            .await
            .unwrap();
        let result = supervise(
            http,
            engine,
            [None, None],
            shutdown.clone(),
            None,
            Database::Sqlite(store),
            std::future::pending(),
        )
        .await;
        assert!(
            matches!(result, Err(ServeError::EngineStopped)),
            "{result:?}"
        );
        assert!(shutdown.is_cancelled());
    }

    /// A witness that grants epoch 1 for a minute, and records releases
    /// as they reach it; with `lost`, each release's reply is lost after
    /// 3 s, and with `connecting`, each release takes that long to connect
    /// before it reaches the witness.
    #[derive(Clone, Default)]
    struct Leases {
        lost: bool,
        connecting: Duration,
        released: Arc<Mutex<Vec<Instant>>>,
    }

    impl LeaseApi for Leases {
        async fn lease(&self, _: Option<u64>, _: Option<Stats>) -> Result<Reply, String> {
            Ok(Reply::Granted {
                epoch: 1,
                ttl: Duration::from_secs(60),
            })
        }

        async fn release(&self, _: u64) -> Result<bool, String> {
            tokio::time::sleep(self.connecting).await;
            self.released.lock().unwrap().push(Instant::now());
            if self.lost {
                tokio::time::sleep(RELEASE_TIMEOUT).await;
                return Err("no answer in time".into());
            }
            Ok(true)
        }

        async fn status(&self) -> Result<StatusReply, String> {
            Ok(StatusReply::Answered { holder: None })
        }
    }

    #[tokio::test]
    async fn primary_loss_drains_before_releasing_and_exits_with_failure() {
        let store = uptimefish_storage::SqliteStore::open_in_memory()
            .await
            .unwrap();
        tokio::time::pause();
        let leases = Leases::default();
        let shutdown = CancellationToken::new();
        let (tx, state) = watch::channel(WitnessState::START);
        let (_checking, checking) = watch::channel(true);
        let witness = Witness::spawn_parts(
            url::Url::parse("https://witness.invalid/").unwrap(),
            leases.clone(),
            Some((Node::A, ReadyA)),
            Arc::new(NoFigures),
            Timing::DEFAULT,
            tx,
            checking,
            shutdown.clone(),
        );
        while state.borrow().held_epoch().is_none() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let delay = Duration::from_secs(5);
        let (http, engine) = draining(&shutdown, delay);
        let earliest = Instant::now() + delay;
        let result = supervise(
            http,
            engine,
            [None, None],
            shutdown,
            Some(witness),
            Database::Sqlite(store),
            std::future::ready(()),
        )
        .await;
        assert!(matches!(result, Err(ServeError::PrimaryUnavailable)));
        let released = leases.released.lock().unwrap();
        assert_eq!(released.len(), 1);
        assert!(released[0] >= earliest);
        assert_eq!(state.borrow().held_epoch(), None);
    }

    /// Node A, always ready to take the lease.
    struct ReadyA;

    impl PeerApi for ReadyA {
        async fn status(&self) -> Result<PeerReply, PeerError> {
            Ok(PeerReply {
                node: Node::A,
                sending: false,
                holds_lease: false,
                epoch: None,
                ready: true,
                witness_reachable: true,
            })
        }
    }

    struct NoFigures;

    impl Figures for NoFigures {
        fn throughput(&self, _: Duration) -> Throughput {
            Throughput {
                started: false,
                span: Duration::ZERO,
                expected: 0,
                stored: 0,
                booked_per_minute: 0.0,
            }
        }
    }

    /// Node B, handing the lease back, with the service's shutdown token.
    fn node_b(
        leases: &Leases,
        shutdown: &CancellationToken,
        checking: watch::Receiver<bool>,
    ) -> (Witness, watch::Receiver<WitnessState>) {
        let (tx, state) = watch::channel(WitnessState::START);
        let witness = Witness::spawn_parts(
            url::Url::parse("https://witness.invalid/").unwrap(),
            leases.clone(),
            Some((Node::B, ReadyA)),
            Arc::new(NoFigures),
            Timing::DEFAULT,
            tx,
            checking,
            shutdown.clone(),
        );
        (witness, state)
    }

    /// The service's HTTP connections, which take `drain` to close once
    /// shutdown starts, and an engine that stops at once.
    fn draining(
        shutdown: &CancellationToken,
        drain: Duration,
    ) -> (
        JoinHandle<io::Result<()>>,
        JoinHandle<Result<(), EngineError>>,
    ) {
        let http = tokio::spawn({
            let shutdown = shutdown.clone();
            async move {
                shutdown.cancelled().await;
                tokio::time::sleep(drain).await;
                Ok(())
            }
        });
        let engine = tokio::spawn({
            let shutdown = shutdown.clone();
            async move {
                shutdown.cancelled().await;
                Ok(())
            }
        });
        (http, engine)
    }

    /// The service shuts down while node B waits to send its release
    /// again, and its HTTP connections take 10 s to drain before the
    /// witness client is stopped: no release is sent in the meantime, or
    /// after.
    #[tokio::test]
    async fn a_release_retry_never_goes_out_once_the_service_shuts_down() {
        // Opened before the clock is paused: SQLite works on another
        // thread, and a paused clock would run on while it does.
        let store = uptimefish_storage::SqliteStore::open_in_memory()
            .await
            .unwrap();
        tokio::time::pause();
        let leases = Leases {
            lost: true,
            ..Leases::default()
        };
        let shutdown = CancellationToken::new();
        let (_checking, checking) = watch::channel(false);
        let (witness, state) = node_b(&leases, &shutdown, checking);
        while leases.released.lock().unwrap().is_empty() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let first = leases.released.lock().unwrap()[0];
        // Into the 2 s wait after the first release's timeout.
        tokio::time::sleep_until(first + RELEASE_TIMEOUT + Duration::from_secs(1)).await;
        let (http, engine) = draining(&shutdown, Duration::from_secs(10));
        shutdown.cancel();
        let result = supervise(
            http,
            engine,
            [None, None],
            shutdown,
            Some(witness),
            Database::Sqlite(store),
            std::future::pending(),
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        tokio::time::sleep(Duration::from_secs(60)).await;
        assert_eq!(leases.released.lock().unwrap().len(), 1);
        assert_eq!(state.borrow().held_epoch(), None);
    }

    /// The service shuts down while node B hands the lease back and its
    /// engine still checks; the engine stops a second later, while the
    /// service drains. The release does not go out then: node B keeps the
    /// lease, and releases it once, when the witness client stops.
    #[tokio::test]
    async fn a_hand_back_sends_no_release_while_the_service_drains() {
        let store = uptimefish_storage::SqliteStore::open_in_memory()
            .await
            .unwrap();
        tokio::time::pause();
        let leases = Leases::default();
        let shutdown = CancellationToken::new();
        let (checking_tx, checking) = watch::channel(true);
        let (witness, state) = node_b(&leases, &shutdown, checking);
        while !state.borrow().peer.is_some_and(|p| p.handing_back) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let (http, engine) = draining(&shutdown, Duration::from_secs(10));
        shutdown.cancel();
        let drained = Instant::now() + Duration::from_secs(10);
        let stopping = tokio::spawn(supervise(
            http,
            engine,
            [None, None],
            shutdown,
            Some(witness),
            Database::Sqlite(store),
            std::future::pending(),
        ));
        tokio::time::sleep(Duration::from_secs(1)).await;
        checking_tx.send_replace(false);
        tokio::time::sleep(Duration::from_secs(8)).await;
        assert!(leases.released.lock().unwrap().is_empty());
        assert_eq!(state.borrow().held_epoch(), Some(1));
        let result = stopping.await.unwrap();
        assert!(result.is_ok(), "{result:?}");
        let released = leases.released.lock().unwrap().clone();
        assert_eq!(released.len(), 1);
        assert!(released[0] >= drained, "{:?}", drained - released[0]);
        assert_eq!(state.borrow().held_epoch(), None);
    }

    /// The service shuts down while node B's first release is still
    /// connecting, and its HTTP connections take 10 s to drain. The
    /// release is dropped rather than sent during the drain; node B keeps
    /// the lease, and releases it once, when the witness client stops.
    #[tokio::test]
    async fn a_release_still_connecting_at_shutdown_is_not_sent_during_the_drain() {
        let store = uptimefish_storage::SqliteStore::open_in_memory()
            .await
            .unwrap();
        tokio::time::pause();
        let leases = Leases {
            connecting: Duration::from_secs(2),
            ..Leases::default()
        };
        let shutdown = CancellationToken::new();
        let (_checking, checking) = watch::channel(false);
        let (witness, state) = node_b(&leases, &shutdown, checking);
        // The hand-back starts, and with no engine checking, the release.
        while !state.borrow().peer.is_some_and(|p| p.handing_back) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(leases.released.lock().unwrap().is_empty());
        let (http, engine) = draining(&shutdown, Duration::from_secs(10));
        shutdown.cancel();
        let drained = Instant::now() + Duration::from_secs(10);
        let result = supervise(
            http,
            engine,
            [None, None],
            shutdown,
            Some(witness),
            Database::Sqlite(store),
            std::future::pending(),
        )
        .await;
        assert!(result.is_ok(), "{result:?}");
        tokio::time::sleep(Duration::from_secs(60)).await;
        let released = leases.released.lock().unwrap().clone();
        assert_eq!(released.len(), 1, "{released:?}");
        assert!(released[0] >= drained, "{:?}", drained - released[0]);
        assert_eq!(state.borrow().held_epoch(), None);
    }
}

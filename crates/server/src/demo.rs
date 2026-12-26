//! `uptimefish demo`: the public demo.
//!
//! It serves the API, the dashboard and status pages over a fresh SQLite
//! file in a new temporary directory, removed on exit, with a
//! [`Demo`]: everyone who signs in with the published login gets a
//! sandbox of their own, seeded with made-up monitors, to change as they
//! like for two hours. An engine runs as on a real node: the made-up
//! monitors' results are made up by the [`DemoProbe`], and monitors
//! visitors add are checked for real, at public addresses only. Nothing
//! is ever sent: the demo is the engine's and the API's notifier, and
//! files every alert and email in the visitor's inbox. No config file or
//! database is used. Restart it to start over.
//!
//! A file rather than an in-memory database: an in-memory database lives on
//! one connection, and if the pool ever dropped it, for a request cut off
//! while the connection was being checked, its replacement would be empty.

use std::future::{Future, IntoFuture};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use axum::http::HeaderName;
use tokio_util::sync::CancellationToken;
use uptimefish_api::{ApiConfig, ApiState, SystemClock};
use uptimefish_checker::Checker;
use uptimefish_core::{Check, CheckResult, LocationId, Monitor, Timestamp};
use uptimefish_engine::{Engine, EngineConfig, MonotonicClock, Probe};
use uptimefish_notify::{Network, Notifier};
use uptimefish_storage::{SqliteStore, Storage};
use uptimefish_web::WebState;
use uptimefish_web::demo::{Demo, DemoSettings};
use url::Url;

use crate::app;
use crate::events::CurrentEngine;

/// How the demo is served.
#[derive(Debug, Clone)]
pub struct DemoOptions {
    /// The address to listen on, such as `127.0.0.1:8081`.
    pub listen: SocketAddr,
    /// Where visitors reach the demo, such as `https://demo.uptime.fish`:
    /// its scheme decides the session cookie's `Secure` flag, and its origin
    /// is the one the CSRF check accepts.
    pub base_url: Url,
    /// A header a trusted reverse proxy sets to the client's address, such
    /// as `CF-Connecting-IP`, so login rate limits are per visitor rather
    /// than shared by everyone behind the proxy.
    pub client_ip_header: Option<HeaderName>,
}

/// Serves the demo until `shutdown` resolves.
///
/// The address is bound before anything else, so a demo that cannot listen
/// starts nothing. The engine and the demo's minute tick run alongside the
/// server rather than as tasks of their own, and stop when serving does,
/// the tick after any run in progress; the database is then closed before
/// its directory is removed.
pub async fn run(
    options: DemoOptions,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), String> {
    let listener = tokio::net::TcpListener::bind(options.listen)
        .await
        .map_err(|e| format!("cannot listen on {}: {e}", options.listen))?;
    let dir = TempDir::create()?;
    let result = match SqliteStore::open(dir.0.join("demo.db")).await {
        Ok(sqlite) => {
            let result = serve(options, listener, sqlite.clone(), shutdown).await;
            sqlite.close().await;
            result
        }
        Err(e) => Err(format!("cannot open the demo database: {e}")),
    };
    drop(dir);
    result
}

/// How often the made-up cron jobs report and expired sandboxes go.
const TICK: Duration = Duration::from_secs(60);

/// The demo's one location, on its results.
const LOCATION: LocationId = LocationId(1);

/// Most checks the demo runs at once, so it never crowds out the node it
/// shares.
const MAX_CONCURRENT_CHECKS: usize = 32;

/// The resolver the demo's DNS monitors ask: Cloudflare's, public.
const DNS_UPSTREAM: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 53);

async fn serve(
    options: DemoOptions,
    listener: tokio::net::TcpListener,
    sqlite: SqliteStore,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), String> {
    let store: Arc<dyn Storage> = Arc::new(sqlite);
    let demo = Demo::new(
        store.clone(),
        DemoSettings::default(),
        Arc::new(SystemClock),
    )
    .await
    .map_err(|e| format!("cannot prepare the demo: {e}"))?;

    let mut config = ApiConfig::new(options.base_url.clone());
    uptimefish_web::demo::configure(&mut config, demo.settings());
    config.client_ip_header = options.client_ip_header;
    let mut checks = uptimefish_checker::Config::new(LOCATION, Network::Public);
    // DNS monitors ask a public resolver, never the host's, which may
    // answer for private zones.
    checks.dns_upstream = Some(DNS_UPSTREAM);
    let checker = Checker::new(checks).map_err(|e| format!("cannot build the checker: {e}"))?;
    let mut engine_config = EngineConfig::new(LOCATION);
    engine_config.max_concurrent_checks = MAX_CONCURRENT_CHECKS;
    engine_config.public_base_url = Some(options.base_url);
    engine_config.limits = Arc::new(demo.settings().limits);
    let notifier: Arc<dyn Notifier> = Arc::new(demo.clone());
    let probe = DemoProbe {
        demo: demo.clone(),
        checker,
    };
    let engine = Engine::with_probe(
        engine_config,
        store.clone(),
        Arc::new(probe),
        notifier.clone(),
        Arc::new(MonotonicClock::new()),
    )
    .map_err(|e| format!("cannot build the engine: {e}"))?;
    let current = CurrentEngine::default();
    current.set(engine.handle());
    let api = ApiState::new(store, notifier, config).with_events(Arc::new(current.clone()));
    let web = uptimefish_web::router(WebState::new(api.clone()));
    let router =
        app::with_middleware(demo.layer(uptimefish_api::router(api.clone()).merge(web), api));

    tracing::info!(
        listen = %options.listen,
        email = uptimefish_web::demo::EMAIL,
        "serving the demo"
    );
    let served = axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .into_future();
    let stop = CancellationToken::new();
    let server = async {
        let served = served.await;
        stop.cancel();
        served.map_err(|e| format!("the demo server failed: {e}"))
    };
    let engine = async {
        let ran = engine.run(stop.clone()).await;
        // An engine that fails stops the demo too.
        stop.cancel();
        ran.map_err(|e| format!("the demo's engine failed: {e}"))
    };
    let ticker = repeat_until(TICK, stop.clone().cancelled_owned(), || {
        let (demo, current) = (demo.clone(), current.clone());
        async move {
            if let Ok(now) = now() {
                demo.tick(now, &current).await;
            }
        }
    });
    let (served, ran, ()) = tokio::join!(server, engine, ticker);
    served.and(ran)
}

/// Checks the demo's monitors: makes up results for the made-up ones and
/// checks the rest for real.
struct DemoProbe {
    demo: Demo,
    checker: Checker,
}

#[async_trait]
impl Probe for DemoProbe {
    fn can_run(&self, check: &Check) -> bool {
        // Made-up DNS monitors need no resolver.
        matches!(check, Check::Dns(_)) || self.checker.can_run(check)
    }

    async fn check(&self, monitor: &Monitor, started_at: Timestamp) -> CheckResult {
        match self.demo.simulate(monitor, started_at) {
            Some(result) => result,
            None => Probe::check(&self.checker, monitor, started_at).await,
        }
    }
}

/// Runs `job` now and every `period` after until `stop` resolves. A run in
/// progress when `stop` resolves is finished rather than dropped, so a
/// query is never cut off with its connection still open.
async fn repeat_until<F, Fut>(period: Duration, stop: impl Future<Output = ()>, mut job: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = ()>,
{
    let mut stop = std::pin::pin!(stop);
    let mut tick = tokio::time::interval(period);
    loop {
        tokio::select! {
            biased;
            () = &mut stop => return,
            _ = tick.tick() => {}
        }
        job().await;
    }
}

fn now() -> Result<Timestamp, String> {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("the clock is before 1970: {e}"))?
        .as_millis();
    i64::try_from(millis)
        .map(Timestamp::from_unix_millis)
        .map_err(|e| format!("the clock is out of range: {e}"))
}

/// A new directory under the system's temporary directory, readable by
/// this user alone, removed with everything in it when dropped.
struct TempDir(PathBuf);

impl TempDir {
    fn create() -> Result<Self, String> {
        let base = std::env::temp_dir();
        for attempt in 0..16u32 {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            let path = base.join(format!(
                "uptimefish-demo-{}-{nanos}-{attempt}",
                std::process::id()
            ));
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
            match builder.create(&path) {
                Ok(()) => return Ok(Self(path)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(format!("cannot create {}: {e}", path.display())),
            }
        }
        Err(format!("cannot create a directory in {}", base.display()))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            tracing::warn!(%error, path = %self.0.display(), "could not remove the demo database");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tests that run a demo take turns, as some look at this process's demo
    /// directories.
    static TURN: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    fn options(listen: SocketAddr) -> DemoOptions {
        DemoOptions {
            listen,
            base_url: Url::parse("http://localhost:8081/").unwrap(),
            client_ip_header: None,
        }
    }

    fn demo_dirs() -> Vec<PathBuf> {
        let prefix = format!("uptimefish-demo-{}-", std::process::id());
        std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            .map(|entry| entry.path())
            .collect()
    }

    /// Lets tasks that were aborted or told to stop finish, then counts the
    /// ones still alive.
    async fn tasks_left() -> usize {
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        tokio::runtime::Handle::current()
            .metrics()
            .num_alive_tasks()
    }

    #[tokio::test]
    async fn stopping_the_tick_lets_a_run_in_progress_finish() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::sync::oneshot;

        let stop = CancellationToken::new();
        let (started, started_rx) = oneshot::channel::<()>();
        let (release, release_rx) = oneshot::channel::<()>();
        let finished = Arc::new(AtomicBool::new(false));
        let mut first = Some((started, release_rx));
        let job = {
            let finished = finished.clone();
            move || {
                let first = first.take();
                let finished = finished.clone();
                async move {
                    if let Some((started, release)) = first {
                        started.send(()).unwrap();
                        release.await.unwrap();
                    }
                    finished.store(true, Ordering::SeqCst);
                }
            }
        };
        let pruner = tokio::spawn(repeat_until(TICK, stop.clone().cancelled_owned(), job));

        started_rx.await.unwrap();
        stop.cancel();
        for _ in 0..100 {
            tokio::task::yield_now().await;
        }
        assert!(!pruner.is_finished(), "stopped in the middle of a prune");
        release.send(()).unwrap();
        pruner.await.unwrap();
        assert!(finished.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_demo_that_cannot_listen_leaves_nothing_behind() {
        let _turn = TURN.lock().await;
        let taken = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let error = run(options(taken.local_addr().unwrap()), async {})
            .await
            .unwrap_err();
        assert!(error.starts_with("cannot listen on"), "{error}");
        assert_eq!(tasks_left().await, 0, "a task outlived the demo");
        assert_eq!(demo_dirs(), Vec::<PathBuf>::new());
    }

    /// A visitor who has just signed in can have a made-up monitor checked,
    /// and gets a made-up result: the hosts do not exist, so a real check
    /// would fail with something other than a 503.
    #[tokio::test]
    async fn a_made_up_monitor_can_be_checked_at_once() {
        use serde_json::Value;

        let _turn = TURN.lock().await;
        let listen = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let demo = tokio::spawn(run(options(listen), async {
            let _ = stopped.await;
        }));
        let base = format!("http://{listen}");
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while http.get(format!("{base}/login")).send().await.is_err() {
            assert!(tokio::time::Instant::now() < deadline, "never listened");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let form = format!(
            "email={}&password={}&next=%2F",
            uptimefish_web::demo::EMAIL.replace('@', "%40"),
            uptimefish_web::demo::PASSWORD
        );
        let login = http
            .post(format!("{base}/login"))
            .header("content-type", "application/x-www-form-urlencoded")
            .header("hx-request", "true")
            .body(form)
            .send()
            .await
            .unwrap();
        let cookie = login.headers()["set-cookie"].to_str().unwrap();
        let cookie = cookie.split(';').next().unwrap().to_owned();

        let monitors: Value = http
            .get(format!("{base}/api/v1/monitors"))
            .header("cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        for (name, state) in [("Orders API", "down"), ("Inventory API", "up")] {
            let monitor = monitors["items"]
                .as_array()
                .unwrap()
                .iter()
                .find(|monitor| monitor["name"] == name)
                .unwrap_or_else(|| panic!("no {name}: {monitors}"));
            let check = format!("{base}/api/v1/monitors/{}/check", monitor["id"]);
            // Only the engine's own start is waited for, far less than the
            // half minute it takes to find a monitor nobody told it of.
            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            let result = loop {
                let answer = http
                    .post(&check)
                    .header("cookie", &cookie)
                    .header("x-uptimefish-csrf", "1")
                    .send()
                    .await
                    .unwrap();
                if answer.status().as_u16() != 503 {
                    assert_eq!(answer.status().as_u16(), 200);
                    break answer.json::<Value>().await.unwrap();
                }
                assert!(tokio::time::Instant::now() < deadline, "never checked");
                tokio::time::sleep(Duration::from_millis(100)).await;
            };
            assert_eq!(result["outcome"]["state"], state, "{result}");
            if state == "down" {
                assert_eq!(result["outcome"]["failure"]["code"], 503, "{result}");
            }
        }
        stop.send(()).unwrap();
        demo.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_demo_that_stops_leaves_nothing_behind() {
        let _turn = TURN.lock().await;
        run(options("127.0.0.1:0".parse().unwrap()), async {})
            .await
            .unwrap();
        assert_eq!(tasks_left().await, 0, "a task outlived the demo");
        assert_eq!(demo_dirs(), Vec::<PathBuf>::new());
    }
}

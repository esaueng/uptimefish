//! `uptimefish demo`: a read-only public demo.
//!
//! It serves the API, the dashboard and status pages over an in-memory
//! store filled by [`uptimefish_web::demo::seed`], behind
//! [`uptimefish_web::demo::read_only`]: anyone may sign in with the
//! published demo login and look around, but nothing can be changed. No
//! config file or database is used, no checks run and nothing is sent:
//! there is no engine, no SMTP, and notification channels are refused with
//! every other change. Restart it to reset the demo and bring its history
//! up to date.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::HeaderName;
use uptimefish_api::{ApiConfig, ApiState};
use uptimefish_notify::{Dispatcher, Network};
use uptimefish_storage::{SqliteStore, Storage};
use uptimefish_web::WebState;
use url::Url;

use crate::app;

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

/// Seeds the demo and serves it until `shutdown` resolves.
pub async fn run(
    options: DemoOptions,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), String> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("the clock is before 1970: {e}"))?
        .as_millis();
    let now = i64::try_from(now).map_err(|e| format!("the clock is out of range: {e}"))?;
    let store: Arc<dyn Storage> = Arc::new(
        SqliteStore::open_in_memory()
            .await
            .map_err(|e| format!("cannot open the in-memory store: {e}"))?,
    );
    uptimefish_web::demo::seed(&store, now)
        .await
        .map_err(|e| format!("cannot seed the demo: {e}"))?;

    let mut config = ApiConfig::new(options.base_url);
    config.network = Network::Public;
    config.client_ip_header = options.client_ip_header;
    let dispatcher = Dispatcher::new(Network::Public, Duration::from_secs(5), None)
        .map_err(|e| format!("cannot build the dispatcher: {e}"))?;
    let api = ApiState::new(store, Arc::new(dispatcher), config);
    let web = uptimefish_web::router(WebState::new(api.clone()));
    let demo = uptimefish_web::demo::read_only(uptimefish_api::router(api).merge(web));
    let router = app::with_middleware(demo);

    let listener = tokio::net::TcpListener::bind(options.listen)
        .await
        .map_err(|e| format!("cannot listen on {}: {e}", options.listen))?;
    tracing::info!(
        listen = %options.listen,
        email = uptimefish_web::demo::EMAIL,
        "serving the read-only demo"
    );
    axum::serve(
        listener,
        router.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
    .map_err(|e| format!("the demo server failed: {e}"))
}

//! A local demo of the dashboard and status pages, for screenshots and
//! design work: the API and web routers on an in-memory store, seeded by
//! [`uptimefish_web::demo::seed`]. Unlike `uptimefish demo`, it is not
//! read-only, and emails are printed. It runs no engine, so nothing is
//! checked, except that a check asked for makes up a result.
//!
//! ```text
//! cargo run -p uptimefish-web --example demo -- 4100
//! ```
//!
//! Then open <http://localhost:4100> and log in as `demo@acme.test` with
//! the password `demo-password`. The public page is `/status/acme`.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use uptimefish_api::{ApiConfig, ApiState, CheckNowFinished, Clock, MonitorEvents, SystemClock};
use uptimefish_core::{MonitorId, Timestamp};
use uptimefish_notify::{DeliveryError, Dispatcher, MailTransport, Network};
use uptimefish_storage::{SqliteStore, Storage};
use uptimefish_web::WebState;
use uptimefish_web::demo::{EMAIL, PASSWORD, made_up_check};
use url::Url;

/// Prints emails instead of sending them.
struct PrintMail;

impl MailTransport for PrintMail {
    fn send(
        &self,
        message: lettre::Message,
    ) -> Pin<Box<dyn Future<Output = Result<(), DeliveryError>> + Send + '_>> {
        let text = String::from_utf8_lossy(&message.formatted()).into_owned();
        Box::pin(async move {
            println!(
                "--- email ---
{text}
--- end ---"
            );
            Ok(())
        })
    }
}

/// Stands in for the engine: a check asked for takes a moment, sends
/// nothing, and stores and returns a made-up result.
struct MadeUpChecks(Arc<dyn Storage>);

impl MonitorEvents for MadeUpChecks {
    fn monitor_changed(&self, _id: MonitorId) {}

    fn monitor_removed(&self, _id: MonitorId) {}

    fn heartbeat(&self, _id: MonitorId, _at: Timestamp) {}

    fn check_now(&self, id: MonitorId) -> CheckNowFinished {
        let store = self.0.clone();
        let at = SystemClock.now();
        // A task of its own, so the check goes on when nobody waits for it.
        let check = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(700)).await;
            made_up_check(&store, id, at).await
        });
        Box::pin(async move {
            match check.await {
                Ok(Ok(result)) => result,
                Ok(Err(error)) => {
                    eprintln!("could not make up a check: {error}");
                    None
                }
                Err(_) => None,
            }
        })
    }
}

#[tokio::main]
async fn main() {
    let port: u16 = std::env::args()
        .nth(1)
        .and_then(|port| port.parse().ok())
        .unwrap_or(4100);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("a clock after 1970")
        .as_millis() as i64;
    let store: Arc<dyn Storage> = Arc::new(
        SqliteStore::open_in_memory()
            .await
            .expect("an in-memory store"),
    );
    uptimefish_web::demo::seed(&store, now)
        .await
        .expect("seed the demo");

    let base = Url::parse(&format!("http://localhost:{port}/")).expect("a base URL");
    let mut config = ApiConfig::new(base);
    config.network = Network::Any;
    config.agents_enabled = true;
    // Emails are printed, not sent, so subscribing works.
    let dispatcher = Dispatcher::with_mail_transport(
        config.network.clone(),
        Duration::from_secs(5),
        "status@acme.test",
        Arc::new(PrintMail),
    )
    .expect("a dispatcher");
    let state = ApiState::new(store.clone(), Arc::new(dispatcher), config)
        .with_events(Arc::new(MadeUpChecks(store)));
    let app =
        uptimefish_api::router(state.clone()).merge(uptimefish_web::router(WebState::new(state)));
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], port)))
        .await
        .expect("bind the port");
    println!("demo on http://localhost:{port} as {EMAIL} / {PASSWORD}");
    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
    .expect("serve");
}

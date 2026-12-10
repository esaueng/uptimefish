//! The Uptime Fish push agent.
//!
//! An agent runs inside a network the server cannot reach. It fetches the
//! monitors assigned to it from the server, runs their checks on the core
//! schedule grid, and pushes the results back in batches. It only ever
//! connects out: the server never connects to it. See
//! [`uptimefish_core::agent`] for the wire contract.
//!
//! # Trust
//!
//! The server decides which monitors the agent runs; the agent decides
//! where it may connect. Every check goes through the checker with the
//! agent's own [`Network`](uptimefish_checker::Network): public addresses
//! plus the private ranges listed in its local `allow_cidrs`, with the
//! checker's guarded ranges (loopback, link-local and cloud metadata, mesh
//! resolvers and the like) refused unless a listed range lies wholly inside
//! one. The policy applies to the addresses a name resolves to and to every
//! redirect, so neither a monitor nor a DNS answer nor a redirect chosen by
//! a compromised server can reach anything else. Monitors from the server
//! are also validated, capped in number, and refused if passive.
//!
//! An agent set up to follow Tailscale or Twingate also reaches what that
//! mesh allows at the time: the Tailscale addresses of the peers a tagged
//! node sees, or the private ranges routed through Twingate's interface.
//! The same watchers as the server's add them, under the same guarded-range
//! rules, and add nothing while the mesh is down, untagged or unreadable.

pub mod clock;
pub mod config;
#[cfg(unix)]
pub mod terminal;

mod backoff;
mod buffer;
mod client;
mod logging;
mod mesh;
mod monitors;
mod scheduler;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use thiserror::Error;
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uptimefish_checker::Checker;
use uptimefish_core::agent::AgentResult;
use uptimefish_core::{CheckResult, LocationId};

pub use buffer::CAPACITY as BUFFER_CAPACITY;
pub use client::report;
pub use logging::init as init_logging;
pub use monitors::MAX_MONITORS;

use crate::backoff::Backoff;
use crate::buffer::{Batch, Buffer, TooLarge};
use crate::client::{CallError, Fetched, Server};
use crate::clock::{Clock, SystemClock};
use crate::config::{Config, TokenError, read_token};
use crate::scheduler::Scheduler;

/// The agent's version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How often repeated warnings, such as rejected results or dropped ones,
/// are logged at most.
const WARN_EVERY: Duration = Duration::from_secs(60);

/// What tests may replace.
#[derive(Default, Clone)]
pub struct Hooks {
    /// The clock for the schedule and results. Default: the system clock.
    pub clock: Option<Arc<dyn Clock>>,
    /// Where Twingate's routes are read from. Default: `/proc/net`.
    pub twingate_tables: Option<uptimefish_mesh::twingate::Tables>,
}

/// The agent could not start.
#[derive(Debug, Error)]
pub enum StartError {
    #[error(transparent)]
    Token(#[from] TokenError),
    #[error(transparent)]
    Checker(#[from] uptimefish_checker::BuildError),
    #[error("could not build the HTTP client")]
    Client(#[source] reqwest::Error),
    /// `tailscale_socket` and `twingate_interface` were both set, which
    /// [`Config::load`] refuses; a caller that builds or changes a
    /// [`Config`] itself gets this instead.
    #[error("tailscale_socket and twingate_interface cannot both be set: run one agent per mesh")]
    TwoMeshes,
}

/// Runs the agent until `shutdown` is cancelled, then pushes what it can
/// within the configured deadline and returns. Fails only at startup.
pub async fn run(
    config: Config,
    hooks: Hooks,
    shutdown: CancellationToken,
) -> Result<(), StartError> {
    // Checked here too, before anything starts: `Config`'s fields are
    // public, so a caller may set both after loading.
    if config.tailscale_socket.is_some() && config.twingate_interface.is_some() {
        return Err(StartError::TwoMeshes);
    }
    let token = read_token(&config.token_file)?;
    let server = Arc::new(Server::new(&config, token).map_err(StartError::Client)?);
    let checker = Arc::new(Checker::new(checker_config(&config))?);
    if !checker.has_dns_resolver() {
        tracing::warn!("no usable system DNS configuration: DNS monitors will fail");
    }
    let clock = hooks.clock.unwrap_or_else(|| Arc::new(SystemClock));

    if config.is_insecure() {
        tracing::warn!(
            server = %config.server_url,
            "INSECURE: allow_insecure_http is set and server_url is plain http. The agent \
             token and every result cross the network unencrypted. Use this for local \
             testing only"
        );
    }
    for line in config.describe_network() {
        tracing::info!("network policy: {line}");
    }
    tracing::info!(
        version = VERSION,
        server = %config.server_url,
        "starting uptimefish-agent"
    );
    // Started once nothing else can fail, so a failed start leaves no
    // watcher behind. They end at shutdown, closing their ranges again.
    let meshes = mesh::Meshes::start(
        &config,
        hooks.twingate_tables.unwrap_or_default(),
        &shutdown,
    );

    let buffer = Arc::new(Mutex::new(Buffer::new(buffer::CAPACITY)));
    let batch_full = Arc::new(Notify::new());
    let sink = {
        let buffer = buffer.clone();
        let batch_full = batch_full.clone();
        let clock = clock.clone();
        Arc::new(move |result: CheckResult| {
            let full = buffer
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(AgentResult::from_result(&result), clock.now());
            if full {
                batch_full.notify_one();
            }
        })
    };
    let scheduler = Scheduler::new(checker, clock.clone(), config.max_concurrent, sink);

    let fetching = tokio::spawn(fetch_loop(
        server.clone(),
        scheduler,
        config.clone(),
        shutdown.clone(),
    ));
    let pushing = tokio::spawn(push_loop(
        server, buffer, batch_full, clock, config, shutdown,
    ));
    // The fetcher owns the scheduler, so its end stops every check before
    // the pusher's final push.
    let _ = fetching.await;
    let _ = pushing.await;
    meshes.stopped().await;
    tracing::info!("stopped");
    Ok(())
}

/// The checker settings the agent runs with: its local network policy.
/// Shared with the tests, so they check the very policy the agent applies.
pub fn checker_config(config: &Config) -> uptimefish_checker::Config {
    // Results leave without a location; the server records the agent's.
    uptimefish_checker::Config::new(LocationId(0), config.network.clone())
}

/// Fetches the monitor list every pull interval and applies it.
async fn fetch_loop(
    server: Arc<Server>,
    mut scheduler: Scheduler<Checker>,
    config: Config,
    shutdown: CancellationToken,
) {
    let mut etag: Option<String> = None;
    let mut backoff = Backoff::new(config.retry);
    let mut auth_warned = false;
    loop {
        // A call in progress does not hold up shutdown.
        let fetched = tokio::select! {
            () = shutdown.cancelled() => break,
            fetched = server.fetch_config(etag.as_deref()) => fetched,
        };
        let wait = match fetched {
            Ok(Fetched::Config {
                config: fetched,
                etag: new_etag,
            }) => {
                backoff.reset();
                auth_warned = false;
                let total = fetched.monitors.len();
                let accepted = monitors::accept(fetched.monitors);
                if !accepted.refused.is_empty() {
                    let shown: Vec<String> = accepted
                        .refused
                        .iter()
                        .take(10)
                        .map(|(id, why)| format!("{id}: {why}"))
                        .collect();
                    tracing::warn!(
                        refused = accepted.refused.len(),
                        "not running some monitors from the server: {}{}",
                        shown.join("; "),
                        if accepted.refused.len() > 10 {
                            "; ..."
                        } else {
                            ""
                        }
                    );
                }
                let changes = scheduler.apply(accepted.monitors);
                // The agent's and monitors' names are the server's free
                // text and are never logged: a server holds the token and
                // could hide it there. Ids and counts are enough.
                tracing::info!(
                    location = fetched.agent.id.0,
                    received = total,
                    running = scheduler.len(),
                    added = changes.added,
                    changed = changes.changed,
                    removed = changes.removed,
                    "monitor list updated"
                );
                etag = new_etag;
                config.pull_interval
            }
            Ok(Fetched::NotModified) => {
                backoff.reset();
                auth_warned = false;
                config.pull_interval
            }
            Err(error) => {
                let wait = retry_wait(&error, &mut backoff, &config, &server, &mut auth_warned);
                if !matches!(error, CallError::Auth(_)) {
                    tracing::warn!(
                        error = %error,
                        retry_in_secs = wait.as_secs_f32(),
                        running = scheduler.len(),
                        "could not fetch the monitor list; keeping the current one"
                    );
                }
                wait
            }
        };
        tokio::select! {
            () = shutdown.cancelled() => break,
            () = tokio::time::sleep(wait) => {}
        }
    }
    scheduler.stop();
}

/// How long to wait after a failed call. Logs a refused token loudly, once
/// until a call succeeds again.
fn retry_wait(
    error: &CallError,
    backoff: &mut Backoff,
    config: &Config,
    server: &Server,
    auth_warned: &mut bool,
) -> Duration {
    match error {
        CallError::Auth(status) => {
            if server.reload_token() {
                tracing::info!("the token file changed; retrying with the new token");
                return backoff.next();
            }
            if !*auth_warned {
                *auth_warned = true;
                tracing::error!(
                    status = status.as_u16(),
                    token_file = %config.token_file.display(),
                    "the server refused the agent token: it was revoked, belongs to a deleted \
                     agent, or is wrong. Create a new token under Settings, Agents and write \
                     it to the token file; the agent retries every {} s and keeps its results",
                    config.retry.slow_retry.as_secs()
                );
            }
            config.retry.slow_retry
        }
        CallError::Busy {
            retry_after: Some(after),
            ..
        } => backoff.retry_after(*after),
        CallError::Busy { .. }
        | CallError::Refused { .. }
        | CallError::TooLarge
        | CallError::Transient(_) => backoff.next(),
    }
}

/// Pushes the buffer every push interval, or as soon as a full batch
/// waits, until shutdown; then makes one last attempt.
///
/// # Ordering
///
/// Batches go one at a time, in order: a newer batch is sent only after
/// the one before it got a 200, or a refusal for good (a 4xx other than
/// 413 and 429). A batch split after a 413 is sent older half first, and
/// nothing newer goes until both halves are delivered. This is part of
/// the contract: the server keeps a result older than one it already
/// applied to the monitor as history only, so a batch that overtook an
/// older one would leave the monitor's state behind the older results.
/// The buffer enforces it (see [`Buffer::next_batch`]); this loop never
/// has more than one call in flight.
async fn push_loop(
    server: Arc<Server>,
    buffer: Arc<Mutex<Buffer>>,
    batch_full: Arc<Notify>,
    clock: Arc<dyn Clock>,
    config: Config,
    shutdown: CancellationToken,
) {
    let mut pusher = Pusher {
        server,
        buffer,
        clock,
        backoff: Backoff::new(config.retry),
        warnings: Warnings::default(),
        auth_warned: false,
        config,
    };
    let mut next_push = Instant::now() + pusher.config.push_interval;
    loop {
        tokio::select! {
            () = shutdown.cancelled() => break,
            () = tokio::time::sleep_until(next_push) => {}
            () = batch_full.notified() => {}
        }
        // Pushes until the buffer is empty or a call fails.
        match pusher.drain(&shutdown).await {
            Ok(()) => next_push = Instant::now() + pusher.config.push_interval,
            Err(wait) => {
                // The full-batch signal must not cut the wait short.
                tokio::select! {
                    () = shutdown.cancelled() => break,
                    () = tokio::time::sleep(wait) => {}
                }
                next_push = Instant::now();
            }
        }
    }
    pusher.final_push().await;
}

struct Pusher {
    server: Arc<Server>,
    buffer: Arc<Mutex<Buffer>>,
    clock: Arc<dyn Clock>,
    backoff: Backoff,
    warnings: Warnings,
    auth_warned: bool,
    config: Config,
}

impl Pusher {
    fn buffer(&self) -> std::sync::MutexGuard<'_, Buffer> {
        self.buffer.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sends batches until none is left. On a failure, returns how long to
    /// wait before trying again; the batch stays in flight.
    async fn drain(&mut self, shutdown: &CancellationToken) -> Result<(), Duration> {
        loop {
            self.warn_drops();
            self.warn_rejected();
            let Some(batch) = self.buffer().next_batch(self.clock.now()) else {
                return Ok(());
            };
            // Shutdown does not wait for a call in progress: the batch
            // stays in flight and the final push sends it again, under the
            // same id.
            let pushed = tokio::select! {
                () = shutdown.cancelled() => return Ok(()),
                pushed = self.server.push(&batch, None) => pushed,
            };
            match pushed {
                Ok(reply) => {
                    self.buffer().delivered(&batch.id);
                    self.backoff.reset();
                    self.auth_warned = false;
                    self.log_reply(&batch.id, batch.len, &reply);
                }
                Err(CallError::Refused { status, code }) => {
                    self.buffer().refused(&batch.id);
                    tracing::error!(
                        batch = %batch.id,
                        results = batch.len,
                        status = status.as_u16(),
                        code = code.unwrap_or(""),
                        "the server refused a batch for good; its results are dropped"
                    );
                }
                Err(CallError::TooLarge) => {
                    // Not taken: split it and send the halves at once.
                    // Only a single result can't be split; it waits.
                    if let Some(wait) = self.too_large(&batch) {
                        return Err(wait);
                    }
                }
                Err(error) => {
                    let wait = retry_wait(
                        &error,
                        &mut self.backoff,
                        &self.config,
                        &self.server,
                        &mut self.auth_warned,
                    );
                    if !matches!(error, CallError::Auth(_)) {
                        tracing::warn!(
                            batch = %batch.id,
                            results = batch.len,
                            error = %error,
                            retry_in_secs = wait.as_secs_f32(),
                            buffered = self.buffer().len(),
                            "could not push results; the batch is kept and sent again"
                        );
                    }
                    return Err(wait);
                }
            }
            if shutdown.is_cancelled() {
                return Ok(());
            }
        }
    }

    /// Handles a 413 for `batch`: splits it, or, for a single result,
    /// keeps it and returns how long to wait before sending it again.
    fn too_large(&mut self, batch: &Batch) -> Option<Duration> {
        let now = self.clock.now();
        let outcome = self.buffer().too_large(&batch.id, now);
        match outcome {
            TooLarge::Split { into } => {
                tracing::warn!(
                    batch = %batch.id,
                    results = batch.len,
                    max_results = into,
                    "the server, or a proxy in front of it, answered 413: sending the batch \
                     in two halves, and smaller batches from now on"
                );
                None
            }
            TooLarge::Single => {
                let wait = self.config.retry.slow_retry;
                tracing::error!(
                    batch = %batch.id,
                    retry_in_secs = wait.as_secs(),
                    "the server, or a proxy in front of it, refuses even a single result as \
                     too large (413). Raise the body size limit of the proxy in front of the \
                     server; the result is kept and sent again until it is an hour old"
                );
                Some(wait)
            }
            TooLarge::Gone => None,
        }
    }

    /// One last attempt at shutdown: sends what it can before the
    /// deadline, without waiting to retry.
    async fn final_push(&mut self) {
        let deadline = Instant::now() + self.config.retry.shutdown_push;
        let mut sent = 0;
        loop {
            let Some(batch) = self.buffer().next_batch(self.clock.now()) else {
                break;
            };
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break;
            }
            match self.server.push(&batch, Some(left)).await {
                Ok(reply) => {
                    self.buffer().delivered(&batch.id);
                    sent += batch.len;
                    self.log_reply(&batch.id, batch.len, &reply);
                }
                Err(CallError::Refused { .. }) => self.buffer().refused(&batch.id),
                Err(CallError::TooLarge) => {
                    if self.too_large(&batch).is_some() {
                        break;
                    }
                }
                Err(error) => {
                    tracing::warn!(error = %error, "final push failed");
                    break;
                }
            }
        }
        let unsent = self.buffer().len();
        if unsent > 0 {
            tracing::warn!(sent, unsent, "shutting down with results not pushed");
        } else {
            tracing::info!(sent, "pushed every result before shutting down");
        }
    }

    fn log_reply(&mut self, id: &str, len: usize, reply: &client::Reply) {
        if reply.unreadable {
            tracing::warn!(batch = %id, "the server took the batch but its reply did not parse");
        }
        tracing::debug!(
            batch = %id,
            results = len,
            accepted = reply.accepted,
            duplicate = reply.duplicate,
            "batch delivered"
        );
        for (reason, count) in &reply.rejected {
            *self.warnings.rejected.entry(*reason).or_default() += count;
        }
        self.warn_rejected();
    }

    /// Logs the results rejected since the last such line, at most once
    /// every [`WARN_EVERY`].
    fn warn_rejected(&mut self) {
        if !self.warnings.rejected.is_empty() && self.warnings.may_warn(Instant::now()) {
            let reasons: Vec<String> = self
                .warnings
                .rejected
                .iter()
                .map(|(reason, count)| format!("{reason}: {count}"))
                .collect();
            tracing::warn!(
                "the server rejected results ({}); not_assigned or paused mean the monitor \
                 list changed since the check, too_old or in_future mean this host's clock or \
                 a long outage",
                reasons.join(", ")
            );
            self.warnings.rejected.clear();
        }
    }

    fn warn_drops(&mut self) {
        let drops = self.buffer().drops();
        if drops.total() > self.warnings.drops_reported
            && self.warnings.may_warn_drops(Instant::now())
        {
            tracing::warn!(
                buffer_full = drops.full,
                too_old = drops.expired,
                refused = drops.refused,
                "results dropped since start: {}",
                drops.total()
            );
            self.warnings.drops_reported = drops.total();
        }
    }
}

/// Rate limits for repeated warnings.
#[derive(Default)]
struct Warnings {
    /// Rejected results not yet logged, by reason.
    rejected: std::collections::BTreeMap<&'static str, u64>,
    last_rejected: Option<Instant>,
    drops_reported: u64,
    last_drops: Option<Instant>,
}

impl Warnings {
    fn may_warn(&mut self, now: Instant) -> bool {
        throttle(&mut self.last_rejected, now)
    }

    fn may_warn_drops(&mut self, now: Instant) -> bool {
        throttle(&mut self.last_drops, now)
    }
}

fn throttle(last: &mut Option<Instant>, now: Instant) -> bool {
    if last.is_some_and(|last| now.duration_since(last) < WARN_EVERY) {
        return false;
    }
    *last = Some(now);
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn warnings_are_rate_limited() {
        let mut last = None;
        let start = Instant::now();
        assert!(throttle(&mut last, start));
        assert!(!throttle(&mut last, start + Duration::from_secs(59)));
        assert!(throttle(&mut last, start + Duration::from_secs(60)));
    }
}

//! The checker, behind a trait so the engine's tests can run without
//! network I/O under paused time, and the public demo can make up results
//! for its made-up monitors. The dispatcher is behind
//! [`uptimefish_notify::Notifier`].

use async_trait::async_trait;
use uptimefish_checker::Checker;
use uptimefish_core::{Check, CheckResult, Monitor, Timestamp};

/// Runs one active check: [`Checker`] does, over the network. Pass another
/// to [`Engine::with_probe`](crate::Engine::with_probe).
#[async_trait]
pub trait Probe: Send + Sync + 'static {
    /// Whether this node can run `check` at all. Checks it cannot run are not
    /// scheduled, rather than failing every time.
    fn can_run(&self, check: &Check) -> bool;

    /// Checks `monitor` once, starting at `started_at`.
    async fn check(&self, monitor: &Monitor, started_at: Timestamp) -> CheckResult;
}

#[async_trait]
impl Probe for Checker {
    fn can_run(&self, check: &Check) -> bool {
        !matches!(check, Check::Dns(_)) || self.has_dns_resolver()
    }

    async fn check(&self, monitor: &Monitor, started_at: Timestamp) -> CheckResult {
        Checker::check(self, monitor, started_at).await
    }
}

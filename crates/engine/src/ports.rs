//! The checker and dispatcher, behind traits so the engine's tests can run
//! without network I/O under paused time.

use async_trait::async_trait;
use uptimeworker_checker::Checker;
use uptimeworker_core::{Check, CheckResult, Monitor, Timestamp};
use uptimeworker_notify::{ChannelConfig, DeliveryError, Dispatcher, Event};

/// Runs one active check.
#[async_trait]
pub(crate) trait Probe: Send + Sync + 'static {
    /// Whether this node can run `check` at all. Checks it cannot run are not
    /// scheduled, rather than failing every time.
    fn can_run(&self, check: &Check) -> bool;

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

/// Makes one delivery attempt.
#[async_trait]
pub(crate) trait Notifier: Send + Sync + 'static {
    async fn send(&self, channel: &ChannelConfig, event: &Event) -> Result<(), DeliveryError>;
}

#[async_trait]
impl Notifier for Dispatcher {
    async fn send(&self, channel: &ChannelConfig, event: &Event) -> Result<(), DeliveryError> {
        Dispatcher::send(self, channel, event).await
    }
}

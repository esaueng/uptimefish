//! Engine settings.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use thiserror::Error;
use uptimefish_core::{Limits, LocationId};
use uptimefish_storage::{AccountId, SenderId};
use url::Url;

use crate::retry::RetryPolicy;

/// How often, by default, the engine reconciles the monitors it runs with
/// the active monitors in storage: see [`EngineConfig::monitor_resync`].
/// One read of every active monitor and its state per period, so a change
/// made through another node takes effect within 30 s plus the time that
/// read takes.
pub const MONITOR_RESYNC: Duration = Duration::from_secs(30);

/// Monitor inputs unavailable for the lifetime of this engine.
/// Both flags default to false. Suspension never pauses monitors in storage.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Suspend {
    /// Ignore stored and incoming pings and skip heartbeat deadlines.
    pub heartbeats: bool,
    /// Skip agent monitors and liveness checks. Refuse pushed results for retry.
    pub agents: bool,
}

impl Suspend {
    pub(crate) fn includes(self, record: &uptimefish_storage::MonitorRecord) -> bool {
        (self.heartbeats && matches!(record.monitor.check, uptimefish_core::Check::Heartbeat(_)))
            || (self.agents && record.location.is_some())
    }
}

/// How the engine runs. [`EngineConfig::new`] gives self-hosting defaults.
#[derive(Clone)]
pub struct EngineConfig {
    /// This node, recorded on results the engine makes itself, such as an
    /// overdue heartbeat. Use the same id as the checker's config.
    pub location: LocationId,
    /// Most checks running at once.
    pub max_concurrent_checks: usize,
    /// How long data is kept.
    pub retention: Retention,
    /// How often expired data is pruned. Storage updates hourly rollups as it
    /// appends results, so this pass only deletes.
    pub maintenance_interval: Duration,
    /// Retries for failed notifications.
    pub retry: RetryPolicy,
    /// Longest one delivery attempt to one channel may take. The check of
    /// the alert's outbox row before each attempt has as long again.
    pub notification_timeout: Duration,
    /// Root of the web UI, for dashboard links in alerts. `None` sends no links.
    pub public_base_url: Option<Url>,
    /// Each account's limits. Self-hosting passes [`Limits::UNLIMITED`].
    pub limits: Arc<dyn LimitsSource>,
    /// How long shutdown waits for checks in flight and pending notifications.
    pub shutdown_grace: Duration,
    /// How often maintenance windows are reloaded from storage, besides
    /// whenever [`EngineHandle::maintenance_changed`](crate::EngineHandle::maintenance_changed)
    /// is called. Another process's changes, and the emails for a window
    /// that starts, wait at most this long.
    pub maintenance_refresh: Duration,
    /// How often the engine reads the active monitors from storage and
    /// reconciles them with what it runs, so edits, new monitors, pauses
    /// and deletions made through another node, which the API there never
    /// reports to this engine, take effect within this long plus the time
    /// the read takes. [`MONITOR_RESYNC`] by default.
    pub monitor_resync: Duration,
    /// Whether push agents are in use, so the engine watches whether they
    /// are online. Monitors assigned to an agent are never checked here,
    /// whatever this says.
    pub agents_enabled: bool,
    /// Inputs to suspend. Agent suspension takes precedence over `agents_enabled`.
    pub suspend: Suspend,
    /// This server process, as the owner of the alerts its engines write
    /// to the alert outbox. Make one per process and give every engine the
    /// process builds the same one: an engine never takes over what an
    /// older engine of its own process is still sending.
    /// [`EngineConfig::new`] makes a fresh one prefixed `n:`; a server that
    /// shares its database with another node uses its node's name, `a:` or
    /// `b:`. `None` only when the system had no randomness to give: the
    /// engine then writes no outbox rows and sends its alerts from memory.
    pub sender: Option<SenderId>,
    /// The alert lease's epoch this engine runs under, `None` without one
    /// (no witness, or running without a grant). Recorded on the outbox
    /// rows it raises and on every delivery it logs.
    pub lease_epoch: Option<u64>,
}

impl EngineConfig {
    /// Self-hosting defaults: 256 concurrent checks, no limits, no links.
    pub fn new(location: LocationId) -> Self {
        Self {
            location,
            max_concurrent_checks: 256,
            retention: Retention::default(),
            maintenance_interval: Duration::from_secs(3600),
            retry: RetryPolicy::default(),
            notification_timeout: Duration::from_secs(30),
            public_base_url: None,
            limits: Arc::new(Limits::UNLIMITED),
            shutdown_grace: Duration::from_secs(15),
            maintenance_refresh: Duration::from_secs(60),
            monitor_resync: MONITOR_RESYNC,
            agents_enabled: false,
            suspend: Suspend::default(),
            sender: SenderId::random("n"),
            lease_epoch: None,
        }
    }

    pub(crate) fn validate(&self) -> Result<(), ConfigError> {
        if self.location.is_agent() {
            return Err(ConfigError::AgentLocation);
        }
        if self.max_concurrent_checks == 0 {
            return Err(ConfigError::NoConcurrency);
        }
        if self.maintenance_interval.is_zero() {
            return Err(ConfigError::MaintenanceInterval);
        }
        if self.retry.max_attempts == 0 {
            return Err(ConfigError::NoAttempts);
        }
        if self.notification_timeout.is_zero() {
            return Err(ConfigError::NotificationTimeout);
        }
        if self.maintenance_refresh.is_zero() {
            return Err(ConfigError::MaintenanceRefresh);
        }
        if self.monitor_resync.is_zero() {
            return Err(ConfigError::MonitorResync);
        }
        if let Some(url) = &self.public_base_url
            && (!matches!(url.scheme(), "http" | "https")
                || url.cannot_be_a_base()
                || !url.username().is_empty()
                || url.password().is_some())
        {
            return Err(ConfigError::BaseUrl);
        }
        Ok(())
    }

    /// The dashboard page of monitor `id`, under the base URL.
    pub(crate) fn monitor_link(&self, id: u64) -> Option<Url> {
        let mut base = self.public_base_url.clone()?;
        if !base.path().ends_with('/') {
            base.set_path(&format!("{}/", base.path()));
        }
        base.join(&format!("monitors/{id}")).ok()
    }
}

impl fmt::Debug for EngineConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EngineConfig")
            .field("location", &self.location)
            .field("max_concurrent_checks", &self.max_concurrent_checks)
            .field("retention", &self.retention)
            .field("maintenance_interval", &self.maintenance_interval)
            .field("retry", &self.retry)
            .field("notification_timeout", &self.notification_timeout)
            .field("has_public_base_url", &self.public_base_url.is_some())
            .field("shutdown_grace", &self.shutdown_grace)
            .field("maintenance_refresh", &self.maintenance_refresh)
            .field("monitor_resync", &self.monitor_resync)
            .field("suspend", &self.suspend)
            .field("agents_enabled", &self.agents_enabled)
            .field("sender", &self.sender)
            .field("lease_epoch", &self.lease_epoch)
            .finish_non_exhaustive()
    }
}

/// How long each kind of data is kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retention {
    /// Raw check results.
    pub results: Duration,
    /// Hourly rollups, which charts and status pages read.
    pub rollups: Duration,
    /// The notification delivery log.
    pub deliveries: Duration,
    /// Status-page subscribers who never confirmed.
    pub unconfirmed_subscribers: Duration,
}

impl Default for Retention {
    /// 30 days of raw results, 400 of rollups and 90 of deliveries; 7 days
    /// for unconfirmed subscribers.
    fn default() -> Self {
        const DAY: u64 = 86_400;
        Self {
            results: Duration::from_secs(30 * DAY),
            rollups: Duration::from_secs(400 * DAY),
            deliveries: Duration::from_secs(90 * DAY),
            unconfirmed_subscribers: Duration::from_secs(7 * DAY),
        }
    }
}

/// Looks up an account's limits. A hosted platform maps the account's plan;
/// a fixed [`Limits`] value applies to every account.
#[async_trait]
pub trait LimitsSource: Send + Sync + 'static {
    async fn limits(&self, account: AccountId) -> Limits;

    /// Called once immediately before each locally scheduled network check.
    /// Return false to skip this slot without changing health or recording a
    /// result. Must be fast and synchronous. Heartbeats and agent results
    /// never pass through this hook.
    fn admit_check(&self, _check: &uptimefish_core::Check) -> bool {
        true
    }
}

#[async_trait]
impl LimitsSource for Limits {
    async fn limits(&self, _account: AccountId) -> Limits {
        *self
    }
}

/// An invalid [`EngineConfig`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ConfigError {
    #[error("max_concurrent_checks must be at least 1")]
    NoConcurrency,
    #[error("maintenance_interval must be positive")]
    MaintenanceInterval,
    #[error("the retry policy must allow at least one attempt")]
    NoAttempts,
    #[error("notification_timeout must be positive")]
    NotificationTimeout,
    #[error("maintenance_refresh must be positive")]
    MaintenanceRefresh,
    #[error("monitor_resync must be positive")]
    MonitorResync,
    #[error("public_base_url must be an http or https URL without credentials")]
    BaseUrl,
    /// Node location ids must be below
    /// [`AGENT_LOCATION_MIN`](uptimefish_core::AGENT_LOCATION_MIN), which
    /// starts the ids of agents, so the two never share results.
    #[error("the node's location id must be below 2^32; higher ids belong to agents")]
    AgentLocation,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> EngineConfig {
        EngineConfig::new(LocationId(1))
    }

    #[test]
    fn defaults_are_valid() {
        assert_eq!(config().validate(), Ok(()));
    }

    #[test]
    fn each_new_config_has_a_sender_of_its_own() {
        let (one, two) = (config(), config());
        let sender = one.sender.clone().unwrap();
        assert!(sender.as_str().starts_with("n:"), "{sender}");
        assert_ne!(one.sender, two.sender);
        assert_eq!(one.lease_epoch, None);
        // A clone, as each engine of a process gets, keeps it.
        assert_eq!(one.clone().sender, one.sender);
    }

    #[test]
    fn rejects_unusable_settings() {
        let mut c = config();
        c.max_concurrent_checks = 0;
        assert_eq!(c.validate(), Err(ConfigError::NoConcurrency));
        let mut c = config();
        c.maintenance_interval = Duration::ZERO;
        assert_eq!(c.validate(), Err(ConfigError::MaintenanceInterval));
        let mut c = config();
        c.retry.max_attempts = 0;
        assert_eq!(c.validate(), Err(ConfigError::NoAttempts));
        let mut c = config();
        c.location = LocationId(uptimefish_core::AGENT_LOCATION_MIN);
        assert_eq!(c.validate(), Err(ConfigError::AgentLocation));
        c.location = LocationId(uptimefish_core::AGENT_LOCATION_MIN - 1);
        assert_eq!(c.validate(), Ok(()));
        let mut c = config();
        c.notification_timeout = Duration::ZERO;
        assert_eq!(c.validate(), Err(ConfigError::NotificationTimeout));
        let mut c = config();
        c.monitor_resync = Duration::ZERO;
        assert_eq!(c.validate(), Err(ConfigError::MonitorResync));
        for url in ["ftp://example.com/", "https://user:pw@example.com/"] {
            let mut c = config();
            c.public_base_url = Some(Url::parse(url).unwrap());
            assert_eq!(c.validate(), Err(ConfigError::BaseUrl), "{url}");
        }
    }

    #[test]
    fn monitor_links_sit_under_the_base_path() {
        let mut c = config();
        assert_eq!(c.monitor_link(4), None);
        for base in ["https://up.example.com", "https://up.example.com/"] {
            c.public_base_url = Some(Url::parse(base).unwrap());
            assert_eq!(
                c.monitor_link(4).unwrap().as_str(),
                "https://up.example.com/monitors/4"
            );
        }
        c.public_base_url = Some(Url::parse("https://example.com/uptime").unwrap());
        assert_eq!(
            c.monitor_link(7).unwrap().as_str(),
            "https://example.com/uptime/monitors/7"
        );
    }

    #[tokio::test]
    async fn fixed_limits_apply_to_every_account() {
        let source: Arc<dyn LimitsSource> = Arc::new(Limits::UNLIMITED);
        assert_eq!(source.limits(AccountId(9)).await, Limits::UNLIMITED);
    }
}

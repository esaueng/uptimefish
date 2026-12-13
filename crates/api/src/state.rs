//! The shared state every handler receives.

use std::fmt;
use std::sync::Arc;

use uptimefish_core::Timestamp;
use uptimefish_notify::{LinkSigner, Notifier, SUBSCRIBER_LINK_SECRET};
use uptimefish_storage::{EmailBook, Storage};

use crate::auth::rate_limit::Limiters;
use crate::config::ApiConfig;
use crate::email_quota::EmailPauses;
use crate::error::ApiError;
use crate::events::{MonitorEvents, NoopMonitorEvents};
use crate::mesh::{Tailscale, Twingate};
use crate::routes::agent::BatchesInFlight;
use crate::{Clock, SystemClock};

/// Everything the API needs. Cheap to clone; clones share one storage
/// handle, dispatcher and set of rate limiters.
///
/// ```ignore
/// let state = ApiState::new(storage, dispatcher, ApiConfig::new(base_url))
///     .with_events(Arc::new(engine_handle));
/// let app = uptimefish_api::router(state);
/// ```
#[derive(Clone)]
pub struct ApiState {
    inner: Arc<Inner>,
}

#[derive(Clone)]
struct Inner {
    storage: Arc<dyn Storage>,
    dispatcher: Arc<dyn Notifier>,
    config: ApiConfig,
    clock: Arc<dyn Clock>,
    events: Arc<dyn MonitorEvents>,
    limiters: Arc<Limiters>,
    /// Agent batches the engine is still working on.
    agent_batches: Arc<BatchesInFlight>,
    user_changes: Arc<tokio::sync::Mutex<()>>,
    email_book: Arc<tokio::sync::Mutex<EmailBook>>,
    email_pauses: EmailPauses,
    /// Claim confirmation emails on this clock rather than the database's.
    claim_clock: Option<Arc<dyn Clock>>,
    link_signer: Arc<tokio::sync::OnceCell<Arc<LinkSigner>>>,
    /// Set when the server watches a tailscaled.
    tailscale: Option<Arc<Tailscale>>,
    /// Set when the server follows a Twingate interface's routes.
    twingate: Option<Arc<Twingate>>,
}

impl ApiState {
    /// State with the system clock and no engine connected. `dispatcher`
    /// sends test notifications and subscriber confirmations: normally a
    /// [`Dispatcher`](uptimefish_notify::Dispatcher), and the public demo's
    /// inbox there.
    pub fn new(
        storage: Arc<dyn Storage>,
        dispatcher: Arc<dyn Notifier>,
        config: ApiConfig,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                storage,
                dispatcher,
                config,
                clock: Arc::new(SystemClock),
                events: Arc::new(NoopMonitorEvents),
                limiters: Arc::new(Limiters::default()),
                agent_batches: Arc::default(),
                user_changes: Arc::new(tokio::sync::Mutex::new(())),
                email_book: Arc::default(),
                email_pauses: EmailPauses::default(),
                claim_clock: None,
                link_signer: Arc::new(tokio::sync::OnceCell::new()),
                tailscale: None,
                twingate: None,
            }),
        }
    }

    /// Replaces the clock, for tests.
    pub fn with_clock(self, clock: Arc<dyn Clock>) -> Self {
        self.map(|inner| inner.clock = clock)
    }

    /// Pauses the confirmation email path where told, for tests.
    #[doc(hidden)]
    pub fn with_email_pauses(self, pauses: EmailPauses) -> Self {
        self.map(|inner| inner.email_pauses = pauses)
    }

    /// Claims confirmation emails on `clock` rather than the database's,
    /// for tests on a manual clock. Production never sets it.
    #[doc(hidden)]
    pub fn with_claim_clock(self, clock: Arc<dyn Clock>) -> Self {
        self.map(|inner| inner.claim_clock = Some(clock))
    }

    /// The clock a confirmation claim reads: the database's, which the
    /// claim reads once it holds the row, so waiting for a lock cannot
    /// shorten the resend cooldown. Everything else uses [`now`](Self::now).
    pub(crate) fn claim_clock(&self) -> uptimefish_storage::ClaimClock {
        match &self.inner.claim_clock {
            Some(clock) => uptimefish_storage::ClaimClock::Fixed(clock.now()),
            None => uptimefish_storage::ClaimClock::Database,
        }
    }

    pub(crate) fn email_book(&self) -> &Arc<tokio::sync::Mutex<EmailBook>> {
        &self.inner.email_book
    }

    pub(crate) fn email_pauses(&self) -> &EmailPauses {
        &self.inner.email_pauses
    }

    /// Connects the server's view of Tailscale, which it keeps current.
    pub fn with_tailscale(self, tailscale: Arc<Tailscale>) -> Self {
        self.map(|inner| inner.tailscale = Some(tailscale))
    }

    /// The server's view of Tailscale, if it watches one.
    pub fn tailscale(&self) -> Option<&Arc<Tailscale>> {
        self.inner.tailscale.as_ref()
    }

    /// Connects the server's view of Twingate, which it keeps current.
    pub fn with_twingate(self, twingate: Arc<Twingate>) -> Self {
        self.map(|inner| inner.twingate = Some(twingate))
    }

    /// The server's view of Twingate, if it follows one.
    pub fn twingate(&self) -> Option<&Arc<Twingate>> {
        self.inner.twingate.as_ref()
    }

    /// Connects the check engine.
    pub fn with_events(self, events: Arc<dyn MonitorEvents>) -> Self {
        self.map(|inner| inner.events = events)
    }

    fn map(self, change: impl FnOnce(&mut Inner)) -> Self {
        let mut inner = Arc::unwrap_or_clone(self.inner);
        change(&mut inner);
        Self {
            inner: Arc::new(inner),
        }
    }

    pub fn storage(&self) -> &Arc<dyn Storage> {
        &self.inner.storage
    }

    pub fn dispatcher(&self) -> &Arc<dyn Notifier> {
        &self.inner.dispatcher
    }

    pub fn config(&self) -> &ApiConfig {
        &self.inner.config
    }

    pub fn events(&self) -> &Arc<dyn MonitorEvents> {
        &self.inner.events
    }

    /// The current time from the configured clock.
    pub fn now(&self) -> Timestamp {
        self.inner.clock.now()
    }

    pub(crate) fn limiters(&self) -> &Limiters {
        &self.inner.limiters
    }

    pub(crate) fn agent_batches(&self) -> &Arc<BatchesInFlight> {
        &self.inner.agent_batches
    }

    /// Signs and checks subscriber links, with the key every process of
    /// the deployment shares through storage. Loaded once.
    pub async fn link_signer(&self) -> Result<Arc<LinkSigner>, ApiError> {
        self.inner
            .link_signer
            .get_or_try_init(|| async {
                let mut candidate = [0u8; 32];
                getrandom::fill(&mut candidate)
                    .map_err(|error| ApiError::log("no randomness for a secret", error))?;
                let secret = self
                    .storage()
                    .server_secret(SUBSCRIBER_LINK_SECRET, &candidate)
                    .await?;
                Ok(Arc::new(LinkSigner::new(&secret)))
            })
            .await
            .cloned()
    }

    /// Held while changing or deleting a user, so the role checks made on
    /// the user as read stay true until the write, within this process.
    /// Keeping an owner does not depend on it: storage enforces that in the
    /// write's own transaction, across processes.
    pub(crate) async fn lock_user_changes(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.inner.user_changes.lock().await
    }
}

impl fmt::Debug for ApiState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiState")
            .field("config", &self.inner.config)
            .finish_non_exhaustive()
    }
}

//! The shared state every handler receives.

use std::fmt;
use std::sync::Arc;

use uptimeworker_core::Timestamp;
use uptimeworker_notify::{Dispatcher, LinkSigner, SUBSCRIBER_LINK_SECRET};
use uptimeworker_storage::Storage;

use crate::auth::rate_limit::Limiters;
use crate::clock::{Clock, SystemClock};
use crate::config::ApiConfig;
use crate::error::ApiError;
use crate::events::{MonitorEvents, NoopMonitorEvents};

/// Everything the API needs. Cheap to clone; clones share one storage
/// handle, dispatcher and set of rate limiters.
///
/// ```ignore
/// let state = ApiState::new(storage, dispatcher, ApiConfig::new(base_url))
///     .with_events(Arc::new(engine_handle));
/// let app = uptimeworker_api::router(state);
/// ```
#[derive(Clone)]
pub struct ApiState {
    inner: Arc<Inner>,
}

#[derive(Clone)]
struct Inner {
    storage: Arc<dyn Storage>,
    dispatcher: Arc<Dispatcher>,
    config: ApiConfig,
    clock: Arc<dyn Clock>,
    events: Arc<dyn MonitorEvents>,
    limiters: Arc<Limiters>,
    user_changes: Arc<tokio::sync::Mutex<()>>,
    email_sends: Arc<tokio::sync::Mutex<()>>,
    link_signer: Arc<tokio::sync::OnceCell<Arc<LinkSigner>>>,
}

impl ApiState {
    /// State with the system clock and no engine connected.
    pub fn new(storage: Arc<dyn Storage>, dispatcher: Arc<Dispatcher>, config: ApiConfig) -> Self {
        Self {
            inner: Arc::new(Inner {
                storage,
                dispatcher,
                config,
                clock: Arc::new(SystemClock),
                events: Arc::new(NoopMonitorEvents),
                limiters: Arc::new(Limiters::default()),
                user_changes: Arc::new(tokio::sync::Mutex::new(())),
                email_sends: Arc::new(tokio::sync::Mutex::new(())),
                link_signer: Arc::new(tokio::sync::OnceCell::new()),
            }),
        }
    }

    /// Replaces the clock, for tests.
    pub fn with_clock(self, clock: Arc<dyn Clock>) -> Self {
        self.map(|inner| inner.clock = clock)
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

    pub fn dispatcher(&self) -> &Arc<Dispatcher> {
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

    /// Held from counting this month's emails until a send is logged, so
    /// two sends in this process cannot both take the last one under the
    /// monthly limit.
    pub(crate) async fn lock_email_sends(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.inner.email_sends.lock().await
    }
}

impl fmt::Debug for ApiState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiState")
            .field("config", &self.inner.config)
            .finish_non_exhaustive()
    }
}

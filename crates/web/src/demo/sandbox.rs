//! The public demo's sandboxes: an account of their own for every visitor
//! who signs in with the published login, deleted after a while.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::extract::{OptionalFromRequestParts, Request};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use uptimefish_api::auth::{CurrentUser, client_ip};
use uptimefish_api::{ApiError, ApiState, Clock, MonitorEvents};
use uptimefish_core::{Check, CheckResult, Interval, Limits, Monitor, MonitorId, Timestamp};
use uptimefish_notify::{
    ChannelConfig, DeliveryError, Event, Network, Notifier, OutgoingEmail, Preview,
};
use uptimefish_storage::{AccountId, NewUser, Role, Storage, StorageError, User};

use super::{Detail, EMAIL, Pattern, SeedError, SeededMonitor, made_up_result, seed_account};

tokio::task_local! {
    /// The demo, while [`Demo::layer`] handles a request.
    static DEMO: Demo;
}

/// The demo serving the request being handled, if any: the login page
/// starts a sandbox with it, and every page says it is a demo.
pub(crate) fn current() -> Option<Demo> {
    DEMO.try_with(Demo::clone).ok()
}

/// How the public demo's sandboxes behave.
#[derive(Debug, Clone)]
pub struct DemoSettings {
    /// How long a sandbox lasts from when its visitor signs in. Their
    /// session ends with it.
    pub lifetime: Duration,
    /// Most sandboxes at once. Visitors past it are asked to come back.
    pub max_sandboxes: usize,
    /// Most sandboxes one client address may start in an hour. IPv6
    /// addresses count by their /64, which one client usually holds whole.
    pub starts_per_hour: usize,
    /// Most writes (anything but GET, HEAD and OPTIONS) a sandbox's visitor
    /// may make in an hour, which with the body limit bounds how much of
    /// the database one sandbox can fill. Signing out is never refused.
    pub writes_per_hour: usize,
    /// Most status-page subscriptions taken, from anyone, signed out,
    /// across the whole demo in an hour. Each can add a row to a sandbox
    /// that its visitor's budget does not count. A slot is held while a
    /// request is handled and given back unless it is taken, so requests
    /// refused anyway use none, and many at once cannot pass it together.
    /// (Heartbeat pings need none: a ping adds no check result, only
    /// updates its monitor, and at most a recovery alert.)
    pub subscriptions_per_hour: usize,
    /// Most of those one client may take in an hour, an IPv6 client by its
    /// /64, so no one client can use up the demo's.
    pub subscriptions_per_client: usize,
    /// What each sandbox may use: [`DemoSettings::default`] allows ten
    /// monitors of the visitor's own besides the made-up ones, checked
    /// every minute at most.
    pub limits: Limits,
    /// Which destinations channels may name, though nothing is sent.
    pub network: Network,
    /// Most messages kept in each inbox; older ones are dropped.
    pub inbox_size: usize,
}

impl Default for DemoSettings {
    fn default() -> Self {
        Self {
            lifetime: Duration::from_secs(2 * 3600),
            max_sandboxes: 30,
            starts_per_hour: 5,
            writes_per_hour: 120,
            subscriptions_per_hour: 600,
            subscriptions_per_client: 10,
            limits: Limits {
                max_monitors: Some(40),
                min_interval: Interval::from_secs(60).expect("a valid interval"),
                monthly_alert_emails: Some(200),
                max_agents: Some(0),
                max_subscribers: Some(20),
            },
            network: Network::Public,
            inbox_size: 50,
        }
    }
}

/// Why a visitor did not get a sandbox.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StartError {
    #[error("this address started too many demos in the last hour")]
    TooMany,
    #[error("the demo is full")]
    Full,
    #[error("could not seed a sandbox: {0}")]
    Seed(#[from] SeedError),
    #[error("could not seed a sandbox: the task failed")]
    Failed,
}

impl From<StorageError> for StartError {
    fn from(error: StorageError) -> Self {
        Self::Seed(error.into())
    }
}

/// A notification filed in a sandbox's inbox instead of being sent.
#[derive(Debug, Clone)]
pub(crate) struct Message {
    pub at: Timestamp,
    pub preview: Preview,
}

/// The public demo: its sandboxes, their made-up monitors and their
/// inboxes. Cheap to clone; clones share everything.
///
/// It is the API's and the engine's [`Notifier`], so every notification a
/// sandbox would send lands in its inbox; [`Demo::simulate`] makes up the
/// made-up monitors' results for the engine's probe; and
/// [`Demo::tick`], every minute or so, pings the made-up cron jobs and
/// deletes sandboxes that have expired.
#[derive(Clone)]
pub struct Demo {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Demo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Demo")
            .field("settings", &self.inner.settings)
            .finish_non_exhaustive()
    }
}

struct Inner {
    store: Arc<dyn Storage>,
    settings: DemoSettings,
    clock: Arc<dyn Clock>,
    /// Shared with each [`SubscriptionHold`], which may outlive a request.
    state: Arc<Mutex<State>>,
    /// Seeding writes many rows; a few at a time keeps the database
    /// responsive for everyone else.
    seeding: tokio::sync::Semaphore,
    /// The engine, which hears of each new sandbox's monitors. Set by
    /// [`Demo::layer`].
    events: OnceLock<Arc<dyn MonitorEvents>>,
}

#[derive(Default)]
struct State {
    sandboxes: HashMap<AccountId, Sandbox>,
    /// Sandboxes being seeded, which count toward the limit.
    starting: usize,
    /// When each client address started its recent sandboxes.
    starts: HashMap<IpAddr, VecDeque<Timestamp>>,
    simulated: HashMap<MonitorId, Simulated>,
    inboxes: HashMap<AccountId, VecDeque<Message>>,
    subscriptions: Subscriptions,
}

/// Status-page subscriptions taken or being handled this hour: when it
/// began, which hour it is, how many, and how many by each client that
/// has any.
#[derive(Default)]
struct Subscriptions {
    began: Option<i64>,
    hour: u64,
    taken: usize,
    by_client: HashMap<IpAddr, usize>,
}

impl Subscriptions {
    /// Holds one of the slots of the hour at `now` for `client`, returning
    /// that hour, or says how long until there are some again.
    fn hold(&mut self, client: IpAddr, now: i64, settings: &DemoSettings) -> Result<u64, Duration> {
        let began = match self.began {
            Some(began) if now - began < 60 * MINUTE => began,
            _ => {
                *self = Self {
                    began: Some(now),
                    hour: self.hour + 1,
                    ..Self::default()
                };
                now
            }
        };
        let by_client = self.by_client.get(&client).copied().unwrap_or(0);
        if self.taken >= settings.subscriptions_per_hour
            || by_client >= settings.subscriptions_per_client
        {
            let left = u64::try_from(began + 60 * MINUTE - now).unwrap_or(0);
            return Err(Duration::from_millis(left.max(1000)));
        }
        self.by_client.insert(client, by_client + 1);
        self.taken += 1;
        Ok(self.hour)
    }

    /// Gives back a slot held in `hour` for `client`, unless that hour is
    /// over: the next one's are not its to give.
    fn give_back(&mut self, client: IpAddr, hour: u64) {
        if hour != self.hour {
            return;
        }
        if let Some(by_client) = self.by_client.get_mut(&client) {
            *by_client -= 1;
            self.taken -= 1;
            if *by_client == 0 {
                self.by_client.remove(&client);
            }
        }
    }
}

/// Whether the API refused a subscription request, storing nothing: a
/// client error. A server error may follow a stored subscriber, as when
/// the link that confirms it cannot be signed, so it keeps its slot.
fn refused(status: axum::http::StatusCode) -> bool {
    status.is_client_error()
}

/// A subscription slot held while its request is handled. The slot is
/// used unless [`SubscriptionHold::give_back`] returns it, which the guard
/// does when the API refuses the request ([`refused`]). A request cancelled midway keeps
/// it: its subscriber may already be stored, and a client that cancels
/// uses no more than one whose subscriptions are taken.
struct SubscriptionHold {
    state: Arc<Mutex<State>>,
    client: IpAddr,
    hour: u64,
}

impl SubscriptionHold {
    fn give_back(self) {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .subscriptions
            .give_back(self.client, self.hour);
    }
}

/// Whether `request` asks to subscribe to a status page, signed out.
fn is_subscription(request: &Request) -> bool {
    *request.method() == Method::POST && request.uri().path().ends_with("/subscribe")
}

/// Whether `request` is never refused or made to wait: signing out, and
/// heartbeat pings, which cron jobs send, cookie or not.
fn is_exempt(request: &Request) -> bool {
    let path = request.uri().path();
    matches!(path, "/logout" | "/api/v1/auth/logout") || path.starts_with("/ping/")
}

struct Sandbox {
    expires_at: Timestamp,
    /// The made-up cron jobs that report every minute.
    heartbeats: Vec<MonitorId>,
    /// When its visitor's recent writes were made, for
    /// [`DemoSettings::writes_per_hour`].
    writes: VecDeque<Timestamp>,
    /// Held through each of its writes, one at a time, so two at once
    /// cannot both pass a limit that only one fits under.
    writing: Arc<tokio::sync::Mutex<()>>,
}

/// What [`Demo::guard`] does with a request.
enum Gate {
    /// Not a sandbox's write: served as it is.
    Pass,
    /// A sandbox's write, served while holding its lock.
    Write(Arc<tokio::sync::Mutex<()>>),
    /// A sandbox's write past its hourly budget.
    Refuse,
}

/// A made-up monitor whose results are made up, while its check is the
/// one it was seeded with.
#[derive(Debug, Clone)]
struct Simulated {
    account: AccountId,
    seeded: SeededMonitor,
    /// When its sandbox started: its story is told from then.
    since: Timestamp,
}

const MINUTE: i64 = 60_000;

impl Demo {
    /// A demo over an empty `store`. Reserves the published login, so no
    /// sandbox can take it and first-run setup is never offered.
    /// `clock` dates the inbox's messages.
    pub async fn new(
        store: Arc<dyn Storage>,
        settings: DemoSettings,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, SeedError> {
        let now = clock.now();
        let account = store.ensure_default_account(now).await?.id;
        let unusable = random_hex::<32>()?;
        let hash = uptimefish_api::auth::hash_password(unusable).await?;
        store
            .create_user(
                account,
                &NewUser {
                    email: EMAIL.into(),
                    password_hash: hash,
                    role: Role::Viewer,
                },
                now,
            )
            .await?;
        Ok(Self {
            inner: Arc::new(Inner {
                store,
                settings,
                clock,
                state: Arc::default(),
                seeding: tokio::sync::Semaphore::new(2),
                events: OnceLock::new(),
            }),
        })
    }

    pub fn settings(&self) -> &DemoSettings {
        &self.inner.settings
    }

    /// Serves `app` as the demo: its pages say so, the login page starts
    /// sandboxes, and the inbox page shows their messages.
    ///
    /// A sandbox's writes, as `api` authenticates them, are made one at a
    /// time and limited to [`DemoSettings::writes_per_hour`]. `api`'s engine
    /// is told of each new sandbox's monitors.
    pub fn layer(&self, app: Router, api: ApiState) -> Router {
        let demo = self.clone();
        let _ = self.inner.events.set(api.events().clone());
        app.layer(axum::middleware::from_fn(
            move |request: Request, next: Next| {
                let demo = demo.clone();
                let api = api.clone();
                async move {
                    DEMO.scope(demo.clone(), demo.guard(&api, request, next))
                        .await
                }
            },
        ))
    }

    async fn guard(&self, api: &ApiState, request: Request, next: Next) -> Response {
        if is_subscription(&request) {
            let client = client_key(client_ip(
                api.config(),
                request.headers(),
                request.extensions(),
            ));
            let hold = match self.hold_subscription(client) {
                Ok(hold) => hold,
                Err(retry_after) => return ApiError::rate_limited(retry_after).into_response(),
            };
            let response = next.run(request).await;
            if refused(response.status()) {
                hold.give_back();
            }
            return response;
        }
        if matches!(
            *request.method(),
            Method::GET | Method::HEAD | Method::OPTIONS
        ) || is_exempt(&request)
        {
            return next.run(request).await;
        }
        // Cached in the request, so the handler does not authenticate again.
        let (mut parts, body) = request.into_parts();
        let user = <CurrentUser as OptionalFromRequestParts<ApiState>>::from_request_parts(
            &mut parts, api,
        )
        .await;
        let request = Request::from_parts(parts, body);
        let account = match user {
            Ok(Some(user)) => user.account(),
            Ok(None) => return next.run(request).await,
            // Refused, not passed on: the handler would authenticate again,
            // and might succeed past the lock and the budget.
            Err(error) => return error.into_response(),
        };
        let gate = {
            let now = self.inner.clock.now();
            let hour_ago = Timestamp::from_unix_millis(now.as_unix_millis() - 60 * MINUTE);
            let budget = self.inner.settings.writes_per_hour;
            let mut state = self.state();
            match state.sandboxes.get_mut(&account) {
                None => Gate::Pass,
                Some(sandbox) => {
                    while sandbox.writes.front().is_some_and(|at| *at <= hour_ago) {
                        sandbox.writes.pop_front();
                    }
                    if sandbox.writes.len() >= budget {
                        Gate::Refuse
                    } else {
                        sandbox.writes.push_back(now);
                        Gate::Write(sandbox.writing.clone())
                    }
                }
            }
        };
        match gate {
            Gate::Pass => next.run(request).await,
            Gate::Refuse => ApiError::rate_limited(Duration::from_secs(5 * 60)).into_response(),
            Gate::Write(writing) => {
                let _one_at_a_time = writing.lock().await;
                next.run(request).await
            }
        }
    }

    /// Holds one of this hour's subscription slots for `client`, or says
    /// how long until there are some again.
    fn hold_subscription(&self, client: IpAddr) -> Result<SubscriptionHold, Duration> {
        let now = self.inner.clock.now().as_unix_millis();
        let hour = self
            .state()
            .subscriptions
            .hold(client, now, &self.inner.settings)?;
        Ok(SubscriptionHold {
            state: self.inner.state.clone(),
            client,
            hour,
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Makes a sandbox for a visitor at `client` and returns its owner, to
    /// sign in. Seeding goes on if the visitor gives up waiting, so a
    /// sandbox is never left half made.
    pub(crate) async fn start(&self, client: IpAddr, now: Timestamp) -> Result<User, StartError> {
        let settings = &self.inner.settings;
        {
            let mut state = self.state();
            let hour_ago = Timestamp::from_unix_millis(now.as_unix_millis() - 60 * MINUTE);
            state.starts.retain(|_, starts| {
                starts.retain(|at| *at > hour_ago);
                !starts.is_empty()
            });
            let client = client_key(client);
            let starts = state.starts.get(&client).map_or(0, VecDeque::len);
            if starts >= settings.starts_per_hour {
                return Err(StartError::TooMany);
            }
            if state.sandboxes.len() + state.starting >= settings.max_sandboxes {
                return Err(StartError::Full);
            }
            state.starting += 1;
            state.starts.entry(client).or_default().push_back(now);
        }
        let demo = self.clone();
        let seeded = tokio::spawn(async move {
            let result = demo.seed(now).await;
            demo.state().starting -= 1;
            result
        })
        .await;
        match seeded {
            Ok(result) => result,
            Err(_) => {
                self.state().starting -= 1;
                Err(StartError::Failed)
            }
        }
    }

    async fn seed(&self, now: Timestamp) -> Result<User, StartError> {
        let _permit = self
            .inner
            .seeding
            .acquire()
            .await
            .map_err(|_| StartError::Failed)?;
        let store = &self.inner.store;
        // Unguessable, so no visitor can take a future sandbox's login or
        // status page address and stop it from being made. Apart, so the
        // status page, which a visitor may share, says nothing of the login.
        // Its password is the sandbox's own and never shown: a visitor
        // signs in by starting a sandbox, so nobody can sign in to one
        // that is not theirs.
        let email = format!("demo-{}@acme.test", random_hex::<8>()?);
        let slug = format!("acme-{}", random_hex::<5>()?);
        let password = random_hex::<16>()?;
        let account = store.create_account("Acme", now).await?.id;
        let seeded = match seed_account(
            store,
            account,
            (&email, password),
            &slug,
            now.as_unix_millis(),
            Detail::Light,
        )
        .await
        {
            Ok(seeded) => seeded,
            Err(error) => {
                if let Err(error) = store.delete_account(account).await {
                    tracing::warn!(%error, "could not delete a half-seeded demo sandbox");
                }
                return Err(error.into());
            }
        };
        let heartbeats = seeded
            .monitors
            .iter()
            .filter(|m| {
                matches!(m.check, Check::Heartbeat(_))
                    && matches!(m.pattern, Pattern::Steady | Pattern::Spiky)
            })
            .map(|m| m.id)
            .collect();
        let expires_at = Timestamp::from_unix_millis(
            now.as_unix_millis() + self.inner.settings.lifetime.as_millis() as i64,
        );
        let running: Vec<MonitorId> = seeded
            .monitors
            .iter()
            .filter(|m| m.pattern != Pattern::Paused)
            .map(|m| m.id)
            .collect();
        let mut state = self.state();
        for monitor in seeded.monitors {
            state.simulated.insert(
                monitor.id,
                Simulated {
                    account,
                    seeded: monitor,
                    since: now,
                },
            );
        }
        state.sandboxes.insert(
            account,
            Sandbox {
                expires_at,
                heartbeats,
                writes: VecDeque::new(),
                writing: Arc::default(),
            },
        );
        tracing::info!(
            account = account.get(),
            sandboxes = state.sandboxes.len(),
            "started a demo sandbox"
        );
        drop(state);
        // Only now, when their results are sure to be made up. Without this
        // the engine finds them up to half a minute later, and until then
        // has no monitor to check when the visitor asks for a check.
        if let Some(events) = self.inner.events.get() {
            for id in running {
                events.monitor_changed(id);
            }
        }
        Ok(seeded.owner)
    }

    /// When the account's sandbox is deleted, if it is one.
    pub(crate) fn expires_at(&self, account: AccountId) -> Option<Timestamp> {
        self.state().sandboxes.get(&account).map(|s| s.expires_at)
    }

    /// The account's inbox, newest first.
    pub(crate) fn inbox(&self, account: AccountId) -> Vec<Message> {
        self.state()
            .inboxes
            .get(&account)
            .map(|messages| messages.iter().cloned().collect())
            .unwrap_or_default()
    }

    fn file(&self, account: u64, preview: Preview, at: Timestamp) {
        let account = AccountId(account);
        let size = self.inner.settings.inbox_size;
        let mut state = self.state();
        // Nothing is kept for an account that is not a live sandbox, such
        // as one deleted while its alert was on the way.
        if !state.sandboxes.contains_key(&account) {
            return;
        }
        let inbox = state.inboxes.entry(account).or_default();
        inbox.push_front(Message { at, preview });
        inbox.truncate(size);
    }

    /// The result of checking `monitor` at `started_at`, made up, if it is
    /// one of a sandbox's made-up monitors and still has the check it was
    /// seeded with. `None` for anything else: check it for real.
    pub fn simulate(&self, monitor: &Monitor, started_at: Timestamp) -> Option<CheckResult> {
        let simulated = self.state().simulated.get(&monitor.id).cloned()?;
        if simulated.seeded.check != monitor.check {
            return None;
        }
        Some(simulated.result(started_at))
    }

    /// Pings the sandboxes' made-up cron jobs and deletes the sandboxes
    /// that have expired, telling `events` (the engine) about both. Call it
    /// about once a minute.
    pub async fn tick(&self, now: Timestamp, events: &dyn MonitorEvents) {
        let (expired, beats) = {
            let state = self.state();
            let expired: Vec<AccountId> = state
                .sandboxes
                .iter()
                .filter(|(_, sandbox)| sandbox.expires_at <= now)
                .map(|(account, _)| *account)
                .collect();
            let beats: Vec<(AccountId, MonitorId)> = state
                .sandboxes
                .iter()
                .filter(|(_, sandbox)| sandbox.expires_at > now)
                .flat_map(|(account, sandbox)| sandbox.heartbeats.iter().map(|id| (*account, *id)))
                .collect();
            (expired, beats)
        };
        for account in expired {
            self.delete(account, events).await;
        }
        for (account, id) in beats {
            self.beat(account, id, now, events).await;
        }
    }

    /// Records a ping from a made-up cron job, as its job would, unless the
    /// visitor paused it or made it something else.
    async fn beat(
        &self,
        account: AccountId,
        id: MonitorId,
        now: Timestamp,
        events: &dyn MonitorEvents,
    ) {
        let store = &self.inner.store;
        let Ok(record) = store.monitor(account, id).await else {
            return;
        };
        let seeded = self
            .state()
            .simulated
            .get(&id)
            .is_some_and(|s| s.seeded.check == record.monitor.check);
        if record.monitor.paused || !seeded {
            return;
        }
        match store.record_ping(id, now).await {
            Ok(()) => events.heartbeat(id, now),
            Err(StorageError::NotFound) => {}
            Err(error) => tracing::warn!(%error, "could not record a demo ping"),
        }
    }

    /// Deletes a sandbox's account and forgets it. Left for the next tick
    /// if the database fails.
    async fn delete(&self, account: AccountId, events: &dyn MonitorEvents) {
        let store = &self.inner.store;
        let monitors = match store.monitors(account).await {
            Ok(monitors) => monitors,
            Err(error) => {
                tracing::warn!(%error, "could not list an expired demo sandbox's monitors");
                return;
            }
        };
        match store.delete_account(account).await {
            Ok(()) | Err(StorageError::NotFound) => {}
            Err(error) => {
                tracing::warn!(%error, "could not delete an expired demo sandbox");
                return;
            }
        }
        for record in &monitors {
            events.monitor_removed(record.monitor.id);
        }
        let mut state = self.state();
        state.sandboxes.remove(&account);
        state.inboxes.remove(&account);
        state.simulated.retain(|_, s| s.account != account);
        tracing::info!(
            account = account.get(),
            sandboxes = state.sandboxes.len(),
            "deleted an expired demo sandbox"
        );
    }
}

impl Simulated {
    /// The made-up monitor's story, from its sandbox's start: the orders
    /// API that was down recovers after 12 minutes, the payments provider
    /// fails for three minutes 20 minutes in, the replica is sometimes
    /// slow, and everything else stays up.
    fn result(&self, at: Timestamp) -> CheckResult {
        let id = self.seeded.id;
        let age = at.as_unix_millis() - self.since.as_unix_millis();
        // By the moment, not the minute, so a check the visitor asks for
        // differs from the scheduled one beside it.
        let moment = at.as_unix_millis() as u64;
        let noise = |salt: u64| unit(id.get() ^ moment.rotate_left(17) ^ salt);
        let mut ms = self.seeded.base_ms.max(1) as f64 * (0.85 + noise(1) * 0.3);
        let up = match self.seeded.pattern {
            Pattern::Down => age >= 12 * MINUTE,
            Pattern::Flaky => !(20 * MINUTE..23 * MINUTE).contains(&age),
            Pattern::Spiky => {
                if noise(2) < 0.04 {
                    ms *= 4.0 + noise(3) * 6.0;
                }
                true
            }
            Pattern::Steady | Pattern::Paused | Pattern::New => true,
        };
        made_up_result(id, &self.seeded.check, at.as_unix_millis(), up, ms)
    }
}

/// Whom `ip` counts as for [`DemoSettings::starts_per_hour`]: an IPv4
/// address itself, an IPv6 address by its /64.
fn client_key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & !u128::from(u64::MAX))),
        },
    }
}

/// `N` random bytes, in hex.
fn random_hex<const N: usize>() -> Result<String, SeedError> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes)
        .map_err(|_| SeedError::Password(uptimefish_api::ApiError::internal()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// A number in `0..1` that looks random, from `seed`.
pub(super) fn unit(seed: u64) -> f64 {
    // SplitMix64's finalizer.
    let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    (z % 10_000) as f64 / 10_000.0
}

#[async_trait::async_trait]
impl Notifier for Demo {
    async fn send(
        &self,
        account: u64,
        channel: &ChannelConfig,
        event: &Event,
    ) -> Result<(), DeliveryError> {
        channel.validate_for(&self.inner.settings.network)?;
        self.file(account, channel.preview(event), self.inner.clock.now());
        Ok(())
    }

    fn email_configured(&self) -> bool {
        true
    }

    async fn send_email(&self, account: u64, email: &OutgoingEmail) -> Result<(), DeliveryError> {
        self.file(account, email.preview(), self.inner.clock.now());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> DemoSettings {
        DemoSettings {
            subscriptions_per_hour: 3,
            subscriptions_per_client: 2,
            ..DemoSettings::default()
        }
    }

    const A: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 1));
    const B: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 2));

    #[test]
    fn a_slot_given_back_late_is_not_taken_from_the_next_hour() {
        let mut subscriptions = Subscriptions::default();
        let old = subscriptions.hold(A, 0, &settings()).unwrap();
        // The hour turns while that request is handled; A takes two more.
        let now = 61 * MINUTE;
        subscriptions.hold(A, now, &settings()).unwrap();
        subscriptions.hold(A, now, &settings()).unwrap();
        subscriptions.give_back(A, old);
        assert!(subscriptions.hold(A, now, &settings()).is_err());
        assert_eq!(subscriptions.taken, 2);
    }

    #[test]
    fn clients_refused_or_given_back_leave_nothing_behind() {
        let mut subscriptions = Subscriptions::default();
        for _ in 0..3 {
            subscriptions.hold(A, 0, &settings()).ok();
        }
        subscriptions.hold(B, 0, &settings()).unwrap();
        // Full: a new client is refused and not remembered.
        let other = IpAddr::V4(std::net::Ipv4Addr::new(198, 51, 100, 3));
        assert!(subscriptions.hold(other, 0, &settings()).is_err());
        assert!(!subscriptions.by_client.contains_key(&other));
        let hour = subscriptions.hour;
        subscriptions.give_back(B, hour);
        assert!(!subscriptions.by_client.contains_key(&B));
    }

    #[test]
    fn only_a_refusal_gives_a_slot_back() {
        use axum::http::StatusCode;
        for status in [
            StatusCode::NOT_FOUND,
            StatusCode::FORBIDDEN,
            StatusCode::UNPROCESSABLE_ENTITY,
            StatusCode::TOO_MANY_REQUESTS,
        ] {
            assert!(refused(status), "{status}");
        }
        // A subscriber may be stored before any of these.
        for status in [
            StatusCode::OK,
            StatusCode::ACCEPTED,
            StatusCode::SEE_OTHER,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert!(!refused(status), "{status}");
        }
    }

    #[test]
    fn a_slot_is_given_back_only_when_asked() {
        let state: Arc<Mutex<State>> = Arc::default();
        let hold = |state: &Arc<Mutex<State>>| {
            let hour = state
                .lock()
                .unwrap()
                .subscriptions
                .hold(A, 0, &settings())
                .unwrap();
            SubscriptionHold {
                state: state.clone(),
                client: A,
                hour,
            }
        };
        // A request the API refused.
        hold(&state).give_back();
        assert_eq!(state.lock().unwrap().subscriptions.taken, 0);
        // A request cancelled midway, whose subscriber may be stored.
        drop(hold(&state));
        assert_eq!(state.lock().unwrap().subscriptions.taken, 1);
    }
}

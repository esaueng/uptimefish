//! An in-process API on an in-memory SQLite store, and a small request DSL.

use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::AtomicI64;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;
use uptimefish_api::{ApiConfig, ApiState, Clock, EmailPauses, ManualClock, MonitorEvents, router};
use uptimefish_core::{CheckResult, LocationId, MonitorId, Outcome, Timestamp};
use uptimefish_notify::{DeliveryError, Dispatcher, MailTransport, Network};
use uptimefish_storage::{Account, NewUser, Role, SqliteStore, Storage, User};
use url::Url;

pub const BASE: &str = "https://uptime.example";
pub const COOKIE: &str = "__Host-uw_session";
pub const OWNER_EMAIL: &str = "owner@example.com";
pub const PASSWORD: &str = "correct horse battery";
/// 2026-01-01T00:00:00Z.
pub const START: i64 = 1_767_225_600_000;

/// What the API told the engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recorded {
    Changed(MonitorId),
    Removed(MonitorId),
    Heartbeat(MonitorId, Timestamp),
    MaintenanceChanged,
    AgentResults(Vec<CheckResult>),
    CheckNow(MonitorId),
}

#[derive(Debug, Default)]
pub struct Recorder(
    Mutex<Vec<Recorded>>,
    Mutex<AgentReply>,
    Mutex<Vec<tokio::sync::oneshot::Sender<bool>>>,
    Mutex<CheckReply>,
);

/// How the recorder answers a request to check a monitor now, standing in
/// for the engine.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CheckReply {
    /// Not run, known at once.
    #[default]
    NotRun,
    /// Not run, known only after a moment.
    NotRunLater,
    /// Ran, with this outcome.
    Finished(Outcome),
    /// Never finishes.
    Hold,
}

impl CheckReply {
    pub const UP: Self = Self::Finished(Outcome::Up { status: Some(200) });
}

/// How the recorder answers agent results, standing in for the engine.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AgentReply {
    /// Stored.
    #[default]
    Handled,
    /// Could not be stored.
    Failed,
    /// Answers only once [`Recorder::release`] is called.
    Hold,
}

impl Recorder {
    pub fn take(&self) -> Vec<Recorded> {
        std::mem::take(&mut *self.0.lock().unwrap())
    }

    /// Sets how agent results are answered from now on.
    pub fn agent_reply(&self, reply: AgentReply) {
        *self.1.lock().unwrap() = reply;
    }

    /// Sets how requests to check a monitor are answered from now on.
    pub fn check_reply(&self, reply: CheckReply) {
        *self.3.lock().unwrap() = reply;
    }

    /// Answers every batch held so far with `handled`.
    pub fn release(&self, handled: bool) {
        for held in self.2.lock().unwrap().drain(..) {
            let _ = held.send(handled);
        }
    }
}

impl MonitorEvents for Recorder {
    fn monitor_changed(&self, id: MonitorId) {
        self.0.lock().unwrap().push(Recorded::Changed(id));
    }

    fn monitor_removed(&self, id: MonitorId) {
        self.0.lock().unwrap().push(Recorded::Removed(id));
    }

    fn heartbeat(&self, id: MonitorId, at: Timestamp) {
        self.0.lock().unwrap().push(Recorded::Heartbeat(id, at));
    }

    fn maintenance_changed(&self) {
        self.0.lock().unwrap().push(Recorded::MaintenanceChanged);
    }

    fn agent_results(&self, results: Vec<CheckResult>) -> uptimefish_api::AgentResultsHandled {
        self.0.lock().unwrap().push(Recorded::AgentResults(results));
        match *self.1.lock().unwrap() {
            AgentReply::Handled => Box::pin(std::future::ready(true)),
            AgentReply::Failed => Box::pin(std::future::ready(false)),
            AgentReply::Hold => {
                let (reply, answer) = tokio::sync::oneshot::channel();
                self.2.lock().unwrap().push(reply);
                Box::pin(async move { answer.await.unwrap_or(false) })
            }
        }
    }

    fn check_now(&self, id: MonitorId) -> uptimefish_api::CheckNowFinished {
        self.0.lock().unwrap().push(Recorded::CheckNow(id));
        match self.3.lock().unwrap().clone() {
            CheckReply::NotRun => Box::pin(std::future::ready(None)),
            CheckReply::NotRunLater => Box::pin(async {
                tokio::time::sleep(Duration::from_millis(10)).await;
                None
            }),
            CheckReply::Finished(outcome) => Box::pin(std::future::ready(Some(CheckResult {
                monitor: id,
                location: LocationId(1),
                started_at: Timestamp::from_unix_millis(START),
                elapsed: Duration::from_millis(84),
                outcome,
                tls_days_remaining: None,
            }))),
            CheckReply::Hold => Box::pin(std::future::pending()),
        }
    }
}

/// A mail transport that keeps what it is given, as wire text, or fails
/// while told to.
#[derive(Debug, Default)]
pub struct Mailbox {
    messages: Mutex<Vec<String>>,
    failing: std::sync::atomic::AtomicBool,
    /// Sends so far, kept or failed.
    calls: std::sync::atomic::AtomicUsize,
    /// Sends, by number from 0, that fail.
    failing_calls: Mutex<Vec<usize>>,
}

impl Mailbox {
    /// Makes every send fail, or work again.
    pub fn fail(&self, failing: bool) {
        self.failing
            .store(failing, std::sync::atomic::Ordering::SeqCst);
    }

    /// Makes the send numbered `call`, from 0, fail.
    pub fn fail_call(&self, call: usize) {
        self.failing_calls.lock().unwrap().push(call);
    }

    /// Sends attempted so far.
    pub fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn messages(&self) -> Vec<String> {
        self.messages.lock().unwrap().clone()
    }

    /// Waits up to two seconds for at least `n` messages, as emails are
    /// sent in the background.
    pub async fn wait_for(&self, n: usize) -> Vec<String> {
        for _ in 0..200 {
            let messages = self.messages();
            if messages.len() >= n {
                return messages;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        self.messages()
    }
}

impl MailTransport for Mailbox {
    fn send(
        &self,
        message: lettre::Message,
    ) -> Pin<Box<dyn Future<Output = Result<(), DeliveryError>> + Send + '_>> {
        Box::pin(async move {
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if self.failing.load(std::sync::atomic::Ordering::SeqCst)
                || self.failing_calls.lock().unwrap().contains(&call)
            {
                return Err(DeliveryError::Timeout);
            }
            let wire = String::from_utf8_lossy(&message.formatted())
                .replace("=\r\n", "")
                .replace("=3D", "=");
            self.messages.lock().unwrap().push(wire);
            Ok(())
        })
    }
}

pub struct App {
    pub router: Router,
    pub state: ApiState,
    pub store: Arc<dyn Storage>,
    pub clock: Arc<ManualClock>,
    pub database_clock: Arc<DatabaseClock>,
    pub events: Arc<Recorder>,
}

/// How a request authenticates.
#[derive(Debug, Clone)]
pub enum Auth {
    None,
    Cookie(String),
    Bearer(String),
}

pub async fn app() -> App {
    app_with(|_| {}).await
}

pub async fn app_with(configure: impl FnOnce(&mut ApiConfig)) -> App {
    build(configure, None, EmailPauses::default()).await
}

/// An app whose dispatcher sends email into the returned mailbox.
pub async fn app_with_mail(configure: impl FnOnce(&mut ApiConfig)) -> (App, Arc<Mailbox>) {
    app_with_pauses(configure, EmailPauses::default()).await
}

/// [`app_with_mail`], pausing the confirmation email path where told.
pub async fn app_with_pauses(
    configure: impl FnOnce(&mut ApiConfig),
    pauses: EmailPauses,
) -> (App, Arc<Mailbox>) {
    let mailbox = Arc::new(Mailbox::default());
    (
        build(configure, Some(mailbox.clone()), pauses).await,
        mailbox,
    )
}

async fn build(
    configure: impl FnOnce(&mut ApiConfig),
    mail: Option<Arc<Mailbox>>,
    pauses: EmailPauses,
) -> App {
    let store: Arc<dyn Storage> = Arc::new(SqliteStore::open_in_memory().await.unwrap());
    let mut config = ApiConfig::new(Url::parse(BASE).unwrap());
    config.network = Network::Any;
    configure(&mut config);
    let dispatcher = match mail {
        Some(mail) => Dispatcher::with_mail_transport(
            config.network.clone(),
            Duration::from_secs(5),
            "status@uptime.example",
            mail,
        )
        .unwrap(),
        None => Dispatcher::new(config.network.clone(), Duration::from_secs(5), None).unwrap(),
    };
    let clock = Arc::new(ManualClock::new(Timestamp::from_unix_millis(START)));
    let database_clock = Arc::new(DatabaseClock {
        api: clock.clone(),
        skew_ms: AtomicI64::new(0),
    });
    let events = Arc::new(Recorder::default());
    let state = ApiState::new(store.clone(), Arc::new(dispatcher), config)
        .with_clock(clock.clone())
        .with_claim_clock(database_clock.clone())
        .with_events(events.clone())
        .with_email_pauses(pauses);
    App {
        router: router(state.clone()),
        state,
        store,
        clock,
        database_clock,
        events,
    }
}

/// The clock confirmation claims read, standing in for the database's: the
/// API's clock, ahead by a skew tests can set.
pub struct DatabaseClock {
    api: Arc<ManualClock>,
    skew_ms: AtomicI64,
}

impl DatabaseClock {
    /// Runs the database's clock `skew` ahead of the API's.
    pub fn set_skew(&self, skew: Duration) {
        let skew = i64::try_from(skew.as_millis()).unwrap();
        self.skew_ms
            .store(skew, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Clock for DatabaseClock {
    fn now(&self) -> Timestamp {
        let skew = self.skew_ms.load(std::sync::atomic::Ordering::SeqCst);
        Timestamp::from_unix_millis(self.api.now().as_unix_millis() + skew)
    }
}

impl App {
    /// A second API process over the same store and clock, with its own
    /// in-memory state (locks, rate limits), as in a multi-replica
    /// deployment.
    pub fn replica(&self) -> App {
        let state = ApiState::new(
            self.store.clone(),
            self.state.dispatcher().clone(),
            self.state.config().clone(),
        )
        .with_clock(self.clock.clone())
        .with_claim_clock(self.database_clock.clone())
        .with_events(self.events.clone());
        App {
            router: router(state.clone()),
            state,
            store: self.store.clone(),
            clock: self.clock.clone(),
            database_clock: self.database_clock.clone(),
            events: self.events.clone(),
        }
    }

    pub fn call(&self, method: Method, path: &str) -> Call<'_> {
        Call {
            app: self,
            method,
            path: path.to_owned(),
            auth: Auth::None,
            body: None,
            raw_body: None,
            headers: Vec::new(),
            csrf: true,
            ip: None,
        }
    }

    pub fn get(&self, path: &str) -> Call<'_> {
        self.call(Method::GET, path)
    }

    pub fn post(&self, path: &str) -> Call<'_> {
        self.call(Method::POST, path)
    }

    pub fn put(&self, path: &str) -> Call<'_> {
        self.call(Method::PUT, path)
    }

    pub fn patch(&self, path: &str) -> Call<'_> {
        self.call(Method::PATCH, path)
    }

    pub fn delete(&self, path: &str) -> Call<'_> {
        self.call(Method::DELETE, path)
    }

    pub fn advance(&self, by: Duration) {
        self.clock.advance(by);
    }

    /// Runs first-run setup and returns the owner's session cookie.
    pub async fn setup_owner(&self) -> Auth {
        let response = self
            .post("/api/v1/setup")
            .json(json!({ "email": OWNER_EMAIL, "password": PASSWORD }))
            .send()
            .await;
        assert_eq!(response.status, StatusCode::CREATED, "{}", response.text);
        Auth::Cookie(response.session().expect("setup sets a session cookie"))
    }

    pub async fn login(&self, email: &str, password: &str) -> Response {
        self.post("/api/v1/auth/login")
            .json(json!({ "email": email, "password": password }))
            .send()
            .await
    }

    /// Logs in and returns the session cookie.
    pub async fn session(&self, email: &str) -> Auth {
        let response = self.login(email, PASSWORD).await;
        assert_eq!(response.status, StatusCode::OK, "{}", response.text);
        Auth::Cookie(response.session().unwrap())
    }

    /// Creates a user through the API as `by`, and logs them in.
    pub async fn user(&self, by: &Auth, email: &str, role: &str) -> Auth {
        let response = self
            .post("/api/v1/users")
            .auth(by)
            .json(json!({ "email": email, "password": PASSWORD, "role": role }))
            .send()
            .await;
        assert_eq!(response.status, StatusCode::CREATED, "{}", response.text);
        self.session(email).await
    }

    /// Creates an API token as `by` and returns it as bearer auth.
    pub async fn token(&self, by: &Auth, read_only: bool) -> Auth {
        let response = self
            .post("/api/v1/tokens")
            .auth(by)
            .json(json!({ "name": "ci", "read_only": read_only }))
            .send()
            .await;
        assert_eq!(response.status, StatusCode::CREATED, "{}", response.text);
        Auth::Bearer(response.body["token"].as_str().unwrap().to_owned())
    }

    /// A second account with an owner, made directly in storage.
    pub async fn other_account(&self, email: &str) -> (Account, User) {
        let now = self.clock_now();
        let account = self.store.create_account("Other", now).await.unwrap();
        let hash = uptimefish_api::auth::hash_password(PASSWORD.into())
            .await
            .unwrap();
        let user = self
            .store
            .create_user(
                account.id,
                &NewUser {
                    email: email.into(),
                    password_hash: hash,
                    role: Role::Owner,
                },
                now,
            )
            .await
            .unwrap();
        (account, user)
    }

    pub fn clock_now(&self) -> Timestamp {
        use uptimefish_api::Clock;
        self.clock.now()
    }

    /// Creates an HTTP monitor and returns its id.
    pub async fn monitor(&self, by: &Auth, name: &str) -> u64 {
        let response = self
            .post("/api/v1/monitors")
            .auth(by)
            .json(http_monitor(name, 60))
            .send()
            .await;
        assert_eq!(response.status, StatusCode::CREATED, "{}", response.text);
        response.body["id"].as_u64().unwrap()
    }
}

/// An HTTP monitor's settings.
pub fn http_monitor(name: &str, interval: u32) -> Value {
    json!({
        "name": name,
        "check": {
            "type": "http",
            "url": "https://example.com/health",
            "method": "GET",
            "headers": [],
            "accepted_status": [{ "min": 200, "max": 299 }],
            "follow_redirects": true
        },
        "interval": interval,
        "timeout": 5000,
        "failure_threshold": 2
    })
}

/// A heartbeat monitor's settings: a ping every minute, five minutes' grace.
pub fn heartbeat_monitor(name: &str) -> Value {
    json!({
        "name": name,
        "check": { "type": "heartbeat", "grace": 300000 },
        "interval": 60
    })
}

pub struct Call<'a> {
    app: &'a App,
    method: Method,
    path: String,
    auth: Auth,
    body: Option<Value>,
    raw_body: Option<(Vec<u8>, Option<&'static str>)>,
    headers: Vec<(String, String)>,
    csrf: bool,
    ip: Option<IpAddr>,
}

impl Call<'_> {
    pub fn auth(mut self, auth: &Auth) -> Self {
        self.auth = auth.clone();
        self
    }

    pub fn json(mut self, body: Value) -> Self {
        self.body = Some(body);
        self
    }

    /// A body sent as is, with an optional content type.
    pub fn raw(mut self, body: impl Into<String>, content_type: Option<&'static str>) -> Self {
        self.raw_body = Some((body.into().into_bytes(), content_type));
        self
    }

    /// [`Call::raw`] with bytes that need not be text, such as gzip.
    pub fn bytes(mut self, body: Vec<u8>, content_type: Option<&'static str>) -> Self {
        self.raw_body = Some((body, content_type));
        self
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    /// Leaves out the CSRF header and Origin that cookie requests get by
    /// default.
    pub fn no_csrf(mut self) -> Self {
        self.csrf = false;
        self
    }

    pub fn client_ip(mut self, ip: &str) -> Self {
        self.ip = Some(ip.parse().unwrap());
        self
    }

    pub async fn send(self) -> Response {
        let mut request = Request::builder()
            .method(self.method.clone())
            .uri(&self.path);
        match &self.auth {
            Auth::None => {}
            Auth::Cookie(token) => {
                request = request.header(header::COOKIE, format!("{COOKIE}={token}"));
            }
            Auth::Bearer(token) => {
                request = request.header(header::AUTHORIZATION, format!("Bearer {token}"));
            }
        }
        let unsafe_method = !matches!(self.method, Method::GET | Method::HEAD);
        if self.csrf && unsafe_method && !matches!(self.auth, Auth::Bearer(_)) {
            request = request.header("x-uptimefish-csrf", "1");
            if !self
                .headers
                .iter()
                .any(|(name, _)| name.eq_ignore_ascii_case("origin"))
            {
                request = request.header(header::ORIGIN, BASE);
            }
        }
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        let body = if let Some(body) = &self.body {
            request = request.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        } else if let Some((body, content_type)) = self.raw_body {
            if let Some(content_type) = content_type {
                request = request.header(header::CONTENT_TYPE, content_type);
            }
            // As a client over a real connection would send it.
            request = request.header(header::CONTENT_LENGTH, body.len());
            Body::from(body)
        } else {
            Body::empty()
        };
        let mut request = request.body(body).unwrap();
        let ip = self.ip.unwrap_or_else(|| "192.0.2.1".parse().unwrap());
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::new(ip, 40_000)));
        let response = self.app.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        Response {
            status,
            headers,
            body,
            text,
        }
    }
}

#[derive(Debug)]
pub struct Response {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Value,
    pub text: String,
}

impl Response {
    /// The session token a `Set-Cookie` header sets, if any.
    pub fn session(&self) -> Option<String> {
        self.set_cookie()
            .and_then(|cookie| {
                cookie
                    .strip_prefix(&format!("{COOKIE}="))
                    .map(str::to_owned)
            })
            .and_then(|rest| rest.split(';').next().map(str::to_owned))
            .filter(|token| !token.is_empty())
    }

    pub fn set_cookie(&self) -> Option<&str> {
        self.headers
            .get(header::SET_COOKIE)
            .and_then(|value| value.to_str().ok())
    }

    /// The error code of an error response.
    pub fn code(&self) -> &str {
        self.body["error"]["code"].as_str().unwrap_or("")
    }

    /// Asserts the status and, for errors, the standard shape and code.
    #[track_caller]
    pub fn expect(&self, status: StatusCode, code: &str) {
        assert_eq!(self.status, status, "{}", self.text);
        if !code.is_empty() {
            assert_eq!(self.code(), code, "{}", self.text);
            assert!(
                self.body["error"]["message"].is_string(),
                "error shape: {}",
                self.text
            );
            assert_eq!(
                self.body.as_object().map(|o| o.len()),
                Some(1),
                "only `error`: {}",
                self.text
            );
        }
    }
}

//! An in-process app on an in-memory store, and a small request helper.

use std::future::Future;
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, HeaderName, Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use tower::ServiceExt;
use uptimefish_api::{ApiConfig, ApiState, ManualClock};
use uptimefish_core::{
    Check, CheckResult, Failure, HttpCheck, Incident, Interval, LocationId, Monitor, MonitorId,
    MonitorState, Outcome, Status, Timestamp,
};
use uptimefish_notify::{DeliveryError, Dispatcher, MailTransport, Network};
use uptimefish_storage::{
    AccountId, ChannelConfig, ChannelId, ChannelInput, IncidentRecord, NewUser, Role, SqliteStore,
    StatusPageInput, StatusPageMonitor, Storage,
};
use uptimefish_web::WebState;
use uptimefish_web::demo::{Demo, DemoSettings};
use url::Url;

pub const BASE: &str = "https://uptime.example";
pub const COOKIE: &str = "__Host-uw_session";
pub const OWNER: &str = "owner@example.com";
pub const PASSWORD: &str = "correct horse battery";
/// 2026-01-01T00:00:00Z.
pub const START: i64 = 1_767_225_600_000;

pub struct App {
    pub router: Router,
    pub store: Arc<dyn Storage>,
    pub clock: Arc<ManualClock>,
    /// Emails the app sent.
    pub outbox: Arc<Outbox>,
    /// The demo, for a [`demo_app`].
    pub demo: Option<Demo>,
}

/// A mail transport that keeps what it is given.
#[derive(Default)]
pub struct Outbox(Mutex<Vec<String>>);

impl MailTransport for Outbox {
    fn send(
        &self,
        message: lettre::Message,
    ) -> Pin<Box<dyn Future<Output = Result<(), DeliveryError>> + Send + '_>> {
        let text = String::from_utf8_lossy(&message.formatted()).into_owned();
        Box::pin(async move {
            self.0.lock().unwrap().push(text);
            Ok(())
        })
    }
}

impl Outbox {
    /// The emails sent so far, with quoted-printable soft line breaks and
    /// `=3D` undone so links can be found.
    pub fn sent(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap()
            .iter()
            .map(|mail| mail.replace("=\r\n", "").replace("=3D", "="))
            .collect()
    }

    /// Waits for the `n`th email, sent in the background.
    pub async fn wait_for(&self, n: usize) -> String {
        for _ in 0..200 {
            if let Some(mail) = self.sent().get(n - 1) {
                return mail.clone();
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("no email {n}");
    }
}

pub fn gunzip(bytes: &[u8]) -> Vec<u8> {
    let mut plain = Vec::new();
    std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(bytes), &mut plain).unwrap();
    plain
}

/// The path of the first link to `{BASE}/{prefix}...` in an email.
#[track_caller]
pub fn link(mail: &str, prefix: &str) -> String {
    let start = mail
        .find(&format!("{BASE}/{prefix}"))
        .unwrap_or_else(|| panic!("a {prefix} link in {mail}"))
        + BASE.len();
    mail[start..]
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '-' | '_'))
        .collect()
}

pub async fn app() -> App {
    app_with(|_| {}).await
}

/// The public demo, as `uptimefish demo` serves it, without its engine:
/// visitors who sign in with the published login get sandboxes of their
/// own, and the demo files every notification in their inbox.
pub async fn demo_app() -> App {
    demo_app_with(DemoSettings::default()).await
}

/// The demo with `settings`.
pub async fn demo_app_with(settings: DemoSettings) -> App {
    let store: Arc<dyn Storage> = Arc::new(SqliteStore::open_in_memory().await.unwrap());
    let clock = Arc::new(ManualClock::new(Timestamp::from_unix_millis(START)));
    let demo = Demo::new(store.clone(), settings, clock.clone())
        .await
        .unwrap();
    let mut config = ApiConfig::new(Url::parse(BASE).unwrap());
    uptimefish_web::demo::configure(&mut config, demo.settings());
    config.client_ip_header = Some(HeaderName::from_static("cf-connecting-ip"));
    let state =
        ApiState::new(store.clone(), Arc::new(demo.clone()), config).with_clock(clock.clone());
    let router = demo.layer(
        uptimefish_api::router(state.clone())
            .merge(uptimefish_web::router(WebState::new(state.clone()))),
        state,
    );
    App {
        router,
        store,
        clock,
        outbox: Arc::default(),
        demo: Some(demo),
    }
}

/// An app whose API configuration `configure` changes first.
pub async fn app_with(configure: impl FnOnce(&mut ApiConfig)) -> App {
    app_with_state(configure, |state| state).await
}

/// An app whose API state `change` extends, such as with a Tailscale view.
pub async fn app_with_state(
    configure: impl FnOnce(&mut ApiConfig),
    change: impl FnOnce(ApiState) -> ApiState,
) -> App {
    let store: Arc<dyn Storage> = Arc::new(SqliteStore::open_in_memory().await.unwrap());
    let mut config = ApiConfig::new(Url::parse(BASE).unwrap());
    config.network = Network::Any;
    configure(&mut config);
    let outbox = Arc::new(Outbox::default());
    let dispatcher = Dispatcher::with_mail_transport(
        config.network.clone(),
        Duration::from_secs(5),
        "status@example.com",
        outbox.clone(),
    )
    .unwrap();
    let clock = Arc::new(ManualClock::new(Timestamp::from_unix_millis(START)));
    let state = change(
        ApiState::new(store.clone(), Arc::new(dispatcher), config).with_clock(clock.clone()),
    );
    // As the server combines them.
    let router =
        uptimefish_api::router(state.clone()).merge(uptimefish_web::router(WebState::new(state)));
    App {
        router,
        store,
        clock,
        outbox,
        demo: None,
    }
}

#[derive(Debug)]
pub struct Response {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub text: String,
    /// The body as sent, for binary assets such as fonts.
    pub bytes: Vec<u8>,
}

impl Response {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }

    /// The session token a `Set-Cookie` header sets, if any.
    pub fn session(&self) -> Option<String> {
        self.header("set-cookie")
            .and_then(|cookie| cookie.strip_prefix(&format!("{COOKIE}=")))
            .and_then(|rest| rest.split(';').next())
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
    }

    /// Where a successful form post sends the browser.
    pub fn redirect(&self) -> Option<&str> {
        self.header("hx-redirect")
            .or_else(|| self.header("location"))
    }

    /// The API token a token page shows once, after creating it.
    #[track_caller]
    pub fn created_token(&self) -> String {
        let marker = "<code class=\"secret\" tabindex=\"0\">";
        let start = self.text.find(marker).expect("a new token is shown") + marker.len();
        let token: String = self.text[start..]
            .chars()
            .take_while(|c| *c != '<')
            .collect();
        assert!(token.starts_with("uw_") && token.len() > 20, "{token}");
        token
    }

    #[track_caller]
    pub fn ok(&self) -> &Self {
        assert_eq!(self.status, StatusCode::OK, "{}", self.text);
        self
    }
}

/// A request in the making.
pub struct Call<'a> {
    app: &'a App,
    method: Method,
    path: String,
    cookie: Option<String>,
    /// Other cookies, such as `uf_theme=light`.
    cookies: Vec<String>,
    form: Option<String>,
    /// A body of another type, such as a multipart upload.
    raw: Option<(String, Vec<u8>)>,
    headers: Vec<(String, String)>,
    htmx: bool,
}

impl Call<'_> {
    pub fn cookie(mut self, session: &str) -> Self {
        self.cookie = Some(session.to_owned());
        self
    }

    /// Adds a cookie besides the session's, such as `uf_theme=light`.
    pub fn with_cookie(mut self, cookie: &str) -> Self {
        self.cookies.push(cookie.to_owned());
        self
    }

    pub fn form(mut self, fields: &[(&str, &str)]) -> Self {
        let mut body = url::form_urlencoded::Serializer::new(String::new());
        for (name, value) in fields {
            body.append_pair(name, value);
        }
        self.form = Some(body.finish());
        self
    }

    pub fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }

    /// Sends `body` as `content_type`, such as a multipart upload.
    pub fn body(mut self, content_type: &str, body: Vec<u8>) -> Self {
        self.raw = Some((content_type.to_owned(), body));
        self
    }

    /// Sends a POST as a plain HTML form would: no htmx header.
    pub fn plain(mut self) -> Self {
        self.htmx = false;
        self
    }

    pub async fn send(self) -> Response {
        let mut request = Request::builder()
            .method(self.method.clone())
            .uri(&self.path);
        let mut cookies = self.cookies.clone();
        if let Some(cookie) = &self.cookie {
            cookies.insert(0, format!("{COOKIE}={cookie}"));
        }
        if !cookies.is_empty() {
            request = request.header(header::COOKIE, cookies.join("; "));
        }
        if self.method == Method::POST && self.htmx {
            request = request
                .header("hx-request", "true")
                .header(header::ORIGIN, BASE);
        }
        for (name, value) in &self.headers {
            request = request.header(name, value);
        }
        let body = match (self.form, self.raw) {
            (Some(form), _) => {
                request = request.header(header::CONTENT_TYPE, "application/x-www-form-urlencoded");
                Body::from(form)
            }
            (None, Some((content_type, raw))) => {
                request = request.header(header::CONTENT_TYPE, content_type);
                Body::from(raw)
            }
            (None, None) => Body::empty(),
        };
        let mut request = request.body(body).unwrap();
        request
            .extensions_mut()
            .insert(ConnectInfo(SocketAddr::from(([192, 0, 2, 1], 40_000))));
        let response = self.app.router.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        Response {
            status,
            headers,
            text: String::from_utf8_lossy(&bytes).into_owned(),
            bytes: bytes.to_vec(),
        }
    }
}

impl App {
    fn call(&self, method: Method, path: &str) -> Call<'_> {
        Call {
            app: self,
            method,
            path: path.to_owned(),
            cookie: None,
            cookies: Vec::new(),
            form: None,
            raw: None,
            headers: Vec::new(),
            htmx: true,
        }
    }

    pub fn get(&self, path: &str) -> Call<'_> {
        self.call(Method::GET, path)
    }

    pub fn post(&self, path: &str) -> Call<'_> {
        self.call(Method::POST, path)
    }

    pub fn now(&self) -> Timestamp {
        use uptimefish_api::Clock;
        self.clock.now()
    }

    /// First-run setup through the form; returns the owner's session.
    pub async fn setup(&self) -> String {
        let response = self
            .post("/setup")
            .form(&[("email", OWNER), ("password", PASSWORD)])
            .send()
            .await;
        assert_eq!(response.status, StatusCode::NO_CONTENT, "{}", response.text);
        response.session().expect("setup logs in")
    }

    /// Logs in through the form.
    pub async fn login(&self, email: &str) -> String {
        let response = self
            .post("/login")
            .form(&[("email", email), ("password", PASSWORD)])
            .send()
            .await;
        assert_eq!(response.status, StatusCode::NO_CONTENT, "{}", response.text);
        response.session().expect("login sets a session")
    }

    /// Adds a user to the owner's account through the form and logs them in.
    pub async fn user(&self, owner: &str, email: &str, role: &str) -> String {
        let response = self
            .post("/users")
            .cookie(owner)
            .form(&[("email", email), ("password", PASSWORD), ("role", role)])
            .send()
            .await;
        assert_eq!(response.redirect(), Some("/users"), "{}", response.text);
        self.login(email).await
    }

    pub async fn account_of(&self, email: &str) -> AccountId {
        self.store
            .user_by_email(email)
            .await
            .unwrap()
            .unwrap()
            .account
    }

    /// A second account with its own owner, made in storage.
    pub async fn other_account(&self, email: &str) -> AccountId {
        let account = self
            .store
            .create_account("Other", self.now())
            .await
            .unwrap();
        let hash = uptimefish_api::auth::hash_password(PASSWORD.into())
            .await
            .unwrap();
        self.store
            .create_user(
                account.id,
                &NewUser {
                    email: email.into(),
                    password_hash: hash,
                    role: Role::Owner,
                },
                self.now(),
            )
            .await
            .unwrap();
        account.id
    }

    /// Stores a monitor directly.
    pub async fn monitor(&self, account: AccountId, name: &str, check: Check) -> MonitorId {
        let monitor = Monitor {
            id: MonitorId(0),
            name: name.into(),
            check,
            interval: Interval::from_secs(60).unwrap(),
            timeout: Duration::from_secs(10),
            failure_threshold: NonZeroU32::MIN,
            paused: false,
        };
        self.store
            .create_monitor(account, &monitor, None, self.now())
            .await
            .unwrap()
            .monitor
            .id
    }

    pub async fn http_monitor(&self, account: AccountId, name: &str, url: &str) -> MonitorId {
        let check = Check::Http(HttpCheck::get(Url::parse(url).unwrap()));
        self.monitor(account, name, check).await
    }

    /// Stores a webhook channel directly.
    pub async fn channel(&self, account: AccountId, name: &str, enabled: bool) -> ChannelId {
        let config = serde_json::json!({"kind": "webhook", "url": "https://hook.example/"});
        let input = ChannelInput {
            name: name.into(),
            kind: "webhook".into(),
            config: ChannelConfig::new(config),
            enabled,
        };
        let created = self.store.create_channel(account, &input, self.now()).await;
        created.unwrap().id
    }

    /// The channels that alert for a monitor.
    pub async fn alerts(&self, account: AccountId, monitor: MonitorId) -> Vec<ChannelId> {
        let channels = self.store.monitor_channels(account, monitor).await;
        channels.unwrap().into_iter().map(|c| c.id).collect()
    }

    /// Records `count` results a minute apart, ending now.
    pub async fn results(&self, monitor: MonitorId, count: i64, up: bool) {
        let now = self.now().as_unix_millis();
        let results: Vec<CheckResult> = (0..count)
            .map(|i| CheckResult {
                monitor,
                location: LocationId(1),
                started_at: Timestamp::from_unix_millis(now - (count - i) * 60_000),
                elapsed: Duration::from_millis(100 + i as u64),
                outcome: if up {
                    Outcome::Up { status: Some(200) }
                } else {
                    Outcome::Down {
                        failure: Failure::Status { code: 503 },
                    }
                },
                tls_days_remaining: None,
            })
            .collect();
        self.store.append_results(&results).await.unwrap();
    }

    /// Opens an incident and leaves the monitor down.
    pub async fn incident(&self, monitor: MonitorId) -> IncidentRecord {
        let at = Timestamp::from_unix_millis(self.now().as_unix_millis() - 600_000);
        let state = MonitorState {
            status: Status::Down,
            consecutive_failures: 3,
            since: Some(at),
            outage_since: Some(at),
            last_failure_at: Some(at),
        };
        self.store
            .open_incident(
                &Incident {
                    monitor,
                    started_at: at,
                    resolved_at: None,
                    cause: Failure::Status { code: 503 },
                },
                &state,
                None,
            )
            .await
            .unwrap()
            .0
    }

    /// A status page listing `monitors`, made in storage.
    pub async fn page(
        &self,
        account: AccountId,
        slug: &str,
        published: bool,
        hostname: Option<&str>,
        monitors: &[(MonitorId, Option<&str>)],
    ) {
        let page = self
            .store
            .create_status_page(
                account,
                &StatusPageInput {
                    slug: slug.into(),
                    title: format!("{slug} status"),
                    description: "All our services".into(),
                    published,
                    custom_hostname: hostname.map(str::to_owned),
                    bar_window: Some(uptimefish_storage::BarWindow::Days90),
                    look: Default::default(),
                    subscriptions_enabled: Some(false),
                    use_theme: None,
                },
                self.now(),
            )
            .await
            .unwrap();
        let entries: Vec<StatusPageMonitor> = monitors
            .iter()
            .map(|(monitor, name)| StatusPageMonitor {
                monitor: *monitor,
                display_name: name.map(str::to_owned),
            })
            .collect();
        self.store
            .set_status_page_monitors(account, page.id, &entries)
            .await
            .unwrap();
    }
}

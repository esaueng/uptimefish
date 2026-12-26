//! Deployment settings for the API.

use std::time::Duration;

use axum::http::HeaderName;
use uptimefish_core::Limits;
use uptimefish_notify::Network;
use url::Url;

/// How this deployment runs. Build one with [`ApiConfig::new`] and change
/// the public fields as needed.
#[derive(Debug, Clone)]
pub struct ApiConfig {
    /// Where users reach the service, such as `https://uptime.example.com`.
    /// Ping URLs are built from it, its scheme decides the session cookie's
    /// name and `Secure` flag, and its origin is accepted by the CSRF check.
    pub base_url: Url,
    /// What each account may use. A self-hosted install uses
    /// [`Limits::UNLIMITED`].
    pub limits: Limits,
    /// Which destinations notification channels may use. It must match the
    /// network the [`Dispatcher`](uptimefish_notify::Dispatcher) was built
    /// with: [`Network::Public`] on hosted nodes, [`Network::Any`] when self-hosting.
    pub network: Network,
    /// Whether anyone may create a new account with `POST /api/v1/signup`.
    /// Off by default; a self-hosted install creates its only account with
    /// first-run setup instead.
    pub allow_signup: bool,
    /// A session ends after this long without a request.
    pub session_idle: Duration,
    /// A session ends this long after login, however active.
    pub session_absolute: Duration,
    /// Longest time a request may take before it is answered with 503.
    pub request_timeout: Duration,
    /// Largest JSON request body, in bytes.
    pub max_body_bytes: usize,
    /// Longest time a "send test notification" request waits for delivery.
    pub test_notification_timeout: Duration,
    /// A header set by a trusted reverse proxy that holds the client's IP
    /// address, such as `x-forwarded-for`; its last entry is used. `None`
    /// uses the connection's peer address, which the server must provide
    /// with `into_make_service_with_connect_info::<SocketAddr>()`. Only set
    /// this behind a proxy that overwrites the header, or clients can choose
    /// their own rate-limit bucket.
    pub client_ip_header: Option<HeaderName>,
    /// How long a status-page subscriber's confirmation link works.
    pub subscription_confirm_ttl: Duration,
    /// Whether push agents may be used. Off, the agent endpoints and the
    /// agent management endpoints answer 404, and monitors cannot be
    /// assigned to an agent.
    pub agents_enabled: bool,
    /// How long a push agent's batch may take to be stored before the
    /// request answers 503 and the agent sends it again. Default 10 s.
    pub agent_results_timeout: Duration,
    /// How long a request to check a monitor now waits for the result before
    /// it is answered as still running. Keep it below `request_timeout`,
    /// which would answer first with an error. Default 20 s.
    pub check_now_timeout: Duration,
    /// Whether failed logins are also limited per email address, besides
    /// per client address. On by default. A public demo, whose one login
    /// is published, turns it off: anyone could otherwise lock everyone
    /// out by guessing wrong five times.
    pub limit_logins_per_account: bool,
}

impl ApiConfig {
    /// Safe defaults for `base_url`: no limits, public destinations only, no
    /// open signup, 7-day idle and 30-day absolute sessions, 48-hour
    /// subscription confirmation links, no push agents.
    pub fn new(base_url: Url) -> Self {
        Self {
            base_url,
            limits: Limits::UNLIMITED,
            network: Network::Public,
            allow_signup: false,
            session_idle: Duration::from_secs(7 * 24 * 3600),
            session_absolute: Duration::from_secs(30 * 24 * 3600),
            request_timeout: Duration::from_secs(30),
            max_body_bytes: 64 * 1024,
            test_notification_timeout: Duration::from_secs(10),
            client_ip_header: None,
            subscription_confirm_ttl: Duration::from_secs(48 * 3600),
            agents_enabled: false,
            agent_results_timeout: Duration::from_secs(10),
            check_now_timeout: Duration::from_secs(20),
            limit_logins_per_account: true,
        }
    }

    /// Whether the service is served over https, so cookies are `Secure`.
    pub fn is_https(&self) -> bool {
        self.base_url.scheme() == "https"
    }

    /// The base URL's origin, such as `https://uptime.example.com`, for
    /// comparing with an `Origin` header.
    pub(crate) fn origin(&self) -> String {
        self.base_url.origin().ascii_serialization()
    }

    /// The public URL a heartbeat job calls.
    pub(crate) fn ping_url(&self, token: &str) -> String {
        let base = self.base_url.as_str().trim_end_matches('/');
        format!("{base}/ping/{token}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waits_end_before_the_request_does() {
        let config = ApiConfig::new(Url::parse("https://uptime.example/").unwrap());
        // With time to spare for the queries around them.
        let most = config.request_timeout - Duration::from_secs(5);
        assert!(config.check_now_timeout <= most);
        assert!(config.agent_results_timeout <= most);
        assert!(config.test_notification_timeout <= most);
    }

    #[test]
    fn ping_urls_and_origin() {
        let config = ApiConfig::new(Url::parse("https://uptime.example/").unwrap());
        assert_eq!(config.ping_url("abc"), "https://uptime.example/ping/abc");
        assert_eq!(config.origin(), "https://uptime.example");
        assert!(config.is_https());

        let local = ApiConfig::new(Url::parse("http://192.168.1.5:8080/uw").unwrap());
        assert_eq!(local.ping_url("abc"), "http://192.168.1.5:8080/uw/ping/abc");
        assert_eq!(local.origin(), "http://192.168.1.5:8080");
        assert!(!local.is_https());
    }
}

//! The axum REST API and authentication.
//!
//! [`router`] serves the JSON API under `/api/v1`, plus two unauthenticated
//! routes: heartbeat pings at `/ping/{token}` and a liveness probe at
//! `/healthz`. Everything it needs is in an [`ApiState`]: the shared
//! [`Storage`](uptimefish_storage::Storage), the notification
//! [`Dispatcher`](uptimefish_notify::Dispatcher), an [`ApiConfig`], a
//! [`Clock`] and a [`MonitorEvents`] sink that tells the check engine about
//! changes without this crate depending on it.
//!
//! # Authentication
//!
//! A request is authenticated by exactly one of:
//!
//! - **A session cookie.** Logging in sets a 256-bit random token in an
//!   `HttpOnly`, `SameSite=Lax` cookie, named `__Host-uw_session` (and
//!   `Secure`) when the base URL is https, or `uw_session` for a plain-http
//!   self-hosted install. Storage keeps only the token's SHA-256. Sessions
//!   end after [`ApiConfig::session_idle`] without use, or
//!   [`ApiConfig::session_absolute`] after login, whichever comes first.
//!   Logging in replaces any session the browser already had.
//! - **An API token**, sent as `Authorization: Bearer uw_...`. Tokens are
//!   shown once, stored hashed, act as the user who made them and can be
//!   limited to reading.
//!
//! The [`auth`] module exports the extractors and session helpers the web
//! dashboard reuses, so both share one cookie and one set of rules, and
//! [`actions`] exports the operations behind the write endpoints, so the
//! dashboard's forms apply the same validation and permissions.
//!
//! # CSRF
//!
//! A state-changing request (any method but GET, HEAD, OPTIONS and TRACE)
//! under `/api/v1` that does not carry an `Authorization` header must pass
//! [`auth::check_csrf`]: it must send an `X-UptimeFish-CSRF` header (any
//! non-empty value) or htmx's `HX-Request: true`, which a cross-site form
//! cannot send and a cross-site script cannot send without a CORS preflight
//! this API never grants; and its `Origin` (or, without one, `Referer`) must
//! be the base URL's origin or match its `Host` header. Bearer-token requests
//! are exempt, because a browser never attaches that header on its own.
//!
//! # Roles and accounts
//!
//! Every user belongs to one account, and every object a request can reach
//! is scoped to the caller's account. Another account's objects answer 404,
//! exactly like missing ones. Owners and admins may change anything in the
//! account; viewers may only read, change their own password and log out.
//! Only owners and admins manage users, channels and API tokens, and only
//! owners grant or change the owner role.
//!
//! # Errors
//!
//! Every error is JSON of one shape, `{"error":{"code":"...","message":"..."}}`,
//! built by [`ApiError`]. Internal errors are logged and answered with a
//! generic message.
//!
//! See `API.md` in this crate for every endpoint.

pub mod actions;
pub mod auth;
mod config;
mod email_quota;
mod error;
mod events;
mod extract;
mod routes;
mod state;

pub use config::ApiConfig;
pub use email_quota::{EmailPauses, Pause};
pub use error::ApiError;
pub use events::{AgentResultsHandled, CheckNowFinished, MonitorEvents, NoopMonitorEvents};
pub use routes::router;
pub use state::ApiState;
pub use uptimefish_core::clock::{Clock, ManualClock, SystemClock};

/// Twingate service key files. Moved to [`uptimefish_mesh::twingate_key`];
/// this path stays.
pub use uptimefish_mesh::twingate_key;
/// What the server last saw of each VPN mesh. Moved to
/// [`uptimefish_mesh::view`], which the push agent shares; this path stays.
pub use uptimefish_mesh::view as mesh;

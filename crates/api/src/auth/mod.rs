//! Authentication, authorisation and CSRF, shared with the web dashboard.
//!
//! - [`CurrentUser`] authenticates a request by API token or session cookie.
//!   Use `Option<CurrentUser>` where signed-out visitors are welcome.
//! - [`RequireRole`] additionally checks the user's role, such as
//!   `RequireRole<Admin>` for anything that changes data.
//! - [`start_session`], [`end_session`] and [`verify_login`] log users in
//!   and out, for the dashboard's own forms; [`session_cookie_name`] names
//!   the cookie.
//! - [`CurrentAgent`] authenticates a push agent by its agent token, on the
//!   agent endpoints only.
//! - [`client_ip`] is the address login rate limits are keyed by.
//! - [`check_csrf`] is the check every cookie-authenticated, state-changing
//!   request must pass. The API applies it to all of `/api/v1`; the
//!   dashboard applies it to its own forms.

mod agent;
mod csrf;
mod current;
mod password;
pub(crate) mod rate_limit;
mod session;
pub(crate) mod token;

pub use agent::CurrentAgent;
pub(crate) use csrf::csrf_layer;
pub use csrf::{CSRF_HEADER, HTMX_HEADER, check_csrf};
pub use current::client_ip;
pub(crate) use current::role_rank;
pub use current::{
    Admin, AuthMethod, BackgroundRequest, CurrentUser, MinimumRole, Owner, RequireRole, Viewer,
};
pub(crate) use password::verify_password;
pub use password::{MAX_PASSWORD_BYTES, MIN_PASSWORD_CHARS, hash_password, validate_password};
pub use session::{
    PLAIN_SESSION_COOKIE, SECURE_SESSION_COOKIE, clear_session_cookie, end_session,
    session_cookie_name, start_session, verify_login,
};

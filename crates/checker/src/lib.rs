//! Runs checks and reports results.
//!
//! The same code runs on hosted nodes and in customer agents, so it assumes
//! no server: give it a [`Monitor`](uptimeworker_core::Monitor) and get back a
//! [`CheckResult`](uptimeworker_core::CheckResult). Results carry a status,
//! timing and failure kind only; response bodies and error text never leave
//! the checker.
//!
//! Hosted nodes use [`Network::Public`], which refuses private, loopback,
//! link-local and other special addresses at every redirect hop and after
//! DNS resolution. Agents use [`Network::Any`].

mod classify;
mod http;
mod network;
mod resolve;

pub use classify::classify as classify_request_error;
pub use http::{BuildError, Checker, Config, DEFAULT_MAX_BODY_BYTES, MAX_REDIRECTS};
pub use network::{Network, is_public};
pub use resolve::PolicyResolver;

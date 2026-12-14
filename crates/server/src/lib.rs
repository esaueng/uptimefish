//! The single Uptime Fish binary for self-hosting.
//!
//! One process serves the API, the web dashboard and status pages, and runs
//! the check engine over one database: SQLite for self-hosting, or Postgres.
//! The binary, `uptimefish`, is in `main.rs`; this library holds
//! everything it does, so integration tests can start the real server.
//!
//! # Startup
//!
//! [`server::start`]:
//!
//! 1. opens the database from the validated [`Config`], which runs any
//!    pending migrations, and makes sure the default account exists;
//! 2. logs how to create the first user if there is none;
//! 3. builds the checker, the notification dispatcher and the engine, and
//!    connects the API's change notifications to the engine
//!    ([`events::CurrentEngine`]), so edits and heartbeat pings take effect
//!    at once;
//! 4. builds the HTTP application ([`app::router`]): the API, the web UI,
//!    `/readyz`, request ids, request spans, panic recovery and asset
//!    compression;
//! 5. listens, and runs the server and engine until shutdown;
//! 6. with a `[witness]` section, starts the [`witness`] client, which
//!    holds the alert lease and reports the node's figures. The engine then
//!    runs only while this node may send alerts: the [`supervisor`] starts
//!    it on the first grant, hands it over when the lease is lost (no new
//!    checks; those in flight and their alerts finish), and starts a new
//!    one on a later grant.
//!
//! # Shutdown
//!
//! Cancelling [`server::Running::shutdown_token`] (the binary does on
//! SIGTERM or Ctrl-C) stops accepting connections and cancels the engine.
//! Requests, checks and notifications in flight get
//! [`config::SHUTDOWN_GRACE`] to finish; then the witness client releases
//! the alert lease, if it holds it, and the database is closed. If the
//! engine or the HTTP server fails on its own, the other is stopped the same
//! way and the failure is returned.
//!
//! # Health
//!
//! `GET /healthz` (from the API) answers while the process serves requests.
//! `GET /readyz` checks that storage answers and that the node does its
//! part, reports its role, the engine's counters and the alert lease, and
//! answers 503 otherwise or while shutting down. An active node does its
//! part while its engine schedules checks, a passive one while its witness
//! client runs.

pub mod app;
pub mod commands;
pub mod config;
pub mod database;
mod degraded;
pub mod demo;
pub mod events;
pub mod logging;
mod secret;
pub mod server;
pub mod supervisor;
pub mod witness;

pub use config::Config;
pub use secret::Secret;
/// The mesh watchers, moved to [`uptimefish_mesh`], which the push agent
/// shares; these paths stay.
pub use uptimefish_mesh::{tailscale, twingate};

/// This build's version.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// An error and its sources, joined with `: `, for one log or terminal line.
pub fn report(error: &dyn std::error::Error) -> String {
    let mut line = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        line.push_str(": ");
        line.push_str(&error.to_string());
        source = error.source();
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_join_sources() {
        let error = server::StartError::Database(uptimefish_storage::StorageError::NotFound);
        assert!(report(&error).starts_with("could not open the database: "));
    }
}

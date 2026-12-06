//! Log output: text or JSON lines on standard error.

use std::io::IsTerminal;

use tracing_subscriber::EnvFilter;

use crate::config::{LogConfig, LogFormat};

/// Targets that may log secrets, held to errors.
const QUIET_SECRETS: &str = "sqlx_postgres::options=error";

/// Installs the global subscriber. Does nothing if one is already set, as
/// in tests that start several servers.
pub fn init(config: &LogConfig) {
    // The level was validated with the config. The Postgres driver's option
    // parser can log URL parameter values and `.pgpass` lines, which may be
    // secrets, so only its errors are shown, whatever the level.
    let directives = format!("{},{QUIET_SECRETS}", config.level);
    let filter = EnvFilter::try_new(&directives).unwrap_or_else(|_| EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr);
    let installed = match config.format {
        LogFormat::Text => builder
            .with_ansi(std::io::stderr().is_terminal())
            .try_init(),
        LogFormat::Json => builder
            .json()
            .flatten_event(true)
            .with_current_span(true)
            .with_span_list(false)
            .try_init(),
    };
    if installed.is_err() {
        tracing::debug!("a log subscriber was already installed");
    }
}

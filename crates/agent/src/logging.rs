//! Log output: text or JSON lines on standard error.

use std::io::IsTerminal;

use tracing_subscriber::EnvFilter;

use crate::config::{LogConfig, LogFormat};

/// The crates whose events are logged. Every other crate is off: the
/// HTTP, TLS and DNS libraries log what peers send at debug and even warn
/// (an HTTP/2 `GOAWAY`'s debug data, a PING's payload, whole DNS answers),
/// and a malicious server could put the token there.
const OURS: [&str; 4] = [
    "uptimefish_agent",
    "uptimefish_checker",
    "uptimefish_core",
    "uptimefish_mesh",
];

/// Our crates at `level`, one of [`LOG_LEVELS`](crate::config::LOG_LEVELS),
/// and nothing else. `level` is a plain level, never a filter, so no
/// directive can turn another crate back on.
pub(crate) fn filter(level: &str) -> EnvFilter {
    let level = if crate::config::LOG_LEVELS.contains(&level) {
        level
    } else {
        "info"
    };
    let mut filter = EnvFilter::new("off");
    for target in OURS {
        if let Ok(directive) = format!("{target}={level}").parse() {
            filter = filter.add_directive(directive);
        }
    }
    filter
}

/// Installs the global subscriber. Does nothing if one is already set, as
/// in tests that start several agents.
pub fn init(config: &LogConfig) {
    let builder = tracing_subscriber::fmt()
        .with_env_filter(filter(&config.level))
        .with_writer(std::io::stderr);
    let installed = match config.format {
        LogFormat::Text => builder
            .with_ansi(std::io::stderr().is_terminal())
            .try_init(),
        LogFormat::Json => builder.json().flatten_event(true).try_init(),
    };
    if installed.is_err() {
        tracing::debug!("a log subscriber was already installed");
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Clone, Default)]
    struct Captured(Arc<Mutex<Vec<u8>>>);

    impl Write for Captured {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    fn logged(level: &str) -> String {
        let captured = Captured::default();
        let writer = captured.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(filter(level))
            .with_writer(move || writer.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            tracing::debug!(target: "h2::codec::framed_read", "received GoAway uwa_secret");
            tracing::warn!(target: "h2::proto::ping_pong", "unsolicited ping uwa_secret");
            tracing::error!(target: "hyper::proto", "uwa_secret");
            tracing::debug!(target: "hickory_net::error", "uwa_secret");
            tracing::warn!(target: "uptimefish_agent", "our own warning shows");
            tracing::debug!(target: "uptimefish_agent::client", "our own debug shows");
            tracing::info!(target: "uptimefish_mesh::tailscale", "the mesh watcher shows");
        });
        String::from_utf8(captured.0.lock().unwrap().clone()).unwrap()
    }

    /// Only our own crates log, at any level: the libraries that handle
    /// what peers send never do, so nothing a server sends reaches the log.
    #[test]
    fn only_our_crates_log() {
        for level in ["error", "warn", "info", "debug", "trace"] {
            let text = logged(level);
            assert!(!text.contains("uwa_secret"), "{level}: {text}");
        }
        assert!(logged("warn").contains("our own warning shows"));
        assert!(logged("info").contains("the mesh watcher shows"));
        assert!(!logged("warn").contains("the mesh watcher shows"));
        assert!(!logged("info").contains("our own debug shows"));
        assert!(logged("debug").contains("our own debug shows"));
        assert_eq!(logged("off"), "");
        // Not a level: treated as info, never as a filter.
        let text = logged("debug,h2=trace");
        assert!(!text.contains("uwa_secret"), "{text}");
        assert!(text.contains("our own warning shows"));
    }
}

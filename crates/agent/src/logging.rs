//! Log output: text or JSON lines on standard error.

use std::io::IsTerminal;

use tracing_subscriber::EnvFilter;

use crate::config::{LogConfig, LogFormat};

/// The crates that carry the server's bytes, held at `warn` whatever
/// `log_level` says. At `debug` they log frames as they arrive, an HTTP/2
/// `GOAWAY`'s debug data among them, and the server could put the token
/// there.
const QUIET: [&str; 6] = [
    "h2",
    "hyper",
    "hyper_util",
    "reqwest",
    "rustls",
    "tokio_rustls",
];

/// `level`, as validated with the config, with the [`QUIET`] crates held
/// at `warn`. A later directive for the same target replaces an earlier
/// one, so these win even over one that names them.
pub(crate) fn filter(level: &str) -> EnvFilter {
    let mut filter = EnvFilter::try_new(level).unwrap_or_else(|_| EnvFilter::new("info"));
    for target in QUIET {
        if let Ok(directive) = format!("{target}=warn").parse() {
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
            tracing::trace!(target: "hyper::proto", "uwa_secret");
            tracing::debug!(target: "reqwest::connect", "uwa_secret");
            tracing::warn!(target: "h2", "a warning shows");
            tracing::debug!(target: "uptimefish_agent", "our own debug shows");
        });
        String::from_utf8(captured.0.lock().unwrap().clone()).unwrap()
    }

    /// The HTTP crates' frame logs never show, even at `debug` or when
    /// named, so the server cannot echo the token into the agent's logs.
    #[test]
    fn the_http_crates_stay_quiet_at_any_level() {
        for level in ["debug", "trace", "debug,h2=trace,hyper=trace"] {
            let text = logged(level);
            assert!(!text.contains("uwa_secret"), "{level}: {text}");
            assert!(text.contains("a warning shows"), "{level}: {text}");
            assert!(text.contains("our own debug shows"), "{level}: {text}");
        }
    }
}

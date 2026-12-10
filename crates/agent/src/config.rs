//! Configuration: defaults, then a TOML file, then environment variables.
//!
//! [`Config::load`] reads the file given by `--config` or
//! `UPTIMEFISH_AGENT_CONFIG`, if any, applies `UPTIMEFISH_AGENT_<KEY>`
//! variables on top, and validates the result. The file has no sections:
//! `UPTIMEFISH_AGENT_SERVER_URL` sets `server_url`. Unknown keys, in the
//! file or the environment, are errors, so a typo fails at startup rather
//! than being ignored. An empty variable counts as unset.
//!
//! The token is never part of the configuration: `token_file` names the
//! file that holds it, and [`read_token`] reads it. Neither the token nor
//! the file's contents ever appear in an error or a log line.

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

use serde::Deserialize;
use serde::de::{self, Deserializer};
use thiserror::Error;
use uptimefish_checker::{Cidr, CidrError, Network, is_guarded_range};
use uptimefish_core::agent::AGENT_TOKEN_PREFIX;
use uptimefish_mesh::twingate::is_interface_name;
use url::Url;

/// The levels `log_level` takes.
pub const LOG_LEVELS: [&str; 6] = ["off", "error", "warn", "info", "debug", "trace"];

/// Every environment variable the agent reads starts with this.
pub const ENV_PREFIX: &str = "UPTIMEFISH_AGENT_";
/// The config file's path, like `--config`.
pub const CONFIG_VAR: &str = "UPTIMEFISH_AGENT_CONFIG";
/// Most ranges in `allow_cidrs`, as on the server.
pub use uptimefish_core::agent::MAX_ALLOW_CIDRS;
/// `token_file` when neither the config file nor the environment sets it:
/// the file `token` in the directory the image mounts.
pub const DEFAULT_TOKEN_FILE: &str = "/run/secrets/uptimefish-agent/token";
/// Sets `token_file`.
pub const TOKEN_FILE_VAR: &str = "UPTIMEFISH_AGENT_TOKEN_FILE";
/// The most `max_concurrent` may be.
pub const MAX_CONCURRENT: usize = 1024;
/// Longest token file, or token on standard input, read. A token is far
/// shorter.
pub const MAX_TOKEN_BYTES: u64 = 4096;

/// Shortest and longest pull and push intervals, in seconds. The server
/// counts an agent offline after two minutes without a call, so neither
/// may be longer than a minute.
const INTERVAL_SECS: std::ops::RangeInclusive<u64> = 5..=60;

/// The validated configuration.
#[derive(Debug, Clone)]
pub struct Config {
    /// The Uptime Fish server, ending in `/`. `https`, unless
    /// `allow_insecure_http` is set.
    pub server_url: Url,
    /// Holds the agent token, `uwa_...`.
    pub token_file: PathBuf,
    /// Whether `server_url` may be plain `http`. For local testing only:
    /// the token and every result then cross the network in the clear.
    pub allow_insecure_http: bool,
    /// Where checks may connect: public addresses plus `allow_cidrs`, plus
    /// what the meshes below allow at the time. Listed, so the mesh
    /// watchers can add their ranges, whenever a mesh is set.
    pub network: Network,
    /// The private ranges checks may reach besides public addresses.
    pub allow_cidrs: Vec<Cidr>,
    /// tailscaled's local socket, when checks may reach the devices of a
    /// tailnet this machine joined as a tagged device. Never set together
    /// with `twingate_interface`.
    pub tailscale_socket: Option<PathBuf>,
    /// The Twingate client's network interface, such as `sdwan0`, when
    /// checks may reach the private ranges routed through it.
    pub twingate_interface: Option<String>,
    /// How often the monitor list is fetched. Default 60 s.
    pub pull_interval: Duration,
    /// How often results are pushed. A full batch goes sooner. Default
    /// 60 s.
    pub push_interval: Duration,
    /// Most checks running at once. Default 32.
    pub max_concurrent: usize,
    pub log: LogConfig,
    /// How failed calls to the server are retried. Not read from the file.
    pub retry: RetryPolicy,
}

/// How calls to the server are retried. The agent never gives up: it keeps
/// its results and its last monitor list, and tries again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Base delay after the first failure. Doubles for each failure after.
    pub initial_backoff: Duration,
    /// Largest base delay.
    pub max_backoff: Duration,
    /// Longest `Retry-After` honoured; a longer one waits this long.
    pub max_retry_after: Duration,
    /// How long to wait after the server refused the token, or refused
    /// a batch of one result as too large: both need a person to act.
    pub slow_retry: Duration,
    /// How long the final push at shutdown may take.
    pub shutdown_push: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        Self {
            initial_backoff: Duration::from_secs(2),
            max_backoff: Duration::from_secs(300),
            max_retry_after: Duration::from_secs(3600),
            slow_retry: Duration::from_secs(300),
            shutdown_push: Duration::from_secs(10),
        }
    }
}

/// Log output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogConfig {
    /// One of [`LOG_LEVELS`], lower case. A plain level, never a filter: it
    /// applies to Uptime Fish's own crates only.
    pub level: String,
    pub format: LogFormat,
}

/// How log lines are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    Text,
    Json,
}

/// Why the configuration could not be loaded.
#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("could not read the config file {path}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// TOML syntax. Reports the line, not the text.
    #[error("{path}, line {line}: {message}")]
    Syntax {
        path: PathBuf,
        line: usize,
        message: String,
    },
    #[error("{origin}: {message}")]
    Shape { origin: String, message: String },
    #[error("environment variable {var}: {reason}")]
    Env { var: String, reason: String },
    #[error("{key}: {reason}")]
    Invalid { key: &'static str, reason: String },
}

fn invalid(key: &'static str, reason: impl Into<String>) -> ConfigError {
    ConfigError::Invalid {
        key,
        reason: reason.into(),
    }
}

/// The file's shape before validation. Every key is optional here, so a
/// missing one gets its default or a clear error.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Raw {
    server_url: Option<String>,
    token_file: Option<String>,
    allow_insecure_http: Option<Flag>,
    network: Option<String>,
    allow_cidrs: Option<List>,
    tailscale_socket: Option<String>,
    twingate_interface: Option<String>,
    pull_interval_secs: Option<Num<u64>>,
    push_interval_secs: Option<Num<u64>>,
    max_concurrent: Option<Num<usize>>,
    log_level: Option<String>,
    log_format: Option<String>,
}

impl Config {
    /// Loads the file at `path`, if given, and the environment.
    pub fn load(path: Option<&Path>) -> Result<Self, ConfigError> {
        let text = match path {
            Some(path) => {
                Some(
                    std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
                        path: path.to_owned(),
                        source,
                    })?,
                )
            }
            None => None,
        };
        Self::from_sources(path.zip(text.as_deref()), std::env::vars_os())
    }

    /// Builds a config from a file's text and environment variables.
    /// [`Config::load`] passes the real ones; tests pass their own.
    pub fn from_sources(
        file: Option<(&Path, &str)>,
        vars: impl IntoIterator<Item = (OsString, OsString)>,
    ) -> Result<Self, ConfigError> {
        let mut table = match file {
            Some((path, text)) => text.parse::<toml::Table>().map_err(|error| {
                let line = error
                    .span()
                    .map_or(1, |span| text[..span.start].matches('\n').count() + 1);
                ConfigError::Syntax {
                    path: path.to_owned(),
                    line,
                    message: error.message().trim().to_owned(),
                }
            })?,
            None => toml::Table::new(),
        };
        let file_name = file.map_or_else(|| "config".to_owned(), |(p, _)| p.display().to_string());
        let overrides = overrides(vars)?;
        for (_, key, value) in &overrides {
            table.insert(key.clone(), toml::Value::String(value.clone()));
        }
        let raw: Raw =
            serde_path_to_error::deserialize(toml::Value::Table(table)).map_err(|error| {
                let path = error.path().to_string();
                let message = error.into_inner().message().trim().to_owned();
                let from_env = overrides.iter().find(|(_, key, _)| {
                    path == *key || (path == "." && message.contains(&format!("`{key}`")))
                });
                let origin = match from_env {
                    Some((var, _, _)) => format!("environment variable {var}"),
                    None if path.is_empty() || path == "." => file_name,
                    None => format!("{file_name}: {path}"),
                };
                ConfigError::Shape { origin, message }
            })?;
        Self::validate(raw)
    }

    fn validate(raw: Raw) -> Result<Self, ConfigError> {
        let allow_insecure_http = raw.allow_insecure_http.is_some_and(|flag| flag.0);
        let server_url = parse_server_url(raw.server_url.as_deref(), allow_insecure_http)?;
        let token_file = match raw.token_file.as_deref().map(str::trim) {
            Some(path) if !path.is_empty() => PathBuf::from(path),
            _ => {
                return Err(invalid(
                    "token_file",
                    "is required: the file holding the agent token (uwa_...)",
                ));
            }
        };
        match raw.network.as_deref().map(str::trim) {
            None | Some("public") => {}
            Some("any") => {
                return Err(invalid(
                    "network",
                    "the agent always allows public addresses only; list the private ranges it \
                     may reach in allow_cidrs",
                ));
            }
            Some(_) => return Err(invalid("network", "expected public")),
        }
        let allow_cidrs = parse_allow_cidrs(raw.allow_cidrs.map(|list| list.0))?;
        let tailscale_socket = parse_tailscale_socket(raw.tailscale_socket.as_deref())?;
        let twingate_interface = parse_twingate_interface(raw.twingate_interface.as_deref())?;
        if tailscale_socket.is_some() && twingate_interface.is_some() {
            // Tailscale's policy routes win over the main routing table,
            // which is all the Twingate watcher reads, and Twingate's
            // 100.96.0.0/12 lies inside Tailscale's 100.64.0.0/10: a range
            // allowed for Twingate could reach a tailnet device through a
            // node Tailscale's own watcher allows nothing of.
            return Err(invalid(
                "tailscale_socket",
                "cannot be set together with twingate_interface: run one agent per mesh",
            ));
        }
        // The mesh watchers add their ranges at run time, which needs a
        // listed network even with no ranges of its own, as on the server.
        let network =
            if allow_cidrs.is_empty() && tailscale_socket.is_none() && twingate_interface.is_none()
            {
                Network::Public
            } else {
                Network::listed(allow_cidrs.clone())
            };
        let interval = |key: &'static str, value: Option<Num<u64>>| match value {
            None => Ok(Duration::from_secs(60)),
            Some(Num(secs)) if INTERVAL_SECS.contains(&secs) => Ok(Duration::from_secs(secs)),
            Some(_) => Err(invalid(
                key,
                format!(
                    "must be {} to {} seconds",
                    INTERVAL_SECS.start(),
                    INTERVAL_SECS.end()
                ),
            )),
        };
        let pull_interval = interval("pull_interval_secs", raw.pull_interval_secs)?;
        let push_interval = interval("push_interval_secs", raw.push_interval_secs)?;
        let max_concurrent = match raw.max_concurrent {
            None => 32,
            Some(Num(n)) if (1..=MAX_CONCURRENT).contains(&n) => n,
            Some(_) => {
                return Err(invalid(
                    "max_concurrent",
                    format!("must be 1 to {MAX_CONCURRENT}"),
                ));
            }
        };
        // A plain level, not a filter: it applies to Uptime Fish's own
        // crates only (see `logging::filter`).
        let level = match raw.log_level.as_deref().map(str::trim) {
            None => "info".to_owned(),
            Some(level) => {
                let level = level.to_ascii_lowercase();
                if !LOG_LEVELS.contains(&level.as_str()) {
                    return Err(invalid(
                        "log_level",
                        "expected off, error, warn, info, debug or trace",
                    ));
                }
                level
            }
        };
        let format = match raw.log_format.as_deref().map(str::trim) {
            None | Some("text") => LogFormat::Text,
            Some("json") => LogFormat::Json,
            Some(_) => return Err(invalid("log_format", "expected text or json")),
        };
        Ok(Self {
            server_url,
            token_file,
            allow_insecure_http,
            network,
            allow_cidrs,
            tailscale_socket,
            twingate_interface,
            pull_interval,
            push_interval,
            max_concurrent,
            log: LogConfig { level, format },
            retry: RetryPolicy::default(),
        })
    }

    /// Whether the token and results cross the network unencrypted.
    pub fn is_insecure(&self) -> bool {
        self.server_url.scheme() == "http"
    }

    /// The effective address policy, in words, one line each.
    pub fn describe_network(&self) -> Vec<String> {
        let mut lines = vec!["allowed: public internet addresses".to_owned()];
        if self.allow_cidrs.is_empty() {
            lines.push("allowed: no private ranges (allow_cidrs is empty)".to_owned());
        } else {
            let ranges: Vec<String> = self.allow_cidrs.iter().map(Cidr::to_string).collect();
            lines.push(format!("allowed: {}", ranges.join(", ")));
        }
        if let Some(socket) = &self.tailscale_socket {
            lines.push(format!(
                "allowed while this machine is on a tailnet as a tagged device: the Tailscale \
                 addresses of the peers it sees, read from {}; nothing of the tailnet while \
                 it is untagged, logged out, stopped or out of reach",
                socket.display()
            ));
        }
        if let Some(interface) = &self.twingate_interface {
            lines.push(format!(
                "allowed while Twingate is connected: the private ranges the kernel routes \
                 through {interface}, less this machine's own addresses; nothing while it has \
                 no routes or the routing table cannot be read (Linux only)"
            ));
        }
        lines.push(
            "refused: every other private, shared (100.64.0.0/10), unique-local and special \
             address"
                .to_owned(),
        );
        lines.push(
            "refused even inside a listed range: loopback, link-local and cloud metadata \
             (169.254.0.0/16, fd00:ec2::254, 168.63.129.16), mesh resolvers, multicast and \
             reserved addresses, unless the listed range lies wholly inside one"
                .to_owned(),
        );
        for range in self.allow_cidrs.iter().filter(|r| is_guarded_range(r)) {
            lines.push(format!(
                "note: {range} lies inside a guarded range and opens exactly that range"
            ));
        }
        lines.push(
            "applied to every address a check connects to: after DNS resolution and at every \
             redirect"
                .to_owned(),
        );
        lines
    }
}

impl fmt::Display for Config {
    /// The effective configuration as TOML, for `check-config`. The token
    /// is not part of it.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let quote = |s: &str| toml::Value::String(s.to_owned()).to_string();
        writeln!(f, "server_url = {}", quote(self.server_url.as_str()))?;
        writeln!(
            f,
            "token_file = {}",
            quote(&self.token_file.display().to_string())
        )?;
        writeln!(f, "allow_insecure_http = {}", self.allow_insecure_http)?;
        writeln!(f, "network = \"public\"")?;
        let ranges: Vec<String> = self
            .allow_cidrs
            .iter()
            .map(|range| quote(&range.to_string()))
            .collect();
        writeln!(f, "allow_cidrs = [{}]", ranges.join(", "))?;
        match &self.tailscale_socket {
            Some(socket) => writeln!(
                f,
                "tailscale_socket = {}",
                quote(&socket.display().to_string())
            )?,
            None => writeln!(f, "# tailscale_socket is not set: Tailscale is off")?,
        }
        match &self.twingate_interface {
            Some(interface) => writeln!(f, "twingate_interface = {}", quote(interface))?,
            None => writeln!(f, "# twingate_interface is not set: Twingate is off")?,
        }
        writeln!(f, "pull_interval_secs = {}", self.pull_interval.as_secs())?;
        writeln!(f, "push_interval_secs = {}", self.push_interval.as_secs())?;
        writeln!(f, "max_concurrent = {}", self.max_concurrent)?;
        writeln!(f, "log_level = {}", quote(&self.log.level))?;
        let format = match self.log.format {
            LogFormat::Text => "text",
            LogFormat::Json => "json",
        };
        write!(f, "log_format = \"{format}\"")
    }
}

/// The settings in `vars`: `(variable, key, value)`.
fn overrides(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
) -> Result<Vec<(String, String, String)>, ConfigError> {
    let mut found: Vec<(String, String, String)> = Vec::new();
    for (name, value) in vars {
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(key) = name.strip_prefix(ENV_PREFIX) else {
            continue;
        };
        if name == CONFIG_VAR {
            continue;
        }
        let value = value.into_string().map_err(|_| ConfigError::Env {
            var: name.to_owned(),
            reason: "the value is not valid UTF-8".into(),
        })?;
        if value.is_empty() {
            continue;
        }
        if key.is_empty() {
            return Err(ConfigError::Env {
                var: name.to_owned(),
                reason: format!("not a setting: expected {ENV_PREFIX}<KEY>"),
            });
        }
        found.push((name.to_owned(), key.to_ascii_lowercase(), value));
    }
    Ok(found)
}

fn parse_server_url(value: Option<&str>, allow_insecure_http: bool) -> Result<Url, ConfigError> {
    const KEY: &str = "server_url";
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Err(invalid(
            KEY,
            "is required: the Uptime Fish server, such as https://uptime.example.com",
        ));
    };
    let mut url = Url::parse(value)
        .map_err(|_| invalid(KEY, "not a valid URL, such as https://uptime.example.com"))?;
    match url.scheme() {
        "https" => {}
        "http" if allow_insecure_http => {}
        "http" => {
            return Err(invalid(
                KEY,
                "must be https://. Plain http sends the token in the clear; for local testing \
                 only, set allow_insecure_http = true",
            ));
        }
        _ => return Err(invalid(KEY, "must be an https:// URL")),
    }
    if url.cannot_be_a_base() || url.host().is_none() {
        return Err(invalid(KEY, "must name a host"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid(KEY, "must not contain a user name or password"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(invalid(KEY, "must not have a query string or fragment"));
    }
    // So `api/v1/...` joins under a server mounted at a path.
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    Ok(url)
}

fn parse_allow_cidrs(entries: Option<Vec<String>>) -> Result<Vec<Cidr>, ConfigError> {
    const KEY: &str = "allow_cidrs";
    let entries = entries.unwrap_or_default();
    if entries.len() > MAX_ALLOW_CIDRS {
        return Err(invalid(
            KEY,
            format!("must list at most {MAX_ALLOW_CIDRS} ranges"),
        ));
    }
    let mut ranges: Vec<Cidr> = Vec::with_capacity(entries.len());
    for entry in &entries {
        let range = entry.parse::<Cidr>().map_err(|error| {
            let reason = match error {
                // The checker's message suggests network = "any", which the
                // agent does not offer.
                CidrError::Length(max) => format!("the prefix length must be 1 to {max}"),
                other => other.to_string(),
            };
            invalid(KEY, format!("{entry:?}: {reason}"))
        })?;
        if !ranges.contains(&range) {
            ranges.push(range);
        }
    }
    Ok(ranges)
}

/// tailscaled's socket: an absolute path, or unset when empty.
fn parse_tailscale_socket(value: Option<&str>) -> Result<Option<PathBuf>, ConfigError> {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    let path = PathBuf::from(value);
    // `has_root`, not `is_absolute`, as on the server: the same on Unix,
    // and a Windows development build still takes `/var/...`.
    if !path.has_root() {
        return Err(invalid(
            "tailscale_socket",
            "must be an absolute path, such as /var/run/tailscale/tailscaled.sock",
        ));
    }
    Ok(Some(path))
}

/// Twingate's interface: a Linux interface name, or unset when empty.
fn parse_twingate_interface(value: Option<&str>) -> Result<Option<String>, ConfigError> {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(None);
    };
    if !is_interface_name(value) {
        return Err(invalid(
            "twingate_interface",
            "must be a network interface name, such as sdwan0",
        ));
    }
    Ok(Some(value.to_owned()))
}

/// The agent token, read from its file. Its `Debug` never shows it, and it
/// has no `Display`.
#[derive(Clone, PartialEq, Eq)]
pub struct Token(String);

impl Token {
    /// The token itself, for the `Authorization` header alone.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Token([redacted])")
    }
}

/// Why the token file could not be used. Never includes its contents.
#[derive(Debug, Error)]
pub enum TokenError {
    #[error("could not read the token file {path}")]
    Read {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("the token file {path} is larger than a token")]
    TooLarge { path: PathBuf },
    #[error("the token file {path} is empty")]
    Empty { path: PathBuf },
    #[error(
        "the token file {path} does not hold an agent token: it must start with {AGENT_TOKEN_PREFIX} and be one line of letters and digits. Create one under Settings, Agents"
    )]
    NotAnAgentToken { path: PathBuf },
}

/// Reads the agent token from `path`. Surrounding whitespace, such as the
/// newline an editor adds, is ignored.
pub fn read_token(path: &Path) -> Result<Token, TokenError> {
    let read = |source| TokenError::Read {
        path: path.to_owned(),
        source,
    };
    let file = std::fs::File::open(path).map_err(read)?;
    let bytes = read_bounded(file).map_err(read)?;
    parse_token(bytes).map_err(|malformed| {
        let path = path.to_owned();
        match malformed {
            Malformed::TooLarge => TokenError::TooLarge { path },
            Malformed::Empty => TokenError::Empty { path },
            Malformed::NotAnAgentToken => TokenError::NotAnAgentToken { path },
        }
    })
}

/// What is wrong with a would-be token. Never carries the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Malformed {
    TooLarge,
    Empty,
    NotAnAgentToken,
}

/// Up to one byte more than [`MAX_TOKEN_BYTES`] from `input`, so an
/// over-long one is noticed without reading all of it.
fn read_bounded(input: impl io::Read) -> io::Result<Vec<u8>> {
    use std::io::Read;

    let mut bytes = Vec::new();
    input.take(MAX_TOKEN_BYTES + 1).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// A token from what was read: one line, `uwa_` and letters and digits,
/// with surrounding whitespace ignored.
fn parse_token(bytes: Vec<u8>) -> Result<Token, Malformed> {
    if bytes.len() as u64 > MAX_TOKEN_BYTES {
        return Err(Malformed::TooLarge);
    }
    let text = String::from_utf8(bytes).map_err(|_| Malformed::NotAnAgentToken)?;
    let token = text.trim();
    if token.is_empty() {
        return Err(Malformed::Empty);
    }
    let well_formed = token
        .strip_prefix(AGENT_TOKEN_PREFIX)
        .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_alphanumeric()));
    if !well_formed {
        return Err(Malformed::NotAnAgentToken);
    }
    Ok(Token(token.to_owned()))
}

/// Where `save-token` writes: `UPTIMEFISH_AGENT_TOKEN_FILE` if set, else
/// `token_file` from the config file at `path`, if any, else
/// [`DEFAULT_TOKEN_FILE`]. Reads nothing else, so it needs no `server_url`
/// or any other setting `run` needs.
pub fn token_file_location(path: Option<&Path>) -> Result<PathBuf, ConfigError> {
    let text = match path {
        Some(path) => Some(
            std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
                path: path.to_owned(),
                source,
            })?,
        ),
        None => None,
    };
    token_file_from_sources(path.zip(text.as_deref()), std::env::var_os(TOKEN_FILE_VAR))
}

/// [`token_file_location`] from a file's text and the variable's value.
pub fn token_file_from_sources(
    file: Option<(&Path, &str)>,
    var: Option<OsString>,
) -> Result<PathBuf, ConfigError> {
    if let Some(value) = var {
        let value = value.into_string().map_err(|_| ConfigError::Env {
            var: TOKEN_FILE_VAR.to_owned(),
            reason: "the value is not valid UTF-8".into(),
        })?;
        let value = value.trim();
        if !value.is_empty() {
            return Ok(PathBuf::from(value));
        }
    }
    if let Some((path, text)) = file {
        let table = text.parse::<toml::Table>().map_err(|error| {
            let line = error
                .span()
                .map_or(1, |span| text[..span.start].matches('\n').count() + 1);
            ConfigError::Syntax {
                path: path.to_owned(),
                line,
                message: error.message().trim().to_owned(),
            }
        })?;
        match table.get("token_file") {
            None => {}
            Some(toml::Value::String(value)) if !value.trim().is_empty() => {
                return Ok(PathBuf::from(value.trim()));
            }
            Some(toml::Value::String(_)) => {}
            Some(_) => {
                return Err(ConfigError::Shape {
                    origin: format!("{}: token_file", path.display()),
                    message: "expected a path".to_owned(),
                });
            }
        }
    }
    Ok(PathBuf::from(DEFAULT_TOKEN_FILE))
}

/// Why `save-token` could not save the token. Never includes it.
#[derive(Debug, Error)]
pub enum SaveTokenError {
    #[error("could not read the token from standard input")]
    Input(#[source] io::Error),
    #[error("standard input is larger than a token")]
    TooLarge,
    #[error(
        "standard input is empty: pipe the token in, such as printf '%s\\n' 'uwa_...' | uptimefish-agent save-token"
    )]
    Empty,
    #[error(
        "standard input does not hold an agent token: it must start with {AGENT_TOKEN_PREFIX} and be one line of letters and digits. Create one under Settings, Agents"
    )]
    NotAnAgentToken,
    #[error("the token file {path} must name a file in a directory")]
    NotAFile { path: PathBuf },
    /// Without `--replace`, a token already there is kept: a second
    /// install that picked the same volume must not take over the first
    /// agent's.
    #[error(
        "a token is already saved at {path}, and it was kept. If you are installing a new agent, another agent on this machine already uses this volume: never use --replace, which would take that agent's token away; the new agent's page in Uptime Fish says what to do. If this is the same agent and the token is the one you saved before, skip this step and start its container; to rotate this agent's own token, run save-token --replace"
    )]
    Exists { path: PathBuf },
    #[error("could not write the token file {path}")]
    Write {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// Reads one token from `input` and writes it to `path`. Checks it as
/// [`read_token`] does first, so a file it writes always reads back.
///
/// With `replace`, a token already at `path` is replaced; without it, one
/// there stays and this fails with [`SaveTokenError::Exists`].
///
/// The write is atomic: the token goes to a new file in the same
/// directory, mode 0400, which is flushed to disk and then renamed over
/// `path`, or, without `replace`, linked to `path`, which fails if `path`
/// exists. An agent reading the directory sees the old token or the new
/// one, never part of one.
pub fn save_token(input: impl io::Read, path: &Path, replace: bool) -> Result<(), SaveTokenError> {
    let bytes = read_bounded(input).map_err(SaveTokenError::Input)?;
    let token = parse_token(bytes).map_err(|malformed| match malformed {
        Malformed::TooLarge => SaveTokenError::TooLarge,
        Malformed::Empty => SaveTokenError::Empty,
        Malformed::NotAnAgentToken => SaveTokenError::NotAnAgentToken,
    })?;
    let not_a_file = || SaveTokenError::NotAFile {
        path: path.to_owned(),
    };
    let name = path.file_name().ok_or_else(not_a_file)?;
    let dir = match path.parent() {
        Some(dir) if dir.as_os_str().is_empty() => Path::new("."),
        Some(dir) => dir,
        None => return Err(not_a_file()),
    };
    let write = |source| SaveTokenError::Write {
        path: path.to_owned(),
        source,
    };
    let mut temp_name = OsString::from(".");
    temp_name.push(name);
    temp_name.push(format!(".{}.tmp", temp_suffix()));
    let temp = dir.join(temp_name);
    let written = write_new(&temp, token.expose()).and_then(|()| {
        if replace {
            std::fs::rename(&temp, path)?;
        } else {
            // A link is made only if `path` does not exist, atomically.
            let linked = std::fs::hard_link(&temp, path);
            let _ = std::fs::remove_file(&temp);
            linked?;
        }
        sync_dir(dir)
    });
    match written {
        Ok(()) => Ok(()),
        Err(source) => {
            let _ = std::fs::remove_file(&temp);
            if source.kind() == io::ErrorKind::AlreadyExists {
                Err(SaveTokenError::Exists {
                    path: path.to_owned(),
                })
            } else {
                Err(write(source))
            }
        }
    }
}

/// Creates `path`, which must not exist, readable by its owner alone, and
/// writes `token` and a newline to it, flushed to disk.
fn write_new(path: &Path, token: &str) -> io::Result<()> {
    use std::io::Write;

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o400);
    }
    let mut file = options.open(path)?;
    // The umask can only take bits away, but say it outright.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o400))?;
    }
    file.write_all(token.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()
}

/// Flushes a rename in `dir` to disk.
fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// A name part no other writer is using: the process id and a random
/// number.
fn temp_suffix() -> String {
    let random = getrandom::u64().unwrap_or_default();
    format!("{}.{random:016x}", std::process::id())
}

/// A whole number, written as a number or a string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Num<T>(T);

impl<'de, T> Deserialize<'de> for Num<T>
where
    T: TryFrom<i64> + FromStr,
{
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let out_of_range = |shown: &dyn fmt::Display| {
            de::Error::custom(format_args!("{shown} is not a valid whole number here"))
        };
        match toml::Value::deserialize(deserializer)? {
            toml::Value::Integer(n) => T::try_from(n).map(Num).map_err(|_| out_of_range(&n)),
            toml::Value::String(s) => s
                .trim()
                .parse()
                .map(Num)
                .map_err(|_| out_of_range(&format_args!("{s:?}"))),
            _ => Err(de::Error::custom("expected a whole number")),
        }
    }
}

/// Strings, written as an array or as one comma-separated string.
#[derive(Debug, Clone, PartialEq, Eq)]
struct List(Vec<String>);

impl<'de> Deserialize<'de> for List {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match toml::Value::deserialize(deserializer)? {
            toml::Value::String(s) => Ok(List(
                s.split(',')
                    .map(str::trim)
                    .filter(|item| !item.is_empty())
                    .map(str::to_owned)
                    .collect(),
            )),
            toml::Value::Array(items) => items
                .into_iter()
                .map(|item| match item {
                    toml::Value::String(s) => Ok(s),
                    _ => Err(de::Error::custom("expected a list of strings")),
                })
                .collect::<Result<_, _>>()
                .map(List),
            _ => Err(de::Error::custom("expected a list of strings")),
        }
    }
}

/// `true` or `false`, written as a boolean or a string.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Flag(bool);

impl<'de> Deserialize<'de> for Flag {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match toml::Value::deserialize(deserializer)? {
            toml::Value::Boolean(b) => Ok(Flag(b)),
            toml::Value::String(s) if s.trim().eq_ignore_ascii_case("true") => Ok(Flag(true)),
            toml::Value::String(s) if s.trim().eq_ignore_ascii_case("false") => Ok(Flag(false)),
            _ => Err(de::Error::custom("expected true or false")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vars(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(k, v)| (OsString::from(k), OsString::from(v)))
            .collect()
    }

    fn file(text: &str) -> Result<Config, ConfigError> {
        Config::from_sources(Some((Path::new("agent.toml"), text)), Vec::new())
    }

    const MINIMAL: &str = "server_url = \"https://uptime.example.com\"\n\
                           token_file = \"/run/secrets/token\"\n";

    #[test]
    fn defaults() {
        let config = file(MINIMAL).unwrap();
        assert_eq!(config.server_url.as_str(), "https://uptime.example.com/");
        assert_eq!(config.token_file, PathBuf::from("/run/secrets/token"));
        assert!(!config.allow_insecure_http);
        assert_eq!(config.network, Network::Public);
        assert!(config.allow_cidrs.is_empty());
        assert_eq!(config.tailscale_socket, None);
        assert_eq!(config.twingate_interface, None);
        assert_eq!(config.pull_interval, Duration::from_secs(60));
        assert_eq!(config.push_interval, Duration::from_secs(60));
        assert_eq!(config.max_concurrent, 32);
        assert_eq!(config.log.level, "info");
        assert_eq!(config.log.format, LogFormat::Text);
        assert_eq!(config.retry, RetryPolicy::default());
    }

    #[test]
    fn every_key_from_the_file() {
        let config = file(
            "server_url = \"https://example.com/uptime\"\n\
             token_file = \"/t\"\n\
             network = \"public\"\n\
             allow_cidrs = [\"10.0.0.0/8\", \"192.168.1.0/24\", \"10.0.0.0/8\"]\n\
             pull_interval_secs = 30\n\
             push_interval_secs = \"15\"\n\
             max_concurrent = 4\n\
             log_level = \"debug\"\n\
             log_format = \"json\"\n",
        )
        .unwrap();
        assert_eq!(config.server_url.as_str(), "https://example.com/uptime/");
        assert_eq!(
            config.allow_cidrs,
            vec![
                "10.0.0.0/8".parse::<Cidr>().unwrap(),
                "192.168.1.0/24".parse().unwrap()
            ],
            "duplicates are dropped"
        );
        assert!(config.network.allows("10.1.2.3".parse().unwrap()));
        assert!(!config.network.allows("172.16.0.1".parse().unwrap()));
        assert_eq!(config.pull_interval, Duration::from_secs(30));
        assert_eq!(config.push_interval, Duration::from_secs(15));
        assert_eq!(config.max_concurrent, 4);
        assert_eq!(config.log.format, LogFormat::Json);
    }

    #[test]
    fn environment_overrides_the_file() {
        let config = Config::from_sources(
            Some((Path::new("agent.toml"), MINIMAL)),
            vars(&[
                ("UPTIMEFISH_AGENT_SERVER_URL", "https://other.example.com"),
                ("UPTIMEFISH_AGENT_ALLOW_CIDRS", "10.0.0.0/8, fd00::/8,"),
                ("UPTIMEFISH_AGENT_PULL_INTERVAL_SECS", "10"),
                ("UPTIMEFISH_AGENT_LOG_LEVEL", ""),
                ("UPTIMEFISH_AGENT_CONFIG", "/etc/agent.toml"),
                ("UPTIMEFISH_SERVER_LISTEN", "not ours"),
            ]),
        )
        .unwrap();
        assert_eq!(config.server_url.as_str(), "https://other.example.com/");
        assert_eq!(config.allow_cidrs.len(), 2);
        assert_eq!(config.pull_interval, Duration::from_secs(10));
        assert_eq!(config.log.level, "info", "an empty variable is unset");

        // The environment alone is enough.
        let config = Config::from_sources(
            None,
            vars(&[
                ("UPTIMEFISH_AGENT_SERVER_URL", "https://uptime.example.com"),
                ("UPTIMEFISH_AGENT_TOKEN_FILE", "/run/secrets/token"),
            ]),
        )
        .unwrap();
        assert_eq!(config.token_file, PathBuf::from("/run/secrets/token"));
    }

    #[test]
    fn unknown_keys_are_errors_naming_their_origin() {
        let error = file(&format!("{MINIMAL}pull_intervall_secs = 5\n")).unwrap_err();
        assert!(error.to_string().contains("pull_intervall_secs"), "{error}");
        let error = Config::from_sources(
            Some((Path::new("agent.toml"), MINIMAL)),
            vars(&[("UPTIMEFISH_AGENT_TOKEN", "uwa_abc")]),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("UPTIMEFISH_AGENT_TOKEN"),
            "{error}"
        );
        assert!(!error.to_string().contains("uwa_abc"), "{error}");
        let error = Config::from_sources(
            Some((Path::new("agent.toml"), MINIMAL)),
            vars(&[("UPTIMEFISH_AGENT_MAX_CONCURRENT", "lots")]),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("environment variable UPTIMEFISH_AGENT_MAX_CONCURRENT"),
            "{error}"
        );
        let error = file("server_url = \n").unwrap_err();
        assert!(
            matches!(error, ConfigError::Syntax { line: 1, .. }),
            "{error}"
        );
    }

    #[test]
    fn server_url_must_be_https_unless_insecure_is_allowed() {
        let error = file("server_url = \"http://uptime.lan\"\ntoken_file = \"/t\"\n").unwrap_err();
        assert!(error.to_string().contains("allow_insecure_http"), "{error}");
        let config = file(
            "server_url = \"http://uptime.lan:8080\"\ntoken_file = \"/t\"\n\
             allow_insecure_http = true\n",
        )
        .unwrap();
        assert!(config.is_insecure());
        assert!(!file(MINIMAL).unwrap().is_insecure());
        for bad in [
            "ftp://uptime.example.com",
            "https://user:pass@uptime.example.com",
            "https://uptime.example.com/?a=b",
            "https://uptime.example.com/#x",
            "uptime.example.com",
            "",
        ] {
            let error = file(&format!("server_url = \"{bad}\"\ntoken_file = \"/t\"\n"));
            assert!(error.is_err(), "{bad} was accepted");
        }
        let error = file("token_file = \"/t\"\n").unwrap_err();
        assert!(error.to_string().contains("server_url"), "{error}");
        let error = file("server_url = \"https://u.example\"\n").unwrap_err();
        assert!(error.to_string().contains("token_file"), "{error}");
    }

    #[test]
    fn network_is_public_and_ranges_parse() {
        let error = file(&format!("{MINIMAL}network = \"any\"\n")).unwrap_err();
        assert!(error.to_string().contains("allow_cidrs"), "{error}");
        assert!(file(&format!("{MINIMAL}network = \"private\"\n")).is_err());
        let error = file(&format!("{MINIMAL}allow_cidrs = [\"0.0.0.0/0\"]\n")).unwrap_err();
        assert!(!error.to_string().contains("any"), "{error}");
        assert!(file(&format!("{MINIMAL}allow_cidrs = [\"10.0.0.1/8\"]\n")).is_err());
        assert!(file(&format!("{MINIMAL}allow_cidrs = [\"nope\"]\n")).is_err());
        let many: Vec<String> = (0..=MAX_ALLOW_CIDRS)
            .map(|i| format!("\"10.{}.{}.0/24\"", i / 256, i % 256))
            .collect();
        let error = file(&format!("{MINIMAL}allow_cidrs = [{}]\n", many.join(","))).unwrap_err();
        assert!(error.to_string().contains("at most"), "{error}");
    }

    #[test]
    fn mesh_settings_parse_from_the_file_and_the_environment() {
        let config = file(&format!(
            "{MINIMAL}tailscale_socket = \" /var/run/tailscale/tailscaled.sock \"\n"
        ))
        .unwrap();
        assert_eq!(
            config.tailscale_socket,
            Some(PathBuf::from("/var/run/tailscale/tailscaled.sock"))
        );
        assert_eq!(config.twingate_interface, None);
        // Listed with no ranges of its own, so the watchers can add theirs;
        // until they do, it allows what a public network does.
        assert!(matches!(config.network, Network::Listed(_)));
        assert!(config.network.configured().is_empty());
        assert!(!config.network.allows("100.101.1.2".parse().unwrap()));
        assert!(config.network.allows("1.1.1.1".parse().unwrap()));
        assert!(
            config
                .network
                .set_extra_for("tailscale", vec!["100.101.1.2/32".parse().unwrap()])
        );
        assert!(config.network.allows("100.101.1.2".parse().unwrap()));

        let config = Config::from_sources(
            Some((Path::new("agent.toml"), MINIMAL)),
            vars(&[(
                "UPTIMEFISH_AGENT_TAILSCALE_SOCKET",
                "/var/run/tailscale/tailscaled.sock",
            )]),
        )
        .unwrap();
        assert!(config.tailscale_socket.is_some());
        assert_eq!(config.twingate_interface, None);
        assert!(matches!(config.network, Network::Listed(_)));
        let config = Config::from_sources(
            Some((Path::new("agent.toml"), MINIMAL)),
            vars(&[("UPTIMEFISH_AGENT_TWINGATE_INTERFACE", "sdwan0")]),
        )
        .unwrap();
        assert_eq!(config.twingate_interface.as_deref(), Some("sdwan0"));
        assert_eq!(config.tailscale_socket, None);
        assert!(matches!(config.network, Network::Listed(_)));
        let config = file(&format!("{MINIMAL}twingate_interface = \"sdwan0\"\n")).unwrap();
        assert_eq!(config.twingate_interface.as_deref(), Some("sdwan0"));

        // Empty means off in the file. An empty variable counts as unset,
        // so the file's value applies, as below.
        let config = file(&format!(
            "{MINIMAL}tailscale_socket = \"\"\ntwingate_interface = \" \"\n"
        ))
        .unwrap();
        assert_eq!(config.tailscale_socket, None);
        assert_eq!(config.twingate_interface, None);
        assert_eq!(config.network, Network::Public);
        let config = Config::from_sources(
            Some((Path::new("agent.toml"), MINIMAL)),
            vars(&[("UPTIMEFISH_AGENT_TWINGATE_INTERFACE", "")]),
        )
        .unwrap();
        assert_eq!(config.twingate_interface, None);
    }

    #[test]
    fn mesh_settings_are_validated() {
        for (key, value) in [
            ("tailscale_socket", "\"tailscaled.sock\""),
            ("tailscale_socket", "\"run/tailscale/tailscaled.sock\""),
            ("tailscale_socket", "true"),
            ("twingate_interface", "\"sd wan0\""),
            ("twingate_interface", "\"../sdwan0\""),
            ("twingate_interface", "\"a-name-too-long-for-linux\""),
            ("twingate_interface", "\"..\""),
            ("twingate_interface", "0"),
        ] {
            let error = file(&format!("{MINIMAL}{key} = {value}\n")).unwrap_err();
            assert!(error.to_string().contains(key), "{key} = {value}: {error}");
        }
        let error = file(&format!("{MINIMAL}twingate_interfaces = \"sdwan0\"\n")).unwrap_err();
        assert!(error.to_string().contains("twingate_interfaces"), "{error}");
        let error = Config::from_sources(
            Some((Path::new("agent.toml"), MINIMAL)),
            vars(&[(
                "UPTIMEFISH_AGENT_TAILSCALE",
                "/var/run/tailscale/tailscaled.sock",
            )]),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("UPTIMEFISH_AGENT_TAILSCALE"),
            "{error}"
        );
    }

    #[test]
    fn one_mesh_at_most() {
        let both = format!(
            "{MINIMAL}tailscale_socket = \"/var/run/tailscale/tailscaled.sock\"\n\
             twingate_interface = \"sdwan0\"\n"
        );
        for error in [
            file(&both).unwrap_err(),
            Config::from_sources(
                Some((Path::new("agent.toml"), MINIMAL)),
                vars(&[
                    (
                        "UPTIMEFISH_AGENT_TAILSCALE_SOCKET",
                        "/var/run/tailscale/tailscaled.sock",
                    ),
                    ("UPTIMEFISH_AGENT_TWINGATE_INTERFACE", "sdwan0"),
                ]),
            )
            .unwrap_err(),
            // Split between the file and the environment.
            Config::from_sources(
                Some((
                    Path::new("agent.toml"),
                    &format!(
                        "{MINIMAL}tailscale_socket = \"/var/run/tailscale/tailscaled.sock\"\n"
                    ),
                )),
                vars(&[("UPTIMEFISH_AGENT_TWINGATE_INTERFACE", "sdwan0")]),
            )
            .unwrap_err(),
            // An empty variable is unset: the file's socket still applies.
            Config::from_sources(
                Some((
                    Path::new("agent.toml"),
                    &format!(
                        "{MINIMAL}tailscale_socket = \"/var/run/tailscale/tailscaled.sock\"\n"
                    ),
                )),
                vars(&[
                    ("UPTIMEFISH_AGENT_TAILSCALE_SOCKET", ""),
                    ("UPTIMEFISH_AGENT_TWINGATE_INTERFACE", "sdwan0"),
                ]),
            )
            .unwrap_err(),
        ] {
            let shown = error.to_string();
            assert!(shown.contains("tailscale_socket"), "{shown}");
            assert!(shown.contains("twingate_interface"), "{shown}");
            assert!(shown.contains("one agent per mesh"), "{shown}");
        }
        // An empty one is off, so the other may be set.
        let config = file(&format!(
            "{MINIMAL}tailscale_socket = \"/var/run/tailscale/tailscaled.sock\"\n\
             twingate_interface = \"\"\n"
        ))
        .unwrap();
        assert!(config.tailscale_socket.is_some());
        assert_eq!(config.twingate_interface, None);
    }

    #[test]
    fn mesh_settings_are_shown() {
        let off = file(MINIMAL).unwrap();
        let shown = off.to_string();
        assert!(shown.contains("# tailscale_socket is not set"), "{shown}");
        assert!(shown.contains("# twingate_interface is not set"), "{shown}");
        let lines = off.describe_network().join("\n");
        assert!(!lines.contains("Tailscale"), "{lines}");
        assert!(!lines.contains("Twingate"), "{lines}");

        let on = file(&format!(
            "{MINIMAL}tailscale_socket = \"/var/run/tailscale/tailscaled.sock\"\n"
        ))
        .unwrap();
        let shown = on.to_string();
        assert!(
            shown.contains("tailscale_socket = \"/var/run/tailscale/tailscaled.sock\"\n"),
            "{shown}"
        );
        assert!(shown.contains("# twingate_interface is not set"), "{shown}");
        let reparsed = file(&shown).unwrap();
        assert_eq!(reparsed.tailscale_socket, on.tailscale_socket);
        let lines = on.describe_network().join("\n");
        assert!(
            lines.contains("Tailscale addresses of the peers it sees, read from /var/run/tailscale/tailscaled.sock"),
            "{lines}"
        );

        let on = file(&format!("{MINIMAL}twingate_interface = \"sdwan0\"\n")).unwrap();
        let shown = on.to_string();
        assert!(
            shown.contains("twingate_interface = \"sdwan0\"\n"),
            "{shown}"
        );
        assert!(shown.contains("# tailscale_socket is not set"), "{shown}");
        assert_eq!(
            file(&shown).unwrap().twingate_interface,
            on.twingate_interface
        );
        let lines = on.describe_network().join("\n");
        assert!(lines.contains("routes through sdwan0"), "{lines}");
    }

    #[test]
    fn tuning_is_bounded() {
        for (key, value) in [
            ("pull_interval_secs", "4"),
            ("pull_interval_secs", "61"),
            ("push_interval_secs", "0"),
            ("push_interval_secs", "3600"),
            ("max_concurrent", "0"),
            ("max_concurrent", "1025"),
            ("log_format", "\"xml\""),
            ("log_level", "\"info,[\""),
            ("log_level", "\"debug,h2=trace\""),
            ("log_level", "\"h2[poll]=trace\""),
            ("allow_insecure_http", "\"maybe\""),
        ] {
            assert!(
                file(&format!("{MINIMAL}{key} = {value}\n")).is_err(),
                "{key} = {value} was accepted"
            );
        }
    }

    #[test]
    fn the_policy_is_described() {
        let config = file(&format!(
            "{MINIMAL}allow_cidrs = [\"10.0.0.0/8\", \"127.0.0.1\"]\n"
        ))
        .unwrap();
        let lines = config.describe_network().join("\n");
        assert!(lines.contains("10.0.0.0/8, 127.0.0.1/32"), "{lines}");
        assert!(lines.contains("note: 127.0.0.1/32"), "{lines}");
        assert!(!lines.contains("note: 10.0.0.0/8"), "{lines}");
        let shown = config.to_string();
        assert!(shown.contains("allow_cidrs = [\"10.0.0.0/8\", \"127.0.0.1/32\"]"));
        let reparsed = file(&shown).unwrap();
        assert_eq!(reparsed.allow_cidrs, config.allow_cidrs);
    }

    #[test]
    fn tokens_are_read_and_never_shown() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        std::fs::write(&path, format!("uwa_{}\n", "ab12".repeat(16))).unwrap();
        let token = read_token(&path).unwrap();
        assert_eq!(token.expose(), format!("uwa_{}", "ab12".repeat(16)));
        assert_eq!(format!("{token:?}"), "Token([redacted])");

        for bad in ["uw_secretvalue", "secretvalue", "uwa_", "uwa_has space"] {
            std::fs::write(&path, bad).unwrap();
            let error = read_token(&path).unwrap_err();
            assert!(!error.to_string().contains("secretvalue"), "{error}");
            assert!(!error.to_string().contains("has space"), "{error}");
        }
        std::fs::write(&path, "\n").unwrap();
        assert!(matches!(read_token(&path), Err(TokenError::Empty { .. })));
        std::fs::write(&path, "uwa_".to_owned() + &"a".repeat(5000)).unwrap();
        assert!(matches!(
            read_token(&path),
            Err(TokenError::TooLarge { .. })
        ));
        assert!(matches!(
            read_token(&dir.path().join("missing")),
            Err(TokenError::Read { .. })
        ));
    }

    fn token(fill: &str) -> String {
        format!("uwa_{}", fill.repeat(16))
    }

    /// The directory's entries, so a test can see no temporary file is
    /// left behind.
    fn entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Two installs that chose the same volume: the second must not take
    /// over the first agent's token unless asked to replace it.
    #[test]
    fn a_saved_token_stays_unless_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        let first = token("cd34");
        let second = token("ef56");
        save_token(format!("{first}\n").as_bytes(), &path, false).unwrap();
        let error = save_token(format!("{second}\n").as_bytes(), &path, false).unwrap_err();
        assert!(matches!(error, SaveTokenError::Exists { .. }), "{error}");
        let shown = error.to_string();
        assert!(shown.contains("--replace"), "{shown}");
        // A new agent that collided is told to pick a new name, not to
        // replace the token another agent uses.
        assert!(shown.contains("never use --replace"), "{shown}");
        assert!(
            shown.contains("page in Uptime Fish says what to do"),
            "{shown}"
        );
        assert!(
            !shown.contains(&second) && !shown.contains(&first),
            "{shown}"
        );
        assert_eq!(read_token(&path).unwrap().expose(), first);
        assert_eq!(entries(dir.path()), ["token"]);
        save_token(format!("{second}\n").as_bytes(), &path, true).unwrap();
        assert_eq!(read_token(&path).unwrap().expose(), second);
        assert_eq!(entries(dir.path()), ["token"]);
    }

    #[test]
    fn a_saved_token_reads_back_and_replaces_the_old_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        let first = token("ab12");
        save_token(format!("{first}\n").as_bytes(), &path, false).unwrap();
        assert_eq!(read_token(&path).unwrap().expose(), first);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{first}\n")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o400, "{mode:o}");
        }

        // Over a read-only file it already wrote, with surrounding space.
        let second = token("cd34");
        save_token(format!("  {second}\r\n").as_bytes(), &path, true).unwrap();
        assert_eq!(read_token(&path).unwrap().expose(), second);
        assert_eq!(entries(dir.path()), ["token"]);
    }

    #[test]
    fn a_bad_token_is_refused_without_touching_the_file_or_showing_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        let kept = token("ab12");
        save_token(kept.as_bytes(), &path, true).unwrap();
        for (input, expected) in [
            ("uw_secretvalue".to_owned(), "does not hold an agent token"),
            ("secretvalue\n".to_owned(), "does not hold an agent token"),
            ("uwa_has space".to_owned(), "does not hold an agent token"),
            (
                "uwa_secretvalue\nuwa_other".to_owned(),
                "does not hold an agent token",
            ),
            ("uwa_".to_owned(), "does not hold an agent token"),
            ("".to_owned(), "is empty"),
            (" \n".to_owned(), "is empty"),
            (
                format!("uwa_{}", "secretvalue".repeat(400)),
                "larger than a token",
            ),
        ] {
            let error = save_token(input.as_bytes(), &path, true).unwrap_err();
            let shown = format!("{error} {error:?}");
            assert!(shown.contains(expected), "{shown}");
            assert!(!shown.contains("secretvalue"), "{shown}");
            assert!(!shown.contains("has space"), "{shown}");
        }
        let error = save_token(&[0xff, 0xfe][..], &path, true).unwrap_err();
        assert!(matches!(error, SaveTokenError::NotAnAgentToken));
        assert_eq!(read_token(&path).unwrap().expose(), kept);
        assert_eq!(entries(dir.path()), ["token"]);
    }

    #[test]
    fn a_failed_write_leaves_nothing_behind_and_does_not_show_the_token() {
        let dir = tempfile::tempdir().unwrap();
        let secret = token("ab12");
        // A directory where the file should go: the rename fails.
        let path = dir.path().join("token");
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("inside"), "x").unwrap();
        let error = save_token(secret.as_bytes(), &path, true).unwrap_err();
        assert!(matches!(error, SaveTokenError::Write { .. }), "{error:?}");
        let shown = format!("{error} {error:?}");
        assert!(!shown.contains(&secret), "{shown}");
        assert_eq!(entries(dir.path()), ["token"]);

        // A missing directory.
        let missing = dir.path().join("nowhere").join("token");
        let error = save_token(secret.as_bytes(), &missing, true).unwrap_err();
        assert!(matches!(error, SaveTokenError::Write { .. }), "{error:?}");
        assert!(error.to_string().contains("nowhere"), "{error}");

        let error = save_token(secret.as_bytes(), Path::new("/"), true).unwrap_err();
        assert!(
            matches!(error, SaveTokenError::NotAFile { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn the_token_file_comes_from_the_environment_the_file_or_the_default() {
        let file = |text| Some((Path::new("agent.toml"), text));
        let var = |value: &str| Some(OsString::from(value));
        assert_eq!(
            token_file_from_sources(None, None).unwrap(),
            PathBuf::from(DEFAULT_TOKEN_FILE)
        );
        assert_eq!(
            token_file_from_sources(None, var("")).unwrap(),
            PathBuf::from(DEFAULT_TOKEN_FILE),
            "an empty variable is unset"
        );
        // Needs nothing else the agent's run needs, and ignores it.
        let text = "token_file = \"/etc/agent/token\"\nlog_level = \"nonsense\"\n";
        assert_eq!(
            token_file_from_sources(file(text), None).unwrap(),
            PathBuf::from("/etc/agent/token")
        );
        assert_eq!(
            token_file_from_sources(file(text), var("/run/t/token")).unwrap(),
            PathBuf::from("/run/t/token"),
            "the environment wins, as for run"
        );
        assert_eq!(
            token_file_from_sources(file("server_url = \"https://u.example\"\n"), None).unwrap(),
            PathBuf::from(DEFAULT_TOKEN_FILE)
        );
        assert!(token_file_from_sources(file("token_file = 3\n"), None).is_err());
        assert!(matches!(
            token_file_from_sources(file("token_file = \n"), None),
            Err(ConfigError::Syntax { line: 1, .. })
        ));
        // The image's default matches `run`'s, set by the image.
        assert!(DEFAULT_TOKEN_FILE.ends_with("/token"));
    }
}

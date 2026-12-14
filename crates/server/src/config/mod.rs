//! Configuration: defaults, then a TOML file, then environment variables.
//!
//! [`Config::load`] reads the file given by `--config` or
//! `UPTIMEFISH_CONFIG`, if any, applies `UPTIMEFISH_<SECTION>_<KEY>`
//! variables on top (see [`env`]), and validates the result. Unknown keys, in
//! the file or the environment, are errors, so a typo fails at startup
//! rather than being ignored. With no file and no variables, the defaults
//! run a working local instance.
//!
//! Secrets, the database URL, the SMTP password and the witness and peer
//! tokens, are held as [`Secret`]s and [`DatabaseUrl`]s, whose `Debug` and
//! `Display` never show them, and errors never repeat a value that could be
//! one.

mod database;
pub mod env;
mod raw;

use std::ffi::OsString;
use std::fmt;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::http::HeaderName;
use thiserror::Error;
use tracing_subscriber::EnvFilter;
use uptimefish_api::ApiConfig;
use uptimefish_checker::Cidr;
use uptimefish_core::{AGENT_LOCATION_MIN, Limits, LocationId};
use uptimefish_engine::{EngineConfig, Retention};
use uptimefish_notify::{Network, SmtpConfig, SmtpCredentials, SmtpTls};
use uptimefish_storage::SenderId;
use url::Url;

pub use database::{DATA_DIR, DatabaseUrl, LOCAL_DATABASE, SERVICE_DATABASE};

use raw::{Num, Raw};

use crate::secret::Secret;
pub use crate::witness::Node;

/// The default `[checks] location_id`, which every node used before it
/// could be set.
pub const SELF_HOSTED_LOCATION: LocationId = LocationId(1);
/// How long shutdown waits for checks, notifications and requests in flight.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
/// The most `checks.max_concurrent` may be. Far above what one node can
/// run, and well inside what the engine's semaphore accepts.
pub const MAX_CONCURRENT_CHECKS: usize = 100_000;
/// Most ranges in `[checks] allow_cidrs`.
pub const MAX_ALLOW_CIDRS: usize = 256;
/// Longest one notification delivery attempt may take.
pub const NOTIFICATION_TIMEOUT: Duration = Duration::from_secs(30);
/// The shortest `witness.peer_token`, as for the witness's own tokens.
pub const MIN_PEER_TOKEN: usize = 32;

/// The validated configuration.
#[derive(Debug, Clone)]
pub struct Config {
    pub server: ServerConfig,
    pub database: DatabaseUrl,
    /// Read-only startup source on a paired, non-migrating Node B.
    pub standby_url: Option<DatabaseUrl>,
    /// `[database] migrate`: whether opening the database runs pending
    /// migrations. Default true. When false, the server only checks that
    /// the database's applied migrations are exactly this build's, with
    /// reads alone, and refuses to start otherwise: for a node that shares
    /// another node's Postgres or reads a standby. Postgres only.
    /// `uptimefish migrate` migrates either way.
    pub migrate: bool,
    pub checks: ChecksConfig,
    pub spool: SpoolConfig,
    pub retention: Retention,
    /// `None` when no `[smtp]` section is given: email channels then fail.
    pub smtp: Option<SmtpConfig>,
    pub auth: AuthConfig,
    pub log: LogConfig,
    /// `None` when no `[witness]` section is given: the node then runs no
    /// witness client, as a self-hosted node never needs one.
    pub witness: Option<WitnessConfig>,
    pub agents: AgentsConfig,
}

/// Node B's local result journal limits during degraded monitoring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpoolConfig {
    /// Combined result bytes across pending sessions. Zero disables result history.
    pub max_result_bytes: u64,
    /// Minimum available filesystem bytes, in addition to the 10% floor.
    pub min_free_bytes: u64,
}

impl Default for SpoolConfig {
    fn default() -> Self {
        let limits = uptimefish_spool::Limits::default();
        Self {
            max_result_bytes: limits.max_result_bytes,
            min_free_bytes: limits.min_free_bytes,
        }
    }
}

impl SpoolConfig {
    pub(crate) fn limits(self) -> uptimefish_spool::Limits {
        uptimefish_spool::Limits {
            max_result_bytes: self.max_result_bytes,
            min_free_bytes: self.min_free_bytes,
            ..Default::default()
        }
    }
}

/// `[agents]`: push agents, which run checks inside other networks and
/// report back. See [`uptimefish_core::agent`].
#[derive(Debug, Clone, Copy, Default)]
pub struct AgentsConfig {
    /// Whether accounts may create agents and run monitors from them.
    /// Default false: the agent endpoints then answer 404 and the dashboard
    /// hides agents.
    pub enabled: bool,
}

/// `[witness]`: the alert-lease witness this node polls. See
/// [`crate::witness`].
#[derive(Debug, Clone)]
pub struct WitnessConfig {
    /// The witness's base URL; https only. Requests go to `v1/lease` and
    /// `v1/lease/release` under it.
    pub url: Url,
    /// This node's bearer token. The witness tells the nodes apart by it.
    /// Usually read from a file named by `UPTIMEFISH_WITNESS_TOKEN_FILE`.
    pub token: Secret,
    /// `node`: which node this is, `a` or `b`, as the witness names them.
    /// Required with a peer; on its own it changes nothing.
    pub node: Option<Node>,
    /// The other node, asked under rule 5 and for the hand-back. `None`
    /// without the `peer_*` keys: rule 5 then takes the other node as not
    /// answering, as with a single node.
    pub peer: Option<PeerConfig>,
}

/// The `peer_*` keys of `[witness]`: how the two nodes ask each other
/// whether they are sending. See [`crate::witness::peer`].
#[derive(Debug, Clone)]
pub struct PeerConfig {
    /// This node, `a` or `b`. Node A breaks ties and never hands back.
    pub node: Node,
    /// `peer_listen`: where this node answers the other one, an address on
    /// a private link such as WireGuard, never a public one.
    pub listen: SocketAddr,
    /// `peer_url`: the other node's peer listener, such as
    /// `http://10.77.0.1:8081`. Plain HTTP is allowed, as the link is
    /// private.
    pub url: Url,
    /// `peer_token`: the bearer token both nodes share for the peer
    /// endpoint, at least 32 printable characters. Usually read from a
    /// file named by `UPTIMEFISH_WITNESS_PEER_TOKEN_FILE`.
    pub token: Secret,
}

/// `[server]`.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Address to listen on. Default `0.0.0.0:8080`.
    pub listen: SocketAddr,
    /// Where users reach the service. Default `http://localhost:8080`.
    pub base_url: Url,
    /// A header a trusted reverse proxy sets to the client's address, such
    /// as `x-forwarded-for`. `None` uses the connection's address.
    pub trusted_proxy_header: Option<HeaderName>,
}

/// `[checks]`.
#[derive(Debug, Clone)]
pub struct ChecksConfig {
    /// Where checks and notifications may connect. Default [`Network::Any`];
    /// `public` with `allow_cidrs` gives [`Network::Listed`].
    pub network: Network,
    /// Most checks running at once. Default 256.
    pub max_concurrent: usize,
    /// DNS server for DNS checks. `None` uses the system's.
    pub dns_upstream: Option<SocketAddr>,
    /// This node's name, for logs. Default `local`.
    pub location_name: String,
    /// The location id stored with this node's results. Default
    /// [`SELF_HOSTED_LOCATION`]. Must be below [`AGENT_LOCATION_MIN`], where
    /// push agents' ids start. Nodes that share a database each need their
    /// own.
    pub location_id: LocationId,
    /// tailscaled's socket, to read its status from. While the node is
    /// connected as a tagged device, checks may reach its peers. `None`
    /// leaves Tailscale alone.
    pub tailscale_socket: Option<PathBuf>,
    /// The Twingate client's network interface, such as `sdwan0`. Checks
    /// may reach the private ranges routed through it. `None` leaves
    /// Twingate alone.
    pub twingate_interface: Option<String>,
    /// Where an owner's uploaded Twingate service key is written, for the
    /// Twingate client to read. `None` offers no upload.
    pub twingate_key_path: Option<PathBuf>,
}

/// `[auth]`.
#[derive(Debug, Clone, Copy)]
pub struct AuthConfig {
    /// Whether anyone may create an account. Default false.
    pub allow_signup: bool,
    /// Sessions end after this long unused. Default 168 hours.
    pub session_idle: Duration,
    /// Sessions end this long after login. Default 30 days.
    pub session_absolute: Duration,
    /// Status-page subscription confirmation links work this long.
    /// Default 48 hours.
    pub subscription_link: Duration,
}

/// `[log]`.
#[derive(Debug, Clone)]
pub struct LogConfig {
    /// A `tracing` filter, such as `info` or `info,uptimefish_engine=debug`.
    pub level: String,
    pub format: LogFormat,
}

/// How log lines are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    /// Human-readable lines.
    Text,
    /// One JSON object per line.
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
    /// TOML syntax. Reports the line, not the text, which may be a secret.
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
    #[error("environment variable {var}: could not read {path}")]
    SecretFile {
        var: String,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{key}: {reason}")]
    Invalid { key: &'static str, reason: String },
}

/// What the configuration is loaded for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Purpose {
    /// Serving, or checking the config: every section is read and
    /// validated.
    Serve,
    /// A command that only uses the database, such as `migrate` or
    /// `create-user`. `[witness]` and its `UPTIMEFISH_WITNESS_*` variables
    /// are skipped, so an admin without the service's witness token, often
    /// a systemd credential only the service can read, can still run it.
    Admin,
}

/// The private ranges a public network also allows.
fn parse_allow_cidrs(entries: Option<Vec<String>>) -> Result<Vec<Cidr>, ConfigError> {
    let entries = entries.unwrap_or_default();
    if entries.len() > MAX_ALLOW_CIDRS {
        return Err(invalid(
            "checks.allow_cidrs",
            format!("must list at most {MAX_ALLOW_CIDRS} ranges"),
        ));
    }
    entries
        .iter()
        .map(|entry| {
            entry
                .parse::<Cidr>()
                .map_err(|error| invalid("checks.allow_cidrs", format!("{entry:?}: {error}")))
        })
        .collect()
}

fn invalid(key: &'static str, reason: impl Into<String>) -> ConfigError {
    ConfigError::Invalid {
        key,
        reason: reason.into(),
    }
}

impl Config {
    /// Loads the file at `path`, if given, and the environment, for
    /// serving.
    pub fn load(path: Option<&Path>) -> Result<Self, ConfigError> {
        Self::load_for(Purpose::Serve, path)
    }

    /// Loads the file at `path`, if given, and the environment, for
    /// `purpose`.
    pub fn load_for(purpose: Purpose, path: Option<&Path>) -> Result<Self, ConfigError> {
        let file = match path {
            Some(path) => {
                let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
                    path: path.to_owned(),
                    source,
                })?;
                Some((path.to_owned(), text))
            }
            None => None,
        };
        Self::from_sources_for(
            purpose,
            file.as_ref().map(|(p, t)| (p.as_path(), t.as_str())),
            std::env::vars_os(),
            |p| std::fs::read_to_string(p),
            DatabaseUrl::default_for_host,
        )
    }

    /// Builds a config from a file's text, environment variables, a way to
    /// read `_FILE` secrets and the default database. [`Config::load`] passes
    /// the real ones; tests pass their own.
    pub fn from_sources(
        file: Option<(&Path, &str)>,
        vars: impl IntoIterator<Item = (OsString, OsString)>,
        read_file: impl Fn(&Path) -> io::Result<String>,
        default_database: impl FnOnce() -> DatabaseUrl,
    ) -> Result<Self, ConfigError> {
        Self::from_sources_for(Purpose::Serve, file, vars, read_file, default_database)
    }

    /// [`Config::from_sources`] for `purpose`.
    pub fn from_sources_for(
        purpose: Purpose,
        file: Option<(&Path, &str)>,
        vars: impl IntoIterator<Item = (OsString, OsString)>,
        read_file: impl Fn(&Path) -> io::Result<String>,
        default_database: impl FnOnce() -> DatabaseUrl,
    ) -> Result<Self, ConfigError> {
        let skip_witness = purpose == Purpose::Admin;
        // Before reading any `_FILE` variable, so an unreadable token file
        // does not matter either.
        let vars = vars.into_iter().filter(|(name, _)| {
            !(skip_witness && (env::is_witness_var(name) || env::is_standby_var(name)))
        });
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
        if skip_witness {
            table.remove("witness");
            if let Some(db) = table
                .get_mut("database")
                .and_then(toml::Value::as_table_mut)
            {
                db.remove("standby_url");
            }
        }
        let file_name = file.map_or_else(|| "config".to_owned(), |(p, _)| p.display().to_string());

        let overrides = env::overrides(vars, read_file)?;
        for o in &overrides {
            let section = table
                .entry(o.section.clone())
                .or_insert_with(|| toml::Value::Table(toml::Table::new()));
            let toml::Value::Table(section) = section else {
                return Err(ConfigError::Shape {
                    origin: file_name,
                    message: format!("{} must be a [{}] table", o.section, o.section),
                });
            };
            section.insert(
                o.key.clone(),
                toml::Value::String(o.value.expose().to_owned()),
            );
        }

        let raw: Raw =
            serde_path_to_error::deserialize(toml::Value::Table(table)).map_err(|error| {
                let path = error.path().to_string();
                let message = error.into_inner().message().trim().to_owned();
                // A bad value's path is its key; an unknown key's is its table.
                let from_env = overrides.iter().find(|o| {
                    path == format!("{}.{}", o.section, o.key)
                        || (path == o.section && message.contains(&format!("`{}`", o.key)))
                });
                let origin = match from_env {
                    Some(o) => format!("environment variable {}", o.var),
                    None if path.is_empty() || path == "." => file_name,
                    None => format!("{file_name}: {path}"),
                };
                ConfigError::Shape { origin, message }
            })?;
        Self::validate(raw, default_database)
    }

    fn validate(
        raw: Raw,
        default_database: impl FnOnce() -> DatabaseUrl,
    ) -> Result<Self, ConfigError> {
        let server = ServerConfig {
            listen: match raw.server.listen {
                Some(listen) => listen.trim().parse().map_err(|_| {
                    invalid(
                        "server.listen",
                        "expected an address and port, such as 0.0.0.0:8080 or [::]:8080",
                    )
                })?,
                None => SocketAddr::from(([0, 0, 0, 0], 8080)),
            },
            base_url: parse_base_url(raw.server.base_url.as_deref())?,
            trusted_proxy_header: raw
                .server
                .trusted_proxy_header
                .map(|name| {
                    HeaderName::try_from(name.trim().to_ascii_lowercase()).map_err(|_| {
                        invalid("server.trusted_proxy_header", "not a valid header name")
                    })
                })
                .transpose()?,
        };

        let database = match raw.database.url {
            Some(url) => DatabaseUrl::parse(url.expose())
                .map_err(|reason| invalid("database.url", reason))?,
            None => default_database(),
        };
        let migrate = raw.database.migrate.is_none_or(|f| f.0);
        if !migrate && !matches!(database, DatabaseUrl::Postgres(_)) {
            return Err(invalid(
                "database.migrate",
                "false needs a postgres:// database.url; a SQLite file belongs to this server alone, which migrates it",
            ));
        }

        let checks = ChecksConfig {
            network: {
                let listed = raw.checks.allow_cidrs.is_some();
                let ranges = parse_allow_cidrs(raw.checks.allow_cidrs.map(|list| list.0))?;
                // Tailscale's peers and Twingate's routes are added at run
                // time, which needs a listed network even with no ranges
                // of its own.
                let tailscale = raw.checks.tailscale_socket.is_some()
                    || raw.checks.twingate_interface.is_some();
                match raw.checks.network.as_deref().map(str::trim) {
                    None | Some("any") if listed => {
                        return Err(invalid(
                            "checks.allow_cidrs",
                            "needs network = \"public\"; \"any\" already allows every address",
                        ));
                    }
                    None | Some("any") => Network::Any,
                    Some("public") if ranges.is_empty() && !tailscale => Network::Public,
                    Some("public") => Network::listed(ranges),
                    Some(_) => return Err(invalid("checks.network", "expected public or any")),
                }
            },
            max_concurrent: {
                let max = at_least_one("checks.max_concurrent", raw.checks.max_concurrent, 256)?;
                if max > MAX_CONCURRENT_CHECKS {
                    return Err(invalid(
                        "checks.max_concurrent",
                        format!("must be at most {MAX_CONCURRENT_CHECKS}"),
                    ));
                }
                max
            },
            dns_upstream: raw
                .checks
                .dns_upstream
                .as_deref()
                .map(parse_dns_upstream)
                .transpose()?,
            tailscale_socket: raw
                .checks
                .tailscale_socket
                .map(|path| {
                    let path = PathBuf::from(path.trim());
                    // `has_root`, not `is_absolute`: the same on Unix, and
                    // a Windows development build still takes `/var/...`.
                    if path.has_root() {
                        Ok(path)
                    } else {
                        Err(invalid(
                            "checks.tailscale_socket",
                            "must be an absolute path, such as /var/run/tailscale/tailscaled.sock",
                        ))
                    }
                })
                .transpose()?,
            twingate_interface: raw
                .checks
                .twingate_interface
                .map(|name| {
                    let name = name.trim().to_owned();
                    if uptimefish_mesh::twingate::is_interface_name(&name) {
                        Ok(name)
                    } else {
                        Err(invalid(
                            "checks.twingate_interface",
                            "must be a network interface name, such as sdwan0",
                        ))
                    }
                })
                .transpose()?,
            twingate_key_path: raw
                .checks
                .twingate_key_path
                .map(|path| {
                    let path = PathBuf::from(path.trim());
                    if path.has_root() && path.file_name().is_some() {
                        Ok(path)
                    } else {
                        Err(invalid(
                            "checks.twingate_key_path",
                            "must be an absolute path to a file, such as /var/lib/uptimefish-twingate/service_key.json",
                        ))
                    }
                })
                .transpose()?,
            location_name: {
                let name = raw.checks.location_name.unwrap_or_else(|| "local".into());
                let name = name.trim().to_owned();
                if name.is_empty() || name.chars().count() > 64 {
                    return Err(invalid(
                        "checks.location_name",
                        "must be 1 to 64 characters",
                    ));
                }
                name
            },
            location_id: {
                let id = raw
                    .checks
                    .location_id
                    .map_or(SELF_HOSTED_LOCATION.0, |n| n.0);
                if id == 0 || id >= AGENT_LOCATION_MIN {
                    return Err(invalid(
                        "checks.location_id",
                        format!(
                            "must be from 1 to {}; higher ids belong to push agents",
                            AGENT_LOCATION_MIN - 1
                        ),
                    ));
                }
                LocationId(id)
            },
        };

        if checks.twingate_key_path.is_some() && checks.twingate_interface.is_none() {
            return Err(invalid(
                "checks.twingate_key_path",
                "needs checks.twingate_interface, which follows the key's connection",
            ));
        }

        const DAY: u64 = 86_400;
        let days = |key, value: Option<Num<u32>>, default| -> Result<Duration, ConfigError> {
            let days = at_least_one(key, value, default)?;
            Ok(Duration::from_secs(u64::from(days) * DAY))
        };
        let retention = Retention {
            results: days("retention.results_days", raw.retention.results_days, 90)?,
            rollups: days("retention.rollups_days", raw.retention.rollups_days, 400)?,
            deliveries: days(
                "retention.deliveries_days",
                raw.retention.deliveries_days,
                400,
            )?,
            unconfirmed_subscribers: days(
                "retention.unconfirmed_subscribers_days",
                raw.retention.unconfirmed_subscribers_days,
                7,
            )?,
        };

        let smtp = raw.smtp.map(validate_smtp).transpose()?;
        let witness = raw.witness.map(validate_witness).transpose()?;
        let standby_url = raw
            .database
            .standby_url
            .map(|url| {
                let key = "database.standby_url";
                let standby =
                    DatabaseUrl::parse(url.expose()).map_err(|reason| invalid(key, reason))?;
                validate_standby(&database, &standby, migrate, witness.as_ref())
                    .map_err(|reason| invalid(key, reason))?;
                Ok(standby)
            })
            .transpose()?;

        let auth = AuthConfig {
            allow_signup: raw.auth.allow_signup.is_some_and(|f| f.0),
            session_idle: Duration::from_secs(
                u64::from(at_least_one(
                    "auth.session_idle_hours",
                    raw.auth.session_idle_hours,
                    168,
                )?) * 3600,
            ),
            session_absolute: days(
                "auth.session_absolute_days",
                raw.auth.session_absolute_days,
                30,
            )?,
            subscription_link: Duration::from_secs(
                u64::from(at_least_one(
                    "auth.subscription_link_hours",
                    raw.auth.subscription_link_hours,
                    48,
                )?) * 3600,
            ),
        };

        let log = LogConfig {
            level: {
                let level = raw.log.level.unwrap_or_else(|| "info".into());
                EnvFilter::try_new(&level)
                    .map_err(|error| invalid("log.level", error.to_string()))?;
                level
            },
            format: match raw.log.format.as_deref().map(str::trim) {
                None | Some("text") => LogFormat::Text,
                Some("json") => LogFormat::Json,
                Some(_) => return Err(invalid("log.format", "expected text or json")),
            },
        };

        let defaults = SpoolConfig::default();
        let spool = SpoolConfig {
            max_result_bytes: raw
                .spool
                .max_result_bytes
                .map_or(defaults.max_result_bytes, |n| n.0),
            min_free_bytes: raw
                .spool
                .min_free_bytes
                .map_or(defaults.min_free_bytes, |n| n.0),
        };
        let agents = AgentsConfig {
            enabled: raw.agents.enabled.is_some_and(|f| f.0),
        };

        Ok(Self {
            server,
            database,
            standby_url,
            migrate,
            checks,
            spool,
            retention,
            smtp,
            auth,
            log,
            witness,
            agents,
        })
    }

    /// Settings for the API.
    pub fn api_config(&self) -> ApiConfig {
        let mut config = ApiConfig::new(self.server.base_url.clone());
        config.limits = Limits::UNLIMITED;
        config.network = self.checks.network.clone();
        config.allow_signup = self.auth.allow_signup;
        config.session_idle = self.auth.session_idle;
        config.session_absolute = self.auth.session_absolute;
        config.client_ip_header = self.server.trusted_proxy_header.clone();
        config.subscription_confirm_ttl = self.auth.subscription_link;
        config.agents_enabled = self.agents.enabled;
        config
    }

    /// Settings for the engine. Each call has a new
    /// [`sender`](EngineConfig::sender), named for the witness's `node`
    /// (`a:` or `b:`) when there is one, so call it once per process and
    /// give each engine a clone.
    pub fn engine_config(&self) -> EngineConfig {
        let mut config = EngineConfig::new(self.checks.location_id);
        if let Some(node) = self.witness.as_ref().and_then(|w| w.node) {
            config.sender = SenderId::random(node.as_str());
        }
        config.max_concurrent_checks = self.checks.max_concurrent;
        config.retention = self.retention;
        config.notification_timeout = NOTIFICATION_TIMEOUT;
        config.public_base_url = Some(self.server.base_url.clone());
        config.limits = std::sync::Arc::new(Limits::UNLIMITED);
        config.shutdown_grace = SHUTDOWN_GRACE;
        config.agents_enabled = self.agents.enabled;
        config
    }

    /// Settings for the checker.
    pub fn checker_config(&self) -> uptimefish_checker::Config {
        let mut config =
            uptimefish_checker::Config::new(self.checks.location_id, self.checks.network.clone());
        config.dns_upstream = self.checks.dns_upstream;
        config
    }

    /// The effective configuration as TOML, with secrets replaced, for
    /// `check-config`.
    pub fn to_redacted_toml(&self) -> String {
        Redacted(self).to_string()
    }
}

fn at_least_one<T>(key: &'static str, value: Option<Num<T>>, default: T) -> Result<T, ConfigError>
where
    T: PartialOrd + From<u8>,
{
    let value = value.map_or(default, |n| n.0);
    if value < T::from(1) {
        return Err(invalid(key, "must be at least 1"));
    }
    Ok(value)
}

fn parse_base_url(value: Option<&str>) -> Result<Url, ConfigError> {
    const KEY: &str = "server.base_url";
    let url = Url::parse(value.map_or("http://localhost:8080", str::trim))
        .map_err(|_| invalid(KEY, "not a valid URL, such as https://uptime.example.com"))?;
    if !matches!(url.scheme(), "http" | "https") || url.cannot_be_a_base() {
        return Err(invalid(KEY, "must be an http:// or https:// URL"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid(KEY, "must not contain a user name or password"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(invalid(KEY, "must not have a query string or fragment"));
    }
    Ok(url)
}

fn parse_dns_upstream(value: &str) -> Result<SocketAddr, ConfigError> {
    const KEY: &str = "checks.dns_upstream";
    let value = value.trim();
    let addr = value
        .parse::<SocketAddr>()
        .or_else(|_| value.parse::<IpAddr>().map(|ip| SocketAddr::new(ip, 53)))
        .map_err(|_| {
            invalid(
                KEY,
                "expected an IP address, optionally with a port, such as 1.1.1.1 or 1.1.1.1:53",
            )
        })?;
    if addr.port() == 0 {
        return Err(invalid(KEY, "the port must not be 0"));
    }
    if let SocketAddr::V6(v6) = addr
        && v6.scope_id() != 0
    {
        return Err(invalid(KEY, "IPv6 zone indexes are not supported"));
    }
    Ok(addr)
}

fn validate_smtp(raw: raw::RawSmtp) -> Result<SmtpConfig, ConfigError> {
    let host = raw
        .host
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty())
        .ok_or_else(|| invalid("smtp.host", "required when [smtp] is set"))?;
    let from = raw
        .from
        .map(|f| f.trim().to_owned())
        .filter(|f| !f.is_empty())
        .ok_or_else(|| invalid("smtp.from", "required when [smtp] is set"))?;
    let tls = match raw.security.as_deref().map(str::trim) {
        None | Some("starttls") => SmtpTls::StartTls,
        Some("tls") => SmtpTls::Implicit,
        Some("none") => SmtpTls::None,
        Some(_) => return Err(invalid("smtp.security", "expected starttls, tls or none")),
    };
    let port = match raw.port {
        Some(Num(0)) => return Err(invalid("smtp.port", "must not be 0")),
        Some(Num(port)) => port,
        None => match tls {
            SmtpTls::StartTls => 587,
            SmtpTls::Implicit => 465,
            SmtpTls::None => 25,
        },
    };
    let credentials = match (raw.username, raw.password) {
        (Some(username), Some(password)) => Some(SmtpCredentials {
            username,
            password: password.expose().to_owned(),
        }),
        (None, None) => None,
        _ => {
            return Err(invalid(
                "smtp.username",
                "set both username and password, or neither",
            ));
        }
    };
    Ok(SmtpConfig {
        host,
        port,
        tls,
        credentials,
        from,
    })
}

/// Validate both parsed settings and Config values built by Rust callers.
pub(crate) fn validate_standby(
    primary: &DatabaseUrl,
    standby: &DatabaseUrl,
    migrate: bool,
    witness: Option<&WitnessConfig>,
) -> Result<(), &'static str> {
    if migrate
        || !matches!(primary, DatabaseUrl::Postgres(_))
        || !matches!(standby, DatabaseUrl::Postgres(_))
        || !witness.is_some_and(|w| {
            w.node == Some(Node::B) && w.peer.as_ref().is_some_and(|peer| peer.node == Node::B)
        })
    {
        return Err("requires Postgres, migrate = false and a witness peer on node b");
    }
    if standby == primary {
        return Err("must differ from database.url");
    }
    Ok(())
}

fn validate_witness(raw: raw::RawWitness) -> Result<WitnessConfig, ConfigError> {
    const URL_KEY: &str = "witness.url";
    const TOKEN_KEY: &str = "witness.token";
    let url = raw
        .url
        .as_deref()
        .map(str::trim)
        .filter(|u| !u.is_empty())
        .ok_or_else(|| invalid(URL_KEY, "required when [witness] is set"))?;
    let url = Url::parse(url).map_err(|_| {
        invalid(
            URL_KEY,
            "not a valid URL, such as https://witness.example.workers.dev",
        )
    })?;
    if url.scheme() != "https" || url.cannot_be_a_base() || url.host().is_none() {
        return Err(invalid(URL_KEY, "must be an https:// URL"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid(URL_KEY, "must not contain a user name or password"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(invalid(URL_KEY, "must not have a query string or fragment"));
    }
    let token = raw.token.ok_or_else(|| {
        invalid(
            TOKEN_KEY,
            "required when [witness] is set; set UPTIMEFISH_WITNESS_TOKEN_FILE to a file holding it",
        )
    })?;
    if token.expose().is_empty() {
        return Err(invalid(TOKEN_KEY, "must not be empty"));
    }
    // It goes in an `Authorization: Bearer` header, which the witness
    // matches as one run of non-space characters.
    if !token.expose().bytes().all(|b| b.is_ascii_graphic()) {
        return Err(invalid(TOKEN_KEY, "must be printable ASCII without spaces"));
    }
    let node = raw.node.as_deref().map(parse_node).transpose()?;
    let peer = validate_peer(node, raw.peer_listen, raw.peer_url, raw.peer_token, &token)?;
    Ok(WitnessConfig {
        url,
        token,
        node,
        peer,
    })
}

fn parse_node(value: &str) -> Result<Node, ConfigError> {
    match value.trim().to_ascii_lowercase().as_str() {
        "a" => Ok(Node::A),
        "b" => Ok(Node::B),
        _ => Err(invalid("witness.node", "expected a or b")),
    }
}

/// The `peer_*` keys: all of them, or none.
fn validate_peer(
    node: Option<Node>,
    listen: Option<String>,
    url: Option<String>,
    token: Option<Secret>,
    witness_token: &Secret,
) -> Result<Option<PeerConfig>, ConfigError> {
    const LISTEN_KEY: &str = "witness.peer_listen";
    const URL_KEY: &str = "witness.peer_url";
    const TOKEN_KEY: &str = "witness.peer_token";
    let (listen, url, token) = match (listen, url, token) {
        (None, None, None) => return Ok(None),
        (Some(listen), Some(url), Some(token)) => (listen, url, token),
        (listen, url, _) => {
            let missing = if listen.is_none() {
                LISTEN_KEY
            } else if url.is_none() {
                URL_KEY
            } else {
                TOKEN_KEY
            };
            return Err(invalid(
                missing,
                "set witness.peer_listen, witness.peer_url and witness.peer_token together, \
                 or none of them; read the token from UPTIMEFISH_WITNESS_PEER_TOKEN_FILE",
            ));
        }
    };
    let node = node.ok_or_else(|| {
        invalid(
            "witness.node",
            "required with a peer: a or b, as the witness names this node",
        )
    })?;
    let listen = listen.trim().parse::<SocketAddr>().map_err(|_| {
        invalid(
            LISTEN_KEY,
            "expected an address and port on the private link, such as 10.77.0.2:8081",
        )
    })?;
    let url = Url::parse(url.trim())
        .map_err(|_| invalid(URL_KEY, "not a valid URL, such as http://10.77.0.1:8081"))?;
    if !matches!(url.scheme(), "http" | "https") || url.cannot_be_a_base() || url.host().is_none() {
        return Err(invalid(URL_KEY, "must be an http:// or https:// URL"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(invalid(URL_KEY, "must not contain a user name or password"));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(invalid(URL_KEY, "must not have a query string or fragment"));
    }
    let value = token.expose();
    if value.len() < MIN_PEER_TOKEN || !value.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(invalid(
            TOKEN_KEY,
            format!("must be at least {MIN_PEER_TOKEN} printable ASCII characters without spaces"),
        ));
    }
    if value == witness_token.expose() {
        return Err(invalid(
            TOKEN_KEY,
            "must differ from witness.token, which only the witness should see",
        ));
    }
    Ok(Some(PeerConfig {
        node,
        listen,
        url,
        token,
    }))
}

/// Formats a [`Config`] as TOML with secrets replaced.
struct Redacted<'a>(&'a Config);

impl fmt::Display for Redacted<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let c = self.0;
        let quote = |s: &str| toml::Value::String(s.to_owned()).to_string();
        let days = |d: Duration| d.as_secs() / 86_400;

        writeln!(f, "[server]")?;
        writeln!(f, "listen = {}", quote(&c.server.listen.to_string()))?;
        writeln!(f, "base_url = {}", quote(c.server.base_url.as_str()))?;
        if let Some(header) = &c.server.trusted_proxy_header {
            writeln!(f, "trusted_proxy_header = {}", quote(header.as_str()))?;
        }
        writeln!(f, "\n[database]")?;
        writeln!(f, "url = {}", quote(&c.database.to_string()))?;
        writeln!(f, "migrate = {}", c.migrate)?;
        if let Some(url) = &c.standby_url {
            writeln!(f, "standby_url = {}", quote(&url.to_string()))?;
        }
        writeln!(f, "\n[spool]")?;
        // TOML integers are signed. Larger environment overrides need
        // the same string form accepted by the input parser.
        for (key, bytes) in [
            ("max_result_bytes", c.spool.max_result_bytes),
            ("min_free_bytes", c.spool.min_free_bytes),
        ] {
            if let Ok(n) = i64::try_from(bytes) {
                writeln!(f, "{key} = {n}")?;
            } else {
                writeln!(f, "{key} = {}", quote(&bytes.to_string()))?;
            }
        }
        writeln!(f, "\n[checks]")?;
        let network = match c.checks.network {
            Network::Any => "any",
            Network::Public | Network::Listed(_) => "public",
        };
        writeln!(f, "network = {}", quote(network))?;
        let ranges = c.checks.network.configured();
        if !ranges.is_empty() {
            let ranges: Vec<_> = ranges.iter().map(|r| quote(&r.to_string())).collect();
            writeln!(f, "allow_cidrs = [{}]", ranges.join(", "))?;
        }
        writeln!(f, "max_concurrent = {}", c.checks.max_concurrent)?;
        if let Some(dns) = c.checks.dns_upstream {
            writeln!(f, "dns_upstream = {}", quote(&dns.to_string()))?;
        }
        writeln!(f, "location_name = {}", quote(&c.checks.location_name))?;
        writeln!(f, "location_id = {}", c.checks.location_id.0)?;
        if let Some(socket) = &c.checks.tailscale_socket {
            writeln!(
                f,
                "tailscale_socket = {}",
                quote(&socket.display().to_string())
            )?;
        }
        if let Some(interface) = &c.checks.twingate_interface {
            writeln!(f, "twingate_interface = {}", quote(interface))?;
        }
        if let Some(path) = &c.checks.twingate_key_path {
            writeln!(
                f,
                "twingate_key_path = {}",
                quote(&path.display().to_string())
            )?;
        }
        writeln!(f, "\n[retention]")?;
        writeln!(f, "results_days = {}", days(c.retention.results))?;
        writeln!(f, "rollups_days = {}", days(c.retention.rollups))?;
        writeln!(f, "deliveries_days = {}", days(c.retention.deliveries))?;
        writeln!(
            f,
            "unconfirmed_subscribers_days = {}",
            days(c.retention.unconfirmed_subscribers)
        )?;
        if let Some(smtp) = &c.smtp {
            writeln!(f, "\n[smtp]")?;
            writeln!(f, "host = {}", quote(&smtp.host))?;
            writeln!(f, "port = {}", smtp.port)?;
            let security = match smtp.tls {
                SmtpTls::StartTls => "starttls",
                SmtpTls::Implicit => "tls",
                SmtpTls::None => "none",
            };
            writeln!(f, "security = {}", quote(security))?;
            if let Some(credentials) = &smtp.credentials {
                writeln!(f, "username = {}", quote(&credentials.username))?;
                writeln!(f, "password = {}", quote("[redacted]"))?;
            }
            writeln!(f, "from = {}", quote(&smtp.from))?;
        }
        writeln!(f, "\n[auth]")?;
        writeln!(f, "allow_signup = {}", c.auth.allow_signup)?;
        writeln!(
            f,
            "session_idle_hours = {}",
            c.auth.session_idle.as_secs() / 3600
        )?;
        writeln!(
            f,
            "session_absolute_days = {}",
            days(c.auth.session_absolute)
        )?;
        writeln!(
            f,
            "subscription_link_hours = {}",
            c.auth.subscription_link.as_secs() / 3600
        )?;
        writeln!(f, "\n[agents]")?;
        writeln!(f, "enabled = {}", c.agents.enabled)?;
        writeln!(f, "\n[log]")?;
        writeln!(f, "level = {}", quote(&c.log.level))?;
        let format = match c.log.format {
            LogFormat::Text => "text",
            LogFormat::Json => "json",
        };
        write!(f, "format = {}", quote(format))?;
        if let Some(witness) = &c.witness {
            writeln!(f, "\n\n[witness]")?;
            writeln!(f, "url = {}", quote(witness.url.as_str()))?;
            write!(f, "token = {}", quote("[redacted]"))?;
            if let Some(node) = witness.node {
                write!(f, "\nnode = {}", quote(node.as_str()))?;
            }
            if let Some(peer) = &witness.peer {
                writeln!(f)?;
                writeln!(f, "peer_listen = {}", quote(&peer.listen.to_string()))?;
                writeln!(f, "peer_url = {}", quote(peer.url.as_str()))?;
                write!(f, "peer_token = {}", quote("[redacted]"))?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

//! Runs checks and reports results.
//!
//! The same code runs on hosted nodes and in customer agents, so it assumes
//! no server: give it a [`Monitor`](uptimefish_core::Monitor) and get back a
//! [`CheckResult`](uptimefish_core::CheckResult) for HTTP, keyword, JSON, TCP,
//! DNS and TLS. Results omit response bodies and error text. Heartbeats are
//! passive and are evaluated by the service from recorded pings.
//!
//! Hosted nodes use [`Network::Public`], which refuses private, loopback,
//! link-local and other special addresses at every redirect hop and after
//! DNS resolution for HTTP, TCP and TLS. Agents and self-hosted servers may
//! use [`Network::Listed`] to add private ranges; a self-hosted server may
//! also use [`Network::Any`]. DNS
//! checks send questions to the node's resolver and compare the answers.

use std::error::Error;
use std::fmt;
use std::net::SocketAddr;

use tokio::time::Instant;
use tokio_rustls::TlsConnector;
use uptimefish_core::{Check, CheckResult, Failure, LocationId, Monitor, Outcome, Timestamp};

mod classify;
mod crypto;
mod dns;
mod http;
mod network;
mod resolve;
mod tls;
mod verify_cache;

pub use classify::classify as classify_request_error;
pub use http::{DEFAULT_MAX_BODY_BYTES, MAX_REDIRECTS};
pub use network::{
    Cidr, CidrError, DEFAULT_SOURCE, Network, Ranges, is_guarded, is_guarded_range, is_public,
};
pub use resolve::PolicyResolver;

/// How a [`Checker`] behaves.
#[derive(Debug, Clone)]
pub struct Config {
    /// Recorded on every result.
    pub location: LocationId,
    pub network: Network,
    pub max_body_bytes: usize,
    pub user_agent: String,
    /// An operator-configured recursive DNS server for DNS checks, using UDP
    /// with TCP fallback. The port must be nonzero and IPv6 addresses use no
    /// zone index. `None` reads the system DNS configuration at startup.
    pub dns_upstream: Option<SocketAddr>,
    /// DER certificates trusted as roots for HTTP checks, in addition to
    /// the built-in ones: for agents that check services behind a private
    /// CA, and for the benchmark's self-signed target. Empty by default.
    pub extra_root_certs: Vec<Vec<u8>>,
}

impl Config {
    pub fn new(location: LocationId, network: Network) -> Self {
        Self {
            location,
            network,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            user_agent: concat!("UptimeFish/", env!("CARGO_PKG_VERSION")).to_owned(),
            dns_upstream: None,
            extra_root_certs: Vec::new(),
        }
    }
}

/// An active check client or an explicitly configured DNS resolver could not
/// be built, for example because an extra root certificate is invalid.
#[derive(Debug, thiserror::Error)]
#[error("could not build the checker: {0}")]
pub struct BuildError(#[source] Box<dyn Error + Send + Sync>);

/// Runs checks. Cheap to clone; clones share clients, the DNS server pool and
/// the cache of resolved check targets.
#[derive(Clone)]
pub struct Checker {
    client: reqwest::Client,
    tls: TlsConnector,
    dns: Option<dns::Resolver>,
    /// Resolves the targets of HTTP, TCP and TLS checks, with a cache.
    targets: resolve::Targets,
    caches_chains: bool,
    config: Config,
}

impl fmt::Debug for Checker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Checker")
            .field("config", &self.config)
            .finish_non_exhaustive()
    }
}

enum Measurement {
    Http(u16),
    Reachable,
    Tls { days_remaining: u32, expiring: bool },
}

impl Checker {
    pub fn new(config: Config) -> Result<Self, BuildError> {
        let targets = resolve::Targets::new(config.network.clone());
        let (client, caches_chains) = http::client(&config, targets.clone()).map_err(BuildError)?;
        let tls = tls::connector().map_err(|err| BuildError(Box::new(err)))?;
        let dns = match dns::resolver(config.dns_upstream) {
            Ok(resolver) => Some(resolver),
            Err(error) if config.dns_upstream.is_some() => return Err(BuildError(Box::new(error))),
            Err(_) => None,
        };
        Ok(Self {
            client,
            tls,
            dns,
            targets,
            caches_chains,
            config,
        })
    }

    /// Whether HTTPS checks reuse verified certificate chains, which saves
    /// most of a check's CPU. Only on Unix targets other than Apple's and
    /// Android, where the platform verifier trusts a fixed set of roots, and
    /// only if the process had not installed a rustls `CryptoProvider` of its
    /// own when this checker was built: that provider's verdicts could change
    /// at run time. A checker built before such an install keeps its own
    /// provider, and its cache.
    pub fn caches_verified_chains(&self) -> bool {
        self.caches_chains
    }

    /// Whether DNS checks have a configured resolver. A node without a usable
    /// system DNS configuration can run other probes and skip scheduling DNS.
    pub fn has_dns_resolver(&self) -> bool {
        self.dns.is_some()
    }

    /// Runs one active check of `monitor` within its timeout. The caller
    /// validates monitors and skips paused or passive ones. A passive monitor
    /// passed here returns [`Failure::PassiveCheck`] without sending a probe.
    pub async fn check(&self, monitor: &Monitor, started_at: Timestamp) -> CheckResult {
        let start = Instant::now();
        let result = tokio::time::timeout(monitor.timeout, self.run(&monitor.check)).await;
        let elapsed = start.elapsed();
        let (outcome, tls_days_remaining) = match result {
            Ok(Err(Failure::PassiveCheck)) => (
                Outcome::Down {
                    failure: Failure::PassiveCheck,
                },
                None,
            ),
            // Finishing after the deadline, such as parsing a body that
            // arrived just in time, still counts as too slow.
            _ if elapsed > monitor.timeout => (
                Outcome::Down {
                    failure: Failure::Timeout,
                },
                None,
            ),
            Ok(Ok(Measurement::Http(status))) => (
                Outcome::Up {
                    status: Some(status),
                },
                None,
            ),
            Ok(Ok(Measurement::Reachable)) => (Outcome::Up { status: None }, None),
            Ok(Ok(Measurement::Tls {
                days_remaining,
                expiring,
            })) => {
                let outcome = if expiring {
                    Outcome::Down {
                        failure: Failure::TlsExpiringSoon,
                    }
                } else {
                    Outcome::Up { status: None }
                };
                (outcome, Some(days_remaining))
            }
            Ok(Err(failure)) => (Outcome::Down { failure }, None),
            Err(_) => (
                Outcome::Down {
                    failure: Failure::Timeout,
                },
                None,
            ),
        };
        CheckResult {
            monitor: monitor.id,
            location: self.config.location,
            started_at,
            elapsed,
            outcome,
            tls_days_remaining,
        }
    }

    async fn run(&self, check: &Check) -> Result<Measurement, Failure> {
        match check {
            Check::Http(http) => Ok(Measurement::Http(
                self.check_http(http).await?.status().as_u16(),
            )),
            Check::Keyword { http, keyword } => self
                .check_keyword(http, keyword)
                .await
                .map(Measurement::Http),
            Check::Json { http, json } => self.check_json(http, json).await.map(Measurement::Http),
            Check::Tcp(tcp) => {
                self.targets.connect(&tcp.host, tcp.port).await?;
                Ok(Measurement::Reachable)
            }
            Check::Dns(dns) => {
                dns::check(self.dns.as_ref(), dns).await?;
                Ok(Measurement::Reachable)
            }
            Check::Tls(tls) => {
                let (days_remaining, expiring) = tls::check(&self.tls, tls, &self.targets).await?;
                Ok(Measurement::Tls {
                    days_remaining,
                    expiring,
                })
            }
            Check::Heartbeat(_) => Err(Failure::PassiveCheck),
        }
    }
}

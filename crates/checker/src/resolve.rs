//! DNS resolution that applies the [`Network`] policy.
//!
//! Filtering the resolved addresses, rather than the host name, is what stops
//! DNS rebinding: the connection can only go to an address checked here.
//!
//! A [`Checker`](crate::Checker) resolves check targets through [`Targets`]:
//! a caching resolver built from the system DNS configuration, so a node
//! checking thousands of host names does not send every lookup to the
//! system resolver, whose own cache (systemd-resolved keeps about 4,096
//! entries) is far too small for that. The policy filters every answer,
//! cached or not.
//!
//! The resolver follows changes to `/etc/resolv.conf`, as getaddrinfo
//! does: a VPN client such as Twingate's may point it at its own resolvers
//! after Uptime Fish has started, and names it serves must then resolve
//! through them rather than through public DNS. A change drops the cache.

use std::cmp::Reverse;
use std::error::Error;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use hickory_resolver::config::{LookupIpStrategy, ResolveHosts, ResolverConfig, ResolverOpts};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::proto::op::Query;
use hickory_resolver::proto::rr::{Name, RecordType};
use hickory_resolver::{Hosts, TokioResolver};
use reqwest::dns::{Addrs, Resolve, Resolving};
use tokio::net::TcpStream;
use uptimefish_core::Failure;

use crate::network::Network;

/// Most DNS responses the target cache holds. Each checked host name takes
/// two entries, its A and its AAAA answer, so this covers 50,000 distinct
/// names: well past the monitors one node runs (20,000 at one check every
/// 20 s is 1,000 checks/s). The least recently used entries go first.
///
/// Memory: an entry holds the question, the response message and the
/// cache's bookkeeping. Measured on a release build, 20,000 names (an A
/// record each, NODATA with an SOA for AAAA) grew the process by about
/// 1.4 KiB per entry, allocator overhead included, so a node checking
/// 20,000 names uses about 55 MiB and a full cache about 140 MiB.
const CACHE_ENTRIES: u64 = 100_000;

/// Longest a positive answer is reused, whatever its TTL. A long TTL (a day
/// is common) would otherwise keep a check on an old address for that long
/// after a site moves, reporting the old server's health. Five minutes is a
/// common published TTL, so many answers keep their own; the rest are asked
/// again every five minutes, one query per name and record type.
///
/// The cap also bounds a hickory 0.26 limitation: when an upstream answers
/// an alias with only its CNAME and the target's records are already
/// cached, the alias is cached for the target's remaining TTL rather than
/// the CNAME's. Recursive resolvers return the whole chain, so this needs
/// an unusual upstream, and even then a stale alias lasts at most this cap.
pub(crate) const POSITIVE_TTL_CAP: Duration = Duration::from_secs(300);

/// Longest this cache reuses one NXDOMAIN or NODATA answer, whatever the
/// SOA says: the same five minutes as [`POSITIVE_TTL_CAP`]. Errors such as
/// SERVFAIL, REFUSED or a timeout are never cached, and a negative answer
/// without an SOA is not reused at all.
///
/// This bounds only the checker's own cache. How soon a check sees a name
/// come back, such as a renewed domain or a restored record, also depends
/// on the node's recursive resolver, which may keep the negative answer for
/// the SOA's negative TTL (RFC 2308), often longer than this cap. And with
/// the hickory limitation described under [`POSITIVE_TTL_CAP`], an upstream
/// that answers an alias with only its CNAME, while the target's negative
/// answer is cached, can make the alias fail for up to twice this cap, and
/// a further cap for each further alias in a chain of them.
///
/// A shorter cap would mostly add load, not freshness. Most sites have no
/// IPv6 address, so every lookup's AAAA half is a NODATA answer: on a CAX11
/// checking 20,000 names every 20 s, a 30 s cap meant about 670 queries a
/// second to the node's resolver, with checks timing out behind them
/// (uptimeworker-cloud run 47716067074). hickory 0.26's resolver builder
/// applies one cap to every record type, so AAAA cannot have a longer one
/// than A without a second resolver.
pub(crate) const NEGATIVE_TTL_CAP: Duration = Duration::from_secs(300);

/// Resolves check targets and applies the policy to every answer. Cheap to
/// clone; clones share the cache.
#[derive(Clone)]
pub(crate) struct Targets {
    network: Network,
    /// `None` resolves with getaddrinfo, without a cache of our own.
    cached: Option<Arc<Cached>>,
}

struct Cached {
    /// `None` while the DNS configuration has changed to one that cannot
    /// be used: lookups then fail rather than go to the old servers.
    resolver: RwLock<Option<TokioResolver>>,
    /// The hosts file, read when the checker is built.
    hosts: Hosts,
    /// The address precedence table, from `/etc/gai.conf` when it has one.
    precedence: Precedence,
    /// Where the configuration came from, to follow its changes. `None`
    /// keeps the resolver as built.
    reload: Option<Reload>,
}

/// The system path of the DNS configuration.
const RESOLV_CONF: &str = "/etc/resolv.conf";

/// Largest DNS configuration read. glibc reads only the first few name
/// servers and search domains, so a real resolv.conf is a few hundred
/// bytes; a larger file counts as one that cannot be used.
const MAX_RESOLV_CONF_BYTES: u64 = 64 << 10;

/// Why a DNS configuration file was not read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unread {
    Unreadable,
    TooLarge,
}

/// The file at `path`, unless it cannot be read or is larger than
/// [`MAX_RESOLV_CONF_BYTES`].
fn read_conf(path: &std::path::Path) -> Result<Vec<u8>, Unread> {
    use std::io::Read;
    let mut content = Vec::new();
    std::fs::File::open(path)
        .map_err(|_| Unread::Unreadable)?
        .take(MAX_RESOLV_CONF_BYTES + 1)
        .read_to_end(&mut content)
        .map_err(|_| Unread::Unreadable)?;
    if content.len() as u64 > MAX_RESOLV_CONF_BYTES {
        return Err(Unread::TooLarge);
    }
    Ok(content)
}

/// The system DNS configuration as hickory reads it, with resolv.conf
/// read no larger than [`MAX_RESOLV_CONF_BYTES`].
pub(crate) fn system_conf() -> Option<(ResolverConfig, ResolverOpts)> {
    if READS_RESOLV_CONF {
        parse_resolv_conf(&read_conf(std::path::Path::new(RESOLV_CONF)).ok()?)
    } else {
        hickory_resolver::system_conf::read_system_conf().ok()
    }
}

/// Least time between two looks at the DNS configuration. A change applies
/// to lookups from then on, within this long.
const RELOAD_EVERY: Duration = Duration::from_secs(2);

/// Parses a DNS configuration file.
type Parse = fn(&[u8]) -> Option<(ResolverConfig, ResolverOpts)>;

/// Rebuilds the resolver when its configuration file changes.
struct Reload {
    path: PathBuf,
    parse: Parse,
    every: Duration,
    positive_ttl_cap: Duration,
    negative_ttl_cap: Duration,
    seen: Mutex<Seen>,
}

/// The file's content the resolver was last built from, and when it was
/// last read.
struct Seen {
    content: Option<Vec<u8>>,
    read_at: Instant,
}

/// The system's resolv.conf, parsed as hickory reads it.
#[cfg(all(unix, not(any(target_os = "android", target_vendor = "apple"))))]
fn parse_resolv_conf(data: &[u8]) -> Option<(ResolverConfig, ResolverOpts)> {
    hickory_resolver::system_conf::parse_resolv_conf(data).ok()
}

#[cfg(not(all(unix, not(any(target_os = "android", target_vendor = "apple")))))]
fn parse_resolv_conf(_data: &[u8]) -> Option<(ResolverConfig, ResolverOpts)> {
    None
}

/// Whether the system DNS configuration is resolv.conf, which getaddrinfo
/// also follows for names the hosts file does not list. Elsewhere, such as
/// macOS with a VPN's split DNS, the system resolver follows rules hickory
/// does not read, so targets resolve with getaddrinfo, as before.
const READS_RESOLV_CONF: bool = cfg!(all(
    unix,
    not(any(target_os = "android", target_vendor = "apple"))
));

impl Targets {
    /// Caches lookups when the system DNS configuration is resolv.conf and
    /// can be read, and otherwise resolves with getaddrinfo.
    pub(crate) fn new(network: Network) -> Self {
        Self::following_conf(network, std::path::Path::new(RESOLV_CONF))
    }

    /// As [`Targets::new`], with the DNS configuration at `path`.
    fn following_conf(network: Network, path: &std::path::Path) -> Self {
        let system = || {
            let hosts = Hosts::from_system().unwrap_or_default();
            let precedence = std::fs::read_to_string("/etc/gai.conf").map_or_else(
                |_| Precedence::default(),
                |conf| Precedence::from_gai_conf(&conf),
            );
            (hosts, precedence)
        };
        let reload =
            |content| Reload::new(path.to_owned(), parse_resolv_conf, RELOAD_EVERY, content);
        let read = if READS_RESOLV_CONF {
            read_conf(path)
        } else {
            Err(Unread::Unreadable)
        };
        let cached = match read {
            Ok(content) => parse_resolv_conf(&content).and_then(|(config, options)| {
                let (hosts, precedence) = system();
                Cached::new(
                    config,
                    options,
                    hosts,
                    precedence,
                    POSITIVE_TTL_CAP,
                    NEGATIVE_TTL_CAP,
                    Some(reload(Some(content))),
                )
            }),
            // As when it grows on a reload: checks by host name fail until
            // it can be used, rather than have getaddrinfo read it whole.
            Err(Unread::TooLarge) => {
                tracing::warn!(
                    path = %path.display(),
                    "the DNS configuration is larger than {MAX_RESOLV_CONF_BYTES} bytes and cannot be used; checks by host name fail until it can"
                );
                let (hosts, precedence) = system();
                Some(Cached::unusable(hosts, precedence, reload(None)))
            }
            Err(Unread::Unreadable) => None,
        };
        Self {
            network,
            cached: cached.map(Arc::new),
        }
    }

    /// Resolves with getaddrinfo on a blocking thread, with no cache of its
    /// own, as [`PolicyResolver`] does.
    pub(crate) const fn uncached(network: Network) -> Self {
        Self {
            network,
            cached: None,
        }
    }

    /// The addresses `host` resolves to that the policy allows, in the order
    /// to try them. IP literals are used as they are.
    async fn addrs(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>, ResolveError> {
        // getaddrinfo sorts its own answers.
        let (mut addrs, sorted) = match &self.cached {
            Some(cached) if !numeric_tail(host) => {
                let ips = cached.lookup(host).await?;
                let addrs: Vec<_> = ips
                    .into_iter()
                    .map(|ip| SocketAddr::new(ip, port))
                    .collect();
                (addrs, false)
            }
            // While the configuration cannot be used, getaddrinfo is not
            // handed it either; an address is used as it is.
            Some(cached) if cached.resolver().is_none() => match host.parse::<IpAddr>() {
                Ok(ip) => (vec![SocketAddr::new(ip, port)], true),
                Err(_) => return Err(ResolveError::Dns),
            },
            _ => (system_lookup(host, port).await?, true),
        };
        if addrs.is_empty() {
            return Err(ResolveError::Dns);
        }
        addrs.retain(|addr| self.network.allows(addr.ip()));
        if addrs.is_empty() {
            return Err(ResolveError::Blocked);
        }
        if let (false, Some(cached)) = (sorted, &self.cached) {
            order(&mut addrs, &cached.precedence, has_route);
        }
        Ok(addrs)
    }

    /// Connects using only the socket addresses the policy just approved.
    pub(crate) async fn connect(&self, host: &str, port: u16) -> Result<TcpStream, Failure> {
        let addrs = self.addrs(host, port).await.map_err(|e| match e {
            ResolveError::Dns => Failure::Dns,
            ResolveError::Blocked => Failure::BlockedAddress,
        })?;
        TcpStream::connect(addrs.as_slice())
            .await
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::TimedOut => Failure::Timeout,
                _ => Failure::Connect,
            })
    }
}

impl Resolve for Targets {
    fn resolve(&self, name: reqwest::dns::Name) -> Resolving {
        let targets = self.clone();
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let allowed = targets.addrs(&host, 0).await.map_err(|e| match e {
                ResolveError::Dns => Box::new(DnsFailed) as Box<dyn Error + Send + Sync>,
                ResolveError::Blocked => Box::new(Blocked),
            })?;
            Ok(Box::new(allowed.into_iter()) as Addrs)
        })
    }
}

/// A caching resolver for `config`, capped as described at
/// [`POSITIVE_TTL_CAP`] and [`NEGATIVE_TTL_CAP`].
fn build_resolver(
    config: ResolverConfig,
    mut options: ResolverOpts,
    positive_ttl_cap: Duration,
    negative_ttl_cap: Duration,
) -> Option<TokioResolver> {
    options.cache_size = CACHE_ENTRIES;
    options.positive_max_ttl = Some(positive_ttl_cap);
    options.negative_max_ttl = Some(negative_ttl_cap);
    // Both families in parallel, as getaddrinfo asks for them, AAAA
    // first: see `order` for the order.
    options.ip_strategy = LookupIpStrategy::Ipv6AndIpv4;
    // The hosts file is consulted in `lookup` instead, as glibc's `files`
    // source is: a name it lists is answered from it alone.
    options.use_hosts_file = ResolveHosts::Never;
    TokioResolver::builder_with_config(config, TokioRuntimeProvider::default())
        .with_options(options)
        .build()
        .ok()
}

impl Reload {
    /// Follows the file at `path`, whose current `content` the resolver
    /// is built from; `None` when there is none to build it from.
    fn new(path: PathBuf, parse: Parse, every: Duration, content: Option<Vec<u8>>) -> Self {
        Self {
            path,
            parse,
            every,
            positive_ttl_cap: POSITIVE_TTL_CAP,
            negative_ttl_cap: NEGATIVE_TTL_CAP,
            seen: Mutex::new(Seen {
                content,
                read_at: Instant::now(),
            }),
        }
    }

    /// Rebuilds the resolver in `slot` if the file changed since it was
    /// last read, at most every `every`; content that cannot be used leaves
    /// no resolver. A lookup that comes while another is rebuilding waits
    /// for the new resolver rather than use the old one.
    fn refresh(&self, slot: &RwLock<Option<TokioResolver>>) {
        let mut seen = self.seen.lock().unwrap_or_else(PoisonError::into_inner);
        if seen.read_at.elapsed() < self.every {
            return;
        }
        seen.read_at = Instant::now();
        // A small file, read at most every few seconds.
        let content = read_conf(&self.path).ok();
        if content == seen.content {
            return;
        }
        let resolver = content.as_deref().and_then(|content| {
            let (config, options) = (self.parse)(content)?;
            build_resolver(
                config,
                options,
                self.positive_ttl_cap,
                self.negative_ttl_cap,
            )
        });
        match &resolver {
            Some(_) => tracing::info!(
                path = %self.path.display(),
                "the DNS configuration changed; checks now resolve with it"
            ),
            None => tracing::warn!(
                path = %self.path.display(),
                "the DNS configuration changed and cannot be used; checks by host name fail until it can"
            ),
        }
        // Swapping drops the old resolver and its cache: answers from the
        // old servers are not reused. It happens before `seen` is let go,
        // so no lookup finds the file read but the old resolver in place.
        *slot.write().unwrap_or_else(PoisonError::into_inner) = resolver;
        seen.content = content;
    }
}

impl Cached {
    #[allow(clippy::too_many_arguments)]
    fn new(
        config: ResolverConfig,
        options: ResolverOpts,
        hosts: Hosts,
        precedence: Precedence,
        positive_ttl_cap: Duration,
        negative_ttl_cap: Duration,
        reload: Option<Reload>,
    ) -> Option<Self> {
        let resolver = build_resolver(config, options, positive_ttl_cap, negative_ttl_cap)?;
        Some(Self {
            resolver: RwLock::new(Some(resolver)),
            hosts,
            precedence,
            reload,
        })
    }

    /// No resolver until the configuration `reload` follows can be used.
    const fn unusable(hosts: Hosts, precedence: Precedence, reload: Reload) -> Self {
        Self {
            resolver: RwLock::new(None),
            hosts,
            precedence,
            reload: Some(reload),
        }
    }

    /// The resolver to use now, rebuilt first if the configuration changed.
    fn resolver(&self) -> Option<TokioResolver> {
        if let Some(reload) = &self.reload {
            reload.refresh(&self.resolver);
        }
        self.resolver
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    async fn lookup(&self, host: &str) -> Result<Vec<IpAddr>, ResolveError> {
        // The literals tokio's `lookup_host` uses without resolving.
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Ok(vec![ip]);
        }
        let name = Name::from_utf8(host).map_err(|_| ResolveError::Dns)?;
        if let Some(ips) = self.hosts_file(&name) {
            return Ok(ips);
        }
        let resolver = self.resolver().ok_or(ResolveError::Dns)?;
        // Localhost names get loopback addresses from hickory itself, without
        // a query (RFC 6761).
        let lookup = resolver
            .lookup_ip(name)
            .await
            .map_err(|_| ResolveError::Dns)?;
        Ok(lookup.iter().collect())
    }

    /// The hosts file's addresses for `name`, IPv6 first, if it lists any.
    fn hosts_file(&self, name: &Name) -> Option<Vec<IpAddr>> {
        let found: Vec<_> = [RecordType::AAAA, RecordType::A]
            .into_iter()
            .filter_map(|record_type| {
                self.hosts
                    .lookup_static_host(&Query::query(name.clone(), record_type))
            })
            .collect();
        if found.is_empty() {
            return None;
        }
        Some(
            found
                .iter()
                .flat_map(|lookup| lookup.answers())
                .filter_map(|record| record.data.ip_addr())
                .collect(),
        )
    }
}

/// Whether the last label of `host` starts with a digit. No DNS host name's
/// does, since top-level domains are alphabetic, but legacy IPv4 forms such
/// as `127.1` or `0x7f000001` do. getaddrinfo reads those as addresses, so
/// they keep going to it.
fn numeric_tail(host: &str) -> bool {
    host.rsplit('.')
        .next()
        .is_some_and(|label| label.starts_with(|c: char| c.is_ascii_digit()))
}

/// Orders answers as getaddrinfo's RFC 6724 sorting does, by the two rules
/// that decide between global destinations on a node with a default route,
/// applied to each address: ones the node has no route to go last (rule 1,
/// avoid unusable destinations), then higher precedence goes first (rule 6;
/// `precedence ::ffff:0:0/96 100` in `/etc/gai.conf` prefers IPv4). Ties
/// keep the resolver's order, AAAA answers first, each family in the
/// upstream's order; the rules that only break such ties, such as the
/// longest matching prefix, are not applied. reqwest's happy eyeballs tries
/// the first address's family first and the other family 300 ms later; TCP
/// and TLS checks try addresses in order.
fn order(
    addrs: &mut [SocketAddr],
    precedence: &Precedence,
    mut has_route: impl FnMut(IpAddr) -> bool,
) {
    if addrs.len() < 2 {
        return;
    }
    let mut keyed: Vec<_> = addrs
        .iter()
        .map(|addr| {
            let unusable = !has_route(addr.ip());
            ((unusable, Reverse(precedence.of(addr.ip()))), *addr)
        })
        .collect();
    // A stable sort, so ties keep their order.
    keyed.sort_by_key(|&(key, _)| key);
    for (slot, (_, addr)) in addrs.iter_mut().zip(keyed) {
        *slot = addr;
    }
}

/// An RFC 6724 precedence table, as (network, prefix length, precedence),
/// most specific first. IPv4 addresses are looked up as IPv4-mapped.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Precedence(Vec<(u128, u32, u32)>);

impl Default for Precedence {
    /// glibc's table when `/etc/gai.conf` lists no precedence.
    fn default() -> Self {
        Self(vec![
            (1, 128, 50),
            (0x2002 << 112, 16, 30),
            (0, 96, 20),
            (0xffff << 32, 96, 10),
            (0, 0, 40),
        ])
    }
}

impl Precedence {
    /// The table `/etc/gai.conf` sets, as glibc reads it: any `precedence`
    /// line replaces the whole default table, and `::/0` is added with
    /// precedence 40 if the file does not list it.
    fn from_gai_conf(conf: &str) -> Self {
        let mut table: Vec<_> = conf
            .lines()
            .filter_map(|line| {
                let line = line.split('#').next().unwrap_or_default();
                let mut words = line.split_ascii_whitespace();
                if words.next() != Some("precedence") {
                    return None;
                }
                let prefix = words.next()?;
                // glibc takes values up to `INT_MAX`.
                let value = words
                    .next()?
                    .parse::<u32>()
                    .ok()
                    .filter(|value| i32::try_from(*value).is_ok())?;
                let (addr, len) = prefix.split_once('/').unwrap_or((prefix, "128"));
                let addr = u128::from(addr.parse::<Ipv6Addr>().ok()?);
                let len: u32 = len.parse().ok().filter(|len| *len <= 128)?;
                Some((addr & mask(len), len, value))
            })
            .collect();
        if table.is_empty() {
            return Self::default();
        }
        if !table.iter().any(|&(_, len, _)| len == 0) {
            table.push((0, 0, 40));
        }
        table.sort_by_key(|&(_, len, _)| Reverse(len));
        Self(table)
    }

    fn of(&self, ip: IpAddr) -> u32 {
        let bits = u128::from(match ip {
            IpAddr::V4(v4) => v4.to_ipv6_mapped(),
            IpAddr::V6(v6) => v6,
        });
        self.0
            .iter()
            .find(|&&(network, len, _)| bits & mask(len) == network)
            .map_or(40, |&(_, _, value)| value)
    }
}

fn mask(len: u32) -> u128 {
    u128::MAX.checked_shl(128 - len).unwrap_or(0)
}

/// Whether the node has a route to `ip`, found as getaddrinfo finds it: by
/// connecting a UDP socket, which sends nothing.
fn has_route(ip: IpAddr) -> bool {
    let local = match ip {
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    };
    UdpSocket::bind((local, 0))
        .and_then(|socket| socket.connect((ip, 9)))
        .is_ok()
}

async fn system_lookup(host: &str, port: u16) -> Result<Vec<SocketAddr>, ResolveError> {
    // The tuple form uses an IP literal directly and resolves only names.
    Ok(tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| ResolveError::Dns)?
        .collect())
}

/// Resolves with the system resolver and drops refused addresses.
///
/// Uses getaddrinfo on a blocking thread, with no cache of its own, which
/// suits clients that reach few hosts, such as alert webhooks.
#[derive(Debug, Clone)]
pub struct PolicyResolver {
    network: Network,
}

impl PolicyResolver {
    /// Applies `network` to DNS answers before the client can connect.
    /// Clients must also check IP literals and disable or validate proxies and redirects.
    pub const fn new(network: Network) -> Self {
        Self { network }
    }
}

impl Resolve for PolicyResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> Resolving {
        Targets::uncached(self.network.clone()).resolve(name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolveError {
    Dns,
    Blocked,
}

/// The name did not resolve. Carries no resolver text, which can echo
/// details of the network the check ran in.
#[derive(Debug, Clone, Copy)]
pub(crate) struct DnsFailed;

impl fmt::Display for DnsFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DNS lookup failed")
    }
}

impl Error for DnsFailed {}

/// Every resolved address is refused by the policy.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Blocked;

impl fmt::Display for Blocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("address not allowed")
    }
}

impl Error for Blocked {}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use hickory_resolver::config::NameServerConfig;
    use hickory_resolver::lookup::Lookup;
    use hickory_resolver::proto::op::{Message, OpCode, ResponseCode};
    use hickory_resolver::proto::rr::rdata::{A, AAAA, SOA};
    use hickory_resolver::proto::rr::{RData, Record};
    use tokio::task::JoinHandle;
    use tokio::time::sleep;

    use super::*;

    /// Longer than any test, so a repeated question shows a cap at work.
    const DAY: u32 = 86_400;

    /// Questions the upstream got, by name and record type.
    #[derive(Clone, Default)]
    struct Questions(Arc<Mutex<HashMap<(String, RecordType), usize>>>);

    impl Questions {
        fn count(&self, name: &str, record_type: RecordType) -> usize {
            let questions = self.0.lock().unwrap();
            questions
                .get(&(name.to_owned(), record_type))
                .copied()
                .unwrap_or(0)
        }

        fn total(&self) -> usize {
            self.0.lock().unwrap().values().sum()
        }
    }

    /// A UDP name server that counts questions. Every answer has a TTL of a
    /// day: `dual.test` has an A and an AAAA record, `v4.test` and
    /// `private.test` have only an A record (NODATA for AAAA, with an SOA),
    /// `mixed.test` has a public and a private A record and no AAAA, and
    /// any other name is NXDOMAIN, with an SOA.
    async fn upstream() -> (SocketAddr, Questions, JoinHandle<()>) {
        let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = socket.local_addr().unwrap();
        let questions = Questions::default();
        let counted = questions.clone();
        let server = tokio::spawn(async move {
            let mut buf = [0; 4096];
            loop {
                let (size, peer) = socket.recv_from(&mut buf).await.unwrap();
                let request = Message::from_vec(&buf[..size]).unwrap();
                let query = request.queries[0].clone();
                let name = query.name().to_ascii().to_ascii_lowercase();
                *counted
                    .0
                    .lock()
                    .unwrap()
                    .entry((name.clone(), query.query_type()))
                    .or_default() += 1;
                let mut response = Message::response(request.id, OpCode::Query);
                response.metadata.recursion_available = true;
                response.add_query(query.clone());
                let record = |data| Record::from_rdata(query.name().clone(), DAY, data);
                let addresses = match (name.as_str(), query.query_type()) {
                    ("dual.test.", RecordType::A) => vec![RData::A(A::new(192, 0, 2, 1))],
                    ("dual.test.", RecordType::AAAA) => {
                        vec![RData::AAAA(AAAA("2001:db8::1".parse().unwrap()))]
                    }
                    ("v4.test.", RecordType::A) => vec![RData::A(A::new(192, 0, 2, 2))],
                    ("private.test.", RecordType::A) => vec![RData::A(A::new(10, 0, 0, 1))],
                    ("mixed.test.", RecordType::A) => {
                        vec![RData::A(A::new(10, 0, 0, 2)), RData::A(A::new(1, 1, 1, 1))]
                    }
                    _ => vec![],
                };
                match addresses.is_empty() {
                    false => {
                        for data in addresses {
                            response.add_answer(record(data));
                        }
                    }
                    true => {
                        if !matches!(name.as_str(), "v4.test." | "private.test." | "mixed.test.") {
                            response.metadata.response_code = ResponseCode::NXDomain;
                        }
                        let zone = Name::from_ascii("test.").unwrap();
                        let soa = SOA::new(zone.clone(), zone.clone(), 1, 60, 60, 60, DAY);
                        response.add_authority(Record::from_rdata(zone, DAY, RData::SOA(soa)));
                    }
                }
                socket
                    .send_to(&response.to_vec().unwrap(), peer)
                    .await
                    .unwrap();
            }
        });
        (addr, questions, server)
    }

    fn targets(
        upstream: SocketAddr,
        network: Network,
        hosts: Hosts,
        positive_ttl_cap: Duration,
        negative_ttl_cap: Duration,
    ) -> Targets {
        let mut server = NameServerConfig::udp_and_tcp(upstream.ip());
        for connection in &mut server.connections {
            connection.port = upstream.port();
        }
        let config = ResolverConfig::from_parts(None, vec![], vec![server]);
        let cached = Cached::new(
            config,
            ResolverOpts::default(),
            hosts,
            Precedence::default(),
            positive_ttl_cap,
            negative_ttl_cap,
            None,
        )
        .unwrap();
        Targets {
            network,
            cached: Some(Arc::new(cached)),
        }
    }

    /// The resolver configuration a test's "resolv.conf" names: just the
    /// port of a local upstream, since resolv.conf cannot give one.
    fn parse_port(content: &[u8]) -> Option<(ResolverConfig, ResolverOpts)> {
        let port: u16 = std::str::from_utf8(content).ok()?.trim().parse().ok()?;
        let mut server = NameServerConfig::udp_and_tcp(Ipv4Addr::LOCALHOST.into());
        for connection in &mut server.connections {
            connection.port = port;
        }
        Some((
            ResolverConfig::from_parts(None, vec![], vec![server]),
            ResolverOpts::default(),
        ))
    }

    /// Targets resolving with the upstream whose port the file at `path`
    /// names, following its changes every `every`.
    fn following(path: &std::path::Path, network: Network, every: Duration) -> Targets {
        following_with(path, network, every, parse_port)
    }

    fn following_with(
        path: &std::path::Path,
        network: Network,
        every: Duration,
        parse: Parse,
    ) -> Targets {
        let content = std::fs::read(path).unwrap();
        let (config, options) = parse_port(&content).unwrap();
        let reload = Reload::new(path.to_owned(), parse, every, Some(content));
        let cached = Cached::new(
            config,
            options,
            Hosts::default(),
            Precedence::default(),
            POSITIVE_TTL_CAP,
            NEGATIVE_TTL_CAP,
            Some(reload),
        )
        .unwrap();
        Targets {
            network,
            cached: Some(Arc::new(cached)),
        }
    }

    #[tokio::test]
    async fn a_changed_dns_configuration_is_followed_and_drops_the_cache() {
        let (first, first_questions, first_server) = upstream().await;
        let (second, second_questions, second_server) = upstream().await;
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("resolv.conf");
        std::fs::write(&conf, first.port().to_string()).unwrap();
        let every = Duration::from_millis(200);
        let network = Network::listed(Vec::new());
        let targets = following(&conf, network.clone(), every);

        assert!(targets.addrs("mixed.test", 80).await.is_ok());
        assert_eq!(first_questions.count("mixed.test.", RecordType::A), 1);

        std::fs::write(&conf, second.port().to_string()).unwrap();
        sleep(every + Duration::from_millis(50)).await;
        // The new servers answer, and the old servers' cached answer is
        // not reused.
        assert!(targets.addrs("mixed.test", 80).await.is_ok());
        assert_eq!(first_questions.count("mixed.test.", RecordType::A), 1);
        assert_eq!(second_questions.count("mixed.test.", RecordType::A), 1);
        // The policy still filters every answer, cached or not.
        for _ in 0..2 {
            assert_eq!(
                targets.addrs("private.test", 80).await,
                Err(ResolveError::Blocked)
            );
        }
        assert!(network.set_extra(vec!["10.0.0.0/8".parse().unwrap()]));
        assert!(targets.addrs("private.test", 80).await.is_ok());
        assert_eq!(second_questions.count("private.test.", RecordType::A), 1);
        assert_eq!(first_questions.count("private.test.", RecordType::A), 0);

        // A configuration that cannot be used fails lookups rather than
        // keep asking the old servers...
        std::fs::write(&conf, "nameserver?").unwrap();
        sleep(every + Duration::from_millis(50)).await;
        assert_eq!(targets.addrs("dual.test", 80).await, Err(ResolveError::Dns));
        // ...as does a missing one...
        std::fs::remove_file(&conf).unwrap();
        sleep(every + Duration::from_millis(50)).await;
        assert_eq!(targets.addrs("dual.test", 80).await, Err(ResolveError::Dns));
        assert_eq!(first_questions.count("dual.test.", RecordType::A), 0);
        assert_eq!(second_questions.count("dual.test.", RecordType::A), 0);
        // ...until a usable one is back. Literals never needed DNS.
        assert_eq!(
            targets.addrs("192.0.2.7", 80).await,
            Err(ResolveError::Blocked)
        );
        std::fs::write(&conf, first.port().to_string()).unwrap();
        sleep(every + Duration::from_millis(50)).await;
        assert_eq!(
            targets.addrs("dual.test", 80).await,
            Err(ResolveError::Blocked)
        );
        assert_eq!(first_questions.count("dual.test.", RecordType::A), 1);
        first_server.abort();
        second_server.abort();
    }

    #[test]
    fn a_dns_configuration_too_large_cannot_be_used() {
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("resolv.conf");
        std::fs::write(&conf, vec![b'#'; MAX_RESOLV_CONF_BYTES as usize]).unwrap();
        assert!(read_conf(&conf).is_ok());
        std::fs::write(&conf, vec![b'#'; MAX_RESOLV_CONF_BYTES as usize + 1]).unwrap();
        assert_eq!(read_conf(&conf), Err(Unread::TooLarge));
        assert_eq!(
            read_conf(&dir.path().join("missing")),
            Err(Unread::Unreadable)
        );
    }

    /// A resolv.conf too large at startup leaves checks by host name
    /// failing, as on a reload, rather than handing it to getaddrinfo.
    #[cfg(all(unix, not(any(target_os = "android", target_vendor = "apple"))))]
    #[tokio::test]
    async fn a_dns_configuration_too_large_at_startup_is_not_used() {
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("resolv.conf");
        let mut content = b"nameserver 127.0.0.1\n".to_vec();
        content.resize(MAX_RESOLV_CONF_BYTES as usize + 1, b'#');
        std::fs::write(&conf, &content).unwrap();
        let targets = Targets::following_conf(Network::listed(Vec::new()), &conf);
        let cached = targets.cached.as_ref().expect("cached, not getaddrinfo");
        assert!(cached.resolver().is_none());
        assert_eq!(targets.addrs("dual.test", 80).await, Err(ResolveError::Dns));
        // Nor through getaddrinfo, which a name ending in a digit would
        // otherwise go to; an address needs no configuration.
        assert_eq!(
            targets.addrs("localhost.3", 80).await,
            Err(ResolveError::Dns)
        );
        assert_eq!(targets.addrs("3service", 80).await, Err(ResolveError::Dns));
        // getaddrinfo would read this as 127.0.0.1, and the policy would
        // then block it; failing with a DNS error shows it was not asked.
        assert_eq!(targets.addrs("127.1", 80).await, Err(ResolveError::Dns));
        assert_eq!(
            targets.addrs("192.0.2.7", 80).await,
            Err(ResolveError::Blocked)
        );
        assert!(
            Targets::following_conf(
                Network::listed(vec!["192.0.2.0/24".parse().unwrap()]),
                &conf
            )
            .addrs("192.0.2.7", 80)
            .await
            .is_ok()
        );

        // Small enough, it is used.
        std::fs::write(&conf, b"nameserver 127.0.0.1\n").unwrap();
        let targets = Targets::following_conf(Network::listed(Vec::new()), &conf);
        assert!(targets.cached.unwrap().resolver().is_some());
    }

    /// [`parse_port`], slowly, as if building the resolver took a while.
    fn parse_port_slowly(content: &[u8]) -> Option<(ResolverConfig, ResolverOpts)> {
        std::thread::sleep(Duration::from_millis(300));
        parse_port(content)
    }

    /// Lookups that come together after a change all use the new servers:
    /// none takes the old resolver while another is still rebuilding.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn lookups_during_a_reload_wait_for_the_new_servers() {
        let (first, first_questions, first_server) = upstream().await;
        let (second, second_questions, second_server) = upstream().await;
        let dir = tempfile::tempdir().unwrap();
        let conf = dir.path().join("resolv.conf");
        std::fs::write(&conf, first.port().to_string()).unwrap();
        let every = Duration::from_millis(100);
        let targets = Arc::new(following_with(
            &conf,
            Network::listed(Vec::new()),
            every,
            parse_port_slowly,
        ));

        std::fs::write(&conf, second.port().to_string()).unwrap();
        sleep(every + Duration::from_millis(50)).await;
        let lookups: Vec<_> = (0..16)
            .map(|n| {
                let targets = Arc::clone(&targets);
                tokio::spawn(async move { targets.addrs(&format!("n{n}.mixed.test"), 80).await })
            })
            .collect();
        for lookup in lookups {
            let _ = lookup.await.unwrap();
        }
        assert_eq!(first_questions.total(), 0);
        assert!(second_questions.total() > 0);
        first_server.abort();
        second_server.abort();
    }

    #[test]
    fn the_dns_configuration_is_read_at_most_every_few_seconds() {
        assert_eq!(RELOAD_EVERY, Duration::from_secs(2));
    }

    fn capped(upstream: SocketAddr, network: Network) -> Targets {
        targets(
            upstream,
            network,
            Hosts::default(),
            POSITIVE_TTL_CAP,
            NEGATIVE_TTL_CAP,
        )
    }

    fn ips(addrs: &[SocketAddr]) -> Vec<IpAddr> {
        let mut ips: Vec<_> = addrs.iter().map(SocketAddr::ip).collect();
        ips.sort();
        ips
    }

    #[tokio::test]
    async fn a_name_is_asked_once_per_record_type_within_its_ttl() {
        let (upstream, questions, server) = upstream().await;
        let targets = capped(upstream, Network::Any);
        let clone = targets.clone();
        for targets in [&targets, &clone, &targets] {
            let addrs = targets.addrs("dual.test", 443).await.unwrap();
            assert_eq!(
                ips(&addrs),
                [
                    "192.0.2.1".parse::<IpAddr>().unwrap(),
                    "2001:db8::1".parse().unwrap()
                ]
            );
            assert!(addrs.iter().all(|addr| addr.port() == 443));
            // The NODATA answer for AAAA is cached as well.
            let addrs = targets.addrs("v4.test", 80).await.unwrap();
            assert_eq!(ips(&addrs), ["192.0.2.2".parse::<IpAddr>().unwrap()]);
        }
        for name in ["dual.test.", "v4.test."] {
            assert_eq!(questions.count(name, RecordType::A), 1, "{name}");
            assert_eq!(questions.count(name, RecordType::AAAA), 1, "{name}");
        }
        server.abort();
    }

    #[tokio::test]
    async fn answers_are_asked_again_after_their_caps() {
        let (upstream, questions, server) = upstream().await;
        let cap = Duration::from_millis(1_500);
        let targets = targets(upstream, Network::Any, Hosts::default(), cap, cap);
        for _ in 0..2 {
            assert!(targets.addrs("v4.test", 80).await.is_ok());
            assert_eq!(targets.addrs("gone.test", 80).await, Err(ResolveError::Dns));
        }
        assert_eq!(questions.count("v4.test.", RecordType::A), 1);
        assert_eq!(questions.count("v4.test.", RecordType::AAAA), 1);
        assert_eq!(questions.count("gone.test.", RecordType::A), 1);
        // The cache counts whole seconds.
        sleep(cap + Duration::from_secs(1)).await;
        assert!(targets.addrs("v4.test", 80).await.is_ok());
        assert_eq!(targets.addrs("gone.test", 80).await, Err(ResolveError::Dns));
        assert_eq!(questions.count("v4.test.", RecordType::A), 2);
        // NODATA and NXDOMAIN, under the negative cap.
        assert_eq!(questions.count("v4.test.", RecordType::AAAA), 2);
        assert_eq!(questions.count("gone.test.", RecordType::A), 2);
        assert_eq!(questions.count("gone.test.", RecordType::AAAA), 2);
        server.abort();
    }

    #[test]
    fn the_caps_keep_checks_fresh() {
        assert_eq!(POSITIVE_TTL_CAP, Duration::from_secs(300));
        assert_eq!(NEGATIVE_TTL_CAP, Duration::from_secs(300));
    }

    #[tokio::test]
    async fn the_policy_refuses_a_cached_answer() {
        let (upstream, questions, server) = upstream().await;
        let public = capped(upstream, Network::Public);
        for _ in 0..2 {
            assert_eq!(
                public.addrs("private.test", 80).await,
                Err(ResolveError::Blocked)
            );
            assert_eq!(
                public.connect("private.test", 80).await.unwrap_err(),
                Failure::BlockedAddress
            );
            assert_eq!(
                public.connect("gone.test", 80).await.unwrap_err(),
                Failure::Dns
            );
        }
        assert_eq!(questions.count("private.test.", RecordType::A), 1);
        // A mixed answer keeps its allowed addresses, also from cache.
        for _ in 0..2 {
            let addrs = public.addrs("mixed.test", 80).await.unwrap();
            assert_eq!(ips(&addrs), ["1.1.1.1".parse::<IpAddr>().unwrap()]);
        }
        assert_eq!(questions.count("mixed.test.", RecordType::A), 1);
        // Both of these answers are documentation addresses.
        let addrs = public.addrs("dual.test", 80).await;
        assert_eq!(addrs, Err(ResolveError::Blocked));
        server.abort();
    }

    #[tokio::test]
    async fn listed_ranges_apply_to_cached_answers_as_they_change() {
        let (upstream, questions, server) = upstream().await;
        let network = Network::listed(Vec::new());
        let listed = capped(upstream, network.clone());
        assert_eq!(
            listed.addrs("private.test", 80).await,
            Err(ResolveError::Blocked)
        );
        // A range added at run time applies to the cached answer at once.
        assert!(network.set_extra(vec!["10.0.0.0/8".parse().unwrap()]));
        let addrs = listed.addrs("private.test", 80).await.unwrap();
        assert_eq!(ips(&addrs), ["10.0.0.1".parse::<IpAddr>().unwrap()]);
        // And so does its removal.
        assert!(network.set_extra(Vec::new()));
        assert_eq!(
            listed.addrs("private.test", 80).await,
            Err(ResolveError::Blocked)
        );
        assert_eq!(questions.count("private.test.", RecordType::A), 1);
        server.abort();
    }

    #[tokio::test]
    async fn literals_localhost_and_the_hosts_file_send_no_query() {
        let (upstream, questions, server) = upstream().await;
        let mut hosts = Hosts::default();
        let listed = Name::from_ascii("listed.test.").unwrap();
        hosts.insert(
            listed.clone(),
            RecordType::A,
            Lookup::from_rdata(
                Query::query(listed, RecordType::A),
                RData::A(A::new(192, 0, 2, 9)),
            ),
        );
        let targets = targets(
            upstream,
            Network::Any,
            hosts,
            POSITIVE_TTL_CAP,
            NEGATIVE_TTL_CAP,
        );
        // A name the hosts file lists is answered from it alone, as glibc does.
        let addrs = targets.addrs("listed.test", 80).await.unwrap();
        assert_eq!(ips(&addrs), ["192.0.2.9".parse::<IpAddr>().unwrap()]);
        let addrs = targets.addrs("localhost", 80).await.unwrap();
        assert!(!addrs.is_empty());
        assert!(addrs.iter().all(|addr| addr.ip().is_loopback()));
        for literal in ["192.0.2.3", "2001:db8::3", "::ffff:192.0.2.3"] {
            let addrs = targets.addrs(literal, 80).await.unwrap();
            assert_eq!(ips(&addrs), [literal.parse::<IpAddr>().unwrap()]);
        }
        assert_eq!(questions.total(), 0);
        server.abort();
    }

    #[tokio::test]
    async fn legacy_ipv4_forms_still_go_to_getaddrinfo() {
        let (upstream, questions, server) = upstream().await;
        let public = capped(upstream, Network::Public);
        for host in ["127.1", "0x7f000001"] {
            assert!(numeric_tail(host), "{host}");
            assert_eq!(
                public.addrs(host, 80).await,
                Err(ResolveError::Blocked),
                "{host}"
            );
        }
        for host in ["example.com", "m1.bench.test", "localhost", "1password.com"] {
            assert!(!numeric_tail(host), "{host}");
        }
        assert_eq!(questions.total(), 0);
        server.abort();
    }

    #[tokio::test]
    async fn localhost_resolves_through_the_system_configuration() {
        for targets in [Targets::new(Network::Any), Targets::uncached(Network::Any)] {
            let addrs = targets.addrs("localhost", 8080).await.unwrap();
            assert!(!addrs.is_empty());
            assert!(addrs.iter().all(|addr| addr.ip().is_loopback()));
            assert!(addrs.iter().all(|addr| addr.port() == 8080));
            assert_eq!(
                Targets::new(Network::Public).addrs("localhost", 80).await,
                Err(ResolveError::Blocked)
            );
        }
    }

    fn dual_stack() -> Vec<SocketAddr> {
        [
            "[2001:db8::1]:80",
            "[2001:db8::2]:80",
            "192.0.2.1:80",
            "192.0.2.2:80",
        ]
        .into_iter()
        .map(|addr| addr.parse().unwrap())
        .collect()
    }

    fn ordered(
        addrs: &[SocketAddr],
        precedence: &Precedence,
        has_route: impl FnMut(IpAddr) -> bool,
    ) -> Vec<SocketAddr> {
        let mut addrs = addrs.to_vec();
        order(&mut addrs, precedence, has_route);
        addrs
    }

    #[test]
    fn ipv6_goes_first_unless_unroutable_or_ranked_lower() {
        let answer = dual_stack();
        let v4_first = [answer[2], answer[3], answer[0], answer[1]];
        let default = Precedence::default();
        assert_eq!(ordered(&answer, &default, |_| true), answer);
        // No IPv6 route (rule 1).
        assert_eq!(ordered(&answer, &default, |ip| ip.is_ipv4()), v4_first);
        // gai.conf ranks IPv4 higher (rule 6), unless IPv4 has no route.
        let prefer_v4 = Precedence::from_gai_conf("precedence ::ffff:0:0/96  100\n");
        assert_eq!(ordered(&answer, &prefer_v4, |_| true), v4_first);
        assert_eq!(ordered(&answer, &prefer_v4, |ip| ip.is_ipv6()), answer);
        // A single address is never probed.
        for single in &answer {
            let one = ordered(&[*single], &default, |_| panic!("probed"));
            assert_eq!(one, [*single]);
        }
    }

    #[test]
    fn each_address_is_ranked_on_its_own() {
        let [v6, high, low, unrouted]: [SocketAddr; 4] = [
            "[2001:db8::1]:80",
            "192.0.2.1:80",
            "198.51.100.1:80",
            "203.0.113.1:80",
        ]
        .map(|addr| addr.parse().unwrap());
        let table = Precedence::from_gai_conf(
            "precedence ::ffff:192.0.2.0/120 100\nprecedence ::ffff:0:0/96 10\n",
        );
        let routed = |ip: IpAddr| ip != unrouted.ip();
        // The higher-ranked IPv4 address goes before IPv6 and the other
        // IPv4 address after it, not with it. An unrouted one goes last.
        assert_eq!(
            ordered(&[unrouted, v6, low, high], &table, routed),
            [high, v6, low, unrouted]
        );
    }

    #[test]
    fn gai_conf_precedence_is_read_as_glibc_reads_it() {
        let v4: IpAddr = "192.0.2.1".parse().unwrap();
        let v6: IpAddr = "2001:db8::1".parse().unwrap();
        let default = Precedence::default();
        assert_eq!((default.of(v6), default.of(v4)), (40, 10));
        assert_eq!(default.of("::1".parse().unwrap()), 50);
        assert_eq!(default.of("2002::1".parse().unwrap()), 30);
        // Debian's shipped file is all comments: the default table.
        let commented =
            "# precedence  ::1/128       50\n#precedence ::ffff:0:0/96 100\nlabel ::1/128 0\n";
        assert_eq!(Precedence::from_gai_conf(commented), default);
        // Any precedence line replaces the table; ::/0 defaults to 40.
        let prefer_v4 = Precedence::from_gai_conf(
            "#\n    precedence ::ffff:0:0/96  100 # prefer IPv4\nprecedence bogus 7\n",
        );
        assert_eq!((prefer_v4.of(v6), prefer_v4.of(v4)), (40, 100));
        assert_eq!(prefer_v4.of("::1".parse().unwrap()), 40);
        let listed = Precedence::from_gai_conf("precedence ::/0 5\nprecedence ::ffff:0:0/96 3");
        assert_eq!((listed.of(v6), listed.of(v4)), (5, 3));
        // glibc refuses a value above INT_MAX, leaving the default table.
        let too_big = Precedence::from_gai_conf("precedence ::ffff:0:0/96 2147483648\n");
        assert_eq!(too_big, default);
        let max = Precedence::from_gai_conf("precedence ::ffff:0:0/96 2147483647\n");
        assert_eq!(max.of(v4), 2_147_483_647);
    }

    #[test]
    fn loopback_has_a_route() {
        assert!(has_route(Ipv4Addr::LOCALHOST.into()));
    }
}

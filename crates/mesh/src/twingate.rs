//! Follows the Twingate client's network interface and keeps the checks'
//! network in step with it.
//!
//! The Twingate client routes the addresses of the Resources its service
//! account may reach through its interface (`sdwan0`): names of DNS
//! Resources resolve, through Twingate's resolvers, to addresses inside
//! `100.96.0.0/12`, which it routes there. Checks may reach the private
//! ranges routed through that interface, and nothing else private. When
//! the client stops or crashes, the interface and its routes vanish, and so
//! does what checks may reach: a failure closes the network rather than
//! opening it.
//!
//! Only the kernel's routing table is read, from `/proc/net/route` and
//! `/proc/net/ipv6_route`; Uptime Fish never talks to the Twingate client.
//! Those files exist on Linux only, so elsewhere Twingate is unsupported
//! and allows nothing.
//!
//! A route counts only where the kernel would use it: a more specific
//! route through another interface, such as the container's own network,
//! is cut out of it. Only ranges wholly inside private or shared address
//! space (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `100.64.0.0/10`,
//! `fc00::/7`) are added; public addresses are reachable anyway, and a
//! broader route, such as a full tunnel's `0.0.0.0/1`, adds nothing.
//! Guarded addresses, such as Twingate's own resolvers, stay closed, and
//! so do this machine's own addresses, such as the interface's own
//! `100.96.0.2`: the kernel delivers those locally, to whatever listens on
//! them, Uptime Fish included, rather than through the tunnel. They are
//! read from `/proc/net/fib_trie` and `/proc/net/if_inet6`.
//!
//! A table too large to read whole, or more routes or pieces than the
//! limits below, allows nothing rather than part of a picture.
//! Policy routing (`ip rule`) is not read; the Twingate client does not use
//! it for IPv4.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, SystemTime};

use tokio::time::Instant;
use tokio_util::sync::CancellationToken;
use uptimefish_checker::{Cidr, Network, is_guarded_range};

use crate::Clock;
use crate::twingate_key;
use crate::view::{Twingate, TwingateState, TwingateView};

/// The source Twingate's ranges are set for in the checks' network.
pub const SOURCE: &str = "twingate";
/// The IPv4 routing table's main routes.
pub const ROUTE_V4: &str = "/proc/net/route";
/// Every IPv6 route.
pub const ROUTE_V6: &str = "/proc/net/ipv6_route";
/// The IPv4 addresses this machine holds, among the routing tries.
pub const LOCAL_V4: &str = "/proc/net/fib_trie";
/// The IPv6 addresses this machine holds.
pub const LOCAL_V6: &str = "/proc/net/if_inet6";
/// Most ranges allowed, and most pieces worked on at once; a client routes
/// a handful.
pub const MAX_RANGES: usize = 10_000;
/// Most routes through the interface.
const MAX_INTERFACE_ROUTES: usize = 4_096;
/// Largest table read; a larger one allows nothing.
const MAX_TABLE_BYTES: u64 = 8 << 20;
/// How often to look while the client may be connecting.
const EAGER: Duration = Duration::from_secs(1);
/// How often to look otherwise. A client that stops is noticed, and its
/// ranges closed, within this long; until then a check could still leave
/// through another route. A look reads a few small kernel files, so this
/// is as short as the eager pace.
const RELAXED: Duration = Duration::from_secs(1);
/// How long to stay eager after startup or a request to look.
const EAGER_FOR: Duration = Duration::from_secs(120);
/// Least time between two looks, however often they are asked for.
const MIN_GAP: Duration = Duration::from_millis(500);

const RTF_UP: u32 = 0x0001;
const RTF_REJECT: u32 = 0x0200;
const RTF_ANYCAST: u32 = 0x0010_0000;
const RTF_LOCAL: u32 = 0x8000_0000;

/// Private and shared address space: the only ranges routes may add.
static PRIVATE: LazyLock<[Cidr; 5]> = LazyLock::new(|| {
    [
        "10.0.0.0/8",
        "172.16.0.0/12",
        "192.168.0.0/16",
        "100.64.0.0/10",
        "fc00::/7",
    ]
    .map(|range| range.parse().expect("valid range"))
});

/// One route from the kernel's table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    pub interface: String,
    /// `None` for a default route (`/0`).
    pub destination: Option<Cidr>,
    pub metric: u32,
}

/// The routes in `/proc/net/route`'s text that are up and not rejecting.
/// Lines that do not parse are skipped.
pub fn parse_v4(text: &str) -> Vec<Route> {
    text.lines()
        .skip(1)
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            let [
                interface,
                destination,
                _gateway,
                flags,
                _refcnt,
                _use,
                metric,
                mask,
                ..,
            ] = fields[..]
            else {
                return None;
            };
            let flags = u32::from_str_radix(flags, 16).ok()?;
            if flags & RTF_UP == 0 || flags & RTF_REJECT != 0 {
                return None;
            }
            // The kernel prints each address as the integer its bytes, in
            // network order, make in this machine's byte order.
            let address = |hex: &str| -> Option<u32> {
                let raw = u32::from_str_radix(hex, 16).ok()?;
                Some(u32::from_be_bytes(raw.to_ne_bytes()))
            };
            let mask = address(mask)?;
            if mask.leading_ones() + mask.trailing_zeros() != 32 {
                return None;
            }
            let len = mask.leading_ones() as u8;
            let network = std::net::Ipv4Addr::from_bits(address(destination)? & mask);
            Some(Route {
                interface: interface.to_owned(),
                destination: destination_of(network.into(), len)?,
                metric: metric.parse().ok()?,
            })
        })
        .collect()
}

/// The routes in `/proc/net/ipv6_route`'s text that are up, not
/// rejecting, not the host's own addresses and not source-specific.
pub fn parse_v6(text: &str) -> Vec<Route> {
    v6_entries(text)
        .filter(|(flags, source_specific, _)| {
            !source_specific && flags & (RTF_REJECT | RTF_LOCAL | RTF_ANYCAST) == 0
        })
        .map(|(_, _, route)| route)
        .collect()
}

/// Every address the kernel delivers locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AllLocal;

/// The ranges `/proc/net/ipv6_route`'s text delivers locally: the host's
/// own addresses, anycast addresses, and any prefix routed to it as local,
/// whatever sources the route is for.
pub fn parse_local_v6_routes(text: &str) -> Result<Vec<Cidr>, AllLocal> {
    v6_entries(text)
        .filter(|(flags, _, _)| flags & (RTF_LOCAL | RTF_ANYCAST) != 0)
        .map(|(_, _, route)| route.destination.ok_or(AllLocal))
        .collect()
}

/// Each up route in `/proc/net/ipv6_route`'s text, with its flags and
/// whether it is only for some sources.
fn v6_entries(text: &str) -> impl Iterator<Item = (u32, bool, Route)> + '_ {
    text.lines().filter_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [
            destination,
            len,
            _source,
            source_len,
            _next_hop,
            metric,
            _refcnt,
            _use,
            flags,
            interface,
        ] = fields[..]
        else {
            return None;
        };
        let flags = u32::from_str_radix(flags, 16).ok()?;
        if flags & RTF_UP == 0 {
            return None;
        }
        let source_specific = u8::from_str_radix(source_len, 16).ok()? != 0;
        let len = u8::from_str_radix(len, 16).ok()?;
        if destination.len() != 32 || len > 128 {
            return None;
        }
        let bits = u128::from_str_radix(destination, 16).ok()?;
        let mask = u128::MAX.checked_shl(128 - u32::from(len)).unwrap_or(0);
        let network = std::net::Ipv6Addr::from_bits(bits & mask);
        Some((
            flags,
            source_specific,
            Route {
                interface: interface.to_owned(),
                destination: destination_of(network.into(), len)?,
                metric: u32::from_str_radix(metric, 16).ok()?,
            },
        ))
    })
}

/// The ranges `/proc/net/fib_trie`'s text lists as delivered locally
/// (`LOCAL`), in any table: the machine's own addresses, and the whole of a
/// prefix given to the loopback interface or routed to it as local.
pub fn parse_local_v4(text: &str) -> Result<Vec<Cidr>, AllLocal> {
    let mut last = None;
    let mut local = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(address) = line.strip_prefix("|-- ") {
            last = address.parse::<std::net::Ipv4Addr>().ok();
            continue;
        }
        let mut fields = line.split_whitespace();
        if let (Some(len), Some(_scope), Some("LOCAL"), Some(address)) =
            (fields.next(), fields.next(), fields.next(), last)
            && let Some(len) = len.strip_prefix('/').and_then(|len| len.parse::<u8>().ok())
        {
            match destination_of(address.into(), len) {
                Some(Some(range)) => local.push(range),
                Some(None) => return Err(AllLocal),
                None => {}
            }
        }
    }
    local.sort_by_key(|range| (range.addr(), range.prefix_len()));
    local.dedup();
    Ok(local)
}

/// The addresses `/proc/net/if_inet6`'s text lists, each a single-address
/// range.
pub fn parse_local_v6(text: &str) -> Vec<Cidr> {
    text.lines()
        .filter_map(|line| {
            let hex = line.split_whitespace().next()?;
            if hex.len() != 32 {
                return None;
            }
            let bits = u128::from_str_radix(hex, 16).ok()?;
            Some(Cidr::host(std::net::Ipv6Addr::from_bits(bits).into()))
        })
        .collect()
}

/// Too many routes or pieces to work out what is allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TooMany;

/// `Some(None)` for a default route, `Some(Some(range))` for another, and
/// `None` for a range that cannot be listed, such as one carrying IPv4
/// addresses in IPv6.
fn destination_of(network: std::net::IpAddr, len: u8) -> Option<Option<Cidr>> {
    if len == 0 {
        return Some(None);
    }
    Cidr::new(network, len).ok().map(Some)
}

/// Whether `interface` carries any route, and the ranges checks may reach
/// through it, less the ranges this machine delivers locally, in `local`.
pub fn allowed(
    routes: &[Route],
    interface: &str,
    local: &[Cidr],
) -> Result<(bool, Vec<Cidr>), TooMany> {
    let mut connected = false;
    let mut ranges = Vec::new();
    let through: Vec<&Route> = routes
        .iter()
        .filter(|route| route.interface == interface)
        .collect();
    if through.len() > MAX_INTERFACE_ROUTES {
        return Err(TooMany);
    }
    for route in through {
        connected = true;
        let Some(range) = route.destination else {
            continue;
        };
        // Only wholly inside private space; the rest adds nothing or too
        // much.
        if !PRIVATE.iter().any(|private| private.covers(&range)) {
            continue;
        }
        // Cut out what a more specific route through another interface
        // takes, as the kernel would. An equal route elsewhere with a
        // lower or equal metric takes it all.
        let mut pieces = vec![range];
        for other in routes.iter().filter(|other| other.interface != interface) {
            let Some(hole) = other.destination else {
                continue;
            };
            let takes = range.covers(&hole)
                && (hole.prefix_len() > range.prefix_len() || other.metric <= route.metric);
            if takes {
                pieces = pieces
                    .iter()
                    .flat_map(|piece| piece.without(&hole))
                    .collect();
                if pieces.len() > MAX_RANGES {
                    return Err(TooMany);
                }
            }
        }
        // The machine's own addresses are delivered locally, not through
        // the tunnel.
        for hole in local {
            if pieces
                .iter()
                .any(|piece| piece.covers(hole) || hole.covers(piece))
            {
                pieces = pieces
                    .iter()
                    .flat_map(|piece| piece.without(hole))
                    .collect();
                if pieces.len() > MAX_RANGES {
                    return Err(TooMany);
                }
            }
        }
        ranges.extend(pieces.into_iter().filter(|piece| !is_guarded_range(piece)));
        if ranges.len() > MAX_RANGES {
            return Err(TooMany);
        }
    }
    ranges.sort_by_key(|range| (range.addr(), range.prefix_len()));
    ranges.dedup();
    // Drop ranges inside another one listed.
    let all = ranges.clone();
    ranges.retain(|range| {
        !all.iter()
            .any(|other| other != range && other.covers(range))
    });
    Ok((connected, ranges))
}

/// Whether `name` can be a Linux network interface's name: 1 to 15
/// printable ASCII characters, without `/`, `:` or spaces, and not `.` or
/// `..`. For validating the interface a configuration names.
pub fn is_interface_name(name: &str) -> bool {
    (1..=15).contains(&name.len())
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b'/' && b != b':')
}

/// Where the routing tables, and the machine's own addresses, are read
/// from.
#[derive(Debug, Clone)]
pub struct Tables {
    pub v4: PathBuf,
    pub v6: PathBuf,
    pub local_v4: PathBuf,
    pub local_v6: PathBuf,
}

impl Default for Tables {
    fn default() -> Self {
        Self {
            v4: PathBuf::from(ROUTE_V4),
            v6: PathBuf::from(ROUTE_V6),
            local_v4: PathBuf::from(LOCAL_V4),
            local_v6: PathBuf::from(LOCAL_V6),
        }
    }
}

/// Reads a table whole. A missing IPv6 table (IPv6 turned off) is empty;
/// one larger than [`MAX_TABLE_BYTES`] is an error, since part of a table
/// could leave out a route that takes some of a range elsewhere.
fn read_table(path: &Path, optional: bool) -> io::Result<String> {
    use std::io::Read;
    let mut text = String::new();
    match std::fs::File::open(path) {
        Ok(file) => {
            file.take(MAX_TABLE_BYTES + 1).read_to_string(&mut text)?;
            if text.len() as u64 > MAX_TABLE_BYTES {
                return Err(io::Error::other(format!(
                    "{} is larger than {MAX_TABLE_BYTES} bytes",
                    path.display()
                )));
            }
            Ok(text)
        }
        Err(error) if optional && error.kind() == io::ErrorKind::NotFound => Ok(text),
        Err(error) => Err(error),
    }
}

/// What one look found.
struct Look {
    state: TwingateState,
    ranges: Vec<Cidr>,
    error: Option<String>,
}

/// Reads the routing tables and works out what `interface` allows.
fn look(tables: &Tables, interface: &str) -> Look {
    if !cfg!(target_os = "linux") {
        return Look {
            state: TwingateState::Unsupported,
            ranges: Vec::new(),
            error: None,
        };
    }
    let read = read_table(&tables.v4, false).and_then(|v4| {
        let v6 = read_table(&tables.v6, true)?;
        let local_v4 = read_table(&tables.local_v4, false)?;
        // With IPv6 routes, IPv6 addresses must be known too, or one of
        // them inside a range would be left reachable.
        let local_v6 = read_table(&tables.local_v6, v6.is_empty())?;
        let mut routes = parse_v4(&v4);
        routes.extend(parse_v6(&v6));
        let all_local = |AllLocal| io::Error::other("every address is delivered locally");
        let mut local = parse_local_v4(&local_v4).map_err(all_local)?;
        local.extend(parse_local_v6(&local_v6));
        local.extend(parse_local_v6_routes(&v6).map_err(all_local)?);
        Ok((routes, local))
    });
    let found = read.and_then(|(routes, local)| {
        allowed(&routes, interface, &local).map_err(|TooMany| {
            io::Error::other(format!(
                "more than {MAX_INTERFACE_ROUTES} routes or {MAX_RANGES} ranges through {interface}"
            ))
        })
    });
    match found {
        Ok((connected, ranges)) => Look {
            state: if connected {
                TwingateState::Connected
            } else {
                TwingateState::NotConnected
            },
            ranges,
            error: None,
        },
        Err(error) => Look {
            state: TwingateState::NotConnected,
            ranges: Vec::new(),
            error: Some(error.to_string()),
        },
    }
}

/// The key file's size and time, to notice a change without reading it.
fn stamp(path: &Path) -> Option<(u64, Option<SystemTime>)> {
    std::fs::metadata(path)
        .ok()
        .map(|meta| (meta.len(), meta.modified().ok()))
}

/// Follows `interface`'s routes in `tables` until `shutdown`, publishing
/// what it finds to `twingate` and the ranges to `network`'s run-time
/// ranges for [`SOURCE`]. Also notices the key file at the key path
/// changing, and creates it, empty, if it is missing, so a container that
/// mounts it can start.
pub async fn watch(
    tables: Tables,
    network: Network,
    twingate: Arc<Twingate>,
    clock: Arc<dyn Clock>,
    shutdown: CancellationToken,
) {
    let interface = twingate.view().interface;
    let key_path = twingate.key_path().map(Path::to_owned);
    if let Some(path) = &key_path {
        match twingate_key::ensure_exists(path) {
            Ok(true) => tracing::info!(
                path = %path.display(),
                "twingate: created an empty service key file for an owner's upload"
            ),
            Ok(false) => {}
            Err(error) => tracing::warn!(
                path = %path.display(),
                %error,
                "twingate: cannot create the service key file; uploads will fail"
            ),
        }
    }
    let mut eager_until = Instant::now() + EAGER_FOR;
    let mut last_state = None;
    let mut last_error = String::new();
    let mut last_stamp = None;
    let mut key = twingate_key::KeyFile {
        present: false,
        key: None,
    };
    loop {
        let looked = Instant::now();
        let read = {
            let tables = tables.clone();
            let interface = interface.clone();
            let key_path = key_path.clone();
            let last_stamp = last_stamp;
            tokio::task::spawn_blocking(move || {
                let found = look(&tables, &interface);
                let key = key_path.as_deref().and_then(|path| {
                    // Read the key only when it changed: it is a secret,
                    // and its details are all that is kept.
                    let now = stamp(path);
                    (now != last_stamp).then(|| (now, twingate_key::read(path)))
                });
                (found, key)
            })
        };
        let (found, key_change) = tokio::select! {
            read = read => match read {
                Ok(read) => read,
                Err(error) => {
                    tracing::error!(%error, "twingate: the route reader failed");
                    (Look { state: TwingateState::NotConnected, ranges: Vec::new(), error: None }, None)
                }
            },
            () = shutdown.cancelled() => break,
        };
        if let Some(error) = &found.error {
            if *error != last_error {
                tracing::warn!(%error, "twingate: cannot read the routing table");
                last_error.clone_from(error);
            }
        } else {
            last_error.clear();
        }
        if let Some((now, file)) = key_change {
            if file.present != key.present || file.key != key.key {
                tracing::info!(
                    present = file.present,
                    valid = file.key.is_some(),
                    "twingate: the service key file changed"
                );
            }
            last_stamp = now;
            key = file;
        }
        let count = found.ranges.len();
        let shown: Vec<String> = found.ranges.iter().map(ToString::to_string).collect();
        network.set_extra_for(SOURCE, found.ranges);
        if last_state != Some(found.state) {
            tracing::info!(
                state = ?found.state,
                %interface,
                ranges = count,
                "twingate: state changed"
            );
            last_state = Some(found.state);
        }
        twingate.set(TwingateView {
            state: found.state,
            interface: interface.clone(),
            ranges: shown,
            key_present: key.present,
            key: key.key.clone(),
            key_upload: key_path.is_some(),
            checked_at: Some(clock.now()),
        });

        let wait = if Instant::now() < eager_until {
            EAGER
        } else {
            RELAXED
        };
        tokio::select! {
            // From when this look began, so a slow look does not lengthen
            // the time a dropped tunnel stays reachable.
            () = tokio::time::sleep_until(looked + wait) => {}
            () = twingate.look_requested() => {
                eager_until = Instant::now() + EAGER_FOR;
                // An upload or removal shows at once; read the file again.
                last_stamp = None;
            }
            () = shutdown.cancelled() => break,
        }
        tokio::select! {
            () = tokio::time::sleep_until(looked + MIN_GAP) => {}
            () = shutdown.cancelled() => break,
        }
    }
    // Stop reaching Twingate's Resources once nothing follows its routes.
    network.set_extra_for(SOURCE, Vec::new());
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `/proc/net/route` in a container sharing the Twingate client's
    /// network, as measured with twingate/client 2026.324.7275, plus a
    /// Docker network and a few routes that must add nothing.
    #[cfg(target_endian = "little")]
    const ROUTES_V4: &str = "\
Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT
eth0\t00000000\t010012AC\t0003\t0\t0\t0\t00000000\t0\t0\t0
eth0\t000012AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0
sdwan0\t00006064\t00000000\t0001\t0\t0\t0\t0000F0FF\t0\t0\t0
sdwan0\tFB005F64\t00000000\t0005\t0\t0\t0\tFFFFFFFF\t0\t0\t0
sdwan0\tFC005F64\t00000000\t0005\t0\t0\t0\tFFFFFFFF\t0\t0\t0
sdwan0\tFD005F64\t00000000\t0005\t0\t0\t0\tFFFFFFFF\t0\t0\t0
sdwan0\tFE005F64\t00000000\t0005\t0\t0\t0\tFFFFFFFF\t0\t0\t0
sdwan0\t000010AC\t00000000\t0001\t0\t0\t0\t0000F0FF\t0\t0\t0
sdwan0\t0000FEA9\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0
sdwan0\t00000000\t00000000\t0001\t0\t0\t0\t00000080\t0\t0\t0
sdwan0\t00000008\t00000000\t0001\t0\t0\t0\t000000FF\t0\t0\t0
sdwan0\t0000A8C0\t00000000\t0201\t0\t0\t0\t0000FFFF\t0\t0\t0
sdwan0\t0001A8C0\t00000000\t0000\t0\t0\t0\t00FFFFFF\t0\t0\t0
sdwan0\t000A000A\t00000000\t0001\t0\t0\t0\t00FF00FF\t0\t0\t0
tun1\t0000000A\t00000000\t0001\t0\t0\t0\t000000FF\t0\t0\t0
";

    const ROUTES_V6: &str = "\
fd00000000000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001   sdwan0
fd000000000000010000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001   sdwan0
fd000000000000020000000000000000 40 fd000000000000000000000000000000 40 00000000000000000000000000000000 00000100 00000001 00000000 00000001   sdwan0
fe800000000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001   sdwan0
fd000000000000000000000000000002 80 00000000000000000000000000000000 00 00000000000000000000000000000000 00000000 00000003 00000000 80200001   sdwan0
20010db8000000000000000000000000 20 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001   sdwan0
00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 ffffffff 00000001 00000000 00200200       lo
";

    /// The interface's own address, `100.96.0.2`, as the kernel lists it,
    /// with the container's own, the loopback's whole `127.0.0.0/8`, and a
    /// private `/24` given to the loopback.
    const FIB_TRIE: &str = "\
Main:
  +-- 0.0.0.0/0 3 0 5
     |-- 0.0.0.0
        /0 universe UNICAST
     +-- 100.96.0.0/12 2 0 2
        |-- 100.96.0.0
           /12 host UNICAST
        |-- 100.96.0.3
           /32 link UNICAST
Local:
  +-- 0.0.0.0/0 3 0 5
     +-- 100.96.0.0/30 2 0 2
        |-- 100.96.0.2
           /32 host LOCAL
     +-- 127.0.0.0/8 2 0 2
        +-- 127.0.0.0/31 1 0 0
           |-- 127.0.0.0
              /8 host LOCAL
              /32 link BROADCAST
           |-- 127.0.0.1
              /32 host LOCAL
        |-- 127.255.255.255
           /32 link BROADCAST
     +-- 172.16.0.0/14 2 0 2
        |-- 172.16.5.0
           /24 host LOCAL
           /32 link BROADCAST
        |-- 172.17.0.2
           /32 host LOCAL
";

    #[test]
    fn local_addresses_are_read_from_both_families() {
        let v4 = parse_local_v4(FIB_TRIE).unwrap();
        assert_eq!(
            shown(&v4),
            [
                "100.96.0.2/32",
                "127.0.0.0/8",
                "127.0.0.1/32",
                "172.16.5.0/24",
                "172.17.0.2/32"
            ]
        );
        let v6 = parse_local_v6(
            "fd7a115ca1e0000000000000f2318e0d 03 80 00 80 sdwan0\n\
             00000000000000000000000000000001 01 80 10 80       lo\n",
        );
        assert_eq!(shown(&v6), ["fd7a:115c:a1e0::f231:8e0d/128", "::1/128"]);
        // Local routes in the IPv6 table: an address, a prefix routed to
        // the machine as local (RTF_LOCAL, 0x80000000), one only for some
        // sources, and an anycast address (RTF_ANYCAST, 0x00100000).
        let routes = parse_local_v6_routes(
            "fd000000000000000000000000000002 80 00000000000000000000000000000000 00 00000000000000000000000000000000 00000000 00000002 00000000 80200001       lo\n\
             fd000000000000050000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000000 00000001 00000000 80000001       lo\n\
             fd000000000000060000000000000000 40 00000000000000000000000000000000 01 00000000000000000000000000000000 00000000 00000001 00000000 80000001       lo\n\
             fd000000000000070000000000000000 80 00000000000000000000000000000000 00 00000000000000000000000000000000 00000000 00000001 00000000 00100001       lo\n\
             fd000000000000000000000000000000 40 00000000000000000000000000000000 00 00000000000000000000000000000000 00000100 00000001 00000000 00000001   sdwan0\n",
        )
        .unwrap();
        assert_eq!(
            shown(&routes),
            [
                "fd00::2/128",
                "fd00:0:0:5::/64",
                "fd00:0:0:6::/64",
                "fd00:0:0:7::/128"
            ]
        );
        // A local route for everything leaves nothing to allow.
        assert_eq!(
            parse_local_v6_routes(
                "00000000000000000000000000000000 00 00000000000000000000000000000000 00 00000000000000000000000000000000 00000000 00000001 00000000 80000001       lo\n"
            ),
            Err(AllLocal)
        );
        assert_eq!(
            parse_local_v4("Local:\n  |-- 0.0.0.0\n     /0 host LOCAL\n"),
            Err(AllLocal)
        );
    }

    /// The kernel delivers traffic for its own address locally, to whatever
    /// listens there, so the interface's own address is never a Resource.
    #[test]
    fn the_machines_own_addresses_are_cut_out() {
        let routes = parse_v4(ROUTES_V4);
        let local = parse_local_v4(FIB_TRIE).unwrap();
        let (connected, ranges) = allowed(&routes, "sdwan0", &local).unwrap();
        assert!(connected);
        let reachable = |address: &str| {
            let address: std::net::IpAddr = address.parse().unwrap();
            ranges.iter().any(|range| range.contains(address))
        };
        assert!(!reachable("100.96.0.2"));
        assert!(reachable("100.97.77.47"));
        // A whole prefix delivered locally is cut, not just its address.
        assert!(!reachable("172.16.5.0"));
        assert!(!reachable("172.16.5.200"));
        assert!(reachable("172.16.6.1"));
    }

    #[test]
    fn too_many_routes_through_the_interface_allow_nothing() {
        let routes: Vec<Route> = (0..=MAX_INTERFACE_ROUTES)
            .map(|i| Route {
                interface: "sdwan0".into(),
                destination: Some(Cidr::host(
                    std::net::Ipv4Addr::from_bits(0x0a00_0000 + i as u32).into(),
                )),
                metric: 0,
            })
            .collect();
        assert_eq!(allowed(&routes, "sdwan0", &[]), Err(TooMany));
    }

    #[test]
    fn a_table_too_large_to_read_whole_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("route");
        std::fs::write(&path, vec![b'x'; MAX_TABLE_BYTES as usize + 1]).unwrap();
        assert!(read_table(&path, false).is_err());
        std::fs::write(&path, vec![b'x'; 16]).unwrap();
        assert_eq!(read_table(&path, false).unwrap().len(), 16);
    }

    /// With IPv6 routes but no IPv6 address list, an address of the
    /// machine's inside a range could not be cut out, so nothing is allowed.
    #[cfg(target_os = "linux")]
    #[test]
    fn ipv6_routes_without_the_address_list_allow_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let tables = Tables {
            v4: dir.path().join("route"),
            v6: dir.path().join("ipv6_route"),
            local_v4: dir.path().join("fib_trie"),
            local_v6: dir.path().join("if_inet6"),
        };
        std::fs::write(&tables.v4, ROUTES_V4).unwrap();
        std::fs::write(&tables.v6, ROUTES_V6).unwrap();
        std::fs::write(&tables.local_v4, FIB_TRIE).unwrap();
        let found = look(&tables, "sdwan0");
        assert!(found.ranges.is_empty());
        assert!(found.error.is_some());
        // With it, the same tables allow the ranges.
        std::fs::write(&tables.local_v6, "").unwrap();
        let found = look(&tables, "sdwan0");
        assert!(found.error.is_none(), "{:?}", found.error);
        assert!(!found.ranges.is_empty());
        // Without IPv6 at all, neither file is needed.
        std::fs::remove_file(&tables.v6).unwrap();
        std::fs::remove_file(&tables.local_v6).unwrap();
        assert!(look(&tables, "sdwan0").error.is_none());
    }

    fn shown(ranges: &[Cidr]) -> Vec<String> {
        ranges.iter().map(ToString::to_string).collect()
    }

    #[cfg(target_endian = "little")]
    #[test]
    fn the_interface_allows_its_private_routes_only() {
        let routes = parse_v4(ROUTES_V4);
        // The rejecting and the down route are skipped, the odd mask too.
        assert!(routes.iter().all(|route| route.destination
            != Some("192.168.0.0/16".parse().unwrap())
            && route.destination != Some("192.168.1.0/24".parse().unwrap())));
        assert!(
            routes
                .iter()
                .any(|route| route.interface == "eth0" && route.destination.is_none())
        );
        let (connected, ranges) = allowed(&routes, "sdwan0", &[]).unwrap();
        assert!(connected);
        assert_eq!(
            shown(&ranges),
            [
                // Twingate's range for DNS Resources. Its resolvers' host
                // routes add nothing: they are guarded.
                "100.96.0.0/12",
                // A CIDR Resource, without the Docker network inside it.
                "172.16.0.0/15",
                "172.19.0.0/16",
                "172.20.0.0/14",
                "172.24.0.0/13",
            ]
        );
        // Nothing from the link-local, /1, public or other interfaces'
        // routes, and the tun1 route is not ours.
        let (other, ranges) = allowed(&routes, "tun1", &[]).unwrap();
        assert!(other);
        assert_eq!(shown(&ranges), ["10.0.0.0/8"]);
    }

    #[test]
    fn ipv6_routes_count_too() {
        let routes = parse_v6(ROUTES_V6);
        let (connected, ranges) = allowed(&routes, "sdwan0", &[]).unwrap();
        assert!(connected);
        // The source-specific, local, link-local and public routes add
        // nothing; the fd00::/64 line is malformed (34 digits).
        assert_eq!(shown(&ranges), ["fd00:0:0:1::/64"]);
    }

    #[cfg(target_endian = "little")]
    #[test]
    fn no_interface_allows_nothing() {
        let routes = parse_v4(ROUTES_V4);
        assert_eq!(
            allowed(&routes, "sdwan1", &[]).unwrap(),
            (false, Vec::new())
        );
        assert_eq!(allowed(&[], "sdwan0", &[]).unwrap(), (false, Vec::new()));
        // A table with only the header, as when the client has stopped.
        assert!(parse_v4("Iface\tDestination\tGateway\n").is_empty());
        assert!(parse_v4("").is_empty());
    }

    #[test]
    fn an_equal_route_elsewhere_with_a_better_metric_takes_it() {
        let route = |interface: &str, range: &str, metric| Route {
            interface: interface.into(),
            destination: Some(range.parse().unwrap()),
            metric,
        };
        let routes = [
            route("sdwan0", "10.1.0.0/16", 10),
            route("eth1", "10.1.0.0/16", 5),
        ];
        assert_eq!(allowed(&routes, "sdwan0", &[]).unwrap(), (true, Vec::new()));
        let routes = [
            route("sdwan0", "10.1.0.0/16", 5),
            route("eth1", "10.1.0.0/16", 10),
        ];
        assert_eq!(
            shown(&allowed(&routes, "sdwan0", &[]).unwrap().1),
            ["10.1.0.0/16"]
        );
        // A route inside another one listed is listed once.
        let routes = [
            route("sdwan0", "10.1.0.0/16", 5),
            route("sdwan0", "10.1.2.0/24", 5),
        ];
        assert_eq!(
            shown(&allowed(&routes, "sdwan0", &[]).unwrap().1),
            ["10.1.0.0/16"]
        );
    }

    fn view_of(twingate: &Twingate) -> TwingateView {
        twingate.view()
    }

    #[cfg(target_os = "linux")]
    #[cfg(target_endian = "little")]
    #[tokio::test]
    async fn the_watcher_opens_and_closes_the_network_with_the_routes() {
        let dir = tempfile::tempdir().unwrap();
        let tables = Tables {
            v4: dir.path().join("route"),
            v6: dir.path().join("ipv6_route"),
            local_v4: dir.path().join("fib_trie"),
            local_v6: dir.path().join("if_inet6"),
        };
        std::fs::write(&tables.v4, ROUTES_V4).unwrap();
        std::fs::write(&tables.local_v4, FIB_TRIE).unwrap();
        let key_path = dir.path().join("key/service_key.json");
        std::fs::create_dir(dir.path().join("key")).unwrap();
        let network = Network::listed(Vec::new());
        network.set_extra_for("tailscale", vec!["100.80.1.2/32".parse().unwrap()]);
        let twingate = Twingate::new("sdwan0".into(), Some(key_path.clone()));
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(watch(
            tables.clone(),
            network.clone(),
            twingate.clone(),
            Arc::new(crate::SystemClock),
            shutdown.clone(),
        ));
        let resource: std::net::IpAddr = "100.97.77.47".parse().unwrap();
        let until = |want: bool| {
            let network = network.clone();
            async move {
                for _ in 0..500 {
                    if network.allows(resource) == want {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                panic!("never {want}");
            }
        };
        until(true).await;
        let view = view_of(&twingate);
        assert_eq!(view.state, TwingateState::Connected);
        // The /12, less the client's own address.
        assert!(view.ranges.contains(&"100.97.0.0/16".to_owned()));
        assert!(!view.ranges.contains(&"100.96.0.0/12".to_owned()));
        assert!(!network.allows("100.96.0.2".parse().unwrap()));
        assert!(network.allows("100.96.0.3".parse().unwrap()));
        assert!(view.key_upload);
        assert!(!view.key_present);
        // The key file is created, empty, for a container to mount.
        assert_eq!(std::fs::read(&key_path).unwrap(), b"");
        assert!(!network.allows("100.95.0.251".parse().unwrap()));

        // The client stops: its routes vanish, and so does the access.
        std::fs::write(&tables.v4, "Iface\tDestination\tGateway\n").unwrap();
        twingate.look_now();
        until(false).await;
        assert_eq!(view_of(&twingate).state, TwingateState::NotConnected);
        assert!(view_of(&twingate).ranges.is_empty());
        assert!(
            network.allows("100.80.1.2".parse().unwrap()),
            "tailscale's ranges stay"
        );

        // Back, then shut down: shutting down closes the network.
        std::fs::write(&tables.v4, ROUTES_V4).unwrap();
        twingate.look_now();
        until(true).await;
        shutdown.cancel();
        task.await.unwrap();
        assert!(!network.allows(resource));
        assert!(network.allows("100.80.1.2".parse().unwrap()));
    }

    #[tokio::test]
    async fn an_unreadable_table_allows_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let network = Network::listed(Vec::new());
        network.set_extra_for(SOURCE, vec!["100.96.0.0/12".parse().unwrap()]);
        let twingate = Twingate::new("sdwan0".into(), None);
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(watch(
            Tables {
                v4: dir.path().join("missing"),
                v6: dir.path().join("missing6"),
                local_v4: dir.path().join("missing_fib"),
                local_v6: dir.path().join("missing_if6"),
            },
            network.clone(),
            twingate.clone(),
            Arc::new(crate::SystemClock),
            shutdown.clone(),
        ));
        for _ in 0..200 {
            if twingate.view().checked_at.is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let view = twingate.view();
        let expected = if cfg!(target_os = "linux") {
            TwingateState::NotConnected
        } else {
            TwingateState::Unsupported
        };
        assert_eq!(view.state, expected);
        assert!(!view.key_upload);
        assert!(!network.allows("100.97.77.47".parse().unwrap()));
        shutdown.cancel();
        task.await.unwrap();
    }
}

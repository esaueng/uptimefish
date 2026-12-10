//! Which addresses a check may connect to.
//!
//! A hosted node runs checks for anyone, so it must not reach its own private
//! network, loopback or the cloud metadata service. A self-hosted server
//! whose users are all trusted may reach anything. A customer agent, or a
//! self-hosted server that wants a middle ground, reaches public addresses
//! plus the private ranges its operator lists, such as an office subnet or
//! a VPN mesh: the agent's own list, never one the server sends it.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use std::sync::{Arc, PoisonError, RwLock};

/// The source [`Network::set_extra`] sets ranges for.
pub const DEFAULT_SOURCE: &str = "extra";

/// Where checks may connect.
///
/// Clones of a [`Network::Listed`] share its ranges, so ranges set with
/// [`Network::set_extra_for`] apply to every clone from its next check.
#[derive(Debug, Clone)]
pub enum Network {
    /// Globally routable unicast addresses only. For hosted nodes.
    Public,
    /// Any address. For a self-hosted server whose users are all trusted.
    Any,
    /// Public addresses plus listed ranges. Loopback, link-local, cloud
    /// metadata, multicast and a few other addresses stay refused unless a
    /// listed range lies wholly inside them, so a broad range such as
    /// `100.64.0.0/10` cannot reach them by accident.
    Listed(Arc<Ranges>),
}

impl Network {
    /// Public addresses plus `ranges`.
    pub fn listed(ranges: Vec<Cidr>) -> Self {
        Network::Listed(Arc::new(Ranges {
            configured: ranges.into(),
            extra: RwLock::new(Extra::default()),
        }))
    }

    /// Replaces the run-time ranges of [`DEFAULT_SOURCE`], keeping the
    /// configured ones and other sources' ranges. Returns false, changing
    /// nothing, unless this is [`Network::Listed`].
    pub fn set_extra(&self, ranges: Vec<Cidr>) -> bool {
        self.set_extra_for(DEFAULT_SOURCE, ranges)
    }

    /// Replaces the ranges `source` added at run time, such as the devices
    /// a VPN mesh currently reaches. Other sources' ranges and the
    /// configured ones stay; checks may reach the union of them all.
    /// Returns false, changing nothing, unless this is [`Network::Listed`].
    pub fn set_extra_for(&self, source: &'static str, ranges: Vec<Cidr>) -> bool {
        let Network::Listed(listed) = self else {
            return false;
        };
        let mut extra = listed.extra.write().unwrap_or_else(PoisonError::into_inner);
        if ranges.is_empty() {
            extra.by_source.remove(source);
        } else {
            extra.by_source.insert(source, ranges.into());
        }
        let mut seen = HashSet::new();
        extra.all = extra
            .by_source
            .values()
            .flat_map(|ranges| ranges.iter().copied())
            .filter(|range| seen.insert(*range))
            .collect();
        true
    }

    /// The ranges `source` set with [`Network::set_extra_for`]; empty for
    /// other networks.
    pub fn extra_for(&self, source: &str) -> Arc<[Cidr]> {
        match self {
            Network::Listed(listed) => listed
                .extra
                .read()
                .unwrap_or_else(PoisonError::into_inner)
                .by_source
                .get(source)
                .cloned()
                .unwrap_or_else(|| Arc::from([])),
            Network::Public | Network::Any => Arc::from([]),
        }
    }

    /// The ranges given to [`Network::listed`]; empty for other networks.
    pub fn configured(&self) -> &[Cidr] {
        match self {
            Network::Listed(listed) => &listed.configured,
            Network::Public | Network::Any => &[],
        }
    }

    /// Every source's run-time ranges together, each range once; empty for
    /// other networks.
    pub fn extra(&self) -> Arc<[Cidr]> {
        match self {
            Network::Listed(listed) => listed.extra(),
            Network::Public | Network::Any => Arc::from([]),
        }
    }

    /// Whether a check may connect to `ip`.
    pub fn allows(&self, ip: IpAddr) -> bool {
        match self {
            Network::Any => true,
            Network::Public => is_public(ip),
            Network::Listed(listed) => is_public(ip) || listed.allows(ip),
        }
    }
}

impl PartialEq for Network {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Network::Public, Network::Public) | (Network::Any, Network::Any) => true,
            (Network::Listed(a), Network::Listed(b)) => {
                Arc::ptr_eq(a, b) || (a.configured == b.configured && a.extra() == b.extra())
            }
            _ => false,
        }
    }
}

impl Eq for Network {}

/// The ranges of a [`Network::Listed`].
#[derive(Debug)]
pub struct Ranges {
    configured: Box<[Cidr]>,
    extra: RwLock<Extra>,
}

/// Run-time ranges, by source, and their union, which checks read.
#[derive(Debug, Default)]
struct Extra {
    by_source: BTreeMap<&'static str, Arc<[Cidr]>>,
    all: Arc<[Cidr]>,
}

impl Ranges {
    fn extra(&self) -> Arc<[Cidr]> {
        // Writers only swap in whole slices, so a poisoned lock holds a
        // complete value.
        self.extra
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .all
            .clone()
    }

    fn allows(&self, ip: IpAddr) -> bool {
        // An IPv6 address carrying an IPv4 one is judged as that IPv4 address,
        // as `is_public` does, so ::ffff:169.254.169.254 stays guarded.
        let ip = unwrap_v4(ip);
        // Where a local-use NAT64 prefix puts its IPv4 address depends on
        // the translator, so it cannot be judged; no listed range opens it.
        if NAT64_LOCAL.contains(ip) {
            return false;
        }
        let guard = GUARDED.iter().find(|guard| guard.contains(ip));
        let extra = self.extra();
        self.configured
            .iter()
            .chain(extra.iter())
            .any(|range| range.contains(ip) && guard.is_none_or(|guard| guard.covers(range)))
    }
}

/// Whether `ip` is an address a listed range opens only by lying wholly
/// inside its guarded range, such as loopback or a cloud metadata address,
/// or one no listed range opens at all. IPv6 forms of an IPv4 address are
/// judged as that address.
pub fn is_guarded(ip: IpAddr) -> bool {
    let ip = unwrap_v4(ip);
    NAT64_LOCAL.contains(ip) || GUARDED.iter().any(|guard| guard.contains(ip))
}

/// Whether listing `range` would open guarded addresses: it lies wholly
/// inside a guarded range, such as `169.254.0.0/16` or a mesh resolver's
/// `/32`, or inside local-use NAT64. A broader range that merely contains
/// guarded addresses opens none of them.
pub fn is_guarded_range(range: &Cidr) -> bool {
    NAT64_LOCAL.covers(range) || GUARDED.iter().any(|guard| guard.covers(range))
}

/// Addresses a listed range opens only when it lies wholly inside one of
/// these: the host itself, cloud metadata services, mesh resolvers and
/// addresses no check should need.
const GUARDED: &[Cidr] = &[
    Cidr::v4(0x0000_0000, 8),                     // 0.0.0.0/8 "this network"
    Cidr::v4(0x645f_00fb, 32),                    // 100.95.0.251 Twingate resolver
    Cidr::v4(0x645f_00fc, 31),                    // 100.95.0.252-253 Twingate resolvers
    Cidr::v4(0x645f_00fe, 32),                    // 100.95.0.254 Twingate resolver
    Cidr::v4(0x6464_6400, 24), // 100.100.100.0/24 Tailscale resolver, Alibaba Cloud metadata
    Cidr::v4(0x7f00_0000, 8),  // 127.0.0.0/8 loopback
    Cidr::v4(0xa83f_8110, 32), // 168.63.129.16 Azure WireServer and DNS
    Cidr::v4(0xa9fe_0000, 16), // 169.254.0.0/16 link-local, cloud metadata
    Cidr::v4(0xe000_0000, 4),  // 224.0.0.0/4 multicast
    Cidr::v4(0xf000_0000, 4),  // 240.0.0.0/4 reserved, including broadcast
    Cidr::v6(0, 96),           // ::/96 unspecified, loopback, IPv4-compatible
    Cidr::v6(0xfd00_0ec2 << 96 | 0x254, 128), // fd00:ec2::254 AWS metadata
    Cidr::v6(0xfd7a_115c_a1e0 << 80 | 0x53, 128), // fd7a:115c:a1e0::53 Tailscale resolver
    Cidr::v6(0xfe80 << 112, 10), // fe80::/10 link-local
    Cidr::v6(0xff00 << 112, 8), // ff00::/8 multicast
];

/// An address range, such as `10.0.0.0/8` or `fd7a:115c:a1e0::/48`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Cidr {
    network: IpAddr,
    len: u8,
}

impl Cidr {
    const fn v4(bits: u32, len: u8) -> Self {
        Self {
            network: IpAddr::V4(Ipv4Addr::from_bits(bits)),
            len,
        }
    }

    const fn v6(bits: u128, len: u8) -> Self {
        Self {
            network: IpAddr::V6(Ipv6Addr::from_bits(bits)),
            len,
        }
    }

    /// The range of `len` bits at `network`, checked as a parsed range is:
    /// no bits set after the prefix, a length of 1 to 32 (IPv4) or 128
    /// (IPv6), and no IPv6 range that carries IPv4 addresses.
    pub fn new(network: IpAddr, len: u8) -> Result<Self, CidrError> {
        let max = if network.is_ipv4() { 32 } else { 128 };
        if len == 0 || len > max {
            return Err(CidrError::Length(max));
        }
        let cidr = match network {
            IpAddr::V4(v4) => Cidr::v4(v4.to_bits() & mask_v4(len), len),
            IpAddr::V6(v6) => Cidr::v6(v6.to_bits() & mask_v6(len), len),
        };
        if cidr.network != network {
            return Err(CidrError::HostBits(cidr));
        }
        if EMBEDDING_V4.iter().any(|range| range.covers(&cidr)) {
            return Err(CidrError::Embedded);
        }
        if NAT64_LOCAL.covers(&cidr) {
            return Err(CidrError::Nat64Local);
        }
        Ok(cidr)
    }

    /// The range's first address.
    pub const fn addr(&self) -> IpAddr {
        self.network
    }

    /// The prefix length: 32 for one IPv4 address, 128 for one IPv6 one.
    pub const fn prefix_len(&self) -> u8 {
        self.len
    }

    /// The range holding just `ip`: a /32 or a /128.
    pub const fn host(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(_) => Self {
                network: ip,
                len: 32,
            },
            IpAddr::V6(_) => Self {
                network: ip,
                len: 128,
            },
        }
    }

    /// Whether `ip` is in this range. An IPv4 range never contains an IPv6
    /// address, mapped or not; [`Network::allows`] unwraps those first.
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.network, ip) {
            (IpAddr::V4(network), IpAddr::V4(ip)) => {
                ip.to_bits() & mask_v4(self.len) == network.to_bits()
            }
            (IpAddr::V6(network), IpAddr::V6(ip)) => {
                ip.to_bits() & mask_v6(self.len) == network.to_bits()
            }
            _ => false,
        }
    }

    /// Whether `other` lies wholly inside this range.
    pub fn covers(&self, other: &Cidr) -> bool {
        other.len >= self.len && self.contains(other.network)
    }

    /// Whether the two ranges share any address.
    pub fn overlaps(&self, other: &Cidr) -> bool {
        self.covers(other) || other.covers(self)
    }

    /// This range without the addresses in `hole`, as the fewest ranges
    /// that cover the rest, in address order.
    pub fn without(&self, hole: &Cidr) -> Vec<Cidr> {
        if hole.covers(self) {
            return Vec::new();
        }
        if !self.covers(hole) {
            return vec![*self];
        }
        // Split in halves down to the hole's length, keeping the halves the
        // hole is not in.
        let mut kept = Vec::new();
        let mut range = *self;
        while range.len < hole.len {
            let (low, high) = range.halves();
            if low.covers(hole) {
                kept.push(high);
                range = low;
            } else {
                kept.push(low);
                range = high;
            }
        }
        kept.sort_by_key(|range| (range.network, range.len));
        kept
    }

    /// The two ranges one bit longer that make up this one. Only for
    /// ranges shorter than a single address.
    fn halves(&self) -> (Cidr, Cidr) {
        let len = self.len + 1;
        match self.network {
            IpAddr::V4(network) => {
                let bits = network.to_bits();
                (
                    Cidr::v4(bits, len),
                    Cidr::v4(bits | 1 << (32 - u32::from(len)), len),
                )
            }
            IpAddr::V6(network) => {
                let bits = network.to_bits();
                (
                    Cidr::v6(bits, len),
                    Cidr::v6(bits | 1 << (128 - u32::from(len)), len),
                )
            }
        }
    }
}

fn mask_v4(len: u8) -> u32 {
    u32::MAX.checked_shl(32 - u32::from(len)).unwrap_or(0)
}

fn mask_v6(len: u8) -> u128 {
    u128::MAX.checked_shl(128 - u32::from(len)).unwrap_or(0)
}

impl fmt::Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.network, self.len)
    }
}

/// Why a range did not parse.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CidrError {
    #[error("expected an address or a range such as 10.0.0.0/8")]
    Format,
    #[error("the prefix length must be 1 to {0}; to allow everything, use network = \"any\"")]
    Length(u8),
    #[error("the address has bits set after the prefix; the range is {0}")]
    HostBits(Cidr),
    #[error("give the IPv4 range instead of an IPv6 range that carries IPv4 addresses")]
    Embedded,
    #[error(
        "local-use NAT64 (64:ff9b:1::/48) cannot be listed: which IPv4 address its addresses stand for depends on the translator"
    )]
    Nat64Local,
}

impl FromStr for Cidr {
    type Err = CidrError;

    /// Parses `address/length`, or a single address as a range of one.
    fn from_str(s: &str) -> Result<Self, CidrError> {
        let s = s.trim();
        let (address, len) = match s.split_once('/') {
            Some((address, len)) => (address, Some(len)),
            None => (s, None),
        };
        let address: IpAddr = address.parse().map_err(|_| CidrError::Format)?;
        let max = if address.is_ipv4() { 32 } else { 128 };
        let len = match len {
            None => max,
            Some(len) if !len.is_empty() && len.bytes().all(|b| b.is_ascii_digit()) => {
                len.parse().map_err(|_| CidrError::Length(max))?
            }
            Some(_) => return Err(CidrError::Format),
        };
        Cidr::new(address, len)
    }
}

/// IPv6 ranges whose addresses are judged by the IPv4 address they carry.
const EMBEDDING_V4: &[Cidr] = &[
    Cidr::v6(0xffff << 32, 96),      // ::ffff:0:0/96 IPv4-mapped
    Cidr::v6(0x0064_ff9b << 96, 96), // 64:ff9b::/96 NAT64
    Cidr::v6(0x2002 << 112, 16),     // 2002::/16 6to4
];

/// 64:ff9b:1::/48, local-use NAT64 (RFC 8215). Its translators may put the
/// IPv4 address anywhere after a prefix of their choosing.
const NAT64_LOCAL: Cidr = Cidr::v6(0x0064_ff9b_0001 << 80, 48);

/// The IPv4 address `ip` carries, if any, else `ip`.
fn unwrap_v4(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => embedded_v4(v6).map_or(ip, IpAddr::V4),
        IpAddr::V4(_) => ip,
    }
}

/// The IPv4 address in an IPv4-mapped, NAT64 or 6to4 address.
fn embedded_v4(ip: Ipv6Addr) -> Option<Ipv4Addr> {
    let bits = ip.to_bits();
    if let Some(v4) = ip.to_ipv4_mapped() {
        return Some(v4);
    }
    if bits >> 32 == 0x0064_ff9b_0000_0000_0000_0000 {
        return Some(Ipv4Addr::from_bits(bits as u32));
    }
    // 6to4 2002::/16 carries one in bits 16..48.
    if bits >> 112 == 0x2002 {
        return Some(Ipv4Addr::from_bits((bits >> 80) as u32));
    }
    None
}

/// Whether `ip` is a globally routable unicast address.
///
/// Deliberately stricter than the IANA "globally reachable" registry: any
/// special-purpose, documentation, transition or reserved range is refused,
/// and an IPv6 address that embeds an IPv4 one is judged by that IPv4 address.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

/// IPv4 ranges a hosted check may not reach, as (network, prefix length).
const BLOCKED_V4: &[(u32, u32)] = &[
    (0x0000_0000, 8),  // 0.0.0.0/8 "this network"
    (0x0a00_0000, 8),  // 10.0.0.0/8 private
    (0x6440_0000, 10), // 100.64.0.0/10 carrier-grade NAT
    (0x7f00_0000, 8),  // 127.0.0.0/8 loopback
    (0xa83f_8110, 32), // 168.63.129.16 Azure WireServer and DNS
    (0xa9fe_0000, 16), // 169.254.0.0/16 link-local, cloud metadata
    (0xac10_0000, 12), // 172.16.0.0/12 private
    (0xc000_0000, 24), // 192.0.0.0/24 IETF protocol assignments
    (0xc000_0200, 24), // 192.0.2.0/24 documentation
    (0xc058_6300, 24), // 192.88.99.0/24 6to4 relay anycast
    (0xc0a8_0000, 16), // 192.168.0.0/16 private
    (0xc612_0000, 15), // 198.18.0.0/15 benchmarking
    (0xc633_6400, 24), // 198.51.100.0/24 documentation
    (0xcb00_7100, 24), // 203.0.113.0/24 documentation
    (0xe000_0000, 4),  // 224.0.0.0/4 multicast
    (0xf000_0000, 4),  // 240.0.0.0/4 reserved, including broadcast
];

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let bits = u32::from(ip);
    !BLOCKED_V4
        .iter()
        .any(|&(network, len)| bits & (u32::MAX << (32 - len)) == network)
}

/// IPv6 ranges refused even inside 2000::/3, as (network, prefix length).
const BLOCKED_V6: &[(u128, u32)] = &[
    (0x2001_0000 << 96, 23), // 2001::/23 IETF protocol assignments, Teredo
    (0x2001_0db8 << 96, 32), // 2001:db8::/32 documentation
    (0x3fff_0000 << 96, 20), // 3fff::/20 documentation
];

fn is_public_v6(ip: Ipv6Addr) -> bool {
    let bits = ip.to_bits();
    if let Some(v4) = embedded_v4(ip) {
        return is_public_v4(v4);
    }
    // Everything else outside global unicast 2000::/3 is refused: loopback,
    // unspecified, IPv4-compatible, ULA, link-local, site-local, multicast,
    // discard and reserved space.
    if bits >> 125 != 0b001 {
        return false;
    }
    !BLOCKED_V6
        .iter()
        .any(|&(network, len)| bits & (u128::MAX << (128 - len)) == network)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn public(s: &str) -> bool {
        is_public(s.parse().unwrap())
    }

    #[test]
    fn ipv4() {
        for ip in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "100.127.255.255",
            "127.0.0.1",
            "168.63.129.16",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.8",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.19.255.255",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "239.255.255.250",
            "240.0.0.1",
            "255.255.255.255",
        ] {
            assert!(!public(ip), "{ip}");
        }
        for ip in [
            "1.1.1.1",
            "8.8.8.8",
            "100.63.255.255",
            "100.128.0.0",
            "168.63.129.15",
            "168.63.129.17",
            "172.15.255.255",
            "172.32.0.0",
            "192.0.1.1",
            "198.17.255.255",
            "198.20.0.0",
            "223.255.255.255",
        ] {
            assert!(public(ip), "{ip}");
        }
    }

    #[test]
    fn ipv6() {
        for ip in [
            "::",
            "::1",
            "::127.0.0.1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::7f00:1",
            "64:ff9b::a9fe:a9fe",
            "64:ff9b:1::1",
            "100::1",
            "2001::1",
            "2001:db8::1",
            "2002:7f00:1::",
            "2002:c0a8:101::1",
            "3fff::1",
            "5f00::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
        ] {
            assert!(!public(ip), "{ip}");
        }
        for ip in [
            "2606:4700:4700::1111",
            "2a01:4f8::1",
            "::ffff:1.1.1.1",
            "64:ff9b::101:101",
            "2002:101:101::1",
            "2001:200::1",
        ] {
            assert!(public(ip), "{ip}");
        }
    }

    fn listed(ranges: &[&str]) -> Network {
        Network::listed(ranges.iter().map(|r| r.parse().unwrap()).collect())
    }

    fn allows(network: &Network, ip: &str) -> bool {
        network.allows(ip.parse().unwrap())
    }

    #[test]
    fn listed_ranges_add_to_the_public_internet() {
        let mesh = listed(&["100.64.0.0/10", "fd7a:115c:a1e0::/48", "10.20.0.0/24"]);
        for ip in [
            "1.1.1.1",
            "2606:4700:4700::1111",
            "100.101.102.103",
            "fd7a:115c:a1e0::1234",
            "10.20.0.9",
            // IPv6 forms of a listed IPv4 address are judged as that address.
            "::ffff:10.20.0.9",
            "64:ff9b::a14:9",
            "2002:a14:9::1",
        ] {
            assert!(allows(&mesh, ip), "{ip}");
        }
        for ip in [
            "10.20.1.1",
            "192.168.1.1",
            "fd00::1",
            "172.16.0.1",
            "::ffff:10.20.1.1",
        ] {
            assert!(!allows(&mesh, ip), "{ip}");
        }
    }

    #[test]
    fn a_broad_range_does_not_open_guarded_addresses() {
        let broad = listed(&[
            "100.64.0.0/10",
            "fd7a:115c:a1e0::/48",
            "169.0.0.0/8",
            "64.0.0.0/2",
            "126.0.0.0/7",
            "fd00::/8",
            "fe00::/7",
            "::/64",
            "224.0.0.0/3",
        ]);
        for ip in [
            "100.100.100.100",
            "100.100.100.200",
            "::ffff:100.100.100.100",
            "fd7a:115c:a1e0::53",
            "169.254.169.254",
            "::ffff:169.254.169.254",
            "64:ff9b::a9fe:a9fe",
            "2002:a9fe:a9fe::1",
            "168.63.129.16",
            "127.0.0.1",
            "126.0.0.1",
            "fd00:ec2::254",
            "fe80::1",
            "::1",
            "::",
            "::7f00:1",
            "224.0.0.1",
            "255.255.255.255",
        ] {
            let opened = !is_public(ip.parse().unwrap()) && allows(&broad, ip);
            // 126.0.0.1 is public anyway; everything else here is guarded.
            assert!(!opened, "{ip}");
        }
        // Local-use NAT64 carries an IPv4 address that cannot be judged.
        let wide = listed(&["::/8"]);
        for ip in [
            "64:ff9b:1::a9fe:a9fe",
            "64:ff9b:1:ffff::1",
            "64:ff9b:1::a00:1",
        ] {
            assert!(!allows(&wide, ip), "{ip}");
        }
        assert!(allows(&wide, "64:ff9b:2::1"));
        // Unguarded neighbours inside the same ranges are opened.
        for ip in [
            "100.100.101.1",
            "fd7a:115c:a1e0::54",
            "169.253.0.1",
            "fd00:ec2::255",
        ] {
            assert!(allows(&broad, ip), "{ip}");
        }
    }

    #[test]
    fn a_range_inside_a_guarded_one_opens_just_that_range() {
        let exact = listed(&["127.0.0.1", "169.254.169.254/32", "fd7a:115c:a1e0::53"]);
        for ip in [
            "127.0.0.1",
            "169.254.169.254",
            "::ffff:127.0.0.1",
            "fd7a:115c:a1e0::53",
        ] {
            assert!(allows(&exact, ip), "{ip}");
        }
        for ip in ["127.0.0.2", "169.254.169.253", "fd7a:115c:a1e0::52"] {
            assert!(!allows(&exact, ip), "{ip}");
        }
    }

    #[test]
    fn guarded_addresses_are_named() {
        for ip in [
            "127.0.0.1",
            "::ffff:169.254.169.254",
            "100.100.100.100",
            "fd7a:115c:a1e0::53",
            "64:ff9b:1::1",
        ] {
            assert!(is_guarded(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["100.101.1.1", "fd7a:115c:a1e0::54", "10.0.0.1", "1.1.1.1"] {
            assert!(!is_guarded(ip.parse().unwrap()), "{ip}");
        }
        assert_eq!(
            Cidr::host("10.1.2.3".parse().unwrap()).to_string(),
            "10.1.2.3/32"
        );
        assert_eq!(
            Cidr::host("fd00::1".parse().unwrap()).to_string(),
            "fd00::1/128"
        );
    }

    #[test]
    fn extra_ranges_change_every_clone_at_once() {
        let network = listed(&["10.0.0.0/8"]);
        let clone = network.clone();
        assert!(!allows(&clone, "100.64.0.1"));
        assert!(network.set_extra(vec!["100.64.0.0/10".parse().unwrap()]));
        assert!(allows(&clone, "100.64.0.1"));
        assert!(allows(&clone, "10.1.2.3"));
        assert_eq!(&*clone.extra(), &["100.64.0.0/10".parse::<Cidr>().unwrap()]);
        assert!(network.set_extra(Vec::new()));
        assert!(!allows(&clone, "100.64.0.1"));
        assert!(allows(&clone, "10.1.2.3"), "configured ranges stay");
        assert_eq!(network, clone);

        assert!(!Network::Public.set_extra(vec!["10.0.0.0/8".parse().unwrap()]));
        assert!(!allows(&Network::Public, "10.0.0.1"));
    }

    #[test]
    fn each_source_keeps_its_own_extra_ranges() {
        let network = listed(&["10.0.0.0/8"]);
        let clone = network.clone();
        let cidrs =
            |list: &[&str]| -> Vec<Cidr> { list.iter().map(|r| r.parse().unwrap()).collect() };
        assert!(network.set_extra_for("tailscale", cidrs(&["100.80.1.2/32"])));
        assert!(network.set_extra_for("twingate", cidrs(&["100.96.0.0/12", "100.80.1.2/32"])));
        assert!(allows(&clone, "100.80.1.2"));
        assert!(allows(&clone, "100.97.77.47"));
        // The union lists a range both sources hold once.
        assert_eq!(clone.extra().len(), 2);

        // One source's update leaves the other's ranges alone.
        assert!(network.set_extra_for("twingate", Vec::new()));
        assert!(!allows(&clone, "100.97.77.47"));
        assert!(allows(&clone, "100.80.1.2"), "tailscale's range stays");
        assert_eq!(
            &*clone.extra_for("tailscale"),
            cidrs(&["100.80.1.2/32"]).as_slice()
        );
        assert!(clone.extra_for("twingate").is_empty());

        assert!(network.set_extra_for("twingate", cidrs(&["100.96.0.0/12"])));
        assert!(network.set_extra_for("tailscale", Vec::new()));
        assert!(!allows(&clone, "100.80.1.2"));
        assert!(allows(&clone, "100.97.77.47"), "twingate's range stays");
        // The default source is a source like any other.
        assert!(network.set_extra(cidrs(&["192.168.1.0/24"])));
        assert!(allows(&clone, "192.168.1.9"));
        assert!(allows(&clone, "100.97.77.47"));
        assert!(network.set_extra(Vec::new()));
        assert!(!allows(&clone, "192.168.1.9"));
        assert!(allows(&clone, "10.1.2.3"), "configured ranges stay");

        assert!(!Network::Public.set_extra_for("twingate", cidrs(&["100.96.0.0/12"])));
        assert!(Network::Any.extra_for("twingate").is_empty());
    }

    #[test]
    fn a_range_without_a_hole_keeps_the_rest() {
        let cidr = |s: &str| s.parse::<Cidr>().unwrap();
        let shown =
            |ranges: Vec<Cidr>| -> Vec<String> { ranges.iter().map(ToString::to_string).collect() };
        assert_eq!(
            shown(cidr("172.16.0.0/12").without(&cidr("172.18.0.0/16"))),
            [
                "172.16.0.0/15",
                "172.19.0.0/16",
                "172.20.0.0/14",
                "172.24.0.0/13"
            ]
        );
        assert_eq!(
            shown(cidr("10.0.0.0/30").without(&cidr("10.0.0.3/32"))),
            ["10.0.0.0/31", "10.0.0.2/32"]
        );
        assert!(cidr("10.1.0.0/16").without(&cidr("10.0.0.0/8")).is_empty());
        assert_eq!(
            shown(cidr("10.1.0.0/16").without(&cidr("192.168.0.0/16"))),
            ["10.1.0.0/16"]
        );
        assert_eq!(
            shown(cidr("fd00::/8").without(&cidr("fd00::/9"))),
            ["fd80::/9"]
        );
        assert!(cidr("10.0.0.0/8").overlaps(&cidr("10.1.0.0/16")));
        assert!(cidr("10.1.0.0/16").overlaps(&cidr("10.0.0.0/8")));
        assert!(!cidr("10.1.0.0/16").overlaps(&cidr("10.2.0.0/16")));
    }

    #[test]
    fn ranges_inside_guarded_ones_are_named() {
        for range in [
            "169.254.0.0/16",
            "169.254.169.254/32",
            "100.95.0.251/32",
            "100.95.0.252/31",
            "100.100.100.0/24",
            "127.0.0.0/8",
            "fe80::/64",
            "fd7a:115c:a1e0::53/128",
        ] {
            assert!(is_guarded_range(&range.parse().unwrap()), "{range}");
        }
        for range in [
            "100.64.0.0/10",
            "100.96.0.0/12",
            "100.95.0.0/24",
            "10.0.0.0/8",
            "fd00::/8",
        ] {
            assert!(!is_guarded_range(&range.parse().unwrap()), "{range}");
        }
        // Twingate's resolvers stay guarded inside a broad range.
        let cgnat = listed(&["100.64.0.0/10"]);
        for ip in [
            "100.95.0.251",
            "100.95.0.252",
            "100.95.0.253",
            "100.95.0.254",
        ] {
            assert!(is_guarded(ip.parse().unwrap()), "{ip}");
            assert!(!allows(&cgnat, ip), "{ip}");
        }
        assert!(allows(&cgnat, "100.95.0.250"));
        assert!(allows(&cgnat, "100.95.0.255"));
    }

    #[test]
    fn ranges_are_built_as_they_parse() {
        let v4 = |s: &str| -> IpAddr { s.parse().unwrap() };
        assert_eq!(
            Cidr::new(v4("100.96.0.0"), 12),
            Ok("100.96.0.0/12".parse().unwrap())
        );
        assert_eq!(Cidr::new(v4("100.96.0.0"), 0), Err(CidrError::Length(32)));
        assert_eq!(Cidr::new(v4("100.96.0.0"), 33), Err(CidrError::Length(32)));
        assert!(matches!(
            Cidr::new(v4("100.96.0.1"), 12),
            Err(CidrError::HostBits(_))
        ));
        assert_eq!(Cidr::new(v4("::ffff:0:0"), 96), Err(CidrError::Embedded));
        let range = Cidr::new(v4("fd00::"), 8).unwrap();
        assert_eq!((range.addr(), range.prefix_len()), (v4("fd00::"), 8));
    }

    #[test]
    fn listed_networks_compare_by_ranges() {
        assert_eq!(listed(&["10.0.0.0/8"]), listed(&["10.0.0.0/8"]));
        assert_ne!(listed(&["10.0.0.0/8"]), listed(&["10.0.0.0/16"]));
        assert_ne!(listed(&[]), Network::Public);
        assert_eq!(Network::Public, Network::Public);
        assert_ne!(Network::Public, Network::Any);
    }

    #[test]
    fn ranges_parse_and_print() {
        for (input, shown) in [
            ("10.0.0.0/8", "10.0.0.0/8"),
            (" 192.168.1.0/24 ", "192.168.1.0/24"),
            ("10.1.2.3", "10.1.2.3/32"),
            ("fd7a:115c:a1e0::/48", "fd7a:115c:a1e0::/48"),
            ("FD7A:115C:A1E0:0::/48", "fd7a:115c:a1e0::/48"),
            ("fd00::1", "fd00::1/128"),
        ] {
            assert_eq!(input.parse::<Cidr>().unwrap().to_string(), shown, "{input}");
        }
        for (input, error) in [
            ("", CidrError::Format),
            ("10.0.0.0/", CidrError::Format),
            ("10.0.0.0/+8", CidrError::Format),
            ("10.0.0.0/8/8", CidrError::Format),
            ("0x7f.1/8", CidrError::Format),
            ("fe80::1%eth0", CidrError::Format),
            ("example.com/24", CidrError::Format),
            ("10.0.0.0/0", CidrError::Length(32)),
            ("10.0.0.0/33", CidrError::Length(32)),
            ("::/0", CidrError::Length(128)),
            ("fd00::/129", CidrError::Length(128)),
            ("10.0.0.0/999", CidrError::Length(32)),
        ] {
            assert_eq!(input.parse::<Cidr>(), Err(error), "{input}");
        }
        assert_eq!(
            "10.1.2.3/8".parse::<Cidr>(),
            Err(CidrError::HostBits("10.0.0.0/8".parse().unwrap()))
        );
        for input in [
            "::ffff:10.0.0.0/104",
            "::ffff:0:0/96",
            "64:ff9b::/96",
            "2002:a00::/24",
        ] {
            assert_eq!(input.parse::<Cidr>(), Err(CidrError::Embedded), "{input}");
        }
        for input in ["64:ff9b:1::/48", "64:ff9b:1:2::/64"] {
            assert_eq!(input.parse::<Cidr>(), Err(CidrError::Nat64Local), "{input}");
        }
    }

    #[test]
    fn any_allows_private() {
        let lo: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(Network::Any.allows(lo));
        assert!(!Network::Public.allows(lo));
    }
}

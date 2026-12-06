//! DNS resolution that applies the [`Network`] policy.
//!
//! Filtering the resolved addresses, rather than the host name, is what stops
//! DNS rebinding: the connection can only go to an address checked here.

use std::error::Error;
use std::fmt;
use std::net::SocketAddr;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};

use crate::network::Network;

/// Resolves with the system resolver and drops refused addresses.
#[derive(Debug, Clone, Copy)]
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
    fn resolve(&self, name: Name) -> Resolving {
        let network = self.network;
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|_| DnsFailed)?
                .collect();
            if addrs.is_empty() {
                return Err(DnsFailed.into());
            }
            let allowed: Vec<SocketAddr> = addrs
                .into_iter()
                .filter(|addr| network.allows(addr.ip()))
                .collect();
            if allowed.is_empty() {
                return Err(Blocked.into());
            }
            Ok(Box::new(allowed.into_iter()) as Addrs)
        })
    }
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

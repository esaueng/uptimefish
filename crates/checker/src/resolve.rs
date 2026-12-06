//! DNS resolution that applies the [`Network`] policy.
//!
//! Filtering the resolved addresses, rather than the host name, is what stops
//! DNS rebinding: the connection can only go to an address checked here.

use std::error::Error;
use std::fmt;
use std::net::SocketAddr;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use tokio::net::TcpStream;
use uptimeworker_core::Failure;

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
            let allowed = resolve_host(&host, 0, network).await.map_err(|e| match e {
                ResolveError::Dns => Box::new(DnsFailed) as Box<dyn Error + Send + Sync>,
                ResolveError::Blocked => Box::new(Blocked),
            })?;
            Ok(Box::new(allowed.into_iter()) as Addrs)
        })
    }
}

enum ResolveError {
    Dns,
    Blocked,
}

async fn resolve_host(
    host: &str,
    port: u16,
    network: Network,
) -> Result<Vec<SocketAddr>, ResolveError> {
    // The tuple form uses an IP literal directly and resolves only names.
    let mut addrs: Vec<_> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| ResolveError::Dns)?
        .collect();
    if addrs.is_empty() {
        return Err(ResolveError::Dns);
    }
    addrs.retain(|addr| network.allows(addr.ip()));
    if addrs.is_empty() {
        return Err(ResolveError::Blocked);
    }
    Ok(addrs)
}

/// Connects using only the socket addresses the policy just approved.
pub(crate) async fn connect(host: &str, port: u16, network: Network) -> Result<TcpStream, Failure> {
    let addrs = resolve_host(host, port, network)
        .await
        .map_err(|e| match e {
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

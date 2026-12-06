//! Queries the node's recursive resolver and compares the DNS answer section.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use hickory_resolver::config::{NameServerConfig, ResolverOpts};
use hickory_resolver::net::runtime::TokioRuntimeProvider;
use hickory_resolver::net::xfer::{DnsHandle, FirstAnswer};
use hickory_resolver::net::{NetError, RetryDnsHandle};
use hickory_resolver::proto::op::{DnsRequestOptions, Query, ResponseCode};
use hickory_resolver::proto::rr::{DNSClass, Name, RData, RecordType};
use hickory_resolver::{NameServerPool, PoolContext, TlsConfig, system_conf};
use uptimeworker_core::{DnsCheck, DnsRecordType, Failure};

pub(crate) type Resolver = RetryDnsHandle<NameServerPool<TokioRuntimeProvider>>;

#[derive(Debug, thiserror::Error)]
pub(crate) enum ResolverError {
    #[error("could not read the system DNS configuration")]
    SystemConfig,
    #[error("the system DNS configuration lists no name servers")]
    NoNameServers,
    #[error("the configured DNS upstream port must be nonzero")]
    InvalidPort,
    #[error("the configured DNS upstream cannot use an IPv6 zone index")]
    ScopedAddress,
    #[error("could not initialize TLS for the DNS resolver")]
    Tls(#[source] NetError),
}

pub(crate) fn resolver(upstream: Option<SocketAddr>) -> Result<Resolver, ResolverError> {
    let (servers, options) = match upstream {
        Some(addr) => {
            if addr.port() == 0 {
                return Err(ResolverError::InvalidPort);
            }
            // Hickory's nameserver addresses cannot carry an IPv6 zone index.
            if matches!(addr, SocketAddr::V6(addr) if addr.scope_id() != 0) {
                return Err(ResolverError::ScopedAddress);
            }
            let mut server = NameServerConfig::udp_and_tcp(addr.ip());
            for connection in &mut server.connections {
                connection.port = addr.port();
            }
            (vec![server], ResolverOpts::default())
        }
        None => {
            let (config, options) =
                system_conf::read_system_conf().map_err(|_| ResolverError::SystemConfig)?;
            let (_, _, servers) = config.into_parts();
            if servers.is_empty() {
                return Err(ResolverError::NoNameServers);
            }
            (servers, options)
        }
    };
    let attempts = options.attempts;
    let context = PoolContext::new(options, TlsConfig::new().map_err(ResolverError::Tls)?);
    let pool =
        NameServerPool::from_config(servers, Arc::new(context), TokioRuntimeProvider::default());
    Ok(RetryDnsHandle::new(pool, attempts))
}

pub(crate) async fn check(resolver: Option<&Resolver>, check: &DnsCheck) -> Result<(), Failure> {
    let resolver = resolver.ok_or(Failure::Dns)?;
    let mut name = Name::from_ascii(&check.name).map_err(|_| Failure::Dns)?;
    // Monitor names are absolute, even if entered without a trailing dot.
    name.set_fqdn(true);
    let record_type = match check.record_type {
        DnsRecordType::A => RecordType::A,
        DnsRecordType::Aaaa => RecordType::AAAA,
        DnsRecordType::Cname => RecordType::CNAME,
        DnsRecordType::Mx => RecordType::MX,
        DnsRecordType::Txt => RecordType::TXT,
        DnsRecordType::Ns => RecordType::NS,
    };
    let query = Query::query(name.clone(), record_type);
    let message = resolver
        .lookup(query, DnsRequestOptions::default())
        .first_answer()
        .await
        .map_err(|error| {
            if error.is_no_records_found() {
                Failure::DnsMismatch
            } else {
                Failure::Dns
            }
        })?;
    match message.response_code {
        ResponseCode::NoError if !message.truncation => {}
        // A CNAME query can still have an answer when its target is NXDOMAIN.
        ResponseCode::NXDomain if record_type == RecordType::CNAME && !message.truncation => {}
        ResponseCode::NXDomain => return Err(Failure::DnsMismatch),
        _ => return Err(Failure::Dns),
    }
    let mut answers = message.answers.iter().filter(|record| {
        record.dns_class == DNSClass::IN
            && record.record_type() == record_type
            && (record_type != RecordType::CNAME || record.name == name)
    });
    let matched = if check.expected_values.is_empty() {
        answers.next().is_some()
    } else {
        check.expected_values.iter().all(|expected| {
            answers
                .clone()
                .any(|record| matches_value(&record.data, expected))
        })
    };
    if matched {
        Ok(())
    } else {
        Err(Failure::DnsMismatch)
    }
}

fn matches_value(answer: &RData, expected: &str) -> bool {
    match answer {
        RData::A(addr) => expected.parse::<Ipv4Addr>() == Ok(addr.0),
        RData::AAAA(addr) => expected.parse::<Ipv6Addr>() == Ok(addr.0),
        RData::CNAME(name) => matches_name(&name.0, expected),
        RData::NS(name) => matches_name(&name.0, expected),
        RData::MX(mx) => {
            let mut fields = expected.split_ascii_whitespace();
            matches!(
                (fields.next(), fields.next(), fields.next()),
                (Some(preference), Some(exchange), None)
                    if preference.parse::<u16>() == Ok(mx.preference)
                        && matches_name(&mx.exchange, exchange)
            )
        }
        RData::TXT(txt) => txt
            .txt_data
            .iter()
            .flat_map(|part| part.iter().copied())
            .eq(expected.bytes()),
        _ => false,
    }
}

fn matches_name(answer: &Name, expected: &str) -> bool {
    Name::from_ascii(expected).is_ok_and(|mut name| {
        name.set_fqdn(true);
        name == *answer
    })
}

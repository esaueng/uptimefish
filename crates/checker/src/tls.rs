//! Verifies a fresh TLS connection and measures the leaf's remaining lifetime.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustls::client::Resumption;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use tokio_rustls::TlsConnector;
use uptimeworker_core::{Failure, TlsCheck};
use x509_parser::parse_x509_certificate;

use crate::network::Network;
use crate::resolve::connect;

const SECS_PER_DAY: u64 = 24 * 60 * 60;

pub(crate) fn connector() -> Result<TlsConnector, rustls::Error> {
    connector_with_roots(RootCertStore::from_iter(
        webpki_roots::TLS_SERVER_ROOTS.iter().cloned(),
    ))
}

fn connector_with_roots(roots: RootCertStore) -> Result<TlsConnector, rustls::Error> {
    let mut config = ClientConfig::builder_with_provider(Arc::new(crate::crypto::provider()))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    // Always verify the certificate the server presents on this check.
    config.resumption = Resumption::disabled();
    Ok(TlsConnector::from(Arc::new(config)))
}

pub(crate) async fn check(
    tls: &TlsConnector,
    check: &TlsCheck,
    network: Network,
) -> Result<(u32, bool), Failure> {
    let stream = connect(&check.host, check.port, network).await?;
    let name = check.sni.as_deref().unwrap_or(&check.host);
    let name = ServerName::try_from(name.to_owned()).map_err(|_| Failure::Tls)?;
    let stream = tls.connect(name, stream).await.map_err(|_| Failure::Tls)?;
    let leaf = stream
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|certs| certs.first())
        .ok_or(Failure::Tls)?;
    let (_, certificate) = parse_x509_certificate(leaf.as_ref()).map_err(|_| Failure::Tls)?;
    let not_after = certificate.validity().not_after.timestamp();
    let not_after = Duration::from_secs(u64::try_from(not_after).map_err(|_| Failure::Tls)?);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Failure::Tls)?;
    let remaining = not_after.checked_sub(now).ok_or(Failure::Tls)?;
    let days = u32::try_from(remaining.as_secs() / SECS_PER_DAY).map_err(|_| Failure::Tls)?;
    let minimum = Duration::from_secs(u64::from(check.min_days_remaining) * SECS_PER_DAY);
    Ok((days, remaining <= minimum))
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use rcgen::{BasicConstraints, CertificateParams, IsCa, Issuer, KeyPair};
    use rustls::ServerConfig;
    use rustls::crypto::aws_lc_rs;
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use time::OffsetDateTime;
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;
    use uptimeworker_core::{Check, Interval, LocationId, Monitor, MonitorId, Outcome, Timestamp};

    use super::*;
    use crate::{Checker, Config};

    fn monitor(port: u16, sni: Option<&str>, min_days_remaining: u32) -> Monitor {
        Monitor {
            id: MonitorId(1),
            name: "TLS test".into(),
            check: Check::Tls(TlsCheck {
                host: "127.0.0.1".into(),
                port,
                sni: sni.map(str::to_owned),
                min_days_remaining,
            }),
            interval: Interval::MIN,
            timeout: Duration::from_secs(3),
            failure_threshold: NonZeroU32::MIN,
            paused: false,
        }
    }

    fn certificate(not_after: OffsetDateTime) -> (RootCertStore, TlsAcceptor) {
        let mut root = CertificateParams::default();
        root.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let root_key = KeyPair::generate().unwrap();
        let ca = root.self_signed(&root_key).unwrap();
        let issuer = Issuer::new(root, root_key);

        let mut leaf =
            CertificateParams::new(vec!["service.test".into(), "127.0.0.1".into()]).unwrap();
        leaf.not_after = not_after;
        let leaf_key = KeyPair::generate().unwrap();
        let leaf = leaf.signed_by(&leaf_key, &issuer).unwrap();
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));
        let server = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![leaf.der().clone()], key)
            .unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(ca.der().clone()).unwrap();
        (roots, TlsAcceptor::from(Arc::new(server)))
    }

    #[tokio::test]
    async fn verifies_the_chain_and_name_and_reports_the_leaf_expiry() {
        let now = OffsetDateTime::now_utc();
        for (expires_in_hours, sni, minimum, use_test_root, failure, days) in [
            (60, Some("service.test"), 2, true, None, Some(2)),
            (60, None, 2, true, None, Some(2)),
            (
                60,
                Some("service.test"),
                3,
                true,
                Some(Failure::TlsExpiringSoon),
                Some(2),
            ),
            (-24, Some("service.test"), 0, true, Some(Failure::Tls), None),
            (60, Some("wrong.test"), 0, true, Some(Failure::Tls), None),
            (60, Some("service.test"), 0, false, Some(Failure::Tls), None),
        ] {
            let (roots, acceptor) = certificate(now + time::Duration::hours(expires_in_hours));
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let mut checker = Checker::new(Config::new(LocationId(1), Network::Any)).unwrap();
            if use_test_root {
                checker.tls = connector_with_roots(roots).unwrap();
            }
            let monitor = monitor(port, sni, minimum);
            assert_eq!(monitor.validate(), Ok(()));
            let result = checker.check(&monitor, Timestamp::EPOCH);
            let server = async {
                let (stream, _) = listener.accept().await.unwrap();
                acceptor.accept(stream).await
            };
            let (result, stream) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(result, server)
            })
            .await
            .unwrap();
            assert_eq!(result.outcome.failure(), failure);
            assert_eq!(result.tls_days_remaining, days);
            if let Some(days) = days {
                assert_eq!(stream.unwrap().get_ref().1.server_name(), sni);
                if failure.is_none() {
                    assert_eq!(result.outcome, Outcome::Up { status: None });
                }
                let json = serde_json::to_value(result).unwrap();
                assert_eq!(json["tls_days_remaining"], days);
            }
        }
    }

    #[tokio::test]
    async fn the_monitor_timeout_covers_a_stalled_tls_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut monitor = monitor(
            listener.local_addr().unwrap().port(),
            Some("service.test"),
            0,
        );
        monitor.timeout = Duration::from_secs(1);
        let checker = Checker::new(Config::new(LocationId(1), Network::Any)).unwrap();
        // Hold the accepted socket open in the completed accept branch while
        // the checker waits for a TLS response.
        let (result, accepted) = tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(checker.check(&monitor, Timestamp::EPOCH), listener.accept())
        })
        .await
        .unwrap();
        assert!(accepted.is_ok());
        assert_eq!(result.outcome.failure(), Some(Failure::Timeout));
        assert_eq!(result.tls_days_remaining, None);
    }
}

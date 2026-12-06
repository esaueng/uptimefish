//! HTTPS checks against a local server with a self-signed certificate, which
//! passes only when that certificate is trusted through
//! `Config::extra_root_certs`.

use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::PrivatePkcs8KeyDer;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use uptimeworker_checker::{Checker, Config, Network};
use uptimeworker_core::{
    Check, Failure, HttpCheck, Interval, LocationId, Monitor, MonitorId, Outcome, Timestamp,
};
use url::Url;

/// Serves `200 OK` over TLS on 127.0.0.1 and returns its address and the
/// DER certificate it presents.
async fn serve_tls() -> (SocketAddr, Vec<u8>) {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(vec!["127.0.0.1".to_owned()]).unwrap();
    let key = PrivatePkcs8KeyDer::from(signing_key.serialize_der());
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert.der().clone()], key.into())
    .unwrap();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let (socket, _) = listener.accept().await.unwrap();
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(mut tls) = acceptor.accept(socket).await else {
                    return;
                };
                let mut buf = [0u8; 4096];
                let _ = tls.read(&mut buf).await;
                let _ = tls
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await;
                let _ = tls.shutdown().await;
            });
        }
    });
    (addr, cert.der().to_vec())
}

fn monitor(addr: SocketAddr) -> Monitor {
    Monitor {
        id: MonitorId(1),
        name: "tls".into(),
        check: Check::Http(HttpCheck::get(
            Url::parse(&format!("https://{addr}/")).unwrap(),
        )),
        interval: Interval::from_secs(60).unwrap(),
        timeout: Duration::from_secs(5),
        failure_threshold: NonZeroU32::MIN,
        paused: false,
    }
}

#[tokio::test]
async fn a_self_signed_target_passes_only_when_its_certificate_is_trusted() {
    let (addr, cert) = serve_tls().await;
    let now = Timestamp::from_unix_millis(0);

    let default = Checker::new(Config::new(LocationId(1), Network::Any)).unwrap();
    let result = default.check(&monitor(addr), now).await;
    assert!(
        matches!(
            result.outcome,
            Outcome::Down {
                failure: Failure::Tls
            }
        ),
        "{:?}",
        result.outcome
    );

    let mut config = Config::new(LocationId(1), Network::Any);
    config.extra_root_certs = vec![cert];
    let trusting = Checker::new(config).unwrap();
    let result = trusting.check(&monitor(addr), now).await;
    assert_eq!(
        result.outcome,
        Outcome::Up { status: Some(200) },
        "{:?}",
        result.outcome
    );
}

#[test]
fn an_invalid_extra_root_certificate_is_a_build_error() {
    let mut config = Config::new(LocationId(1), Network::Any);
    config.extra_root_certs = vec![b"not a certificate".to_vec()];
    assert!(Checker::new(config).is_err());
}

#[tokio::test]
async fn a_cached_chain_does_not_vouch_for_another_certificate() {
    let (trusted_addr, cert) = serve_tls().await;
    // Same host name (127.0.0.1), but a certificate nobody trusts.
    let (untrusted_addr, _) = serve_tls().await;
    let now = Timestamp::from_unix_millis(0);

    let mut config = Config::new(LocationId(1), Network::Any);
    config.extra_root_certs = vec![cert];
    let checker = Checker::new(config).unwrap();
    for _ in 0..3 {
        let result = checker.check(&monitor(trusted_addr), now).await;
        assert_eq!(result.outcome, Outcome::Up { status: Some(200) });
        let result = checker.check(&monitor(untrusted_addr), now).await;
        assert!(
            matches!(
                result.outcome,
                Outcome::Down {
                    failure: Failure::Tls
                }
            ),
            "{:?}",
            result.outcome
        );
    }
}

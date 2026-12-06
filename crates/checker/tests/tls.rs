//! HTTPS checks against a local server with a self-signed certificate, which
//! passes only when that certificate is trusted through
//! `Config::extra_root_certs`.

mod common;

use common::{monitor, serve_tls};
use uptimeworker_checker::{Checker, Config, Network};
use uptimeworker_core::{Failure, LocationId, Outcome, Timestamp};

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
    assert_eq!(
        checker.caches_verified_chains(),
        cfg!(all(
            unix,
            not(target_os = "android"),
            not(target_vendor = "apple")
        ))
    );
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

#[tokio::test]
async fn every_check_verifies_the_certificate_in_a_full_handshake() {
    // A resumed session skips the certificate, so a check would not see
    // one that changed or expired since. Both TLS 1.3 tickets and TLS 1.2
    // session IDs.
    for version in [&rustls::version::TLS13, &rustls::version::TLS12] {
        let (addr, cert, kinds) = common::serve_tls_resumable(version).await;
        let now = Timestamp::from_unix_millis(0);
        let mut config = Config::new(LocationId(1), Network::Any);
        config.extra_root_certs = vec![cert];
        let checker = Checker::new(config).unwrap();
        for _ in 0..3 {
            let result = checker.check(&monitor(addr), now).await;
            assert_eq!(result.outcome, Outcome::Up { status: Some(200) });
        }
        assert_eq!(
            *kinds.lock().unwrap(),
            vec![rustls::HandshakeKind::Full; 3],
            "a check resumed a {version:?} session"
        );
    }
}

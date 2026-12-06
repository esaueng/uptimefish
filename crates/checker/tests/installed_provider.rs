//! A crypto provider the process installed decides every chain, even one that
//! passed before: its verdicts may change at run time, so they are never
//! cached. In a test binary of its own, since installing a provider is
//! process-wide.
//!
//! Only where the checker could cache at all: elsewhere the operating system
//! verifies chains, not the provider's algorithms.
#![cfg(all(unix, not(target_os = "android"), not(target_vendor = "apple")))]

mod common;

use std::sync::atomic::{AtomicBool, Ordering};

use rustls::pki_types::{AlgorithmIdentifier, InvalidSignature, SignatureVerificationAlgorithm};
use uptimeworker_checker::{Checker, Config, Network};
use uptimeworker_core::{Failure, LocationId, Outcome, Timestamp};

/// Set to reject every certificate signature, as a reloaded issuer denylist
/// would.
static DENY: AtomicBool = AtomicBool::new(false);

#[derive(Debug)]
struct Deniable(&'static dyn SignatureVerificationAlgorithm);

impl SignatureVerificationAlgorithm for Deniable {
    fn verify_signature(
        &self,
        public_key: &[u8],
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), InvalidSignature> {
        if DENY.load(Ordering::SeqCst) {
            return Err(InvalidSignature);
        }
        self.0.verify_signature(public_key, message, signature)
    }

    fn public_key_alg_id(&self) -> AlgorithmIdentifier {
        self.0.public_key_alg_id()
    }

    fn signature_alg_id(&self) -> AlgorithmIdentifier {
        self.0.signature_alg_id()
    }

    fn fips(&self) -> bool {
        self.0.fips()
    }
}

/// The default provider, but certificate signatures (not the handshake's)
/// go through [`Deniable`].
fn install_deniable_provider() {
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    let all: Vec<&'static dyn SignatureVerificationAlgorithm> = provider
        .signature_verification_algorithms
        .all
        .iter()
        .map(|alg| &*Box::leak(Box::new(Deniable(*alg))) as &dyn SignatureVerificationAlgorithm)
        .collect();
    provider.signature_verification_algorithms.all = Box::leak(all.into_boxed_slice());
    provider.install_default().unwrap();
}

#[tokio::test]
async fn a_chain_the_installed_provider_now_rejects_fails() {
    install_deniable_provider();
    let (addr, cert) = common::serve_tls().await;
    let now = Timestamp::from_unix_millis(0);
    let mut config = Config::new(LocationId(1), Network::Any);
    config.extra_root_certs = vec![cert];
    let checker = Checker::new(config).unwrap();
    assert!(!checker.caches_verified_chains());

    let result = checker.check(&common::monitor(addr), now).await;
    assert_eq!(result.outcome, Outcome::Up { status: Some(200) });

    DENY.store(true, Ordering::SeqCst);
    let result = checker.check(&common::monitor(addr), now).await;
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

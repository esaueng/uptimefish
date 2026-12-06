//! The checker's own rustls crypto provider.

use rustls::CipherSuite;
use rustls::crypto::{CryptoProvider, aws_lc_rs};

/// aws-lc-rs with its usual cipher suites and key exchange groups, but the
/// suites that use SHA-256 offered before those that use SHA-384.
///
/// Servers that honor the client's order then pick AES-128-GCM with SHA-256.
/// The TLS 1.3 key schedule hashes with the suite's hash on every handshake,
/// and ARM servers without SHA-512 instructions (such as Neoverse-N1 nodes)
/// compute SHA-384 in software: on a CAX11 checking 1,000 sites a second it
/// took about 6% of the checker's CPU. AES-128-GCM is also the first choice
/// of Mozilla's "modern" TLS configuration.
pub(crate) fn provider() -> CryptoProvider {
    let mut provider = aws_lc_rs::default_provider();
    // Stable: otherwise the default order is kept.
    provider
        .cipher_suites
        .sort_by_key(|suite| rank(suite.suite()));
    provider
}

fn rank(suite: CipherSuite) -> u8 {
    match suite {
        CipherSuite::TLS13_AES_128_GCM_SHA256
        | CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256
        | CipherSuite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256 => 0,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use rustls::SupportedCipherSuite;

    use super::*;

    fn suites(provider: &CryptoProvider) -> Vec<CipherSuite> {
        provider
            .cipher_suites
            .iter()
            .map(SupportedCipherSuite::suite)
            .collect()
    }

    #[test]
    fn sha256_suites_come_first_and_none_are_added_or_dropped() {
        let ours = suites(&provider());
        let default = suites(&aws_lc_rs::default_provider());
        let mut a = ours.clone();
        let mut b = default.clone();
        a.sort_by_key(|s| u16::from(*s));
        b.sort_by_key(|s| u16::from(*s));
        assert_eq!(a, b, "same suites as the default provider");

        let first_tls13 = provider()
            .cipher_suites
            .iter()
            .find(|s| s.tls13().is_some())
            .map(|s| s.suite());
        assert_eq!(first_tls13, Some(CipherSuite::TLS13_AES_128_GCM_SHA256));
        // Both TLS 1.2 AES-128-GCM suites, ECDSA and RSA, lead the TLS 1.2
        // suites, so a server of either key type picks one.
        let tls12: Vec<CipherSuite> = provider()
            .cipher_suites
            .iter()
            .filter(|s| s.tls13().is_none())
            .map(|s| s.suite())
            .collect();
        let mut leading = tls12[..2].to_vec();
        leading.sort_by_key(|s| u16::from(*s));
        let mut expected = vec![
            CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256,
            CipherSuite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
        ];
        expected.sort_by_key(|s| u16::from(*s));
        assert_eq!(leading, expected, "{tls12:?}");
        assert_eq!(
            provider().kx_groups.len(),
            aws_lc_rs::default_provider().kx_groups.len()
        );
    }

    /// A server that follows the client's order, as rustls and OpenSSL do by
    /// default, settles on AES-128-GCM with SHA-256.
    #[test]
    fn a_server_honoring_client_order_picks_aes_128_gcm_sha256() {
        use std::sync::Arc;

        use rustls::pki_types::{PrivatePkcs8KeyDer, ServerName};
        use rustls::{
            ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection,
        };

        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec!["site.test".to_owned()]).unwrap();
        let server = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
            )
            .unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(cert.der().clone()).unwrap();
        let client = ClientConfig::builder_with_provider(Arc::new(provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();

        let mut client =
            ClientConnection::new(Arc::new(client), ServerName::try_from("site.test").unwrap())
                .unwrap();
        let mut server = ServerConnection::new(Arc::new(server)).unwrap();
        while client.is_handshaking() || server.is_handshaking() {
            let mut buf = Vec::new();
            client.write_tls(&mut buf).unwrap();
            server.read_tls(&mut buf.as_slice()).unwrap();
            server.process_new_packets().unwrap();
            let mut buf = Vec::new();
            server.write_tls(&mut buf).unwrap();
            client.read_tls(&mut buf.as_slice()).unwrap();
            client.process_new_packets().unwrap();
        }
        assert_eq!(
            client.negotiated_cipher_suite().map(|s| s.suite()),
            Some(CipherSuite::TLS13_AES_128_GCM_SHA256)
        );
    }
}

//! A minimal HTTP/1.1 target: answers every request with a small 200 and
//! closes the connection, as the checker opens a fresh one per check.
//!
//! It can wait before answering, to stand in for a real site's response
//! time, and can speak TLS with a fresh certificate chain (see [`Chain`]),
//! so every check pays for a handshake as it would against an HTTPS site.
//! The TLS server
//! keeps no sessions and sends no tickets, so every handshake is a full
//! one, as for a node checking many distinct hosts (the checker's session
//! cache holds far fewer names than a node has monitors).

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rcgen::{
    BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair, KeyUsagePurpose, RsaKeySize,
};
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

const RESPONSE: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 15\r\nConnection: close\r\n\r\n{\"status\":\"ok\"}";

/// How the mock answers.
#[derive(Clone, Default)]
pub struct Options {
    /// Wait between reading the request and answering.
    pub delay: Duration,
    /// Serve TLS with this configuration instead of plain HTTP.
    pub tls: Option<Arc<rustls::ServerConfig>>,
}

/// The certificate chain the mock presents. The checker verifies one
/// signature per link it has to walk, plus the server's handshake signature,
/// so the chain decides much of a check's CPU cost.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Chain {
    /// A P-256 leaf under a P-384 intermediate and a P-384 root, shaped like
    /// Let's Encrypt's ECDSA chain. Three signatures per handshake.
    Ecdsa,
    /// A 2048-bit RSA leaf under a 2048-bit RSA intermediate and a 4096-bit
    /// RSA root, shaped like Let's Encrypt's RSA chain.
    Rsa,
    /// One self-signed P-256 certificate, trusted directly: one signature.
    SelfP256,
    /// One self-signed P-384 certificate (rcgen's default key type).
    SelfP384,
}

impl Chain {
    pub const NAMES: &str = "ecdsa, rsa, self-p256 or self-p384";

    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "ecdsa" => Self::Ecdsa,
            "rsa" => Self::Rsa,
            "self-p256" => Self::SelfP256,
            "self-p384" => Self::SelfP384,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Ecdsa => "ecdsa",
            Self::Rsa => "rsa",
            Self::SelfP256 => "self-p256",
            Self::SelfP384 => "self-p384",
        }
    }
}

#[derive(Clone, Copy)]
enum Key {
    P256,
    P384,
    Rsa2048,
    Rsa4096,
}

fn key(kind: Key) -> Result<KeyPair, String> {
    match kind {
        Key::P256 => KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256),
        Key::P384 => KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384),
        Key::Rsa2048 => KeyPair::generate_rsa_for(&rcgen::PKCS_RSA_SHA256, RsaKeySize::_2048),
        Key::Rsa4096 => KeyPair::generate_rsa_for(&rcgen::PKCS_RSA_SHA256, RsaKeySize::_4096),
    }
    .map_err(|e| e.to_string())
}

fn ca_params(name: &str, path_len: Option<u8>) -> CertificateParams {
    let mut params = CertificateParams::default();
    params.distinguished_name.push(DnType::CommonName, name);
    params.is_ca = IsCa::Ca(match path_len {
        Some(n) => BasicConstraints::Constrained(n),
        None => BasicConstraints::Unconstrained,
    });
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params
}

/// A TLS configuration presenting a fresh `chain` for `names` (DNS names or
/// IP addresses), and the root certificate in DER, for the checker to
/// trust. Session resumption is off.
pub fn tls_config(
    chain: Chain,
    names: Vec<String>,
) -> Result<(Arc<rustls::ServerConfig>, Vec<u8>), String> {
    let leaf_params = CertificateParams::new(names).map_err(|e| e.to_string())?;
    let (certs, leaf_key, root): (Vec<CertificateDer<'static>>, KeyPair, Vec<u8>) = match chain {
        Chain::SelfP256 | Chain::SelfP384 => {
            let leaf_key = key(if chain == Chain::SelfP256 {
                Key::P256
            } else {
                Key::P384
            })?;
            let cert = leaf_params
                .self_signed(&leaf_key)
                .map_err(|e| e.to_string())?;
            let der = cert.der().clone();
            (vec![der.clone()], leaf_key, der.to_vec())
        }
        Chain::Ecdsa | Chain::Rsa => {
            let (root_kind, inter_kind, leaf_kind) = if chain == Chain::Ecdsa {
                (Key::P384, Key::P384, Key::P256)
            } else {
                (Key::Rsa4096, Key::Rsa2048, Key::Rsa2048)
            };
            let root_params = ca_params("UptimeWorker bench root", None);
            let root_key = key(root_kind)?;
            let root = root_params
                .self_signed(&root_key)
                .map_err(|e| e.to_string())?;
            let root_issuer = Issuer::new(root_params, root_key);
            let inter_params = ca_params("UptimeWorker bench intermediate", Some(0));
            let inter_key = key(inter_kind)?;
            let inter = inter_params
                .signed_by(&inter_key, &root_issuer)
                .map_err(|e| e.to_string())?;
            let inter_issuer = Issuer::new(inter_params, inter_key);
            let leaf_key = key(leaf_kind)?;
            let leaf = leaf_params
                .signed_by(&leaf_key, &inter_issuer)
                .map_err(|e| e.to_string())?;
            (
                vec![leaf.der().clone(), inter.der().clone()],
                leaf_key,
                root.der().to_vec(),
            )
        }
    };
    let key = PrivatePkcs8KeyDer::from(leaf_key.serialize_der());
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| e.to_string())?
    .with_no_client_auth()
    .with_single_cert(certs, key.into())
    .map_err(|e| e.to_string())?;
    // Resumed handshakes skip certificate verification and most of the key
    // exchange, which would flatter the result against one repeated host.
    config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    Ok((Arc::new(config), root))
}

/// Binds `addr` and serves until the runtime stops.
pub async fn serve(addr: SocketAddr, options: Options) -> io::Result<SocketAddr> {
    let listener = TcpListener::bind(addr).await?;
    let local = listener.local_addr()?;
    let acceptor = options.tls.map(TlsAcceptor::from);
    let delay = options.delay;
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((socket, _)) => match acceptor.clone() {
                    // The handshake runs in the connection's own task, so a
                    // slow client does not hold up the accept loop.
                    Some(acceptor) => {
                        tokio::spawn(async move {
                            if let Ok(tls) = acceptor.accept(socket).await {
                                answer(tls, delay).await;
                            }
                        });
                    }
                    None => {
                        tokio::spawn(answer(socket, delay));
                    }
                },
                // Out of file descriptors and similar: keep serving.
                Err(_) => tokio::task::yield_now().await,
            }
        }
    });
    Ok(local)
}

async fn answer(mut socket: impl AsyncRead + AsyncWrite + Unpin, delay: Duration) {
    let mut head = Vec::with_capacity(512);
    let mut buf = [0u8; 1024];
    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
        match socket.read(&mut buf).await {
            Ok(0) | Err(_) => return,
            Ok(n) => head.extend_from_slice(&buf[..n]),
        }
        if head.len() > 16 * 1024 {
            return;
        }
    }
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    let _ = socket.write_all(RESPONSE).await;
    let _ = socket.shutdown().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::HandshakeKind;
    use rustls::pki_types::{CertificateDer, ServerName};
    use tokio::net::TcpStream;
    use tokio_rustls::TlsConnector;

    #[tokio::test]
    async fn every_tls_handshake_is_a_full_one() {
        let (config, der) = tls_config(Chain::Ecdsa, vec!["127.0.0.1".into()]).unwrap();
        let options = Options {
            delay: Duration::ZERO,
            tls: Some(config),
        };
        let addr = serve("127.0.0.1:0".parse().unwrap(), options)
            .await
            .unwrap();

        // TLS 1.3 would resume with tickets, TLS 1.2 with session IDs too.
        for version in [&rustls::version::TLS13, &rustls::version::TLS12] {
            let mut roots = rustls::RootCertStore::empty();
            roots.add(CertificateDer::from(der.clone())).unwrap();
            let client = rustls::ClientConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_protocol_versions(&[version])
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
            // One client config, so its session cache would offer resumption.
            let connector = TlsConnector::from(Arc::new(client));
            let name = ServerName::try_from("127.0.0.1").unwrap();
            for _ in 0..3 {
                let tcp = TcpStream::connect(addr).await.unwrap();
                let mut tls = connector.connect(name.clone(), tcp).await.unwrap();
                tls.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n\r\n")
                    .await
                    .unwrap();
                let mut body = Vec::new();
                // Reading to the end also takes in any tickets the server sent.
                let _ = tls.read_to_end(&mut body).await;
                assert!(body.starts_with(b"HTTP/1.1 200 OK"));
                let conn = tls.get_ref().1;
                assert_eq!(conn.protocol_version(), Some(version.version));
                assert_eq!(conn.handshake_kind(), Some(HandshakeKind::Full));
                // The leaf and its intermediate; the root is the trust anchor.
                assert_eq!(conn.peer_certificates().map(<[_]>::len), Some(2));
            }
        }
    }
}

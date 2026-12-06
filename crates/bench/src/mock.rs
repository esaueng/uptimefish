//! A minimal HTTP/1.1 target: answers every request with a small 200 and
//! closes the connection, as the checker opens a fresh one per check.
//!
//! It can wait before answering, to stand in for a real site's response
//! time, and can speak TLS with a self-signed certificate, so every check
//! pays for a handshake as it would against an HTTPS site. The TLS server
//! keeps no sessions and sends no tickets, so every handshake is a full
//! one, as for a node checking many distinct hosts (the checker's session
//! cache holds far fewer names than a node has monitors).

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::PrivatePkcs8KeyDer;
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

/// A TLS configuration with a fresh self-signed ECDSA P-256 certificate for
/// `names` (DNS names or IP addresses), and that certificate in DER, for
/// the checker to trust. Session resumption is off.
pub fn self_signed(names: Vec<String>) -> Result<(Arc<rustls::ServerConfig>, Vec<u8>), String> {
    let rcgen::CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed(names).map_err(|e| e.to_string())?;
    let key = PrivatePkcs8KeyDer::from(signing_key.serialize_der());
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| e.to_string())?
    .with_no_client_auth()
    .with_single_cert(vec![cert.der().clone()], key.into())
    .map_err(|e| e.to_string())?;
    // Resumed handshakes skip certificate verification and most of the key
    // exchange, which would flatter the result against one repeated host.
    config.session_storage = Arc::new(rustls::server::NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    Ok((Arc::new(config), cert.der().to_vec()))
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
        let (config, der) = self_signed(vec!["127.0.0.1".into()]).unwrap();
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
            }
        }
    }
}

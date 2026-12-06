//! Remembers certificate chains that already verified, so repeat checks of
//! the same site skip re-checking the chain's signatures.
//!
//! A chain check is the costliest step of an HTTPS check: on a hosted node,
//! P-384 signatures alone took about 40% of the CPU. Its result depends only
//! on the certificates presented, the host name, the trusted roots and the
//! time. So a success is cached under a SHA-256 of the name and the exact
//! certificate bytes, and reused only while the time still falls inside every
//! presented certificate's validity window, for at most [`MAX_AGE`].
//!
//! The server's handshake signature, which proves it holds the certificate's
//! private key, is still verified on every connection. A changed certificate
//! misses the cache, and an expired one fails the window and is verified
//! again, so it fails as before.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, DistinguishedName, Error, SignatureScheme};
use sha2::{Digest, Sha256};
use x509_parser::parse_x509_certificate;

/// Longest a verified chain is reused before it is checked in full again.
pub(crate) const MAX_AGE: Duration = Duration::from_secs(3600);

/// Most chains remembered; about 100 bytes each.
const MAX_ENTRIES: usize = 100_000;

/// When a cached success may be reused: seconds since the Unix epoch.
#[derive(Debug, Clone, Copy)]
struct Window {
    from: u64,
    until: u64,
}

/// Wraps a verifier and caches its successful chain checks.
#[derive(Debug)]
pub(crate) struct CachingVerifier {
    inner: Arc<dyn ServerCertVerifier>,
    cache: Mutex<HashMap<[u8; 32], Window>>,
    max_entries: usize,
}

impl CachingVerifier {
    pub(crate) fn new(inner: Arc<dyn ServerCertVerifier>) -> Self {
        Self::with_capacity(inner, MAX_ENTRIES)
    }

    fn with_capacity(inner: Arc<dyn ServerCertVerifier>, max_entries: usize) -> Self {
        Self {
            inner,
            cache: Mutex::new(HashMap::new()),
            max_entries,
        }
    }

    fn remember(&self, key: [u8; 32], window: Window, now: u64) {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= self.max_entries && !cache.contains_key(&key) {
            cache.retain(|_, w| w.until > now);
            if cache.len() >= self.max_entries {
                // Rare: as many live chains as the limit. Start over rather
                // than track recency on every check.
                cache.clear();
            }
        }
        cache.insert(key, window);
    }

    fn cached(&self, key: &[u8; 32], now: u64) -> bool {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .get(key)
            .is_some_and(|w| w.from <= now && now < w.until)
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.cache.lock().unwrap().len()
    }
}

/// The cache key: the host name and every presented certificate, each
/// length-prefixed so no two different inputs share an encoding.
fn key(
    server_name: &ServerName<'_>,
    end_entity: &CertificateDer<'_>,
    intermediates: &[CertificateDer<'_>],
) -> [u8; 32] {
    let name = server_name.to_str();
    let mut input = Vec::with_capacity(
        name.len() + end_entity.len() + intermediates.iter().map(|c| c.len()).sum::<usize>() + 64,
    );
    for part in std::iter::once(name.as_bytes())
        .chain(std::iter::once(end_entity.as_ref()))
        .chain(intermediates.iter().map(|c| c.as_ref()))
    {
        input.extend_from_slice(&(part.len() as u64).to_be_bytes());
        input.extend_from_slice(part);
    }
    Sha256::digest(&input).into()
}

/// The span in which every presented certificate is valid, capped at
/// [`MAX_AGE`] from `now`. `None` when a certificate does not parse, which
/// leaves that chain uncached.
fn window(
    end_entity: &CertificateDer<'_>,
    intermediates: &[CertificateDer<'_>],
    now: u64,
) -> Option<Window> {
    let mut window = Window {
        from: 0,
        until: now.saturating_add(MAX_AGE.as_secs()),
    };
    for der in std::iter::once(end_entity).chain(intermediates) {
        let (_, cert) = parse_x509_certificate(der.as_ref()).ok()?;
        let validity = cert.validity();
        let not_before = u64::try_from(validity.not_before.timestamp()).ok()?;
        let not_after = u64::try_from(validity.not_after.timestamp()).ok()?;
        window.from = window.from.max(not_before);
        // A certificate is valid through its notAfter second.
        window.until = window.until.min(not_after.saturating_add(1));
    }
    Some(window)
}

impl ServerCertVerifier for CachingVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let secs = now.as_secs();
        let key = key(server_name, end_entity, intermediates);
        if self.cached(&key, secs) {
            return Ok(ServerCertVerified::assertion());
        }
        let verified = self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        )?;
        if let Some(window) = window(end_entity, intermediates, secs) {
            self.remember(key, window, secs);
        }
        Ok(verified)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }

    fn requires_raw_public_keys(&self) -> bool {
        self.inner.requires_raw_public_keys()
    }

    fn root_hint_subjects(&self) -> Option<&[DistinguishedName]> {
        self.inner.root_hint_subjects()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rcgen::{CertificateParams, KeyPair};
    use time::{Duration as TimeDuration, OffsetDateTime};

    use super::*;

    /// Accepts or rejects every chain, and counts the chain checks.
    #[derive(Debug)]
    struct Counting {
        accept: bool,
        calls: AtomicUsize,
    }

    impl Counting {
        fn new(accept: bool) -> Arc<Self> {
            Arc::new(Self {
                accept,
                calls: AtomicUsize::new(0),
            })
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    impl ServerCertVerifier for Counting {
        fn verify_server_cert(
            &self,
            _: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &ServerName<'_>,
            _: &[u8],
            _: UnixTime,
        ) -> Result<ServerCertVerified, Error> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.accept {
                Ok(ServerCertVerified::assertion())
            } else {
                Err(Error::General("rejected".into()))
            }
        }

        fn verify_tls12_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn verify_tls13_signature(
            &self,
            _: &[u8],
            _: &CertificateDer<'_>,
            _: &DigitallySignedStruct,
        ) -> Result<HandshakeSignatureValid, Error> {
            Ok(HandshakeSignatureValid::assertion())
        }

        fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
            vec![SignatureScheme::ECDSA_NISTP256_SHA256]
        }
    }

    fn cert(not_before: OffsetDateTime, not_after: OffsetDateTime) -> CertificateDer<'static> {
        let mut params = CertificateParams::new(vec!["site.test".to_owned()]).unwrap();
        params.not_before = not_before;
        params.not_after = not_after;
        let key = KeyPair::generate().unwrap();
        params.self_signed(&key).unwrap().der().clone()
    }

    fn at(t: OffsetDateTime) -> UnixTime {
        UnixTime::since_unix_epoch(Duration::from_secs(t.unix_timestamp() as u64))
    }

    fn name(host: &str) -> ServerName<'static> {
        ServerName::try_from(host.to_owned()).unwrap()
    }

    fn check(
        v: &CachingVerifier,
        cert: &CertificateDer<'_>,
        host: &str,
        now: OffsetDateTime,
    ) -> Result<ServerCertVerified, Error> {
        v.verify_server_cert(cert, &[], &name(host), &[], at(now))
    }

    #[test]
    fn a_verified_chain_is_reused_for_the_same_name_and_certificates() {
        let now = OffsetDateTime::now_utc();
        let leaf = cert(now - TimeDuration::days(1), now + TimeDuration::days(30));
        let inner = Counting::new(true);
        let v = CachingVerifier::new(inner.clone());

        check(&v, &leaf, "site.test", now).unwrap();
        check(&v, &leaf, "site.test", now + TimeDuration::minutes(5)).unwrap();
        assert_eq!(inner.calls(), 1);

        // Another name or another certificate is verified in full.
        check(&v, &leaf, "other.test", now).unwrap();
        let other = cert(now - TimeDuration::days(1), now + TimeDuration::days(30));
        check(&v, &other, "site.test", now).unwrap();
        assert_eq!(inner.calls(), 3);

        // So is an extra intermediate.
        v.verify_server_cert(
            &leaf,
            std::slice::from_ref(&other),
            &name("site.test"),
            &[],
            at(now),
        )
        .unwrap();
        assert_eq!(inner.calls(), 4);
    }

    #[test]
    fn a_failed_chain_is_never_cached() {
        let now = OffsetDateTime::now_utc();
        let leaf = cert(now - TimeDuration::days(1), now + TimeDuration::days(30));
        let inner = Counting::new(false);
        let v = CachingVerifier::new(inner.clone());
        assert!(check(&v, &leaf, "site.test", now).is_err());
        assert!(check(&v, &leaf, "site.test", now).is_err());
        assert_eq!(inner.calls(), 2);
        assert_eq!(v.len(), 0);
    }

    #[test]
    fn reuse_ends_at_expiry_and_after_the_maximum_age() {
        let now = OffsetDateTime::now_utc();
        let inner = Counting::new(true);
        let v = CachingVerifier::new(inner.clone());

        // Expires in 10 minutes: verified again once it has.
        let short = cert(now - TimeDuration::days(1), now + TimeDuration::minutes(10));
        check(&v, &short, "site.test", now).unwrap();
        check(&v, &short, "site.test", now + TimeDuration::minutes(9)).unwrap();
        assert_eq!(inner.calls(), 1);
        check(&v, &short, "site.test", now + TimeDuration::minutes(11)).unwrap();
        assert_eq!(inner.calls(), 2);

        // Valid for a year: verified again after MAX_AGE.
        let long = cert(now - TimeDuration::days(1), now + TimeDuration::days(365));
        check(&v, &long, "site.test", now).unwrap();
        let age = TimeDuration::seconds(MAX_AGE.as_secs() as i64);
        check(&v, &long, "site.test", now + age - TimeDuration::seconds(1)).unwrap();
        assert_eq!(inner.calls(), 3);
        check(&v, &long, "site.test", now + age).unwrap();
        assert_eq!(inner.calls(), 4);
    }

    #[test]
    fn a_clock_set_back_before_not_before_verifies_again() {
        let now = OffsetDateTime::now_utc();
        let leaf = cert(now - TimeDuration::minutes(1), now + TimeDuration::days(30));
        let inner = Counting::new(true);
        let v = CachingVerifier::new(inner.clone());
        check(&v, &leaf, "site.test", now).unwrap();
        check(&v, &leaf, "site.test", now - TimeDuration::minutes(2)).unwrap();
        assert_eq!(inner.calls(), 2);
    }

    #[test]
    fn a_full_cache_drops_expired_entries_then_starts_over() {
        let now = OffsetDateTime::now_utc();
        let inner = Counting::new(true);
        let v = CachingVerifier::with_capacity(inner.clone(), 2);
        let short = cert(now - TimeDuration::days(1), now + TimeDuration::minutes(1));
        let a = cert(now - TimeDuration::days(1), now + TimeDuration::days(30));
        let b = cert(now - TimeDuration::days(1), now + TimeDuration::days(30));
        check(&v, &short, "site.test", now).unwrap();
        check(&v, &a, "site.test", now).unwrap();
        assert_eq!(v.len(), 2);
        // `short` has expired by now, so it makes room for `b`.
        let later = now + TimeDuration::minutes(2);
        check(&v, &b, "site.test", later).unwrap();
        assert_eq!(v.len(), 2);
        check(&v, &a, "site.test", later).unwrap();
        assert_eq!(inner.calls(), 3, "a stays cached");
        // Full of live entries: the cache starts over.
        let c = cert(now - TimeDuration::days(1), now + TimeDuration::days(30));
        check(&v, &c, "site.test", later).unwrap();
        assert_eq!(v.len(), 1);
    }

    #[test]
    fn an_unparsable_certificate_is_verified_but_not_cached() {
        let inner = Counting::new(true);
        let v = CachingVerifier::new(inner.clone());
        let junk = CertificateDer::from(vec![1, 2, 3]);
        let now = OffsetDateTime::now_utc();
        check(&v, &junk, "site.test", now).unwrap();
        check(&v, &junk, "site.test", now).unwrap();
        assert_eq!(inner.calls(), 2);
    }
}

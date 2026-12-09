//! HTTP, keyword and JSON checks.

use reqwest::header::{self, HeaderMap, HeaderName, HeaderValue};
use std::error::Error;
use std::sync::Arc;

use reqwest::{Client, Method, Response, StatusCode, redirect};
use rustls::client::danger::ServerCertVerifier;
use rustls::crypto::CryptoProvider;
use rustls::pki_types::CertificateDer;
use rustls_platform_verifier::Verifier;
use serde_json::Value;
use uptimefish_core::{Failure, HttpCheck, HttpMethod, JsonMatch, JsonMiss, KeywordMatch};
use url::{Host, Url};

use crate::classify::classify;
use crate::resolve::Targets;
use crate::verify_cache::{self, CachingVerifier};
use crate::{Checker, Config};

/// Largest body read for keyword and JSON checks.
pub const DEFAULT_MAX_BODY_BYTES: usize = 1 << 20;
/// Most redirects followed before a check fails.
pub const MAX_REDIRECTS: usize = 10;

/// The HTTP client, and whether it caches verified certificate chains.
pub(crate) fn client(
    config: &Config,
    targets: Targets,
) -> Result<(Client, bool), Box<dyn Error + Send + Sync>> {
    let (tls, caches_chains) = tls_config(config)?;
    let client = Client::builder()
        .user_agent(config.user_agent.as_str())
        // Redirects are followed by hand, to check every hop.
        .redirect(redirect::Policy::none())
        // A proxy would connect on the check's behalf, past the policy.
        .no_proxy()
        .dns_resolver(targets)
        // Every check opens a fresh connection, so it measures and
        // catches DNS, connect and TLS failures each time.
        .pool_max_idle_per_host(0)
        .retry(reqwest::retry::never())
        .referer(false)
        .tls_backend_preconfigured(tls)
        .build()?;
    Ok((client, caches_chains))
}

/// The TLS setup reqwest would build by default (the platform verifier, with
/// any extra roots), except that sessions are never resumed, and verified
/// chains are cached where that is safe: see [`CachingVerifier`]. Also says
/// whether they are.
fn tls_config(
    config: &Config,
) -> Result<(rustls::ClientConfig, bool), Box<dyn Error + Send + Sync>> {
    let extra_roots = config
        .extra_root_certs
        .iter()
        .map(|der| {
            let der = CertificateDer::from(der.clone());
            // Rejects a certificate that does not parse, as reqwest did.
            rustls::RootCertStore::empty().add(der.clone())?;
            Ok(der)
        })
        .collect::<Result<Vec<_>, rustls::Error>>()?;
    // A provider the process installed wins, as it does for reqwest. Its
    // verdicts on a chain may change at run time, so they are not cached.
    let (provider, stock) = match CryptoProvider::get_default() {
        Some(installed) => (installed.clone(), false),
        None => (Arc::new(crate::crypto::provider()), true),
    };
    let platform: Arc<dyn ServerCertVerifier> =
        Arc::new(platform_verifier(extra_roots, &provider)?);
    let caches_chains = verify_cache::ENABLED && stock;
    let verifier: Arc<dyn ServerCertVerifier> = if caches_chains {
        Arc::new(CachingVerifier::new(platform))
    } else {
        platform
    };
    let mut tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    tls.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    // A resumed session skips the certificate, so a check could miss one
    // that changed or expired since the last: every check does a full
    // handshake, as the TLS expiry check does.
    tls.resumption = rustls::client::Resumption::disabled();
    Ok((tls, caches_chains))
}

#[cfg(not(target_os = "android"))]
fn platform_verifier(
    extra_roots: Vec<CertificateDer<'static>>,
    provider: &Arc<CryptoProvider>,
) -> Result<Verifier, rustls::Error> {
    if extra_roots.is_empty() {
        Verifier::new(provider.clone())
    } else {
        Verifier::new_with_extra_roots(extra_roots, provider.clone())
    }
}

/// Android's verifier trusts only the system's roots.
#[cfg(target_os = "android")]
fn platform_verifier(
    extra_roots: Vec<CertificateDer<'static>>,
    provider: &Arc<CryptoProvider>,
) -> Result<Verifier, rustls::Error> {
    if !extra_roots.is_empty() {
        return Err(rustls::Error::General(
            "extra root certificates are not supported on Android".into(),
        ));
    }
    Verifier::new(provider.clone())
}

impl Checker {
    pub(crate) async fn check_http(&self, http: &HttpCheck) -> Result<Response, Failure> {
        let response = self.fetch(http).await?;
        let status = response.status().as_u16();
        if !http.accepts(status) {
            return Err(Failure::Status { code: status });
        }
        Ok(response)
    }

    pub(crate) async fn check_keyword(
        &self,
        http: &HttpCheck,
        keyword: &KeywordMatch,
    ) -> Result<u16, Failure> {
        let response = self.check_http(http).await?;
        let status = response.status().as_u16();
        let body = self.read_body(response).await?;
        if !keyword.matches(&String::from_utf8_lossy(&body)) {
            return Err(Failure::Keyword);
        }
        Ok(status)
    }

    pub(crate) async fn check_json(
        &self,
        http: &HttpCheck,
        json: &JsonMatch,
    ) -> Result<u16, Failure> {
        let response = self.check_http(http).await?;
        let status = response.status().as_u16();
        let body = self.read_body(response).await?;
        let document: Value = serde_json::from_slice(&body).map_err(|_| Failure::InvalidJson)?;
        json.evaluate(&document).map_err(|miss| match miss {
            JsonMiss::Missing => Failure::JsonMissing,
            JsonMiss::Mismatch => Failure::JsonMismatch,
        })?;
        Ok(status)
    }

    /// Sends the request and follows redirects, checking every hop.
    async fn fetch(&self, http: &HttpCheck) -> Result<Response, Failure> {
        let method = match http.method {
            HttpMethod::Get => Method::GET,
            HttpMethod::Head => Method::HEAD,
        };
        let mut headers = request_headers(&http.headers)?;
        let origin = http.url.origin();
        let mut url = http.url.clone();
        for _ in 0..=MAX_REDIRECTS {
            self.allow_host(&url)?;
            // Any custom header may carry a key, such as X-API-Key, so none
            // are sent once a redirect has left the origin, even if a later
            // one comes back.
            if url.origin() != origin {
                headers.clear();
            }
            let response = self
                .client
                .request(method.clone(), url.clone())
                .headers(headers.clone())
                .send()
                .await
                .map_err(|error| classify(&error))?;
            if !http.follow_redirects {
                return Ok(response);
            }
            match redirect_target(&url, &response)? {
                Some(next) => url = next,
                None => return Ok(response),
            }
        }
        Err(Failure::Redirect)
    }

    /// Refuses an IP-literal host outside the policy. Host names are checked
    /// after resolution, by the resolver.
    fn allow_host(&self, url: &Url) -> Result<(), Failure> {
        let ip = match url.host() {
            Some(Host::Domain(_)) => return Ok(()),
            Some(Host::Ipv4(ip)) => ip.into(),
            Some(Host::Ipv6(ip)) => ip.into(),
            None => return Err(Failure::Protocol),
        };
        if self.config.network.allows(ip) {
            Ok(())
        } else {
            Err(Failure::BlockedAddress)
        }
    }

    /// Reads the body up to the size limit.
    async fn read_body(&self, mut response: Response) -> Result<Vec<u8>, Failure> {
        // The client asks for no content coding and decodes none, so the body
        // is plain unless the server encoded it anyway. Rules matched against
        // encoded bytes could pass wrongly, so such a body fails instead.
        if response
            .headers()
            .get_all(header::CONTENT_ENCODING)
            .iter()
            .any(|value| !value.as_bytes().eq_ignore_ascii_case(b"identity"))
        {
            return Err(Failure::Protocol);
        }
        let max = self.config.max_body_bytes;
        if response
            .content_length()
            .is_some_and(|len| len > max as u64)
        {
            return Err(Failure::BodyTooLarge);
        }
        let mut body = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| classify(&error))? {
            if body.len() + chunk.len() > max {
                return Err(Failure::BodyTooLarge);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

fn request_headers(headers: &[(String, String)]) -> Result<HeaderMap, Failure> {
    let mut map = HeaderMap::with_capacity(headers.len());
    for (name, value) in headers {
        // Validation refuses these, so only an unvalidated monitor gets here.
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| Failure::Protocol)?;
        let value = HeaderValue::from_str(value).map_err(|_| Failure::Protocol)?;
        map.append(name, value);
    }
    Ok(map)
}

/// Where a redirect response points, or `None` when the response is final.
fn redirect_target(current: &Url, response: &Response) -> Result<Option<Url>, Failure> {
    let status = response.status();
    let is_redirect = matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    );
    let Some(location) = response.headers().get(header::LOCATION) else {
        return Ok(None);
    };
    if !is_redirect {
        return Ok(None);
    }
    let location = location.to_str().map_err(|_| Failure::Redirect)?;
    let next = current.join(location).map_err(|_| Failure::Redirect)?;
    if !matches!(next.scheme(), "http" | "https") || next.host().is_none() {
        return Err(Failure::Redirect);
    }
    Ok(Some(next))
}

#[cfg(test)]
mod tests {
    use super::*;
    use uptimefish_core::LocationId;

    use crate::Network;

    #[test]
    fn every_hop_is_checked_against_the_policy() {
        let public = Checker::new(Config::new(LocationId(1), Network::Public)).unwrap();
        let any = Checker::new(Config::new(LocationId(1), Network::Any)).unwrap();
        for url in [
            "http://168.63.129.16/",
            "http://10.0.0.1/",
            "http://[fd00::1]/",
            "http://169.254.169.254/",
            "https://0x7f.1/",
        ] {
            let url: Url = url.parse().unwrap();
            assert_eq!(
                public.allow_host(&url),
                Err(Failure::BlockedAddress),
                "{url}"
            );
            assert_eq!(any.allow_host(&url), Ok(()), "{url}");
        }
        let listed = Checker::new(Config::new(
            LocationId(1),
            Network::listed(vec![
                "10.0.0.0/8".parse().unwrap(),
                "169.0.0.0/8".parse().unwrap(),
            ]),
        ))
        .unwrap();
        assert_eq!(
            listed.allow_host(&"http://10.0.0.1/".parse().unwrap()),
            Ok(())
        );
        for url in [
            "http://169.254.169.254/",
            "http://[::ffff:169.254.169.254]/",
            "http://192.168.1.1/",
            "http://127.0.0.1/",
        ] {
            assert_eq!(
                listed.allow_host(&url.parse().unwrap()),
                Err(Failure::BlockedAddress),
                "{url}"
            );
        }
        // Names are left to the resolver, which applies the same policy.
        assert_eq!(
            public.allow_host(&"https://example.com/".parse().unwrap()),
            Ok(())
        );
    }
}

//! HTTP, keyword and JSON checks.

use reqwest::header::{self, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Certificate, Client, Method, Response, StatusCode, redirect};
use serde_json::Value;
use thiserror::Error;
use tokio::time::Instant;
use uptimeworker_core::{
    Check, CheckResult, Failure, HttpCheck, HttpMethod, JsonMiss, LocationId, Monitor, Outcome,
    Timestamp,
};
use url::{Host, Url};

use crate::classify::classify;
use crate::network::Network;
use crate::resolve::PolicyResolver;

/// Largest body read for keyword and JSON checks.
pub const DEFAULT_MAX_BODY_BYTES: usize = 1 << 20;
/// Most redirects followed before a check fails.
pub const MAX_REDIRECTS: usize = 10;

/// How a [`Checker`] behaves.
#[derive(Debug, Clone)]
pub struct Config {
    /// Recorded on every result.
    pub location: LocationId,
    pub network: Network,
    pub max_body_bytes: usize,
    pub user_agent: String,
    /// DER certificates trusted as roots in addition to the built-in ones:
    /// for agents that check services behind a private CA, and for the
    /// benchmark's self-signed target. Empty by default.
    pub extra_root_certs: Vec<Vec<u8>>,
}

impl Config {
    pub fn new(location: LocationId, network: Network) -> Self {
        Self {
            location,
            network,
            max_body_bytes: DEFAULT_MAX_BODY_BYTES,
            user_agent: concat!("UptimeWorker/", env!("CARGO_PKG_VERSION")).to_owned(),
            extra_root_certs: Vec::new(),
        }
    }
}

/// The HTTP client could not be built, for example because the TLS
/// configuration failed to load or an extra root certificate is invalid.
#[derive(Debug, Error)]
#[error("could not build the HTTP client")]
pub struct BuildError(#[source] reqwest::Error);

/// Runs checks. Cheap to clone; clones share one client.
#[derive(Debug, Clone)]
pub struct Checker {
    client: Client,
    config: Config,
}

impl Checker {
    pub fn new(config: Config) -> Result<Self, BuildError> {
        let extra_roots = config
            .extra_root_certs
            .iter()
            .map(|der| Certificate::from_der(der))
            .collect::<Result<Vec<_>, _>>()
            .map_err(BuildError)?;
        let client = Client::builder()
            .user_agent(config.user_agent.as_str())
            // Redirects are followed by hand, to check every hop.
            .redirect(redirect::Policy::none())
            // A proxy would connect on the check's behalf, past the policy.
            .no_proxy()
            .dns_resolver(PolicyResolver::new(config.network))
            // Every check opens a fresh connection, so it measures and
            // catches DNS, connect and TLS failures each time.
            .pool_max_idle_per_host(0)
            .retry(reqwest::retry::never())
            .referer(false)
            .tls_certs_merge(extra_roots)
            .build()
            .map_err(BuildError)?;
        Ok(Self { client, config })
    }

    /// Runs one check of `monitor`. Never fails: problems become a
    /// [`Failure`] in the result. The caller validates monitors and skips
    /// paused ones.
    pub async fn check(&self, monitor: &Monitor, started_at: Timestamp) -> CheckResult {
        let start = Instant::now();
        let result = tokio::time::timeout(monitor.timeout, self.run(&monitor.check)).await;
        let elapsed = start.elapsed();
        let outcome = match result {
            // Finishing after the deadline, such as parsing a body that
            // arrived just in time, still counts as too slow.
            _ if elapsed > monitor.timeout => Outcome::Down {
                failure: Failure::Timeout,
            },
            Ok(Ok(status)) => Outcome::Up {
                status: Some(status),
            },
            Ok(Err(failure)) => Outcome::Down { failure },
            Err(_) => Outcome::Down {
                failure: Failure::Timeout,
            },
        };
        CheckResult {
            monitor: monitor.id,
            location: self.config.location,
            started_at,
            elapsed,
            outcome,
        }
    }

    async fn run(&self, check: &Check) -> Result<u16, Failure> {
        let http = check.http();
        let response = self.fetch(http).await?;
        let status = response.status().as_u16();
        if !http.accepts(status) {
            return Err(Failure::Status { code: status });
        }
        match check {
            Check::Http(_) => {}
            Check::Keyword { keyword, .. } => {
                let body = self.read_body(response).await?;
                if !keyword.matches(&String::from_utf8_lossy(&body)) {
                    return Err(Failure::Keyword);
                }
            }
            Check::Json { json, .. } => {
                let body = self.read_body(response).await?;
                let document: Value =
                    serde_json::from_slice(&body).map_err(|_| Failure::InvalidJson)?;
                json.evaluate(&document).map_err(|miss| match miss {
                    JsonMiss::Missing => Failure::JsonMissing,
                    JsonMiss::Mismatch => Failure::JsonMismatch,
                })?;
            }
        }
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
        // Names are left to the resolver, which applies the same policy.
        assert_eq!(
            public.allow_host(&"https://example.com/".parse().unwrap()),
            Ok(())
        );
    }
}

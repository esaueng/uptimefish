//! What to check, and how often.
//!
//! Active checks probe a target. Passive heartbeat monitors use their last
//! ping, or their creation time, to determine when a ping is overdue.

use std::net::IpAddr;
use std::num::NonZeroU32;
use std::time::Duration;

use rustls_pki_types::{DnsName, ServerName};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use url::Url;

use crate::id::MonitorId;
use crate::schedule::Interval;
use crate::time::{Timestamp, millis};

/// Shortest allowed per-check timeout.
pub const MIN_TIMEOUT: Duration = Duration::from_secs(1);
/// Longest allowed per-check timeout.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(60);
/// Most custom request headers on one check.
pub const MAX_HEADERS: usize = 32;
/// Longest keyword or JSON Pointer, in bytes.
pub const MAX_PATTERN_BYTES: usize = 1024;
/// Longest DNS name without the optional trailing dot, in bytes.
pub const MAX_DNS_NAME_BYTES: usize = 253;
/// Most expected values for one DNS check.
pub const MAX_DNS_EXPECTED_VALUES: usize = 32;
/// Longest expected DNS value, in bytes.
pub const MAX_DNS_EXPECTED_VALUE_BYTES: usize = 1024;
/// Largest TLS expiry threshold, in days.
pub const MAX_TLS_MIN_DAYS: u32 = 3650;
/// Longest extra time a heartbeat allows after the interval.
pub const MAX_HEARTBEAT_GRACE: Duration = Duration::from_secs(86_400);

/// A configured monitor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Monitor {
    pub id: MonitorId,
    pub name: String,
    pub check: Check,
    pub interval: Interval,
    /// Per-check timeout. Must be shorter than the interval.
    #[serde(with = "millis")]
    pub timeout: Duration,
    /// Consecutive failed checks before the monitor counts as down.
    pub failure_threshold: NonZeroU32,
    pub paused: bool,
}

/// The kind of check and its settings. Not `non_exhaustive`: a new type
/// should fail to compile until every crate that runs or shows checks handles it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Check {
    /// Up when the response status is accepted.
    Http(HttpCheck),
    /// Up when the status is accepted and the keyword rule holds.
    Keyword {
        http: HttpCheck,
        keyword: KeywordMatch,
    },
    /// Up when the status is accepted and the body is JSON matching the rule.
    Json { http: HttpCheck, json: JsonMatch },
    /// Up when a TCP connection is made.
    Tcp(TcpCheck),
    /// Up when DNS returns the requested records.
    Dns(DnsCheck),
    /// Up when the server presents a valid certificate with enough time remaining.
    Tls(TlsCheck),
    /// Up while a ping is due in the future.
    Heartbeat(HeartbeatCheck),
}

impl Check {
    /// The request settings for an HTTP-based check.
    pub fn http(&self) -> Option<&HttpCheck> {
        match self {
            Check::Http(http) | Check::Keyword { http, .. } | Check::Json { http, .. } => {
                Some(http)
            }
            Check::Tcp(_) | Check::Dns(_) | Check::Tls(_) | Check::Heartbeat(_) => None,
        }
    }

    /// Whether the check needs the HTTP response body.
    pub fn reads_body(&self) -> bool {
        matches!(self, Check::Keyword { .. } | Check::Json { .. })
    }

    /// Whether the checker sends a probe for this monitor.
    pub fn is_active(&self) -> bool {
        match self {
            Check::Http(_)
            | Check::Keyword { .. }
            | Check::Json { .. }
            | Check::Tcp(_)
            | Check::Dns(_)
            | Check::Tls(_) => true,
            Check::Heartbeat(_) => false,
        }
    }
}

/// A TCP endpoint. Hosts use ASCII DNS names or unbracketed IP addresses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TcpCheck {
    pub host: String,
    pub port: u16,
}

/// A lookup through the checker's configured DNS resolver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DnsCheck {
    /// An absolute ASCII DNS name. The trailing dot may be omitted.
    pub name: String,
    pub record_type: DnsRecordType,
    /// All these values must be present. An empty list accepts any answer of
    /// the requested type. IPs compare as addresses, CNAME and NS as DNS names,
    /// MX as `preference exchange`, and TXT as the concatenated string bytes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub expected_values: Vec<String>,
}

/// DNS record types supported by a monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum DnsRecordType {
    A,
    Aaaa,
    Cname,
    Mx,
    Txt,
    Ns,
}

/// A TLS endpoint and its certificate expiry requirement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TlsCheck {
    /// Address or name used to connect, in the same form as [`TcpCheck::host`].
    pub host: String,
    #[serde(default = "default_tls_port")]
    pub port: u16,
    /// DNS name used for both SNI and certificate verification when set.
    /// Otherwise the certificate is verified against `host`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sni: Option<String>,
    /// The leaf must be valid for strictly more than this many 24-hour days.
    pub min_days_remaining: u32,
}

const fn default_tls_port() -> u16 {
    443
}

/// Extra time after a heartbeat monitor's interval before a ping is overdue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatCheck {
    /// Grace period in milliseconds in the serialized form.
    #[serde(with = "millis")]
    pub grace: Duration,
}

impl HeartbeatCheck {
    /// First instant at which the heartbeat is overdue. A monitor that has
    /// never received a ping starts its first interval at creation.
    pub fn overdue_at(
        &self,
        interval: Interval,
        created_at: Timestamp,
        last_ping: Option<Timestamp>,
    ) -> Timestamp {
        last_ping
            .unwrap_or(created_at)
            .saturating_add(interval.duration())
            .saturating_add(self.grace)
    }
}

/// An HTTP request and the statuses that count as up.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HttpCheck {
    pub url: Url,
    pub method: HttpMethod,
    /// Extra request headers, in order. Names are case-insensitive.
    pub headers: Vec<(String, String)>,
    /// Statuses that count as up. Empty is invalid.
    pub accepted_status: Vec<StatusRange>,
    pub follow_redirects: bool,
}

impl HttpCheck {
    /// A GET of `url` accepting any 2xx, following redirects.
    pub fn get(url: Url) -> Self {
        Self {
            url,
            method: HttpMethod::Get,
            headers: Vec::new(),
            accepted_status: vec![StatusRange::SUCCESS],
            follow_redirects: true,
        }
    }

    /// Whether `status` counts as up.
    pub fn accepts(&self, status: u16) -> bool {
        self.accepted_status
            .iter()
            .any(|range| range.contains(status))
    }
}

/// Request methods. Checks only read, so there is no POST, PUT or DELETE.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum HttpMethod {
    Get,
    Head,
}

/// An inclusive range of HTTP status codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct StatusRange {
    pub min: u16,
    pub max: u16,
}

impl StatusRange {
    /// 200–299.
    pub const SUCCESS: Self = Self { min: 200, max: 299 };

    pub const fn single(status: u16) -> Self {
        Self {
            min: status,
            max: status,
        }
    }

    pub fn contains(self, status: u16) -> bool {
        (self.min..=self.max).contains(&status)
    }
}

/// A rule on the response body text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeywordMatch {
    pub text: String,
    pub case_sensitive: bool,
    /// `true`: up when the text is present. `false`: up when it is absent.
    pub present: bool,
}

impl KeywordMatch {
    /// Whether `body` satisfies the rule.
    pub fn matches(&self, body: &str) -> bool {
        let found = if self.case_sensitive {
            body.contains(&self.text)
        } else {
            fold_case(body).contains(&fold_case(&self.text))
        };
        found == self.present
    }
}

/// Simple case folding: per-character lowercase, so no context rule such as
/// the Greek final sigma applies, then `ς` folded to `σ`.
fn fold_case(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .map(|c| if c == 'ς' { 'σ' } else { c })
        .collect()
}

/// A rule on one value in a JSON response.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonMatch {
    /// RFC 6901 JSON Pointer, such as `/status` or `/checks/0/ok`. Empty
    /// means the whole document.
    pub pointer: String,
    pub expect: JsonExpect,
}

/// What the value at the pointer must be.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum JsonExpect {
    /// Any value, including `null`, is present.
    Exists,
    /// The value equals this one. Numbers compare by exact value, so `1` equals
    /// `1.0`. A number written with a fraction or exponent is parsed as `f64`
    /// first, so beyond 2^53 it may already be rounded: `9007199254740993.0`
    /// then fails to equal `9007199254740993`. Such a mismatch can only report
    /// a monitor down, never wrongly up.
    Equals(Value),
}

/// Why a JSON rule did not hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JsonMiss {
    /// Nothing at the pointer.
    Missing,
    /// A value is there but differs from the expected one.
    Mismatch,
}

impl JsonMatch {
    /// Checks `document` against the rule.
    pub fn evaluate(&self, document: &Value) -> Result<(), JsonMiss> {
        let found = document.pointer(&self.pointer).ok_or(JsonMiss::Missing)?;
        match &self.expect {
            JsonExpect::Exists => Ok(()),
            JsonExpect::Equals(expected) if json_equal(found, expected) => Ok(()),
            JsonExpect::Equals(_) => Err(JsonMiss::Mismatch),
        }
    }
}

/// JSON equality with numbers compared by exact value, so `1` equals `1.0` but
/// `9007199254740993` does not equal `9007199254740992.0`.
fn json_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => match (integer(x), integer(y)) {
            (Some(x), Some(y)) => x == y,
            (Some(i), None) => float_equals_integer(y.as_f64(), i),
            (None, Some(i)) => float_equals_integer(x.as_f64(), i),
            (None, None) => x.as_f64() == y.as_f64(),
        },
        (Value::Array(x), Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(x, y)| json_equal(x, y))
        }
        (Value::Object(x), Value::Object(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| y.get(k).is_some_and(|w| json_equal(v, w)))
        }
        _ => a == b,
    }
}

fn integer(n: &serde_json::Number) -> Option<i128> {
    n.as_i64()
        .map(i128::from)
        .or_else(|| n.as_u64().map(i128::from))
}

/// Compares without rounding the integer to `f64`. A whole float converts to
/// `i128` exactly within the `i64`/`u64` range and saturates beyond it.
fn float_equals_integer(float: Option<f64>, integer: i128) -> bool {
    float.is_some_and(|f| f.fract() == 0.0 && f as i128 == integer)
}

/// Why a monitor's settings are invalid.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum ValidationError {
    #[error("the name is empty")]
    EmptyName,
    #[error("only http and https URLs can be checked")]
    UnsupportedScheme,
    #[error("the URL has no host")]
    MissingHost,
    #[error("the URL must not contain a username or password")]
    UrlCredentials,
    #[error("the timeout must be between 1 and 60 seconds")]
    TimeoutOutOfRange,
    #[error("the timeout must be shorter than the interval")]
    TimeoutNotBelowInterval,
    #[error("at least one accepted status range is required")]
    NoAcceptedStatus,
    #[error("status ranges must lie within 100-599 with min no greater than max")]
    InvalidStatusRange,
    #[error("at most 32 custom headers are allowed")]
    TooManyHeaders,
    #[error("a header name or value is invalid")]
    InvalidHeader,
    #[error("keyword and JSON checks need a GET request")]
    BodyNeedsGet,
    #[error("the keyword is empty or longer than 1024 bytes")]
    InvalidKeyword,
    #[error(
        "the JSON Pointer must be empty or start with '/', use only the escapes ~0 and ~1, and be at most 1024 bytes"
    )]
    InvalidJsonPointer,
    #[error("the host must be an ASCII DNS hostname or an unbracketed IP address")]
    InvalidHost,
    #[error("the port must be between 1 and 65535")]
    InvalidPort,
    #[error("the lookup name must be a valid ASCII DNS name")]
    InvalidDnsName,
    #[error("at most {MAX_DNS_EXPECTED_VALUES} expected DNS values are allowed")]
    TooManyDnsExpectedValues,
    #[error("an expected DNS value is longer than {MAX_DNS_EXPECTED_VALUE_BYTES} bytes")]
    DnsExpectedValueTooLong,
    #[error("the SNI override must be an ASCII DNS hostname")]
    InvalidSni,
    #[error("minimum TLS days remaining must be between 0 and {MAX_TLS_MIN_DAYS}")]
    TlsMinDaysOutOfRange,
    #[error("heartbeat grace must be between zero and one day")]
    HeartbeatGraceOutOfRange,
}

impl Monitor {
    /// Checks every setting. Storage and the API refuse a monitor that fails.
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.name.trim().is_empty() {
            return Err(ValidationError::EmptyName);
        }
        if self.check.is_active() {
            if !(MIN_TIMEOUT..=MAX_TIMEOUT).contains(&self.timeout) {
                return Err(ValidationError::TimeoutOutOfRange);
            }
            if self.timeout >= self.interval.duration() {
                return Err(ValidationError::TimeoutNotBelowInterval);
            }
        }
        if let Some(http) = self.check.http() {
            validate_http(http)?;
            if self.check.reads_body() && http.method != HttpMethod::Get {
                return Err(ValidationError::BodyNeedsGet);
            }
        }
        match &self.check {
            Check::Http(_) => {}
            Check::Keyword { keyword, .. } => {
                if keyword.text.is_empty() || keyword.text.len() > MAX_PATTERN_BYTES {
                    return Err(ValidationError::InvalidKeyword);
                }
            }
            Check::Json { json, .. } => {
                let pointer = &json.pointer;
                if pointer.len() > MAX_PATTERN_BYTES || !valid_json_pointer(pointer) {
                    return Err(ValidationError::InvalidJsonPointer);
                }
            }
            Check::Tcp(tcp) => validate_endpoint(&tcp.host, tcp.port)?,
            Check::Dns(dns) => validate_dns(dns)?,
            Check::Tls(tls) => {
                validate_endpoint(&tls.host, tls.port)?;
                if tls.sni.as_deref().is_some_and(|sni| {
                    !valid_dns_name(sni, false) || DnsName::try_from(sni).is_err()
                }) {
                    return Err(ValidationError::InvalidSni);
                }
                if tls.sni.is_none() && ServerName::try_from(tls.host.as_str()).is_err() {
                    return Err(ValidationError::InvalidHost);
                }
                if tls.min_days_remaining > MAX_TLS_MIN_DAYS {
                    return Err(ValidationError::TlsMinDaysOutOfRange);
                }
            }
            Check::Heartbeat(heartbeat) => {
                if heartbeat.grace > MAX_HEARTBEAT_GRACE {
                    return Err(ValidationError::HeartbeatGraceOutOfRange);
                }
            }
        }
        Ok(())
    }
}

fn validate_endpoint(host: &str, port: u16) -> Result<(), ValidationError> {
    if host.parse::<IpAddr>().is_err() && !valid_dns_name(host, false) {
        return Err(ValidationError::InvalidHost);
    }
    if port == 0 {
        return Err(ValidationError::InvalidPort);
    }
    Ok(())
}

fn validate_dns(dns: &DnsCheck) -> Result<(), ValidationError> {
    if !valid_dns_name(&dns.name, true) {
        return Err(ValidationError::InvalidDnsName);
    }
    if dns.expected_values.len() > MAX_DNS_EXPECTED_VALUES {
        return Err(ValidationError::TooManyDnsExpectedValues);
    }
    if dns
        .expected_values
        .iter()
        .any(|value| value.len() > MAX_DNS_EXPECTED_VALUE_BYTES)
    {
        return Err(ValidationError::DnsExpectedValueTooLong);
    }
    Ok(())
}

fn valid_dns_name(name: &str, for_lookup: bool) -> bool {
    if for_lookup && name == "." {
        return true;
    }
    let name = name.strip_suffix('.').unwrap_or(name);
    name.len() <= MAX_DNS_NAME_BYTES
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || (for_lookup && b == b'_'))
        })
}

/// RFC 6901: empty, or starting with `/`, with `~` only in `~0` and `~1`.
fn valid_json_pointer(pointer: &str) -> bool {
    if !(pointer.is_empty() || pointer.starts_with('/')) {
        return false;
    }
    let mut chars = pointer.chars();
    while let Some(c) = chars.next() {
        if c == '~' && !matches!(chars.next(), Some('0' | '1')) {
            return false;
        }
    }
    true
}

fn validate_http(http: &HttpCheck) -> Result<(), ValidationError> {
    if !matches!(http.url.scheme(), "http" | "https") {
        return Err(ValidationError::UnsupportedScheme);
    }
    if http.url.host_str().is_none_or(str::is_empty) {
        return Err(ValidationError::MissingHost);
    }
    if !http.url.username().is_empty() || http.url.password().is_some() {
        return Err(ValidationError::UrlCredentials);
    }
    if http.accepted_status.is_empty() {
        return Err(ValidationError::NoAcceptedStatus);
    }
    if http
        .accepted_status
        .iter()
        .any(|r| r.min < 100 || r.max > 599 || r.min > r.max)
    {
        return Err(ValidationError::InvalidStatusRange);
    }
    if http.headers.len() > MAX_HEADERS {
        return Err(ValidationError::TooManyHeaders);
    }
    if http
        .headers
        .iter()
        .any(|(name, value)| !valid_header_name(name) || !valid_header_value(value))
    {
        return Err(ValidationError::InvalidHeader);
    }
    Ok(())
}

/// RFC 9110 token characters.
fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 256
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// Visible ASCII, spaces and tabs only: no CR, LF or other control bytes.
fn valid_header_value(value: &str) -> bool {
    value.len() <= 8192
        && value
            .bytes()
            .all(|b| b == b'\t' || (0x20..0x7f).contains(&b))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn http(url: &str) -> HttpCheck {
        HttpCheck::get(Url::parse(url).unwrap())
    }

    fn monitor(check: Check) -> Monitor {
        Monitor {
            id: MonitorId(1),
            name: "Example".into(),
            check,
            interval: Interval::from_secs(60).unwrap(),
            timeout: Duration::from_secs(10),
            failure_threshold: NonZeroU32::new(2).unwrap(),
            paused: false,
        }
    }

    #[test]
    fn valid_monitors_pass() {
        assert_eq!(
            monitor(Check::Http(http("https://example.com/health"))).validate(),
            Ok(())
        );
        let keyword = KeywordMatch {
            text: "ok".into(),
            case_sensitive: false,
            present: true,
        };
        assert_eq!(
            monitor(Check::Keyword {
                http: http("http://example.com"),
                keyword
            })
            .validate(),
            Ok(())
        );
        let json = JsonMatch {
            pointer: "/status".into(),
            expect: JsonExpect::Equals(json!("ok")),
        };
        assert_eq!(
            monitor(Check::Json {
                http: http("https://example.com"),
                json
            })
            .validate(),
            Ok(())
        );
    }

    #[test]
    fn invalid_settings_are_refused() {
        use ValidationError::*;
        let check = |m: Monitor| m.validate().unwrap_err();

        let mut m = monitor(Check::Http(http("https://example.com")));
        m.name = "  ".into();
        assert_eq!(check(m), EmptyName);

        assert_eq!(
            check(monitor(Check::Http(http("ftp://example.com")))),
            UnsupportedScheme
        );
        assert_eq!(
            check(monitor(Check::Http(http("https://user:pw@example.com")))),
            UrlCredentials
        );

        let mut m = monitor(Check::Http(http("https://example.com")));
        m.timeout = Duration::from_millis(500);
        assert_eq!(check(m), TimeoutOutOfRange);

        let mut m = monitor(Check::Http(http("https://example.com")));
        m.interval = Interval::from_secs(30).unwrap();
        m.timeout = Duration::from_secs(30);
        assert_eq!(check(m), TimeoutNotBelowInterval);

        let mut h = http("https://example.com");
        h.accepted_status.clear();
        assert_eq!(check(monitor(Check::Http(h))), NoAcceptedStatus);

        let mut h = http("https://example.com");
        h.accepted_status = vec![StatusRange { min: 300, max: 200 }];
        assert_eq!(check(monitor(Check::Http(h))), InvalidStatusRange);

        let mut h = http("https://example.com");
        h.headers = vec![("X-Ok".into(), "a\r\nInjected: yes".into())];
        assert_eq!(check(monitor(Check::Http(h))), InvalidHeader);

        let mut h = http("https://example.com");
        h.headers = vec![("Bad Name".into(), "v".into())];
        assert_eq!(check(monitor(Check::Http(h))), InvalidHeader);

        let mut h = http("https://example.com");
        h.headers = (0..=MAX_HEADERS)
            .map(|i| (format!("X-{i}"), "v".into()))
            .collect();
        assert_eq!(check(monitor(Check::Http(h))), TooManyHeaders);

        let mut h = http("https://example.com");
        h.method = HttpMethod::Head;
        let keyword = KeywordMatch {
            text: "ok".into(),
            case_sensitive: true,
            present: true,
        };
        assert_eq!(
            check(monitor(Check::Keyword { http: h, keyword })),
            BodyNeedsGet
        );

        let keyword = KeywordMatch {
            text: String::new(),
            case_sensitive: true,
            present: true,
        };
        assert_eq!(
            check(monitor(Check::Keyword {
                http: http("https://example.com"),
                keyword
            })),
            InvalidKeyword
        );

        for pointer in ["status", "/a~2", "/a~", "/~0/~1/~"] {
            let json = JsonMatch {
                pointer: pointer.into(),
                expect: JsonExpect::Exists,
            };
            assert_eq!(
                check(monitor(Check::Json {
                    http: http("https://example.com"),
                    json
                })),
                InvalidJsonPointer,
                "{pointer}"
            );
        }
        assert!(valid_json_pointer("/a~0b/c~1d/0"));
    }

    #[test]
    fn status_acceptance() {
        let mut h = http("https://example.com");
        assert!(h.accepts(204));
        assert!(!h.accepts(301));
        h.accepted_status.push(StatusRange::single(301));
        assert!(h.accepts(301));
    }

    #[test]
    fn keyword_rules() {
        let rule = |text: &str, case_sensitive, present| KeywordMatch {
            text: text.into(),
            case_sensitive,
            present,
        };
        assert!(rule("OK", true, true).matches("status: OK"));
        assert!(!rule("ok", true, true).matches("status: OK"));
        assert!(rule("ok", false, true).matches("status: OK"));
        assert!(rule("error", false, false).matches("all good"));
        assert!(!rule("error", false, false).matches("Error: down"));
        // Final sigma: "ΟΣ" lowercases to "ος" as a whole string.
        assert!(rule("οσ", false, true).matches("ΟΣ"));
        assert!(rule("ΟΣ", false, true).matches("ος"));
    }

    #[test]
    fn json_rules() {
        let doc = json!({"status": "ok", "count": 3, "ratio": 1.0, "items": [{"up": true}], "gone": null});
        let rule = |pointer: &str, expect| JsonMatch {
            pointer: pointer.into(),
            expect,
        };
        assert_eq!(
            rule("/status", JsonExpect::Equals(json!("ok"))).evaluate(&doc),
            Ok(())
        );
        assert_eq!(
            rule("/status", JsonExpect::Equals(json!("down"))).evaluate(&doc),
            Err(JsonMiss::Mismatch)
        );
        assert_eq!(
            rule("/missing", JsonExpect::Exists).evaluate(&doc),
            Err(JsonMiss::Missing)
        );
        assert_eq!(rule("/gone", JsonExpect::Exists).evaluate(&doc), Ok(()));
        assert_eq!(
            rule("/items/0/up", JsonExpect::Equals(json!(true))).evaluate(&doc),
            Ok(())
        );
        assert_eq!(
            rule("/count", JsonExpect::Equals(json!(3.0))).evaluate(&doc),
            Ok(())
        );
        assert_eq!(
            rule("/ratio", JsonExpect::Equals(json!(1))).evaluate(&doc),
            Ok(())
        );
        assert_eq!(
            rule("/count", JsonExpect::Equals(json!("3"))).evaluate(&doc),
            Err(JsonMiss::Mismatch)
        );
        assert_eq!(rule("", JsonExpect::Exists).evaluate(&doc), Ok(()));
    }

    #[test]
    fn large_integers_compare_exactly() {
        let doc = json!({"n": 9_007_199_254_740_993_u64});
        let rule = JsonMatch {
            pointer: "/n".into(),
            expect: JsonExpect::Equals(json!(9_007_199_254_740_992_u64)),
        };
        assert_eq!(rule.evaluate(&doc), Err(JsonMiss::Mismatch));

        // An integer must not round to a float it differs from.
        let doc: Value = serde_json::from_str(r#"{"n": 9007199254740993}"#).unwrap();
        let expected: Value = serde_json::from_str("9007199254740992.0").unwrap();
        let rule = JsonMatch {
            pointer: "/n".into(),
            expect: JsonExpect::Equals(expected.clone()),
        };
        assert_eq!(rule.evaluate(&doc), Err(JsonMiss::Mismatch));
        assert!(json_equal(&expected, &json!(9_007_199_254_740_992_u64)));
        assert!(json_equal(&json!(-3.0), &json!(-3)));
        assert!(!json_equal(&json!(2.5), &json!(2)));
        assert!(!json_equal(&json!(1e300), &json!(u64::MAX)));
    }

    #[test]
    fn serialized_form_is_stable() {
        let json = JsonMatch {
            pointer: "/ok".into(),
            expect: JsonExpect::Equals(json!(true)),
        };
        let m = monitor(Check::Json {
            http: http("https://example.com/"),
            json,
        });
        let value = serde_json::to_value(&m).unwrap();
        assert_eq!(value["check"]["type"], "json");
        assert_eq!(value["check"]["http"]["method"], "GET");
        assert_eq!(
            value["check"]["json"]["expect"],
            json!({"kind": "equals", "value": true})
        );
        assert_eq!(value["timeout"], 10_000);
        assert_eq!(value["interval"], 60);
        assert_eq!(serde_json::from_value::<Monitor>(value).unwrap(), m);
    }

    #[test]
    fn deserializes_legacy_http_keyword_and_json_monitors() {
        let request = json!({
            "url": "https://example.com/health",
            "method": "GET",
            "headers": [],
            "accepted_status": [{"min": 200, "max": 299}],
            "follow_redirects": true
        });
        let mut http = request.clone();
        http["type"] = json!("http");
        for (check, reads_body) in [
            (http, false),
            (
                json!({"type": "keyword", "http": request, "keyword": {
                    "text": "ok", "case_sensitive": false, "present": true
                }}),
                true,
            ),
            (
                json!({"type": "json", "http": request, "json": {
                    "pointer": "/ok", "expect": {"kind": "equals", "value": true}
                }}),
                true,
            ),
        ] {
            let value = json!({
                "id": 1, "name": "Legacy", "check": check, "interval": 60,
                "timeout": 10_000, "failure_threshold": 1, "paused": false
            });
            let monitor = serde_json::from_value::<Monitor>(value.clone()).unwrap();
            assert_eq!(monitor.validate(), Ok(()));
            assert!(monitor.check.is_active());
            assert!(monitor.check.http().is_some());
            assert_eq!(monitor.check.reads_body(), reads_body);
            assert_eq!(serde_json::to_value(monitor).unwrap(), value);
        }
    }

    #[test]
    fn validates_endpoints_and_tls_settings() {
        let tcp = |host: &str, port| {
            monitor(Check::Tcp(TcpCheck {
                host: host.into(),
                port,
            }))
        };
        assert_eq!(tcp("2001:db8::1", 65_535).validate(), Ok(()));
        assert_eq!(tcp("localhost", 1).validate(), Ok(()));
        assert_eq!(
            tcp("example.com", 0).validate(),
            Err(ValidationError::InvalidPort)
        );
        for host in [
            "",
            "[::1]",
            "https://example.com",
            "example.com:443",
            "a..test",
        ] {
            assert_eq!(
                tcp(host, 443).validate(),
                Err(ValidationError::InvalidHost),
                "{host}"
            );
        }
        assert_eq!(
            tcp(&"a".repeat(64), 80).validate(),
            Err(ValidationError::InvalidHost)
        );
        let mut check: TlsCheck = serde_json::from_value(json!({
            "host": "192.0.2.1", "min_days_remaining": 14
        }))
        .unwrap();
        assert_eq!(check.port, 443);
        assert_eq!(check.sni, None);
        check.sni = Some("www.example.com".into());
        assert_eq!(monitor(Check::Tls(check.clone())).validate(), Ok(()));
        check.sni = Some("127.0.0.1".into());
        assert_eq!(
            monitor(Check::Tls(check.clone())).validate(),
            Err(ValidationError::InvalidSni)
        );
        check.sni = Some("example.123".into());
        assert_eq!(
            monitor(Check::Tls(check.clone())).validate(),
            Err(ValidationError::InvalidSni)
        );
        check.sni = None;
        check.host = "example.123".into();
        assert_eq!(
            monitor(Check::Tls(check.clone())).validate(),
            Err(ValidationError::InvalidHost)
        );
        check.host = "192.0.2.1".into();
        check.min_days_remaining = MAX_TLS_MIN_DAYS + 1;
        assert_eq!(
            monitor(Check::Tls(check)).validate(),
            Err(ValidationError::TlsMinDaysOutOfRange)
        );
    }

    #[test]
    fn validates_dns_lookup_and_expectation_limits() {
        let check = serde_json::from_value::<Check>(json!({
            "type": "dns", "name": "selector._domainkey.example.com.", "record_type": "TXT"
        }))
        .unwrap();
        assert_eq!(monitor(check.clone()).validate(), Ok(()));
        let Check::Dns(mut dns) = check else {
            panic!("expected DNS check")
        };
        assert_eq!(dns.record_type, DnsRecordType::Txt);
        assert!(dns.expected_values.is_empty());
        for name in [
            "example..com",
            "example.com..",
            "-example.com",
            "example-.com",
            "example com",
        ] {
            dns.name = name.into();
            assert_eq!(
                monitor(Check::Dns(dns.clone())).validate(),
                Err(ValidationError::InvalidDnsName),
                "{name}"
            );
        }
        dns.name = [
            "a".repeat(63),
            "b".repeat(63),
            "c".repeat(63),
            "d".repeat(62),
        ]
        .join(".");
        assert_eq!(
            monitor(Check::Dns(dns.clone())).validate(),
            Err(ValidationError::InvalidDnsName)
        );
        dns.name.pop();
        dns.name.push('.');
        assert_eq!(monitor(Check::Dns(dns.clone())).validate(), Ok(()));
        dns.expected_values = vec!["v".into(); MAX_DNS_EXPECTED_VALUES + 1];
        assert_eq!(
            monitor(Check::Dns(dns.clone())).validate(),
            Err(ValidationError::TooManyDnsExpectedValues)
        );
        dns.expected_values = vec!["é".repeat(MAX_DNS_EXPECTED_VALUE_BYTES / 2 + 1)];
        assert_eq!(
            monitor(Check::Dns(dns)).validate(),
            Err(ValidationError::DnsExpectedValueTooLong)
        );
    }

    #[test]
    fn heartbeat_deadline_uses_creation_or_the_last_ping() {
        let heartbeat = HeartbeatCheck {
            grace: Duration::from_millis(500),
        };
        let ts = Timestamp::from_unix_millis;
        let interval = Interval::MIN;
        assert_eq!(heartbeat.overdue_at(interval, ts(1_000), None), ts(21_500));
        assert_eq!(
            heartbeat.overdue_at(interval, ts(1_000), Some(ts(15_000))),
            ts(35_500)
        );
        assert_eq!(
            heartbeat.overdue_at(interval, ts(i64::MAX - 1), None),
            ts(i64::MAX)
        );
        let mut monitor = monitor(Check::Heartbeat(heartbeat));
        monitor.timeout = Duration::ZERO;
        assert_eq!(monitor.validate(), Ok(()));
        assert!(!monitor.check.is_active());
        assert!(!monitor.check.reads_body());
        assert_eq!(monitor.check.http(), None);
        monitor.check = Check::Heartbeat(HeartbeatCheck {
            grace: MAX_HEARTBEAT_GRACE + Duration::from_millis(1),
        });
        assert_eq!(
            monitor.validate(),
            Err(ValidationError::HeartbeatGraceOutOfRange)
        );
    }
}

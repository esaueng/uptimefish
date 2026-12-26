//! The monitor form, for every check type.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::num::NonZeroU32;
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;
use uptimefish_core::{
    Check, DnsCheck, DnsRecordType, HeartbeatCheck, HttpCheck, HttpMethod, Interval, JsonExpect,
    JsonMatch, KeywordMatch, Monitor, MonitorId, StatusRange, TcpCheck, TlsCheck, ValidationError,
};
use uptimefish_storage::ChannelId;
use url::Url;

use super::{
    FieldErrors, SelectOption, checked, exact_lines, header_lines, header_text, lines, options,
};

/// A kind of check, as the form offers it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CheckType {
    /// The form's `type` value.
    pub value: &'static str,
    /// Its drawing in `icons.html`.
    pub icon: &'static str,
    /// What it watches, in the words of someone who has not met it before.
    pub label: &'static str,
    pub hint: &'static str,
}

/// Check types, the most used first.
pub(crate) const CHECK_TYPES: &[CheckType] = &[
    CheckType {
        value: "http",
        icon: "globe",
        label: "Website or API",
        hint: "An address is up and answers as it should",
    },
    CheckType {
        value: "keyword",
        icon: "text",
        label: "Words on a page",
        hint: "A page still says what it should",
    },
    CheckType {
        value: "heartbeat",
        icon: "heart",
        label: "Cron job or script",
        hint: "Your job tells us it ran",
    },
    CheckType {
        value: "tcp",
        icon: "plug",
        label: "Is a port open?",
        hint: "Any TCP port on a server",
    },
    CheckType {
        value: "tls",
        icon: "lock",
        label: "Certificate expiry",
        hint: "A warning before it lapses",
    },
    CheckType {
        value: "dns",
        icon: "server",
        label: "DNS record",
        hint: "A name still points where it should",
    },
    CheckType {
        value: "json",
        icon: "braces",
        label: "Value in an API answer",
        hint: "A field in the JSON is what it should be",
    },
];

/// A length of time to choose with one click, in place of counting seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Preset {
    pub seconds: u32,
    pub label: &'static str,
}

impl Preset {
    /// Whether the field holds this length of time.
    pub(crate) fn is(&self, value: &str) -> bool {
        value.trim().parse() == Ok(self.seconds)
    }
}

const fn preset(seconds: u32, label: &'static str) -> Preset {
    Preset { seconds, label }
}

/// How often to check.
const CHECK_PRESETS: &[Preset] = &[
    preset(30, "30 sec"),
    preset(60, "1 min"),
    preset(300, "5 min"),
    preset(900, "15 min"),
    preset(3600, "1 hour"),
];

/// How often a job runs.
const JOB_PRESETS: &[Preset] = &[
    preset(300, "5 min"),
    preset(900, "15 min"),
    preset(3600, "1 hour"),
    preset(21_600, "6 hours"),
    preset(86_400, "1 day"),
];

/// How late a job may be.
const GRACE_PRESETS: &[Preset] = &[
    preset(60, "1 min"),
    preset(300, "5 min"),
    preset(900, "15 min"),
    preset(1800, "30 min"),
    preset(3600, "1 hour"),
];

const METHODS: &[(&str, &str)] = &[("GET", "GET"), ("HEAD", "HEAD")];

const RECORD_TYPES: &[(&str, &str)] = &[
    ("A", "A"),
    ("AAAA", "AAAA"),
    ("CNAME", "CNAME"),
    ("MX", "MX"),
    ("TXT", "TXT"),
    ("NS", "NS"),
];

const JSON_EXPECTS: &[(&str, &str)] = &[
    ("exists", "be there, whatever it says"),
    ("equals", "be exactly the value below"),
];

/// A monitor as the form's fields. Durations are in whole seconds.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct MonitorForm {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub interval: String,
    pub timeout: String,
    pub failure_threshold: String,
    pub url: String,
    pub method: String,
    pub headers: String,
    pub accepted_status: String,
    pub follow_redirects: Option<String>,
    pub keyword: String,
    pub keyword_case_sensitive: Option<String>,
    pub keyword_absent: Option<String>,
    pub json_pointer: String,
    pub json_expect: String,
    pub json_value: String,
    pub host: String,
    pub port: String,
    pub dns_name: String,
    pub record_type: String,
    pub expected_values: String,
    pub sni: String,
    pub min_days: String,
    pub grace: String,
    /// The group's name; blank for none.
    pub group: String,
    /// Tag names, comma-separated.
    pub tags: String,
    /// Where it runs from: `server`, or an agent's id. Left out (while
    /// agents are disabled) keeps where it runs from.
    pub runs_from: Option<String>,
    /// The monitor being edited has a ping URL, which saving keeps.
    #[serde(skip)]
    pub has_ping_url: bool,
    /// The names of a copied monitor's headers whose values were left
    /// behind, see [`Self::copy_of`].
    #[serde(skip)]
    pub withheld: Vec<String>,
    /// Every other posted field: the ticked `channel-{id}` boxes, read with
    /// [`Self::channels`], and the monitor it copies, with
    /// [`Self::copied_id`].
    #[serde(flatten)]
    pub ticked: BTreeMap<String, String>,
}

/// A setting folded away under "Advanced", for its summary.
pub(crate) struct Held {
    /// The field, by which `fields.js` keeps the value current.
    pub field: &'static str,
    pub label: &'static str,
    pub value: String,
}

/// Request headers whose values say what is wanted, not who asks. Any
/// other header may hold a password or a token.
const PLAIN_HEADERS: [&str; 6] = [
    "accept",
    "accept-encoding",
    "accept-language",
    "cache-control",
    "content-type",
    "pragma",
];

fn is_plain(header: &str) -> bool {
    PLAIN_HEADERS
        .iter()
        .any(|plain| header.trim().eq_ignore_ascii_case(plain))
}

impl MonitorForm {
    /// A blank form for a new monitor of `kind`, with sensible defaults.
    pub(crate) fn new(kind: &str) -> Self {
        let kind = if CHECK_TYPES.iter().any(|check| check.value == kind) {
            kind
        } else {
            "http"
        };
        Self {
            kind: kind.to_owned(),
            // A website is worth a look each minute; most jobs run each day.
            interval: if kind == "heartbeat" { "86400" } else { "60" }.into(),
            timeout: "10".into(),
            failure_threshold: "1".into(),
            method: "GET".into(),
            accepted_status: "200-299".into(),
            follow_redirects: Some("on".into()),
            json_expect: "exists".into(),
            port: if kind == "tls" {
                "443".into()
            } else {
                String::new()
            },
            record_type: "A".into(),
            min_days: "14".into(),
            grace: "3600".into(),
            ..Self::default()
        }
    }

    /// The channels ticked to alert for a new monitor.
    pub(crate) fn channels(&self) -> BTreeSet<ChannelId> {
        self.ticked
            .keys()
            .filter_map(|name| name.strip_prefix("channel-")?.parse().ok())
            .map(ChannelId)
            .collect()
    }

    /// The id of the monitor this one was copied from, as the form posts it.
    pub(crate) fn copied_id(&self) -> Option<MonitorId> {
        self.ticked.get("copy")?.parse().ok().map(MonitorId)
    }

    /// The form for a copy of `monitor`, whose name is the caller's to
    /// choose. A header that may hold a password or a token is left out
    /// whole, with its name in [`Self::withheld`]: nothing stands in for it
    /// that could be saved as if it were the secret.
    pub(crate) fn copy_of(monitor: &Monitor) -> Self {
        let mut form = Self::from_monitor(monitor);
        if let Some(http) = monitor.check.http() {
            let (plain, secret): (Vec<_>, Vec<_>) = http
                .headers
                .iter()
                .cloned()
                .partition(|(name, _)| is_plain(name));
            form.headers = header_text(&plain);
            form.withheld = secret.into_iter().map(|(name, _)| name).collect();
        }
        // The form has whole seconds, and none is not a valid timeout.
        if form.timeout == "0" {
            form.timeout = "1".into();
        }
        form
    }

    /// Keeps in [`Self::withheld`] what `copied` left behind and nobody has
    /// entered since, for a form that comes back with errors.
    pub(crate) fn still_withheld(&mut self, copied: &Monitor) {
        if !self.is_http() {
            // The type was changed to one without headers.
            self.withheld.clear();
            return;
        }
        let entered = header_lines(&self.headers).unwrap_or_default();
        self.withheld = Self::copy_of(copied)
            .withheld
            .into_iter()
            .filter(|name| {
                !entered
                    .iter()
                    .any(|(own, _)| own.eq_ignore_ascii_case(name))
            })
            .collect();
    }

    /// The form for an existing monitor.
    pub(crate) fn from_monitor(monitor: &Monitor) -> Self {
        let mut form = Self::new(kind_of(&monitor.check));
        form.name.clone_from(&monitor.name);
        form.interval = monitor.interval.as_secs().to_string();
        form.timeout = monitor.timeout.as_secs().to_string();
        form.failure_threshold = monitor.failure_threshold.to_string();
        if let Some(http) = monitor.check.http() {
            form.url = http.url.to_string();
            form.method = method_name(http.method).to_owned();
            form.headers = header_text(&http.headers);
            form.accepted_status = http
                .accepted_status
                .iter()
                .map(|range| {
                    if range.min == range.max {
                        range.min.to_string()
                    } else {
                        format!("{}-{}", range.min, range.max)
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            form.follow_redirects = http.follow_redirects.then(|| "on".to_owned());
        }
        match &monitor.check {
            Check::Http(_) => {}
            Check::Keyword { keyword, .. } => {
                form.keyword.clone_from(&keyword.text);
                form.keyword_case_sensitive = keyword.case_sensitive.then(|| "on".to_owned());
                form.keyword_absent = (!keyword.present).then(|| "on".to_owned());
            }
            Check::Json { json, .. } => {
                form.json_pointer.clone_from(&json.pointer);
                match &json.expect {
                    JsonExpect::Exists => form.json_expect = "exists".into(),
                    JsonExpect::Equals(value) => {
                        form.json_expect = "equals".into();
                        form.json_value = value.to_string();
                    }
                }
            }
            Check::Tcp(tcp) => {
                form.host.clone_from(&tcp.host);
                form.port = tcp.port.to_string();
            }
            Check::Dns(dns) => {
                form.dns_name.clone_from(&dns.name);
                form.record_type = record_name(dns.record_type).to_owned();
                form.expected_values = dns.expected_values.join("\n");
            }
            Check::Tls(tls) => {
                form.host.clone_from(&tls.host);
                form.port = tls.port.to_string();
                form.sni = tls.sni.clone().unwrap_or_default();
                form.min_days = tls.min_days_remaining.to_string();
            }
            Check::Heartbeat(heartbeat) => {
                form.grace = heartbeat.grace.as_secs().to_string();
            }
        }
        form
    }

    /// Whether this form's check fields equal `shown`'s, as a browser posts
    /// them back (CRLF line breaks, outer spaces on single-line fields).
    fn same_check_as(&self, shown: &Self) -> bool {
        let text = |value: &str| value.replace("\r\n", "\n").replace('\r', "\n");
        let http = || {
            self.url.trim() == shown.url
                && self.method == shown.method
                && text(&self.headers).trim() == text(&shown.headers)
                && self.accepted_status.trim() == shown.accepted_status
                && self.follows_redirects() == shown.follows_redirects()
        };
        self.kind == shown.kind
            && match self.kind.as_str() {
                "http" => http(),
                "keyword" => {
                    http()
                        && self.keyword == shown.keyword
                        && self.keyword_case_sensitive() == shown.keyword_case_sensitive()
                        && self.keyword_absent() == shown.keyword_absent()
                }
                "json" => {
                    http()
                        && self.json_pointer == shown.json_pointer
                        && self.json_expect == shown.json_expect
                        && (self.json_expect != "equals"
                            || self.json_value.trim() == shown.json_value)
                }
                "tcp" => self.host.trim() == shown.host && self.port.trim() == shown.port,
                "dns" => {
                    self.dns_name.trim() == shown.dns_name
                        && self.record_type == shown.record_type
                        && text(&self.expected_values) == text(&shown.expected_values)
                }
                "tls" => {
                    self.host.trim() == shown.host
                        && self.port.trim() == shown.port
                        && self.sni.trim() == shown.sni
                        && self.min_days.trim() == shown.min_days
                }
                "heartbeat" => self.grace.trim() == shown.grace,
                _ => false,
            }
    }

    /// The kinds of check to pick from.
    pub(crate) fn types(&self) -> &'static [CheckType] {
        CHECK_TYPES
    }

    /// This form's kind of check. A form posted with an unknown one shows
    /// none as picked, but still reads as the first.
    pub(crate) fn chosen(&self) -> &'static CheckType {
        CHECK_TYPES
            .iter()
            .find(|check| check.value == self.kind)
            .unwrap_or(&CHECK_TYPES[0])
    }

    /// What the name is for. Only a heartbeat has no address to be named
    /// after.
    pub(crate) fn name_hint(&self) -> &'static str {
        if self.is_active() {
            "Shown in alerts and on status pages. Leave it blank to use the address."
        } else {
            "Shown in alerts and on status pages. A job has no address, so it needs one."
        }
    }

    pub(crate) fn interval_presets(&self) -> &'static [Preset] {
        if self.is_active() {
            CHECK_PRESETS
        } else {
            JOB_PRESETS
        }
    }

    pub(crate) fn grace_presets(&self) -> &'static [Preset] {
        GRACE_PRESETS
    }

    pub(crate) fn method_options(&self) -> Vec<SelectOption> {
        options(METHODS, &self.method)
    }

    pub(crate) fn record_options(&self) -> Vec<SelectOption> {
        options(RECORD_TYPES, &self.record_type)
    }

    pub(crate) fn json_expect_options(&self) -> Vec<SelectOption> {
        options(JSON_EXPECTS, &self.json_expect)
    }

    /// Whether an option most people leave alone was changed, or needs
    /// putting right or entering again, so the form shows them unfolded.
    pub(crate) fn shows_advanced(&self, errors: &FieldErrors) -> bool {
        !self.withheld.is_empty()
            || ["timeout", "method", "accepted_status", "headers", "sni"]
                .iter()
                .any(|field| errors.has(field))
            || self.timeout.trim() != Self::new(&self.kind).timeout
            || (self.is_http() && self.has_request_options())
            || (self.kind == "tls" && !self.sni.trim().is_empty())
    }

    /// Whether the request differs from a plain GET.
    fn has_request_options(&self) -> bool {
        let plain = Self::new(&self.kind);
        self.method != plain.method
            || self.accepted_status.trim() != plain.accepted_status
            || !self.headers.trim().is_empty()
            || !self.follows_redirects()
    }

    /// What "Advanced" holds, said beside it while it is closed.
    pub(crate) fn held(&self) -> Vec<Held> {
        let held = |field, label, value| Held {
            field,
            label,
            value,
        };
        let mut all = Vec::new();
        if self.is_active() {
            let timeout = format!("{} s", self.timeout.trim());
            all.push(held("timeout", "Timeout", timeout));
        }
        if self.is_http() {
            let redirects = if self.follows_redirects() {
                "followed"
            } else {
                "not followed"
            };
            let headers = match lines(&self.headers).len() {
                0 => "none".to_owned(),
                n => n.to_string(),
            };
            all.push(held("method", "Method", self.method.clone()));
            let accepted = self.accepted_status.trim().to_owned();
            all.push(held("accepted_status", "Status codes", accepted));
            all.push(held("headers", "Headers", headers));
            all.push(held("follow_redirects", "Redirects", redirects.to_owned()));
        }
        if self.kind == "tls" {
            let sni = match self.sni.trim() {
                "" => "as above".to_owned(),
                name => name.to_owned(),
            };
            all.push(held("sni", "Server name", sni));
        }
        all
    }

    /// The name it gets when it is saved without one, from the address in
    /// the form so far.
    pub(crate) fn suggested_name(&self) -> String {
        let host = self.host.trim();
        match self.kind.as_str() {
            "http" | "keyword" | "json" => parse_url(self.url.trim())
                .ok()
                .and_then(|url| url.host_str().map(str::to_owned))
                .unwrap_or_default(),
            "tcp" => match self.port.trim().parse() {
                Ok(port) if !host.is_empty() => endpoint(host, port),
                _ => host.to_owned(),
            },
            "tls" => host.to_owned(),
            "dns" => self.dns_name.trim().to_owned(),
            _ => String::new(),
        }
    }

    pub(crate) fn is_http(&self) -> bool {
        matches!(self.kind.as_str(), "http" | "keyword" | "json")
    }

    pub(crate) fn is_active(&self) -> bool {
        self.kind != "heartbeat"
    }

    pub(crate) fn follows_redirects(&self) -> bool {
        checked(self.follow_redirects.as_ref())
    }

    pub(crate) fn keyword_case_sensitive(&self) -> bool {
        checked(self.keyword_case_sensitive.as_ref())
    }

    pub(crate) fn keyword_absent(&self) -> bool {
        checked(self.keyword_absent.as_ref())
    }

    /// The monitor the form describes, or every field's problem. Runs
    /// [`Monitor::validate`] too, so its errors show on their fields.
    ///
    /// When editing `existing`, fields posted back as the edit form showed
    /// them keep their stored values, so saving an unchanged form changes
    /// nothing. The form cannot show every value exactly: timeouts and grace
    /// periods are whole seconds there, a JSON value is re-spelled, and a
    /// TXT value containing a line break spans two lines.
    pub(crate) fn to_monitor(
        &self,
        id: MonitorId,
        paused: bool,
        existing: Option<&Monitor>,
    ) -> Result<Monitor, FieldErrors> {
        let shown = existing.map(|monitor| (monitor, Self::from_monitor(monitor)));
        let mut errors = FieldErrors::default();
        let interval = number::<u32>(&self.interval, "interval", &mut errors).and_then(|secs| {
            match Interval::from_secs(secs) {
                Ok(interval) => Some(interval),
                Err(error) => {
                    errors.add("interval", sentence(&error.to_string()));
                    None
                }
            }
        });
        let timeout = match &shown {
            Some((existing, shown))
                if !self.is_active() || self.timeout.trim() == shown.timeout =>
            {
                Some(existing.timeout)
            }
            _ if self.is_active() => {
                number::<u64>(&self.timeout, "timeout", &mut errors).map(Duration::from_secs)
            }
            _ => Some(Duration::from_secs(10)),
        };
        let threshold = number::<u32>(&self.failure_threshold, "failure_threshold", &mut errors)
            .and_then(|n| {
                let threshold = NonZeroU32::new(n);
                if threshold.is_none() {
                    errors.add("failure_threshold", "Use 1 or more.");
                }
                threshold
            });
        let check = match &shown {
            Some((existing, shown)) if self.same_check_as(shown) => Some(existing.check.clone()),
            _ => self.check(&mut errors),
        };
        let (Some(interval), Some(timeout), Some(failure_threshold), Some(check)) =
            (interval, timeout, threshold, check)
        else {
            return Err(errors);
        };
        let name = match self.name.trim() {
            "" => name_for(&check),
            name => name.to_owned(),
        };
        let monitor = Monitor {
            id,
            name,
            check,
            interval,
            timeout,
            failure_threshold,
            paused,
        };
        if let Err(error) = monitor.validate() {
            errors.add(field_of(&error), sentence(&error.to_string()));
        }
        if errors.is_empty() {
            Ok(monitor)
        } else {
            Err(errors)
        }
    }

    fn check(&self, errors: &mut FieldErrors) -> Option<Check> {
        match self.kind.as_str() {
            "http" => self.http(errors).map(Check::Http),
            "keyword" => {
                let http = self.http(errors)?;
                Some(Check::Keyword {
                    http,
                    keyword: KeywordMatch {
                        text: self.keyword.clone(),
                        case_sensitive: self.keyword_case_sensitive(),
                        present: !self.keyword_absent(),
                    },
                })
            }
            "json" => {
                let http = self.http(errors);
                let expect = match self.json_expect.as_str() {
                    "equals" => match serde_json::from_str::<Value>(self.json_value.trim()) {
                        Ok(value) => Some(JsonExpect::Equals(value)),
                        Err(_) => {
                            errors.add(
                                "json_value",
                                "Enter a JSON value, such as true, 200 or \"ok\" with quotes.",
                            );
                            None
                        }
                    },
                    _ => Some(JsonExpect::Exists),
                };
                Some(Check::Json {
                    http: http?,
                    json: JsonMatch {
                        pointer: self.json_pointer.trim().to_owned(),
                        expect: expect?,
                    },
                })
            }
            "tcp" => {
                let host = self.server(errors);
                let port = self.port(errors);
                Some(Check::Tcp(TcpCheck {
                    host: host?,
                    port: port?,
                }))
            }
            "dns" => {
                let record_type = match self.record_type.as_str() {
                    "AAAA" => DnsRecordType::Aaaa,
                    "CNAME" => DnsRecordType::Cname,
                    "MX" => DnsRecordType::Mx,
                    "TXT" => DnsRecordType::Txt,
                    "NS" => DnsRecordType::Ns,
                    _ => DnsRecordType::A,
                };
                let name = filled(
                    &self.dns_name,
                    "dns_name",
                    "Enter the domain, such as example.com.",
                    errors,
                );
                Some(Check::Dns(DnsCheck {
                    name: name?,
                    record_type,
                    // TXT values match byte for byte, outer spaces included.
                    expected_values: if record_type == DnsRecordType::Txt {
                        exact_lines(&self.expected_values)
                    } else {
                        lines(&self.expected_values)
                    },
                }))
            }
            "tls" => {
                let host = self.server(errors);
                let port = self.port(errors);
                let min_days = number::<u32>(&self.min_days, "min_days", errors);
                let sni = self.sni.trim();
                Some(Check::Tls(TlsCheck {
                    host: host?,
                    port: port?,
                    sni: (!sni.is_empty()).then(|| sni.to_owned()),
                    min_days_remaining: min_days?,
                }))
            }
            "heartbeat" => {
                let grace = number::<u64>(&self.grace, "grace", errors)?;
                Some(Check::Heartbeat(HeartbeatCheck {
                    grace: Duration::from_secs(grace),
                }))
            }
            _ => {
                errors.add("type", "Choose a check type.");
                None
            }
        }
    }

    fn server(&self, errors: &mut FieldErrors) -> Option<String> {
        let message = "Enter the server, such as example.com.";
        filled(&self.host, "host", message, errors)
    }

    fn port(&self, errors: &mut FieldErrors) -> Option<u16> {
        number::<u16>(&self.port, "port", errors)
    }

    fn http(&self, errors: &mut FieldErrors) -> Option<HttpCheck> {
        let url = match self.url.trim() {
            "" => Err("Enter the address, such as example.com."),
            typed => parse_url(typed)
                .map_err(|_| "That is not a web address. Try something like example.com."),
        };
        let url = url.map_err(|message| errors.add("url", message)).ok();
        let method = match self.method.as_str() {
            "HEAD" => HttpMethod::Head,
            _ => HttpMethod::Get,
        };
        let headers = match header_lines(&self.headers) {
            Ok(headers) => Some(headers),
            Err(message) => {
                errors.add("headers", sentence(message));
                None
            }
        };
        let accepted_status = match status_ranges(&self.accepted_status) {
            Some(ranges) => Some(ranges),
            None => {
                errors.add(
                    "accepted_status",
                    "Use status codes and ranges separated by commas, such as 200-299, 301.",
                );
                None
            }
        };
        Some(HttpCheck {
            url: url?,
            method,
            headers: headers?,
            accepted_status: accepted_status?,
            follow_redirects: self.follows_redirects(),
        })
    }
}

/// The form's `type` for a check.
pub(crate) fn kind_of(check: &Check) -> &'static str {
    match check {
        Check::Http(_) => "http",
        Check::Keyword { .. } => "keyword",
        Check::Json { .. } => "json",
        Check::Tcp(_) => "tcp",
        Check::Dns(_) => "dns",
        Check::Tls(_) => "tls",
        Check::Heartbeat(_) => "heartbeat",
    }
}

/// A short name for a check's type, for lists.
pub(crate) fn kind_label(check: &Check) -> &'static str {
    match check {
        Check::Http(_) => "HTTP",
        Check::Keyword { .. } => "Keyword",
        Check::Json { .. } => "JSON",
        Check::Tcp(_) => "TCP",
        Check::Dns(_) => "DNS",
        Check::Tls(_) => "TLS",
        Check::Heartbeat(_) => "Heartbeat",
    }
}

/// The URL as typed, or with `https://` when it names no scheme:
/// "example.com" means the website there. `localhost:3000` would parse as a
/// URL of the scheme `localhost`, so what counts is how a URL starts.
pub(crate) fn with_scheme(typed: &str) -> Cow<'_, str> {
    let is_web = |scheme: &str| {
        ["http", "https"]
            .iter()
            .any(|web| scheme.eq_ignore_ascii_case(web))
    };
    let has_scheme = typed.split_once(':').is_some_and(|(scheme, rest)| {
        rest.starts_with("//") && !scheme.contains(['/', '?', '#']) || is_web(scheme)
    });
    // "http//example.com" lacks its colon: `http` is not the host.
    let lacks_colon = typed
        .split_once("//")
        .is_some_and(|(start, _)| is_web(start.trim_end_matches(';')));
    if typed.is_empty() || has_scheme || lacks_colon {
        Cow::Borrowed(typed)
    } else {
        Cow::Owned(format!("https://{typed}"))
    }
}

fn parse_url(typed: &str) -> Result<Url, url::ParseError> {
    // Without a scheme still, it lacks only its colon, which
    // `Url::parse` refuses as a relative URL.
    Url::parse(&with_scheme(typed))
}

/// Something typed into quick search that a new monitor could check: a web
/// address, a host or a host and port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Address {
    /// A URL, with its scheme.
    Web(String),
    Port {
        host: String,
        port: u16,
    },
}

impl Address {
    /// The longest one read. With a scheme added it is still short enough
    /// to be a starting value of the form.
    const MAX: usize = 2000;

    /// Reads `typed`, if the form for a new monitor would accept it. A
    /// single word such as "orders" is a search, not a host, unless it has
    /// a port.
    pub(crate) fn parse(typed: &str) -> Option<Self> {
        let typed = typed.trim();
        if typed.is_empty() || typed.len() > Self::MAX || typed.contains(char::is_whitespace) {
            return None;
        }
        let address = Self::port(typed).or_else(|| Self::web(typed))?;
        // What the form would say to it.
        let mut form = MonitorForm::new(address.form_type());
        match &address {
            Self::Web(url) => form.url.clone_from(url),
            Self::Port { host, port } => {
                form.host.clone_from(host);
                form.port = port.to_string();
            }
        }
        form.to_monitor(MonitorId(0), false, None).ok()?;
        Some(address)
    }

    /// `host:port`, with an IPv6 address in brackets.
    fn port(typed: &str) -> Option<Self> {
        let (host, port) = typed.rsplit_once(':')?;
        let port = port.parse().ok().filter(|port| *port > 0)?;
        let host = match host.strip_prefix('[') {
            Some(rest) => {
                let inner = rest.strip_suffix(']')?;
                inner.parse::<Ipv6Addr>().ok()?;
                inner
            }
            // "12:30" is a time.
            None if host.contains(':') || host.chars().all(|c| c.is_ascii_digit()) => return None,
            None => host,
        };
        Some(Self::Port {
            host: host.to_owned(),
            port,
        })
    }

    fn web(typed: &str) -> Option<Self> {
        if typed.parse::<Ipv6Addr>().is_ok() {
            return Some(Self::Web(format!("https://[{typed}]")));
        }
        let url = with_scheme(typed);
        let named = match &url {
            Cow::Borrowed(_) => true,
            Cow::Owned(_) => {
                let host = typed.split(['/', '?', '#', ':']).next().unwrap_or(typed);
                is_host(host)
            }
        };
        named.then(|| Self::Web(url.into_owned()))
    }

    fn form_type(&self) -> &'static str {
        match self {
            Self::Web(_) => "http",
            Self::Port { .. } => "tcp",
        }
    }

    /// What a monitor for it checks, in a word or two.
    pub(crate) fn kind(&self) -> &'static str {
        match self {
            Self::Web(_) => "Website",
            Self::Port { .. } => "TCP port",
        }
    }

    /// The address to show.
    pub(crate) fn shown(&self) -> String {
        match self {
            Self::Web(url) => url.strip_prefix("https://").unwrap_or(url).to_owned(),
            Self::Port { host, port } => endpoint(host, *port),
        }
    }

    /// The form for a new monitor with the address filled in.
    pub(crate) fn new_monitor_path(&self) -> String {
        let path = String::from("/monitors/new?");
        let end = path.len();
        let mut query = url::form_urlencoded::Serializer::for_suffix(path, end);
        match self {
            Self::Web(url) => query.append_pair("url", url),
            Self::Port { host, port } => query
                .append_pair("type", "tcp")
                .append_pair("host", host)
                .append_pair("port", &port.to_string()),
        };
        query.finish()
    }
}

/// Whether a word without a scheme or port is meant as a host: an IPv4
/// address, `localhost`, or a name with a dot and an ending such as `com`.
fn is_host(word: &str) -> bool {
    let ending = word.trim_end_matches('.').rsplit_once('.');
    word.eq_ignore_ascii_case("localhost")
        || word.parse::<Ipv4Addr>().is_ok()
        || ending.is_some_and(|(name, ending)| {
            !name.is_empty()
                && ending.chars().count() >= 2
                && !ending.starts_with(|c: char| c.is_ascii_digit())
        })
}

/// The name of a monitor saved without one: the host it checks. Never a
/// path or query, which may hold a secret, since status pages can show a
/// monitor's name. Empty for a heartbeat, which has no address.
fn name_for(check: &Check) -> String {
    let name = match check {
        Check::Http(http) | Check::Keyword { http, .. } | Check::Json { http, .. } => {
            http.url.host_str().unwrap_or_default().to_owned()
        }
        Check::Tcp(tcp) => endpoint(&tcp.host, tcp.port),
        Check::Dns(dns) => dns.name.clone(),
        Check::Tls(tls) => tls.host.clone(),
        Check::Heartbeat(_) => return String::new(),
    };
    // No address, which validation refuses. It must blame the address, not
    // the optional name, which it looks at first.
    if name.is_empty() {
        "unnamed".to_owned()
    } else {
        name
    }
}

/// What a check looks at, for signed-in pages only: never on status pages.
pub(crate) fn target(check: &Check) -> String {
    match check {
        Check::Http(http) | Check::Keyword { http, .. } | Check::Json { http, .. } => {
            http.url.to_string()
        }
        Check::Tcp(tcp) => endpoint(&tcp.host, tcp.port),
        Check::Dns(dns) => format!("{} {}", record_name(dns.record_type), dns.name),
        Check::Tls(tls) => endpoint(tls.sni.as_deref().unwrap_or(&tls.host), tls.port),
        Check::Heartbeat(_) => "Pinged by your job".to_owned(),
    }
}

/// A field that may not be empty, trimmed.
fn filled(
    value: &str,
    field: &'static str,
    message: &'static str,
    errors: &mut FieldErrors,
) -> Option<String> {
    let value = value.trim();
    if value.is_empty() {
        errors.add(field, message);
        return None;
    }
    Some(value.to_owned())
}

pub(crate) fn endpoint(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

fn method_name(method: HttpMethod) -> &'static str {
    match method {
        HttpMethod::Get => "GET",
        HttpMethod::Head => "HEAD",
    }
}

fn record_name(record: DnsRecordType) -> &'static str {
    match record {
        DnsRecordType::A => "A",
        DnsRecordType::Aaaa => "AAAA",
        DnsRecordType::Cname => "CNAME",
        DnsRecordType::Mx => "MX",
        DnsRecordType::Txt => "TXT",
        DnsRecordType::Ns => "NS",
    }
}

/// The form field a validation error belongs to.
fn field_of(error: &ValidationError) -> &'static str {
    match error {
        ValidationError::EmptyName => "name",
        ValidationError::UnsupportedScheme
        | ValidationError::MissingHost
        | ValidationError::UrlCredentials => "url",
        ValidationError::TimeoutOutOfRange | ValidationError::TimeoutNotBelowInterval => "timeout",
        ValidationError::NoAcceptedStatus | ValidationError::InvalidStatusRange => {
            "accepted_status"
        }
        ValidationError::TooManyHeaders | ValidationError::InvalidHeader => "headers",
        ValidationError::BodyNeedsGet => "method",
        ValidationError::InvalidKeyword => "keyword",
        ValidationError::InvalidJsonPointer => "json_pointer",
        ValidationError::InvalidHost => "host",
        ValidationError::InvalidPort => "port",
        ValidationError::InvalidDnsName => "dns_name",
        ValidationError::TooManyDnsExpectedValues | ValidationError::DnsExpectedValueTooLong => {
            "expected_values"
        }
        ValidationError::InvalidSni => "sni",
        ValidationError::TlsMinDaysOutOfRange => "min_days",
        ValidationError::HeartbeatGraceOutOfRange => "grace",
        _ => "",
    }
}

/// `200-299, 301` as ranges; `None` if any part does not parse.
fn status_ranges(text: &str) -> Option<Vec<StatusRange>> {
    text.split([',', ' ', '\n'])
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .map(|part| match part.split_once('-') {
            Some((min, max)) => Some(StatusRange {
                min: min.trim().parse().ok()?,
                max: max.trim().parse().ok()?,
            }),
            None => part.parse().ok().map(StatusRange::single),
        })
        .collect()
}

/// A whole number from a field, or a message on it.
fn number<T: std::str::FromStr>(
    text: &str,
    field: &'static str,
    errors: &mut FieldErrors,
) -> Option<T> {
    let parsed = text.trim().parse().ok();
    if parsed.is_none() {
        errors.add(field, "Enter a whole number.");
    }
    parsed
}

fn sentence(message: &str) -> String {
    crate::error::sentence(message)
}

#[cfg(test)]
mod tests {
    use uptimefish_core::MonitorId;

    use super::*;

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

    fn http() -> HttpCheck {
        HttpCheck {
            url: Url::parse("https://example.com/health").unwrap(),
            method: HttpMethod::Get,
            headers: vec![("Accept".into(), "application/json".into())],
            accepted_status: vec![StatusRange::SUCCESS, StatusRange::single(301)],
            follow_redirects: false,
        }
    }

    /// Every check type survives a trip through the form.
    #[test]
    fn every_type_round_trips() {
        let checks = [
            Check::Http(http()),
            Check::Keyword {
                http: http(),
                keyword: KeywordMatch {
                    text: "ok".into(),
                    case_sensitive: true,
                    present: false,
                },
            },
            Check::Json {
                http: http(),
                json: JsonMatch {
                    pointer: "/status".into(),
                    expect: JsonExpect::Equals(serde_json::json!("ok")),
                },
            },
            Check::Tcp(TcpCheck {
                host: "db.example.com".into(),
                port: 5432,
            }),
            Check::Dns(DnsCheck {
                name: "example.com".into(),
                record_type: DnsRecordType::Mx,
                expected_values: vec!["mail.example.com.".into()],
            }),
            Check::Tls(TlsCheck {
                host: "example.com".into(),
                port: 443,
                sni: Some("www.example.com".into()),
                min_days_remaining: 21,
            }),
            Check::Heartbeat(HeartbeatCheck {
                grace: Duration::from_secs(120),
            }),
        ];
        assert_eq!(checks.len(), CHECK_TYPES.len());
        for check in checks {
            let original = monitor(check);
            let form = MonitorForm::from_monitor(&original);
            let parsed = form.to_monitor(MonitorId(1), false, None).unwrap();
            assert_eq!(parsed, original, "{}", form.kind);
        }
    }

    /// Values the form cannot show exactly survive saving an unchanged form.
    #[test]
    fn saving_unchanged_keeps_stored_values() {
        let mut original = monitor(Check::Dns(DnsCheck {
            name: "example.com".into(),
            record_type: DnsRecordType::Txt,
            expected_values: vec![" ready ".into(), "v=spf1 -all".into()],
        }));
        original.timeout = Duration::from_millis(2_500);
        let mut form = MonitorForm::from_monitor(&original);
        // As a browser posts a textarea back.
        form.expected_values = form.expected_values.replace('\n', "\r\n");
        form.name = "Renamed".into();
        let parsed = form
            .to_monitor(original.id, false, Some(&original))
            .unwrap();
        assert_eq!(parsed.check, original.check);
        assert_eq!(parsed.timeout, original.timeout);
        assert_eq!(parsed.name, "Renamed");

        // An edited TXT value keeps its outer spaces.
        form.expected_values = " ready \r\n  set ".into();
        let parsed = form
            .to_monitor(original.id, false, Some(&original))
            .unwrap();
        let Check::Dns(dns) = &parsed.check else {
            panic!("not DNS");
        };
        assert_eq!(dns.expected_values, [" ready ", "  set "]);
        assert_eq!(parsed.timeout, original.timeout);

        // A changed timeout or JSON spelling still applies.
        let mut json = monitor(Check::Json {
            http: http(),
            json: JsonMatch {
                pointer: "/n".into(),
                expect: JsonExpect::Equals(serde_json::json!(1.5)),
            },
        });
        json.timeout = Duration::from_millis(2_500);
        let mut form = MonitorForm::from_monitor(&json);
        form.timeout = "3".into();
        form.json_value = "2".into();
        let parsed = form.to_monitor(json.id, false, Some(&json)).unwrap();
        assert_eq!(parsed.timeout, Duration::from_secs(3));
        assert_ne!(parsed.check, json.check);
    }

    /// TXT values with line breaks can't be shown one per line; an unchanged
    /// save keeps them whole, even when splitting them would be invalid.
    #[test]
    fn saving_unchanged_keeps_multiline_txt_values() {
        let mut values: Vec<String> = (1..32).map(|i| format!("v{i}")).collect();
        values.push("line1\r\nline2\rline3\nline4".into());
        let original = monitor(Check::Dns(DnsCheck {
            name: "example.com".into(),
            record_type: DnsRecordType::Txt,
            expected_values: values,
        }));
        original.validate().unwrap();
        let mut form = MonitorForm::from_monitor(&original);
        // A textarea shows any line break as LF and posts each back as CRLF.
        form.expected_values = form
            .expected_values
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\n', "\r\n");
        form.name = "Renamed".into();
        let parsed = form
            .to_monitor(original.id, false, Some(&original))
            .unwrap();
        assert_eq!(parsed.check, original.check);
        assert_eq!(parsed.name, "Renamed");
    }

    #[test]
    fn errors_land_on_their_fields() {
        let mut form = MonitorForm::new("http");
        form.name = " ".into();
        form.url = "not a url".into();
        form.interval = "5".into();
        form.accepted_status = "abc".into();
        let errors = form.to_monitor(MonitorId(0), false, None).unwrap_err();
        assert!(errors.has("url"));
        assert!(errors.has("interval"));
        assert!(errors.has("accepted_status"));

        let mut form = MonitorForm::new("http");
        form.name = " ".into();
        form.url = "ftp://example.com".into();
        let errors = form.to_monitor(MonitorId(0), false, None).unwrap_err();
        assert!(errors.has("url"), "{errors:?}");

        // Only a heartbeat has no address to take its name from.
        let form = MonitorForm::new("heartbeat");
        let errors = form.to_monitor(MonitorId(0), false, None).unwrap_err();
        assert!(errors.has("name"), "{errors:?}");

        let mut form = MonitorForm::new("json");
        form.name = "API".into();
        form.url = "https://example.com".into();
        form.json_expect = "equals".into();
        form.json_value = "unquoted".into();
        assert!(
            form.to_monitor(MonitorId(0), false, None)
                .unwrap_err()
                .has("json_value")
        );

        let mut form = MonitorForm::new("tcp");
        form.name = "DB".into();
        form.host = "db.example.com".into();
        form.port = "70000".into();
        assert!(
            form.to_monitor(MonitorId(0), false, None)
                .unwrap_err()
                .has("port")
        );
    }

    /// Status pages can show a monitor's name, so a URL's path and query,
    /// which may hold a secret, never become one.
    #[test]
    fn a_blank_name_is_the_host() {
        let named = |kind: &str, set: fn(&mut MonitorForm)| {
            let mut form = MonitorForm::new(kind);
            set(&mut form);
            form.to_monitor(MonitorId(0), false, None).unwrap().name
        };
        assert_eq!(
            named("http", |form| form.url =
                "https://shop.example/a?key=s3cret".into()),
            "shop.example"
        );
        assert_eq!(
            named("tcp", |form| {
                form.host = "db.example".into();
                form.port = "5432".into();
            }),
            "db.example:5432"
        );
        assert_eq!(
            named("tls", |form| form.host = "www.example".into()),
            "www.example"
        );
    }

    /// With both left blank, the address is what is missing.
    #[test]
    fn a_blank_name_is_only_blamed_without_an_address() {
        for (kind, field) in [
            ("http", "url"),
            ("tls", "host"),
            ("dns", "dns_name"),
            ("heartbeat", "name"),
        ] {
            let form = MonitorForm::new(kind);
            let errors = form.to_monitor(MonitorId(0), false, None).unwrap_err();
            assert!(errors.has(field), "{kind}");
            assert_eq!(errors.has("name"), field == "name", "{kind}");
        }
    }

    #[test]
    fn an_address_without_a_scheme_is_https() {
        let url = |typed: &str| {
            let mut form = MonitorForm::new("http");
            form.url = typed.into();
            form.to_monitor(MonitorId(0), false, None)
                .map(|monitor| target(&monitor.check))
        };
        assert_eq!(url(" shop.example ").unwrap(), "https://shop.example/");
        assert_eq!(
            url("shop.example:8443/health?a=b").unwrap(),
            "https://shop.example:8443/health?a=b"
        );
        assert_eq!(url("http://shop.example/").unwrap(), "http://shop.example/");
        assert_eq!(url("localhost:3000").unwrap(), "https://localhost:3000/");
        // The slashes a browser forgives, and a URL inside the query.
        assert_eq!(
            url("https:/shop.example/a").unwrap(),
            "https://shop.example/a"
        );
        assert_eq!(url("HTTP:shop.example").unwrap(), "http://shop.example/");
        assert_eq!(
            url("shop.example/?to=http://a.example").unwrap(),
            "https://shop.example/?to=http://a.example"
        );
        for typed in [
            "",
            "not a url",
            "ftp://shop.example",
            "javascript:alert(1)",
            "http//shop.example",
            "HTTPS//shop.example/a",
            "https;//shop.example",
        ] {
            assert!(url(typed).unwrap_err().has("url"), "{typed}");
        }
        // Hosts and paths that only look like one of those.
        assert_eq!(url("http/a").unwrap(), "https://http/a");
        assert_eq!(url("https.example//a").unwrap(), "https://https.example//a");
    }

    #[test]
    fn an_address_is_told_from_words() {
        for (typed, shown, kind) in [
            (
                "https://shop.example/a?b=1",
                "shop.example/a?b=1",
                "Website",
            ),
            ("http://shop.example", "http://shop.example", "Website"),
            ("http://nas:8080/x", "http://nas:8080/x", "Website"),
            ("shop.example/health", "shop.example/health", "Website"),
            ("münchen.example", "münchen.example", "Website"),
            ("localhost", "localhost", "Website"),
            ("192.168.1.4", "192.168.1.4", "Website"),
            ("fd7a::9", "[fd7a::9]", "Website"),
            ("nas:22", "nas:22", "TCP port"),
            ("192.168.1.4:22", "192.168.1.4:22", "TCP port"),
            ("[fd7a::9]:22", "[fd7a::9]:22", "TCP port"),
        ] {
            let address = Address::parse(typed).unwrap_or_else(|| panic!("{typed}"));
            assert_eq!((&*address.shown(), address.kind()), (shown, kind));
        }
        let long = format!("https://shop.example/{}", "a".repeat(Address::MAX));
        for typed in [
            "",
            "orders",
            "shop.example down",
            "12:30",
            "1.2.3",
            "v1.2",
            "nas:",
            ":22",
            "nas:0",
            "nas:65536",
            "[nas]:22",
            "ftp://shop.example",
            "http//shop.example",
            "me@shop.example",
            "https://me:secret@shop.example",
            "/monitors",
            &long,
        ] {
            assert_eq!(Address::parse(typed), None, "{typed}");
        }
    }

    #[test]
    fn a_copy_leaves_headers_that_may_be_secret_behind() {
        let mut check = http();
        check.headers.push(("X-Token".into(), "s3cret".into()));
        check.headers.push(("cookie".into(), "id=s3cret".into()));
        let original = monitor(Check::Http(check));
        let mut copy = MonitorForm::copy_of(&original);
        assert_eq!(copy.headers, "Accept: application/json");
        assert_eq!(copy.withheld, ["X-Token", "cookie"]);
        assert!(copy.shows_advanced(&FieldErrors::default()));
        // One entered again is no longer missing.
        copy.headers.push_str("\nCookie: id=new");
        copy.still_withheld(&original);
        assert_eq!(copy.withheld, ["X-Token"]);
    }

    #[test]
    fn unknown_types_fall_back_to_http() {
        assert_eq!(MonitorForm::new("gopher").kind, "http");
        assert_eq!(MonitorForm::new("tls").port, "443");
    }

    #[test]
    fn status_range_parsing() {
        assert_eq!(
            status_ranges("200-299, 301 418").unwrap(),
            vec![
                StatusRange::SUCCESS,
                StatusRange::single(301),
                StatusRange::single(418)
            ]
        );
        assert!(status_ranges("2xx").is_none());
        assert_eq!(status_ranges("").unwrap(), vec![]);
    }
}

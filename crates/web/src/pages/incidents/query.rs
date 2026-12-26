//! The Incidents list's filters and page, as its URL has them, so that any
//! view of it can be bookmarked, shared and gone back to.

use std::time::Duration;

use uptimefish_core::{MonitorId, Timestamp};
use uptimefish_storage::IncidentFilter;

use crate::pages::PageQuery;
use crate::pages::dashboard::query::Active;

/// The longest search storage takes, in bytes.
const MAX_SEARCH: usize = 200;

/// How far back the list goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Since {
    Day,
    Week,
    Month,
    Quarter,
}

impl Since {
    /// Each with its key, its label and its length in days.
    const ALL: [(Since, &'static str, &'static str, u64); 4] = [
        (Since::Day, "24h", "Last 24 hours", 1),
        (Since::Week, "7d", "Last 7 days", 7),
        (Since::Month, "30d", "Last 30 days", 30),
        (Since::Quarter, "90d", "Last 90 days", 90),
    ];

    fn row(self) -> &'static (Since, &'static str, &'static str, u64) {
        Self::ALL
            .iter()
            .find(|(since, ..)| *since == self)
            .unwrap_or(&Self::ALL[0])
    }

    fn start(self, now: Timestamp) -> Timestamp {
        let length = Duration::from_secs(self.row().3 * 86_400);
        let length = i64::try_from(length.as_millis()).unwrap_or(i64::MAX);
        Timestamp::from_unix_millis(now.as_unix_millis().saturating_sub(length))
    }
}

/// The filters and the page, from the query string. Anything unknown in it
/// is left out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ListQuery {
    /// `Some(true)` for ongoing incidents, `Some(false)` for resolved ones.
    pub open: Option<bool>,
    pub q: String,
    pub monitor: Option<MonitorId>,
    pub since: Option<Since>,
    page: Option<u32>,
}

impl ListQuery {
    pub(crate) fn parse(raw: Option<&str>) -> Self {
        let mut query = Self::default();
        for (key, value) in url::form_urlencoded::parse(raw.unwrap_or("").as_bytes()) {
            match &*key {
                "status" => {
                    query.open = match &*value {
                        "open" => Some(true),
                        "resolved" => Some(false),
                        _ => None,
                    }
                }
                "q" => query.q = search(&value),
                "monitor" => query.monitor = value.parse().ok().map(MonitorId),
                "since" => {
                    query.since = Since::ALL
                        .iter()
                        .find(|(_, key, ..)| *key == value)
                        .map(|(since, ..)| *since);
                }
                "page" => query.page = value.parse().ok(),
                _ => {}
            }
        }
        query
    }

    /// The page asked for, counted from 1.
    pub(crate) fn page(&self) -> u32 {
        PageQuery { page: self.page }.number()
    }

    /// What storage is asked for, whatever the status.
    pub(crate) fn filter(&self, now: Timestamp) -> IncidentFilter {
        IncidentFilter {
            open: None,
            monitor: self.monitor,
            since: self.since.map(|since| since.start(now)),
            text: (!self.q.is_empty()).then(|| self.q.clone()),
            ..IncidentFilter::default()
        }
    }

    /// The query string without `?` and without the page.
    fn encode(&self) -> url::form_urlencoded::Serializer<'static, String> {
        let mut out = url::form_urlencoded::Serializer::new(String::new());
        if let Some(status) = self.status() {
            out.append_pair("status", status);
        }
        if !self.q.is_empty() {
            out.append_pair("q", &self.q);
        }
        if let Some(monitor) = self.monitor {
            out.append_pair("monitor", &monitor.get().to_string());
        }
        if let Some(since) = self.since {
            out.append_pair("since", since.row().1);
        }
        out
    }

    fn link(path: &str, mut query: url::form_urlencoded::Serializer<'static, String>) -> String {
        match query.finish() {
            query if query.is_empty() => path.to_owned(),
            query => format!("{path}?{query}"),
        }
    }

    /// The list's first page with these filters.
    pub(crate) fn href(&self) -> String {
        Self::link("/incidents", self.encode())
    }

    fn paged(&self, path: &str, page: u32) -> String {
        let mut query = self.encode();
        if page > 1 {
            query.append_pair("page", &page.to_string());
        }
        Self::link(path, query)
    }

    /// Another page with the same filters.
    pub(crate) fn page_href(&self, page: u32) -> String {
        self.paged("/incidents", page)
    }

    /// Where a page asks for its own refresh.
    pub(crate) fn live_href(&self, page: u32) -> String {
        self.paged("/incidents/live", page)
    }

    /// `status`'s value, when the list has one status only.
    pub(crate) fn status(&self) -> Option<&'static str> {
        self.open.map(|open| if open { "open" } else { "resolved" })
    }

    /// The link for a status chip: `None` is All.
    pub(crate) fn chip_href(&self, open: Option<bool>) -> String {
        Self {
            open,
            ..self.clone()
        }
        .href()
    }

    /// The Period menu's choices: key, label and whether it is chosen.
    pub(crate) fn periods(&self) -> Vec<(&'static str, &'static str, bool)> {
        Since::ALL
            .iter()
            .map(|(since, key, label, _)| (*key, *label, self.since == Some(*since)))
            .collect()
    }

    /// Whether the search, the monitor or the period narrows the list. The
    /// status is left out: its chips always show what it leaves out.
    pub(crate) fn is_narrowed(&self) -> bool {
        !self.q.is_empty() || self.monitor.is_some() || self.since.is_some()
    }

    /// The filters in force but the status, each with the link that takes it
    /// away.
    pub(crate) fn active(&self, monitor: Option<&str>) -> Vec<Active> {
        let mut out = Vec::new();
        if !self.q.is_empty() {
            out.push(Active {
                kind: "Search",
                label: format!("“{}”", self.q),
                href: Self {
                    q: String::new(),
                    ..self.clone()
                }
                .href(),
            });
        }
        if self.monitor.is_some() {
            out.push(Active {
                kind: "Monitor",
                label: monitor.unwrap_or_default().to_owned(),
                href: Self {
                    monitor: None,
                    ..self.clone()
                }
                .href(),
            });
        }
        if let Some(since) = self.since {
            out.push(Active {
                kind: "Period",
                label: since.row().2.to_owned(),
                href: Self {
                    since: None,
                    ..self.clone()
                }
                .href(),
            });
        }
        out
    }
}

/// What was typed, as far as storage takes it.
fn search(text: &str) -> String {
    let mut out = String::new();
    for c in text.trim().chars().filter(|c| *c != '\0') {
        if out.len() + c.len_utf8() > MAX_SEARCH {
            break;
        }
        out.push(c);
    }
    out.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(raw: &str) -> ListQuery {
        ListQuery::parse(Some(raw))
    }

    #[test]
    fn queries_round_trip() {
        let full = "status=open&q=a+b%26c&monitor=7&since=30d";
        let query = parse(full);
        assert_eq!(query.href(), format!("/incidents?{full}"));
        assert_eq!(query.page_href(1), query.href());
        assert_eq!(query.page_href(3), format!("/incidents?{full}&page=3"));
        assert_eq!(query.live_href(3), format!("/incidents/live?{full}&page=3"));
        assert_eq!(
            query.chip_href(Some(false)),
            "/incidents?status=resolved&q=a+b%26c&monitor=7&since=30d"
        );
        assert_eq!(
            query.chip_href(None),
            "/incidents?q=a+b%26c&monitor=7&since=30d"
        );
        assert_eq!(ListQuery::default().href(), "/incidents");
        assert_eq!(ListQuery::default().live_href(1), "/incidents/live");
        assert_eq!(parse("page=2").page(), 2);
    }

    #[test]
    fn unknown_values_are_left_out() {
        let junk = parse(
            "status=bogus&q=++&monitor=x&monitor=-1&since=5y&page=two&page=-1&sort=<script>&&=",
        );
        assert_eq!(junk, ListQuery::default());
        assert_eq!(junk.page(), 1);
        assert_eq!(parse("page=0").page(), 1);
        assert_eq!(parse("page=99999999999").page(), 1);
        // The form sends the fields nobody filled in as well.
        assert_eq!(parse("status=&q=&monitor=&since=").href(), "/incidents");
    }

    #[test]
    fn a_search_stays_within_what_storage_takes() {
        let long = "ü".repeat(150);
        let query = parse(&format!("q={long}%00"));
        assert_eq!(query.q.len(), 200);
        assert_eq!(parse("q=a%00b").q, "ab");
        assert_eq!(parse("q=%00").q, "");
    }

    #[test]
    fn a_period_counts_back_from_now() {
        let now = Timestamp::from_unix_millis(100 * 86_400_000);
        let since = |raw| parse(raw).filter(now).since;
        assert_eq!(since(""), None);
        assert_eq!(
            since("since=24h"),
            Some(Timestamp::from_unix_millis(99 * 86_400_000))
        );
        assert_eq!(
            since("since=90d"),
            Some(Timestamp::from_unix_millis(10 * 86_400_000))
        );
    }

    #[test]
    fn active_filters_can_be_taken_away_one_by_one() {
        let query = parse("status=open&q=503&monitor=7&since=7d&page=4");
        let active = query.active(Some("Orders API"));
        let shown: Vec<_> = active
            .iter()
            .map(|a| (a.kind, a.label.as_str(), a.href.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                (
                    "Search",
                    "“503”",
                    "/incidents?status=open&monitor=7&since=7d"
                ),
                (
                    "Monitor",
                    "Orders API",
                    "/incidents?status=open&q=503&since=7d"
                ),
                (
                    "Period",
                    "Last 7 days",
                    "/incidents?status=open&q=503&monitor=7"
                ),
            ]
        );
        assert!(query.is_narrowed());
        assert!(!parse("status=open").is_narrowed());
    }
}

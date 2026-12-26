//! The Monitors list's filters, search and sort, as its URL has them, and
//! the controls that change them. Every control is a link or a form field,
//! so any view can be bookmarked, shared and gone back to.

use uptimefish_core::Check;

/// How the list is sorted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum Sort {
    /// Down first, then pending, up and paused; by name within each.
    #[default]
    Status,
    Name,
    /// Lowest 24-hour uptime first.
    Uptime,
    /// Lowest 30-day uptime first.
    Month,
    /// Slowest first.
    Latency,
    /// Most recent status change first.
    Changed,
}

impl Sort {
    const ALL: [(Sort, &'static str, &'static str); 6] = [
        (Sort::Status, "status", "Status"),
        (Sort::Name, "name", "Name"),
        (Sort::Uptime, "uptime", "Uptime, 24h"),
        (Sort::Month, "month", "Uptime, 30d"),
        (Sort::Latency, "latency", "Response time"),
        (Sort::Changed, "changed", "Last change"),
    ];

    fn key(self) -> &'static str {
        Self::ALL
            .iter()
            .find(|(sort, _, _)| *sort == self)
            .map_or("status", |(_, key, _)| key)
    }

    fn find(key: &str) -> Self {
        Self::ALL
            .iter()
            .find(|(_, k, _)| *k == key)
            .map_or(Self::Status, |(sort, _, _)| *sort)
    }

    /// Whether the useful end, which comes first, is the largest value.
    pub(crate) fn descending(self) -> bool {
        matches!(self, Self::Latency | Self::Changed)
    }
}

/// The statuses the list can be filtered by.
const STATUSES: [&str; 5] = ["up", "down", "pending", "paused", "maint"];

/// The check types the list can be filtered by, with their labels.
pub(crate) const KINDS: [(&str, &str); 7] = [
    ("http", "HTTP"),
    ("keyword", "Keyword"),
    ("json", "JSON"),
    ("tcp", "TCP"),
    ("dns", "DNS"),
    ("tls", "TLS"),
    ("heartbeat", "Heartbeat"),
];

/// A check's key in [`KINDS`].
pub(crate) fn kind_key(check: &Check) -> &'static str {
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

/// Most choices of one kind a URL may name.
const MAX_CHOICES: usize = 50;

/// The list's filters, search and sort, from the query string.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ListQuery {
    pub statuses: Vec<&'static str>,
    /// Keys of [`KINDS`].
    pub kinds: Vec<&'static str>,
    /// Group ids, or `none`.
    pub groups: Vec<String>,
    pub q: String,
    pub tags: Vec<String>,
    /// Agent ids, or `server`.
    pub from: Vec<String>,
    /// Only monitors nobody is alerted about.
    pub silent: bool,
    pub sort: Sort,
    /// The other way round than the sort's natural order.
    pub reversed: bool,
    /// Grouping turned off.
    pub flat: bool,
}

/// Adds a choice once.
fn choose<T: PartialEq>(list: &mut Vec<T>, choice: T) {
    if list.len() < MAX_CHOICES && !list.contains(&choice) {
        list.push(choice);
    }
}

/// Whether `value` names a row: an id, or the word for having none.
fn is_id(value: &str, none: &str) -> bool {
    value == none || (value.len() <= 20 && value.parse::<u64>().is_ok())
}

impl ListQuery {
    pub(crate) fn parse(raw: Option<&str>) -> Self {
        let mut query = Self::default();
        let mut direction = None;
        for (key, value) in url::form_urlencoded::parse(raw.unwrap_or("").as_bytes()) {
            match &*key {
                "status" => {
                    if let Some(status) = STATUSES.iter().find(|s| **s == value) {
                        choose(&mut query.statuses, *status);
                    }
                }
                "type" => {
                    if let Some((kind, _)) = KINDS.iter().find(|(k, _)| *k == value) {
                        choose(&mut query.kinds, *kind);
                    }
                }
                "group" if is_id(&value, "none") => choose(&mut query.groups, value.into_owned()),
                "q" => query.q = value.trim().chars().take(200).collect(),
                "tag" if !value.is_empty() => choose(&mut query.tags, value.into_owned()),
                "from" if is_id(&value, "server") => choose(&mut query.from, value.into_owned()),
                "alerts" => query.silent = value == "none",
                "sort" => query.sort = Sort::find(&value),
                "dir" => {
                    direction = match &*value {
                        "asc" => Some(false),
                        "desc" => Some(true),
                        _ => None,
                    }
                }
                "flat" => query.flat = value == "1",
                _ => {}
            }
        }
        query.reversed = query.sort != Sort::Status
            && direction.is_some_and(|descending| descending != query.sort.descending());
        query
    }

    /// The query string, without `?`; empty for the defaults.
    pub(crate) fn encode(&self) -> String {
        let mut out = url::form_urlencoded::Serializer::new(String::new());
        for status in &self.statuses {
            out.append_pair("status", status);
        }
        for kind in &self.kinds {
            out.append_pair("type", kind);
        }
        for group in &self.groups {
            out.append_pair("group", group);
        }
        if !self.q.is_empty() {
            out.append_pair("q", &self.q);
        }
        for tag in &self.tags {
            out.append_pair("tag", tag);
        }
        for from in &self.from {
            out.append_pair("from", from);
        }
        if self.silent {
            out.append_pair("alerts", "none");
        }
        if self.sort != Sort::Status {
            out.append_pair("sort", self.sort.key());
        }
        if let Some(direction) = self.direction() {
            out.append_pair("dir", direction);
        }
        if self.flat {
            out.append_pair("flat", "1");
        }
        out.finish()
    }

    fn href(&self) -> String {
        match self.encode() {
            query if query.is_empty() => "/".to_owned(),
            query => format!("/?{query}"),
        }
    }

    /// The link for a status chip: `None` is All.
    pub(crate) fn chip_href(&self, status: Option<&'static str>) -> String {
        let mut next = self.clone();
        next.statuses = status.into_iter().collect();
        next.href()
    }

    /// Whether a chip is the current filter.
    pub(crate) fn chip_current(&self, status: Option<&str>) -> bool {
        match status {
            None => self.statuses.is_empty(),
            Some(status) => self.statuses.len() == 1 && self.statuses[0] == status,
        }
    }

    pub(crate) fn sort_href(&self, key: &str) -> String {
        let mut next = self.clone();
        next.sort = Sort::find(key);
        next.reversed = false;
        next.href()
    }

    /// The Sort menu's choices: key, label and whether it is current.
    pub(crate) fn sorts(&self) -> Vec<(&'static str, &'static str, bool)> {
        Sort::ALL
            .iter()
            .map(|(sort, key, label)| (*key, *label, *sort == self.sort))
            .collect()
    }

    pub(crate) fn flat_href(&self) -> String {
        let mut next = self.clone();
        next.flat = !self.flat;
        next.href()
    }

    pub(crate) fn sort_key(&self) -> &'static str {
        self.sort.key()
    }

    /// The current sort's name, for the Sort menu's button.
    pub(crate) fn sort_label(&self) -> &'static str {
        Sort::ALL
            .iter()
            .find(|(sort, _, _)| *sort == self.sort)
            .map_or("Status", |(_, _, label)| *label)
    }

    /// `dir`'s value when the sort runs against its natural order.
    pub(crate) fn direction(&self) -> Option<&'static str> {
        self.reversed
            .then_some(if self.descending() { "desc" } else { "asc" })
    }

    /// Whether the largest value is first.
    pub(crate) fn descending(&self) -> bool {
        self.sort.descending() != self.reversed
    }

    /// The same sort the other way round. Status has one useful order.
    pub(crate) fn reverse_href(&self) -> Option<String> {
        (self.sort != Sort::Status).then(|| {
            let mut next = self.clone();
            next.reversed = !self.reversed;
            next.href()
        })
    }

    /// The table's headings, most of which sort by their column, and turn
    /// the order round once it does.
    pub(crate) fn columns(&self) -> Vec<Column> {
        let column = |sort: Sort, label, class, about| {
            let current = sort == self.sort;
            Column {
                key: sort.key(),
                label,
                class,
                about,
                href: match self.reverse_href() {
                    Some(reverse) if current => reverse,
                    _ => self.sort_href(sort.key()),
                },
                sorted: current.then_some(if self.descending() {
                    "descending"
                } else {
                    "ascending"
                }),
            }
        };
        vec![
            column(Sort::Name, "Monitor", "", "Sort by name"),
            Column {
                key: "",
                label: "Recent checks",
                class: "",
                about: "",
                href: String::new(),
                sorted: None,
            },
            column(Sort::Uptime, "24h", "num", "Sort by uptime over 24 hours"),
            column(
                Sort::Month,
                "30d",
                "num col-30d",
                "Sort by uptime over 30 days",
            ),
            column(
                Sort::Latency,
                "Avg",
                "num col-avg",
                "Sort by average response time",
            ),
            column(
                Sort::Changed,
                "Changed",
                "num",
                "Sort by last status change",
            ),
        ]
    }

    /// Choices ticked in the Filter menu.
    pub(crate) fn menu_count(&self) -> usize {
        self.statuses.len()
            + self.kinds.len()
            + self.groups.len()
            + self.tags.len()
            + self.from.len()
            + usize::from(self.silent)
    }

    pub(crate) fn is_filtered(&self) -> bool {
        self.menu_count() > 0 || !self.q.is_empty()
    }

    /// The link that drops every filter and keeps the sort and grouping.
    pub(crate) fn clear_href(&self) -> String {
        Self {
            sort: self.sort,
            reversed: self.reversed,
            flat: self.flat,
            ..Self::default()
        }
        .href()
    }

    /// The filters in force, each with the link that takes it away. A
    /// single status is left to its chip, which already shows it.
    pub(crate) fn active(&self, facets: &[Facet]) -> Vec<Active> {
        let mut out = Vec::new();
        if !self.q.is_empty() {
            let next = Self {
                q: String::new(),
                ..self.clone()
            };
            out.push(Active {
                kind: "Search",
                label: format!("“{}”", self.q),
                href: next.href(),
            });
        }
        for facet in facets {
            if facet.name == "status" && self.statuses.len() == 1 {
                continue;
            }
            for choice in facet.choices.iter().filter(|choice| choice.checked) {
                let mut next = self.clone();
                match facet.name {
                    "status" => next.statuses.retain(|key| *key != choice.value),
                    "type" => next.kinds.retain(|key| *key != choice.value),
                    "group" => next.groups.retain(|key| *key != choice.value),
                    "tag" => next
                        .tags
                        .retain(|tag| !tag.eq_ignore_ascii_case(&choice.value)),
                    "from" => next.from.retain(|key| *key != choice.value),
                    _ => next.silent = false,
                }
                out.push(Active {
                    kind: match facet.name {
                        "tag" => "Tag",
                        _ => facet.legend,
                    },
                    label: choice.label.clone(),
                    href: next.href(),
                });
            }
        }
        out
    }
}

/// A heading of the table.
pub(crate) struct Column {
    /// The sort's key; empty for a column that cannot be sorted by.
    pub key: &'static str,
    pub label: &'static str,
    pub class: &'static str,
    /// What following it does.
    pub about: &'static str,
    pub href: String,
    /// `aria-sort`, on the column the table is sorted by.
    pub sorted: Option<&'static str>,
}

/// A kind of choice in the Filter menu.
pub(crate) struct Facet {
    /// The query parameter.
    pub name: &'static str,
    pub legend: &'static str,
    pub choices: Vec<Choice>,
}

/// One box in the Filter menu.
pub(crate) struct Choice {
    pub value: String,
    pub label: String,
    pub count: usize,
    pub checked: bool,
}

impl Facet {
    pub(crate) fn new(name: &'static str, legend: &'static str) -> Self {
        Self {
            name,
            legend,
            choices: Vec::new(),
        }
    }

    pub(crate) fn add(&mut self, value: &str, label: &str, count: usize, checked: bool) {
        self.choices.push(Choice {
            value: value.to_owned(),
            label: label.to_owned(),
            count,
            checked,
        });
    }
}

/// A filter in force, and the link that takes it away.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Active {
    pub kind: &'static str,
    pub label: String,
    pub href: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_round_trip() {
        let query = ListQuery::parse(Some(
            "status=down&status=bogus&status=down&q=+api+&tag=prod&tag=prod&sort=uptime&flat=1",
        ));
        assert_eq!(query.statuses, vec!["down"]);
        assert_eq!(query.q, "api");
        assert_eq!(query.tags, vec!["prod"]);
        assert_eq!(query.sort, Sort::Uptime);
        assert!(query.flat);
        assert_eq!(
            query.encode(),
            "status=down&q=api&tag=prod&sort=uptime&flat=1"
        );
        assert_eq!(ListQuery::parse(Some(&query.encode())), query);
        assert_eq!(ListQuery::parse(None).encode(), "");
        assert_eq!(query.chip_href(None), "/?q=api&tag=prod&sort=uptime&flat=1");
        assert!(query.chip_current(Some("down")));
        assert_eq!(
            ListQuery::default().sort_href("name"),
            "/?sort=name".to_owned()
        );
        assert_eq!(ListQuery::default().sort_href("status"), "/");
    }

    #[test]
    fn every_filter_round_trips() {
        let full = "status=up&type=http&type=dns&group=3&group=none&q=a+b&tag=prod\
                    &from=server&from=7&alerts=none&sort=latency&dir=asc&flat=1";
        let query = ListQuery::parse(Some(full));
        assert_eq!(query.encode(), full);
        assert_eq!(query.menu_count(), 9);
        assert!(query.is_filtered());
        assert_eq!(query.clear_href(), "/?sort=latency&dir=asc&flat=1");
        // Anything that is not an id or a known word is dropped.
        let junk = ListQuery::parse(Some(
            "type=ftp&group=x&group=-1&from=%3Cscript%3E&alerts=yes&dir=up&tag=",
        ));
        assert_eq!(junk, ListQuery::default());
    }

    #[test]
    fn each_sort_starts_at_its_useful_end_and_turns_round() {
        let parse = |raw| ListQuery::parse(Some(raw));
        // The natural direction is the default, and is not spelled out.
        assert_eq!(parse("sort=latency&dir=desc").encode(), "sort=latency");
        assert_eq!(parse("sort=uptime&dir=asc").encode(), "sort=uptime");
        assert_eq!(
            parse("dir=desc&sort=uptime").encode(),
            "sort=uptime&dir=desc"
        );
        // Status has only the one.
        assert_eq!(parse("dir=desc").encode(), "");
        assert_eq!(parse("").reverse_href(), None);

        let slowest = parse("sort=latency");
        let column = |query: &ListQuery, key: &str| {
            let columns = query.columns();
            let column = columns.into_iter().find(|c| c.key == key).unwrap();
            (column.sorted, column.href)
        };
        assert_eq!(
            column(&slowest, "latency"),
            (Some("descending"), "/?sort=latency&dir=asc".to_owned())
        );
        assert_eq!(column(&slowest, "name"), (None, "/?sort=name".to_owned()));
        let fastest = parse("sort=latency&dir=asc");
        assert_eq!(
            column(&fastest, "latency"),
            (Some("ascending"), "/?sort=latency".to_owned())
        );
    }

    #[test]
    fn active_filters_can_be_taken_away_one_by_one() {
        let query = ListQuery::parse(Some("status=down&type=http&tag=Prod&q=api"));
        let mut status = Facet::new("status", "Status");
        status.add("down", "Down", 1, true);
        let mut kind = Facet::new("type", "Type");
        kind.add("http", "HTTP", 2, true);
        kind.add("dns", "DNS", 2, false);
        let mut tag = Facet::new("tag", "Tags, all of");
        tag.add("prod", "prod", 2, true);
        let active = query.active(&[status, kind, tag]);
        let shown: Vec<_> = active
            .iter()
            .map(|a| (a.kind, a.label.as_str(), a.href.as_str()))
            .collect();
        assert_eq!(
            shown,
            [
                ("Search", "“api”", "/?status=down&type=http&tag=Prod"),
                ("Type", "HTTP", "/?status=down&q=api&tag=Prod"),
                ("Tag", "prod", "/?status=down&type=http&q=api"),
            ]
        );
    }
}

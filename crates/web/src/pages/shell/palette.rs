//! Quick search (Ctrl K): the places to go, the monitors and other things
//! whose name or address has what was typed, and what can be done with
//! them. "pause orders" puts pausing first, and an address offers a new
//! monitor for it.
//!
//! An entry that changes something is a button that posts, as every
//! `data-act` button does (`assets/js/actions.js`), never a link. The
//! server checks who may do it again when it is posted.

use std::collections::{HashMap, HashSet};

use askama::Template;
use axum::extract::{Query, State};
use axum::response::Response;
use serde::Deserialize;
use uptimefish_core::{MonitorId, MonitorState, Status, Timestamp};
use uptimefish_storage::{IncidentId, IncidentRecord, MonitorRecord, SearchHit, SearchKind};

use super::super::dashboard::{When, brief, in_maintenance, status_view};
use super::super::{html, states, status_of};
use crate::auth::SignedIn;
use crate::checks;
use crate::error::{WebError, headline};
use crate::format;
use crate::forms::monitor::{Address, target};
use crate::layout::Layout;
use crate::state::WebState;

/// Monitors in the results.
const MONITORS: usize = 6;
/// Results of each other kind.
const PER_KIND: u32 = 5;
/// Monitors whose actions are listed: the best matches.
const WITH_ACTIONS: usize = 3;
/// Monitors listed for an action that was typed, such as "pause".
const PER_ACTION: usize = 5;
/// The longest text searched for, in bytes; storage takes no more.
const MAX_QUERY: usize = 200;
/// The shortest start of a word that counts as an action being typed.
const MIN_ACTION: usize = 3;

/// What choosing an entry does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Does {
    /// Opens a page.
    Open(String),
    /// Posts to a path, keeps the page and shows the notice that comes back.
    Act(String),
    /// Presses a control that every page has, found by this selector.
    Press(&'static str),
}

/// One entry of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub id: String,
    pub does: Does,
    pub title: String,
    /// What tells it from others with the same title, such as an address.
    pub about: String,
    /// A word at the end of the line, such as a status.
    pub detail: String,
    /// The detail in full, such as an exact time.
    pub exact: Option<String>,
    pub icon: &'static str,
    pub dot: Option<&'static str>,
}

impl Entry {
    fn new(
        id: impl Into<String>,
        does: Does,
        title: impl Into<String>,
        icon: &'static str,
    ) -> Self {
        Self {
            id: id.into(),
            does,
            title: title.into(),
            about: String::new(),
            detail: String::new(),
            exact: None,
            icon,
            dot: None,
        }
    }

    fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = detail.into();
        self
    }

    /// The title around the part that has what was typed, if one does.
    pub(crate) fn marked(&self, typed: &str) -> (&str, &str, &str) {
        marked(&self.title, typed)
    }
}

/// `title` before, at and after `typed`, ignoring ASCII case as the search
/// does. All of it is before when `typed` is not in it.
fn marked<'a>(title: &'a str, typed: &str) -> (&'a str, &'a str, &'a str) {
    // ASCII case only, so the places are those in `title`.
    let at = title
        .to_ascii_lowercase()
        .find(&typed.to_ascii_lowercase())
        .filter(|_| !typed.is_empty());
    match at {
        Some(at) => {
            let end = at + typed.len();
            (&title[..at], &title[at..end], &title[end..])
        }
        None => (title, "", ""),
    }
}

/// Entries under a heading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EntryGroup {
    pub key: &'static str,
    pub label: &'static str,
    pub entries: Vec<Entry>,
}

/// A command: an entry that is there whatever the account has.
struct Command {
    entry: Entry,
    /// Other words that find it.
    words: &'static str,
}

/// Every command the person may use, by heading.
fn all_commands(layout: &Layout) -> Vec<(&'static str, &'static str, Vec<Command>)> {
    let open = |id: &str, path: &str, title: &str, icon, words| Command {
        entry: Entry::new(format!("pc-{id}"), Does::Open(path.to_owned()), title, icon),
        words,
    };
    let press = |id: &str, control, title: &str, icon, words| Command {
        entry: Entry::new(format!("pc-{id}"), Does::Press(control), title, icon),
        words,
    };
    let mut go = vec![
        open(
            "monitors",
            "/",
            "Monitors",
            "activity",
            "dashboard home list",
        ),
        open(
            "down",
            "/?status=down",
            "Monitors that are down",
            "alert",
            "failing outage broken",
        ),
        open(
            "silent",
            "/?alerts=none",
            "Monitors without alerts",
            "bell-off",
            "silent nobody notified",
        ),
        open(
            "incidents",
            "/incidents",
            "Incidents",
            "incident",
            "outages down history",
        ),
        open(
            "ongoing",
            "/incidents?status=open",
            "Ongoing incidents",
            "incident",
            "open current outages",
        ),
        open("pages", "/status-pages", "Status pages", "globe", "public"),
        open(
            "maintenance",
            "/maintenance",
            "Maintenance",
            "calendar",
            "windows planned",
        ),
    ];
    if layout.demo() {
        go.push(open("inbox", "/inbox", "Inbox", "mail", "demo emails"));
    }
    let mut new = Vec::new();
    if layout.can_edit() {
        new = vec![
            open(
                "new",
                "/monitors/new",
                "New monitor",
                "plus",
                "add create check watch website",
            ),
            open(
                "new-page",
                "/status-pages/new",
                "New status page",
                "plus",
                "add create public",
            ),
            open(
                "new-window",
                "/maintenance/new",
                "Schedule maintenance",
                "plus",
                "add create new planned window",
            ),
            open(
                "new-channel",
                "/channels/new",
                "New channel",
                "plus",
                "add create notification alert email slack telegram discord webhook",
            ),
        ];
    }
    // The same pages as the list beside Settings, for the same people.
    let mut settings: Vec<Command> = layout
        .settings_tabs()
        .into_iter()
        .map(|(key, path, title)| {
            let words = match key {
                "channels" => "settings alerts email slack telegram discord webhook",
                "tokens" => "settings keys",
                "users" => "settings people team members invite",
                "networks" => "settings tailscale twingate vpn",
                "agents" => "settings locations",
                "transfer" => "settings backup restore download",
                "appearance" => "settings theme colours colors look scenery",
                "account" => "settings password email profile sign",
                _ => "settings",
            };
            let icon = layout.settings_icon(key);
            open(key, path, title, icon, words)
        })
        .collect();
    settings.push(press(
        "keys",
        "[data-shortcuts-open]",
        "Keyboard shortcuts",
        "keyboard",
        "help keys",
    ));
    settings.push(press(
        "theme",
        ".topbar [data-theme-toggle]",
        "Switch between light and dark theme",
        "sun",
        "mode toggle night day colours colors",
    ));
    vec![
        ("go", "Go to", go),
        ("new", "New", new),
        ("settings", "Settings and help", settings),
    ]
}

/// The commands for an empty search, which every page has ready.
pub(crate) fn commands(layout: &Layout) -> Vec<EntryGroup> {
    all_commands(layout)
        .into_iter()
        .filter(|(_, _, commands)| !commands.is_empty())
        .map(|(key, label, commands)| EntryGroup {
            key,
            label,
            entries: commands.into_iter().map(|command| command.entry).collect(),
        })
        .collect()
}

/// The commands with a word that starts with each typed one, so "chan"
/// finds Notification channels and New channel. Those named so come before
/// those only about it, and a page before what adds to it.
fn matching_commands(layout: &Layout, typed: &str) -> Vec<Entry> {
    let typed: Vec<&str> = words(typed).collect();
    if typed.is_empty() {
        return Vec::new();
    }
    let mut found = Vec::new();
    for (key, _, commands) in all_commands(layout) {
        for command in commands {
            let title = command.entry.title.to_lowercase();
            let has = |own: &str, word: &str| words(own).any(|own| own.starts_with(word));
            let named = typed.iter().all(|word| has(&title, word));
            let about = |word: &&str| has(&title, word) || has(command.words, word);
            if named || typed.iter().all(about) {
                found.push(((!named, key == "new"), command.entry));
            }
        }
    }
    found.sort_by_key(|(order, _)| *order);
    found.into_iter().map(|(_, entry)| entry).collect()
}

/// The words of a text: its runs of letters and digits.
fn words(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
}

/// Something to do with a monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    Check,
    Pause,
    Resume,
    Edit,
    Duplicate,
}

impl Action {
    const ALL: [(Self, &'static str); 5] = [
        (Self::Check, "check"),
        (Self::Pause, "pause"),
        (Self::Resume, "resume"),
        (Self::Edit, "edit"),
        (Self::Duplicate, "duplicate"),
    ];

    /// The action and the monitor's words in a search such as "pause
    /// orders" or "orders pause". The last word may still be being typed,
    /// so "pau" is enough there. The search is in lower case.
    fn typed(search: &str) -> Option<(Self, &str)> {
        let whole = |word: &str| Self::ALL.into_iter().find(|(_, name)| *name == word);
        let started = |word: &str| {
            Self::ALL
                .into_iter()
                .find(|(_, name)| word.len() >= MIN_ACTION && name.starts_with(word))
        };
        let Some((first, rest)) = search.split_once(char::is_whitespace) else {
            return started(search).map(|(action, _)| (action, ""));
        };
        if let Some((action, _)) = whole(first) {
            // As the entry reads: "Check Orders now".
            let rest = match (action, rest) {
                (Self::Check, "now") => "",
                (Self::Check, rest) => rest.strip_suffix(" now").unwrap_or(rest),
                _ => rest,
            };
            return Some((action, rest.trim()));
        }
        let (rest, last) = search.rsplit_once(char::is_whitespace)?;
        started(last).map(|(action, _)| (action, rest.trim()))
    }

    /// Whether it makes sense for the monitor as it is.
    fn applies(self, record: &MonitorRecord) -> bool {
        match self {
            Self::Check => checks::can_check(record),
            Self::Pause => !record.monitor.paused,
            Self::Resume => record.monitor.paused,
            Self::Edit | Self::Duplicate => true,
        }
    }

    fn entry(self, record: &MonitorRecord) -> Entry {
        let id = record.monitor.id;
        let name = &record.monitor.name;
        let (key, does, title, icon) = match self {
            Self::Check => (
                "check",
                Does::Act(format!("/monitors/{id}/check")),
                format!("Check {name} now"),
                "refresh",
            ),
            Self::Pause => (
                "pause",
                Does::Act(format!("/monitors/{id}/pause")),
                format!("Pause {name}"),
                "pause",
            ),
            Self::Resume => (
                "resume",
                Does::Act(format!("/monitors/{id}/resume")),
                format!("Resume {name}"),
                "play",
            ),
            Self::Edit => (
                "edit",
                Does::Open(format!("/monitors/{id}/edit")),
                format!("Edit {name}"),
                "edit",
            ),
            Self::Duplicate => (
                "duplicate",
                Does::Open(format!("/monitors/new?copy={id}")),
                format!("Duplicate {name}"),
                "copy",
            ),
        };
        Entry {
            // Two monitors may share a name.
            about: brief(&target(&record.monitor.check)).to_owned(),
            ..Entry::new(format!("pa-{key}-{id}"), does, title, icon)
        }
    }
}

/// How well a monitor matches, from 0, or `None` when it does not. All in
/// lower case.
fn rank(name: &str, address: &str, typed: &str) -> Option<u8> {
    if name == typed {
        return Some(0);
    }
    if name.starts_with(typed) {
        return Some(1);
    }
    let starts_a_word = name.match_indices(typed).any(|(at, _)| {
        name[..at]
            .chars()
            .next_back()
            .is_none_or(|before| !before.is_alphanumeric())
    });
    if starts_a_word {
        return Some(2);
    }
    if name.contains(typed) {
        return Some(3);
    }
    let mut typed = typed.split_whitespace();
    if typed.clone().all(|word| name.contains(word)) {
        return Some(4);
    }
    typed
        .all(|word| name.contains(word) || address.contains(word))
        .then_some(5)
}

/// The account's monitors, ready to search.
struct Monitors {
    /// Each with its name and address in lower case, by name.
    list: Vec<(MonitorRecord, String, String)>,
    states: HashMap<MonitorId, MonitorState>,
    /// Those in a maintenance window now.
    maintenance: HashSet<MonitorId>,
}

impl Monitors {
    fn new(
        records: Vec<MonitorRecord>,
        states: HashMap<MonitorId, MonitorState>,
        maintenance: HashSet<MonitorId>,
    ) -> Self {
        let mut list: Vec<_> = records
            .into_iter()
            .map(|record| {
                let name = record.monitor.name.to_lowercase();
                let address = target(&record.monitor.check).to_lowercase();
                (record, name, address)
            })
            .collect();
        list.sort_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| a.0.monitor.id.cmp(&b.0.monitor.id))
        });
        Self {
            list,
            states,
            maintenance,
        }
    }

    fn status(&self, record: &MonitorRecord) -> Status {
        status_of(record, self.states.get(&record.monitor.id))
    }

    /// Those with every typed word in their name or address, best first.
    fn matching(&self, typed: &str) -> Vec<&MonitorRecord> {
        if typed.is_empty() {
            return Vec::new();
        }
        let mut found: Vec<(u8, &MonitorRecord)> = self
            .list
            .iter()
            .filter_map(|(record, name, address)| Some((rank(name, address, typed)?, record)))
            .collect();
        found.sort_by_key(|(rank, _)| *rank);
        found.into_iter().map(|(_, record)| record).collect()
    }

    /// All of them, those that are down first: what "check" alone is about.
    fn by_need(&self) -> Vec<&MonitorRecord> {
        let mut all: Vec<_> = self.list.iter().map(|(record, _, _)| record).collect();
        all.sort_by_key(|record| self.status(record) != Status::Down);
        all
    }

    /// Whether a monitor's name has the whole search in it, so it is about
    /// that monitor rather than an action.
    fn named(&self, typed: &str) -> bool {
        self.list.iter().any(|(_, name, _)| name.contains(typed))
    }

    fn entry(&self, record: &MonitorRecord) -> Entry {
        let id = record.monitor.id;
        let state = self.states.get(&record.monitor.id);
        let view = status_view(record, state, &self.maintenance);
        Entry {
            about: brief(&target(&record.monitor.check)).to_owned(),
            dot: Some(view.class),
            ..Entry::new(
                format!("ps-m{id}"),
                Does::Open(format!("/monitors/{id}")),
                record.monitor.name.clone(),
                "activity",
            )
            .detail(view.label)
        }
    }
}

/// An offer to monitor the typed address.
fn new_monitor(typed: &str) -> Option<Entry> {
    let address = Address::parse(typed)?;
    let entry = Entry::new(
        "pa-new",
        Does::Open(address.new_monitor_path()),
        format!("New monitor for {}", address.shown()),
        "plus",
    );
    Some(entry.detail(address.kind()))
}

/// A result other than a monitor.
fn found(
    hit: SearchHit,
    outage: Option<&IncidentRecord>,
    layout: &Layout,
    now: Timestamp,
) -> Entry {
    let id = hit.id;
    let admin = layout.can_edit();
    match hit.kind {
        SearchKind::Monitor => Entry::new(
            format!("ps-m{id}"),
            Does::Open(format!("/monitors/{id}")),
            hit.title,
            "activity",
        ),
        SearchKind::Group => Entry::new(
            format!("ps-g{id}"),
            Does::Open(format!("/#group-g{id}")),
            hit.title,
            "folder",
        )
        .detail("Group"),
        SearchKind::StatusPage => {
            let public = format!("/status/{}", hit.detail.unwrap_or_default());
            let path = if admin {
                format!("/status-pages/{id}/edit")
            } else {
                public.clone()
            };
            Entry::new(format!("ps-p{id}"), Does::Open(path), hit.title, "globe").detail(public)
        }
        SearchKind::Maintenance => Entry::new(
            format!("ps-w{id}"),
            Does::Open(if admin {
                format!("/maintenance/{id}/edit")
            } else {
                "/maintenance".to_owned()
            }),
            hit.title,
            "wrench",
        )
        .detail("Maintenance"),
        SearchKind::Incident => {
            let began = hit
                .detail
                .and_then(|ms| ms.parse().ok())
                .map(|ms| When::of(now, Timestamp::from_unix_millis(ms)));
            let mut entry = Entry::new(
                format!("ps-i{id}"),
                Does::Open(format!("/incidents/{id}")),
                hit.title,
                "incident",
            );
            if let Some(began) = began {
                entry.detail = began.words;
                entry.exact = Some(began.exact);
            }
            if let Some(record) = outage {
                let incident = &record.incident;
                entry.about = headline(&incident.cause.to_string());
                let length = format::duration(record.incident.duration(now));
                if incident.is_open() {
                    entry.dot = Some("down");
                    entry.detail = format!("Ongoing for {length}");
                } else {
                    entry.detail = format!("{}, lasted {length}", entry.detail);
                }
            }
            entry
        }
    }
}

/// `text` without its end, where it is longer than storage searches for.
fn cut(text: &str) -> &str {
    let mut end = text.len().min(MAX_QUERY);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The account's results for a search that is not empty, in the order they
/// are listed. The order of the headings never depends on what is found, so
/// the list stays calm while someone types; only an action or an address
/// that was typed comes before the monitors.
async fn results(
    state: &WebState,
    user: &SignedIn,
    layout: &Layout,
    typed: &str,
) -> Result<Vec<EntryGroup>, WebError> {
    let storage = state.api().storage();
    let account = user.account();
    let monitors = Monitors::new(
        storage.monitors(account).await?,
        states(storage.as_ref(), account).await?,
        in_maintenance(state, account, state.api().now()).await?,
    );
    let search = cut(typed);
    let lower = search.to_lowercase();
    let admin = layout.can_edit();

    let mut matching = monitors.matching(&lower);
    let mut asked = Vec::new();
    if admin && let Some((action, rest)) = Action::typed(&lower) {
        let about = match rest {
            "" if matching.is_empty() => monitors.by_need(),
            // "che" is about Checkout, where there is one.
            "" => Vec::new(),
            rest => monitors.matching(rest),
        };
        asked = about
            .iter()
            .filter(|record| action.applies(record))
            .take(PER_ACTION)
            .map(|record| action.entry(record))
            .collect();
        if matching.is_empty() && !rest.is_empty() {
            matching = about;
        }
    }
    let asked_first = !asked.is_empty() && !monitors.named(&lower);

    let mut actions = asked;
    if admin {
        if actions.is_empty() {
            actions = matching
                .iter()
                .take(WITH_ACTIONS)
                .flat_map(|record| {
                    [Action::Check, Action::Pause, Action::Resume, Action::Edit]
                        .into_iter()
                        .filter(|action| action.applies(record))
                        .map(|action| action.entry(record))
                })
                .collect();
        }
        // An address may also be that of monitors there are already.
        actions.splice(0..0, new_monitor(typed));
    }
    let actions = EntryGroup {
        key: "actions",
        label: "Actions",
        entries: actions,
    };
    let named = EntryGroup {
        key: "monitors",
        label: "Monitors",
        entries: matching
            .iter()
            .take(MONITORS)
            .map(|record| monitors.entry(record))
            .collect(),
    };
    let mut groups = if asked_first {
        vec![actions, named]
    } else {
        vec![named, actions]
    };
    groups.push(EntryGroup {
        key: "go",
        label: "Go to",
        entries: matching_commands(layout, &lower),
    });

    let now = state.api().now();
    let mut others = storage.search(account, search, PER_KIND).await?;
    let mut outages = HashMap::new();
    for hit in others.iter().filter(|hit| hit.kind == SearchKind::Incident) {
        // One deleted meanwhile is left with what the search found.
        if let Ok(record) = storage.incident(account, IncidentId(hit.id)).await {
            outages.insert(hit.id, record);
        }
    }
    for (kind, key, label) in [
        (SearchKind::Group, "groups", "Groups"),
        (SearchKind::StatusPage, "pages", "Status pages"),
        (SearchKind::Maintenance, "maintenance", "Maintenance"),
        (SearchKind::Incident, "incidents", "Incidents"),
    ] {
        groups.push(EntryGroup {
            key,
            label,
            entries: others
                .extract_if(.., |hit| hit.kind == kind)
                .map(|hit| {
                    let outage = outages
                        .get(&hit.id)
                        .filter(|_| kind == SearchKind::Incident);
                    found(hit, outage, layout, now)
                })
                .collect(),
        });
    }
    groups.retain(|group| !group.entries.is_empty());
    Ok(groups)
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct SearchQuery {
    q: Option<String>,
}

#[derive(Template)]
#[template(path = "search_results.html")]
struct SearchResults {
    layout: Layout,
    query: String,
    groups: Vec<EntryGroup>,
}

/// `GET /fragments/search?q=`: the results for what was typed, or the
/// commands when nothing is.
pub(crate) async fn search(
    State(state): State<WebState>,
    user: SignedIn,
    Query(query): Query<SearchQuery>,
) -> Result<Response, WebError> {
    let layout = Layout::signed_in("Search", "", &user);
    let typed = query.q.as_deref().unwrap_or_default().trim();
    let groups = if typed.is_empty() {
        commands(&layout)
    } else {
        results(&state, &user, &layout, typed).await?
    };
    html(&SearchResults {
        layout,
        query: typed.chars().take(100).collect(),
        groups,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actions_are_found_in_words() {
        for (typed, wanted) in [
            ("check orders", Some((Action::Check, "orders"))),
            ("check orders api now", Some((Action::Check, "orders api"))),
            ("check now", Some((Action::Check, ""))),
            ("orders api pause", Some((Action::Pause, "orders api"))),
            ("orders pau", Some((Action::Pause, "orders"))),
            ("resume", Some((Action::Resume, ""))),
            ("edi", Some((Action::Edit, ""))),
            // Not yet an action, or no word of its own.
            ("ch", None),
            ("checkout", None),
            ("pausing orders", None),
            ("orders", None),
        ] {
            assert_eq!(Action::typed(typed), wanted, "{typed}");
        }
    }

    #[test]
    fn the_best_match_comes_first() {
        let name = "orders api";
        let address = "https://shop.example/orders";
        let ranked = |typed| rank(name, address, typed);
        assert_eq!(ranked("orders api"), Some(0));
        assert_eq!(ranked("ord"), Some(1));
        assert_eq!(ranked("api"), Some(2));
        assert_eq!(ranked("ders"), Some(3));
        assert_eq!(ranked("api orders"), Some(4));
        assert_eq!(ranked("shop api"), Some(5));
        assert_eq!(ranked("billing"), None);
    }

    #[test]
    fn what_was_typed_is_marked_in_the_title() {
        assert_eq!(marked("Orders API", "api"), ("Orders ", "API", ""));
        assert_eq!(marked("Café bar", "É"), ("Café bar", "", ""));
        assert_eq!(marked("Orders", ""), ("Orders", "", ""));
    }

    #[test]
    fn long_searches_are_cut_between_characters() {
        assert_eq!(cut("orders"), "orders");
        let long = "日".repeat(100);
        assert_eq!(cut(&long).chars().count(), 66);
    }
}

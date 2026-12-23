//! What the frame around every signed-in page loads: the notification
//! menu's recent incidents, the command palette's search results, and the
//! Settings entry point.

use std::collections::HashMap;

use askama::Template;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use uptimefish_core::{Status, Timestamp};
use uptimefish_storage::{MonitorRecord, Page, SearchKind};

use super::html;
use super::incidents::{IncidentRow, incident_rows, ongoing};
use crate::auth::SignedIn;
use crate::error::WebError;
use crate::format;
use crate::layout::{self, Layout};
use crate::state::WebState;

/// Resolved incidents in the notification menu.
const RECENT: u32 = 6;
/// Ongoing ones there, before a link to the rest.
const ONGOING: usize = 6;
/// Results per kind in the palette.
const PER_KIND: usize = 8;

/// `GET /settings`: the first settings page.
pub(crate) async fn settings(_user: SignedIn) -> Response {
    Redirect::to("/channels").into_response()
}

#[derive(Template)]
#[template(path = "notifications.html")]
struct Notifications {
    ongoing: Vec<IncidentRow>,
    resolved: Vec<IncidentRow>,
    /// Every ongoing incident, listed here or not.
    open: usize,
}

/// `GET /fragments/notifications`: ongoing incidents, however old, then the
/// latest resolved ones, and the bell's indicator.
pub(crate) async fn notifications(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    let storage = state.api().storage();
    let account = user.account();
    let now = state.api().now();
    let names: HashMap<_, _> = storage
        .monitors(account)
        .await?
        .into_iter()
        .map(|record| (record.monitor.id, record.monitor.name))
        .collect();
    let monitors: Vec<_> = names.keys().copied().collect();
    let mut current: Vec<_> = ongoing(storage.as_ref(), account, &monitors)
        .await?
        .into_iter()
        .map(|(record, _)| record)
        .collect();
    let open = current.len();
    current.truncate(ONGOING);
    let mut recent = storage.incidents(account, Page::first(RECENT)).await?;
    recent.retain(|record| !record.incident.is_open());
    html(&Notifications {
        ongoing: incident_rows(current, &names, now),
        resolved: incident_rows(recent, &names, now),
        open,
    })
}

#[derive(Template)]
#[template(path = "fish_mood.html")]
struct Mood {
    sea: &'static str,
}

/// `GET /fragments/mood`: the account's sea, for the favicon, from its
/// monitors, polled by every signed-in page.
pub(crate) async fn mood(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    let sea = super::dashboard::account_sea(&state, user.account()).await?;
    html(&Mood { sea })
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct SearchQuery {
    q: Option<String>,
}

/// What a palette command does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Run {
    /// Opens a page.
    Open(&'static str),
    /// Switches between light and dark (`palette.js`).
    ToggleTheme,
}

/// Something the palette can do without searching.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Command {
    pub id: &'static str,
    pub title: &'static str,
    /// Other words people type for it.
    words: &'static str,
    pub icon: &'static str,
    pub run: Run,
    /// Only for people who can change things.
    edits: bool,
}

const fn command(
    id: &'static str,
    title: &'static str,
    words: &'static str,
    icon: &'static str,
    run: Run,
) -> Command {
    Command {
        id,
        title,
        words,
        icon,
        run,
        edits: false,
    }
}

impl Command {
    const fn edits(self) -> Self {
        Self {
            edits: true,
            ..self
        }
    }

    /// Whether every word of `needle` (in lower case) starts a word here.
    fn matches(&self, needle: &str) -> bool {
        let title = self.title.to_lowercase();
        needle.split_whitespace().all(|typed| {
            title
                .split_whitespace()
                .chain(self.words.split_whitespace())
                .any(|word| word.starts_with(typed))
        })
    }
}

const ACTIONS: [Command; 5] = [
    command(
        "pc-new",
        "New monitor",
        "add create check watch",
        "plus",
        Run::Open("/monitors/new"),
    )
    .edits(),
    command(
        "pc-new-page",
        "New status page",
        "add create public",
        "plus",
        Run::Open("/status-pages/new"),
    )
    .edits(),
    command(
        "pc-new-window",
        "Schedule maintenance",
        "add create new window planned",
        "plus",
        Run::Open("/maintenance/new"),
    )
    .edits(),
    command(
        "pc-new-channel",
        "New notification channel",
        "add create alert email slack webhook",
        "plus",
        Run::Open("/channels/new"),
    )
    .edits(),
    command(
        "pc-theme",
        "Switch between light and dark",
        "theme mode toggle night day colour color",
        "moon",
        Run::ToggleTheme,
    ),
];

const PLACES: [Command; 10] = [
    command(
        "pc-monitors",
        "Monitors",
        "dashboard home",
        "activity",
        Run::Open("/"),
    ),
    command(
        "pc-incidents",
        "Incidents",
        "outages down history",
        "incident",
        Run::Open("/incidents"),
    ),
    command(
        "pc-pages",
        "Status pages",
        "public",
        "globe",
        Run::Open("/status-pages"),
    ),
    command(
        "pc-maintenance",
        "Maintenance",
        "windows planned",
        "calendar",
        Run::Open("/maintenance"),
    ),
    command(
        "pc-channels",
        "Notification channels",
        "alerts settings email slack webhook",
        "bell",
        Run::Open("/channels"),
    ),
    command(
        "pc-appearance",
        "Appearance",
        "theme colours colors look settings",
        "palette",
        Run::Open("/settings/appearance"),
    ),
    command(
        "pc-tokens",
        "API tokens",
        "keys settings",
        "key",
        Run::Open("/tokens"),
    )
    .edits(),
    command(
        "pc-users",
        "Users",
        "people team invite settings",
        "users",
        Run::Open("/users"),
    )
    .edits(),
    command(
        "pc-transfer",
        "Import & export",
        "backup restore settings",
        "transfer",
        Run::Open("/settings/transfer"),
    )
    .edits(),
    command(
        "pc-account",
        "Account and password",
        "profile email settings sign",
        "user",
        Run::Open("/account"),
    ),
];

/// The palette's commands under their headings, without the ones the
/// person may not use: all of them, or those that match what was typed.
pub(crate) fn commands(can_edit: bool, needle: &str) -> Vec<(&'static str, Vec<Command>)> {
    [("Do", &ACTIONS[..]), ("Go to", &PLACES[..])]
        .into_iter()
        .map(|(label, all)| {
            let kept = all
                .iter()
                .filter(|command| (can_edit || !command.edits) && command.matches(needle))
                .copied()
                .collect::<Vec<_>>();
            (label, kept)
        })
        .filter(|(_, kept)| !kept.is_empty())
        .collect()
}

/// A title split around the part that matches what was typed, ignoring
/// ASCII case as the search does.
fn marked(title: &str, needle: &str) -> (String, String, String) {
    // ASCII case only, so the offsets are the original's.
    let at = title
        .to_ascii_lowercase()
        .find(&needle.to_ascii_lowercase());
    match at {
        Some(at) if !needle.is_empty() => {
            let end = at + needle.len();
            (
                title[..at].to_owned(),
                title[at..end].to_owned(),
                title[end..].to_owned(),
            )
        }
        _ => (title.to_owned(), String::new(), String::new()),
    }
}

/// One palette result.
pub(crate) struct Hit {
    pub id: String,
    pub href: String,
    pub title: String,
    pub detail: String,
    pub icon: &'static str,
    pub dot: Option<&'static str>,
}

impl Hit {
    /// The title around what matched.
    fn marked(&self, needle: &str) -> (String, String, String) {
        marked(&self.title, needle)
    }
}

/// Results of one kind.
pub(crate) struct HitGroup {
    pub label: &'static str,
    pub hits: Vec<Hit>,
}

#[derive(Template)]
#[template(path = "search_results.html")]
struct SearchResults {
    layout: Layout,
    query: String,
    groups: Vec<HitGroup>,
    /// Commands that match, after what the account holds.
    commands: Vec<(&'static str, Vec<Command>)>,
}

/// `GET /fragments/search?q=`: the palette's results. With an empty query,
/// the list of places to go.
pub(crate) async fn search(
    State(state): State<WebState>,
    user: SignedIn,
    Query(query): Query<SearchQuery>,
) -> Result<Response, WebError> {
    let layout = Layout::signed_in("Search", "", &user);
    let q: String = query
        .q
        .unwrap_or_default()
        .trim()
        .chars()
        .take(100)
        .collect();
    let needle = q.to_lowercase();
    let mut groups = Vec::new();
    if !needle.is_empty() {
        let storage = state.api().storage();
        let account = user.account();
        let admin = layout::can_edit(&user);
        let hits = storage.search(account, &q, PER_KIND as u32).await?;
        let records: HashMap<u64, MonitorRecord> = storage
            .monitors(account)
            .await?
            .into_iter()
            .map(|record| (record.monitor.id.get(), record))
            .collect();
        let states = super::states(storage.as_ref(), account).await?;
        let mut by_kind: Vec<(SearchKind, &'static str, Vec<Hit>)> = vec![
            (SearchKind::Monitor, "Monitors", Vec::new()),
            (SearchKind::Group, "Groups", Vec::new()),
            (SearchKind::StatusPage, "Status pages", Vec::new()),
            (SearchKind::Maintenance, "Maintenance", Vec::new()),
            (SearchKind::Incident, "Incidents", Vec::new()),
        ];
        for found in hits {
            let id = found.id;
            let kind = found.kind;
            let hit = match kind {
                SearchKind::Monitor => {
                    let view =
                        records
                            .get(&id)
                            .map_or(super::StatusView::of(Status::Pending), |record| {
                                super::StatusView::of(super::status_of(
                                    record,
                                    states.get(&record.monitor.id),
                                ))
                            });
                    Hit {
                        id: format!("ps-m{id}"),
                        href: format!("/monitors/{id}"),
                        title: found.title,
                        detail: view.label.to_owned(),
                        icon: "activity",
                        dot: Some(view.class),
                    }
                }
                SearchKind::Group => Hit {
                    id: format!("ps-g{id}"),
                    href: format!("/#group-g{id}"),
                    title: found.title,
                    detail: "Group".to_owned(),
                    icon: "folder",
                    dot: None,
                },
                SearchKind::StatusPage => {
                    let slug = found.detail.unwrap_or_default();
                    Hit {
                        id: format!("ps-p{id}"),
                        href: if admin {
                            format!("/status-pages/{id}/edit")
                        } else {
                            format!("/status/{slug}")
                        },
                        detail: format!("/status/{slug}"),
                        title: found.title,
                        icon: "globe",
                        dot: None,
                    }
                }
                SearchKind::Maintenance => Hit {
                    id: format!("ps-w{id}"),
                    href: if admin {
                        format!("/maintenance/{id}/edit")
                    } else {
                        "/maintenance".to_owned()
                    },
                    title: found.title,
                    detail: "Maintenance".to_owned(),
                    icon: "wrench",
                    dot: None,
                },
                SearchKind::Incident => Hit {
                    id: format!("ps-i{id}"),
                    href: format!("/incidents/{id}"),
                    title: found.title,
                    detail: found
                        .detail
                        .and_then(|ms| ms.parse::<i64>().ok())
                        .map(|ms| format::time(Timestamp::from_unix_millis(ms)))
                        .unwrap_or_default(),
                    icon: "incident",
                    dot: None,
                },
            };
            if let Some((_, _, list)) = by_kind.iter_mut().find(|(k, _, _)| *k == kind) {
                list.push(hit);
            }
        }
        for (_, label, hits) in by_kind {
            if !hits.is_empty() {
                groups.push(HitGroup { label, hits });
            }
        }
    }
    html(&SearchResults {
        commands: commands(layout.can_edit(), &needle),
        layout,
        query: q,
        groups,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_are_found_by_any_of_their_words() {
        let found = |can_edit, needle| {
            commands(can_edit, needle)
                .into_iter()
                .flat_map(|(_, commands)| commands)
                .map(|command| command.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(found(true, "new mon"), ["pc-new"]);
        assert_eq!(found(true, "dark"), ["pc-theme"]);
        assert_eq!(found(true, "theme"), ["pc-theme", "pc-appearance"]);
        assert_eq!(found(true, "").len(), ACTIONS.len() + PLACES.len());
        assert!(found(true, "zebra").is_empty());
        // A viewer is not offered what they would be refused.
        assert!(found(false, "new").is_empty());
        assert!(!found(false, "").contains(&"pc-users"));
    }

    #[test]
    fn what_was_typed_is_marked_in_the_title() {
        let parts = |title, needle| {
            let (before, hit, after) = marked(title, needle);
            [before, hit, after]
        };
        assert_eq!(parts("Orders API", "api"), ["Orders ", "API", ""]);
        assert_eq!(parts("Café bar", "É"), ["Café bar", "", ""]);
        assert_eq!(parts("Orders", ""), ["Orders", "", ""]);
    }
}

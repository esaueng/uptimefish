//! What the frame around every signed-in page loads: the notification
//! menu's recent incidents, the command palette's search results, and the
//! Settings entry point.

use std::collections::HashMap;

use askama::Template;
use axum::extract::{Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use uptimefish_api::auth::CurrentUser;
use uptimefish_core::{Status, Timestamp};
use uptimefish_storage::{MonitorRecord, Page, SearchKind};

use super::html;
use super::incidents::{IncidentRow, incident_rows};
use crate::auth::SignedIn;
use crate::error::WebError;
use crate::format;
use crate::layout::{self, Layout};
use crate::state::WebState;

/// Incidents in the notification menu.
const RECENT: u32 = 8;
/// Results per kind in the palette.
const PER_KIND: usize = 8;

#[derive(Template)]
#[template(path = "demo.html")]
struct ReadOnlyPage {
    layout: Layout,
}

/// `GET /demo`: where a read-only demo sends a refused change. Not found
/// anywhere else.
pub(crate) async fn read_only(user: Option<CurrentUser>) -> Result<Response, WebError> {
    if !crate::demo::is_read_only() {
        return Err(WebError::not_found());
    }
    let title = "Read-only demo";
    let layout = match &user {
        Some(user) => Layout::signed_in(title, "", user),
        None => Layout::bare(title),
    };
    html(&ReadOnlyPage { layout })
}

/// `GET /settings`: the first settings page.
pub(crate) async fn settings(_user: SignedIn) -> Response {
    Redirect::to("/channels").into_response()
}

#[derive(Template)]
#[template(path = "notifications.html")]
struct Notifications {
    incidents: Vec<IncidentRow>,
    open: usize,
}

/// `GET /fragments/notifications`: recent incidents, ongoing first, and
/// the bell's indicator.
pub(crate) async fn notifications(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    let storage = state.api().storage();
    let account = user.account();
    let records = storage.incidents(account, Page::first(RECENT)).await?;
    let names: HashMap<_, _> = storage
        .monitors(account)
        .await?
        .into_iter()
        .map(|record| (record.monitor.id, record.monitor.name))
        .collect();
    let mut incidents = incident_rows(records, &names, state.api().now());
    incidents.sort_by_key(|incident| !incident.open);
    let open = incidents.iter().filter(|incident| incident.open).count();
    html(&Notifications { incidents, open })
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

/// One palette result.
pub(crate) struct Hit {
    pub id: String,
    pub href: String,
    pub title: String,
    pub detail: String,
    pub icon: &'static str,
    pub dot: Option<&'static str>,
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
        layout,
        query: q,
        groups,
    })
}

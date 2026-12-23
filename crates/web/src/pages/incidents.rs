//! Incidents: the account's list, one incident's page and its notes.
//!
//! The list puts what is down now first, whenever it began, then what has
//! recovered, by day.

use std::collections::HashMap;

use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use uptimefish_core::{MonitorId, Timestamp};
use uptimefish_storage::{AccountId, IncidentId, IncidentNote, IncidentRecord, Page, Storage};

use super::monitors::path_id;
use super::{html, html_with};
use crate::auth::{SignedIn, see_other};
use crate::done::said;
use crate::error::{WebError, headline, sentence};
use crate::format::{self, Day, Stamp};
use crate::forms::FieldErrors;
use crate::layout::{Layout, can_edit};
use crate::state::WebState;

/// Incidents per page of the list.
const PER_PAGE: u32 = 25;
/// Ongoing incidents above the first page of the whole list, before a link
/// to the rest.
const ONGOING_FIRST: usize = 8;
/// Most monitors storage looks through at once.
const BATCH: u32 = 1000;

/// An incident in a list.
pub(crate) struct IncidentRow {
    pub id: u64,
    pub monitor_id: u64,
    pub monitor: String,
    pub cause: String,
    pub open: bool,
    pub started: Stamp,
    pub resolved: Option<Stamp>,
    pub duration: String,
}

/// Rows for incidents, naming monitors from `names`.
pub(crate) fn incident_rows(
    incidents: Vec<IncidentRecord>,
    names: &HashMap<MonitorId, String>,
    now: Timestamp,
) -> Vec<IncidentRow> {
    incidents
        .into_iter()
        .map(|record| {
            let incident = record.incident;
            IncidentRow {
                id: record.id.get(),
                monitor_id: incident.monitor.get(),
                monitor: names
                    .get(&incident.monitor)
                    .cloned()
                    .unwrap_or_else(|| "Deleted monitor".to_owned()),
                cause: headline(&incident.cause.to_string()),
                open: incident.is_open(),
                started: Stamp(incident.started_at),
                resolved: incident.resolved_at.map(Stamp),
                duration: format::duration(incident.duration(now)),
            }
        })
        .collect()
}

/// Every incident that is open now, newest first, with its updates, however
/// long ago it began. `monitors` is the account's.
pub(crate) async fn ongoing(
    storage: &dyn Storage,
    account: AccountId,
    monitors: &[MonitorId],
) -> Result<Vec<(IncidentRecord, Vec<IncidentNote>)>, WebError> {
    // "Open, or started since" a time that never comes. A monitor has one
    // open incident at most, so each batch fits in its own limit.
    let never = Timestamp::from_unix_millis(i64::MAX);
    let mut open = Vec::new();
    for batch in monitors.chunks(BATCH as usize) {
        open.extend(
            storage
                .recent_incidents(account, batch, never, BATCH)
                .await?,
        );
    }
    open.sort_by_key(|(record, _)| std::cmp::Reverse(record.incident.started_at));
    Ok(open)
}

/// A note on an incident.
pub(crate) struct NoteRow {
    pub at: Stamp,
    pub body: String,
}

/// An incident that is not over, with the last thing said about it.
struct OngoingRow {
    incident: IncidentRow,
    update: Option<NoteRow>,
}

/// Which incidents the list shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Show {
    All,
    Ongoing,
    Resolved,
}

impl Show {
    fn parse(value: Option<&str>) -> Self {
        match value {
            Some("ongoing") => Self::Ongoing,
            Some("resolved") => Self::Resolved,
            _ => Self::All,
        }
    }
}

/// `?show=&page=`, with pages counted from 1.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct ListQuery {
    show: Option<String>,
    page: Option<u32>,
}

#[derive(Template)]
#[template(path = "incidents.html")]
struct ListPage {
    layout: Layout,
    show: Show,
    /// How many are ongoing, over every page.
    open: usize,
    ongoing: Vec<OngoingRow>,
    /// Ongoing incidents left out of the first page.
    more_ongoing: usize,
    /// Resolved incidents by the day they began.
    days: Vec<Day<IncidentRow>>,
    page: u32,
    has_more: bool,
}

impl ListPage {
    /// The choices over the list: address, label, whether it is current.
    fn filters(&self) -> [(&'static str, &'static str, bool); 3] {
        [
            ("/incidents", "All", self.show == Show::All),
            (
                "/incidents?show=ongoing",
                "Ongoing",
                self.show == Show::Ongoing,
            ),
            (
                "/incidents?show=resolved",
                "Resolved",
                self.show == Show::Resolved,
            ),
        ]
    }

    /// The same list on another page.
    fn page_href(&self, page: u32) -> String {
        match self.show {
            Show::All => format!("/incidents?page={page}"),
            Show::Ongoing => format!("/incidents?show=ongoing&page={page}"),
            Show::Resolved => format!("/incidents?show=resolved&page={page}"),
        }
    }

    fn only_ongoing(&self) -> bool {
        self.show == Show::Ongoing
    }

    fn only_resolved(&self) -> bool {
        self.show == Show::Resolved
    }
}

#[derive(Template)]
#[template(path = "incident.html")]
struct IncidentPage {
    layout: Layout,
    incident: IncidentRow,
    /// Newest first.
    notes: Vec<NoteRow>,
    /// The published status pages that show this incident: title and slug.
    /// Only looked up for people who can post an update.
    shown_on: Vec<(String, String)>,
    body: String,
    errors: FieldErrors,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct NoteForm {
    body: String,
}

async fn names(state: &WebState, user: &SignedIn) -> Result<HashMap<MonitorId, String>, WebError> {
    Ok(state
        .api()
        .storage()
        .monitors(user.account())
        .await?
        .into_iter()
        .map(|record| (record.monitor.id, record.monitor.name))
        .collect())
}

/// `GET /incidents?show=&page=`: the ongoing ones, then the rest by day,
/// newest first.
pub(crate) async fn list(
    State(state): State<WebState>,
    user: SignedIn,
    Query(query): Query<ListQuery>,
) -> Result<Response, WebError> {
    let show = Show::parse(query.show.as_deref());
    let page = query.page.unwrap_or(1).clamp(1, 10_000);
    let skip = u64::from(page - 1) * u64::from(PER_PAGE);
    let storage = state.api().storage();
    let account = user.account();
    let now = state.api().now();
    let names = names(&state, &user).await?;
    let monitors: Vec<MonitorId> = names.keys().copied().collect();
    let open = ongoing(storage.as_ref(), account, &monitors).await?;
    let count = open.len();

    // The whole list starts with what is down now, on its first page only.
    let (from, most) = match show {
        Show::All if page == 1 => (0, ONGOING_FIRST),
        Show::Ongoing => (
            usize::try_from(skip).unwrap_or(usize::MAX),
            PER_PAGE as usize,
        ),
        _ => (0, 0),
    };
    let ongoing: Vec<OngoingRow> = open
        .into_iter()
        .skip(from)
        .take(most)
        .flat_map(|(record, notes)| {
            let update = notes.into_iter().next_back().map(|note| NoteRow {
                at: Stamp(note.at),
                body: note.body,
            });
            incident_rows(vec![record], &names, now)
                .into_iter()
                .next()
                .map(|incident| OngoingRow { incident, update })
        })
        .collect();

    // Pages count every incident, so an ongoing one leaves its page a row
    // short instead of moving every page after it.
    let (days, has_more) = if show == Show::Ongoing {
        (Vec::new(), count > from.saturating_add(most))
    } else {
        // One extra row says whether there is a next page.
        let mut records = storage
            .incidents(account, Page::new(PER_PAGE + 1, skip))
            .await?;
        let has_more = records.len() > PER_PAGE as usize;
        records.truncate(PER_PAGE as usize);
        records.retain(|record| !record.incident.is_open());
        let rows = incident_rows(records, &names, now);
        (format::by_day(rows, |row| row.started.0, now), has_more)
    };
    html(&ListPage {
        layout: Layout::signed_in("Incidents", "incidents", &user),
        show,
        open: count,
        more_ongoing: if show == Show::All && page == 1 {
            count.saturating_sub(ongoing.len())
        } else {
            0
        },
        ongoing,
        days,
        page,
        has_more,
    })
}

async fn incident_page(
    state: &WebState,
    user: &SignedIn,
    id: IncidentId,
    body: String,
    errors: FieldErrors,
) -> Result<IncidentPage, WebError> {
    let storage = state.api().storage();
    let record = storage.incident(user.account(), id).await?;
    let notes = storage
        .incident_notes(user.account(), id)
        .await?
        .into_iter()
        .rev()
        .map(|note| NoteRow {
            at: Stamp(note.at),
            body: note.body,
        })
        .collect();
    let monitor = record.incident.monitor;
    let mut shown_on = Vec::new();
    if can_edit(user) {
        for page in storage.status_pages(user.account()).await? {
            if page.published
                && storage
                    .status_page_monitors(user.account(), page.id)
                    .await?
                    .iter()
                    .any(|listed| listed.monitor == monitor)
            {
                shown_on.push((page.title, page.slug));
            }
        }
    }
    let names = names(state, user).await?;
    let incident = incident_rows(vec![record], &names, state.api().now())
        .into_iter()
        .next()
        .ok_or_else(WebError::not_found)?;
    Ok(IncidentPage {
        layout: Layout::signed_in(format!("Incident: {}", incident.monitor), "incidents", user),
        incident,
        notes,
        shown_on,
        body,
        errors,
    })
}

/// `GET /incidents/{id}`.
pub(crate) async fn show(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    let id = IncidentId(path_id(&id)?);
    html(&incident_page(&state, &user, id, String::new(), FieldErrors::default()).await?)
}

/// `POST /incidents/{id}/notes`.
pub(crate) async fn add_note(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<NoteForm>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let id = IncidentId(path_id(&id)?);
    let api = state.api();
    let body = form.body.trim();
    let wrong = |message: String| {
        let mut errors = FieldErrors::default();
        errors.add("body", message);
        errors
    };
    let result = if body.is_empty() {
        Err(wrong("Write an update first.".to_owned()))
    } else {
        match api
            .storage()
            .add_incident_note(user.account(), id, api.now(), body)
            .await
        {
            Ok(_) => Ok(()),
            Err(uptimefish_storage::StorageError::Invalid(message)) => {
                Err(wrong(sentence(message)))
            }
            Err(error) => return Err(error.into()),
        }
    };
    match result {
        Ok(()) => Ok(said(
            see_other(&headers, &format!("/incidents/{}", id.get())),
            "update-posted",
        )),
        Err(errors) => html_with(
            StatusCode::UNPROCESSABLE_ENTITY,
            &incident_page(&state, &user, id, form.body, errors).await?,
        ),
    }
}

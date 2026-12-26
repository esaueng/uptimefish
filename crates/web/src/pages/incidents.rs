//! Incidents: the account's list, one incident's page and its notes.
//!
//! The list's filters are query parameters ([`query`]). Ongoing incidents
//! come first on it, however long ago they began, then resolved ones by
//! day, newest first.

use std::collections::HashMap;

use askama::Template;
use axum::Form;
use axum::extract::{Path, RawQuery, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use uptimefish_core::{MonitorId, Timestamp};
use uptimefish_storage::{
    IncidentCounts, IncidentFilter, IncidentId, IncidentRecord, MonitorRecord, Page, StorageError,
};

use self::query::ListQuery;
use super::dashboard::When;
use super::dashboard::query::Active;
use super::monitors::path_id;
use super::{html, html_with};
use crate::auth::SignedIn;
use crate::checks;
use crate::error::{WebError, headline, sentence};
use crate::format::{self, Day, Stamp};
use crate::forms::FieldErrors;
use crate::layout::{self, Layout};
use crate::notice::{self, Notice};
use crate::state::WebState;

mod query;

/// Incidents per page of the list.
const PER_PAGE: u32 = 25;

/// An incident in a list.
pub(crate) struct IncidentRow {
    pub id: u64,
    pub monitor_id: u64,
    pub monitor: String,
    /// The monitor was deleted: there is nothing to link to.
    pub gone: bool,
    pub cause: String,
    pub open: bool,
    pub started: Stamp,
    pub resolved: Option<Stamp>,
    pub duration: String,
    pub began: When,
    pub ended: Option<When>,
}

/// An incident that is not over, with the last thing said about it.
struct OngoingRow {
    incident: IncidentRow,
    /// The newest update and when it was posted.
    update: Option<(String, When)>,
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
            let name = names.get(&incident.monitor);
            IncidentRow {
                id: record.id.get(),
                monitor_id: incident.monitor.get(),
                monitor: name
                    .cloned()
                    .unwrap_or_else(|| "Deleted monitor".to_owned()),
                gone: name.is_none(),
                cause: headline(&incident.cause.to_string()),
                open: incident.is_open(),
                started: Stamp(incident.started_at),
                resolved: incident.resolved_at.map(Stamp),
                duration: format::duration(incident.duration(now)),
                began: When::of(now, incident.started_at),
                ended: incident.resolved_at.map(|at| When::of(now, at)),
            }
        })
        .collect()
}

/// One of the list's status filters.
struct Chip {
    /// Ends the ids of the chip and of its count.
    key: &'static str,
    label: &'static str,
    /// Its status symbol; All has none.
    dot: Option<&'static str>,
    count: u64,
    href: String,
    current: bool,
}

#[derive(Template)]
#[template(path = "incidents.html")]
struct ListPage {
    layout: Layout,
    filters: ListQuery,
    active: Vec<Active>,
    /// The Monitor menu's choices, by name: id, name and whether it is chosen.
    monitors: Vec<(u64, String, bool)>,
    /// Ongoing ones that can be checked now, by someone who may.
    checkable: Vec<u64>,
    /// What the filters leave, whatever the status.
    counts: IncidentCounts,
    /// All the account's incidents.
    all: u64,
    /// What the filters leave, over every page.
    total: u64,
    page: u32,
    pages: u32,
    ongoing: Vec<OngoingRow>,
    /// Resolved incidents by the day they began.
    days: Vec<Day<IncidentRow>>,
    /// How many incidents are on this page.
    listed: usize,
}

impl ListPage {
    fn chips(&self) -> Vec<Chip> {
        let chip = |open: Option<bool>, key, label, dot, count| Chip {
            key,
            label,
            dot,
            count,
            href: self.filters.chip_href(open),
            current: self.filters.open == open,
        };
        let IncidentCounts { open, resolved } = self.counts;
        vec![
            chip(None, "all", "All", None, open + resolved),
            chip(Some(true), "open", "Ongoing", Some("down"), open),
            chip(Some(false), "resolved", "Resolved", Some("up"), resolved),
        ]
    }

    /// Whether the list shows one status only.
    fn only(&self, open: bool) -> bool {
        self.filters.open == Some(open)
    }

    /// Whether to say above the resolved ones that all is well: nothing is
    /// ongoing, and nothing is left out that could be.
    fn all_clear(&self) -> bool {
        self.counts.open == 0
            && self.page == 1
            && self.filters.open.is_none()
            && !self.filters.is_narrowed()
    }

    /// Where the page asks for its own refresh.
    fn live_href(&self) -> String {
        self.filters.live_href(self.page)
    }

    fn can_check(&self, incident: &IncidentRow) -> bool {
        incident.open && self.checkable.contains(&incident.monitor_id)
    }

    /// The first and last incident on this page, counted over all of them.
    fn range(&self) -> (u64, u64) {
        let before = u64::from(self.page - 1) * u64::from(PER_PAGE);
        (before + 1, before + self.listed as u64)
    }
}

/// A moment of an incident: its start, its end, or a note someone wrote.
struct Entry {
    at: When,
    exact: Stamp,
    /// The status it changed to, `down` or `up`; none for a note.
    status: Option<&'static str>,
    text: String,
}

#[derive(Template)]
#[template(path = "incident.html")]
struct IncidentPage {
    layout: Layout,
    incident: IncidentRow,
    /// Whether "Check now" works for the monitor, see [`checks::can_check`].
    checkable: bool,
    /// The monitor is paused, so the incident stays open until it is
    /// resumed and passes a check.
    paused: bool,
    /// The monitor's other incidents.
    others: u64,
    /// Newest first.
    timeline: Vec<Entry>,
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

/// `GET /incidents`, filtered by `status`, `q`, `monitor` and `since`, one
/// `page` at a time, and `GET /incidents/live`, the same page for its own
/// refresh.
pub(crate) async fn list(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    RawQuery(query): RawQuery,
) -> Result<Response, WebError> {
    let page = list_page(&state, &user, ListQuery::parse(query.as_deref())).await?;
    let mut response = html(&page)?;
    // The filter form sends every field, also those nobody filled in. The
    // address bar gets the short way to say the same.
    if headers
        .get("hx-trigger")
        .is_some_and(|id| id == "incident-filters")
        && let Ok(url) = HeaderValue::from_str(&page.filters.href())
    {
        response.headers_mut().insert("hx-push-url", url);
    }
    Ok(response)
}

/// A page of the list, from at most six storage reads.
async fn list_page(
    state: &WebState,
    user: &SignedIn,
    mut filters: ListQuery,
) -> Result<ListPage, WebError> {
    let storage = state.api().storage();
    let account = user.account();
    let now = state.api().now();
    let mut records = storage.monitors(account).await?;
    records.sort_by_cached_key(|record| record.monitor.name.to_lowercase());
    let names: HashMap<MonitorId, String> = records
        .iter()
        .map(|record| (record.monitor.id, record.monitor.name.clone()))
        .collect();
    // One that is not the account's, or is gone, filters nothing.
    filters.monitor = filters.monitor.filter(|id| names.contains_key(id));
    let active = filters.active(
        filters
            .monitor
            .and_then(|id| names.get(&id).map(String::as_str)),
    );

    let filter = filters.filter(now);
    let counts = storage.incident_counts(account, &filter).await?;
    let all = if filters.is_narrowed() {
        storage
            .incident_counts(account, &IncidentFilter::default())
            .await?
    } else {
        counts
    };
    // Ongoing ones first, then resolved ones, as if they were one list.
    let open = if filters.open == Some(false) {
        0
    } else {
        counts.open
    };
    let resolved = if filters.open == Some(true) {
        0
    } else {
        counts.resolved
    };
    let total = open + resolved;
    let per_page = u64::from(PER_PAGE);
    // Past the end, the last page there is.
    let pages = u32::try_from(total.div_ceil(per_page).max(1)).unwrap_or(u32::MAX);
    let page = filters.page().min(pages);
    let skip = u64::from(page - 1) * per_page;
    let fetch = async |open: bool, limit: u32, skip: u64| {
        let filter = IncidentFilter {
            open: Some(open),
            ..filter.clone()
        };
        storage
            .filtered_incidents(account, &filter, Page::new(limit, skip))
            .await
    };
    let ongoing = if skip < open {
        fetch(true, PER_PAGE, skip).await?
    } else {
        Vec::new()
    };
    let room = PER_PAGE.saturating_sub(u32::try_from(ongoing.len()).unwrap_or(PER_PAGE));
    let resolved = if room > 0 && resolved > 0 {
        fetch(false, room, skip.saturating_sub(open)).await?
    } else {
        Vec::new()
    };

    let listed = ongoing.len() + resolved.len();
    let resolved = incident_rows(resolved, &names, now);
    Ok(ListPage {
        layout: Layout::signed_in("Incidents", "incidents", user),
        active,
        checkable: if layout::can_edit(user) {
            records
                .iter()
                .filter(|record| checks::can_check(record))
                .map(|record| record.monitor.id.get())
                .collect()
        } else {
            Vec::new()
        },
        monitors: records
            .into_iter()
            .map(|record| {
                let monitor = record.monitor;
                let chosen = filters.monitor == Some(monitor.id);
                (monitor.id.get(), monitor.name, chosen)
            })
            .collect(),
        counts,
        all: all.open + all.resolved,
        total,
        page,
        pages,
        ongoing: with_updates(state, user, ongoing, &names, now).await?,
        days: format::by_day(resolved, |row| row.started.0, now),
        listed,
        filters,
    })
}

/// Rows for ongoing incidents, each with its newest update.
async fn with_updates(
    state: &WebState,
    user: &SignedIn,
    ongoing: Vec<IncidentRecord>,
    names: &HashMap<MonitorId, String>,
    now: Timestamp,
) -> Result<Vec<OngoingRow>, WebError> {
    let monitors: Vec<MonitorId> = ongoing
        .iter()
        .map(|record| record.incident.monitor)
        .collect();
    let mut updates: HashMap<u64, (String, When)> = HashMap::new();
    if !monitors.is_empty() {
        // "Open, or started since" a time that never comes: the open one of
        // each monitor, with its notes.
        let never = Timestamp::from_unix_millis(i64::MAX);
        let most = u32::try_from(monitors.len()).unwrap_or(PER_PAGE);
        for (record, notes) in state
            .api()
            .storage()
            .recent_incidents(user.account(), &monitors, never, most)
            .await?
        {
            if let Some(note) = notes.into_iter().next_back() {
                updates.insert(record.id.get(), (note.body, When::of(now, note.at)));
            }
        }
    }
    Ok(incident_rows(ongoing, names, now)
        .into_iter()
        .map(|incident| OngoingRow {
            update: updates.remove(&incident.id),
            incident,
        })
        .collect())
}

async fn incident_page(
    state: &WebState,
    user: &SignedIn,
    id: IncidentId,
    body: String,
    errors: FieldErrors,
) -> Result<IncidentPage, WebError> {
    let storage = state.api().storage();
    let account = user.account();
    let now = state.api().now();
    let record = storage.incident(account, id).await?;
    let notes = storage.incident_notes(account, id).await?;
    let monitor = match storage.monitor(account, record.incident.monitor).await {
        Ok(monitor) => Some(monitor),
        Err(StorageError::NotFound) => None,
        Err(error) => return Err(error.into()),
    };
    let of_monitor = IncidentFilter {
        monitor: Some(record.incident.monitor),
        ..IncidentFilter::default()
    };
    let counts = storage.incident_counts(account, &of_monitor).await?;
    let names = monitor
        .iter()
        .map(|record| (record.monitor.id, record.monitor.name.clone()))
        .collect();
    let incident = incident_rows(vec![record], &names, now)
        .into_iter()
        .next()
        .ok_or_else(WebError::not_found)?;
    let notes = notes.into_iter().map(|note| (note.at, note.body)).collect();
    Ok(IncidentPage {
        layout: Layout::signed_in(format!("Incident: {}", incident.monitor), "incidents", user),
        checkable: monitor.as_ref().is_some_and(can_check(user)),
        paused: monitor.as_ref().is_some_and(|record| record.monitor.paused),
        others: (counts.open + counts.resolved).saturating_sub(1),
        timeline: timeline(&incident, notes, now),
        shown_on: Vec::new(),
        incident,
        body,
        errors,
    })
}

/// The titles and addresses of the public pages that show `incident`'s
/// updates, for the form that posts one.
async fn shown_on(
    state: &WebState,
    user: &SignedIn,
    incident: &IncidentRow,
) -> Result<Vec<(String, String)>, WebError> {
    let mut shown_on = Vec::new();
    if !layout::can_edit(user) {
        return Ok(shown_on);
    }
    let storage = state.api().storage();
    let account = user.account();
    for page in storage.status_pages(account).await? {
        if page.published
            && storage
                .status_page_monitors(account, page.id)
                .await?
                .iter()
                .any(|listed| listed.monitor.get() == incident.monitor_id)
        {
            shown_on.push((page.title, page.slug));
        }
    }
    Ok(shown_on)
}

/// Whether `user` may have a monitor checked now, and it can be.
fn can_check(user: &SignedIn) -> impl Fn(&MonitorRecord) -> bool {
    let allowed = layout::can_edit(user);
    move |record| allowed && checks::can_check(record)
}

/// What happened, newest first: the recovery and the notes, in whichever
/// order they came, back to how it began.
fn timeline(incident: &IncidentRow, notes: Vec<(Timestamp, String)>, now: Timestamp) -> Vec<Entry> {
    let mut moments: Vec<(Timestamp, Option<&'static str>, String)> = notes
        .into_iter()
        .map(|(at, body)| (at, None, body))
        .collect();
    if let Some(Stamp(at)) = incident.resolved {
        moments.push((
            at,
            Some("up"),
            format!("Recovered after {}", incident.duration),
        ));
    }
    moments.sort_by_key(|(at, ..)| *at);
    let Stamp(start) = incident.started;
    let began = (
        start,
        Some("down"),
        format!("Went down: {}", incident.cause),
    );
    moments
        .into_iter()
        .rev()
        .chain([began])
        .map(|(at, status, text)| Entry {
            at: When::of(now, at),
            exact: Stamp(at),
            status,
            text,
        })
        .collect()
}

/// `GET /incidents/{id}`.
pub(crate) async fn show(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    let id = IncidentId(path_id(&id)?);
    let mut page = incident_page(&state, &user, id, String::new(), FieldErrors::default()).await?;
    page.shown_on = shown_on(&state, &user, &page.incident).await?;
    html(&page)
}

/// `GET /incidents/{id}/live`: the same page, for its own refresh. Once the
/// incident is gone the browser loads the page again, which says so.
pub(crate) async fn live(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    let id = IncidentId(path_id(&id)?);
    match incident_page(&state, &user, id, String::new(), FieldErrors::default()).await {
        Err(WebError::Api(error)) if error.status() == StatusCode::NOT_FOUND => {
            Ok((StatusCode::NOT_FOUND, [("hx-refresh", "true")]).into_response())
        }
        // Without `shown_on`: the refresh leaves the form as it is.
        page => html(&page?),
    }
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
    let wrong = |message: &str| {
        let mut errors = FieldErrors::default();
        errors.add("body", message);
        errors
    };
    let result = if body.is_empty() {
        Err(wrong("Write an update first."))
    } else {
        match api
            .storage()
            .add_incident_note(user.account(), id, api.now(), body)
            .await
        {
            Ok(_) => Ok(()),
            Err(StorageError::Invalid(message)) => Err(wrong(&sentence(message))),
            Err(error) => return Err(error.into()),
        }
    };
    match result {
        Ok(()) => notice::respond(
            &state,
            &headers,
            &format!("/incidents/{}", id.get()),
            Ok(Notice::good("Update posted.")),
        ),
        Err(errors) => {
            let mut page = incident_page(&state, &user, id, form.body, errors).await?;
            page.shown_on = shown_on(&state, &user, &page.incident).await?;
            html_with(StatusCode::UNPROCESSABLE_ENTITY, &page)
        }
    }
}

#[cfg(test)]
mod tests {
    use uptimefish_core::{Failure, Incident};
    use uptimefish_storage::AccountId;

    use super::*;

    /// Incidents go with their monitor, but a page may have read one just
    /// before.
    #[test]
    fn a_deleted_monitors_incident_has_nothing_to_link_to() {
        let at = |millis| Timestamp::from_unix_millis(millis);
        let record = |monitor| IncidentRecord {
            id: IncidentId(3),
            account: AccountId(1),
            incident: Incident {
                monitor: MonitorId(monitor),
                started_at: at(0),
                resolved_at: Some(at(540_000)),
                cause: Failure::Status { code: 503 },
            },
        };
        let names = HashMap::from([(MonitorId(1), "Orders API".to_owned())]);
        let rows = incident_rows(vec![record(1), record(2)], &names, at(600_000));
        assert_eq!(
            (rows[0].monitor.as_str(), rows[0].gone),
            ("Orders API", false)
        );
        assert_eq!(
            (rows[1].monitor.as_str(), rows[1].gone),
            ("Deleted monitor", true)
        );
        assert_eq!(rows[1].duration, "9m");

        // A note from before the recovery stays below it, and one that has
        // the very time of the start stays above that.
        let notes = vec![(at(0), "First".to_owned()), (at(1), "Second".to_owned())];
        let story: Vec<_> = timeline(&rows[1], notes, at(600_000))
            .into_iter()
            .map(|entry| entry.text)
            .collect();
        assert_eq!(
            story,
            [
                "Recovered after 9m",
                "Second",
                "First",
                "Went down: HTTP 503"
            ]
        );
    }
}

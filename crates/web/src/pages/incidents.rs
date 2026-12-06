//! Incidents: the account's list, one incident's page and its notes.

use std::collections::HashMap;

use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use uptimeworker_core::{MonitorId, Timestamp};
use uptimeworker_storage::{IncidentId, IncidentRecord, Page};

use super::monitors::path_id;
use super::{PageQuery, html, html_with};
use crate::auth::{SignedIn, see_other};
use crate::error::{WebError, sentence};
use crate::format;
use crate::forms::FieldErrors;
use crate::layout::Layout;
use crate::state::WebState;

/// Incidents per page of the list.
const PER_PAGE: u32 = 25;

/// An incident in a list.
pub(crate) struct IncidentRow {
    pub id: u64,
    pub monitor_id: u64,
    pub monitor: String,
    pub cause: String,
    pub open: bool,
    pub started: String,
    pub resolved: Option<String>,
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
                cause: sentence(&incident.cause.to_string()),
                open: incident.is_open(),
                started: format::time(incident.started_at),
                resolved: incident.resolved_at.map(format::time),
                duration: format::duration(incident.duration(now)),
            }
        })
        .collect()
}

/// A note on an incident.
pub(crate) struct NoteRow {
    pub at: String,
    pub body: String,
}

#[derive(Template)]
#[template(path = "incidents.html")]
struct ListPage {
    layout: Layout,
    incidents: Vec<IncidentRow>,
    page: u32,
    has_more: bool,
}

#[derive(Template)]
#[template(path = "incident.html")]
struct IncidentPage {
    layout: Layout,
    incident: IncidentRow,
    notes: Vec<NoteRow>,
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

/// `GET /incidents?page=`: newest first.
pub(crate) async fn list(
    State(state): State<WebState>,
    user: SignedIn,
    Query(query): Query<PageQuery>,
) -> Result<Response, WebError> {
    let page = query.number();
    // One extra row says whether there is a next page.
    let paging = Page::new(PER_PAGE + 1, u64::from(page - 1) * u64::from(PER_PAGE));
    let mut incidents = state
        .api()
        .storage()
        .incidents(user.account(), paging)
        .await?;
    let has_more = incidents.len() > PER_PAGE as usize;
    incidents.truncate(PER_PAGE as usize);
    let names = names(&state, &user).await?;
    html(&ListPage {
        layout: Layout::signed_in("Incidents", "incidents", &user),
        incidents: incident_rows(incidents, &names, state.api().now()),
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
        .map(|note| NoteRow {
            at: format::time(note.at),
            body: note.body,
        })
        .collect();
    let names = names(state, user).await?;
    let incident = incident_rows(vec![record], &names, state.api().now())
        .into_iter()
        .next()
        .ok_or_else(WebError::not_found)?;
    Ok(IncidentPage {
        layout: Layout::signed_in(format!("Incident: {}", incident.monitor), "incidents", user),
        incident,
        notes,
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
    let result = if body.is_empty() {
        Err(FieldErrors::form("Write a note first."))
    } else {
        match api
            .storage()
            .add_incident_note(user.account(), id, api.now(), body)
            .await
        {
            Ok(_) => Ok(()),
            Err(uptimeworker_storage::StorageError::Invalid(message)) => {
                Err(FieldErrors::form(sentence(message)))
            }
            Err(error) => return Err(error.into()),
        }
    };
    match result {
        Ok(()) => Ok(see_other(
            &headers,
            &format!("/incidents/{}#notes", id.get()),
        )),
        Err(errors) => html_with(
            StatusCode::UNPROCESSABLE_ENTITY,
            &incident_page(&state, &user, id, form.body, errors).await?,
        ),
    }
}

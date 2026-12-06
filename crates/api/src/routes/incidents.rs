//! Incidents and their notes.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use uptimeworker_core::{Incident, MonitorId, Timestamp};
use uptimeworker_storage::{IncidentId, IncidentNote, IncidentRecord, NoteId};

use super::{List, Paging};
use crate::auth::{Admin, CurrentUser, RequireRole};
use crate::error::ApiError;
use crate::extract::{Json, Path, Query};
use crate::state::ApiState;

#[derive(Debug, Serialize)]
struct IncidentView {
    id: IncidentId,
    #[serde(flatten)]
    incident: Incident,
    open: bool,
    /// Milliseconds, so far for an open incident.
    duration: u64,
}

impl IncidentView {
    fn new(record: IncidentRecord, now: Timestamp) -> Self {
        let duration = u64::try_from(record.incident.duration(now).as_millis()).unwrap_or(u64::MAX);
        Self {
            id: record.id,
            open: record.incident.is_open(),
            incident: record.incident,
            duration,
        }
    }
}

#[derive(Debug, Serialize)]
struct NoteView {
    id: NoteId,
    incident: IncidentId,
    at: Timestamp,
    body: String,
}

impl From<IncidentNote> for NoteView {
    fn from(note: IncidentNote) -> Self {
        Self {
            id: note.id,
            incident: note.incident,
            at: note.at,
            body: note.body,
        }
    }
}

/// `GET /incidents`: newest first.
pub(super) async fn list(
    State(state): State<ApiState>,
    current: CurrentUser,
    Query(paging): Query<Paging>,
) -> Result<Response, ApiError> {
    let page = paging.page()?;
    let now = state.now();
    let incidents = state.storage().incidents(current.account(), page).await?;
    let views = incidents
        .into_iter()
        .map(|record| IncidentView::new(record, now))
        .collect();
    Ok(List::paged(views, page).into_response())
}

/// `GET /monitors/{id}/incidents`: newest first.
pub(super) async fn for_monitor(
    State(state): State<ApiState>,
    current: CurrentUser,
    Path(id): Path<u64>,
    Query(paging): Query<Paging>,
) -> Result<Response, ApiError> {
    let page = paging.page()?;
    let account = current.account();
    // 404 for another account's monitor rather than an empty list.
    let monitor = state.storage().monitor(account, MonitorId(id)).await?;
    let now = state.now();
    let incidents = state
        .storage()
        .monitor_incidents(account, monitor.monitor.id, page)
        .await?;
    let views = incidents
        .into_iter()
        .map(|record| IncidentView::new(record, now))
        .collect();
    Ok(List::paged(views, page).into_response())
}

/// `GET /incidents/{id}`.
pub(super) async fn get(
    State(state): State<ApiState>,
    current: CurrentUser,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    let record = state
        .storage()
        .incident(current.account(), IncidentId(id))
        .await?;
    Ok(axum::Json(IncidentView::new(record, state.now())).into_response())
}

/// `GET /incidents/{id}/notes`: oldest first.
pub(super) async fn notes(
    State(state): State<ApiState>,
    current: CurrentUser,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    let account = current.account();
    let incident = state.storage().incident(account, IncidentId(id)).await?;
    let notes = state.storage().incident_notes(account, incident.id).await?;
    Ok(List::all(notes.into_iter().map(NoteView::from).collect()).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NewNote {
    body: String,
}

/// `POST /incidents/{id}/notes`.
pub(super) async fn add_note(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
    Json(note): Json<NewNote>,
) -> Result<Response, ApiError> {
    let note = state
        .storage()
        .add_incident_note(current.account(), IncidentId(id), state.now(), &note.body)
        .await?;
    Ok((StatusCode::CREATED, axum::Json(NoteView::from(note))).into_response())
}

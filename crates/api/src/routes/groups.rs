//! Monitor groups and tags.
//!
//! Groups are the dashboard's collapsible sections; a monitor sits in at
//! most one. Tags are free-form labels, many per monitor. Both belong to an
//! account and have names unique within it, ignoring case (409
//! `name_taken`). Anyone in the account may read them; owners and admins
//! change them.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use uptimeworker_core::{MonitorId, Timestamp};
use uptimeworker_storage::{MonitorGroup, MonitorGroupId, Role, Tag, TagId};

use super::List;
use crate::auth::{Admin, CurrentUser, RequireRole};
use crate::error::ApiError;
use crate::extract::{Json, Path};
use crate::state::ApiState;

/// `{"name": "..."}`, for creating or renaming a group or tag.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NameInput {
    pub name: String,
}

/// `{"groups": [ids]}`: the new display order.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OrderInput {
    groups: Vec<MonitorGroupId>,
}

/// `{"tags": [ids]}`: a monitor's tags.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TagsInput {
    tags: Vec<TagId>,
}

/// A group as the API shows it.
#[derive(Debug, Clone, Serialize)]
pub struct GroupView {
    pub id: MonitorGroupId,
    pub name: String,
    pub position: i64,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl From<MonitorGroup> for GroupView {
    fn from(group: MonitorGroup) -> Self {
        Self {
            id: group.id,
            name: group.name,
            position: group.position,
            created_at: group.created_at,
            updated_at: group.updated_at,
        }
    }
}

/// A tag as the API shows it.
#[derive(Debug, Clone, Serialize)]
pub struct TagView {
    pub id: TagId,
    pub name: String,
    pub created_at: Timestamp,
}

impl From<Tag> for TagView {
    fn from(tag: Tag) -> Self {
        Self {
            id: tag.id,
            name: tag.name,
            created_at: tag.created_at,
        }
    }
}

/// `GET /groups`, in display order.
pub(super) async fn list_groups(
    State(state): State<ApiState>,
    current: CurrentUser,
) -> Result<Response, ApiError> {
    let groups = state.storage().groups(current.account()).await?;
    Ok(List::all(groups.into_iter().map(GroupView::from).collect()).into_response())
}

/// `POST /groups`.
pub(super) async fn create_group(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Json(input): Json<NameInput>,
) -> Result<Response, ApiError> {
    let group = create_monitor_group(&state, &current, &input.name).await?;
    Ok((StatusCode::CREATED, axum::Json(GroupView::from(group))).into_response())
}

/// Creates a group after the account's others, for an owner or admin.
pub async fn create_monitor_group(
    state: &ApiState,
    current: &CurrentUser,
    name: &str,
) -> Result<MonitorGroup, ApiError> {
    current.require(Role::Admin)?;
    Ok(state
        .storage()
        .create_group(current.account(), name, state.now())
        .await?)
}

/// `PATCH /groups/{id}`: renames it.
pub(super) async fn rename_group(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
    Json(input): Json<NameInput>,
) -> Result<Response, ApiError> {
    let group = state
        .storage()
        .rename_group(
            current.account(),
            MonitorGroupId(id),
            &input.name,
            state.now(),
        )
        .await?;
    Ok(axum::Json(GroupView::from(group)).into_response())
}

/// `DELETE /groups/{id}`: its monitors become ungrouped.
pub(super) async fn delete_group(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    state
        .storage()
        .delete_group(current.account(), MonitorGroupId(id))
        .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `PUT /groups/order`: the listed groups first, in that order.
pub(super) async fn reorder_groups(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Json(input): Json<OrderInput>,
) -> Result<Response, ApiError> {
    let account = current.account();
    state
        .storage()
        .reorder_groups(account, &input.groups, state.now())
        .await?;
    let groups = state.storage().groups(account).await?;
    Ok(List::all(groups.into_iter().map(GroupView::from).collect()).into_response())
}

/// `GET /tags`, by name.
pub(super) async fn list_tags(
    State(state): State<ApiState>,
    current: CurrentUser,
) -> Result<Response, ApiError> {
    let tags = state.storage().tags(current.account()).await?;
    Ok(List::all(tags.into_iter().map(TagView::from).collect()).into_response())
}

/// `POST /tags`.
pub(super) async fn create_tag(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Json(input): Json<NameInput>,
) -> Result<Response, ApiError> {
    let tag = state
        .storage()
        .create_tag(current.account(), &input.name, state.now())
        .await?;
    Ok((StatusCode::CREATED, axum::Json(TagView::from(tag))).into_response())
}

/// `PATCH /tags/{id}`: renames it.
pub(super) async fn rename_tag(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
    Json(input): Json<NameInput>,
) -> Result<Response, ApiError> {
    let tag = state
        .storage()
        .rename_tag(current.account(), TagId(id), &input.name)
        .await?;
    Ok(axum::Json(TagView::from(tag)).into_response())
}

/// `DELETE /tags/{id}`: also removes it from every monitor.
pub(super) async fn delete_tag(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    state
        .storage()
        .delete_tag(current.account(), TagId(id))
        .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `PUT /monitors/{id}/tags`: replaces the monitor's tags.
pub(super) async fn set_monitor_tags(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
    Json(input): Json<TagsInput>,
) -> Result<Response, ApiError> {
    let monitor = MonitorId(id);
    state
        .storage()
        .set_monitor_tags(current.account(), monitor, &input.tags)
        .await?;
    let mut tags: Vec<TagId> = input.tags;
    tags.sort();
    tags.dedup();
    Ok(axum::Json(TagsInput { tags }).into_response())
}

//! Managing push agents: list, create and delete them, and create and
//! revoke their tokens.
//!
//! Owners and admins manage agents; viewers can list them and their tokens,
//! never a token's secret. A token's secret is shown once, in the response
//! that created it; storage keeps only its hash. An agent has at most two
//! tokens that are not revoked, so a new one can be rolled out before the
//! old one is revoked. Everything here answers 404 while agents are
//! disabled.

use std::collections::HashMap;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use uptimefish_core::agent::{AgentStatus, agent_status};
use uptimefish_core::{Interval, LocationId, Timestamp};
use uptimefish_storage::{Agent, AgentToken, AgentTokenId, Role, TokenHash};

use super::List;
use crate::auth::token::new_agent_token;
use crate::auth::{Admin, CurrentUser, RequireRole};
use crate::error::ApiError;
use crate::extract::{Json, Path};
use crate::state::ApiState;

/// Longest agent name, in characters.
pub const MAX_AGENT_NAME_CHARS: usize = 100;

/// An agent and what the dashboard shows about it.
#[derive(Debug, Clone)]
pub struct AgentSummary {
    pub agent: Agent,
    /// Whether it is reaching the server now.
    pub status: AgentStatus,
    /// Monitors assigned to it, paused or not.
    pub monitors: u32,
}

#[derive(Debug, Serialize)]
struct AgentView {
    id: LocationId,
    name: String,
    created_at: Timestamp,
    last_seen_at: Option<Timestamp>,
    status: AgentStatus,
    monitors: u32,
    /// The first token, present only in the response that created the agent.
    #[serde(skip_serializing_if = "Option::is_none")]
    token: Option<TokenView>,
}

impl From<AgentSummary> for AgentView {
    fn from(summary: AgentSummary) -> Self {
        let agent = summary.agent;
        Self {
            id: agent.id,
            name: agent.name,
            created_at: agent.created_at,
            last_seen_at: agent.last_seen_at,
            status: summary.status,
            monitors: summary.monitors,
            token: None,
        }
    }
}

#[derive(Debug, Serialize)]
struct TokenView {
    id: AgentTokenId,
    created_at: Timestamp,
    last_used_at: Option<Timestamp>,
    revoked_at: Option<Timestamp>,
    /// The secret, present only in the response that created the token.
    #[serde(skip_serializing_if = "Option::is_none")]
    token: Option<String>,
}

impl TokenView {
    fn new(token: AgentToken, secret: Option<String>) -> Self {
        Self {
            id: token.id,
            created_at: token.created_at,
            last_used_at: token.last_used_at,
            revoked_at: token.revoked_at,
            token: secret,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NewAgent {
    name: String,
}

/// 404 unless agents are enabled.
pub(crate) fn ensure_enabled(state: &ApiState) -> Result<(), ApiError> {
    if state.config().agents_enabled {
        Ok(())
    } else {
        Err(ApiError::not_found())
    }
}

/// The account's agents, oldest first, with their status and how many
/// monitors run from each. Any signed-in user.
pub async fn list_agents(
    state: &ApiState,
    current: &CurrentUser,
) -> Result<Vec<AgentSummary>, ApiError> {
    ensure_enabled(state)?;
    let account = current.account();
    let agents = state.storage().agents(account).await?;
    let mut assigned: HashMap<LocationId, (u32, Option<Interval>)> = HashMap::new();
    for record in state.storage().monitors(account).await? {
        let Some(location) = record.location else {
            continue;
        };
        let (count, shortest) = assigned.entry(location).or_default();
        *count += 1;
        if !record.monitor.paused {
            *shortest =
                Some(shortest.map_or(record.monitor.interval, |s| s.min(record.monitor.interval)));
        }
    }
    let now = state.now();
    Ok(agents
        .into_iter()
        .map(|agent| {
            let (monitors, shortest) = assigned.get(&agent.id).copied().unwrap_or_default();
            AgentSummary {
                status: agent_status(agent.last_seen_at, shortest, now),
                monitors,
                agent,
            }
        })
        .collect())
}

/// Creates an agent with its first token for an owner or admin, within
/// the deployment's agent limit. Returns the token's secret, the only time
/// it is available.
pub async fn create_agent(
    state: &ApiState,
    current: &CurrentUser,
    name: &str,
) -> Result<(Agent, AgentToken, String), ApiError> {
    ensure_enabled(state)?;
    current.require(Role::Admin)?;
    let name = name.trim();
    if name.is_empty() || name.chars().count() > MAX_AGENT_NAME_CHARS {
        return Err(ApiError::invalid("the name must be 1 to 100 characters"));
    }
    let account = current.account();
    let existing = state.storage().count_agents(account).await?;
    state.config().limits.allow_new_agent(existing)?;
    let now = state.now();
    let agent = state.storage().create_agent(account, name, now).await?;
    let (token, secret) = issue_token(state, current, agent.id).await?;
    Ok((agent, token, secret))
}

/// Deletes an agent for an owner or admin. Refused with 409 `in_use` while
/// a monitor runs from it.
pub async fn delete_agent(
    state: &ApiState,
    current: &CurrentUser,
    id: LocationId,
) -> Result<(), ApiError> {
    ensure_enabled(state)?;
    current.require(Role::Admin)?;
    state
        .storage()
        .delete_agent(current.account(), id)
        .await
        .map_err(|error| match error {
            uptimefish_storage::StorageError::Conflict(uptimefish_storage::ConflictKind::InUse) => {
                ApiError::conflict(
                    "in_use",
                    "monitors still run from this agent; move or delete them first",
                )
            }
            other => other.into(),
        })
}

/// A new token for one of the account's agents, for an owner or admin,
/// with its secret. Refused with 409 `too_many_tokens` while the agent has
/// two that are not revoked.
pub async fn create_agent_token(
    state: &ApiState,
    current: &CurrentUser,
    agent: LocationId,
) -> Result<(AgentToken, String), ApiError> {
    ensure_enabled(state)?;
    current.require(Role::Admin)?;
    issue_token(state, current, agent).await
}

async fn issue_token(
    state: &ApiState,
    current: &CurrentUser,
    agent: LocationId,
) -> Result<(AgentToken, String), ApiError> {
    let secret = new_agent_token()?;
    let token = state
        .storage()
        .create_agent_token(
            current.account(),
            agent,
            &TokenHash::of(&secret),
            state.now(),
        )
        .await?;
    Ok((token, secret))
}

/// Revokes one of an agent's tokens for an owner or admin. It stops working
/// at once.
pub async fn revoke_agent_token(
    state: &ApiState,
    current: &CurrentUser,
    agent: LocationId,
    token: AgentTokenId,
) -> Result<(), ApiError> {
    ensure_enabled(state)?;
    current.require(Role::Admin)?;
    state
        .storage()
        .revoke_agent_token(current.account(), agent, token, state.now())
        .await?;
    Ok(())
}

/// `GET /agents`.
pub(super) async fn list(
    State(state): State<ApiState>,
    current: CurrentUser,
) -> Result<Response, ApiError> {
    let agents = list_agents(&state, &current).await?;
    Ok(List::all(agents.into_iter().map(AgentView::from).collect()).into_response())
}

/// `POST /agents`: the new agent, with its first token's secret.
pub(super) async fn create(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Json(body): Json<NewAgent>,
) -> Result<Response, ApiError> {
    let (agent, token, secret) = create_agent(&state, &current, &body.name).await?;
    let mut view = AgentView::from(AgentSummary {
        status: AgentStatus::NeverSeen,
        monitors: 0,
        agent,
    });
    view.token = Some(TokenView::new(token, Some(secret)));
    Ok((StatusCode::CREATED, axum::Json(view)).into_response())
}

/// `GET /agents/{id}`.
pub(super) async fn get(
    State(state): State<ApiState>,
    current: CurrentUser,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    let summary = list_agents(&state, &current)
        .await?
        .into_iter()
        .find(|summary| summary.agent.id == LocationId(id))
        .ok_or_else(ApiError::not_found)?;
    Ok(axum::Json(AgentView::from(summary)).into_response())
}

/// `DELETE /agents/{id}`.
pub(super) async fn delete(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    delete_agent(&state, &current, LocationId(id)).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `GET /agents/{id}/tokens`: never the secrets.
pub(super) async fn tokens(
    State(state): State<ApiState>,
    current: CurrentUser,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    ensure_enabled(&state)?;
    let tokens = state
        .storage()
        .agent_tokens(current.account(), LocationId(id))
        .await?;
    Ok(List::all(
        tokens
            .into_iter()
            .map(|token| TokenView::new(token, None))
            .collect(),
    )
    .into_response())
}

/// `POST /agents/{id}/tokens`: a new token, with its secret.
pub(super) async fn create_token(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    let (token, secret) = create_agent_token(&state, &current, LocationId(id)).await?;
    Ok((
        StatusCode::CREATED,
        axum::Json(TokenView::new(token, Some(secret))),
    )
        .into_response())
}

/// `DELETE /agents/{id}/tokens/{token}`: revokes it.
pub(super) async fn revoke_token(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path((id, token)): Path<(u64, u64)>,
) -> Result<Response, ApiError> {
    revoke_agent_token(&state, &current, LocationId(id), AgentTokenId(token)).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

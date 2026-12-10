//! Push agents' authentication, for the agent endpoints only.
//!
//! An agent sends `Authorization: Bearer uwa_...` with a token made in the
//! dashboard. Only that header is read: session cookies and user API tokens
//! never authenticate an agent, and an agent token never authenticates a
//! user (see [`CurrentUser`](super::CurrentUser)). A token works only while
//! it is not revoked, and only for its own agent, whose account scopes
//! everything the request can reach.

use std::time::Duration;

use axum::extract::{FromRef, FromRequestParts};
use axum::http::request::Parts;
use uptimefish_core::agent::AGENT_TOKEN_PREFIX;
use uptimefish_storage::{Agent, AgentTokenId, TokenHash};

use super::current::{bearer_token, client_ip};
use crate::error::ApiError;
use crate::state::ApiState;

/// Last-seen times are written back at most this often per agent. Far
/// finer than the minutes after which an agent counts as offline.
const TOUCH_EVERY: Duration = Duration::from_secs(5);

/// The agent making a request.
///
/// Extracting it answers 404 while agents are disabled, 429 past the
/// per-address or per-agent rate limit, and 401 without a valid agent
/// token. Every authenticated call records the agent as seen, before the
/// per-agent rate limit is applied, so a throttled agent still counts as
/// online.
#[derive(Debug, Clone)]
pub struct CurrentAgent {
    pub agent: Agent,
    pub token: AgentTokenId,
}

impl<S> FromRequestParts<S> for CurrentAgent
where
    ApiState: FromRef<S>,
    S: Send + Sync,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let state = ApiState::from_ref(state);
        if !state.config().agents_enabled {
            return Err(ApiError::not_found());
        }
        let now = state.now();
        let limiters = state.limiters();
        let ip = client_ip(state.config(), &parts.headers, &parts.extensions);
        limiters
            .agent_ip
            .take(&ip, now)
            .map_err(ApiError::rate_limited)?;
        let token = bearer_token(&parts.headers)
            .filter(|token| token.starts_with(AGENT_TOKEN_PREFIX))
            .ok_or_else(ApiError::unauthorized)?;
        let (token, agent) = state
            .storage()
            .agent_by_token(&TokenHash::of(token))
            .await?
            .ok_or_else(ApiError::unauthorized)?;
        let stale = |at: Option<uptimefish_core::Timestamp>| {
            at.and_then(|at| now.duration_since(at))
                .is_none_or(|since| since >= TOUCH_EVERY)
        };
        if stale(agent.last_seen_at) || stale(token.last_used_at) {
            state.storage().touch_agent(agent.id, token.id, now).await?;
        }
        limiters
            .agent
            .take(&agent.id.get(), now)
            .map_err(ApiError::rate_limited)?;
        Ok(Self {
            agent,
            token: token.id,
        })
    }
}

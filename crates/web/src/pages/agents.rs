//! Settings → Agents: push agents, their status and their tokens.
//!
//! Everyone signed in sees the agents and whether they are reaching the
//! server; owners and admins add and delete them and create and revoke
//! their tokens. A token's secret is shown once, on the response that
//! created it. Every page here is 404 while agents are disabled.

use askama::Template;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use uptimefish_api::actions::{self, AgentSummary};
use uptimefish_core::LocationId;
use uptimefish_core::agent::AgentStatus;
use uptimefish_storage::AgentTokenId;

use super::monitors::path_id;
use super::{Confirm, html, html_with};
use crate::auth::{SignedIn, see_other};
use crate::error::{WebError, sentence};
use crate::format;
use crate::forms::FieldErrors;
use crate::layout::Layout;
use crate::state::WebState;

/// An agent's row.
pub(crate) struct AgentRow {
    pub id: u64,
    pub name: String,
    /// `up`, `down` or `pending`, for the status's colour.
    pub class: &'static str,
    pub status: &'static str,
    pub last_seen: String,
    pub monitors: u32,
}

impl AgentRow {
    fn new(summary: &AgentSummary, now: uptimefish_core::Timestamp) -> Self {
        let (class, status) = match summary.status {
            AgentStatus::Online => ("up", "Online"),
            AgentStatus::Offline => ("down", "Offline"),
            _ => ("pending", "Never connected"),
        };
        Self {
            id: summary.agent.id.get(),
            name: summary.agent.name.clone(),
            class,
            status,
            last_seen: summary
                .agent
                .last_seen_at
                .map_or_else(|| "never".to_owned(), |at| format::ago_words(now, at)),
            monitors: summary.monitors,
        }
    }
}

/// One of an agent's tokens.
pub(crate) struct TokenRow {
    pub id: u64,
    pub created: String,
    pub last_used: String,
    /// When it was revoked; `None` while it works.
    pub revoked: Option<String>,
}

/// A secret just created, shown this once.
pub(crate) struct NewSecret {
    pub agent: String,
    pub token: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct AgentForm {
    name: String,
}

#[derive(Template)]
#[template(path = "agents.html")]
struct AgentsPage {
    layout: Layout,
    agents: Vec<AgentRow>,
    form_name: String,
    errors: FieldErrors,
    created: Option<NewSecret>,
}

#[derive(Template)]
#[template(path = "agent.html")]
struct AgentPage {
    layout: Layout,
    agent: AgentRow,
    tokens: Vec<TokenRow>,
    /// Whether another token can be created: at most two work at once.
    can_add_token: bool,
    errors: FieldErrors,
    created: Option<NewSecret>,
}

async fn list_page(
    state: &WebState,
    user: &SignedIn,
    form_name: String,
    errors: FieldErrors,
    created: Option<NewSecret>,
) -> Result<AgentsPage, WebError> {
    let now = state.api().now();
    let agents = actions::list_agents(state.api(), user)
        .await?
        .iter()
        .map(|summary| AgentRow::new(summary, now))
        .collect();
    Ok(AgentsPage {
        layout: Layout::signed_in("Agents", "agents", user),
        agents,
        form_name,
        errors,
        created,
    })
}

async fn agent_page(
    state: &WebState,
    user: &SignedIn,
    id: LocationId,
    errors: FieldErrors,
    created: Option<NewSecret>,
) -> Result<AgentPage, WebError> {
    let api = state.api();
    let now = api.now();
    let summary = actions::list_agents(api, user)
        .await?
        .into_iter()
        .find(|summary| summary.agent.id == id)
        .ok_or_else(WebError::not_found)?;
    let tokens: Vec<TokenRow> = api
        .storage()
        .agent_tokens(user.account(), id)
        .await?
        .into_iter()
        .map(|token| TokenRow {
            id: token.id.get(),
            created: format::date(token.created_at),
            last_used: token
                .last_used_at
                .map_or_else(|| "never".to_owned(), |at| format::ago_words(now, at)),
            revoked: token.revoked_at.map(format::date),
        })
        .collect();
    let working = tokens
        .iter()
        .filter(|token| token.revoked.is_none())
        .count();
    Ok(AgentPage {
        layout: Layout::signed_in(summary.agent.name.clone(), "agents", user),
        agent: AgentRow::new(&summary, now),
        can_add_token: working < 2,
        tokens,
        errors,
        created,
    })
}

/// `GET /settings/agents`.
pub(crate) async fn list(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    html(&list_page(&state, &user, String::new(), FieldErrors::default(), None).await?)
}

/// `POST /settings/agents`: adds an agent and shows its first token once.
pub(crate) async fn create(
    State(state): State<WebState>,
    user: SignedIn,
    Form(form): Form<AgentForm>,
) -> Result<Response, WebError> {
    match actions::create_agent(state.api(), &user, &form.name).await {
        Ok((agent, _, secret)) => {
            let created = Some(NewSecret {
                agent: agent.name,
                token: secret,
            });
            html(
                &list_page(
                    &state,
                    &user,
                    String::new(),
                    FieldErrors::default(),
                    created,
                )
                .await?,
            )
        }
        Err(error) if error.status() == StatusCode::UNPROCESSABLE_ENTITY => {
            let mut errors = FieldErrors::default();
            errors.add("name", sentence(error.message()));
            let page = list_page(&state, &user, form.name, errors, None).await?;
            html_with(StatusCode::UNPROCESSABLE_ENTITY, &page)
        }
        Err(error) => Err(error.into()),
    }
}

/// `GET /settings/agents/{id}`: the agent and its tokens.
pub(crate) async fn show(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    let id = LocationId(path_id(&id)?);
    html(&agent_page(&state, &user, id, FieldErrors::default(), None).await?)
}

/// `POST /settings/agents/{id}/tokens`: a new token, shown once.
pub(crate) async fn create_token(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    let id = LocationId(path_id(&id)?);
    match actions::create_agent_token(state.api(), &user, id).await {
        Ok((_, secret)) => {
            let mut page = agent_page(&state, &user, id, FieldErrors::default(), None).await?;
            page.created = Some(NewSecret {
                agent: page.agent.name.clone(),
                token: secret,
            });
            html(&page)
        }
        Err(error) if error.status() == StatusCode::CONFLICT => {
            let errors = FieldErrors::form(sentence(error.message()));
            let page = agent_page(&state, &user, id, errors, None).await?;
            html_with(StatusCode::CONFLICT, &page)
        }
        Err(error) => Err(error.into()),
    }
}

/// `GET /settings/agents/{id}/tokens/{token}/revoke`.
pub(crate) async fn confirm_revoke(
    State(state): State<WebState>,
    user: SignedIn,
    Path((id, token)): Path<(String, String)>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let (id, token) = (path_id(&id)?, path_id(&token)?);
    let page = agent_page(&state, &user, LocationId(id), FieldErrors::default(), None).await?;
    if !page.tokens.iter().any(|row| row.id == token) {
        return Err(WebError::not_found());
    }
    html(&Confirm {
        layout: Layout::signed_in("Revoke this token?", "agents", &user),
        message: format!(
            "The agent “{}” stops reaching the server with this token at once.",
            page.agent.name
        ),
        action: format!("/settings/agents/{id}/tokens/{token}/revoke"),
        button: "Revoke token",
        cancel: format!("/settings/agents/{id}"),
    })
}

/// `POST /settings/agents/{id}/tokens/{token}/revoke`.
pub(crate) async fn revoke(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Path((id, token)): Path<(String, String)>,
) -> Result<Response, WebError> {
    let (id, token) = (path_id(&id)?, path_id(&token)?);
    actions::revoke_agent_token(state.api(), &user, LocationId(id), AgentTokenId(token)).await?;
    Ok(see_other(&headers, &format!("/settings/agents/{id}")))
}

/// `GET /settings/agents/{id}/delete`.
pub(crate) async fn confirm_delete(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let id = path_id(&id)?;
    let page = agent_page(&state, &user, LocationId(id), FieldErrors::default(), None).await?;
    let message = if page.agent.monitors > 0 {
        let count = match page.agent.monitors {
            1 => "1 monitor still runs".to_owned(),
            n => format!("{n} monitors still run"),
        };
        format!(
            "{count} from “{}”. Move them to this server or another agent, or delete them, first.",
            page.agent.name
        )
    } else {
        format!(
            "The agent “{}” and its tokens are deleted. It stops reaching the server at once.",
            page.agent.name
        )
    };
    html(&Confirm {
        layout: Layout::signed_in(format!("Delete {}?", page.agent.name), "agents", &user),
        message,
        action: format!("/settings/agents/{id}/delete"),
        button: "Delete agent",
        cancel: format!("/settings/agents/{id}"),
    })
}

/// `POST /settings/agents/{id}/delete`.
pub(crate) async fn delete(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    let id = LocationId(path_id(&id)?);
    match actions::delete_agent(state.api(), &user, id).await {
        Ok(()) => Ok(see_other(&headers, "/settings/agents")),
        Err(error) if error.status() == StatusCode::CONFLICT => {
            let errors = FieldErrors::form(sentence(error.message()));
            let page = agent_page(&state, &user, id, errors, None).await?;
            html_with(StatusCode::CONFLICT, &page)
        }
        Err(error) => Err(error.into()),
    }
}

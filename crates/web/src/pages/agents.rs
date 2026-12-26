//! Settings → Agents: push agents, their status and their tokens.
//!
//! Everyone signed in sees the agents and whether they are reaching the
//! server; owners and admins add and delete them and create and revoke
//! their tokens. A token's secret is shown once, on the response that
//! created it, with a command that installs the agent with it (see
//! [`agent_install`](super::agent_install)). Every page here is 404 while
//! agents are disabled.

use askama::Template;
use axum::Form;
use axum::body::{Body, Bytes};
use axum::extract::rejection::FormRejection;
use axum::extract::{FromRequest, Path, Request, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use uptimefish_api::actions::{self, AgentSummary};
use uptimefish_checker::Cidr;
use uptimefish_core::LocationId;
use uptimefish_core::agent::AgentStatus;
use uptimefish_storage::AgentTokenId;

use super::agent_install::{Install, parse_ranges};
use super::monitors::path_id;
use super::{Confirm, UNSEARCHED, html, html_with};
use crate::auth::{SignedIn, see_other};
use crate::error::{WebError, sentence};
use crate::format::{self, Relative};
use crate::forms::FieldErrors;
use crate::layout::Layout;
use crate::notice::Notice;
use crate::state::WebState;

/// An agent's row.
pub(crate) struct AgentRow {
    pub id: u64,
    pub name: String,
    /// `up`, `down` or `pending`, for the status's colour.
    pub class: &'static str,
    pub status: &'static str,
    pub last_seen: Option<Relative>,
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
            last_seen: summary.agent.last_seen_at.map(|at| Relative::past(now, at)),
            monitors: summary.monitors,
        }
    }
}

/// One of an agent's tokens.
pub(crate) struct TokenRow {
    pub id: u64,
    pub created: String,
    pub last_used: Option<Relative>,
    /// When it was revoked; `None` while it works.
    pub revoked: Option<String>,
}

/// A secret just created, shown this once, with the command that installs
/// the agent with it.
pub(crate) struct NewSecret {
    pub agent: String,
    pub token: String,
    pub install: Install,
}

impl NewSecret {
    fn new(state: &WebState, id: u64, agent: String, token: String, ranges: &[Cidr]) -> Self {
        let install = Install::new(state.api().config(), id, ranges);
        Self {
            agent,
            token,
            install,
        }
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct AgentForm {
    name: String,
    /// The private ranges for the install command. Not stored.
    ranges: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct TokenForm {
    /// The private ranges for the install command. Not stored.
    ranges: String,
}

/// A non-empty new-token body, read as [`Form`] reads one.
async fn token_form(headers: HeaderMap, body: Bytes) -> Result<TokenForm, FormRejection> {
    let mut request = Request::new(Body::from(body));
    *request.method_mut() = Method::POST;
    *request.headers_mut() = headers;
    let Form(form) = Form::<TokenForm>::from_request(request, &()).await?;
    Ok(form)
}

/// The form's ranges, or an error for its `ranges` field.
fn form_ranges(text: &str) -> Result<Vec<Cidr>, FieldErrors> {
    parse_ranges(text).map_err(|message| {
        let mut errors = FieldErrors::default();
        errors.add("ranges", message);
        errors
    })
}

#[derive(Template)]
#[template(path = "agents.html")]
struct AgentsPage {
    layout: Layout,
    agents: Vec<AgentRow>,
    form_name: String,
    form_ranges: String,
    errors: FieldErrors,
    created: Option<NewSecret>,
}

impl AgentsPage {
    fn searched(&self) -> bool {
        self.agents.len() > UNSEARCHED
    }
}

#[derive(Template)]
#[template(path = "agent.html")]
struct AgentPage {
    layout: Layout,
    agent: AgentRow,
    tokens: Vec<TokenRow>,
    /// Whether another token can be created: at most two work at once.
    can_add_token: bool,
    form_ranges: String,
    errors: FieldErrors,
    created: Option<NewSecret>,
}

async fn list_page(
    state: &WebState,
    user: &SignedIn,
    form: AgentForm,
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
        form_name: form.name,
        form_ranges: form.ranges,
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
            last_used: token.last_used_at.map(|at| Relative::past(now, at)),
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
        form_ranges: String::new(),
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
    html(
        &list_page(
            &state,
            &user,
            AgentForm::default(),
            FieldErrors::default(),
            None,
        )
        .await?,
    )
}

/// `POST /settings/agents`: adds an agent and shows its first token once,
/// with the command to install it.
pub(crate) async fn create(
    State(state): State<WebState>,
    user: SignedIn,
    Form(form): Form<AgentForm>,
) -> Result<Response, WebError> {
    // The ranges first, so a typo there adds no agent.
    let ranges = match form_ranges(&form.ranges) {
        Ok(ranges) => ranges,
        Err(errors) => {
            // 404 while agents are off, then 403 for a viewer, as when
            // the ranges are fine.
            let page = list_page(&state, &user, form, errors, None).await?;
            user.require_admin()?;
            return html_with(StatusCode::UNPROCESSABLE_ENTITY, &page);
        }
    };
    match actions::create_agent(state.api(), &user, &form.name).await {
        Ok((agent, _, secret)) => {
            let created = Some(NewSecret::new(
                &state,
                agent.id.get(),
                agent.name,
                secret,
                &ranges,
            ));
            html(
                &list_page(
                    &state,
                    &user,
                    AgentForm::default(),
                    FieldErrors::default(),
                    created,
                )
                .await?,
            )
        }
        Err(error) if error.status() == StatusCode::UNPROCESSABLE_ENTITY => {
            let mut errors = FieldErrors::default();
            errors.add("name", sentence(error.message()));
            let page = list_page(&state, &user, form, errors, None).await?;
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

/// `POST /settings/agents/{id}/tokens`: a new token, shown once, with the
/// command to install the agent with it.
pub(crate) async fn create_token(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Response, WebError> {
    let id = LocationId(path_id(&id)?);
    // A post with no body at all, such as from a page served before the
    // form had fields, still makes a token: the ranges only fill in the
    // command. Any other body must be a form that reads, or nothing is
    // made.
    let form = if body.is_empty() {
        TokenForm::default()
    } else {
        match token_form(headers, body).await {
            Ok(form) => form,
            Err(rejection) => return Ok(rejection.into_response()),
        }
    };
    let ranges = match form_ranges(&form.ranges) {
        Ok(ranges) => ranges,
        Err(errors) => {
            let mut page = agent_page(&state, &user, id, errors, None).await?;
            user.require_admin()?;
            page.form_ranges = form.ranges;
            return html_with(StatusCode::UNPROCESSABLE_ENTITY, &page);
        }
    };
    match actions::create_agent_token(state.api(), &user, id).await {
        Ok((_, secret)) => {
            let mut page = agent_page(&state, &user, id, FieldErrors::default(), None).await?;
            page.created = Some(NewSecret::new(
                &state,
                page.agent.id,
                page.agent.name.clone(),
                secret,
                &ranges,
            ));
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
    let back = see_other(&headers, &format!("/settings/agents/{id}"));
    Ok(Notice::good("Token revoked.").waiting(&state, back))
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
        Ok(()) => {
            let back = see_other(&headers, "/settings/agents");
            Ok(Notice::good("Agent deleted.").waiting(&state, back))
        }
        Err(error) if error.status() == StatusCode::CONFLICT => {
            let errors = FieldErrors::form(sentence(error.message()));
            let page = agent_page(&state, &user, id, errors, None).await?;
            html_with(StatusCode::CONFLICT, &page)
        }
        Err(error) => Err(error.into()),
    }
}

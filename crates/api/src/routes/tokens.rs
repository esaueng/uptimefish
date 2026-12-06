//! API tokens. Owners and admins manage them; a token acts as the user who
//! created it, with that user's role, and may be limited to reading.

use std::time::Duration;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use uptimeworker_core::Timestamp;
use uptimeworker_storage::{ApiToken, ApiTokenId, NewApiToken, Role, TokenHash, UserId};

use super::List;
use crate::auth::token::new_api_token;
use crate::auth::{Admin, CurrentUser, RequireRole};
use crate::error::ApiError;
use crate::extract::{Json, Path};
use crate::state::ApiState;

/// Longest token lifetime, in days.
const MAX_EXPIRY_DAYS: u32 = 3650;

#[derive(Debug, Serialize)]
struct TokenView {
    id: ApiTokenId,
    name: String,
    user: UserId,
    read_only: bool,
    created_at: Timestamp,
    last_used_at: Option<Timestamp>,
    expires_at: Option<Timestamp>,
    /// The secret, present only in the response that created the token.
    #[serde(skip_serializing_if = "Option::is_none")]
    token: Option<String>,
}

impl From<ApiToken> for TokenView {
    fn from(token: ApiToken) -> Self {
        Self {
            id: token.id,
            name: token.name,
            user: token.user,
            read_only: token.read_only,
            created_at: token.created_at,
            last_used_at: token.last_used_at,
            expires_at: token.expires_at,
            token: None,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NewToken {
    name: String,
    #[serde(default)]
    read_only: bool,
    /// Days until the token stops working; `None` for never.
    expires_in_days: Option<u32>,
}

/// `GET /tokens`: the account's tokens, never their secrets.
pub(super) async fn list(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
) -> Result<Response, ApiError> {
    let tokens = state.storage().api_tokens(current.account()).await?;
    Ok(List::all(tokens.into_iter().map(TokenView::from).collect()).into_response())
}

/// `POST /tokens`: creates a token for the caller and returns its secret,
/// the only time it is shown.
pub(super) async fn create(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Json(body): Json<NewToken>,
) -> Result<Response, ApiError> {
    let (created, secret) = create_api_token(
        &state,
        &current,
        &body.name,
        body.read_only,
        body.expires_in_days,
    )
    .await?;
    let mut view = TokenView::from(created);
    view.token = Some(secret);
    Ok((StatusCode::CREATED, axum::Json(view)).into_response())
}

/// Creates an API token acting as the caller, an owner or admin, and
/// returns it with its secret, the only time the secret is available.
/// `expires_in_days` is 1 to 3650, or `None` for a token that never expires.
pub async fn create_api_token(
    state: &ApiState,
    current: &CurrentUser,
    name: &str,
    read_only: bool,
    expires_in_days: Option<u32>,
) -> Result<(ApiToken, String), ApiError> {
    current.require(Role::Admin)?;
    let now = state.now();
    let expires_at = match expires_in_days {
        None => None,
        Some(days @ 1..=MAX_EXPIRY_DAYS) => {
            Some(now.saturating_add(Duration::from_secs(u64::from(days) * 86_400)))
        }
        Some(_) => {
            return Err(ApiError::invalid(
                "expires_in_days must be between 1 and 3650",
            ));
        }
    };
    let secret = new_api_token()?;
    let token = NewApiToken {
        user: current.user.id,
        name: name.trim().to_owned(),
        token_hash: TokenHash::of(&secret),
        read_only,
        expires_at,
    };
    let created = state
        .storage()
        .create_api_token(current.account(), &token, now)
        .await?;
    Ok((created, secret))
}

/// `DELETE /tokens/{id}`.
pub(super) async fn delete(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    state
        .storage()
        .delete_api_token(current.account(), ApiTokenId(id))
        .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

//! The signed-in user, and managing the account's users.
//!
//! Owners and admins manage users. Only an owner may create an owner, change
//! an owner or make someone an owner, and nobody may remove themselves or
//! demote the account's last owner, so an account always has one.

use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use uptimeworker_core::Timestamp;
use uptimeworker_storage::{AccountId, NewUser, Role, User, UserId, UserUpdate};

use super::List;
use crate::auth::{
    Admin, AuthMethod, CurrentUser, RequireRole, hash_password, role_rank, start_session,
    validate_password, verify_password,
};
use crate::error::ApiError;
use crate::extract::{Json, Path};
use crate::state::ApiState;

/// A user as the API shows it. Never includes the password hash.
#[derive(Debug, Serialize)]
pub(crate) struct UserView {
    id: UserId,
    email: String,
    role: &'static str,
    created_at: Timestamp,
    updated_at: Timestamp,
}

impl From<&User> for UserView {
    fn from(user: &User) -> Self {
        Self {
            id: user.id,
            email: user.email.clone(),
            role: user.role.as_str(),
            created_at: user.created_at,
            updated_at: user.updated_at,
        }
    }
}

/// A role in a request body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum RoleName {
    Owner,
    Admin,
    Viewer,
}

impl From<RoleName> for Role {
    fn from(role: RoleName) -> Self {
        match role {
            RoleName::Owner => Role::Owner,
            RoleName::Admin => Role::Admin,
            RoleName::Viewer => Role::Viewer,
        }
    }
}

/// `GET /me`.
pub(super) async fn me(
    State(state): State<ApiState>,
    current: CurrentUser,
) -> Result<Response, ApiError> {
    let account = state.storage().account(current.account()).await?;
    let auth = match current.method {
        AuthMethod::Session(_) => serde_json::json!({ "kind": "session" }),
        AuthMethod::Token { read_only, .. } => {
            serde_json::json!({ "kind": "token", "read_only": read_only })
        }
    };
    Ok(axum::Json(serde_json::json!({
        "user": UserView::from(&current.user),
        "account": { "id": account.id, "name": account.name },
        "auth": auth,
    }))
    .into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PasswordChange {
    current_password: String,
    new_password: String,
}

/// `POST /me/password`: any role may change their own password. It ends
/// every session of the user; a cookie-authenticated caller gets a new one.
pub(super) async fn change_password(
    State(state): State<ApiState>,
    current: CurrentUser,
    Json(body): Json<PasswordChange>,
) -> Result<Response, ApiError> {
    validate_password(&body.new_password)?;
    let key = current.user.email.to_lowercase();
    let limiter = &state.limiters().login_account;
    limiter
        .take(&key, state.now())
        .map_err(ApiError::rate_limited)?;
    let hash = Some(current.user.password_hash.clone());
    if !verify_password(body.current_password, hash).await? {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "invalid_credentials",
            "the current password is incorrect",
        ));
    }
    limiter.refund(&key);
    let update = UserUpdate {
        password_hash: Some(hash_password(body.new_password).await?),
        ..UserUpdate::default()
    };
    let now = state.now();
    let user = state
        .storage()
        .update_user(current.account(), current.user.id, &update, now)
        .await?;
    state
        .storage()
        .delete_user_sessions(current.account(), user.id)
        .await?;
    if current.is_session() {
        // The old session is already gone, so nothing is rotated out here.
        let cookie = start_session(&state, &user, &axum::http::HeaderMap::new()).await?;
        return Ok((StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response());
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `GET /users`.
pub(super) async fn list(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
) -> Result<Response, ApiError> {
    let users = state.storage().users(current.account()).await?;
    Ok(List::all(users.iter().map(UserView::from).collect()).into_response())
}

/// `GET /users/{id}`.
pub(super) async fn get(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    let user = state.storage().user(current.account(), UserId(id)).await?;
    Ok(axum::Json(UserView::from(&user)).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NewUserRequest {
    email: String,
    password: String,
    role: RoleName,
}

/// `POST /users`.
pub(super) async fn create(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Json(body): Json<NewUserRequest>,
) -> Result<Response, ApiError> {
    let role = Role::from(body.role);
    if role == Role::Owner {
        current.require(Role::Owner)?;
    }
    validate_password(&body.password)?;
    let user = NewUser {
        email: body.email.trim().to_owned(),
        password_hash: hash_password(body.password).await?,
        role,
    };
    let user = state
        .storage()
        .create_user(current.account(), &user, state.now())
        .await?;
    Ok((StatusCode::CREATED, axum::Json(UserView::from(&user))).into_response())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UserChange {
    email: Option<String>,
    role: Option<RoleName>,
    password: Option<String>,
}

/// `PATCH /users/{id}`. Setting another user's password logs them out.
/// Users change their own password with `POST /me/password`, which needs
/// the current one.
pub(super) async fn update(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
    Json(body): Json<UserChange>,
) -> Result<Response, ApiError> {
    let account = current.account();
    if body.password.is_some() && UserId(id) == current.user.id {
        return Err(ApiError::invalid(
            "change your own password with POST /api/v1/me/password",
        ));
    }
    let password_hash = match body.password {
        Some(password) => {
            validate_password(&password)?;
            Some(hash_password(password).await?)
        }
        None => None,
    };
    let _guard = state.lock_user_changes().await;
    let target = state.storage().user(account, UserId(id)).await?;
    let role = body.role.map(Role::from);
    if target.role == Role::Owner || role == Some(Role::Owner) {
        current.require(Role::Owner)?;
    }
    if target.role == Role::Owner
        && role.is_some_and(|role| role != Role::Owner)
        && owners(&state, account).await? <= 1
    {
        return Err(last_owner());
    }
    let reset_password = password_hash.is_some();
    let update = UserUpdate {
        email: body.email.map(|email| email.trim().to_owned()),
        password_hash,
        role,
    };
    let user = state
        .storage()
        .update_user(account, target.id, &update, state.now())
        .await?;
    if target.role == Role::Owner && user.role != Role::Owner {
        keep_an_owner(&state, account, target.id).await?;
    }
    if reset_password {
        state
            .storage()
            .delete_user_sessions(account, user.id)
            .await?;
    }
    Ok(axum::Json(UserView::from(&user)).into_response())
}

/// `DELETE /users/{id}`. Also deletes the user's sessions and API tokens.
pub(super) async fn delete(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    let _guard = state.lock_user_changes().await;
    let target = state.storage().user(current.account(), UserId(id)).await?;
    if target.id == current.user.id {
        return Err(ApiError::invalid("you cannot delete yourself"));
    }
    if role_rank(target.role) > role_rank(current.role()) {
        current.require(target.role)?;
    }
    if target.role == Role::Owner {
        if owners(&state, current.account()).await? <= 1 {
            return Err(last_owner());
        }
        // Step the owner down first, so the delete below only ever removes
        // a non-owner and the check after the demotion covers both.
        let demote = UserUpdate {
            role: Some(Role::Admin),
            ..UserUpdate::default()
        };
        state
            .storage()
            .update_user(current.account(), target.id, &demote, state.now())
            .await?;
        keep_an_owner(&state, current.account(), target.id).await?;
    }
    state
        .storage()
        .delete_user(current.account(), target.id)
        .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

async fn owners(state: &ApiState, account: AccountId) -> Result<usize, ApiError> {
    let users = state.storage().users(account).await?;
    Ok(users.iter().filter(|u| u.role == Role::Owner).count())
}

/// Runs after `demoted` stopped being an owner. The check before the
/// change is serialized only within this process; another API process can
/// demote a different owner at the same time, and both checks then see two
/// owners. Re-counting after the change catches that: whichever demotion
/// sees no owner left restores its own and fails, so every interleaving
/// ends with at least one owner.
async fn keep_an_owner(
    state: &ApiState,
    account: AccountId,
    demoted: UserId,
) -> Result<(), ApiError> {
    if owners(state, account).await? > 0 {
        return Ok(());
    }
    let restore = UserUpdate {
        role: Some(Role::Owner),
        ..UserUpdate::default()
    };
    state
        .storage()
        .update_user(account, demoted, &restore, state.now())
        .await?;
    Err(last_owner())
}

fn last_owner() -> ApiError {
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "last_owner",
        "the account must keep at least one owner",
    )
}

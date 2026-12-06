//! The signed-in user, and managing the account's users.
//!
//! Owners and admins manage users. Only an owner may create an owner, change
//! an owner or make someone an owner, and nobody may remove themselves or
//! demote the account's last owner, so an account always has one.

use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use uptimeworker_core::Timestamp;
use uptimeworker_storage::{NewUser, Role, User, UserId, UserUpdate};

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
    match change_own_password(&state, &current, body.current_password, body.new_password).await? {
        Some(cookie) => {
            Ok((StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response())
        }
        None => Ok(StatusCode::NO_CONTENT.into_response()),
    }
}

/// Changes the caller's own password, which any role may do, after
/// checking the current one. Ends every session of the user; for a
/// cookie-authenticated caller, returns the `Set-Cookie` value of the new
/// session that replaces theirs.
pub async fn change_own_password(
    state: &ApiState,
    current: &CurrentUser,
    current_password: String,
    new_password: String,
) -> Result<Option<HeaderValue>, ApiError> {
    validate_password(&new_password)?;
    let key = current.user.email.to_lowercase();
    let limiter = &state.limiters().login_account;
    limiter
        .take(&key, state.now())
        .map_err(ApiError::rate_limited)?;
    let hash = Some(current.user.password_hash.clone());
    if !verify_password(current_password, hash).await? {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "invalid_credentials",
            "the current password is incorrect",
        ));
    }
    limiter.refund(&key);
    let update = UserUpdate {
        password_hash: Some(hash_password(new_password).await?),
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
        let cookie = start_session(state, &user, &axum::http::HeaderMap::new()).await?;
        return Ok(Some(cookie));
    }
    Ok(None)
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
    let user = create_user(
        &state,
        &current,
        &body.email,
        body.password,
        body.role.into(),
    )
    .await?;
    Ok((StatusCode::CREATED, axum::Json(UserView::from(&user))).into_response())
}

/// Adds a user to the caller's account. Owners and admins may add users;
/// only owners may add owners.
pub async fn create_user(
    state: &ApiState,
    current: &CurrentUser,
    email: &str,
    password: String,
    role: Role,
) -> Result<User, ApiError> {
    current.require(Role::Admin)?;
    if role == Role::Owner {
        current.require(Role::Owner)?;
    }
    validate_password(&password)?;
    let user = NewUser {
        email: email.trim().to_owned(),
        password_hash: hash_password(password).await?,
        role,
    };
    Ok(state
        .storage()
        .create_user(current.account(), &user, state.now())
        .await?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct UserChangeRequest {
    email: Option<String>,
    role: Option<RoleName>,
    password: Option<String>,
}

/// Changes to another user; `None` keeps a field.
#[derive(Debug, Default)]
pub struct UserChange {
    pub email: Option<String>,
    pub role: Option<Role>,
    /// A new password, which logs the user out everywhere.
    pub password: Option<String>,
}

/// `PATCH /users/{id}`. Setting another user's password logs them out.
/// Users change their own password with `POST /me/password`, which needs
/// the current one.
pub(super) async fn update(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
    Json(body): Json<UserChangeRequest>,
) -> Result<Response, ApiError> {
    let change = UserChange {
        email: body.email,
        role: body.role.map(Role::from),
        password: body.password,
    };
    let user = update_user(&state, &current, UserId(id), change).await?;
    Ok(axum::Json(UserView::from(&user)).into_response())
}

/// Changes a user of the caller's account. Owners and admins may change
/// users; only owners may change an owner or make someone one, and the
/// account always keeps an owner. Nobody sets their own password here.
pub async fn update_user(
    state: &ApiState,
    current: &CurrentUser,
    id: UserId,
    change: UserChange,
) -> Result<User, ApiError> {
    current.require(Role::Admin)?;
    let account = current.account();
    if change.password.is_some() && id == current.user.id {
        return Err(ApiError::invalid(
            "change your own password with POST /api/v1/me/password",
        ));
    }
    let password_hash = match change.password {
        Some(password) => {
            validate_password(&password)?;
            Some(hash_password(password).await?)
        }
        None => None,
    };
    let _guard = state.lock_user_changes().await;
    let target = state.storage().user(account, id).await?;
    let role = change.role;
    if target.role == Role::Owner || role == Some(Role::Owner) {
        current.require(Role::Owner)?;
    }
    let reset_password = password_hash.is_some();
    let update = UserUpdate {
        email: change.email.map(|email| email.trim().to_owned()),
        password_hash,
        role,
    };
    // Storage refuses, changing nothing, if this would leave no owner.
    let user = state
        .storage()
        .update_user_keeping_owner(account, target.id, &update, state.now())
        .await?;
    if reset_password {
        state
            .storage()
            .delete_user_sessions(account, user.id)
            .await?;
    }
    Ok(user)
}

/// `DELETE /users/{id}`. Also deletes the user's sessions and API tokens.
pub(super) async fn delete(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    delete_user(&state, &current, UserId(id)).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// Deletes another user of the caller's account, with their sessions and
/// API tokens, keeping at least one owner. Only owners may delete owners.
pub async fn delete_user(
    state: &ApiState,
    current: &CurrentUser,
    id: UserId,
) -> Result<(), ApiError> {
    current.require(Role::Admin)?;
    let _guard = state.lock_user_changes().await;
    let target = state.storage().user(current.account(), id).await?;
    if target.id == current.user.id {
        return Err(ApiError::invalid("you cannot delete yourself"));
    }
    if role_rank(target.role) > role_rank(current.role()) {
        current.require(target.role)?;
    }
    state
        .storage()
        .delete_user_keeping_owner(current.account(), target.id)
        .await?;
    Ok(())
}

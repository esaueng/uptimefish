//! First-run setup, open signup, login and logout.

use std::net::IpAddr;

use axum::extract::State;
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use uptimeworker_storage::{NewUser, Role, User};

use super::users::UserView;
use crate::auth::{
    client_ip, end_session, hash_password, start_session, validate_password, verify_login,
};
use crate::error::ApiError;
use crate::extract::Json;
use crate::state::ApiState;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Credentials {
    email: String,
    password: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SignupRequest {
    email: String,
    password: String,
    account_name: String,
}

/// `GET /setup`: whether first-run setup is still due.
pub(super) async fn setup_status(State(state): State<ApiState>) -> Result<Response, ApiError> {
    let required = state.storage().count_users().await? == 0;
    Ok(axum::Json(serde_json::json!({ "required": required })).into_response())
}

/// `POST /setup`: creates the owner of the default account, only while no
/// user exists, and logs them in.
pub(super) async fn setup(
    State(state): State<ApiState>,
    parts: Parts,
    Json(body): Json<Credentials>,
) -> Result<Response, ApiError> {
    let ip = client_ip(state.config(), &parts.headers, &parts.extensions);
    let user = setup_owner(&state, ip, &body.email, body.password).await?;
    logged_in(&state, &user, &parts.headers, StatusCode::CREATED).await
}

/// First-run setup: creates the owner of the default account, only while
/// no user exists (409 `setup_done` otherwise). Counts against the login
/// rate limit for `ip`. The caller logs the user in.
pub async fn setup_owner(
    state: &ApiState,
    ip: IpAddr,
    email: &str,
    password: String,
) -> Result<User, ApiError> {
    limit_ip(state, ip)?;
    validate_password(&password)?;
    // Cheap early answer; the insert below is what is race-safe.
    if state.storage().count_users().await? > 0 {
        return Err(setup_done());
    }
    let password_hash = hash_password(password).await?;
    let now = state.now();
    let account = state.storage().ensure_default_account(now).await?;
    let user = NewUser {
        email: email.trim().to_owned(),
        password_hash,
        role: Role::Owner,
    };
    state
        .storage()
        .create_first_user(account.id, &user, now)
        .await?
        .ok_or_else(setup_done)
}

fn setup_done() -> ApiError {
    ApiError::conflict("setup_done", "setup has already been completed")
}

/// `POST /signup`: creates a new account and its owner, when the
/// deployment allows open signup. Otherwise the route does not exist.
pub(super) async fn signup(
    State(state): State<ApiState>,
    parts: Parts,
    Json(body): Json<SignupRequest>,
) -> Result<Response, ApiError> {
    if !state.config().allow_signup {
        return Err(ApiError::not_found());
    }
    limit_by_ip(&state, &parts)?;
    validate_password(&body.password)?;
    let email = body.email.trim().to_owned();
    if state.storage().user_by_email(&email).await?.is_some() {
        return Err(ApiError::conflict(
            "email_taken",
            "a user with this email address already exists",
        ));
    }
    let password_hash = hash_password(body.password).await?;
    let now = state.now();
    let account = state
        .storage()
        .create_account(body.account_name.trim(), now)
        .await?;
    let user = NewUser {
        email,
        password_hash,
        role: Role::Owner,
    };
    // A racing signup with the same email fails here and leaves an empty
    // account behind, which nobody can log in to.
    let user = state.storage().create_user(account.id, &user, now).await?;
    logged_in(&state, &user, &parts.headers, StatusCode::CREATED).await
}

/// `POST /auth/login`: checks the password and starts a new session.
pub(super) async fn login(
    State(state): State<ApiState>,
    parts: Parts,
    Json(body): Json<Credentials>,
) -> Result<Response, ApiError> {
    let ip = client_ip(state.config(), &parts.headers, &parts.extensions);
    let user = verify_login(&state, ip, &body.email, &body.password).await?;
    logged_in(&state, &user, &parts.headers, StatusCode::OK).await
}

/// `POST /auth/logout`: ends the session, if any, and clears the cookie.
pub(super) async fn logout(
    State(state): State<ApiState>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let cookie = end_session(&state, &headers).await?;
    Ok((StatusCode::NO_CONTENT, [(header::SET_COOKIE, cookie)]).into_response())
}

async fn logged_in(
    state: &ApiState,
    user: &User,
    request_headers: &HeaderMap,
    status: StatusCode,
) -> Result<Response, ApiError> {
    let cookie = start_session(state, user, request_headers).await?;
    Ok((
        status,
        [(header::SET_COOKIE, cookie)],
        axum::Json(UserView::from(user)),
    )
        .into_response())
}

/// Setup and signup share the login limit per IP address, which bounds how
/// fast anyone can make the server hash passwords.
fn limit_by_ip(state: &ApiState, parts: &Parts) -> Result<(), ApiError> {
    limit_ip(
        state,
        client_ip(state.config(), &parts.headers, &parts.extensions),
    )
}

fn limit_ip(state: &ApiState, ip: IpAddr) -> Result<(), ApiError> {
    state
        .limiters()
        .login_ip
        .take(&ip, state.now())
        .map_err(ApiError::rate_limited)
}

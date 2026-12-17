//! The account's theme pack: its own colours, fonts and corner radius over
//! the Fish look, for people and agents to change without touching code.
//!
//! The pack is stored as the account setting [`THEME_SETTING`] and checked
//! by [`ThemePack::validate`] before it is: an invalid pack is refused with
//! every problem listed, so a tool can fix them all in one go.
//! `POST /theme/validate` checks a pack without storing it,
//! `GET /theme/schema` serves the format as a JSON Schema, `GET /theme/fish`
//! the Fish look's colours as a pack to start from, and `GET /theme/guide`
//! a guide for people and agents ([`THEME_GUIDE`]).

use axum::extract::State;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use serde_json::Value;
use uptimefish_core::theme::{Problem, THEME_JSON_SCHEMA, ThemePack};
use uptimefish_storage::{AccountId, Role};

use crate::auth::{Admin, CurrentUser, RequireRole};
use crate::error::ApiError;
use crate::extract::Json;
use crate::state::ApiState;

/// How to write a theme pack, for people and agents, in Markdown.
pub const THEME_GUIDE: &str = include_str!("../../THEMING.md");

/// The account setting that holds the theme pack.
pub const THEME_SETTING: &str = "appearance.theme";

#[derive(Debug, Serialize)]
struct ThemeView {
    /// The stored pack, or `null` for the plain Fish look.
    theme: Option<ThemePack>,
}

#[derive(Debug, Serialize)]
struct Validation {
    valid: bool,
    problems: Vec<Problem>,
    /// The stylesheet the pack compiles to, when it is valid.
    #[serde(skip_serializing_if = "Option::is_none")]
    css: Option<String>,
}

/// The account's theme pack, or `None` when it has none. A stored value
/// this build cannot read, such as one written by a newer version, counts
/// as none and is logged, so pages still render in the Fish look.
pub async fn account_theme(
    state: &ApiState,
    account: AccountId,
) -> Result<Option<ThemePack>, ApiError> {
    let Some(value) = state.storage().setting(account, THEME_SETTING).await? else {
        return Ok(None);
    };
    match ThemePack::from_json(value) {
        Ok(pack) => Ok(Some(pack)),
        Err(problem) => {
            tracing::warn!(account = account.get(), %problem, "ignoring an unreadable theme pack");
            Ok(None)
        }
    }
}

/// The account's theme pack, read together with whether a published status
/// page shows it, so the answer is about this pack: see
/// [`Storage::setting_and_theme_shown`](uptimefish_storage::Storage::setting_and_theme_shown).
/// An unreadable pack counts as none, as in [`account_theme`].
pub async fn account_theme_and_shown(
    state: &ApiState,
    account: AccountId,
) -> Result<(Option<ThemePack>, bool), ApiError> {
    let (value, shown) = state
        .storage()
        .setting_and_theme_shown(account, THEME_SETTING)
        .await?;
    let Some(value) = value else {
        return Ok((None, shown));
    };
    match ThemePack::from_json(value) {
        Ok(pack) => Ok((Some(pack), shown)),
        Err(problem) => {
            tracing::warn!(account = account.get(), %problem, "ignoring an unreadable theme pack");
            Ok((None, shown))
        }
    }
}

/// Checks `value` and stores it as the account's theme pack. Owners and
/// admins only. Refused with 422 `invalid_theme`, listing every problem,
/// when the pack is not valid.
pub async fn set_account_theme(
    state: &ApiState,
    current: &CurrentUser,
    value: Value,
) -> Result<ThemePack, ApiError> {
    current.require(Role::Admin)?;
    let pack = ThemePack::parse(value).map_err(|problems| invalid(&problems))?;
    let stored = serde_json::to_value(&pack).map_err(|e| ApiError::log("theme pack", e))?;
    state
        .storage()
        .set_setting(current.account(), THEME_SETTING, &stored)
        .await?;
    Ok(pack)
}

/// Removes the account's theme pack, back to the plain Fish look. Owners
/// and admins only. Returns whether there was one.
pub async fn clear_account_theme(
    state: &ApiState,
    current: &CurrentUser,
) -> Result<bool, ApiError> {
    current.require(Role::Admin)?;
    Ok(state
        .storage()
        .delete_setting(current.account(), THEME_SETTING)
        .await?)
}

/// The 422 for an invalid pack, with each problem in the message.
fn invalid(problems: &[Problem]) -> ApiError {
    let listed: Vec<String> = problems.iter().map(ToString::to_string).collect();
    ApiError::new(
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_theme",
        format!("the theme pack is not valid: {}", listed.join("; ")),
    )
}

/// `GET /theme`: the account's theme pack, or `null`.
pub(super) async fn get(
    State(state): State<ApiState>,
    current: CurrentUser,
) -> Result<Response, ApiError> {
    let theme = account_theme(&state, current.account()).await?;
    Ok(axum::Json(ThemeView { theme }).into_response())
}

/// `PUT /theme`: replaces the account's theme pack.
pub(super) async fn put(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Json(value): Json<Value>,
) -> Result<Response, ApiError> {
    let theme = set_account_theme(&state, &current, value).await?;
    Ok(axum::Json(ThemeView { theme: Some(theme) }).into_response())
}

/// `DELETE /theme`: back to the plain Fish look.
pub(super) async fn delete(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
) -> Result<Response, ApiError> {
    clear_account_theme(&state, &current).await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

/// `POST /theme/validate`: checks a pack without storing it, and returns
/// every problem, or the stylesheet it compiles to. Any role may call it.
pub(super) async fn validate(
    _current: CurrentUser,
    Json(value): Json<Value>,
) -> Result<Response, ApiError> {
    let view = match ThemePack::parse(value) {
        Ok(pack) => Validation {
            valid: true,
            problems: Vec::new(),
            css: Some(pack.css()),
        },
        Err(problems) => Validation {
            valid: false,
            problems,
            css: None,
        },
    };
    Ok(axum::Json(view).into_response())
}

/// `GET /theme/schema`: the theme pack format as a JSON Schema.
pub(super) async fn schema(_current: CurrentUser) -> Response {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/schema+json"),
        )],
        THEME_JSON_SCHEMA,
    )
        .into_response()
}

/// `GET /theme/fish`: the Fish look's colours as a valid pack, to start a
/// theme from.
pub(super) async fn fish(_current: CurrentUser) -> Response {
    axum::Json(ThemeView {
        theme: Some(ThemePack::fish()),
    })
    .into_response()
}

/// `GET /theme/guide`: how to write a theme pack, in Markdown.
pub(super) async fn guide(_current: CurrentUser) -> Response {
    (
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/markdown; charset=utf-8"),
        )],
        THEME_GUIDE,
    )
        .into_response()
}

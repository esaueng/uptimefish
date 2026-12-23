//! API tokens: list, create (the secret is shown once) and delete.

use std::collections::HashMap;

use askama::Template;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use uptimefish_api::actions;
use uptimefish_storage::ApiTokenId;

use super::monitors::path_id;
use super::{Confirm, html, html_with};
use crate::auth::{SignedIn, see_other};
use crate::done::said;
use crate::error::{WebError, sentence};
use crate::format::{self, Stamp};
use crate::forms::{FieldErrors, checked};
use crate::layout::Layout;
use crate::state::WebState;

pub(crate) struct TokenRow {
    pub id: u64,
    pub name: String,
    pub user: String,
    pub read_only: bool,
    pub created: String,
    pub last_used: Option<Stamp>,
    pub expires: String,
    /// Whether it has stopped working by itself.
    pub expired: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct TokenForm {
    name: String,
    read_only: Option<String>,
    expires_in_days: String,
}

#[derive(Template)]
#[template(path = "tokens.html")]
struct TokensPage {
    layout: Layout,
    tokens: Vec<TokenRow>,
    form_name: String,
    form_days: String,
    form_read_only: bool,
    errors: FieldErrors,
    /// A token just created: its name and secret, shown this once.
    created: Option<(String, String)>,
    /// A first request to try a token with, against this server.
    example: String,
}

async fn page(
    state: &WebState,
    user: &SignedIn,
    form: TokenForm,
    errors: FieldErrors,
    created: Option<(String, String)>,
) -> Result<TokensPage, WebError> {
    let storage = state.api().storage();
    let account = user.account();
    let now = state.api().now();
    let emails: HashMap<_, _> = storage
        .users(account)
        .await?
        .into_iter()
        .map(|user| (user.id, user.email))
        .collect();
    let tokens = storage
        .api_tokens(account)
        .await?
        .into_iter()
        .map(|token| TokenRow {
            id: token.id.get(),
            user: emails.get(&token.user).cloned().unwrap_or_default(),
            name: token.name,
            read_only: token.read_only,
            created: format::date(token.created_at),
            last_used: token.last_used_at.map(Stamp),
            expires: token
                .expires_at
                .map_or_else(|| "Never".to_owned(), format::date),
            expired: token.expires_at.is_some_and(|at| at <= now),
        })
        .collect();
    Ok(TokensPage {
        layout: Layout::signed_in("API tokens", "tokens", user),
        tokens,
        form_read_only: checked(form.read_only.as_ref()),
        form_name: form.name,
        form_days: form.expires_in_days,
        errors,
        created,
        example: format!(
            "curl -H \"Authorization: Bearer YOUR_TOKEN\" \\\n  {}/api/v1/monitors",
            state.api().config().base_url.as_str().trim_end_matches('/')
        ),
    })
}

/// `GET /tokens`.
pub(crate) async fn list(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    user.require_admin()?;
    html(
        &page(
            &state,
            &user,
            TokenForm::default(),
            FieldErrors::default(),
            None,
        )
        .await?,
    )
}

/// `POST /tokens`: creates a token for the signed-in user and shows it
/// once, on this response only.
pub(crate) async fn create(
    State(state): State<WebState>,
    user: SignedIn,
    Form(form): Form<TokenForm>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let days = form.expires_in_days.trim();
    let days = if days.is_empty() {
        Some(None)
    } else {
        days.parse::<u32>()
            .ok()
            .filter(|days| (1..=3650).contains(days))
            .map(Some)
    };
    let Some(days) = days else {
        let mut errors = FieldErrors::default();
        errors.add(
            "expires_in_days",
            "Enter a number of days up to 3650, or leave it blank.",
        );
        let page = page(&state, &user, form, errors, None).await?;
        return html_with(StatusCode::UNPROCESSABLE_ENTITY, &page);
    };
    let read_only = checked(form.read_only.as_ref());
    match actions::create_api_token(state.api(), &user, &form.name, read_only, days).await {
        Ok((token, secret)) => {
            let created = Some((token.name, secret));
            html(
                &page(
                    &state,
                    &user,
                    TokenForm::default(),
                    FieldErrors::default(),
                    created,
                )
                .await?,
            )
        }
        Err(error) if error.status() == StatusCode::UNPROCESSABLE_ENTITY => {
            let errors = FieldErrors::beside(sentence(error.message()), &["name"]);
            let page = page(&state, &user, form, errors, None).await?;
            html_with(StatusCode::UNPROCESSABLE_ENTITY, &page)
        }
        Err(error) => Err(error.into()),
    }
}

/// `GET /tokens/{id}/delete`.
pub(crate) async fn confirm_delete(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let id = path_id(&id)?;
    let token = state
        .api()
        .storage()
        .api_tokens(user.account())
        .await?
        .into_iter()
        .find(|token| token.id == ApiTokenId(id))
        .ok_or_else(WebError::not_found)?;
    html(&Confirm {
        layout: Layout::signed_in(format!("Delete {}?", token.name), "tokens", &user),
        message: format!(
            "Anything using the token “{}” stops working at once.",
            token.name
        ),
        action: format!("/tokens/{id}/delete"),
        button: "Delete token",
        cancel: "/tokens".to_owned(),
    })
}

/// `POST /tokens/{id}/delete`.
pub(crate) async fn delete(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let id = path_id(&id)?;
    state
        .api()
        .storage()
        .delete_api_token(user.account(), ApiTokenId(id))
        .await?;
    Ok(said(see_other(&headers, "/tokens"), "token-deleted"))
}

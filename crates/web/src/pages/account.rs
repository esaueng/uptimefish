//! The signed-in user's own account: their details and a password change,
//! which every role may make, and the account's theme pack, which owners
//! and admins can reset to the Fish look.

use askama::Template;
use axum::Form;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use serde::Deserialize;
use uptimefish_api::actions;

use super::{html, html_with};
use crate::auth::{SignedIn, see_other};
use crate::error::{WebError, sentence};
use crate::forms::FieldErrors;
use crate::layout::Layout;
use crate::state::WebState;

#[derive(Template)]
#[template(path = "account.html")]
struct AccountPage {
    layout: Layout,
    email: String,
    role: &'static str,
    account: String,
    /// The name of the account's theme pack, if it has one.
    theme: Option<String>,
    errors: FieldErrors,
    changed: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct PasswordForm {
    current_password: String,
    new_password: String,
    confirm_password: String,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ChangedQuery {
    changed: Option<String>,
}

async fn page(
    state: &WebState,
    user: &SignedIn,
    errors: FieldErrors,
    changed: bool,
) -> Result<AccountPage, WebError> {
    let account = state.api().storage().account(user.account()).await?;
    let theme = actions::account_theme(state.api(), user.account())
        .await?
        .map(|pack| pack.name);
    Ok(AccountPage {
        layout: Layout::signed_in("Your account", "account", user),
        email: user.user.email.clone(),
        role: user.role().as_str(),
        account: account.name,
        theme,
        errors,
        changed,
    })
}

/// `GET /account`.
pub(crate) async fn show(
    State(state): State<WebState>,
    user: SignedIn,
    axum::extract::Query(query): axum::extract::Query<ChangedQuery>,
) -> Result<Response, WebError> {
    let changed = query.changed.is_some();
    html(&page(&state, &user, FieldErrors::default(), changed).await?)
}

/// `POST /account/theme/reset`: removes the account's theme pack, back to
/// the Fish look. Owners and admins only.
pub(crate) async fn reset_theme(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
) -> Result<Response, WebError> {
    user.require_admin()?;
    actions::clear_account_theme(state.api(), &user).await?;
    Ok(see_other(&headers, "/account"))
}

/// `POST /account/password`: checks the current password, sets the new
/// one, ends every other session and keeps this browser signed in.
pub(crate) async fn change_password(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Form(form): Form<PasswordForm>,
) -> Result<Response, WebError> {
    if form.new_password != form.confirm_password {
        let mut errors = FieldErrors::default();
        errors.add("confirm_password", "The new passwords do not match.");
        let page = page(&state, &user, errors, false).await?;
        return html_with(StatusCode::UNPROCESSABLE_ENTITY, &page);
    }
    let result =
        actions::change_own_password(state.api(), &user, form.current_password, form.new_password)
            .await;
    match result {
        Ok(cookie) => {
            let mut response = see_other(&headers, "/account?changed=1");
            if let Some(cookie) = cookie {
                response.headers_mut().insert(header::SET_COOKIE, cookie);
            }
            Ok(response)
        }
        Err(error)
            if matches!(
                error.status(),
                StatusCode::UNPROCESSABLE_ENTITY
                    | StatusCode::FORBIDDEN
                    | StatusCode::TOO_MANY_REQUESTS
            ) =>
        {
            let errors = FieldErrors::form(sentence(error.message()));
            let page = page(&state, &user, errors, false).await?;
            html_with(StatusCode::UNPROCESSABLE_ENTITY, &page)
        }
        Err(error) => Err(error.into()),
    }
}

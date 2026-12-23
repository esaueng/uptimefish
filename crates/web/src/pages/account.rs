//! The signed-in user's own account: their details and a password change,
//! which every role may make.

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
use crate::layout::{Layout, initial};
use crate::state::WebState;

#[derive(Template)]
#[template(path = "account.html")]
struct AccountPage {
    layout: Layout,
    email: String,
    /// The avatar's letter.
    initial: char,
    role: &'static str,
    /// What the role may do, in a sentence.
    role_means: &'static str,
    account: String,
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
    Ok(AccountPage {
        layout: Layout::signed_in("Your account", "account", user),
        email: user.user.email.clone(),
        initial: initial(&user.user.email),
        role: user.role().as_str(),
        role_means: super::users::role_means(user.role().as_str()),
        account: account.name,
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

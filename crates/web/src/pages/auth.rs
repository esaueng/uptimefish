//! First-run setup, login and logout.

use askama::Template;
use axum::Form;
use axum::extract::{Query, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use uptimefish_api::actions;
use uptimefish_api::auth::{CurrentUser, client_ip, end_session, start_session, verify_login};

use super::{html, html_with};
use crate::auth::{safe_next, see_other};
use crate::demo::StartError;
use crate::error::{WebError, sentence};
use crate::forms::FieldErrors;
use crate::layout::Layout;
use crate::state::WebState;

#[derive(Template)]
#[template(path = "setup.html")]
struct SetupPage {
    layout: Layout,
    email: String,
    errors: FieldErrors,
}

#[derive(Template)]
#[template(path = "login.html")]
struct LoginPage {
    layout: Layout,
    email: String,
    next: String,
    errors: FieldErrors,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Credentials {
    email: String,
    password: String,
    next: String,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct NextQuery {
    next: Option<String>,
}

async fn setup_due(state: &WebState) -> Result<bool, WebError> {
    Ok(state.api().storage().count_users().await? == 0)
}

/// `GET /setup`: the first-run form, only while there are no users.
pub(crate) async fn setup_form(State(state): State<WebState>) -> Result<Response, WebError> {
    if !setup_due(&state).await? {
        return Ok(Redirect::to("/login").into_response());
    }
    html(&SetupPage {
        layout: Layout::bare("Set up"),
        email: String::new(),
        errors: FieldErrors::default(),
    })
}

/// `POST /setup`: creates the owner and logs them in.
pub(crate) async fn setup(
    State(state): State<WebState>,
    parts: Parts,
    Form(form): Form<Credentials>,
) -> Result<Response, WebError> {
    let api = state.api();
    let ip = client_ip(api.config(), &parts.headers, &parts.extensions);
    let user = match actions::setup_owner(api, ip, &form.email, form.password).await {
        Ok(user) => user,
        Err(error) if error.code() == "setup_done" => {
            return Ok(see_other(&parts.headers, "/login"));
        }
        Err(error) if error.status().is_client_error() => {
            let page = SetupPage {
                layout: Layout::bare("Set up"),
                email: form.email,
                errors: FieldErrors::form(sentence(error.message())),
            };
            return html_with(error.status(), &page);
        }
        Err(error) => return Err(error.into()),
    };
    let cookie = start_session(api, &user, &parts.headers).await?;
    let mut response = see_other(&parts.headers, "/");
    response.headers_mut().insert(header::SET_COOKIE, cookie);
    Ok(response)
}

/// `GET /login`. Sends to setup when there are no users yet, and to the
/// dashboard when already signed in.
pub(crate) async fn login_form(
    State(state): State<WebState>,
    user: Option<CurrentUser>,
    Query(query): Query<NextQuery>,
) -> Result<Response, WebError> {
    if setup_due(&state).await? {
        return Ok(Redirect::to("/setup").into_response());
    }
    let next = safe_next(query.next.as_deref()).to_owned();
    if user.is_some_and(|user| user.is_session()) {
        return Ok(Redirect::to(&next).into_response());
    }
    html(&LoginPage {
        layout: Layout::bare("Log in"),
        email: String::new(),
        next,
        errors: FieldErrors::default(),
    })
}

/// `POST /login`: checks the password, with the API's rate limits, and
/// starts a session.
pub(crate) async fn login(
    State(state): State<WebState>,
    parts: Parts,
    Form(form): Form<Credentials>,
) -> Result<Response, WebError> {
    let api = state.api();
    let ip = client_ip(api.config(), &parts.headers, &parts.extensions);
    let next = safe_next(Some(&form.next)).to_owned();
    // The demo's published login makes the visitor a sandbox of their own.
    if let Some(demo) = crate::demo::current()
        && form.email.trim().eq_ignore_ascii_case(crate::demo::EMAIL)
        && form.password == crate::demo::PASSWORD
    {
        let user = match demo.start(ip, api.now()).await {
            Ok(user) => user,
            Err(error) => {
                let (status, message) = match error {
                    StartError::TooMany => (
                        StatusCode::TOO_MANY_REQUESTS,
                        "You started several demos in the last hour. Try again later.",
                    ),
                    StartError::Full => (
                        StatusCode::SERVICE_UNAVAILABLE,
                        "The demo is full right now. Try again in a few minutes.",
                    ),
                    StartError::Seed(_) | StartError::Failed => {
                        tracing::error!(%error, "could not start a demo sandbox");
                        (
                            StatusCode::SERVICE_UNAVAILABLE,
                            "The demo could not start. Try again in a few minutes.",
                        )
                    }
                };
                let page = LoginPage {
                    layout: Layout::bare("Log in"),
                    email: form.email,
                    next,
                    errors: FieldErrors::form(message.to_owned()),
                };
                return html_with(status, &page);
            }
        };
        let cookie = start_session(api, &user, &parts.headers).await?;
        let mut response = see_other(&parts.headers, &next);
        response.headers_mut().insert(header::SET_COOKIE, cookie);
        return Ok(response);
    }
    let user = match verify_login(api, ip, &form.email, &form.password).await {
        Ok(user) => user,
        Err(error)
            if matches!(
                error.status(),
                StatusCode::UNAUTHORIZED | StatusCode::TOO_MANY_REQUESTS
            ) =>
        {
            let page = LoginPage {
                layout: Layout::bare("Log in"),
                email: form.email,
                next,
                errors: FieldErrors::form(sentence(error.message())),
            };
            // 422 rather than 401, so htmx shows the form again.
            let status = if error.status() == StatusCode::TOO_MANY_REQUESTS {
                StatusCode::TOO_MANY_REQUESTS
            } else {
                StatusCode::UNPROCESSABLE_ENTITY
            };
            return html_with(status, &page);
        }
        Err(error) => return Err(error.into()),
    };
    let cookie = start_session(api, &user, &parts.headers).await?;
    let mut response = see_other(&parts.headers, &next);
    response.headers_mut().insert(header::SET_COOKIE, cookie);
    Ok(response)
}

/// `POST /logout`: ends the session and clears the cookie.
pub(crate) async fn logout(
    State(state): State<WebState>,
    headers: HeaderMap,
) -> Result<Response, WebError> {
    let cookie = end_session(state.api(), &headers).await?;
    let mut response = see_other(&headers, "/login");
    response.headers_mut().insert(header::SET_COOKIE, cookie);
    Ok(response)
}

//! The account's users: list, add, change and remove. Owners and admins
//! manage users; only owners manage owners, as the API enforces.

use askama::Template;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use uptimefish_api::ApiError;
use uptimefish_api::actions::{self, UserChange};
use uptimefish_storage::{Role, User, UserId};

use super::monitors::path_id;
use super::{Confirm, UNSEARCHED, html, html_with};
use crate::auth::{SignedIn, see_other};
use crate::error::{WebError, sentence};
use crate::format;
use crate::forms::{FieldErrors, SelectOption, options};
use crate::layout::Layout;
use crate::notice::Notice;
use crate::state::WebState;

const ROLES: &[(&str, &str)] = &[
    ("viewer", "Viewer: can only look"),
    (
        "admin",
        "Admin: can change monitors, channels, pages and users",
    ),
    ("owner", "Owner: can also manage owners"),
];

pub(crate) struct UserRow {
    pub id: u64,
    pub email: String,
    pub role: &'static str,
    pub created: String,
    pub is_me: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct UserForm {
    email: String,
    role: String,
    password: String,
}

#[derive(Template)]
#[template(path = "users.html")]
struct ListPage {
    layout: Layout,
    users: Vec<UserRow>,
}

impl ListPage {
    fn searched(&self) -> bool {
        self.users.len() > UNSEARCHED
    }
}

#[derive(Template)]
#[template(path = "user_form.html")]
struct FormPage {
    layout: Layout,
    email: String,
    roles: Vec<SelectOption>,
    errors: FieldErrors,
    action: String,
    editing: bool,
    /// Whether the password field is offered: not for your own account,
    /// which changes its password on the account page.
    password: bool,
}

fn role_of(value: &str) -> Option<Role> {
    match value {
        "viewer" => Some(Role::Viewer),
        "admin" => Some(Role::Admin),
        "owner" => Some(Role::Owner),
        _ => None,
    }
}

/// Role choices: only owners may hand out the owner role.
fn role_options(user: &SignedIn, current: &str) -> Vec<SelectOption> {
    let choices: &[(&str, &str)] = if user.role() == Role::Owner {
        ROLES
    } else {
        &ROLES[..2]
    };
    options(choices, current)
}

/// `GET /users`.
pub(crate) async fn list(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let users = state
        .api()
        .storage()
        .users(user.account())
        .await?
        .into_iter()
        .map(|other| UserRow {
            id: other.id.get(),
            is_me: other.id == user.user.id,
            email: other.email,
            role: other.role.as_str(),
            created: format::date(other.created_at),
        })
        .collect();
    html(&ListPage {
        layout: Layout::signed_in("Users", "users", &user),
        users,
    })
}

/// `GET /users/new`.
pub(crate) async fn new_form(user: SignedIn) -> Result<Response, WebError> {
    user.require_admin()?;
    html(&FormPage {
        layout: Layout::signed_in("New user", "users", &user),
        email: String::new(),
        roles: role_options(&user, "viewer"),
        errors: FieldErrors::default(),
        action: "/users".to_owned(),
        editing: false,
        password: true,
    })
}

/// Back to the list, which says what was done.
fn done(state: &WebState, headers: &HeaderMap, what: &str) -> Response {
    Notice::good(what).waiting(state, see_other(headers, "/users"))
}

/// A refused change as a form error, or the error itself.
fn refusal(error: ApiError) -> Result<FieldErrors, WebError> {
    match error.status() {
        StatusCode::UNPROCESSABLE_ENTITY | StatusCode::CONFLICT => {
            Ok(FieldErrors::form(sentence(error.message())))
        }
        _ => Err(error.into()),
    }
}

/// `POST /users`.
pub(crate) async fn create(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Form(form): Form<UserForm>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let result: Result<(), FieldErrors> = match role_of(&form.role) {
        None => Err(FieldErrors::form("Choose a role.")),
        Some(role) => {
            match actions::create_user(state.api(), &user, &form.email, form.password, role).await {
                Ok(_) => return Ok(done(&state, &headers, "User added.")),
                Err(error) => Err(refusal(error)?),
            }
        }
    };
    let errors = result.err().unwrap_or_default();
    html_with(
        StatusCode::UNPROCESSABLE_ENTITY,
        &FormPage {
            layout: Layout::signed_in("New user", "users", &user),
            roles: role_options(&user, &form.role),
            email: form.email,
            errors,
            action: "/users".to_owned(),
            editing: false,
            password: true,
        },
    )
}

async fn target(state: &WebState, user: &SignedIn, id: &str) -> Result<User, WebError> {
    let id = UserId(path_id(id)?);
    Ok(state.api().storage().user(user.account(), id).await?)
}

/// `GET /users/{id}/edit`.
pub(crate) async fn edit_form(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let other = target(&state, &user, &id).await?;
    html(&FormPage {
        layout: Layout::signed_in(format!("Edit {}", other.email), "users", &user),
        roles: role_options(&user, other.role.as_str()),
        email: other.email,
        errors: FieldErrors::default(),
        action: format!("/users/{}", other.id.get()),
        editing: true,
        password: other.id != user.user.id,
    })
}

/// `POST /users/{id}`: a blank password keeps the current one; a new one
/// logs the user out everywhere.
pub(crate) async fn update(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<UserForm>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let other = target(&state, &user, &id).await?;
    let role = role_of(&form.role);
    let errors = if role.is_none() {
        FieldErrors::form("Choose a role.")
    } else {
        let change = UserChange {
            email: Some(form.email.clone()),
            // Leave an unchanged role out, so admins can edit an owner's
            // email only if the API allows it.
            role: role.filter(|role| *role != other.role),
            password: Some(form.password.clone()).filter(|password| !password.is_empty()),
        };
        match actions::update_user(state.api(), &user, other.id, change).await {
            Ok(_) => return Ok(done(&state, &headers, "User saved.")),
            Err(error) => refusal(error)?,
        }
    };
    html_with(
        StatusCode::UNPROCESSABLE_ENTITY,
        &FormPage {
            layout: Layout::signed_in(format!("Edit {}", other.email), "users", &user),
            roles: role_options(&user, &form.role),
            email: form.email,
            errors,
            action: format!("/users/{}", other.id.get()),
            editing: true,
            password: other.id != user.user.id,
        },
    )
}

/// `GET /users/{id}/delete`.
pub(crate) async fn confirm_delete(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let other = target(&state, &user, &id).await?;
    html(&Confirm {
        layout: Layout::signed_in(format!("Remove {}?", other.email), "users", &user),
        message: format!(
            "{} can no longer log in, and their API tokens stop working.",
            other.email
        ),
        action: format!("/users/{}/delete", other.id.get()),
        button: "Remove user",
        cancel: "/users".to_owned(),
    })
}

/// `POST /users/{id}/delete`.
pub(crate) async fn delete(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    let id = UserId(path_id(&id)?);
    actions::delete_user(state.api(), &user, id).await?;
    Ok(done(&state, &headers, "User removed."))
}

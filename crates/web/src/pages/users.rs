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
use uptimefish_api::auth::validate_password;
use uptimefish_storage::{Role, User, UserId, check_email};

use super::monitors::path_id;
use super::{Confirm, UNSEARCHED, html, html_with};
use crate::auth::{SignedIn, see_other};
use crate::error::{WebError, sentence};
use crate::format;
use crate::forms::FieldErrors;
use crate::layout::{Layout, initial};
use crate::notice::Notice;
use crate::state::WebState;

/// The roles, the least able first: value, name, icon and what each may do.
const ROLES: &[(&str, &str, &str, &str)] = &[
    (
        "viewer",
        "Viewer",
        "eye",
        "Can see everything, and change nothing.",
    ),
    (
        "admin",
        "Admin",
        "edit",
        "Can change monitors, alerts, status pages and users.",
    ),
    (
        "owner",
        "Owner",
        "key",
        "Can change everything, including owners and private networks.",
    ),
];

/// One card of the role picker.
pub(crate) struct RoleChoice {
    pub value: &'static str,
    pub label: &'static str,
    pub icon: &'static str,
    pub hint: &'static str,
    pub selected: bool,
}

pub(crate) struct UserRow {
    pub id: u64,
    pub email: String,
    /// The first letter or digit of the email, for the avatar.
    pub initial: char,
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
    roles: Vec<RoleChoice>,
    errors: FieldErrors,
    action: String,
    editing: bool,
    /// Whether the password field is offered: not for your own account,
    /// which changes its password on the account page.
    password: bool,
}

/// What the role named `value` may do, in a sentence.
pub(crate) fn role_means(value: &str) -> &'static str {
    ROLES
        .iter()
        .find(|(role, ..)| *role == value)
        .map_or("", |(.., hint)| hint)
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
fn role_options(user: &SignedIn, current: &str) -> Vec<RoleChoice> {
    let choices = if user.role() == Role::Owner {
        ROLES
    } else {
        &ROLES[..2]
    };
    choices
        .iter()
        .map(|&(value, label, icon, hint)| RoleChoice {
            value,
            label,
            icon,
            hint,
            selected: value == current,
        })
        .collect()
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
            initial: initial(&other.email),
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
        StatusCode::UNPROCESSABLE_ENTITY | StatusCode::CONFLICT => Ok(FieldErrors::beside(
            sentence(error.message()),
            &["password", "email"],
        )),
        _ => Err(error.into()),
    }
}

/// What is wrong with the form, field by field: the API would name only the
/// first. A blank password is one to keep where `keeps_password`.
fn mistakes(form: &UserForm, keeps_password: bool) -> FieldErrors {
    let mut errors = FieldErrors::default();
    let email = form.email.trim();
    if email.is_empty() {
        errors.add("email", "Enter their email address.");
    } else if check_email(email).is_err() {
        errors.add(
            "email",
            "That is not an email address. Try something like ana@example.com.",
        );
    }
    if form.password.is_empty() && !keeps_password {
        errors.add("password", "Choose a password for them.");
    } else if !form.password.is_empty()
        && let Err(error) = validate_password(&form.password)
    {
        errors.add("password", sentence(error.message()));
    }
    if role_of(&form.role).is_none() {
        errors.add("", "Choose a role.");
    }
    errors
}

/// `POST /users`.
pub(crate) async fn create(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Form(form): Form<UserForm>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let mut errors = mistakes(&form, false);
    if let Some(role) = role_of(&form.role).filter(|_| errors.is_empty()) {
        match actions::create_user(state.api(), &user, &form.email, form.password, role).await {
            Ok(_) => return Ok(done(&state, &headers, "User added.")),
            Err(error) => errors = refusal(error)?,
        }
    }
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
    let mut errors = mistakes(&form, true);
    if errors.is_empty() {
        let change = UserChange {
            email: Some(form.email.clone()),
            // Leave an unchanged role out, so admins can edit an owner's
            // email only if the API allows it.
            role: role_of(&form.role).filter(|role| *role != other.role),
            password: Some(form.password.clone()).filter(|password| !password.is_empty()),
        };
        match actions::update_user(state.api(), &user, other.id, change).await {
            Ok(_) => return Ok(done(&state, &headers, "User saved.")),
            Err(error) => errors = refusal(error)?,
        }
    }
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

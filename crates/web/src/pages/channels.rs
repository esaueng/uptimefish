//! Notification channels: list, create, edit, delete and send a test.

use std::collections::{HashMap, HashSet};

use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use uptimefish_api::actions::{self, ChannelChange};
use uptimefish_storage::ChannelId;

use super::monitors::path_id;
use super::{Confirm, UNSEARCHED, html, html_with};
use crate::auth::{SignedIn, see_other};
use crate::error::{WebError, sentence};
use crate::forms::FieldErrors;
use crate::forms::channel::{ChannelForm, Stored, kind_label};
use crate::layout::Layout;
use crate::notice::{self, Notice};
use crate::state::WebState;

/// A channel in the list. Never its settings.
pub(crate) struct ChannelRow {
    pub id: u64,
    pub name: String,
    pub kind: &'static str,
    pub enabled: bool,
    /// How many monitors alert through it.
    pub monitors: usize,
    /// It is on, but nothing alerts through it though there are monitors.
    pub unused: bool,
}

#[derive(Template)]
#[template(path = "channels.html")]
struct ListPage {
    layout: Layout,
    channels: Vec<ChannelRow>,
    /// Monitors without any channel that is on, as `/?alerts=none` lists
    /// them.
    silent: usize,
}

impl ListPage {
    fn searched(&self) -> bool {
        self.channels.len() > UNSEARCHED
    }
}

#[derive(Template)]
#[template(path = "channel_form.html")]
struct FormPage {
    layout: Layout,
    form: ChannelForm,
    stored: Option<Stored>,
    errors: FieldErrors,
    action: String,
    /// The channel being edited, for the kind-specific fields' request.
    channel: Option<u64>,
}

#[derive(Template)]
#[template(path = "channel_fields.html")]
struct KindFields {
    form: ChannelForm,
    stored: Option<Stored>,
    errors: FieldErrors,
}

/// The outcome of a test notification, swapped in next to its button.
#[derive(Template)]
#[template(path = "channel_test.html")]
struct TestResult {
    ok: bool,
    message: String,
}

#[derive(Debug, Default, Deserialize)]
pub(crate) struct KindQuery {
    kind: Option<String>,
    channel: Option<u64>,
}

impl FormPage {
    /// Whether a secret field keeps its stored value when left blank.
    fn keeps(&self) -> bool {
        keeps(self.stored.as_ref(), &self.form)
    }
}

impl KindFields {
    fn keeps(&self) -> bool {
        keeps(self.stored.as_ref(), &self.form)
    }
}

fn keeps(stored: Option<&Stored>, form: &ChannelForm) -> bool {
    stored.is_some_and(|stored| stored.kind == form.kind)
}

/// `GET /channels`.
pub(crate) async fn list(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    let storage = state.api().storage();
    let account = user.account();
    let channels = storage.channels(account).await?;
    let total = storage.monitors(account).await?.len();
    let on: HashSet<ChannelId> = channels
        .iter()
        .filter(|channel| channel.enabled)
        .map(|channel| channel.id)
        .collect();
    let mut uses: HashMap<ChannelId, usize> = HashMap::new();
    let mut alerting = HashSet::new();
    for (monitor, channel) in storage.channel_links(account).await? {
        *uses.entry(channel).or_default() += 1;
        if on.contains(&channel) {
            alerting.insert(monitor);
        }
    }
    let channels = channels
        .into_iter()
        .map(|channel| {
            let monitors = uses.get(&channel.id).copied().unwrap_or_default();
            ChannelRow {
                id: channel.id.get(),
                kind: kind_label(&channel.kind),
                name: channel.name,
                enabled: channel.enabled,
                monitors,
                unused: channel.enabled && monitors == 0 && total > 0,
            }
        })
        .collect();
    html(&ListPage {
        layout: Layout::signed_in("Notification channels", "channels", &user),
        channels,
        silent: total.saturating_sub(alerting.len()),
    })
}

/// `GET /channels/new?kind=`.
pub(crate) async fn new_form(
    user: SignedIn,
    Query(query): Query<KindQuery>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    html(&FormPage {
        layout: Layout::signed_in("New channel", "channels", &user),
        form: ChannelForm::new(query.kind.as_deref().unwrap_or("email")),
        stored: None,
        errors: FieldErrors::default(),
        action: "/channels".to_owned(),
        channel: None,
    })
}

/// `GET /channels/fields?kind=&channel=`: the fields for a kind. For an
/// existing channel of that kind, secrets show as stored.
pub(crate) async fn fields(
    State(state): State<WebState>,
    user: SignedIn,
    Query(query): Query<KindQuery>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let kind = query.kind.as_deref().unwrap_or("email");
    let stored = match query.channel {
        Some(id) => {
            let channel = state
                .api()
                .storage()
                .channel(user.account(), ChannelId(id))
                .await?;
            let (form, stored) = ChannelForm::from_channel(&channel);
            if form.kind == kind {
                return html(&KindFields {
                    form,
                    stored: Some(stored),
                    errors: FieldErrors::default(),
                });
            }
            Some(stored)
        }
        None => None,
    };
    html(&KindFields {
        form: ChannelForm::new(kind),
        stored,
        errors: FieldErrors::default(),
    })
}

/// `POST /channels`.
pub(crate) async fn create(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Form(form): Form<ChannelForm>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let invalid = |form: ChannelForm, errors: FieldErrors| {
        html_with(
            StatusCode::UNPROCESSABLE_ENTITY,
            &FormPage {
                layout: Layout::signed_in("New channel", "channels", &user),
                form: form.without_secrets(),
                stored: None,
                errors,
                action: "/channels".to_owned(),
                channel: None,
            },
        )
    };
    let config = match form.to_config(None) {
        Ok(config) => config,
        Err(errors) => return invalid(form, errors),
    };
    let created =
        actions::create_channel(state.api(), &user, &form.name, form.is_enabled(), config).await;
    match created {
        Ok(_) => Ok(
            Notice::good("Channel added. Choose it on the monitors that should use it.")
                .waiting(&state, see_other(&headers, "/channels")),
        ),
        Err(error) if error.status() == StatusCode::UNPROCESSABLE_ENTITY => {
            invalid(form, FieldErrors::form(sentence(error.message())))
        }
        Err(error) => Err(error.into()),
    }
}

/// `GET /channels/{id}/edit`.
pub(crate) async fn edit_form(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let id = path_id(&id)?;
    let channel = state
        .api()
        .storage()
        .channel(user.account(), ChannelId(id))
        .await?;
    let (form, stored) = ChannelForm::from_channel(&channel);
    html(&FormPage {
        layout: Layout::signed_in(format!("Edit {}", channel.name), "channels", &user),
        form,
        stored: Some(stored),
        errors: FieldErrors::default(),
        action: format!("/channels/{id}"),
        channel: Some(id),
    })
}

/// `POST /channels/{id}`: blank secrets keep their stored values.
pub(crate) async fn update(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(form): Form<ChannelForm>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let id = path_id(&id)?;
    let channel = state
        .api()
        .storage()
        .channel(user.account(), ChannelId(id))
        .await?;
    let (_, stored) = ChannelForm::from_channel(&channel);
    let invalid = |form: ChannelForm, errors: FieldErrors, stored: Stored| {
        html_with(
            StatusCode::UNPROCESSABLE_ENTITY,
            &FormPage {
                layout: Layout::signed_in(format!("Edit {}", channel.name), "channels", &user),
                form: form.without_secrets(),
                stored: Some(stored),
                errors,
                action: format!("/channels/{id}"),
                channel: Some(id),
            },
        )
    };
    let config = match form.to_config(Some(&stored)) {
        Ok(config) => config,
        Err(errors) => return invalid(form, errors, stored),
    };
    let change = ChannelChange {
        name: Some(form.name.clone()),
        enabled: Some(form.is_enabled()),
        config: Some(config),
    };
    match actions::update_channel(state.api(), &user, ChannelId(id), change).await {
        Ok(_) => {
            Ok(Notice::good("Channel saved.").waiting(&state, see_other(&headers, "/channels")))
        }
        Err(error) if error.status() == StatusCode::UNPROCESSABLE_ENTITY => {
            invalid(form, FieldErrors::form(sentence(error.message())), stored)
        }
        Err(error) => Err(error.into()),
    }
}

/// `POST /channels/{id}/enable`.
pub(crate) async fn enable(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    switch(&state, &user, &headers, &id, true).await
}

/// `POST /channels/{id}/disable`.
pub(crate) async fn disable(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    switch(&state, &user, &headers, &id, false).await
}

/// Turns a channel on or off. Its settings stay as they are stored.
async fn switch(
    state: &WebState,
    user: &SignedIn,
    headers: &HeaderMap,
    id: &str,
    on: bool,
) -> Result<Response, WebError> {
    let id = path_id(id)?;
    if let Err(refused) = user.require_admin() {
        return notice::respond(state, headers, "/channels", Err(refused));
    }
    let change = ChannelChange {
        name: None,
        enabled: Some(on),
        config: None,
    };
    let done = actions::update_channel(state.api(), user, ChannelId(id), change)
        .await
        .map(|channel| {
            if on {
                Notice::good(format!("{} is on again.", channel.name))
                    .undo("Undo", format!("/channels/{id}/disable"))
            } else {
                Notice::good(format!("{} is off: nothing is sent to it.", channel.name))
                    .undo("Undo", format!("/channels/{id}/enable"))
            }
        });
    notice::respond(state, headers, "/channels", done.map_err(WebError::from))
}

/// `GET /channels/{id}/delete`.
pub(crate) async fn confirm_delete(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let id = path_id(&id)?;
    let channel = state
        .api()
        .storage()
        .channel(user.account(), ChannelId(id))
        .await?;
    html(&Confirm {
        layout: Layout::signed_in(format!("Delete {}?", channel.name), "channels", &user),
        message: format!(
            "Monitors stop alerting through “{}”. This cannot be undone.",
            channel.name
        ),
        action: format!("/channels/{id}/delete"),
        button: "Delete channel",
        cancel: "/channels".to_owned(),
    })
}

/// `POST /channels/{id}/delete`.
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
        .delete_channel(user.account(), ChannelId(id))
        .await?;
    Ok(Notice::good("Channel deleted.").waiting(&state, see_other(&headers, "/channels")))
}

/// `POST /channels/{id}/test`: sends a test notification and shows how it
/// went.
pub(crate) async fn test(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    let id = path_id(&id)?;
    let result = match actions::test_channel(state.api(), &user, ChannelId(id)).await {
        Ok(()) => TestResult {
            ok: true,
            message: "Test notification sent.".to_owned(),
        },
        Err(error) if error.status() == StatusCode::NOT_FOUND => return Err(error.into()),
        Err(error) if error.status() == StatusCode::FORBIDDEN => return Err(error.into()),
        Err(error) => TestResult {
            ok: false,
            message: format!("Not delivered: {}", sentence(error.message())),
        },
    };
    html(&result)
}

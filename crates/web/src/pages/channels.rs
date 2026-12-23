//! Notification channels: list, create, edit, delete and send a test.

use std::collections::{BTreeSet, HashMap};

use askama::Template;
use axum::Form;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use serde::Deserialize;
use uptimefish_api::actions::{self, ChannelChange};
use uptimefish_core::MonitorId;
use uptimefish_storage::{ChannelId, StorageError};

use super::monitors::path_id;
use super::{Confirm, html, html_with};
use crate::auth::{SignedIn, see_other};
use crate::done::{said, said_of};
use crate::error::{WebError, sentence};
use crate::forms::FieldErrors;
use crate::forms::channel::{ChannelForm, Stored, kind_icon, kind_label};
use crate::layout::Layout;
use crate::state::WebState;

/// A channel in the list. Never its settings.
pub(crate) struct ChannelRow {
    pub id: u64,
    pub name: String,
    pub kind: &'static str,
    pub icon: &'static str,
    pub enabled: bool,
    /// How many monitors alert through it.
    pub monitors: u64,
}

#[derive(Template)]
#[template(path = "channels.html")]
struct ListPage {
    layout: Layout,
    channels: Vec<ChannelRow>,
    /// Whether there are monitors that could use one.
    any_monitors: bool,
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
    /// How many monitors a new channel may be used for straight away.
    monitors: u32,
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
    /// The channel, to link its settings when the test failed.
    channel: u64,
    /// Whether it went to the demo's inbox instead of the service.
    inbox: bool,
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
    let used: HashMap<ChannelId, u64> = storage
        .channel_monitor_counts(user.account())
        .await?
        .into_iter()
        .collect();
    let channels = storage
        .channels(user.account())
        .await?
        .into_iter()
        .map(|channel| ChannelRow {
            id: channel.id.get(),
            kind: kind_label(&channel.kind),
            icon: kind_icon(&channel.kind),
            name: channel.name,
            enabled: channel.enabled,
            monitors: used.get(&channel.id).copied().unwrap_or(0),
        })
        .collect();
    html(&ListPage {
        any_monitors: storage.count_monitors(user.account()).await? > 0,
        layout: Layout::signed_in("Notification channels", "channels", &user),
        channels,
    })
}

/// `GET /channels/new?kind=`.
pub(crate) async fn new_form(
    State(state): State<WebState>,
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
        monitors: state.api().storage().count_monitors(user.account()).await?,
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
    let monitors = state.api().storage().monitors(user.account()).await?;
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
                monitors: u32::try_from(monitors.len()).unwrap_or(u32::MAX),
            },
        )
    };
    let config = match form.to_config(None) {
        Ok(config) => config,
        Err(errors) => return invalid(form, errors),
    };
    let enabled = form.is_enabled();
    let created = actions::create_channel(state.api(), &user, &form.name, enabled, config).await;
    let channel = match created {
        Ok(channel) => channel.id,
        Err(error) if error.status() == StatusCode::UNPROCESSABLE_ENTITY => {
            return invalid(
                form,
                FieldErrors::beside(sentence(error.message()), &["name"]),
            );
        }
        Err(error) => return Err(error.into()),
    };
    let list = see_other(&headers, "/channels");
    let added = if enabled {
        "channel-added"
    } else {
        "channel-added-off"
    };
    if monitors.is_empty() || !form.is_for_existing() {
        return Ok(said(list, added));
    }
    let monitors: Vec<MonitorId> = monitors.iter().map(|record| record.monitor.id).collect();
    match alert_for(&state, &user, channel, &monitors).await {
        Ok(()) if !enabled => Ok(said(list, added)),
        Ok(()) => Ok(said_of(list, "channel-added-for", monitors.len() as u64)),
        // The channel is there, and the list says how many use it.
        Err(error) => {
            tracing::warn!(%error, channel = channel.get(), "could not give monitors a new channel");
            Ok(said(list, added))
        }
    }
}

/// Adds a channel to those that alert for each of `monitors`, keeping the
/// others.
pub(crate) async fn alert_for(
    state: &WebState,
    user: &SignedIn,
    channel: ChannelId,
    monitors: &[MonitorId],
) -> Result<(), WebError> {
    let storage = state.api().storage();
    for &monitor in monitors {
        let linked = match storage.monitor_channels(user.account(), monitor).await {
            // Deleted meanwhile, which must not cost the others theirs.
            Err(StorageError::NotFound) => continue,
            linked => linked?,
        };
        let mut linked: BTreeSet<_> = linked.into_iter().map(|channel| channel.id).collect();
        if linked.insert(channel) {
            actions::set_monitor_channels(state.api(), user, monitor, linked).await?;
        }
    }
    Ok(())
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
        monitors: 0,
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
                monitors: 0,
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
        Ok(_) => Ok(said(see_other(&headers, "/channels"), "channel-saved")),
        Err(error) if error.status() == StatusCode::UNPROCESSABLE_ENTITY => invalid(
            form,
            FieldErrors::beside(sentence(error.message()), &["name"]),
            stored,
        ),
        Err(error) => Err(error.into()),
    }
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
    Ok(said(see_other(&headers, "/channels"), "channel-deleted"))
}

/// `POST /channels/{id}/test`: sends a test notification and shows how it
/// went.
pub(crate) async fn test(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    let id = path_id(&id)?;
    let inbox = crate::demo::current().is_some();
    let result = match actions::test_channel(state.api(), &user, ChannelId(id)).await {
        Ok(()) => TestResult {
            ok: true,
            message: if inbox {
                "Test sent.".to_owned()
            } else {
                "Test sent. It should arrive within a minute.".to_owned()
            },
            channel: id,
            inbox,
        },
        Err(error) if error.status() == StatusCode::NOT_FOUND => return Err(error.into()),
        Err(error) if error.status() == StatusCode::FORBIDDEN => return Err(error.into()),
        Err(error) => TestResult {
            ok: false,
            message: format!("Not delivered: {}", sentence(error.message())),
            channel: id,
            inbox: false,
        },
    };
    html(&result)
}

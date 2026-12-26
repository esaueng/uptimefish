//! Page handlers, one module per area, and what they share.

pub(crate) mod account;
pub(crate) mod agent_install;
pub(crate) mod agents;
pub(crate) mod appearance;
pub(crate) mod auth;
pub(crate) mod channels;
pub(crate) mod dashboard;
pub(crate) mod incidents;
pub(crate) mod maintenance;
pub(crate) mod monitors;
pub(crate) mod networks;
pub(crate) mod public;
pub(crate) mod shell;
pub(crate) mod status_pages;
pub(crate) mod subscriptions;
pub(crate) mod theme_editor;
pub(crate) mod tokens;
pub(crate) mod transfer;
pub(crate) mod users;

use std::collections::HashMap;

use askama::Template;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Response};
use serde::Deserialize;
use uptimefish_core::{MonitorId, MonitorState, Status};
use uptimefish_storage::{AccountId, MonitorRecord, Storage};

use crate::error::WebError;
use crate::layout::Layout;

/// Renders a page with status 200.
pub(crate) fn html<T: Template>(template: &T) -> Result<Response, WebError> {
    Ok(Html(template.render()?).into_response())
}

/// Renders a page with another status, such as 422 for a form with errors.
pub(crate) fn html_with<T: Template>(
    status: StatusCode,
    template: &T,
) -> Result<Response, WebError> {
    Ok((status, Html(template.render()?)).into_response())
}

/// A monitor's status as pages show it: a colour class, a word and a
/// symbol, so it never depends on colour alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StatusView {
    pub class: &'static str,
    pub label: &'static str,
    pub icon: &'static str,
}

impl StatusView {
    /// A monitor in a maintenance window: its checks run but do not count.
    pub(crate) const MAINTENANCE: Self = Self {
        class: "maint",
        label: "In maintenance",
        icon: "⚒",
    };

    pub(crate) fn of(status: Status) -> Self {
        let (class, label, icon) = match status {
            Status::Up => ("up", "Up", "▲"),
            Status::Down => ("down", "Down", "▼"),
            Status::Paused => ("paused", "Paused", "Ⅱ"),
            Status::Pending => ("pending", "Pending", "…"),
        };
        Self { class, label, icon }
    }
}

/// A monitor's status: paused if it is paused, otherwise what the engine
/// last saved, and pending before that.
pub(crate) fn status_of(record: &MonitorRecord, state: Option<&MonitorState>) -> Status {
    if record.monitor.paused {
        return Status::Paused;
    }
    match state.map(|state| state.status) {
        Some(Status::Paused) | None => Status::Pending,
        Some(status) => status,
    }
}

/// The saved states of an account's monitors.
pub(crate) async fn states(
    storage: &dyn Storage,
    account: AccountId,
) -> Result<HashMap<MonitorId, MonitorState>, WebError> {
    Ok(storage.account_states(account).await?.into_iter().collect())
}

/// The page to confirm a deletion.
#[derive(Template)]
#[template(path = "confirm.html")]
pub(crate) struct Confirm {
    pub layout: Layout,
    pub message: String,
    pub action: String,
    pub button: &'static str,
    pub cancel: String,
}

/// The most entries a list shows without a search field above it.
pub(crate) const UNSEARCHED: usize = 6;

/// `?page=` for paged lists, counted from 1.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
pub(crate) struct PageQuery {
    pub page: Option<u32>,
}

impl PageQuery {
    pub(crate) fn number(self) -> u32 {
        self.page.unwrap_or(1).clamp(1, 10_000)
    }
}

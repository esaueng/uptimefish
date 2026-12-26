//! What the frame around every signed-in page loads: the notification
//! menu's recent incidents, quick search, and the Settings entry point.

mod palette;

use std::collections::HashMap;

use askama::Template;
use axum::extract::State;
use axum::response::{IntoResponse, Redirect, Response};
use uptimefish_storage::{IncidentFilter, Page};

use super::html;
use super::incidents::{IncidentRow, incident_rows};
use crate::auth::SignedIn;
use crate::error::WebError;
use crate::state::WebState;

pub(crate) use self::palette::{Does, commands, search};

/// Incidents in the notification menu.
const RECENT: usize = 8;

/// `GET /settings`: the first settings page.
pub(crate) async fn settings(_user: SignedIn) -> Response {
    Redirect::to("/channels").into_response()
}

#[derive(Template)]
#[template(path = "notifications.html")]
struct Notifications {
    ongoing: Vec<IncidentRow>,
    resolved: Vec<IncidentRow>,
    /// All ongoing ones, though the menu may have room for fewer.
    open: usize,
}

/// `GET /fragments/notifications`: ongoing incidents, however old, then the
/// newest resolved ones in the room that is left, and the bell's indicator.
pub(crate) async fn notifications(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    let storage = state.api().storage();
    let account = user.account();
    let only = |open| IncidentFilter {
        open: Some(open),
        ..IncidentFilter::default()
    };
    // At most one per monitor, so this is every one of them.
    let mut ongoing = storage
        .filtered_incidents(account, &only(true), Page::first(u32::MAX))
        .await?;
    let open = ongoing.len();
    ongoing.truncate(RECENT);
    let room = u32::try_from(RECENT - ongoing.len()).unwrap_or(0);
    let resolved = if room > 0 {
        storage
            .filtered_incidents(account, &only(false), Page::first(room))
            .await?
    } else {
        Vec::new()
    };
    let names: HashMap<_, _> = if ongoing.is_empty() && resolved.is_empty() {
        HashMap::new()
    } else {
        storage
            .monitors(account)
            .await?
            .into_iter()
            .map(|record| (record.monitor.id, record.monitor.name))
            .collect()
    };
    let now = state.api().now();
    html(&Notifications {
        ongoing: incident_rows(ongoing, &names, now),
        resolved: incident_rows(resolved, &names, now),
        open,
    })
}

#[derive(Template)]
#[template(path = "fish_mood.html")]
struct Mood {
    sea: &'static str,
}

/// `GET /fragments/mood`: the account's sea, for the favicon, from its
/// monitors, polled by every signed-in page.
pub(crate) async fn mood(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    let sea = super::dashboard::account_sea(&state, user.account()).await?;
    html(&Mood { sea })
}

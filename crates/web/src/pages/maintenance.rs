//! Maintenance windows: planned periods when some monitors are expected to
//! fail. Their checks still run and are shown, but do not count towards
//! uptime, change status or alert. The form's times are in UTC, which
//! `quickfill.js` turns into the reader's own time zone and back.

use std::collections::{BTreeSet, HashMap};

use askama::Template;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use uptimefish_api::actions::{self, WindowInput};
use uptimefish_core::{MonitorId, Timestamp};
use uptimefish_storage::{
    MAX_DESCRIPTION_BYTES, MAX_NAME_BYTES, MaintenanceFilter, MaintenanceId, MaintenanceWindow,
    MonitorRecord, Page,
};

use super::monitors::path_id;
use super::{Confirm, html, html_with};
use crate::auth::{SignedIn, see_other};
use crate::done::said;
use crate::error::{WebError, sentence};
use crate::format::{self, Span};
use crate::forms::FieldErrors;
use crate::layout::Layout;
use crate::state::WebState;

/// Most windows listed in each part of the list.
const LIST_LIMIT: u32 = 100;
/// Monitors named in a list row before "and N more".
const NAMED: usize = 3;
/// Past windows shown before the rest are folded away.
const PAST_SHOWN: usize = 5;

/// A window in the list.
pub(crate) struct WindowRow {
    pub id: u64,
    pub title: String,
    /// `active`, `upcoming` or `past`.
    pub state: &'static str,
    pub state_label: &'static str,
    /// What matters about its time: `Ends in 40m`, `Starts in 1d 2h`,
    /// `Lasted 2h`.
    pub timing: String,
    pub span: Span,
    pub monitors: String,
}

/// One of the account's monitors in the form.
pub(crate) struct MonitorChoice {
    pub id: u64,
    pub name: String,
    pub checked: bool,
}

/// The form's fields.
#[derive(Default)]
pub(crate) struct WindowForm {
    pub title: String,
    pub description: String,
    pub starts_at: String,
    pub ends_at: String,
    pub monitors: Vec<MonitorChoice>,
    /// A `monitor` field named a monitor not on the form: deleted since,
    /// or another account's.
    pub unknown: bool,
}

#[derive(Template)]
#[template(path = "maintenance.html")]
struct ListPage {
    layout: Layout,
    active: Vec<WindowRow>,
    /// The next one first.
    upcoming: Vec<WindowRow>,
    past: Vec<WindowRow>,
    /// Past windows folded away.
    older: Vec<WindowRow>,
}

#[derive(Template)]
#[template(path = "maintenance_form.html")]
struct FormPage {
    layout: Layout,
    form: WindowForm,
    errors: FieldErrors,
    action: String,
    editing: Option<u64>,
}

impl WindowForm {
    fn new(window: Option<&MaintenanceWindow>, monitors: &[MonitorRecord], now: Timestamp) -> Self {
        let chosen: BTreeSet<MonitorId> = window
            .map(|w| w.monitors.iter().copied().collect())
            .unwrap_or_default();
        let choices = monitors
            .iter()
            .map(|record| MonitorChoice {
                id: record.monitor.id.get(),
                name: record.monitor.name.clone(),
                checked: chosen.contains(&record.monitor.id),
            })
            .collect();
        match window {
            Some(window) => Self {
                title: window.title.clone(),
                description: window.description.clone(),
                starts_at: format::datetime_local(window.starts_at),
                ends_at: format::datetime_local(window.ends_at),
                monitors: choices,
                unknown: false,
            },
            None => {
                // The next whole hour, for an hour.
                let hour = 3_600_000;
                let start = (now.as_unix_millis().div_euclid(hour) + 1) * hour;
                Self {
                    starts_at: format::datetime_local(Timestamp::from_unix_millis(start)),
                    ends_at: format::datetime_local(Timestamp::from_unix_millis(start + hour)),
                    monitors: choices,
                    ..Self::default()
                }
            }
        }
    }

    /// Reads posted fields: `title`, `description`, `starts_at`, `ends_at`
    /// and `monitor` (repeated).
    fn read(&mut self, fields: Vec<(String, String)>) {
        let mut chosen = BTreeSet::new();
        self.unknown = false;
        for (name, value) in fields {
            match name.as_str() {
                "title" => self.title = value,
                "description" => self.description = value,
                "starts_at" => self.starts_at = value,
                "ends_at" => self.ends_at = value,
                "monitor" => match value.parse::<u64>() {
                    Ok(id) if self.monitors.iter().any(|choice| choice.id == id) => {
                        chosen.insert(id);
                    }
                    _ => self.unknown = true,
                },
                _ => {}
            }
        }
        for choice in &mut self.monitors {
            choice.checked = chosen.contains(&choice.id);
        }
    }

    /// The window to store, or what is wrong with the fields. `stored` is
    /// the one being edited.
    fn input(
        &self,
        stored: Option<&MaintenanceWindow>,
        now: Timestamp,
    ) -> Result<WindowInput, FieldErrors> {
        let mut errors = FieldErrors::default();
        if self.title.trim().is_empty() {
            errors.add("title", "Give the window a title.");
        } else if self.title.trim().len() > MAX_NAME_BYTES {
            errors.add("title", "Shorten the title.");
        }
        if self.description.trim().len() > MAX_DESCRIPTION_BYTES {
            errors.add("description", "Shorten the description.");
        }
        // Times left alone stay as they are, seconds and all, so a window
        // that is over can still have its words changed.
        let kept = stored.filter(|window| {
            format::datetime_local(window.starts_at) == self.starts_at
                && format::datetime_local(window.ends_at) == self.ends_at
        });
        let starts = kept.map_or_else(
            || format::parse_datetime_local(&self.starts_at),
            |window| Some(window.starts_at),
        );
        let ends = kept.map_or_else(
            || format::parse_datetime_local(&self.ends_at),
            |window| Some(window.ends_at),
        );
        if starts.is_none() {
            errors.add("starts_at", "Enter a date and time.");
        }
        if ends.is_none() {
            errors.add("ends_at", "Enter a date and time.");
        }
        if let (Some(starts), Some(ends)) = (starts, ends)
            && ends <= starts
        {
            errors.add("ends_at", "The window must end after it starts.");
        } else if kept.is_none() && ends.is_some_and(|ends| ends <= now) {
            // It would silence nobody.
            errors.add("ends_at", "This has already ended. Choose a later time.");
        }
        let monitors: Vec<MonitorId> = self
            .monitors
            .iter()
            .filter(|choice| choice.checked)
            .map(|choice| MonitorId(choice.id))
            .collect();
        if self.unknown {
            errors.add(
                "monitors",
                "A chosen monitor no longer exists. Check the list and save again.",
            );
        } else if monitors.is_empty() {
            errors.add("monitors", "Choose at least one monitor.");
        }
        match (starts, ends) {
            (Some(starts_at), Some(ends_at)) if errors.is_empty() => Ok(WindowInput {
                title: self.title.trim().to_owned(),
                description: self.description.trim().to_owned(),
                starts_at,
                ends_at,
                monitors,
            }),
            _ => Err(errors),
        }
    }
}

fn row(window: &MaintenanceWindow, names: &HashMap<MonitorId, &str>, now: Timestamp) -> WindowRow {
    let (state, state_label) = if window.is_active(now) {
        ("active", "In progress")
    } else if window.is_upcoming(now) {
        ("upcoming", "Scheduled")
    } else {
        ("past", "Completed")
    };
    let between = |from: Timestamp, to: Timestamp| {
        format::duration(to.duration_since(from).unwrap_or_default())
    };
    let timing = match state {
        "active" => format!("Ends in {}", between(now, window.ends_at)),
        "upcoming" => format!("Starts in {}", between(now, window.starts_at)),
        _ => format!("Lasted {}", between(window.starts_at, window.ends_at)),
    };
    let mut listed: Vec<&str> = window
        .monitors
        .iter()
        .filter_map(|id| names.get(id).copied())
        .collect();
    listed.sort_unstable_by_key(|name| name.to_lowercase());
    let monitors = match listed.len() {
        0 => "No monitors".to_owned(),
        n if n <= NAMED => listed.join(", "),
        n => format!("{} and {} more", listed[..NAMED].join(", "), n - NAMED),
    };
    WindowRow {
        id: window.id.get(),
        title: window.title.clone(),
        state,
        state_label,
        timing,
        span: Span(window.starts_at, window.ends_at),
        monitors,
    }
}

/// `GET /maintenance`: windows in progress, then planned, then past ones.
pub(crate) async fn list(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    let storage = state.api().storage();
    let account = user.account();
    let now = state.api().now();
    let records = storage.monitors(account).await?;
    let names: HashMap<MonitorId, &str> = records
        .iter()
        .map(|r| (r.monitor.id, r.monitor.name.as_str()))
        .collect();
    let current = storage
        .maintenance_windows(
            account,
            MaintenanceFilter::Current(now),
            Page::first(LIST_LIMIT),
        )
        .await?;
    let past = storage
        .maintenance_windows(
            account,
            MaintenanceFilter::Past(now),
            Page::first(LIST_LIMIT),
        )
        .await?;
    let (active, mut upcoming): (Vec<_>, Vec<_>) =
        current.iter().partition(|window| window.is_active(now));
    upcoming.sort_by_key(|window| window.starts_at);
    let rows = |windows: Vec<&MaintenanceWindow>| -> Vec<WindowRow> {
        windows.into_iter().map(|w| row(w, &names, now)).collect()
    };
    let mut past = rows(past.iter().collect());
    html(&ListPage {
        layout: Layout::signed_in("Maintenance", "maintenance", &user),
        active: rows(active),
        upcoming: rows(upcoming),
        older: past.split_off(past.len().min(PAST_SHOWN)),
        past,
    })
}

fn form_page(
    user: &SignedIn,
    form: WindowForm,
    errors: FieldErrors,
    editing: Option<u64>,
) -> FormPage {
    let (title, action) = match editing {
        Some(id) => (format!("Edit {}", form.title), format!("/maintenance/{id}")),
        None => ("Schedule maintenance".to_owned(), "/maintenance".to_owned()),
    };
    FormPage {
        layout: Layout::signed_in(title, "maintenance", user),
        form,
        errors,
        action,
        editing,
    }
}

/// `GET /maintenance/new`.
pub(crate) async fn new_form(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let records = state.api().storage().monitors(user.account()).await?;
    let form = WindowForm::new(None, &records, state.api().now());
    html(&form_page(&user, form, FieldErrors::default(), None))
}

/// `GET /maintenance/{id}/edit`.
pub(crate) async fn edit_form(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let id = path_id(&id)?;
    let storage = state.api().storage();
    let window = storage
        .maintenance(user.account(), MaintenanceId(id))
        .await?;
    let records = storage.monitors(user.account()).await?;
    let form = WindowForm::new(Some(&window), &records, state.api().now());
    html(&form_page(&user, form, FieldErrors::default(), Some(id)))
}

/// `POST /maintenance`.
pub(crate) async fn create(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Form(fields): Form<Vec<(String, String)>>,
) -> Result<Response, WebError> {
    save(&state, &user, &headers, None, fields).await
}

/// `POST /maintenance/{id}`.
pub(crate) async fn update(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Result<Response, WebError> {
    let id = path_id(&id)?;
    save(&state, &user, &headers, Some(id), fields).await
}

async fn save(
    state: &WebState,
    user: &SignedIn,
    headers: &HeaderMap,
    id: Option<u64>,
    fields: Vec<(String, String)>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let storage = state.api().storage();
    let account = user.account();
    let now = state.api().now();
    // 404 for another account's window before reading the form.
    let stored = match id {
        Some(id) => Some(storage.maintenance(account, MaintenanceId(id)).await?),
        None => None,
    };
    let records = storage.monitors(account).await?;
    let mut form = WindowForm::new(None, &records, now);
    form.read(fields);
    let input = match form.input(stored.as_ref(), now) {
        Ok(input) => input,
        Err(errors) => {
            return html_with(
                StatusCode::UNPROCESSABLE_ENTITY,
                &form_page(user, form, errors, id),
            );
        }
    };
    let saved = match id {
        Some(id) => actions::update_window(state.api(), user, MaintenanceId(id), input)
            .await
            .map(drop),
        None => actions::create_window(state.api(), user, input)
            .await
            .map(drop),
    };
    match saved {
        Ok(()) => Ok(said(
            see_other(headers, "/maintenance"),
            if id.is_some() {
                "window-saved"
            } else {
                "window-added"
            },
        )),
        Err(error)
            if error.status() == StatusCode::UNPROCESSABLE_ENTITY
                || error.code() == "window_too_short" =>
        {
            let field = match error.code() {
                "window_too_short" => "ends_at",
                _ => "",
            };
            let mut errors = FieldErrors::default();
            errors.add(field, sentence(error.message()));
            html_with(
                StatusCode::UNPROCESSABLE_ENTITY,
                &form_page(user, form, errors, id),
            )
        }
        Err(error) => Err(error.into()),
    }
}

/// `POST /maintenance/{id}/end`: ends an active window now.
pub(crate) async fn end(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    let id = path_id(&id)?;
    actions::end_window(state.api(), &user, MaintenanceId(id)).await?;
    Ok(said(see_other(&headers, "/maintenance"), "window-ended"))
}

/// `GET /maintenance/{id}/delete`.
pub(crate) async fn confirm_delete(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let id = path_id(&id)?;
    let window = state
        .api()
        .storage()
        .maintenance(user.account(), MaintenanceId(id))
        .await?;
    html(&Confirm {
        layout: Layout::signed_in(format!("Delete {}?", window.title), "maintenance", &user),
        message: "Checks that ran during the window stay excluded from uptime. If the window \
                  is in progress, its monitors count and alert again from now on."
            .to_owned(),
        action: format!("/maintenance/{id}/delete"),
        button: "Delete window",
        cancel: "/maintenance".to_owned(),
    })
}

/// `POST /maintenance/{id}/delete`.
pub(crate) async fn delete(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let id = path_id(&id)?;
    actions::delete_window(state.api(), &user, MaintenanceId(id)).await?;
    Ok(said(see_other(&headers, "/maintenance"), "window-deleted"))
}

#[cfg(test)]
mod tests {
    use uptimefish_storage::AccountId;

    use super::*;

    fn form() -> WindowForm {
        WindowForm {
            title: " Database upgrade ".into(),
            starts_at: "2026-12-07T02:00".into(),
            ends_at: "2026-12-07T03:30".into(),
            monitors: vec![
                MonitorChoice {
                    id: 1,
                    name: "API".into(),
                    checked: true,
                },
                MonitorChoice {
                    id: 2,
                    name: "Web".into(),
                    checked: false,
                },
            ],
            ..WindowForm::default()
        }
    }

    #[test]
    fn forms_become_windows() {
        let input = form().input(None, Timestamp::EPOCH).unwrap();
        assert_eq!(input.title, "Database upgrade");
        assert_eq!(input.monitors, vec![MonitorId(1)]);
        assert_eq!(
            input.ends_at.as_unix_millis() - input.starts_at.as_unix_millis(),
            90 * 60_000
        );
    }

    #[test]
    fn bad_forms_say_why() {
        let mut backwards = form();
        backwards.ends_at = "2026-12-07T01:00".into();
        assert!(
            backwards
                .input(None, Timestamp::EPOCH)
                .unwrap_err()
                .has("ends_at")
        );
        let mut none = form();
        none.monitors[0].checked = false;
        none.title = " ".into();
        let errors = none.input(None, Timestamp::EPOCH).unwrap_err();
        assert!(errors.has("monitors") && errors.has("title"));
        let mut garbled = form();
        garbled.starts_at = "tomorrow".into();
        assert!(
            garbled
                .input(None, Timestamp::EPOCH)
                .unwrap_err()
                .has("starts_at")
        );
    }

    #[test]
    fn a_window_that_is_over_is_refused_unless_it_was_already() {
        let form = form();
        let at = |text| format::parse_datetime_local(text).unwrap();
        let after = at("2026-12-07T03:30");
        let refused = form.input(None, after).unwrap_err();
        assert!(refused.get("ends_at").unwrap().contains("already ended"));
        assert!(form.input(None, at("2026-12-07T03:29")).is_ok());

        // Ended early, half a minute after the time the form can show.
        let mut stored = MaintenanceWindow {
            id: MaintenanceId(1),
            account: AccountId(1),
            title: "Upgrade".into(),
            description: String::new(),
            starts_at: at("2026-12-07T02:00"),
            ends_at: at("2026-12-07T03:30:30"),
            monitors: vec![],
            start_notified: true,
            created_at: Timestamp::EPOCH,
            updated_at: Timestamp::EPOCH,
        };
        let later = at("2027-01-01T00:00");
        let kept = form.input(Some(&stored), later).unwrap();
        assert_eq!(kept.ends_at, stored.ends_at);
        stored.ends_at = at("2026-12-07T04:00");
        assert!(form.input(Some(&stored), later).is_err());
    }

    #[test]
    fn posted_fields_are_read() {
        let mut form = form();
        form.read(vec![
            ("title".into(), "Patch".into()),
            ("monitor".into(), "2".into()),
            ("monitor".into(), "junk".into()),
        ]);
        assert_eq!(form.title, "Patch");
        assert!(!form.monitors[0].checked && form.monitors[1].checked);
    }
}

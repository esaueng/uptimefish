//! Managing status pages: slug, title, description, publishing, a custom
//! hostname and the ordered list of monitors with their display names.

use std::collections::HashMap;

use askama::Template;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use uptimefish_api::ApiError;
use uptimefish_api::actions::{self, PageInput, PageMonitor, PageSection};
use uptimefish_core::MonitorId;
use uptimefish_storage::{
    BarWindow, MAX_NAME_BYTES, MAX_PAGE_SECTIONS, MonitorRecord, PageLook, StatusPage,
    StatusPageId, StatusPageSection,
};

use super::dashboard::in_maintenance;
use super::monitors::path_id;
use super::{Confirm, StatusView, UNSEARCHED, html, html_with};
use crate::auth::{SignedIn, see_other};
use crate::error::{WebError, sentence};
use crate::forms::FieldErrors;
use crate::layout::Layout;
use crate::notice::Notice;
use crate::state::WebState;

/// A status page in the list.
pub(crate) struct PageRow {
    pub id: u64,
    pub title: String,
    pub slug: String,
    pub published: bool,
    pub custom_hostname: Option<String>,
    /// What to open or copy: the page at its own hostname if it has one,
    /// otherwise its path here.
    pub address: String,
    /// The address as the list shows it.
    pub shown: String,
    pub monitors: usize,
    pub state: PageState,
}

/// How a page's monitors are doing, in words and with a colour.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PageState {
    pub class: &'static str,
    pub words: String,
}

impl PageState {
    /// The worst news first, from each monitor's status class.
    fn of(monitors: &[&'static str]) -> Self {
        let count = |class| monitors.iter().filter(|other| **other == class).count();
        let all = |class| count(class) == monitors.len();
        let (class, words) = if monitors.is_empty() {
            ("paused", "No monitors yet".to_owned())
        } else if count("down") > 0 {
            ("down", format!("{} down", count("down")))
        } else if count("maint") > 0 {
            ("maint", format!("{} in maintenance", count("maint")))
        } else if all("paused") {
            ("paused", "All paused".to_owned())
        } else if count("up") == 0 {
            ("pending", "Not checked yet".to_owned())
        } else if count("pending") > 0 {
            // As visitors see it: not all well until each was checked.
            ("pending", format!("{} not checked yet", count("pending")))
        } else {
            ("up", "All up".to_owned())
        };
        Self { class, words }
    }
}

/// One of the account's monitors in the form, listed on the page or not.
pub(crate) struct MonitorChoice {
    pub id: u64,
    pub name: String,
    pub listed: bool,
    /// The section it is in, counted from 1.
    pub section: usize,
    pub position: String,
    pub display_name: String,
}

/// A section in the form. An empty name shows no heading.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SectionChoice {
    pub name: String,
}

/// The error for a posted look that is neither plain nor fish.
const BAD_LOOK: &str = "Choose Basic or Uptime Fish.";

/// The error for posted uptime bars that are neither `24h` nor `90d`.
const BAD_BAR_WINDOW: &str = "Choose the last 24 hours or the last 90 days.";

/// The page form's fields.
pub(crate) struct PageForm {
    pub slug: String,
    pub title: String,
    pub description: String,
    pub published: bool,
    pub custom_hostname: String,
    /// `24h` or `90d`.
    pub bar_window: &'static str,
    /// `plain` or `fish`.
    pub look: &'static str,
    pub subscriptions_enabled: bool,
    /// Lay the account's theme pack over the fish look.
    pub use_theme: bool,
    pub sections: Vec<SectionChoice>,
    pub monitors: Vec<MonitorChoice>,
    /// A `listed_{id}` field named a monitor not on the form: deleted
    /// since, or another account's.
    pub unknown: bool,
    /// The posted `look` was neither `plain` nor `fish`; `look` keeps the
    /// page's.
    pub bad_look: bool,
    /// The posted `bar_window` was neither `24h` nor `90d`; `bar_window`
    /// keeps the page's.
    pub bad_bar_window: bool,
}

#[derive(Template)]
#[template(path = "status_pages.html")]
struct ListPage {
    layout: Layout,
    pages: Vec<PageRow>,
}

impl ListPage {
    fn searched(&self) -> bool {
        self.pages.len() > UNSEARCHED
    }
}

#[derive(Template)]
#[template(path = "status_page_form.html")]
struct FormPage {
    layout: Layout,
    form: PageForm,
    errors: FieldErrors,
    action: String,
    /// Whether the server can send email, which subscriptions need.
    email: bool,
}

impl FormPage {
    fn searched(&self) -> bool {
        self.form.monitors.len() > UNSEARCHED
    }
}

/// A change to the form's layout that re-shows it instead of saving: a
/// submit button named `op`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Op {
    AddSection,
    Up(usize),
    Down(usize),
    Remove(usize),
}

impl Op {
    fn parse(value: &str) -> Option<Self> {
        if value == "add" {
            return Some(Self::AddSection);
        }
        let (op, n) = value.split_once(':')?;
        let n: usize = n.parse().ok()?;
        match op {
            "up" => Some(Self::Up(n)),
            "down" => Some(Self::Down(n)),
            "remove" => Some(Self::Remove(n)),
            _ => None,
        }
    }
}

impl PageForm {
    /// The form for `page` (or a new one), offering every monitor.
    fn new(
        page: Option<&StatusPage>,
        sections: &[StatusPageSection],
        monitors: &[MonitorRecord],
    ) -> Self {
        // Each listed monitor's section, page-wide position and name.
        let mut entries: HashMap<MonitorId, (usize, usize, Option<&str>)> = HashMap::new();
        let mut position = 0;
        for (s, section) in sections.iter().enumerate() {
            for entry in &section.monitors {
                position += 1;
                entries.insert(
                    entry.monitor,
                    (s + 1, position, entry.display_name.as_deref()),
                );
            }
        }
        let mut choices: Vec<MonitorChoice> = monitors
            .iter()
            .map(|record| {
                let entry = entries.get(&record.monitor.id);
                MonitorChoice {
                    id: record.monitor.id.get(),
                    name: record.monitor.name.clone(),
                    listed: entry.is_some(),
                    section: entry.map_or(1, |(section, _, _)| *section),
                    position: entry
                        .map(|(_, position, _)| position.to_string())
                        .unwrap_or_default(),
                    display_name: entry
                        .and_then(|(_, _, name)| *name)
                        .unwrap_or_default()
                        .to_owned(),
                }
            })
            .collect();
        // Listed monitors first, in page order.
        choices.sort_by_key(|choice| {
            entries
                .get(&MonitorId(choice.id))
                .map_or(usize::MAX, |(_, position, _)| *position)
        });
        let mut sections: Vec<SectionChoice> = sections
            .iter()
            .map(|section| SectionChoice {
                name: section.name.clone(),
            })
            .collect();
        if sections.is_empty() {
            sections.push(SectionChoice::default());
        }
        match page {
            Some(page) => Self {
                slug: page.slug.clone(),
                title: page.title.clone(),
                description: page.description.clone(),
                published: page.published,
                custom_hostname: page.custom_hostname.clone().unwrap_or_default(),
                bar_window: page.bar_window.as_str(),
                look: page.look.as_str(),
                subscriptions_enabled: page.subscriptions_enabled,
                use_theme: page.use_theme,
                sections,
                monitors: choices,
                unknown: false,
                bad_look: false,
                bad_bar_window: false,
            },
            None => Self {
                slug: String::new(),
                title: String::new(),
                description: String::new(),
                published: false,
                custom_hostname: String::new(),
                bar_window: BarWindow::default().as_str(),
                look: PageLook::default().as_str(),
                subscriptions_enabled: false,
                use_theme: false,
                sections,
                monitors: choices,
                unknown: false,
                bad_look: false,
                bad_bar_window: false,
            },
        }
    }

    /// Reads posted fields over the choices: `slug`, `title`,
    /// `description`, `published`, `custom_hostname`, `bar_window`,
    /// `look`, `subscriptions_enabled`, `use_theme`, `section_name_{n}` for each section from 1,
    /// and per monitor `listed_{id}`, `section_{id}`, `position_{id}` and
    /// `display_name_{id}`. Returns the `op` button pressed, if any.
    fn read(&mut self, fields: Vec<(String, String)>) -> Option<Op> {
        self.published = false;
        self.subscriptions_enabled = false;
        self.use_theme = false;
        self.unknown = false;
        self.bad_look = false;
        self.bad_bar_window = false;
        for choice in &mut self.monitors {
            choice.listed = false;
        }
        let by_id: HashMap<u64, usize> = self
            .monitors
            .iter()
            .enumerate()
            .map(|(i, choice)| (choice.id, i))
            .collect();
        let mut names: Vec<(usize, String)> = Vec::new();
        let mut op = None;
        for (name, value) in fields {
            match name.as_str() {
                "slug" => self.slug = value.trim().to_owned(),
                "title" => self.title = value,
                "description" => self.description = value,
                "published" => self.published = !value.is_empty(),
                "custom_hostname" => self.custom_hostname = value.trim().to_owned(),
                "bar_window" => match value.parse::<BarWindow>() {
                    Ok(window) => self.bar_window = window.as_str(),
                    Err(_) => self.bad_bar_window = true,
                },
                "look" => match value.parse::<PageLook>() {
                    Ok(look) => self.look = look.as_str(),
                    Err(_) => self.bad_look = true,
                },
                "subscriptions_enabled" => self.subscriptions_enabled = !value.is_empty(),
                "use_theme" => self.use_theme = !value.is_empty(),
                "op" => op = Op::parse(&value),
                _ => {
                    if let Some(n) = name.strip_prefix("section_name_") {
                        if let Ok(n) = n.parse::<usize>()
                            && (1..=MAX_PAGE_SECTIONS).contains(&n)
                        {
                            names.push((n, value));
                        }
                        continue;
                    }
                    let Some((field, id)) = name.rsplit_once('_') else {
                        continue;
                    };
                    let Some(&index) = id.parse::<u64>().ok().and_then(|id| by_id.get(&id)) else {
                        if field == "listed" && !value.is_empty() {
                            self.unknown = true;
                        }
                        continue;
                    };
                    let choice = &mut self.monitors[index];
                    match field {
                        "listed" => choice.listed = !value.is_empty(),
                        "section" => choice.section = value.parse().unwrap_or(1),
                        "position" => choice.position = value.trim().to_owned(),
                        "display_name" => choice.display_name = value,
                        _ => {}
                    }
                }
            }
        }
        // Sections are numbered from 1 with no gaps; a form that skips one
        // keeps the ones it sent, in order.
        names.sort_by_key(|(n, _)| *n);
        names.dedup_by_key(|(n, _)| *n);
        if !names.is_empty() {
            let renumber: HashMap<usize, usize> = names
                .iter()
                .enumerate()
                .map(|(i, (n, _))| (*n, i + 1))
                .collect();
            self.sections = names
                .into_iter()
                .map(|(_, name)| SectionChoice { name })
                .collect();
            for choice in &mut self.monitors {
                choice.section = renumber.get(&choice.section).copied().unwrap_or(1);
            }
        }
        op
    }

    /// Errors to show with a layout change, which saves nothing: a listed
    /// monitor that is gone, so it is not dropped unnoticed.
    fn layout_errors(&self) -> FieldErrors {
        let mut errors = FieldErrors::default();
        if self.bad_look {
            errors.add("look", BAD_LOOK);
        }
        if self.bad_bar_window {
            errors.add("bar_window", BAD_BAR_WINDOW);
        }
        if self.unknown {
            errors.add(
                "monitors",
                "A listed monitor no longer exists, so it is not listed any more.",
            );
        }
        errors
    }

    /// Applies a layout change.
    fn apply(&mut self, op: Op) {
        let count = self.sections.len();
        let swap = |form: &mut Self, a: usize, b: usize| {
            form.sections.swap(a - 1, b - 1);
            for choice in &mut form.monitors {
                if choice.section == a {
                    choice.section = b;
                } else if choice.section == b {
                    choice.section = a;
                }
            }
        };
        match op {
            Op::AddSection if count < MAX_PAGE_SECTIONS => {
                self.sections.push(SectionChoice {
                    name: format!("Section {}", count + 1),
                });
            }
            Op::Up(n) if (2..=count).contains(&n) => swap(self, n - 1, n),
            Op::Down(n) if (1..count).contains(&n) => swap(self, n, n + 1),
            Op::Remove(n) if count > 1 && (1..=count).contains(&n) => {
                self.sections.remove(n - 1);
                // Its monitors join the section before it (or the new first).
                for choice in &mut self.monitors {
                    if choice.section == n {
                        choice.section = n.saturating_sub(1).max(1);
                    } else if choice.section > n {
                        choice.section -= 1;
                    }
                }
            }
            _ => {}
        }
    }

    /// The API's input: each section's listed monitors ordered by
    /// position, then by their order in the form.
    fn input(&self) -> Result<PageInput, FieldErrors> {
        let mut errors = FieldErrors::default();
        if self.bad_look {
            errors.add("look", BAD_LOOK);
        }
        if self.bad_bar_window {
            errors.add("bar_window", BAD_BAR_WINDOW);
        }
        if self.unknown {
            errors.add(
                "monitors",
                "A listed monitor no longer exists. Check the list and save again.",
            );
        }
        if self
            .sections
            .iter()
            .any(|section| section.name.trim().len() > MAX_NAME_BYTES)
        {
            errors.add("sections", "A section name is too long.");
        }
        let mut listed: Vec<(usize, u32, usize, PageMonitor)> = Vec::new();
        for (i, choice) in self.monitors.iter().enumerate() {
            if !choice.listed {
                continue;
            }
            let position = if choice.position.is_empty() {
                u32::MAX
            } else if let Ok(position) = choice.position.parse() {
                position
            } else {
                errors.add(
                    "monitors",
                    format!("The position of {} must be a whole number.", choice.name),
                );
                continue;
            };
            let display_name = choice.display_name.trim();
            if display_name.len() > MAX_NAME_BYTES {
                errors.add(
                    "monitors",
                    format!("The display name of {} is too long.", choice.name),
                );
                continue;
            }
            listed.push((
                choice.section.clamp(1, self.sections.len().max(1)),
                position,
                i,
                PageMonitor {
                    monitor: MonitorId(choice.id),
                    display_name: (!display_name.is_empty()).then(|| display_name.to_owned()),
                },
            ));
        }
        if !errors.is_empty() {
            return Err(errors);
        }
        listed.sort_by_key(|(section, position, i, _)| (*section, *position, *i));
        let mut sections: Vec<PageSection> = self
            .sections
            .iter()
            .map(|section| PageSection {
                name: section.name.trim().to_owned(),
                monitors: Vec::new(),
            })
            .collect();
        for (section, _, _, entry) in listed {
            sections[section - 1].monitors.push(entry);
        }
        Ok(PageInput {
            slug: self.slug.clone(),
            title: self.title.clone(),
            description: self.description.clone(),
            published: self.published,
            custom_hostname: Some(self.custom_hostname.clone()),
            monitors: Vec::new(),
            sections: Some(sections),
            bar_window: self.bar_window.parse().ok(),
            look: self.look.parse().ok(),
            subscriptions_enabled: Some(self.subscriptions_enabled),
            use_theme: Some(self.use_theme),
        })
    }
}

/// `GET /status-pages`.
pub(crate) async fn list(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    let storage = state.api().storage();
    let account = user.account();
    let states = super::states(storage.as_ref(), account).await?;
    let maintenance = in_maintenance(&state, account, state.api().now()).await?;
    let classes: HashMap<MonitorId, &'static str> = storage
        .monitors(account)
        .await?
        .iter()
        .map(|record| {
            let id = record.monitor.id;
            let class = if maintenance.contains(&id) && !record.monitor.paused {
                StatusView::MAINTENANCE.class
            } else {
                StatusView::of(super::status_of(record, states.get(&id))).class
            };
            (id, class)
        })
        .collect();
    let scheme = if state.api().config().is_https() {
        "https"
    } else {
        "http"
    };
    let mut pages = Vec::new();
    for page in storage.status_pages(account).await? {
        let listed: Vec<&'static str> = storage
            .status_page_monitors(account, page.id)
            .await?
            .iter()
            .filter_map(|listed| classes.get(&listed.monitor).copied())
            .collect();
        let path = format!("/status/{}", page.slug);
        let (address, shown) = match &page.custom_hostname {
            Some(host) => (format!("{scheme}://{host}/"), host.clone()),
            None => (path.clone(), path),
        };
        pages.push(PageRow {
            id: page.id.get(),
            title: page.title,
            slug: page.slug,
            published: page.published,
            custom_hostname: page.custom_hostname,
            address,
            shown,
            monitors: listed.len(),
            state: PageState::of(&listed),
        });
    }
    html(&ListPage {
        layout: Layout::signed_in("Status pages", "status-pages", &user),
        pages,
    })
}

/// `GET /status-pages/new`.
pub(crate) async fn new_form(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let monitors = state.api().storage().monitors(user.account()).await?;
    html(&FormPage {
        layout: Layout::signed_in("New status page", "status-pages", &user),
        form: PageForm::new(None, &[], &monitors),
        errors: FieldErrors::default(),
        action: "/status-pages".to_owned(),
        email: state.api().dispatcher().email_configured(),
    })
}

/// `POST /status-pages`.
pub(crate) async fn create(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Form(fields): Form<Vec<(String, String)>>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let monitors = state.api().storage().monitors(user.account()).await?;
    let mut form = PageForm::new(None, &[], &monitors);
    let page = |form, errors| FormPage {
        layout: Layout::signed_in("New status page", "status-pages", &user),
        form,
        errors,
        action: "/status-pages".to_owned(),
        email: state.api().dispatcher().email_configured(),
    };
    if let Some(op) = form.read(fields) {
        form.apply(op);
        let errors = form.layout_errors();
        return Ok(in_place(html(&page(form, errors))?));
    }
    let saved = match form.input() {
        Ok(input) => outcome(actions::create_status_page(state.api(), &user, input).await)?,
        Err(errors) => Err(errors),
    };
    match saved {
        Ok(()) => Ok(saved_notice(&state, &headers, form.published)),
        Err(errors) => html_with(StatusCode::UNPROCESSABLE_ENTITY, &page(form, errors)),
    }
}

/// The form again after one of its section buttons, scrolled where it was.
fn in_place(mut response: Response) -> Response {
    response.headers_mut().insert(
        "hx-reswap",
        axum::http::HeaderValue::from_static("innerHTML show:none"),
    );
    response
}

/// Back to the list, which says the page is saved and who can see it.
fn saved_notice(state: &WebState, headers: &HeaderMap, published: bool) -> Response {
    let what = if published {
        "Status page saved."
    } else {
        "Status page saved as a draft. Visitors cannot see it until you publish it."
    };
    Notice::good(what).waiting(state, see_other(headers, "/status-pages"))
}

/// Whether a save worked, with the API's refusal as a form error.
fn outcome(result: Result<StatusPage, ApiError>) -> Result<Result<(), FieldErrors>, WebError> {
    match result {
        Ok(_) => Ok(Ok(())),
        Err(error)
            if matches!(
                error.status(),
                StatusCode::UNPROCESSABLE_ENTITY | StatusCode::CONFLICT
            ) =>
        {
            Ok(Err(FieldErrors::form(sentence(error.message()))))
        }
        Err(error) => Err(error.into()),
    }
}

/// `GET /status-pages/{id}/edit`.
pub(crate) async fn edit_form(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let id = StatusPageId(path_id(&id)?);
    let storage = state.api().storage();
    let page = storage.status_page(user.account(), id).await?;
    let sections = storage.status_page_sections(user.account(), id).await?;
    let monitors = storage.monitors(user.account()).await?;
    html(&FormPage {
        layout: Layout::signed_in(format!("Edit {}", page.title), "status-pages", &user),
        form: PageForm::new(Some(&page), &sections, &monitors),
        errors: FieldErrors::default(),
        action: format!("/status-pages/{}", id.get()),
        email: state.api().dispatcher().email_configured(),
    })
}

/// `POST /status-pages/{id}`.
pub(crate) async fn update(
    State(state): State<WebState>,
    user: SignedIn,
    headers: HeaderMap,
    Path(id): Path<String>,
    Form(fields): Form<Vec<(String, String)>>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let id = StatusPageId(path_id(&id)?);
    let storage = state.api().storage();
    let page = storage.status_page(user.account(), id).await?;
    let monitors = storage.monitors(user.account()).await?;
    let mut form = PageForm::new(Some(&page), &[], &monitors);
    let shown = |form, errors| FormPage {
        layout: Layout::signed_in(format!("Edit {}", page.title), "status-pages", &user),
        form,
        errors,
        action: format!("/status-pages/{}", id.get()),
        email: state.api().dispatcher().email_configured(),
    };
    if let Some(op) = form.read(fields) {
        form.apply(op);
        let errors = form.layout_errors();
        return Ok(in_place(html(&shown(form, errors))?));
    }
    let saved = match form.input() {
        Ok(input) => outcome(actions::update_status_page(state.api(), &user, id, input).await)?,
        Err(errors) => Err(errors),
    };
    match saved {
        Ok(()) => Ok(saved_notice(&state, &headers, form.published)),
        Err(errors) => html_with(StatusCode::UNPROCESSABLE_ENTITY, &shown(form, errors)),
    }
}

/// `GET /status-pages/{id}/delete`.
pub(crate) async fn confirm_delete(
    State(state): State<WebState>,
    user: SignedIn,
    Path(id): Path<String>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let id = path_id(&id)?;
    let page = state
        .api()
        .storage()
        .status_page(user.account(), StatusPageId(id))
        .await?;
    html(&Confirm {
        layout: Layout::signed_in(format!("Delete {}?", page.title), "status-pages", &user),
        message: format!(
            "The page “{}” stops being available at /status/{}. Its monitors are not changed.",
            page.title, page.slug
        ),
        action: format!("/status-pages/{id}/delete"),
        button: "Delete status page",
        cancel: "/status-pages".to_owned(),
    })
}

/// `POST /status-pages/{id}/delete`.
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
        .delete_status_page(user.account(), StatusPageId(id))
        .await?;
    let back = see_other(&headers, "/status-pages");
    Ok(Notice::good("Status page deleted.").waiting(&state, back))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_says_its_worst_news() {
        let words = |classes: &[&'static str]| PageState::of(classes).words;
        assert_eq!(words(&[]), "No monitors yet");
        assert_eq!(words(&["up", "down", "maint", "down"]), "2 down");
        assert_eq!(words(&["up", "maint", "paused"]), "1 in maintenance");
        assert_eq!(words(&["paused", "paused"]), "All paused");
        assert_eq!(words(&["pending", "paused"]), "Not checked yet");
        assert_eq!(words(&["up", "paused", "pending"]), "1 not checked yet");
        assert_eq!(words(&["up", "paused"]), "All up");
    }

    fn choice(id: u64) -> MonitorChoice {
        MonitorChoice {
            id,
            name: format!("m{id}"),
            listed: false,
            section: 1,
            position: String::new(),
            display_name: String::new(),
        }
    }

    fn form() -> PageForm {
        let mut form = PageForm::new(None, &[], &[]);
        form.monitors = vec![choice(1), choice(2), choice(3)];
        form
    }

    fn fields(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn reads_an_ordered_monitor_list() {
        let mut form = form();
        let op = form.read(fields(&[
            ("slug", "acme"),
            ("title", "Acme"),
            ("published", "on"),
            ("bar_window", "90d"),
            ("look", "fish"),
            ("listed_1", "on"),
            ("position_1", "2"),
            ("listed_3", "on"),
            ("position_3", "1"),
            ("display_name_3", " API "),
            ("position_2", "1"),
            ("section_99", "1"),
        ]));
        assert_eq!(op, None);
        let input = form.input().unwrap();
        assert!(input.published);
        assert_eq!(input.bar_window, Some(BarWindow::Days90));
        assert_eq!(input.look, Some(PageLook::Fish));
        assert_eq!(input.subscriptions_enabled, Some(false));
        let sections = input.sections.unwrap();
        assert_eq!(sections.len(), 1);
        let order: Vec<_> = sections[0]
            .monitors
            .iter()
            .map(|m| (m.monitor.get(), m.display_name.clone()))
            .collect();
        assert_eq!(order, vec![(3, Some("API".to_owned())), (1, None)]);

        form.monitors[0].position = "first".into();
        assert!(form.input().unwrap_err().has("monitors"));
    }

    #[test]
    fn unknown_or_oversized_entries_are_field_errors() {
        let mut unknown = form();
        unknown.read(fields(&[
            ("slug", "acme"),
            ("title", "Acme"),
            ("listed_99", "on"),
        ]));
        assert!(unknown.input().unwrap_err().get("monitors").is_some());
        let long = "x".repeat(201);
        let mut form = form();
        form.read(fields(&[
            ("slug", "acme"),
            ("title", "Acme"),
            ("section_name_1", &long),
            ("listed_1", "on"),
            ("display_name_1", &long),
        ]));
        let errors = form.input().unwrap_err();
        assert!(errors.get("sections").is_some());
        assert!(errors.get("monitors").is_some());
    }

    #[test]
    fn an_unknown_look_is_a_field_error() {
        let mut form = form();
        form.look = "fish";
        form.read(fields(&[
            ("slug", "acme"),
            ("title", "Acme"),
            ("look", "Fish"),
        ]));
        assert!(form.input().unwrap_err().get("look").is_some());
        // The form shows the page's look again, not plain.
        assert_eq!(form.look, "fish");
        // A layout button, which saves nothing, says so too.
        let op = form.read(fields(&[
            ("slug", "acme"),
            ("title", "Acme"),
            ("look", "Fish"),
            ("op", "add"),
        ]));
        assert!(op.is_some());
        assert!(form.layout_errors().get("look").is_some());
        form.read(fields(&[
            ("slug", "acme"),
            ("title", "Acme"),
            ("look", "plain"),
        ]));
        assert_eq!(form.input().unwrap().look, Some(PageLook::Plain));
    }

    #[test]
    fn monitors_go_in_their_sections() {
        let mut form = form();
        form.read(fields(&[
            ("section_name_1", "APIs"),
            ("section_name_2", " Websites "),
            ("listed_1", "on"),
            ("section_1", "2"),
            ("listed_2", "on"),
            ("section_2", "1"),
            ("listed_3", "on"),
            ("section_3", "7"),
            ("subscriptions_enabled", "on"),
        ]));
        let input = form.input().unwrap();
        assert_eq!(input.subscriptions_enabled, Some(true));
        let sections: Vec<(String, Vec<u64>)> = input
            .sections
            .unwrap()
            .into_iter()
            .map(|s| (s.name, s.monitors.iter().map(|m| m.monitor.get()).collect()))
            .collect();
        // An unknown section number puts the monitor in the first section.
        assert_eq!(
            sections,
            vec![
                ("APIs".to_owned(), vec![2, 3]),
                ("Websites".to_owned(), vec![1])
            ]
        );
    }

    #[test]
    fn layout_buttons_move_and_remove_sections() {
        let mut form = form();
        let op = form.read(fields(&[
            ("section_name_1", "A"),
            ("section_name_2", "B"),
            ("listed_1", "on"),
            ("section_1", "1"),
            ("listed_2", "on"),
            ("section_2", "2"),
            ("op", "up:2"),
        ]));
        assert_eq!(op, Some(Op::Up(2)));
        form.apply(op.unwrap());
        let names: Vec<&str> = form.sections.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["B", "A"]);
        assert_eq!((form.monitors[0].section, form.monitors[1].section), (2, 1));

        form.apply(Op::Remove(1));
        assert_eq!(form.sections.len(), 1);
        assert!(form.monitors.iter().all(|m| m.section == 1));
        // The last section stays.
        form.apply(Op::Remove(1));
        assert_eq!(form.sections.len(), 1);
        form.apply(Op::AddSection);
        assert_eq!(form.sections[1].name, "Section 2");
        // Out of range does nothing.
        form.apply(Op::Down(2));
        form.apply(Op::Up(1));
        assert_eq!(form.sections.len(), 2);
        assert_eq!(Op::parse("up:x"), None);
        assert_eq!(Op::parse("sideways:1"), None);
    }
}

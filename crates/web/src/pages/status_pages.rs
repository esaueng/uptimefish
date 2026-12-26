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
    BarWindow, MAX_DESCRIPTION_BYTES, MAX_NAME_BYTES, MAX_PAGE_SECTIONS, MonitorRecord, StatusPage,
    StatusPageId, StatusPageSection, is_valid_slug, normalize_hostname,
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
    /// The address to share: the page's own hostname if it has one.
    pub url: String,
    pub state: PageState,
    /// What its uptime bars cover.
    pub bars: &'static str,
    pub subscriptions: bool,
}

/// How a page's monitors are doing: a glyph's class and the words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PageState {
    pub class: &'static str,
    pub words: String,
}

impl PageState {
    /// The worst news first, from each monitor's status class.
    fn of(monitors: &[&'static str]) -> Self {
        let all = monitors.len();
        let count = |class| monitors.iter().filter(|other| **other == class).count();
        // "Its monitor is down", "2 of 5 monitors down", "All 5 monitors down".
        let some = |n: usize, what: &str| match (all, n) {
            (1, _) => format!("Its monitor is {what}"),
            (_, n) if n == all => format!("All {all} monitors {what}"),
            (_, n) => format!("{n} of {all} monitors {what}"),
        };
        let (class, words) = if all == 0 {
            ("paused", "No monitors on it yet".to_owned())
        } else if count("down") > 0 {
            ("down", some(count("down"), "down"))
        } else if count("maint") > 0 {
            ("maint", some(count("maint"), "in maintenance"))
        } else if count("paused") == all {
            ("paused", some(all, "paused"))
        } else if count("pending") > 0 {
            ("pending", some(count("pending"), "not checked yet"))
        } else {
            ("up", some(count("up"), "up"))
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

impl MonitorChoice {
    /// Its place on the page, last when none is given. `None` if that is
    /// not a whole number.
    fn order(&self) -> Option<u32> {
        if self.position.is_empty() {
            Some(u32::MAX)
        } else {
            self.position.parse().ok()
        }
    }

    fn wrong_order(&self) -> bool {
        self.listed && self.order().is_none()
    }

    fn name_too_long(&self) -> bool {
        self.listed && self.display_name.trim().len() > MAX_NAME_BYTES
    }
}

/// A section in the form. An empty name shows no heading.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SectionChoice {
    pub name: String,
}

impl SectionChoice {
    fn too_long(&self) -> bool {
        self.name.trim().len() > MAX_NAME_BYTES
    }
}

/// `API`, `API and Web`, `API, Web and Mail`.
fn and(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [name] => name.clone(),
        [first @ .., last] => format!("{} and {last}", first.join(", ")),
    }
}

/// The error for posted uptime bars that are neither `24h` nor `90d`.
const BAD_BAR_WINDOW: &str = "Choose the last 24 hours or the last 90 days.";

/// The page form's fields.
pub(crate) struct PageForm {
    pub slug: String,
    /// The address was typed, not made from the title by `quickfill.js`,
    /// which sends this along to know it when the form is shown again.
    pub slug_typed: bool,
    pub title: String,
    pub description: String,
    pub published: bool,
    pub custom_hostname: String,
    /// `24h` or `90d`.
    pub bar_window: &'static str,
    pub subscriptions_enabled: bool,
    /// Lay the account's theme pack over the page.
    pub use_theme: bool,
    pub sections: Vec<SectionChoice>,
    pub monitors: Vec<MonitorChoice>,
    /// A `listed_{id}` field named a monitor not on the form: deleted
    /// since, or another account's.
    pub unknown: bool,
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
    /// What comes before the slug in the page's address.
    base: String,
    /// The page itself, when it is published.
    view: Option<String>,
}

impl FormPage {
    fn searched(&self) -> bool {
        self.form.monitors.len() > UNSEARCHED
    }

    /// Whether the page is still to be made. Until then its address can
    /// follow its title.
    fn is_new(&self) -> bool {
        self.action == NEW
    }

    /// The look and extras in brief, shown while they are folded away.
    fn options_brief(&self) -> String {
        let bars = if self.form.bar_window == "24h" {
            "24-hour bars"
        } else {
            "90-day bars"
        };
        let mut parts = vec![bars];
        if self.form.use_theme {
            parts.push("your theme");
        }
        if self.form.subscriptions_enabled {
            parts.push("email updates");
        }
        if !self.form.custom_hostname.is_empty() {
            parts.push("own domain");
        }
        parts.join(", ")
    }

    /// Whether something in the folded options needs fixing.
    fn options_wrong(&self) -> bool {
        self.errors.has("bar_window") || self.errors.has("custom_hostname")
    }
}

/// Where a new page's form goes.
const NEW: &str = "/status-pages";

/// Where status pages are: `https://uptime.example/status/`.
fn base(state: &WebState) -> String {
    let url = state.api().config().base_url.as_str();
    format!("{}/status/", url.trim_end_matches('/'))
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
                slug_typed: false,
                title: page.title.clone(),
                description: page.description.clone(),
                published: page.published,
                custom_hostname: page.custom_hostname.clone().unwrap_or_default(),
                bar_window: page.bar_window.as_str(),
                subscriptions_enabled: page.subscriptions_enabled,
                use_theme: page.use_theme,
                sections,
                monitors: choices,
                unknown: false,
                bad_bar_window: false,
            },
            None => Self {
                slug: String::new(),
                slug_typed: false,
                title: String::new(),
                description: String::new(),
                published: false,
                custom_hostname: String::new(),
                bar_window: BarWindow::default().as_str(),
                subscriptions_enabled: false,
                use_theme: false,
                sections,
                monitors: choices,
                unknown: false,
                bad_bar_window: false,
            },
        }
    }

    /// Reads posted fields over the choices: `slug`, `slug_typed`, `title`,
    /// `description`, `published`, `custom_hostname`, `bar_window`,
    /// `subscriptions_enabled`, `use_theme`, `section_name_{n}` for each
    /// section from 1, and per monitor `listed_{id}`, `section_{id}`,
    /// `position_{id}` and `display_name_{id}`. Returns the `op` button
    /// pressed, if any.
    fn read(&mut self, fields: Vec<(String, String)>) -> Option<Op> {
        self.published = false;
        self.subscriptions_enabled = false;
        self.use_theme = false;
        self.unknown = false;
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
                "slug_typed" => self.slug_typed = !value.is_empty(),
                "title" => self.title = value,
                "description" => self.description = value,
                "published" => self.published = !value.is_empty(),
                "custom_hostname" => self.custom_hostname = value.trim().to_owned(),
                "bar_window" => match value.parse::<BarWindow>() {
                    Ok(window) => self.bar_window = window.as_str(),
                    Err(_) => self.bad_bar_window = true,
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
        if self.bad_bar_window {
            errors.add("bar_window", BAD_BAR_WINDOW);
        }
        // Every one that needs a change, so none turns up on the next try.
        let which = |wrong: fn(&MonitorChoice) -> bool| -> Vec<String> {
            let wrong = self.monitors.iter().filter(|choice| wrong(choice));
            wrong.map(|choice| choice.name.clone()).collect()
        };
        let mut fixes = Vec::new();
        if self.unknown {
            fixes.push(
                "A listed monitor no longer exists. Check the list and save again.".to_owned(),
            );
        }
        let unordered = which(MonitorChoice::wrong_order);
        if !unordered.is_empty() {
            fixes.push(format!(
                "Order is a whole number, such as 1. Change it for {}.",
                and(&unordered)
            ));
        }
        let long = which(MonitorChoice::name_too_long);
        if !long.is_empty() {
            fixes.push(format!("Shorten the name on the page of {}.", and(&long)));
        }
        if !fixes.is_empty() {
            errors.add("monitors", fixes.join(" "));
        }
        let long: Vec<String> = (1..)
            .zip(&self.sections)
            .filter(|(_, section)| section.too_long())
            .map(|(n, _)| format!("section {n}"))
            .collect();
        if !long.is_empty() {
            errors.add("sections", format!("Shorten the name of {}.", and(&long)));
        }
        let mut listed: Vec<(usize, u32, usize, PageMonitor)> = Vec::new();
        for (i, choice) in self.monitors.iter().enumerate() {
            if !choice.listed {
                continue;
            }
            let display_name = choice.display_name.trim();
            listed.push((
                choice.section.clamp(1, self.sections.len().max(1)),
                choice.order().unwrap_or(u32::MAX),
                i,
                PageMonitor {
                    monitor: MonitorId(choice.id),
                    display_name: (!display_name.is_empty()).then(|| display_name.to_owned()),
                },
            ));
        }
        if self.title.trim().is_empty() {
            errors.add("title", "Give the page a title.");
        } else if self.title.trim().len() > MAX_NAME_BYTES {
            errors.add("title", "Shorten the title.");
        }
        if self.description.len() > MAX_DESCRIPTION_BYTES {
            errors.add("description", "Shorten the description.");
        }
        if !self.custom_hostname.is_empty() && normalize_hostname(&self.custom_hostname).is_err() {
            errors.add(
                "custom_hostname",
                "Enter only the domain, such as status.example.com.",
            );
        }
        if self.slug.is_empty() {
            errors.add("slug", "Give the page an address.");
        } else if !is_valid_slug(&self.slug) {
            errors.add(
                "slug",
                "Use up to 63 lowercase letters, digits and hyphens, with no hyphen at \
                 either end.",
            );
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
            look: Default::default(),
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
    let base = base(&state);
    let scheme = state.api().config().base_url.scheme();
    let mut pages = Vec::new();
    for page in storage.status_pages(account).await? {
        let listed: Vec<&'static str> = storage
            .status_page_monitors(account, page.id)
            .await?
            .iter()
            .filter_map(|entry| classes.get(&entry.monitor).copied())
            .collect();
        pages.push(PageRow {
            id: page.id.get(),
            url: match &page.custom_hostname {
                Some(host) => format!("{scheme}://{host}/"),
                None => format!("{base}{}", page.slug),
            },
            title: page.title,
            slug: page.slug,
            published: page.published,
            custom_hostname: page.custom_hostname,
            state: PageState::of(&listed),
            bars: match page.bar_window {
                BarWindow::Hours24 => "24-hour bars",
                BarWindow::Days90 => "90-day bars",
            },
            subscriptions: page.subscriptions_enabled,
        });
    }
    let layout = Layout::signed_in("Status pages", "status-pages", &user);
    html(&ListPage { layout, pages })
}

/// The form again after one of its section buttons, scrolled where it was.
fn in_place(mut response: Response) -> Response {
    response.headers_mut().insert(
        "hx-reswap",
        axum::http::HeaderValue::from_static("innerHTML show:none"),
    );
    response
}

/// Back to the list, which says who can see the page just saved.
fn saved_page(state: &WebState, headers: &HeaderMap, page: &StatusPage) -> Response {
    let saved = if page.published {
        Notice::good("Status page saved. Everyone can see it.")
            .link("Open the page", format!("/status/{}", page.slug))
    } else {
        Notice::good("Status page saved. Nobody can see it until you publish it.")
    };
    saved.waiting(state, see_other(headers, "/status-pages"))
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
        action: NEW.to_owned(),
        email: state.api().dispatcher().email_configured(),
        base: base(&state),
        view: None,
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
        action: NEW.to_owned(),
        email: state.api().dispatcher().email_configured(),
        base: base(&state),
        view: None,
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
        Ok(page) => Ok(saved_page(&state, &headers, &page)),
        Err(errors) => html_with(StatusCode::UNPROCESSABLE_ENTITY, &page(form, errors)),
    }
}

/// Whether a save worked, with the API's refusal beside the field it is
/// about, or over the form when it is about none.
fn outcome(
    result: Result<StatusPage, ApiError>,
) -> Result<Result<StatusPage, FieldErrors>, WebError> {
    match result {
        Ok(page) => Ok(Ok(page)),
        Err(error)
            if matches!(
                error.status(),
                StatusCode::UNPROCESSABLE_ENTITY | StatusCode::CONFLICT
            ) =>
        {
            let message = sentence(error.message());
            let (field, message) = match error.code() {
                "slug_taken" => (
                    "slug",
                    "Another status page already has this address.".to_owned(),
                ),
                "hostname_taken" => (
                    "custom_hostname",
                    "Another status page already uses this domain.".to_owned(),
                ),
                _ if message.contains("own hostname") => (
                    "custom_hostname",
                    "Uptime Fish itself is at this domain. Use another, such as \
                     status.example.com."
                        .to_owned(),
                ),
                _ if message.contains("hostname") => ("custom_hostname", message),
                _ => ("", message),
            };
            let mut errors = FieldErrors::default();
            errors.add(field, message);
            Ok(Err(errors))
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
        base: base(&state),
        view: page.published.then(|| format!("/status/{}", page.slug)),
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
        base: base(&state),
        view: page.published.then(|| format!("/status/{}", page.slug)),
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
        Ok(page) => Ok(saved_page(&state, &headers, &page)),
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
    Ok(Notice::good("Status page deleted.").waiting(&state, see_other(&headers, "/status-pages")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_says_its_worst_news() {
        let state = |classes: &[&'static str]| {
            let PageState { class, words } = PageState::of(classes);
            format!("{class}: {words}")
        };
        assert_eq!(state(&[]), "paused: No monitors on it yet");
        assert_eq!(state(&["down"]), "down: Its monitor is down");
        assert_eq!(
            state(&["up", "down", "maint", "down"]),
            "down: 2 of 4 monitors down"
        );
        assert_eq!(
            state(&["up", "maint", "paused"]),
            "maint: 1 of 3 monitors in maintenance"
        );
        assert_eq!(
            state(&["paused", "paused"]),
            "paused: All 2 monitors paused"
        );
        assert_eq!(
            state(&["pending", "paused"]),
            "pending: 1 of 2 monitors not checked yet"
        );
        assert_eq!(state(&["up", "paused"]), "up: 1 of 2 monitors up");
        assert_eq!(state(&["up", "up"]), "up: All 2 monitors up");
        assert_eq!(state(&["up"]), "up: Its monitor is up");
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
        form.monitors[2].position = "-1".into();
        assert_eq!(
            form.input().unwrap_err().get("monitors"),
            Some("Order is a whole number, such as 1. Change it for m1 and m3.")
        );
        // One that is not on the page needs no place on it.
        form.monitors[0].listed = false;
        form.monitors[2].listed = false;
        assert!(form.input().is_ok());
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
            ("description", &"x".repeat(5_001)),
            ("custom_hostname", "https://status.example.com/"),
            ("section_name_1", "Fine"),
            ("section_name_2", &long),
            ("listed_1", "on"),
            ("display_name_1", &long),
            ("position_1", "x"),
        ]));
        // All at once, each saying which one it is about.
        let errors = form.input().unwrap_err();
        assert_eq!(
            errors.get("sections"),
            Some("Shorten the name of section 2.")
        );
        assert_eq!(
            errors.get("monitors"),
            Some(
                "Order is a whole number, such as 1. Change it for m1. \
                 Shorten the name on the page of m1."
            )
        );
        assert!(errors.has("description") && errors.has("custom_hostname"));
    }

    #[test]
    fn monitors_go_in_their_sections() {
        let mut form = form();
        form.read(fields(&[
            ("slug", "acme"),
            ("title", "Acme"),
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

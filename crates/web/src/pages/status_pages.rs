//! Managing status pages: slug, title, description, publishing, a custom
//! hostname and the ordered list of monitors with their display names.

use std::collections::HashMap;

use askama::Template;
use axum::Form;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use uptimeworker_api::ApiError;
use uptimeworker_api::actions::{self, PageInput, PageMonitor};
use uptimeworker_core::MonitorId;
use uptimeworker_storage::{MonitorRecord, StatusPage, StatusPageId, StatusPageMonitor};

use super::monitors::path_id;
use super::{Confirm, html, html_with};
use crate::auth::{SignedIn, see_other};
use crate::error::{WebError, sentence};
use crate::forms::FieldErrors;
use crate::layout::Layout;
use crate::state::WebState;

/// A status page in the list.
pub(crate) struct PageRow {
    pub id: u64,
    pub title: String,
    pub slug: String,
    pub published: bool,
    pub custom_hostname: Option<String>,
    pub monitors: usize,
}

/// One of the account's monitors in the form, listed on the page or not.
pub(crate) struct MonitorChoice {
    pub id: u64,
    pub name: String,
    pub listed: bool,
    pub position: String,
    pub display_name: String,
}

/// The page form's fields.
#[derive(Default)]
pub(crate) struct PageForm {
    pub slug: String,
    pub title: String,
    pub description: String,
    pub published: bool,
    pub custom_hostname: String,
    pub monitors: Vec<MonitorChoice>,
}

#[derive(Template)]
#[template(path = "status_pages.html")]
struct ListPage {
    layout: Layout,
    pages: Vec<PageRow>,
}

#[derive(Template)]
#[template(path = "status_page_form.html")]
struct FormPage {
    layout: Layout,
    form: PageForm,
    errors: FieldErrors,
    action: String,
}

impl PageForm {
    /// The form for `page` (or a new one), offering every monitor.
    fn new(
        page: Option<&StatusPage>,
        listed: &[StatusPageMonitor],
        monitors: &[MonitorRecord],
    ) -> Self {
        let positions: HashMap<MonitorId, (usize, Option<&str>)> = listed
            .iter()
            .enumerate()
            .map(|(i, entry)| (entry.monitor, (i, entry.display_name.as_deref())))
            .collect();
        let mut choices: Vec<MonitorChoice> = monitors
            .iter()
            .map(|record| {
                let entry = positions.get(&record.monitor.id);
                MonitorChoice {
                    id: record.monitor.id.get(),
                    name: record.monitor.name.clone(),
                    listed: entry.is_some(),
                    position: entry.map(|(i, _)| (i + 1).to_string()).unwrap_or_default(),
                    display_name: entry
                        .and_then(|(_, name)| *name)
                        .unwrap_or_default()
                        .to_owned(),
                }
            })
            .collect();
        // Listed monitors first, in page order.
        choices.sort_by_key(|choice| {
            positions
                .get(&MonitorId(choice.id))
                .map_or(usize::MAX, |(i, _)| *i)
        });
        match page {
            Some(page) => Self {
                slug: page.slug.clone(),
                title: page.title.clone(),
                description: page.description.clone(),
                published: page.published,
                custom_hostname: page.custom_hostname.clone().unwrap_or_default(),
                monitors: choices,
            },
            None => Self {
                monitors: choices,
                ..Self::default()
            },
        }
    }

    /// Reads posted fields over the choices: `slug`, `title`, `description`,
    /// `published`, `custom_hostname`, and per monitor `listed_{id}`,
    /// `position_{id}` and `display_name_{id}`.
    fn read(&mut self, fields: Vec<(String, String)>) {
        self.published = false;
        for choice in &mut self.monitors {
            choice.listed = false;
        }
        let mut by_id: HashMap<u64, usize> = HashMap::new();
        for (i, choice) in self.monitors.iter().enumerate() {
            by_id.insert(choice.id, i);
        }
        for (name, value) in fields {
            match name.as_str() {
                "slug" => self.slug = value.trim().to_owned(),
                "title" => self.title = value,
                "description" => self.description = value,
                "published" => self.published = !value.is_empty(),
                "custom_hostname" => self.custom_hostname = value.trim().to_owned(),
                _ => {
                    let Some((field, id)) = name.rsplit_once('_') else {
                        continue;
                    };
                    let Some(&index) = id.parse::<u64>().ok().and_then(|id| by_id.get(&id)) else {
                        continue;
                    };
                    let choice = &mut self.monitors[index];
                    match field {
                        "listed" => choice.listed = !value.is_empty(),
                        "position" => choice.position = value.trim().to_owned(),
                        "display_name" => choice.display_name = value,
                        _ => {}
                    }
                }
            }
        }
    }

    /// The API's input: listed monitors ordered by position, then by their
    /// order in the form.
    fn input(&self) -> Result<PageInput, FieldErrors> {
        let mut errors = FieldErrors::default();
        let mut listed: Vec<(u32, usize, PageMonitor)> = Vec::new();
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
            listed.push((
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
        listed.sort_by_key(|(position, i, _)| (*position, *i));
        Ok(PageInput {
            slug: self.slug.clone(),
            title: self.title.clone(),
            description: self.description.clone(),
            published: self.published,
            custom_hostname: Some(self.custom_hostname.clone()),
            monitors: listed.into_iter().map(|(_, _, entry)| entry).collect(),
            sections: None,
            bar_window: None,
            subscriptions_enabled: None,
        })
    }
}

/// `GET /status-pages`.
pub(crate) async fn list(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    let storage = state.api().storage();
    let mut pages = Vec::new();
    for page in storage.status_pages(user.account()).await? {
        let monitors = storage
            .status_page_monitors(user.account(), page.id)
            .await?
            .len();
        pages.push(PageRow {
            id: page.id.get(),
            title: page.title,
            slug: page.slug,
            published: page.published,
            custom_hostname: page.custom_hostname,
            monitors,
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
    form.read(fields);
    let saved = match form.input() {
        Ok(input) => outcome(actions::create_status_page(state.api(), &user, input).await)?,
        Err(errors) => Err(errors),
    };
    match saved {
        Ok(()) => Ok(see_other(&headers, "/status-pages")),
        Err(errors) => html_with(
            StatusCode::UNPROCESSABLE_ENTITY,
            &FormPage {
                layout: Layout::signed_in("New status page", "status-pages", &user),
                form,
                errors,
                action: "/status-pages".to_owned(),
            },
        ),
    }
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
    let listed = storage.status_page_monitors(user.account(), id).await?;
    let monitors = storage.monitors(user.account()).await?;
    html(&FormPage {
        layout: Layout::signed_in(format!("Edit {}", page.title), "status-pages", &user),
        form: PageForm::new(Some(&page), &listed, &monitors),
        errors: FieldErrors::default(),
        action: format!("/status-pages/{}", id.get()),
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
    form.read(fields);
    let saved = match form.input() {
        Ok(input) => outcome(actions::update_status_page(state.api(), &user, id, input).await)?,
        Err(errors) => Err(errors),
    };
    match saved {
        Ok(()) => Ok(see_other(&headers, "/status-pages")),
        Err(errors) => html_with(
            StatusCode::UNPROCESSABLE_ENTITY,
            &FormPage {
                layout: Layout::signed_in(format!("Edit {}", page.title), "status-pages", &user),
                form,
                errors,
                action: format!("/status-pages/{}", id.get()),
            },
        ),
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
    Ok(see_other(&headers, "/status-pages"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice(id: u64) -> MonitorChoice {
        MonitorChoice {
            id,
            name: format!("m{id}"),
            listed: false,
            position: String::new(),
            display_name: String::new(),
        }
    }

    #[test]
    fn reads_an_ordered_monitor_list() {
        let mut form = PageForm {
            monitors: vec![choice(1), choice(2), choice(3)],
            ..PageForm::default()
        };
        let fields = [
            ("slug", "acme"),
            ("title", "Acme"),
            ("published", "on"),
            ("listed_1", "on"),
            ("position_1", "2"),
            ("listed_3", "on"),
            ("position_3", "1"),
            ("display_name_3", " API "),
            ("position_2", "1"),
            ("listed_99", "on"),
        ];
        form.read(
            fields
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        );
        let input = form.input().unwrap();
        assert!(input.published);
        let order: Vec<_> = input
            .monitors
            .iter()
            .map(|m| (m.monitor.get(), m.display_name.clone()))
            .collect();
        assert_eq!(order, vec![(3, Some("API".to_owned())), (1, None)]);

        form.monitors[0].position = "first".into();
        assert!(form.input().unwrap_err().has("monitors"));
    }
}

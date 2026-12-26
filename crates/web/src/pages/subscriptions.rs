//! Email subscriptions to status pages, for visitors: the sign-up form's
//! target and the pages the confirmation and unsubscribe links open.
//!
//! The work is the API's ([`actions::subscribe`], [`actions::confirm`] and
//! [`actions::unsubscribe`]): double opt-in, the same answer whatever the
//! address's state, rate limits and signed links. These routes use no
//! session, so they skip the dashboard's CSRF check, as the API's public
//! routes do; a link's token is its own credential.
//!
//! A link only shows a page with a button. Mail scanners open links to
//! check them, so a GET never confirms or unsubscribes; the button's POST
//! does. Mail clients unsubscribe in one click with the API's
//! `List-Unsubscribe-Post` endpoint instead.

use askama::Template;
use axum::extract::{Path, State};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode};
use axum::response::Response;
use uptimefish_api::ApiError;
use uptimefish_api::actions::{self, PageRef};
use uptimefish_api::auth::client_ip;
use uptimefish_notify::MAX_LINK_TOKEN_BYTES;
use uptimefish_storage::StatusPage;

use super::{html, html_with};
use crate::assets;
use crate::error::{WebError, sentence};
use crate::state::WebState;

/// A visitor-facing message page.
#[derive(Template)]
#[template(path = "subscription.html")]
struct Message {
    title: &'static str,
    message: String,
    /// A button that posts back to this page's URL.
    button: Option<&'static str>,
    /// Where to go next: the status page.
    back: Option<(String, String)>,
    /// Whether it says that something did not work.
    wrong: bool,
}

impl Message {
    fn asset(&self, name: &str) -> String {
        assets::url(name)
    }
}

/// Whether a POST to `path` is one of these sessionless routes, which skip
/// the CSRF check.
pub(crate) fn is_public_post(path: &str) -> bool {
    path == "/subscribe"
        || path.starts_with("/subscriptions/")
        || (path.starts_with("/status/") && path.ends_with("/subscribe"))
}

/// `POST /status/{slug}/subscribe`.
pub(crate) async fn subscribe_by_slug(
    State(state): State<WebState>,
    Path(slug): Path<String>,
    parts: Parts,
    body: axum::body::Bytes,
) -> Result<Response, WebError> {
    let page = state.api().storage().status_page_by_slug(&slug).await?;
    subscribe(&state, page, &parts, &body).await
}

/// `POST /subscribe` at a page's custom hostname.
pub(crate) async fn subscribe_by_hostname(
    State(state): State<WebState>,
    parts: Parts,
    body: axum::body::Bytes,
) -> Result<Response, WebError> {
    let Some(host) = super::dashboard::custom_host(&state, &parts.headers) else {
        return Err(WebError::not_found());
    };
    let page = state.api().storage().status_page_by_hostname(&host).await?;
    subscribe(&state, page, &parts, &body).await
}

async fn subscribe(
    state: &WebState,
    page: Option<StatusPage>,
    parts: &Parts,
    body: &[u8],
) -> Result<Response, WebError> {
    let page = page
        .filter(|page| page.published)
        .ok_or_else(WebError::not_found)?;
    let email = url::form_urlencoded::parse(body)
        .find(|(key, _)| key == "email")
        .map(|(_, value)| value.into_owned())
        .unwrap_or_default();
    let back = Some((page_path(state, &page, &parts.headers), page.title.clone()));
    let ip = client_ip(state.api().config(), &parts.headers, &parts.extensions);
    match actions::subscribe(state.api(), &page, &email, ip).await {
        Ok(()) => html(&Message {
            title: "Check your inbox",
            message: format!(
                "If {} can get email from us, a link to confirm the subscription is on its \
                 way. Nothing is sent until you follow it.",
                email.trim()
            ),
            button: None,
            back,
            wrong: false,
        }),
        Err(error) => refused(&error, back),
    }
}

/// Where the status page is, for a link back: its root at its own
/// hostname, otherwise `/status/{slug}`.
fn page_path(state: &WebState, page: &StatusPage, headers: &HeaderMap) -> String {
    match super::dashboard::custom_host(state, headers) {
        Some(host) if page.custom_hostname.as_deref() == Some(host.as_str()) => "/".to_owned(),
        _ => format!("/status/{}", page.slug),
    }
}

/// A page saying why the API said no, with its status.
fn refused(error: &ApiError, back: Option<(String, String)>) -> Result<Response, WebError> {
    let (title, message) = match error.code() {
        "invalid_link" => (
            "This link does not work",
            "It may have been used already, or copied incompletely.".to_owned(),
        ),
        "link_expired" => (
            "This link has expired",
            "Subscribe again on the status page for a new one.".to_owned(),
        ),
        "rate_limited" => (
            "Too many requests",
            "Please wait a little and try again.".to_owned(),
        ),
        "subscriptions_unavailable" => (
            "Email updates are not available",
            "This status page does not offer email updates.".to_owned(),
        ),
        "subscriptions_full" => (
            "Not taking new subscribers",
            "This status page is not taking new subscribers right now. Please try again later."
                .to_owned(),
        ),
        _ if error.status() == StatusCode::UNPROCESSABLE_ENTITY => {
            ("Check the address", sentence(error.message()))
        }
        _ => return Err(error.clone().into()),
    };
    html_with(
        error.status(),
        &Message {
            title,
            message,
            button: None,
            back,
            wrong: true,
        },
    )
}

fn token_ok(token: &str) -> Result<(), WebError> {
    if token.is_empty() || token.len() > MAX_LINK_TOKEN_BYTES {
        return Err(WebError::not_found());
    }
    Ok(())
}

fn back_to(page: Option<PageRef>) -> Option<(String, String)> {
    page.map(|page| (format!("/status/{}", page.slug), page.title))
}

/// `GET /subscriptions/confirm/{token}`: a button to confirm.
pub(crate) async fn confirm_form(Path(token): Path<String>) -> Result<Response, WebError> {
    token_ok(&token)?;
    html(&Message {
        title: "Confirm your subscription",
        message: "Confirm to get an email when a service on this status page goes down or \
                  recovers, and when maintenance starts."
            .to_owned(),
        button: Some("Confirm subscription"),
        back: None,
        wrong: false,
    })
}

/// `POST /subscriptions/confirm/{token}`.
pub(crate) async fn confirm(
    State(state): State<WebState>,
    Path(token): Path<String>,
) -> Result<Response, WebError> {
    token_ok(&token)?;
    match actions::confirm(state.api(), &token).await {
        Ok(result) => {
            let title = result
                .page
                .as_ref()
                .map_or_else(String::new, |page| format!(" to {}", page.title));
            html(&Message {
                title: "You are subscribed",
                message: format!(
                    "You will get email updates{title}. Every email has a link to unsubscribe."
                ),
                button: None,
                back: back_to(result.page),
                wrong: false,
            })
        }
        Err(error) => refused(&error, None),
    }
}

/// `GET /subscriptions/unsubscribe/{token}`: a button to unsubscribe.
pub(crate) async fn unsubscribe_form(Path(token): Path<String>) -> Result<Response, WebError> {
    token_ok(&token)?;
    html(&Message {
        title: "Unsubscribe",
        message: "Stop getting email updates from this status page.".to_owned(),
        button: Some("Unsubscribe"),
        back: None,
        wrong: false,
    })
}

/// `POST /subscriptions/unsubscribe/{token}`.
pub(crate) async fn unsubscribe(
    State(state): State<WebState>,
    Path(token): Path<String>,
) -> Result<Response, WebError> {
    token_ok(&token)?;
    match actions::unsubscribe(state.api(), &token).await {
        Ok(result) => html(&Message {
            title: "You are unsubscribed",
            message: "You will not get any more email updates from this status page.".to_owned(),
            button: None,
            back: back_to(result.page),
            wrong: false,
        }),
        Err(error) => refused(&error, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_visitor_routes_skip_csrf() {
        for path in [
            "/subscribe",
            "/status/acme/subscribe",
            "/subscriptions/confirm/c.1.2.ab",
            "/subscriptions/unsubscribe/u.1.0.ab",
        ] {
            assert!(is_public_post(path), "{path}");
        }
        for path in [
            "/monitors/bulk",
            "/status-pages/1",
            "/status/acme",
            "/subscribers",
            "/logout",
        ] {
            assert!(!is_public_post(path), "{path}");
        }
    }
}

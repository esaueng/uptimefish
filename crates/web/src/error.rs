//! Errors, and the HTML pages that show them.

use askama::Template;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Redirect, Response};
use uptimefish_api::ApiError;
use uptimefish_storage::StorageError;

use crate::layout::Layout;

/// Why a page could not be shown. Rendered as an HTML error page; a 401
/// becomes a redirect to the login page.
#[derive(Debug, thiserror::Error)]
pub(crate) enum WebError {
    /// An error with the API's status and its message for people, which
    /// never holds secrets or internal details.
    #[error("{0}")]
    Api(#[from] ApiError),
    #[error("could not render a template: {0}")]
    Render(#[from] askama::Error),
}

impl From<StorageError> for WebError {
    fn from(error: StorageError) -> Self {
        Self::Api(ApiError::from(error))
    }
}

impl WebError {
    pub(crate) fn not_found() -> Self {
        Self::Api(ApiError::not_found())
    }

    pub(crate) fn bad_request(message: impl Into<std::borrow::Cow<'static, str>>) -> Self {
        Self::Api(ApiError::bad_request(message))
    }
}

#[derive(Template)]
#[template(path = "error.html")]
struct ErrorPage {
    layout: Layout,
    heading: &'static str,
    message: String,
    /// A 404, which the fish look words its own way.
    not_found: bool,
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        let (status, message) = match &self {
            Self::Api(error) => (error.status(), error.message().to_owned()),
            Self::Render(error) => {
                tracing::error!(%error, "template rendering failed");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal error".to_owned(),
                )
            }
        };
        if status == StatusCode::UNAUTHORIZED {
            return Redirect::to("/login").into_response();
        }
        let heading = match status {
            StatusCode::NOT_FOUND => "Not found",
            StatusCode::FORBIDDEN => "Not allowed",
            StatusCode::TOO_MANY_REQUESTS => "Too many requests",
            status if status.is_client_error() => "Something is not right",
            _ => "Something went wrong",
        };
        let message = if status == StatusCode::NOT_FOUND {
            "There is nothing here. It may have been deleted, or the address is wrong.".to_owned()
        } else {
            sentence(&message)
        };
        let page = ErrorPage {
            layout: Layout::bare(heading),
            heading,
            message,
            not_found: status == StatusCode::NOT_FOUND,
        };
        match page.render() {
            Ok(html) => (status, Html(html)).into_response(),
            Err(error) => {
                tracing::error!(%error, "error page rendering failed");
                (status, heading).into_response()
            }
        }
    }
}

/// The router's fallback: an HTML 404.
pub(crate) async fn not_found() -> WebError {
    WebError::not_found()
}

/// `message` with a capital letter and a full stop, as the API's messages
/// are lowercase fragments.
pub(crate) fn sentence(message: &str) -> String {
    let mut chars = message.trim().chars();
    let mut out: String = match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => return String::new(),
    };
    if !out.ends_with(['.', '!', '?']) {
        out.push('.');
    }
    out
}

/// A message as a heading or a table cell: capitalised like [`sentence`],
/// without a full stop.
pub(crate) fn headline(message: &str) -> String {
    let mut text = sentence(message);
    if text.ends_with('.') {
        text.pop();
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headlines_have_no_full_stop() {
        assert_eq!(headline("HTTP 503"), "HTTP 503");
        assert_eq!(headline("timed out."), "Timed out");
        assert_eq!(headline(""), "");
    }

    #[test]
    fn sentences() {
        assert_eq!(sentence("the name is empty"), "The name is empty.");
        assert_eq!(sentence("Done."), "Done.");
        assert_eq!(sentence(""), "");
    }
}

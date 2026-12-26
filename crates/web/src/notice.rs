//! Short notices that say what a button did, such as "Orders API is
//! paused", shown in the page's corner by `toast.js`.
//!
//! A button that keeps its page (`data-act`, see `actions.js`) asks for
//! JSON and gets the [`Notice`] as the answer. A form that loads another
//! page leaves its notice in the [`COOKIE`], which that page's `toast.js`
//! shows once and deletes. Either way it reaches the page as text, never as
//! markup.

use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;
use uptimefish_api::ApiError;

use crate::auth::see_other;
use crate::error::{WebError, sentence};
use crate::state::WebState;

/// The cookie that carries a notice to the next page. Scripts read it, so
/// it is not `HttpOnly`, and it lasts only as long as that page may take to
/// load.
pub(crate) const COOKIE: &str = "uf_notice";
const COOKIE_SECONDS: u32 = 30;
/// Longer notices are cut in the cookie: a monitor's name may be long, and
/// a browser drops a cookie over 4 KiB.
const COOKIE_CHARS: usize = 200;

/// How a notice is marked. Each has an icon as well as a colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Kind {
    /// It was done, or the monitor is up.
    Good,
    /// It was refused or failed, or the monitor is down.
    Bad,
    /// Under way, or nothing changed.
    Info,
}

/// What a button did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Notice {
    pub kind: Kind,
    pub message: String,
    /// A button that takes it back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub undo: Option<Undo>,
    /// Where to go on, for a notice that waits for the next page: words and
    /// a path here.
    #[serde(skip)]
    pub link: Option<(&'static str, String)>,
    /// Whether a check was started whose result is yet to come, so the page
    /// looks again soon.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub checking: bool,
}

/// A button on a notice: its words and the path it posts to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct Undo {
    pub label: &'static str,
    pub post: String,
}

impl Notice {
    pub(crate) fn new(kind: Kind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            undo: None,
            link: None,
            checking: false,
        }
    }

    pub(crate) fn good(message: impl Into<String>) -> Self {
        Self::new(Kind::Good, message)
    }

    pub(crate) fn info(message: impl Into<String>) -> Self {
        Self::new(Kind::Info, message)
    }

    /// Says that a result is yet to come.
    pub(crate) fn checking(mut self, checking: bool) -> Self {
        self.checking = checking;
        self
    }

    pub(crate) fn undo(mut self, label: &'static str, post: String) -> Self {
        self.undo = Some(Undo { label, post });
        self
    }

    /// Adds a link to `path` to a notice that waits for the next page.
    pub(crate) fn link(mut self, words: &'static str, path: String) -> Self {
        debug_assert!(path.starts_with('/') && !path.starts_with("//"), "{path}");
        self.link = Some((words, path));
        self
    }

    /// Answers a post: the notice alone when a script asked for JSON,
    /// otherwise the way to `to`, with the notice waiting there.
    fn answer(self, state: &WebState, headers: &HeaderMap, to: &str) -> Response {
        if wants_json(headers) {
            return axum::Json(self).into_response();
        }
        self.waiting(state, see_other(headers, to))
    }

    /// `response`, a redirect, with the notice in the cookie for the page it
    /// leads to.
    pub(crate) fn waiting(&self, state: &WebState, mut response: Response) -> Response {
        let kind = match self.kind {
            Kind::Good => "good",
            Kind::Bad => "bad",
            Kind::Info => "info",
        };
        let text: String = self.message.chars().take(COOKIE_CHARS).collect();
        // Form encoding writes a space as `+`, which decodeURIComponent
        // keeps; a literal plus is already `%2B`.
        let encoded = |text: &str| {
            let text: String = url::form_urlencoded::byte_serialize(text.as_bytes()).collect();
            text.replace('+', "%20")
        };
        let mut value = format!("{kind}.{}", encoded(&text));
        if let Some((words, path)) = &self.link {
            value.push_str(&format!("|{}|{}", encoded(words), encoded(path)));
        }
        let secure = if state.api().config().is_https() {
            "; Secure"
        } else {
            ""
        };
        let cookie =
            format!("{COOKIE}={value}; Path=/; Max-Age={COOKIE_SECONDS}; SameSite=Lax{secure}");
        if let Ok(value) = HeaderValue::from_str(&cookie) {
            response.headers_mut().append(header::SET_COOKIE, value);
        }
        response
    }
}

/// Whether the page's script asked for a [`Notice`] rather than a page.
pub(crate) fn wants_json(headers: &HeaderMap) -> bool {
    headers
        .get(header::ACCEPT)
        .is_some_and(|value| value.as_bytes() == b"application/json")
}

/// Answers a post with what it did, as [`Notice::answer`] does, or with why
/// it was refused.
pub(crate) fn respond(
    state: &WebState,
    headers: &HeaderMap,
    to: &str,
    done: Result<Notice, WebError>,
) -> Result<Response, WebError> {
    match done {
        Ok(notice) => Ok(notice.answer(state, headers, to)),
        Err(WebError::Api(error)) => Ok(refusal(headers, error)),
        Err(error) => Err(error),
    }
}

/// `error` for a script that asked for JSON, with its status and words; the
/// error page for anyone else.
fn refusal(headers: &HeaderMap, error: ApiError) -> Response {
    let status = error.status();
    if !wants_json(headers) || status == StatusCode::UNAUTHORIZED {
        return WebError::from(error).into_response();
    }
    let message = match status {
        StatusCode::NOT_FOUND => "It is gone: someone may have deleted it.".to_owned(),
        _ => sentence(error.message()),
    };
    (status, axum::Json(Notice::new(Kind::Bad, message))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_are_plain_json() {
        let notice =
            Notice::good("Orders API is paused.").undo("Resume", "/monitors/1/resume".into());
        assert_eq!(
            serde_json::to_string(&notice).unwrap(),
            r#"{"kind":"good","message":"Orders API is paused.","undo":{"label":"Resume","post":"/monitors/1/resume"}}"#
        );
        assert_eq!(
            serde_json::to_string(&Notice::info("Checking.")).unwrap(),
            r#"{"kind":"info","message":"Checking."}"#
        );
    }

    #[test]
    fn only_scripts_get_json() {
        let mut headers = HeaderMap::new();
        assert!(!wants_json(&headers));
        headers.insert(header::ACCEPT, HeaderValue::from_static("text/html, */*"));
        assert!(!wants_json(&headers));
        headers.insert(header::ACCEPT, HeaderValue::from_static("application/json"));
        assert!(wants_json(&headers));
    }
}

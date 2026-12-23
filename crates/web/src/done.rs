//! A word on what a form post just did, such as "Monitor deleted."
//!
//! A saved form redirects, so the page it leads to says what happened. The
//! handler adds a fixed code to its redirect with [`said`]; [`layer`] turns
//! that into a short-lived cookie, the next page's frame ([`note`]) maps it
//! to words, and the cookie goes with it. So it is said once: a reload or
//! going back does not repeat it, and nothing from the request is echoed.
//! Only signed-in pages have it: public ones never vary by cookie.

use std::cell::Cell;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, header};
use axum::middleware::Next;
use axum::response::Response;

use crate::auth::is_htmx;
use crate::state::WebState;
use crate::theme::cookie;

/// The cookie that carries a code and a number from a redirect to its page.
pub const DONE_COOKIE: &str = "uf_done";

/// Every code, its words for one, and for more where it counts something:
/// `{n}` is the number.
const WORDS: [(&str, &str, &str); 38] = [
    ("monitor-created", "Monitor created.", ""),
    ("monitor-saved", "Monitor saved.", ""),
    ("monitor-paused", "Monitor paused.", ""),
    ("monitor-resumed", "Monitor resumed.", ""),
    ("monitor-deleted", "Monitor deleted.", ""),
    ("alerts-saved", "Alerts saved.", ""),
    (
        "monitors-paused",
        "1 monitor paused.",
        "{n} monitors paused.",
    ),
    (
        "monitors-resumed",
        "1 monitor resumed.",
        "{n} monitors resumed.",
    ),
    (
        "monitors-deleted",
        "1 monitor deleted.",
        "{n} monitors deleted.",
    ),
    (
        "monitors-grouped",
        "1 monitor moved to the group.",
        "{n} monitors moved to the group.",
    ),
    (
        "monitors-ungrouped",
        "1 monitor is in no group now.",
        "{n} monitors are in no group now.",
    ),
    (
        "monitors-tagged",
        "Tag added to 1 monitor.",
        "Tag added to {n} monitors.",
    ),
    (
        "monitors-untagged",
        "Tag removed from 1 monitor.",
        "Tag removed from {n} monitors.",
    ),
    (
        "monitors-alerting",
        "1 monitor now alerts through that channel.",
        "{n} monitors now alert through that channel.",
    ),
    ("channel-added", "Channel added.", ""),
    (
        "channel-added-for",
        "Channel added. It alerts for 1 monitor.",
        "Channel added. It alerts for {n} monitors.",
    ),
    (
        "channel-added-off",
        "Channel added. It is off, so it sends no alerts yet.",
        "",
    ),
    ("channel-saved", "Channel saved.", ""),
    ("channel-deleted", "Channel deleted.", ""),
    ("user-added", "User added.", ""),
    ("user-saved", "User saved.", ""),
    ("user-removed", "User removed.", ""),
    (
        "password-changed",
        "Password changed. Everywhere else you were logged in is now logged out.",
        "",
    ),
    ("token-deleted", "Token deleted.", ""),
    ("token-revoked", "Token revoked.", ""),
    ("agent-deleted", "Agent deleted.", ""),
    ("key-removed", "Key removed.", ""),
    (PAGE_LIVE, "Status page saved. Everyone can see it.", ""),
    (
        "page-draft",
        "Status page saved. Nobody can see it until you publish it.",
        "",
    ),
    ("page-deleted", "Status page deleted.", ""),
    ("window-added", "Maintenance scheduled.", ""),
    ("window-saved", "Maintenance saved.", ""),
    ("window-ended", "Maintenance ended.", ""),
    ("window-deleted", "Maintenance deleted.", ""),
    ("update-posted", "Update posted.", ""),
    (
        "theme-chosen",
        "Theme saved. Everyone in the account sees it now.",
        "",
    ),
    (
        THEME_MADE,
        "Theme saved. Everyone in the account sees it now.",
        "",
    ),
    ("theme-deleted", "Theme deleted.", ""),
];

/// A published status page was saved. Its number is the page's id, for a
/// link to it.
pub(crate) const PAGE_LIVE: &str = "page-live";

/// The studio saved a theme. It stays open, so its words lead back to the
/// gallery.
pub(crate) const THEME_MADE: &str = "theme-made";

/// What a form post did: a row of [`WORDS`], and its number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Done {
    code: &'static str,
    n: u64,
}

impl Done {
    /// The cookie's value back, if it is one of ours.
    fn parse(value: &str) -> Option<Self> {
        let (code, n) = value.split_once('.')?;
        let &(code, ..) = WORDS.iter().find(|(known, ..)| *known == code)?;
        Some(Self {
            code,
            n: n.parse().ok()?,
        })
    }

    fn note(self) -> Option<Note> {
        let &(code, one, many) = WORDS.iter().find(|(code, ..)| *code == self.code)?;
        let text = if self.n == 1 || many.is_empty() {
            one.to_owned()
        } else {
            many.replace("{n}", &self.n.to_string())
        };
        Some(Note {
            text,
            link: (code == THEME_MADE)
                .then(|| ("/settings/appearance".to_owned(), "Back to Appearance")),
            page: (code == PAGE_LIVE).then_some(self.n),
        })
    }
}

/// The words for the page's frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Note {
    pub text: String,
    /// Where to see it, and the link's words.
    pub link: Option<(String, &'static str)>,
    /// The published status page it is about, which the list links to.
    pub page: Option<u64>,
}

/// Has the page `response` redirects to say what was done.
pub(crate) fn said(response: Response, code: &'static str) -> Response {
    said_of(response, code, 1)
}

/// [`said`], of `n` things (or about the thing with that id).
pub(crate) fn said_of(mut response: Response, code: &'static str, n: u64) -> Response {
    debug_assert!(WORDS.iter().any(|(known, ..)| *known == code), "{code}");
    response.extensions_mut().insert(Done { code, n });
    response
}

/// The request's message, and whether a page has said it.
#[derive(Clone, Copy, Default)]
struct Pending {
    done: Option<Done>,
    said: bool,
}

tokio::task_local! {
    static PENDING: Cell<Pending>;
}

/// The words for what the last form did, for a signed-in page's frame.
pub(crate) fn note() -> Option<Note> {
    PENDING
        .try_with(|cell| {
            let mut pending = cell.get();
            pending.said = pending.done.is_some();
            cell.set(pending);
            pending.done
        })
        .ok()
        .flatten()?
        .note()
}

/// Carries what [`said`] added to a redirect to the page it leads to.
pub(crate) async fn layer(State(state): State<WebState>, request: Request, next: Next) -> Response {
    let pending = Pending {
        done: waiting(request.method(), request.headers()),
        said: false,
    };
    let secure = state.api().config().is_https();
    PENDING
        .scope(Cell::new(pending), async move {
            let mut response = next.run(request).await;
            let set = match response.extensions_mut().remove::<Done>() {
                Some(done) => Some(set_cookie(&format!("{}.{}", done.code, done.n), 60, secure)),
                None => PENDING
                    .with(|cell| cell.get().said)
                    .then(|| set_cookie("", 0, secure)),
            };
            if let Some(set) = set.and_then(|set| HeaderValue::from_str(&set).ok()) {
                response.headers_mut().append(header::SET_COOKIE, set);
            }
            response
        })
        .await
}

/// The message a page load brings. A redirect is followed by loading a
/// page, so a background refresh in between must not use it up.
fn waiting(method: &Method, headers: &HeaderMap) -> Option<Done> {
    if method != Method::GET || is_htmx(headers) {
        return None;
    }
    cookie(headers, DONE_COOKIE).and_then(Done::parse)
}

fn set_cookie(value: &str, max_age: u32, secure: bool) -> String {
    let secure = if secure { "; Secure" } else { "" };
    format!("{DONE_COOKIE}={value}; Path=/; Max-Age={max_age}; HttpOnly; SameSite=Lax{secure}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(value: &str) -> Option<String> {
        Done::parse(value).and_then(Done::note).map(|n| n.text)
    }

    #[test]
    fn codes_become_words() {
        assert_eq!(
            words("monitor-deleted.1").as_deref(),
            Some("Monitor deleted.")
        );
        assert_eq!(
            words("monitors-paused.1").as_deref(),
            Some("1 monitor paused.")
        );
        assert_eq!(
            words("monitors-paused.12").as_deref(),
            Some("12 monitors paused.")
        );
        for bad in ["", "monitor-deleted", "monitors-paused.x", "<b>.1", "x.1"] {
            assert_eq!(words(bad), None, "{bad:?}");
        }
        assert_eq!(note(), None, "outside a request");
    }

    #[test]
    fn codes_are_distinct_and_fit_a_cookie() {
        for (at, (code, one, many)) in WORDS.iter().enumerate() {
            assert!(
                code.bytes().all(|b| b.is_ascii_lowercase() || b == b'-'),
                "{code}"
            );
            assert!(WORDS[at + 1..].iter().all(|(other, ..)| other != code));
            assert!(one.ends_with('.') && !one.contains("{n}"), "{code}");
            assert!(many.is_empty() || many.contains("{n}"), "{code}");
        }
    }
}

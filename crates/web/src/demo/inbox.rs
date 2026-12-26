//! `GET /inbox`: what a demo sandbox would have sent.

use std::time::Duration;

use askama::Template;
use axum::extract::State;
use axum::response::Response;
use uptimefish_core::Timestamp;

use super::current;
use crate::auth::SignedIn;
use crate::error::WebError;
use crate::format;
use crate::forms::channel::label_icon;
use crate::layout::Layout;
use crate::pages::html;
use crate::state::WebState;

#[derive(Template)]
#[template(path = "inbox.html")]
struct InboxPage {
    layout: Layout,
    messages: Vec<Row>,
    /// When the sandbox is deleted, in words, if it is one.
    expires: Option<String>,
}

struct Row {
    via: &'static str,
    icon: &'static str,
    to: String,
    subject: String,
    when: String,
    iso: String,
    body: String,
    /// The demo's own links in the message, to follow: a subscriber's
    /// confirmation, a monitor's page. Other links stay text.
    links: Vec<(String, String)>,
}

/// `GET /inbox`: the sandbox's alerts and emails, newest first. Not found
/// outside the demo.
pub(crate) async fn inbox_page(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    let Some(demo) = current() else {
        return Err(WebError::not_found());
    };
    let now = state.api().now();
    let base = state.api().config().base_url.as_str().trim_end_matches('/');
    let messages = demo
        .inbox(user.account())
        .into_iter()
        .map(|message| {
            let preview = message.preview;
            let mut links: Vec<(String, String)> = Vec::new();
            let found = preview
                .links
                .iter()
                .map(|(label, url)| ((*label).to_owned(), url.clone()))
                .chain(urls_in(&preview.body).map(|url| (link_label(url), url.to_owned())));
            for (label, url) in found {
                let own = url == base || url.starts_with(&format!("{base}/"));
                if own && !links.iter().any(|(_, seen)| *seen == url) {
                    links.push((label, url));
                }
            }
            Row {
                via: preview.via,
                icon: label_icon(preview.via),
                to: preview.to,
                subject: preview.subject,
                when: format::ago_words(now, message.at),
                iso: format::iso(message.at),
                body: preview.body,
                links,
            }
        })
        .collect();
    let expires = demo.expires_at(user.account()).map(|at| in_words(now, at));
    html(&InboxPage {
        layout: Layout::signed_in("Inbox", "inbox", &user),
        messages,
        expires,
    })
}

/// The `http` and `https` URLs in `text`, as written.
fn urls_in(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c.is_whitespace() || c == '<' || c == '>' || c == '"')
        .filter(|word| word.starts_with("https://") || word.starts_with("http://"))
        .map(|url| url.trim_end_matches(['.', ',', ')']))
}

/// What a link found in a message's text is for, from its path.
fn link_label(url: &str) -> String {
    if url.contains("/subscriptions/confirm/") {
        "Confirm subscription"
    } else if url.contains("/subscriptions/unsubscribe/") {
        "Unsubscribe"
    } else if url.contains("/status/") {
        "Status page"
    } else {
        "Open link"
    }
    .to_owned()
}

/// "in 1h 52m", or "in under a minute".
fn in_words(now: Timestamp, at: Timestamp) -> String {
    let left = at.as_unix_millis().saturating_sub(now.as_unix_millis());
    if left < 60_000 {
        return "in under a minute".into();
    }
    format!(
        "in {}",
        format::duration(Duration::from_millis(left as u64))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_are_found_in_text_and_labelled() {
        let text = "Confirm: https://demo.example/subscriptions/confirm/abc.\nOr see https://demo.example/status/acme-2, thanks";
        let urls: Vec<_> = urls_in(text).collect();
        assert_eq!(
            urls,
            [
                "https://demo.example/subscriptions/confirm/abc",
                "https://demo.example/status/acme-2"
            ]
        );
        assert_eq!(link_label(urls[0]), "Confirm subscription");
        assert_eq!(link_label(urls[1]), "Status page");
    }
}

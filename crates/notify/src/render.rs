//! Provider payloads. Each renderer keeps monitor text separate from markup.

use serde_json::{Value, json};

use crate::config::telegram_chat_number;
use crate::event::{Event, EventKind};

pub(crate) fn slack(event: &Event) -> Value {
    let text = event.text();
    let mut blocks = vec![json!({
        "type": "section",
        "text": {"type": "plain_text", "text": format!("{}\n{}", text.title, text.body)},
    })];
    for (label, url) in event.links.iter() {
        let url = url
            .replace('&', "&amp;")
            .replace('|', "%7C")
            .replace('<', "%3C")
            .replace('>', "%3E");
        blocks.push(json!({
            "type": "section", "text": {"type": "mrkdwn", "text": format!("<{url}|{label}>"), "verbatim": true},
        }));
    }
    let fallback = text
        .title
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    json!({"text": fallback, "mrkdwn": false, "blocks": blocks, "unfurl_links": false, "unfurl_media": false})
}

pub(crate) fn discord(event: &Event) -> Value {
    let text = event.text();
    let color = match event.kind {
        EventKind::Down { .. } => 0xb42318,
        EventKind::Recovered { .. } => 0x067647,
        EventKind::Test => 0x175cd3,
    };
    let fields: Vec<_> = event
        .links
        .iter()
        .map(|(label, url)| json!({"name": label, "value": url}))
        .collect();
    json!({
        "allowed_mentions": {"parse": []},
        "embeds": [{"title": markdown_escape(&text.title), "description": markdown_escape(&text.body), "color": color, "fields": fields}],
    })
}

pub(crate) fn telegram(event: &Event, chat_id: &str) -> Value {
    let text = event.text();
    let chat_id = telegram_chat_number(chat_id).map_or_else(|| json!(chat_id), |id| json!(id));
    json!({
        "chat_id": chat_id,
        "text": format!("{}\n\n{}", text.title, text.body_with_links(&event.links, 3994)),
        "link_preview_options": {"is_disabled": true},
    })
}

pub(crate) fn teams(event: &Event) -> Value {
    let text = event.text();
    let mut card = json!({
        "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
        "type": "AdaptiveCard",
        "version": "1.2",
        "body": [
            {"type": "TextBlock", "text": markdown_escape(&text.title), "weight": "Bolder", "wrap": true},
            {"type": "TextBlock", "text": markdown_escape(&text.body), "wrap": true},
        ],
    });
    let actions: Vec<_> = event
        .links
        .iter()
        .map(|(label, url)| json!({"type": "Action.OpenUrl", "title": label, "url": url}))
        .collect();
    if !actions.is_empty() {
        card["actions"] = json!(actions);
    }
    json!({
        "type": "message",
        "attachments": [{"contentType": "application/vnd.microsoft.card.adaptive", "contentUrl": null, "content": card}],
    })
}

pub(crate) fn pushover(
    event: &Event,
    user_key: &str,
    app_token: &str,
    priority: Option<i8>,
) -> Value {
    let text = event.text();
    let mut payload = json!({
        "token": app_token, "user": user_key,
        "title": text.title, "message": text.body_with_links(&event.links, 1024),
    });
    if let Some(priority) = priority {
        payload["priority"] = json!(priority);
    }
    if priority == Some(2) {
        payload["retry"] = json!(60);
        payload["expire"] = json!(3600);
    }
    payload
}

pub(crate) fn ntfy(event: &Event, topic: &str, priority: Option<u8>) -> Value {
    let text = event.text();
    let mut payload = json!({
        "topic": topic, "title": text.title, "message": text.body_with_links(&event.links, 4096),
    });
    if let Some(priority) = priority {
        payload["priority"] = json!(priority);
    }
    payload
}

fn markdown_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(
            c,
            '\\' | '*'
                | '_'
                | '`'
                | '~'
                | '|'
                | '['
                | ']'
                | '('
                | ')'
                | '<'
                | '>'
                | '#'
                | '!'
                | '&'
        ) {
            escaped.push('\\');
        }
        escaped.push(c);
    }
    escaped
}

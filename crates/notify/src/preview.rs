//! What a notification would say, without sending it: the public demo
//! shows these in its inbox instead of delivering anything.

use crate::config::ChannelConfig;
use crate::event::Event;
use crate::subscriber::OutgoingEmail;

/// A notification as its recipient would read it. Holds the destination's
/// address only as far as a person would recognize it: the email
/// addresses, or a webhook's host, never a URL's path, token or secret.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    /// How it would be sent, such as `Email`, `Slack` or `Webhook`.
    pub via: &'static str,
    /// Who would get it: email addresses, or the destination's host.
    pub to: String,
    pub subject: String,
    /// The message, as plain text. A webhook's is its JSON body.
    pub body: String,
    /// The links it carries, labelled, such as the dashboard's.
    pub links: Vec<(&'static str, String)>,
}

impl ChannelConfig {
    /// What sending `event` to this channel would say. Makes no request
    /// and does not validate the settings.
    pub fn preview(&self, event: &Event) -> Preview {
        let text = event.text();
        let links: Vec<_> = event
            .links
            .iter()
            .map(|(label, url)| (label, url.to_owned()))
            .collect();
        let host = |url: &url::Url| url.host_str().unwrap_or_default().to_owned();
        let (via, to) = match self {
            Self::Email { recipients } => ("Email", recipients.join(", ")),
            Self::Slack { url } => ("Slack", host(url)),
            Self::Discord { url } => ("Discord", host(url)),
            Self::Teams { url } => ("Microsoft Teams", host(url)),
            Self::Telegram { .. } => ("Telegram", "Telegram chat".to_owned()),
            Self::Pushover { .. } => ("Pushover", "Pushover devices".to_owned()),
            Self::Ntfy {
                server_url, topic, ..
            } => ("ntfy", format!("{} topic {topic}", host(server_url))),
            Self::Webhook { url, .. } => ("Webhook", host(url)),
        };
        let body = match self {
            Self::Webhook { .. } => event
                .webhook_body()
                .ok()
                .and_then(|body| serde_json::from_slice::<serde_json::Value>(&body).ok())
                .and_then(|json| serde_json::to_string_pretty(&json).ok())
                .unwrap_or_default(),
            _ => text.body,
        };
        Preview {
            via,
            to,
            subject: text.title,
            body,
            links,
        }
    }
}

impl OutgoingEmail {
    /// The email as its recipient would read it. Its links are in the
    /// text; the unsubscribe link is listed as well.
    pub fn preview(&self) -> Preview {
        Preview {
            via: "Email",
            to: self.to.clone(),
            subject: self.subject.clone(),
            body: self.text.clone(),
            links: self
                .unsubscribe
                .iter()
                .map(|url| ("Unsubscribe", url.to_string()))
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use uptimefish_core::{Failure, MonitorId, Timestamp};
    use url::Url;

    use super::*;
    use crate::event::{EventKind, Links, MonitorDetails};

    fn down() -> Event {
        Event {
            kind: EventKind::Down {
                monitor: MonitorDetails {
                    id: MonitorId(7),
                    name: "Checkout".into(),
                    target: "https://shop.example/health".into(),
                },
                cause: Failure::Status { code: 503 },
                started_at: Timestamp::from_unix_millis(1_000),
            },
            links: Links {
                dashboard: Some(Url::parse("https://demo.example/monitors/7").unwrap()),
                status_page: None,
            },
        }
    }

    #[test]
    fn an_email_alert_shows_its_recipients_subject_and_links() {
        let channel = ChannelConfig::Email {
            recipients: vec!["a@example.com".into(), "b@example.com".into()],
        };
        let preview = channel.preview(&down());
        assert_eq!(preview.via, "Email");
        assert_eq!(preview.to, "a@example.com, b@example.com");
        assert!(preview.subject.contains("Checkout"), "{preview:?}");
        assert!(preview.body.contains("https://shop.example/health"));
        assert_eq!(
            preview.links,
            vec![("Dashboard", "https://demo.example/monitors/7".to_owned())]
        );
    }

    #[test]
    fn a_webhook_shows_its_host_and_json_but_never_its_secrets() {
        let channel = ChannelConfig::Webhook {
            url: Url::parse("https://hooks.example/secret-path?key=abc").unwrap(),
            headers: vec![("Authorization".into(), "Bearer hidden".into())],
            signing_secret: Some("signing".into()),
        };
        let preview = channel.preview(&down());
        assert_eq!(
            (preview.via, preview.to.as_str()),
            ("Webhook", "hooks.example")
        );
        let json: serde_json::Value = serde_json::from_str(&preview.body).unwrap();
        assert_eq!(json["version"], 1);
        let shown = format!("{preview:?}");
        for secret in ["secret-path", "abc", "hidden", "signing"] {
            assert!(!shown.contains(secret), "{secret} in {shown}");
        }
    }

    #[test]
    fn a_slack_message_shows_only_the_host() {
        let channel = ChannelConfig::Slack {
            url: Url::parse("https://hooks.slack.com/services/T0/B0/token").unwrap(),
        };
        let preview = channel.preview(&down());
        assert_eq!(
            (preview.via, preview.to.as_str()),
            ("Slack", "hooks.slack.com")
        );
        assert!(!format!("{preview:?}").contains("token"));
    }
}

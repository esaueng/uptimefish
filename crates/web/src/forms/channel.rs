//! The notification channel form, for all eight kinds.
//!
//! Secrets are write-only. A channel's edit form shows only settings that
//! are not secret (email recipients, a Telegram chat id, priorities and an
//! ntfy server); webhook URLs, tokens, keys, ntfy topics, webhook headers
//! and signing secrets are never sent back to the browser, not even after a
//! failed submit. A blank secret field keeps the stored value, which the
//! API's merge does for any omitted field of the same kind; optional
//! secrets have a checkbox to remove them.

use serde::Deserialize;
use serde_json::{Map, Value, json};
use uptimefish_notify::ChannelConfig;
use uptimefish_storage::Channel;
use url::Url;

use super::{FieldErrors, checked, header_lines};

/// Channel kinds, as notify's `kind` values.
pub(crate) const KINDS: &[(&str, &str)] = &[
    ("email", "Email"),
    ("slack", "Slack"),
    ("discord", "Discord"),
    ("telegram", "Telegram"),
    ("teams", "Microsoft Teams"),
    ("pushover", "Pushover"),
    ("ntfy", "ntfy"),
    ("webhook", "Webhook"),
];

/// A kind's icon (`icons.html`) and, in a few words, what it is for.
fn kind_look(kind: &str) -> (&'static str, &'static str) {
    match kind {
        "email" => ("mail", "To one or more inboxes"),
        "slack" => ("hash", "Posts in a channel"),
        "discord" => ("chat", "Posts in a channel"),
        "telegram" => ("send", "From a bot of your own"),
        "teams" => ("users", "Posts in a channel"),
        "pushover" => ("phone", "Alerts on your phone"),
        "ntfy" => ("bell", "Free push alerts"),
        "webhook" => ("braces", "JSON to any address"),
        _ => ("bell", ""),
    }
}

/// The icon for a kind.
pub(crate) fn kind_icon(kind: &str) -> &'static str {
    kind_look(kind).0
}

/// The icon for a kind given by its display name, as notify's previews do.
pub(crate) fn label_icon(label: &str) -> &'static str {
    KINDS
        .iter()
        .find(|(_, name)| *name == label)
        .map_or("bell", |(kind, _)| kind_icon(kind))
}

/// One card of the form's kind picker.
#[derive(Debug, Clone)]
pub(crate) struct KindChoice {
    pub value: &'static str,
    pub label: &'static str,
    pub icon: &'static str,
    pub hint: &'static str,
    pub selected: bool,
}

/// A display name for a kind.
pub(crate) fn kind_label(kind: &str) -> &'static str {
    KINDS
        .iter()
        .find(|(value, _)| *value == kind)
        .map_or("Unknown", |(_, label)| label)
}

const DEFAULT_NTFY_SERVER: &str = "https://ntfy.sh";

/// A channel as the form's fields.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub(crate) struct ChannelForm {
    pub name: String,
    pub kind: String,
    pub enabled: Option<String>,
    pub recipients: String,
    pub url: String,
    pub bot_token: String,
    pub chat_id: String,
    pub user_key: String,
    pub app_token: String,
    pub priority: String,
    pub server_url: String,
    pub topic: String,
    pub access_token: String,
    pub clear_access_token: Option<String>,
    pub headers: String,
    pub clear_headers: Option<String>,
    pub signing_secret: String,
    pub clear_signing_secret: Option<String>,
    /// For a new channel: whether the monitors there are already use it too.
    pub existing: Option<String>,
}

/// What an existing channel has stored, as far as the form may say: its
/// kind, and whether optional secrets are set.
#[derive(Debug, Clone, Default)]
pub(crate) struct Stored {
    pub kind: String,
    pub has_access_token: bool,
    pub has_signing_secret: bool,
    pub header_count: usize,
}

impl ChannelForm {
    /// A blank form for a new channel of `kind`.
    pub(crate) fn new(kind: &str) -> Self {
        let kind = if KINDS.iter().any(|(value, _)| *value == kind) {
            kind
        } else {
            "email"
        };
        Self {
            kind: kind.to_owned(),
            enabled: Some("on".into()),
            existing: Some("on".into()),
            server_url: DEFAULT_NTFY_SERVER.into(),
            ..Self::default()
        }
    }

    /// The form for an existing channel, without its secrets, and what it
    /// has stored.
    pub(crate) fn from_channel(channel: &Channel) -> (Self, Stored) {
        let mut form = Self::new(&channel.kind);
        form.name.clone_from(&channel.name);
        form.enabled = channel.enabled.then(|| "on".to_owned());
        let mut stored = Stored {
            kind: channel.kind.clone(),
            ..Stored::default()
        };
        let config = serde_json::from_value::<ChannelConfig>(channel.config.expose().clone());
        match config {
            Ok(ChannelConfig::Email { recipients }) => form.recipients = recipients.join("\n"),
            Ok(ChannelConfig::Telegram { chat_id, .. }) => form.chat_id = chat_id,
            Ok(ChannelConfig::Pushover { priority, .. }) => {
                form.priority = priority.map(|p| p.to_string()).unwrap_or_default();
            }
            Ok(ChannelConfig::Ntfy {
                server_url,
                access_token,
                priority,
                ..
            }) => {
                form.server_url = server_url.to_string();
                form.priority = priority.map(|p| p.to_string()).unwrap_or_default();
                stored.has_access_token = access_token.is_some();
            }
            Ok(ChannelConfig::Webhook {
                headers,
                signing_secret,
                ..
            }) => {
                stored.header_count = headers.len();
                stored.has_signing_secret = signing_secret.is_some();
            }
            Ok(
                ChannelConfig::Slack { .. }
                | ChannelConfig::Discord { .. }
                | ChannelConfig::Teams { .. },
            )
            | Err(_) => {}
        }
        (form, stored)
    }

    /// The same form with every secret field emptied, for showing again.
    pub(crate) fn without_secrets(mut self) -> Self {
        for field in [
            &mut self.url,
            &mut self.bot_token,
            &mut self.user_key,
            &mut self.app_token,
            &mut self.topic,
            &mut self.access_token,
            &mut self.headers,
            &mut self.signing_secret,
        ] {
            field.clear();
        }
        self
    }

    /// The kinds to pick from, most common first, with this form's marked.
    pub(crate) fn kind_choices(&self) -> Vec<KindChoice> {
        KINDS
            .iter()
            .map(|&(value, label)| {
                let (icon, hint) = kind_look(value);
                KindChoice {
                    value,
                    label,
                    icon,
                    hint,
                    selected: value == self.kind,
                }
            })
            .collect()
    }

    pub(crate) fn is_enabled(&self) -> bool {
        checked(self.enabled.as_ref())
    }

    pub(crate) fn is_for_existing(&self) -> bool {
        checked(self.existing.as_ref())
    }

    /// The settings as notify's tagged JSON. When `stored` is of the same
    /// kind, blank secrets are left out so the stored ones are kept;
    /// otherwise every required setting must be given.
    pub(crate) fn to_config(&self, stored: Option<&Stored>) -> Result<Value, FieldErrors> {
        let keep = stored.is_some_and(|stored| stored.kind == self.kind);
        let missing = |field: &str| match field {
            "name" => "Give it a name.",
            "recipients" => "Enter at least one email address.",
            "chat_id" => "Enter the chat id.",
            "bot_token" => "Paste the bot token.",
            "user_key" => "Paste your user key.",
            "app_token" => "Paste the application token.",
            "topic" => "Enter the topic.",
            _ if self.kind == "webhook" => "Enter the address to send to.",
            _ => "Paste the webhook URL.",
        };
        let mut errors = FieldErrors::default();
        let mut config = Map::new();
        config.insert("kind".into(), json!(self.kind));
        let secret = |field: &'static str,
                      value: &str,
                      config: &mut Map<String, Value>,
                      errors: &mut FieldErrors| {
            let value = value.trim();
            if !value.is_empty() {
                config.insert(field.into(), json!(value));
            } else if !keep {
                errors.add(field, missing(field));
            }
        };
        // The API checks these too, but one at a time: this marks all of
        // them at once.
        let mut required = |field: &'static str, value: &str| {
            if value.trim().is_empty() {
                errors.add(field, missing(field));
            }
        };
        required("name", &self.name);
        match self.kind.as_str() {
            "email" => required("recipients", &self.recipients),
            "telegram" => required("chat_id", &self.chat_id),
            _ => {}
        }
        match self.kind.as_str() {
            "email" => {
                let recipients: Vec<&str> = self
                    .recipients
                    .split([',', ';', '\n', ' ', '\t', '\r'])
                    .filter(|address| !address.is_empty())
                    .collect();
                check_recipients(&recipients, &mut errors);
                config.insert("recipients".into(), json!(recipients));
            }
            "slack" | "discord" | "teams" => {
                check_url(&self.url, "url", &mut errors);
                secret("url", &self.url, &mut config, &mut errors);
            }
            "telegram" => {
                secret("bot_token", &self.bot_token, &mut config, &mut errors);
                config.insert("chat_id".into(), json!(self.chat_id.trim()));
            }
            "pushover" => {
                secret("user_key", &self.user_key, &mut config, &mut errors);
                secret("app_token", &self.app_token, &mut config, &mut errors);
                let priority = priority::<i8>(&self.priority, &mut errors);
                config.insert("priority".into(), priority);
            }
            "ntfy" => {
                let server = self.server_url.trim();
                let server = if server.is_empty() {
                    DEFAULT_NTFY_SERVER
                } else {
                    server
                };
                check_url(server, "server_url", &mut errors);
                config.insert("server_url".into(), json!(server));
                secret("topic", &self.topic, &mut config, &mut errors);
                optional_secret(
                    &mut config,
                    "access_token",
                    &self.access_token,
                    checked(self.clear_access_token.as_ref()),
                );
                let priority = priority::<u8>(&self.priority, &mut errors);
                config.insert("priority".into(), priority);
            }
            "webhook" => {
                check_url(&self.url, "url", &mut errors);
                secret("url", &self.url, &mut config, &mut errors);
                if checked(self.clear_headers.as_ref()) {
                    config.insert("headers".into(), json!([]));
                } else if !self.headers.trim().is_empty() {
                    match header_lines(&self.headers) {
                        Ok(headers) => {
                            config.insert("headers".into(), json!(headers));
                        }
                        Err(message) => errors.add("headers", crate::error::sentence(message)),
                    }
                } else if !keep {
                    config.insert("headers".into(), json!([]));
                }
                optional_secret(
                    &mut config,
                    "signing_secret",
                    &self.signing_secret,
                    checked(self.clear_signing_secret.as_ref()),
                );
            }
            _ => errors.add("kind", "Choose a kind of channel."),
        }
        if errors.is_empty() {
            Ok(Value::Object(config))
        } else {
            Err(errors)
        }
    }
}

/// An optional secret: a new value, `null` to remove it, or nothing to keep
/// what is stored (or have none, for a new channel).
fn optional_secret(config: &mut Map<String, Value>, field: &str, value: &str, clear: bool) {
    let value = value.trim();
    if !value.is_empty() {
        config.insert(field.into(), json!(value));
    } else if clear {
        config.insert(field.into(), Value::Null);
    }
}

/// A blank priority is the default (`null`).
fn priority<T: std::str::FromStr + serde::Serialize>(
    text: &str,
    errors: &mut FieldErrors,
) -> Value {
    let text = text.trim();
    if text.is_empty() {
        return Value::Null;
    }
    match text.parse::<T>() {
        Ok(priority) => json!(priority),
        Err(_) => {
            errors.add("priority", "Enter a whole number, or leave it blank.");
            Value::Null
        }
    }
}

/// Every recipient must be an email address, by the API's own check, which
/// does not say which one is wrong.
fn check_recipients(recipients: &[&str], errors: &mut FieldErrors) {
    if recipients.len() > 20 {
        errors.add(
            "recipients",
            format!(
                "There are {} addresses here, and one channel takes up to 20.",
                recipients.len()
            ),
        );
    }
    let bad = recipients.iter().find(|address| {
        let alone = ChannelConfig::Email {
            recipients: vec![(**address).to_owned()],
        };
        alone.validate().is_err()
    });
    if let Some(bad) = bad {
        errors.add(
            "recipients",
            format!("“{bad}” is not an email address. Fix it or take it out."),
        );
    }
}

/// A URL field that is filled in must be a full URL. A blank one is left
/// to the required-field check.
fn check_url(text: &str, field: &'static str, errors: &mut FieldErrors) {
    let text = text.trim();
    if !text.is_empty() && Url::parse(text).is_err() {
        errors.add(
            field,
            "That is not a full address. It starts with https://.",
        );
    }
}

#[cfg(test)]
mod tests {
    use uptimefish_core::Timestamp;
    use uptimefish_storage::{AccountId, ChannelConfig as StoredConfig, ChannelId};

    use super::*;

    fn channel(config: Value) -> Channel {
        Channel {
            id: ChannelId(1),
            account: AccountId(1),
            name: "Ops".into(),
            kind: config["kind"].as_str().unwrap().to_owned(),
            config: StoredConfig::new(config),
            enabled: true,
            created_at: Timestamp::EPOCH,
            updated_at: Timestamp::EPOCH,
        }
    }

    #[test]
    fn new_channels_need_every_secret() {
        let form = ChannelForm::new("pushover");
        let errors = form.to_config(None).unwrap_err();
        assert!(errors.has("user_key") && errors.has("app_token"));

        let mut form = ChannelForm::new("telegram");
        form.name = "Ops".into();
        form.bot_token = "123:abc".into();
        form.chat_id = " @ops ".into();
        assert_eq!(
            form.to_config(None).unwrap(),
            json!({"kind": "telegram", "bot_token": "123:abc", "chat_id": "@ops"})
        );
    }

    #[test]
    fn edits_keep_blank_secrets_and_never_show_them() {
        let stored = channel(json!({
            "kind": "webhook", "url": "https://hooks.example/secret-path",
            "headers": [["Authorization", "Bearer s3cret"]], "signing_secret": "sign-me"
        }));
        let (form, info) = ChannelForm::from_channel(&stored);
        let shown = format!("{form:?}");
        for secret in ["secret-path", "s3cret", "sign-me"] {
            assert!(!shown.contains(secret), "{secret} leaked into the form");
        }
        assert_eq!(info.header_count, 1);
        assert!(info.has_signing_secret);
        // Blank fields are left out, so the API keeps the stored values.
        assert_eq!(
            form.to_config(Some(&info)).unwrap(),
            json!({"kind": "webhook"})
        );
        // Removing the optional secret sends null.
        let mut clear = form.clone();
        clear.clear_signing_secret = Some("on".into());
        assert_eq!(
            clear.to_config(Some(&info)).unwrap(),
            json!({"kind": "webhook", "signing_secret": null})
        );
        // Switching kind needs every required setting.
        let mut slack = form;
        slack.kind = "slack".into();
        assert!(slack.to_config(Some(&info)).unwrap_err().has("url"));
    }

    #[test]
    fn non_secret_settings_are_shown() {
        let (form, info) = ChannelForm::from_channel(&channel(json!({
            "kind": "ntfy", "server_url": "https://ntfy.example/", "topic": "hidden-topic",
            "access_token": "tk", "priority": 4
        })));
        assert_eq!(form.server_url, "https://ntfy.example/");
        assert_eq!(form.priority, "4");
        assert!(form.topic.is_empty());
        assert!(info.has_access_token);
        let (email, _) = ChannelForm::from_channel(&channel(json!({
            "kind": "email", "recipients": ["a@example.com", "b@example.com"]
        })));
        assert_eq!(email.recipients, "a@example.com\nb@example.com");
        assert_eq!(
            email.to_config(None).unwrap(),
            json!({"kind": "email", "recipients": ["a@example.com", "b@example.com"]})
        );
    }

    #[test]
    fn every_kind_builds_a_valid_config() {
        let mut forms = Vec::new();
        for (kind, _) in KINDS {
            let mut form = ChannelForm::new(kind);
            form.name = "Ops".into();
            form.recipients = "ops@example.com".into();
            form.url = "https://hooks.example.com/abc".into();
            form.bot_token = "123456:abcDEF_-".into();
            form.chat_id = "-100123".into();
            form.user_key = "u".repeat(30);
            form.app_token = "a".repeat(30);
            form.topic = "alerts".into();
            forms.push(form);
        }
        for form in forms {
            let value = form.to_config(None).unwrap();
            let config: ChannelConfig = serde_json::from_value(value).unwrap();
            config.validate().unwrap();
            assert_eq!(config.redacted().kind, form.kind);
        }
    }

    #[test]
    fn secrets_are_dropped_before_showing_a_form_again() {
        let mut form = ChannelForm::new("slack");
        form.url = "https://hooks.slack.com/services/secret".into();
        assert!(form.without_secrets().url.is_empty());
        assert_eq!(kind_label("teams"), "Microsoft Teams");
    }

    #[test]
    fn every_kind_has_a_card_and_one_is_chosen() {
        let choices = ChannelForm::new("discord").kind_choices();
        assert_eq!(choices.len(), KINDS.len());
        assert!(choices.iter().all(|choice| !choice.hint.is_empty()));
        let chosen: Vec<_> = choices.iter().filter(|choice| choice.selected).collect();
        assert_eq!(chosen.len(), 1);
        assert_eq!(chosen[0].label, "Discord");
    }
}

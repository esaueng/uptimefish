use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lettre::Message;
use serde_json::{Value, json};
use uptimefish_core::{MonitorId, Timestamp};
use uptimefish_notify::{
    BuildError, ChannelConfig, DeliveryError, Dispatcher, Event, EventKind, Links, MailTransport,
    MonitorDetails, Network, SmtpConfig, SmtpCredentials, SmtpTls, ValidationError,
};

fn channel(value: Value) -> ChannelConfig {
    serde_json::from_value(value).unwrap()
}

#[test]
fn listed_ranges_reach_webhooks_but_not_plain_http() {
    let network = Network::listed(vec!["10.0.0.0/8".parse().unwrap()]);
    let webhook = |url: &str| channel(json!({"kind":"webhook", "url":url}));
    webhook("https://10.1.2.3/hook")
        .validate_for(&network)
        .unwrap();
    for (url, error) in [
        ("https://192.168.1.1/hook", ValidationError::BlockedAddress),
        (
            "https://169.254.169.254/hook",
            ValidationError::BlockedAddress,
        ),
        // Plain HTTP stays limited to network = "any".
        ("http://10.1.2.3/hook", ValidationError::UrlScheme),
    ] {
        assert_eq!(webhook(url).validate_for(&network), Err(error), "{url}");
    }
}

#[test]
fn channel_json_defaults_validate_and_redact() {
    let cases = [
        json!({"kind":"email", "recipients":["fixture@example.com"]}),
        json!({"kind":"slack", "url":"https://example.com/slack-fixture"}),
        json!({"kind":"discord", "url":"https://example.com/discord-fixture"}),
        json!({"kind":"telegram", "bot_token":"123:fixture", "chat_id":"@fixture"}),
        json!({"kind":"teams", "url":"https://example.com/?sig=fixture"}),
        json!({"kind":"pushover", "user_key":"u".repeat(30), "app_token":"a".repeat(30)}),
        json!({"kind":"ntfy", "topic":"fixture", "access_token":"ntfy-fixture"}),
        json!({"kind":"webhook", "url":"https://example.com/webhook-fixture", "headers":[["X-Fixture", "fixture"]], "signing_secret":"signing-fixture"}),
    ];
    for value in cases {
        let config = channel(value.clone());
        config.validate_for(&Network::Public).unwrap();
        assert_eq!(channel(serde_json::to_value(&config).unwrap()), config);
        let repr = format!(
            "{config:?} {}",
            serde_json::to_string(&config.redacted()).unwrap()
        );
        for sensitive in [
            "fixture",
            "example.com",
            "ntfy.sh",
            &"u".repeat(30),
            &"a".repeat(30),
        ] {
            assert!(!repr.contains(sensitive));
        }
        assert_eq!(config.redacted().kind, value["kind"].as_str().unwrap());
    }
    let ntfy = channel(json!({"kind":"ntfy", "topic":"topic"}));
    assert_eq!(
        serde_json::to_value(ntfy).unwrap()["server_url"],
        "https://ntfy.sh/"
    );
    let config = channel(json!({"kind":"email", "recipients":["fixture@example.com"]}));
    assert_eq!(
        serde_json::to_value(config.redacted()).unwrap(),
        json!({"kind":"email", "recipient_count":1})
    );
}

#[test]
fn validates_bounds_formats_and_reserved_headers() {
    for (value, expected) in [
        (
            json!({"kind":"email", "recipients":[]}),
            ValidationError::Length("recipients"),
        ),
        (
            json!({"kind":"email", "recipients":vec!["ok@example.com"; 21]}),
            ValidationError::Length("recipients"),
        ),
        (
            json!({"kind":"email", "recipients":["ok@example.com\r\nBcc: other@example.com"]}),
            ValidationError::Format("recipient address"),
        ),
        (
            json!({"kind":"slack", "url":"http://example.com"}),
            ValidationError::UrlScheme,
        ),
        (
            json!({"kind":"teams", "url":"https://user:password@example.com"}),
            ValidationError::Format("URL"),
        ),
        (
            json!({"kind":"discord", "url":"https://example.com/#fragment"}),
            ValidationError::Format("URL"),
        ),
        (
            json!({"kind":"telegram", "bot_token":"123:token/part", "chat_id":"@test"}),
            ValidationError::Format("bot token"),
        ),
        (
            json!({"kind":"telegram", "bot_token":"123:token", "chat_id":"9223372036854775808"}),
            ValidationError::Format("chat id"),
        ),
        (
            json!({"kind":"pushover", "user_key":"u".repeat(30), "app_token":"a".repeat(30), "priority":3}),
            ValidationError::Format("priority"),
        ),
        (
            json!({"kind":"ntfy", "topic":"a".repeat(65)}),
            ValidationError::Length("topic"),
        ),
        (
            json!({"kind":"ntfy", "topic":"../topic"}),
            ValidationError::Format("topic"),
        ),
        (
            json!({"kind":"ntfy", "topic":"alerts", "priority":0}),
            ValidationError::Format("priority"),
        ),
        (
            json!({"kind":"ntfy", "topic":"alerts", "access_token":"bad token"}),
            ValidationError::Format("access token"),
        ),
        (
            json!({"kind":"webhook", "url":"https://example.com", "signing_secret":"a".repeat(513)}),
            ValidationError::Length("signing secret"),
        ),
        (
            json!({"kind":"webhook", "url":format!("https://example.com/{}", "a".repeat(4096))}),
            ValidationError::Length("URL"),
        ),
        (
            json!({"kind":"webhook", "url":"https://example.com", "headers":[["X-Test", "one"], ["x-test", "two"]]}),
            ValidationError::HeaderName,
        ),
        (
            json!({"kind":"webhook", "url":"https://example.com", "headers":[["hOsT", "other.example.com"]]}),
            ValidationError::HeaderName,
        ),
        (
            json!({"kind":"webhook", "url":"https://example.com", "headers":[["X-UptimeFish-Timestamp", "0"]]}),
            ValidationError::HeaderName,
        ),
        (
            json!({"kind":"webhook", "url":"https://example.com", "headers":[["X-Test", "value\r\nOther: value"]]}),
            ValidationError::Format("header value"),
        ),
    ] {
        assert_eq!(channel(value).validate(), Err(expected));
    }
}

#[tokio::test]
async fn hosted_delivery_rejects_loopback_literals_and_dns_answers() {
    let dispatcher = Dispatcher::new(Network::Public, Duration::from_secs(5), None).unwrap();
    let event = Event::new(EventKind::Test);
    for url in [
        "https://127.0.0.1:12345/",
        "https://[::ffff:127.0.0.1]/",
        "https://localhost:12345/",
        "https://169.254.169.254/",
    ] {
        let channel = channel(json!({"kind":"webhook", "url":url}));
        let error = dispatcher.send(&channel, &event).await.unwrap_err();
        assert_eq!(error.code(), "blocked_address", "{url}");
        assert!(!error.is_retryable());
    }
    let channel = channel(json!({"kind":"webhook", "url":"http://example.com"}));
    assert_eq!(channel.validate(), Ok(()));
    assert_eq!(
        dispatcher.send(&channel, &event).await,
        Err(DeliveryError::InvalidConfig(ValidationError::UrlScheme))
    );
}

#[derive(Default)]
struct MailboxStub(Mutex<Vec<Message>>);

impl MailTransport for MailboxStub {
    fn send(
        &self,
        message: Message,
    ) -> Pin<Box<dyn Future<Output = Result<(), DeliveryError>> + Send + '_>> {
        Box::pin(async move {
            self.0.lock().unwrap().push(message);
            Ok(())
        })
    }
}

#[tokio::test]
async fn email_uses_the_configured_sender_and_escaped_alternative_parts() {
    let mail = Arc::new(MailboxStub::default());
    let dispatcher = Dispatcher::with_mail_transport(
        Network::Public,
        Duration::from_secs(5),
        "alerts@example.com",
        mail.clone(),
    )
    .unwrap();
    let channel =
        channel(json!({"kind":"email", "recipients":["first@example.com", "second@example.com"]}));
    let event = Event {
        kind: EventKind::Recovered {
            monitor: MonitorDetails {
                id: MonitorId(1),
                name: "<Alert>\r\nBcc: x".into(),
                target: "<img src='x'>&".into(),
            },
            started_at: Timestamp::from_unix_millis(1000),
            resolved_at: Timestamp::from_unix_millis(122_000),
        },
        links: Links {
            dashboard: Some("https://example.com/?a=1&b=2".parse().unwrap()),
            status_page: Some("javascript:alert(1)".parse().unwrap()),
        },
    };
    assert_eq!(event.outage_duration(), Some(Duration::from_secs(121)));
    dispatcher.send(&channel, &event).await.unwrap();
    let received = mail.0.lock().unwrap();
    let message = &received[0];
    assert_eq!(
        message.envelope().from().unwrap().to_string(),
        "alerts@example.com"
    );
    assert_eq!(
        message
            .envelope()
            .to()
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        ["first@example.com", "second@example.com"]
    );
    let wire = String::from_utf8(message.formatted()).unwrap();
    assert!(wire.contains("Subject: Monitor recovered: <Alert>  Bcc: x\r\n"));
    assert!(wire.contains("Content-Type: multipart/alternative"));
    assert!(wire.contains("Content-Type: text/plain"));
    assert!(wire.contains("Content-Type: text/html"));
    let parts = wire.replace("=\r\n", "").replace("=3D", "=");
    assert!(parts.contains("Target: <img src='x'>&"));
    assert!(parts.contains("Outage duration: 2m 1s"));
    assert!(parts.contains("&lt;Alert&gt;"));
    assert!(parts.contains("&lt;img src=&#39;x&#39;&gt;&amp;"));
    assert!(parts.contains("href=\"https://example.com/?a=1&amp;b=2\""));
    assert!(
        !wire.contains("\r\nBcc:")
            && !wire.contains("javascript:")
            && !wire.contains("first@example.com")
    );
    let debug = format!("{event:?}");
    assert!(
        !debug.contains("<Alert>") && !debug.contains("<img") && !debug.contains("example.com")
    );
}

#[test]
fn smtp_configuration_is_redacted_and_supports_each_tls_mode() {
    let mut smtp = SmtpConfig {
        host: "smtp.example.com".into(),
        port: 587,
        tls: SmtpTls::StartTls,
        credentials: Some(SmtpCredentials {
            username: "user-fixture".into(),
            password: "password-fixture".into(),
        }),
        from: "fixture@example.com".into(),
    };
    let debug = format!("{smtp:?} {:?}", smtp.credentials);
    assert!(!debug.contains("fixture") && !debug.contains("example.com"));
    for tls in [SmtpTls::StartTls, SmtpTls::Implicit, SmtpTls::None] {
        smtp.tls = tls;
        Dispatcher::new(Network::Public, Duration::from_secs(5), Some(&smtp)).unwrap();
    }
    smtp.port = 0;
    assert!(matches!(
        Dispatcher::new(Network::Public, Duration::from_secs(5), Some(&smtp)),
        Err(BuildError::InvalidSmtp(ValidationError::Format(
            "SMTP port"
        )))
    ));
}

#[tokio::test]
async fn subscriber_notices_carry_one_click_unsubscribe_headers() {
    let mail = Arc::new(MailboxStub::default());
    let dispatcher = Dispatcher::with_mail_transport(
        Network::Public,
        Duration::from_secs(5),
        "status@example.com",
        mail.clone(),
    )
    .unwrap();
    assert!(dispatcher.email_configured());
    let unsubscribe =
        url::Url::parse("https://up.example.com/subscriptions/unsubscribe/u.1.0.ab").unwrap();
    let one_click =
        url::Url::parse("https://up.example.com/api/v1/public/subscriptions/unsubscribe/u.1.0.ab")
            .unwrap();
    let email = uptimefish_notify::notice_email(
        "reader@example.com",
        "Acme",
        &uptimefish_notify::Notice::Down {
            service: "API".into(),
        },
        None,
        &unsubscribe,
        &one_click,
    );
    dispatcher.send_email(&email).await.unwrap();
    let confirmation = uptimefish_notify::confirmation_email(
        "reader@example.com",
        "Acme",
        &url::Url::parse("https://up.example.com/subscriptions/confirm/c.1.9.ab").unwrap(),
    );
    dispatcher.send_email(&confirmation).await.unwrap();

    let (wire, confirmation_wire) = {
        let received = mail.0.lock().unwrap();
        (
            String::from_utf8(received[0].formatted()).unwrap(),
            String::from_utf8(received[1].formatted()).unwrap(),
        )
    };
    assert!(
        wire.contains(&format!("List-Unsubscribe: <{one_click}>\r\n")),
        "{wire}"
    );
    assert!(wire.contains("List-Unsubscribe-Post: List-Unsubscribe=One-Click\r\n"));
    assert!(wire.contains("Subject: [Acme] API is down\r\n"));
    let parts = wire.replace("=\r\n", "").replace("=3D", "=");
    assert!(parts.contains(unsubscribe.as_str()));
    // A confirmation is not a list mail: it has no unsubscribe headers.
    assert!(!confirmation_wire.contains("List-Unsubscribe"));

    // Without SMTP there is nothing to send with.
    let none = Dispatcher::new(Network::Public, Duration::from_secs(5), None).unwrap();
    assert!(!none.email_configured());
    assert_eq!(
        none.send_email(&email).await,
        Err(DeliveryError::EmailUnavailable)
    );
}

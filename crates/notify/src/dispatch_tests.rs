use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::time::UNIX_EPOCH;

use reqwest::Certificate;
use rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use uptimefish_core::{Failure, MonitorId, Timestamp};
use url::Url;

use super::*;
use crate::event::{EventKind, Links, MonitorDetails};

struct Received {
    request_line: String,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

impl Received {
    fn json(&self, path: &str) -> Value {
        assert_eq!(self.request_line, format!("POST {path} HTTP/1.1\r\n"));
        assert_eq!(self.headers["content-type"], "application/json");
        serde_json::from_slice(&self.body).unwrap()
    }
}

struct Mock {
    addr: SocketAddr,
    cert: Option<CertificateDer<'static>>,
    received: JoinHandle<Received>,
}

impl Mock {
    async fn start(tls: bool, status: &str, headers: &str, body: &str, delay: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (cert, acceptor) = if tls {
            let rcgen::CertifiedKey { cert, signing_key } = rcgen::generate_simple_self_signed(
                ["localhost", "api.telegram.org", "api.pushover.net"].map(String::from),
            )
            .unwrap();
            let key = PrivatePkcs8KeyDer::from(signing_key.serialize_der());
            let config = rustls::ServerConfig::builder_with_provider(Arc::new(
                rustls::crypto::aws_lc_rs::default_provider(),
            ))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert.der().clone()], key.into())
            .unwrap();
            (
                Some(cert.der().clone()),
                Some(TlsAcceptor::from(Arc::new(config))),
            )
        } else {
            (None, None)
        };
        let reply = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
            body.len()
        );
        let received = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            if let Some(tls) = acceptor {
                serve(tls.accept(stream).await.unwrap(), reply, delay).await
            } else {
                serve(stream, reply, delay).await
            }
        });
        Self {
            addr,
            cert,
            received,
        }
    }

    async fn tls(body: &str) -> Self {
        Self::start(true, "200 OK", "", body, Duration::ZERO).await
    }

    fn url(&self, path: &str) -> Url {
        let (scheme, host) = if self.cert.is_some() {
            ("https", "localhost")
        } else {
            ("http", "127.0.0.1")
        };
        Url::parse(&format!("{scheme}://{host}:{}{path}", self.addr.port())).unwrap()
    }

    fn dispatcher(&self) -> Dispatcher {
        let mut dispatcher = Dispatcher::new(Network::Any, Duration::from_secs(5), None).unwrap();
        if let Some(cert) = &self.cert {
            let client = Http::client_builder(Network::Any)
                .tls_certs_only([Certificate::from_der(cert).unwrap()])
                .resolve("api.telegram.org", self.addr)
                .resolve("api.pushover.net", self.addr)
                .build()
                .unwrap();
            dispatcher.http = Http::for_test(client);
        }
        dispatcher
    }
}

async fn serve(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    reply: String,
    delay: Duration,
) -> Received {
    let mut reader = BufReader::new(&mut stream);
    let mut request_line = String::new();
    assert_ne!(reader.read_line(&mut request_line).await.unwrap(), 0);
    let mut headers = BTreeMap::new();
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        let (name, value) = line.split_once(':').unwrap();
        headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
    }
    let mut body = vec![0; headers["content-length"].parse().unwrap()];
    reader.read_exact(&mut body).await.unwrap();
    tokio::time::sleep(delay).await;
    stream.write_all(reply.as_bytes()).await.unwrap();
    stream.shutdown().await.unwrap();
    Received {
        request_line,
        headers,
        body,
    }
}

fn down() -> Event {
    Event {
        kind: EventKind::Down {
            monitor: MonitorDetails {
                id: MonitorId(42),
                name: "Shop <!channel> [**]".into(),
                target: "shop.example".into(),
            },
            cause: Failure::Status { code: 503 },
            started_at: Timestamp::from_unix_millis(1_700_000_000_000),
        },
        links: Links {
            dashboard: Some(
                "https://example.com/monitor?id=42&view=history"
                    .parse()
                    .unwrap(),
            ),
            status_page: None,
        },
    }
}

fn webhook(url: Url) -> ChannelConfig {
    ChannelConfig::Webhook {
        url,
        headers: Vec::new(),
        signing_secret: None,
    }
}

#[tokio::test]
async fn slack_sends_a_text_block_and_mrkdwn_link_without_mentions() {
    let mock = Mock::tls("").await;
    let channel = ChannelConfig::Slack {
        url: mock.url("/services/example"),
    };
    mock.dispatcher().send(&channel, &down()).await.unwrap();
    let data = mock.received.await.unwrap().json("/services/example");
    assert_eq!(data["mrkdwn"], false);
    assert_eq!(data["text"], "Monitor down: Shop &lt;!channel&gt; [**]");
    assert_eq!(data["unfurl_links"], false);
    assert_eq!(data["blocks"][0]["text"]["type"], "plain_text");
    assert!(
        data["blocks"][0]["text"]["text"]
            .as_str()
            .unwrap()
            .contains("returned HTTP 503")
    );
    assert_eq!(
        data["blocks"][1]["text"]["text"],
        "<https://example.com/monitor?id=42&amp;view=history|Dashboard>"
    );
}

#[tokio::test]
async fn discord_sends_an_embed_and_waits_for_confirmation() {
    let mock = Mock::tls("").await;
    let channel = ChannelConfig::Discord {
        url: mock.url("/api/webhooks/example?thread_id=9&wait=false"),
    };
    mock.dispatcher().send(&channel, &down()).await.unwrap();
    let data = mock
        .received
        .await
        .unwrap()
        .json("/api/webhooks/example?thread_id=9&wait=true");
    assert_eq!(data["allowed_mentions"]["parse"], json!([]));
    assert_eq!(
        data["embeds"][0]["title"],
        r"Monitor down: Shop \<\!channel\> \[\*\*\]"
    );
    assert_eq!(data["embeds"][0]["fields"][0]["name"], "Dashboard");
}

#[tokio::test]
async fn telegram_sends_to_the_bot_endpoint_with_numeric_chat_id() {
    let mock = Mock::tls(r#"{"ok":true}"#).await;
    let channel = ChannelConfig::Telegram {
        bot_token: "123:fixture-token".into(),
        chat_id: "-10123456".into(),
    };
    mock.dispatcher().send(&channel, &down()).await.unwrap();
    let request = mock.received.await.unwrap();
    let data = request.json("/bot123:fixture-token/sendMessage");
    assert_eq!(request.headers["host"], "api.telegram.org");
    assert_eq!(data["chat_id"], -10123456);
    assert_eq!(data["link_preview_options"]["is_disabled"], true);
    assert!(data.get("parse_mode").is_none());
    assert!(
        data["text"]
            .as_str()
            .unwrap()
            .contains("Target: shop.example")
    );
}

#[tokio::test]
async fn teams_sends_the_workflow_envelope_and_an_adaptive_card_object() {
    let mock = Mock::tls("").await;
    let channel = ChannelConfig::Teams {
        url: mock.url("/workflows/example?sig=fixture"),
    };
    mock.dispatcher().send(&channel, &down()).await.unwrap();
    let data = mock
        .received
        .await
        .unwrap()
        .json("/workflows/example?sig=fixture");
    assert_eq!(
        data,
        json!({
            "type": "message",
            "attachments": [{
                "contentType": "application/vnd.microsoft.card.adaptive", "contentUrl": null,
                "content": {
                    "$schema": "http://adaptivecards.io/schemas/adaptive-card.json", "type": "AdaptiveCard", "version": "1.2",
                    "body": [
                        {"type": "TextBlock", "text": r"Monitor down: Shop \<\!channel\> \[\*\*\]", "weight": "Bolder", "wrap": true},
                        {"type": "TextBlock", "text": "Target: shop.example\nCause: The target returned HTTP 503.", "wrap": true},
                    ],
                    "actions": [{"type": "Action.OpenUrl", "title": "Dashboard", "url": "https://example.com/monitor?id=42&view=history"}],
                },
            }],
        })
    );
}

#[tokio::test]
async fn pushover_sends_json_and_emergency_priority_options() {
    let mock = Mock::tls(r#"{"status":1}"#).await;
    let channel = ChannelConfig::Pushover {
        user_key: "u".repeat(30),
        app_token: "a".repeat(30),
        priority: Some(2),
    };
    mock.dispatcher()
        .send(&channel, &Event::new(EventKind::Test))
        .await
        .unwrap();
    let request = mock.received.await.unwrap();
    let data = request.json("/1/messages.json");
    assert_eq!(request.headers["host"], "api.pushover.net");
    assert_eq!(
        data,
        json!({
            "title": "Uptime Fish test notification", "message": "Your Uptime Fish notification channel is working.",
            "user": "u".repeat(30), "token": "a".repeat(30), "priority": 2, "retry": 60, "expire": 3600,
        })
    );
}

#[tokio::test]
async fn ntfy_sends_bearer_credentials_and_keeps_the_topic_in_json() {
    let mock = Mock::start(false, "200 OK", "", "", Duration::ZERO).await;
    let channel = ChannelConfig::Ntfy {
        server_url: mock.url("/ntfy/"),
        topic: "fixture-topic".into(),
        access_token: Some("fixture-token".into()),
        priority: Some(4),
    };
    mock.dispatcher().send(&channel, &down()).await.unwrap();
    let request = mock.received.await.unwrap();
    let data = request.json("/ntfy/");
    assert_eq!(request.headers["authorization"], "Bearer fixture-token");
    assert_eq!(data["topic"], "fixture-topic");
    assert_eq!(data["priority"], 4);
    assert!(
        data["message"]
            .as_str()
            .unwrap()
            .contains("Dashboard: https://example.com/")
    );
}

#[tokio::test]
async fn webhook_signature_matches_a_reference_over_the_exact_wire_bytes() {
    let mock = Mock::start(false, "204 No Content", "", "", Duration::ZERO).await;
    let channel = ChannelConfig::Webhook {
        url: mock.url("/event"),
        headers: vec![("X-Extra".into(), "fixture-value".into())],
        signing_secret: Some("unit-test-key".into()),
    };
    let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    mock.dispatcher()
        .http
        .send(&channel, &Event::new(EventKind::Test), now)
        .await
        .unwrap();
    let request = mock.received.await.unwrap();
    assert_eq!(
        request.json("/event"),
        json!({"version": 1, "event": "test", "links": {}})
    );
    assert_eq!(request.body, br#"{"version":1,"event":"test","links":{}}"#);
    assert_eq!(request.headers["x-extra"], "fixture-value");
    assert_eq!(request.headers["x-uptimefish-timestamp"], "1700000000");
    // Python's standard-library hmac.digest over b"1700000000." + request.body.
    assert_eq!(
        request.headers["x-uptimefish-signature"],
        "sha256=f135ed0f915799b394d915b6a363c268bc21203ea1757a66d2a1725a3074506e"
    );
}

#[tokio::test]
async fn http_error_codes_and_retry_delays_exclude_raw_response_data() {
    for (status, headers, expected) in [
        (
            "429 Too Many Requests",
            "Retry-After: 17\r\n",
            DeliveryError::RateLimited {
                retry_after: Some(Duration::from_secs(17)),
            },
        ),
        (
            "429 Too Many Requests",
            "Retry-After: garbage\r\n",
            DeliveryError::RateLimited { retry_after: None },
        ),
        (
            "500 Internal Server Error",
            "",
            DeliveryError::HttpUnavailable { status: 500 },
        ),
        (
            "400 Bad Request",
            "",
            DeliveryError::HttpRejected { status: 400 },
        ),
    ] {
        let mock = Mock::start(
            false,
            status,
            headers,
            "provider-body-fixture",
            Duration::ZERO,
        )
        .await;
        let event = Event::new(EventKind::Test);
        let error = mock
            .dispatcher()
            .send(&webhook(mock.url("/path-fixture")), &event)
            .await
            .unwrap_err();
        assert_eq!(error, expected);
        assert_eq!(error.is_retryable(), !status.starts_with("400"));
        assert_eq!(
            error.retry_after(),
            if headers.contains("17") {
                Some(Duration::from_secs(17))
            } else {
                None
            }
        );
        let repr = format!("{error:?} {error}");
        assert!(!repr.contains("provider-body-fixture") && !repr.contains("path-fixture"));
        let request = mock.received.await.unwrap();
        assert!(!request.headers.contains_key("x-uptimefish-signature"));
        assert!(!request.headers.contains_key("x-uptimefish-timestamp"));
    }
}

#[tokio::test]
async fn a_redirect_is_rejected_and_the_next_hop_is_never_called() {
    let next = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let headers = format!("Location: http://{}/next\r\n", next.local_addr().unwrap());
    let mock = Mock::start(
        false,
        "307 Temporary Redirect",
        &headers,
        "",
        Duration::ZERO,
    )
    .await;
    let error = mock
        .dispatcher()
        .send(&webhook(mock.url("/start")), &Event::new(EventKind::Test))
        .await
        .unwrap_err();
    assert_eq!(error, DeliveryError::HttpRejected { status: 307 });
    mock.received.await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(30), next.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn provider_rejections_in_2xx_responses_stay_private() {
    let mock = Mock::tls(r#"{"ok":false,"description":"provider-body-fixture"}"#).await;
    let channel = ChannelConfig::Telegram {
        bot_token: "123:fixture-token".into(),
        chat_id: "@alerts".into(),
    };
    let error = mock
        .dispatcher()
        .send(&channel, &Event::new(EventKind::Test))
        .await
        .unwrap_err();
    assert_eq!(error, DeliveryError::ProviderRejected);
    assert!(!error.is_retryable());
    assert!(!format!("{error} {error:?}").contains("provider-body-fixture"));
    assert_eq!(
        mock.received
            .await
            .unwrap()
            .json("/bot123:fixture-token/sendMessage")["chat_id"],
        "@alerts"
    );
}

#[tokio::test]
async fn a_slow_http_response_exceeds_the_attempt_deadline() {
    let mock = Mock::start(false, "200 OK", "", "", Duration::from_secs(3)).await;
    let mut dispatcher = mock.dispatcher();
    dispatcher.timeout = Duration::from_millis(100);
    let error = dispatcher
        .send(&webhook(mock.url("/event")), &Event::new(EventKind::Test))
        .await
        .unwrap_err();
    assert_eq!(error, DeliveryError::Timeout);
    assert_eq!(error.code(), "timeout");
    assert!(error.is_retryable());
    mock.received.abort();
}

#[test]
fn standby_quota_is_a_terminal_delivery_outcome() {
    let blocked = DeliveryError::StandbyEmailLimit;
    assert_eq!(blocked.code(), "standby_email_limit");
    assert!(!blocked.is_retryable());
    assert_eq!(blocked.retry_after(), None);
    let provider = DeliveryError::RateLimited { retry_after: None };
    assert!(provider.is_retryable());
    assert_ne!(provider.code(), blocked.code());
}

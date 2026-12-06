//! SMTP setup and multipart email rendering.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use lettre::message::header::{HeaderName, HeaderValue};
use lettre::message::{Mailbox, MultiPart};
use lettre::transport::smtp::Error as SmtpError;
use lettre::transport::smtp::authentication::Credentials;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use serde::{Deserialize, Serialize};

use crate::config::{ValidationError, address, length};
use crate::dispatch::{BuildError, DeliveryError};
use crate::event::Event;
use crate::subscriber::OutgoingEmail;

/// SMTP settings supplied by the server administrator.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmtpConfig {
    pub host: String,
    pub port: u16,
    pub tls: SmtpTls,
    #[serde(default)]
    pub credentials: Option<SmtpCredentials>,
    pub from: String,
}

impl fmt::Debug for SmtpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SmtpConfig")
            .field("port", &self.port)
            .field("tls", &self.tls)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SmtpTls {
    /// Require a successful STARTTLS upgrade before sending.
    StartTls,
    /// Start with a TLS handshake, as on port 465.
    Implicit,
    /// Use unencrypted SMTP for a trusted local relay. If credentials are
    /// configured, SMTP authentication also takes place without TLS.
    None,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SmtpCredentials {
    pub username: String,
    pub password: String,
}

impl fmt::Debug for SmtpCredentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SmtpCredentials").finish_non_exhaustive()
    }
}

/// A transport receives the message and its envelope. Implementations should
/// report only classified errors and honor cancellation of the send future.
pub trait MailTransport: Send + Sync {
    fn send(
        &self,
        message: Message,
    ) -> Pin<Box<dyn Future<Output = Result<(), DeliveryError>> + Send + '_>>;
}

pub(crate) struct Email {
    from: Mailbox,
    transport: Arc<dyn MailTransport>,
}

impl Email {
    pub fn smtp(config: &SmtpConfig) -> Result<Self, BuildError> {
        length(&config.host, 253, "SMTP host")?;
        if !(config.host.parse::<std::net::IpAddr>().is_ok()
            || config
                .host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.')))
        {
            return Err(ValidationError::Format("SMTP host").into());
        }
        if config.port == 0 {
            return Err(ValidationError::Format("SMTP port").into());
        }
        if let Some(credentials) = &config.credentials {
            length(&credentials.username, 512, "SMTP username")?;
            length(&credentials.password, 1024, "SMTP password")?;
            if credentials.username.contains('\0') || credentials.password.contains('\0') {
                return Err(ValidationError::Format("SMTP credentials").into());
            }
        }
        let mut builder = match config.tls {
            SmtpTls::StartTls => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&config.host),
            SmtpTls::Implicit => AsyncSmtpTransport::<Tokio1Executor>::relay(&config.host),
            SmtpTls::None => Ok(AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(
                &config.host,
            )),
        }
        .map_err(|_| BuildError::Smtp)?
        .port(config.port)
        // The dispatcher enforces a single deadline for the entire delivery.
        .timeout(None);
        if let Some(credentials) = &config.credentials {
            builder = builder.credentials(Credentials::new(
                credentials.username.clone(),
                credentials.password.clone(),
            ));
        }
        Self::new(&config.from, Arc::new(SmtpTransport(builder.build())))
    }

    pub fn new(from: &str, transport: Arc<dyn MailTransport>) -> Result<Self, BuildError> {
        let from = Mailbox::new(None, address(from, "SMTP from address")?);
        Ok(Self { from, transport })
    }

    pub async fn send(&self, recipients: &[String], event: &Event) -> Result<(), DeliveryError> {
        let text = event.text();
        let mut builder = Message::builder()
            .from(self.from.clone())
            .subject(&text.title);
        for recipient in recipients {
            // Bcc keeps other recipients' addresses out of the delivered message.
            builder = builder.bcc(Mailbox::new(None, address(recipient, "recipient address")?));
        }
        let plain = text.body_with_links(&event.links, usize::MAX);
        let mut html = format!(
            "<h1>{}</h1><p>{}</p>",
            html_escape(&text.title),
            html_escape(&text.body).replace('\n', "<br>")
        );
        for (label, url) in event.links.iter() {
            html.push_str(&format!(
                "<p><a href=\"{}\">{label}</a></p>",
                html_escape(url)
            ));
        }
        let message = builder
            .multipart(MultiPart::alternative_plain_html(plain, html))
            .map_err(|_| DeliveryError::InvalidMessage)?;
        self.transport.send(message).await
    }

    /// Sends one subscriber email, with RFC 8058 one-click unsubscribe headers
    /// when it has an unsubscribe link.
    pub async fn send_outgoing(&self, email: &OutgoingEmail) -> Result<(), DeliveryError> {
        let mut builder = Message::builder()
            .from(self.from.clone())
            .to(Mailbox::new(None, address(&email.to, "recipient address")?))
            .subject(&email.subject);
        if let Some(url) = &email.unsubscribe {
            builder = builder
                .raw_header(HeaderValue::new(
                    HeaderName::new_from_ascii_str("List-Unsubscribe"),
                    format!("<{url}>"),
                ))
                .raw_header(HeaderValue::new(
                    HeaderName::new_from_ascii_str("List-Unsubscribe-Post"),
                    "List-Unsubscribe=One-Click".to_owned(),
                ));
        }
        let message = builder
            .multipart(MultiPart::alternative_plain_html(
                email.text.clone(),
                email.html.clone(),
            ))
            .map_err(|_| DeliveryError::InvalidMessage)?;
        self.transport.send(message).await
    }
}

struct SmtpTransport(AsyncSmtpTransport<Tokio1Executor>);

impl MailTransport for SmtpTransport {
    fn send(
        &self,
        message: Message,
    ) -> Pin<Box<dyn Future<Output = Result<(), DeliveryError>> + Send + '_>> {
        Box::pin(async move { self.0.send(message).await.map(|_| ()).map_err(smtp_error) })
    }
}

fn smtp_error(error: SmtpError) -> DeliveryError {
    if error.is_timeout() {
        DeliveryError::Timeout
    } else if error.is_permanent() || error.is_client() || error.is_tls() {
        DeliveryError::SmtpRejected
    } else {
        DeliveryError::SmtpUnavailable
    }
}

pub(crate) fn html_escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(c),
        }
    }
    escaped
}

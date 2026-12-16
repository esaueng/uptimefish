//! Delivers one notification and reports a safe, classified outcome.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use thiserror::Error;
use uptimefish_checker::Network;

use crate::config::{ChannelConfig, ValidationError};
use crate::email::{Email, MailTransport, SmtpConfig};
use crate::event::Event;
use crate::http::Http;
use crate::subscriber::OutgoingEmail;

/// Why a dispatcher could not be configured.
#[derive(Debug, Error)]
pub enum BuildError {
    #[error("the delivery timeout must be positive")]
    InvalidTimeout,
    #[error("invalid SMTP configuration: {0}")]
    InvalidSmtp(#[from] ValidationError),
    #[error("could not initialize SMTP TLS")]
    Smtp,
    #[error("could not initialize the notification HTTP client")]
    Http,
}

/// A delivery error suitable for a log. Contains no URL, credential, external
/// error text or response body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum DeliveryError {
    #[error("invalid channel configuration: {0}")]
    InvalidConfig(ValidationError),
    #[error("address not allowed")]
    BlockedAddress,
    #[error("email delivery is not configured")]
    EmailUnavailable,
    #[error("could not build the notification")]
    InvalidMessage,
    #[error("delivery timed out")]
    Timeout,
    /// The account's standby email allowance is exhausted. Retrying this
    /// alert would not restore capacity or change its delivery outcome.
    #[error("standby email allowance exhausted")]
    StandbyEmailLimit,
    #[error("the destination is rate limiting requests")]
    RateLimited { retry_after: Option<Duration> },
    #[error("the destination returned HTTP {status}")]
    HttpUnavailable { status: u16 },
    #[error("the destination returned HTTP {status}")]
    HttpRejected { status: u16 },
    #[error("the destination could not be reached or the connection was lost")]
    Transport,
    #[error("TLS validation failed")]
    Tls,
    #[error("the provider did not confirm the notification")]
    ProviderRejected,
    #[error("the SMTP server temporarily failed to deliver the message")]
    SmtpUnavailable,
    #[error("the SMTP server or client rejected the message")]
    SmtpRejected,
    #[error("the system clock could not provide a webhook timestamp")]
    Clock,
}

impl From<ValidationError> for DeliveryError {
    fn from(error: ValidationError) -> Self {
        match error {
            ValidationError::BlockedAddress => Self::BlockedAddress,
            other => Self::InvalidConfig(other),
        }
    }
}

impl DeliveryError {
    /// Whether a later attempt could succeed with the same settings.
    pub const fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::Timeout
                | Self::RateLimited { .. }
                | Self::HttpUnavailable { .. }
                | Self::Transport
                | Self::SmtpUnavailable
                | Self::Clock
        )
    }

    /// The delay requested by a rate-limiting destination, if present.
    /// The dispatcher caps HTTP retry hints at 24 hours.
    pub const fn retry_after(self) -> Option<Duration> {
        match self {
            Self::RateLimited { retry_after } => retry_after,
            _ => None,
        }
    }

    /// A stable short code for the delivery log.
    pub const fn code(self) -> &'static str {
        match self {
            Self::InvalidConfig(_) => "invalid_config",
            Self::BlockedAddress => "blocked_address",
            Self::EmailUnavailable => "email_unavailable",
            Self::InvalidMessage => "invalid_message",
            Self::Timeout => "timeout",
            Self::StandbyEmailLimit => "standby_email_limit",
            Self::RateLimited { .. } => "rate_limited",
            Self::HttpUnavailable { .. } => "http_unavailable",
            Self::HttpRejected { .. } => "http_rejected",
            Self::Transport => "transport",
            Self::Tls => "tls",
            Self::ProviderRejected => "provider_rejected",
            Self::SmtpUnavailable => "smtp_unavailable",
            Self::SmtpRejected => "smtp_rejected",
            Self::Clock => "clock",
        }
    }
}

/// Delivers through HTTP or the server's mail relay. Share an instance across
/// tasks to reuse its HTTP client.
pub struct Dispatcher {
    network: Network,
    timeout: Duration,
    http: Http,
    email: Option<Email>,
}

impl fmt::Debug for Dispatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Dispatcher")
            .field("network", &self.network)
            .field("timeout", &self.timeout)
            .field("email_configured", &self.email.is_some())
            .finish_non_exhaustive()
    }
}

impl Dispatcher {
    /// Builds a dispatcher with optional SMTP from server settings.
    pub fn new(
        network: Network,
        timeout: Duration,
        smtp: Option<&SmtpConfig>,
    ) -> Result<Self, BuildError> {
        Self::build(network, timeout, smtp.map(Email::smtp).transpose()?)
    }

    /// Builds a dispatcher with an injected mail transport and configured sender.
    pub fn with_mail_transport(
        network: Network,
        timeout: Duration,
        from: &str,
        transport: Arc<dyn MailTransport>,
    ) -> Result<Self, BuildError> {
        Self::build(network, timeout, Some(Email::new(from, transport)?))
    }

    fn build(
        network: Network,
        timeout: Duration,
        email: Option<Email>,
    ) -> Result<Self, BuildError> {
        if timeout.is_zero() {
            return Err(BuildError::InvalidTimeout);
        }
        Ok(Self {
            http: Http::new(network.clone())?,
            network,
            timeout,
            email,
        })
    }

    /// Whether email can be sent: SMTP or a mail transport was configured.
    pub fn email_configured(&self) -> bool {
        self.email.is_some()
    }

    /// Sends one subscriber email once, within the delivery timeout.
    /// [`DeliveryError::EmailUnavailable`] without SMTP.
    pub async fn send_email(&self, email: &OutgoingEmail) -> Result<(), DeliveryError> {
        let mailer = self.email.as_ref().ok_or(DeliveryError::EmailUnavailable)?;
        tokio::time::timeout(self.timeout, mailer.send_outgoing(email))
            .await
            .map_err(|_| DeliveryError::Timeout)?
    }

    /// Validates and attempts delivery once. A timeout covers the whole
    /// attempt, including DNS, TLS, and any provider acknowledgement.
    /// The caller decides if and when to retry.
    pub async fn send(&self, channel: &ChannelConfig, event: &Event) -> Result<(), DeliveryError> {
        channel.validate_for(&self.network)?;
        tokio::time::timeout(self.timeout, async {
            match channel {
                ChannelConfig::Email { recipients } => {
                    let email = self.email.as_ref().ok_or(DeliveryError::EmailUnavailable)?;
                    email.send(recipients, event).await
                }
                _ => {
                    self.http
                        .send(channel, event, std::time::SystemTime::now())
                        .await
                }
            }
        })
        .await
        .map_err(|_| DeliveryError::Timeout)?
    }
}

/// Sends an account's notifications: alerts to its channels and its status
/// pages' subscriber emails. [`Dispatcher`] delivers them; the public demo
/// files them in an inbox the visitor can read instead.
///
/// `account` is the id of the account the notification is for, as storage
/// numbers accounts. A [`Dispatcher`] ignores it.
#[async_trait::async_trait]
pub trait Notifier: Send + Sync + 'static {
    /// Validates the channel and attempts delivery once, like
    /// [`Dispatcher::send`].
    async fn send(
        &self,
        account: u64,
        channel: &ChannelConfig,
        event: &Event,
    ) -> Result<(), DeliveryError>;

    /// Whether email can be sent, like [`Dispatcher::email_configured`].
    fn email_configured(&self) -> bool;

    /// Sends one subscriber email once, like [`Dispatcher::send_email`].
    async fn send_email(&self, account: u64, email: &OutgoingEmail) -> Result<(), DeliveryError>;
}

#[async_trait::async_trait]
impl Notifier for Dispatcher {
    async fn send(
        &self,
        _account: u64,
        channel: &ChannelConfig,
        event: &Event,
    ) -> Result<(), DeliveryError> {
        Dispatcher::send(self, channel, event).await
    }

    fn email_configured(&self) -> bool {
        Dispatcher::email_configured(self)
    }

    async fn send_email(&self, _account: u64, email: &OutgoingEmail) -> Result<(), DeliveryError> {
        Dispatcher::send_email(self, email).await
    }
}

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod tests;

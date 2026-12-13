//! Delivers Uptime Fish events to email, chat, push and webhook destinations.
//!
//! The check engine and the API supply an [`Event`] and a [`ChannelConfig`].
//! A [`Dispatcher`] makes one attempt within its configured timeout and reports
//! a [`DeliveryError`] with a retry decision and a short code. The caller owns
//! scheduling, persistence and retries. SMTP is configured by the server.
//!
//! On hosted nodes, use [`Network::Public`]. It applies the checker's address
//! policy to every HTTP destination, including DNS answers, and requires HTTPS.
//! [`Network::Any`] allows HTTP for self-hosted ntfy and generic webhooks.
//! Notification HTTP clients do not use proxies or follow redirects.
//!
//! Status-page subscribers get their own emails, built by [`confirmation_email`]
//! and [`notice_email`] and sent with [`Dispatcher::send_email`]; see the
//! `subscriber` module for the signed links in them.
//!
//! The [webhook format](https://github.com/esaueng/uptimefish/blob/main/crates/notify/README.md)
//! documents version 1 of the JSON and how to verify a signature.

mod config;
mod dispatch;
mod email;
mod event;
mod http;
mod preview;
mod render;
mod subscriber;

pub use config::{ChannelConfig, RedactedChannel, ValidationError};
pub use dispatch::{BuildError, DeliveryError, Dispatcher, Notifier};
pub use email::{MailTransport, SmtpConfig, SmtpCredentials, SmtpTls};
pub use event::{Event, EventKind, Links, MonitorDetails};
pub use preview::Preview;
pub use subscriber::{
    LinkError, LinkPurpose, LinkSigner, LinkToken, MAX_LINK_TOKEN_BYTES, Notice, OutgoingEmail,
    SUBSCRIBER_LINK_SECRET, confirm_url, confirmation_email, notice_email, one_click_url,
    unsubscribe_url,
};
pub use uptimefish_checker::Network;

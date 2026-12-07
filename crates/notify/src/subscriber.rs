//! Emails to status-page subscribers, and the signed links in them.
//!
//! Subscribers sign up on a public page, so every email they get must be
//! one they asked for and must let them leave in one click:
//!
//! - [`confirmation_email`] carries a [`LinkPurpose::Confirm`] link that
//!   expires. The subscription is active only once it is followed.
//! - [`notice_email`] carries a [`LinkPurpose::Unsubscribe`] link in the
//!   body, to a page that asks before unsubscribing, and the same token in
//!   the `List-Unsubscribe` header, with
//!   `List-Unsubscribe-Post: List-Unsubscribe=One-Click` (RFC 8058), so mail
//!   clients can unsubscribe with one POST. The header points at an API
//!   endpoint that only acts on POST, because mail scanners follow links
//!   with GET.
//!
//! # Links
//!
//! A link token is `{purpose}.{subscriber}.{expires}.{signature}`: a letter
//! (`c` or `u`), the subscriber id, the expiry in Unix milliseconds (`0` for
//! none) and a hex HMAC-SHA256 over those three and the subscriber's random
//! nonce, keyed by a server secret. The nonce is stored, not sent, so a
//! link stops working once its subscriber is deleted, and a link for one
//! subscriber or purpose cannot be turned into another. Verify with
//! [`LinkSigner::verify`] after loading the subscriber named by
//! [`LinkToken::parse`].
//!
//! Links point at `{base}/subscriptions/confirm/{token}` and
//! `{base}/subscriptions/unsubscribe/{token}` ([`confirm_url`],
//! [`unsubscribe_url`]), pages the web dashboard serves; the one-click
//! header at `{base}/api/v1/public/subscriptions/unsubscribe/{token}`
//! ([`one_click_url`]).

use std::fmt;

use ring::hmac;
use uptimeworker_core::Timestamp;
use url::Url;

use crate::email::html_escape;

/// The name of the server secret that keys subscriber links, in
/// `Storage::server_secret`. The API and the engine must use the same one.
pub const SUBSCRIBER_LINK_SECRET: &str = "subscriber_links";

/// Longest token accepted, to skip work on junk.
pub const MAX_LINK_TOKEN_BYTES: usize = 160;

/// What a signed link does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkPurpose {
    /// Confirms a pending subscription.
    Confirm,
    /// Removes a subscription.
    Unsubscribe,
}

impl LinkPurpose {
    const fn letter(self) -> char {
        match self {
            Self::Confirm => 'c',
            Self::Unsubscribe => 'u',
        }
    }
}

/// Why a link token was refused. The message says nothing about which part
/// failed beyond expiry, which the link's owner can see anyway.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LinkError {
    #[error("the link is not valid")]
    Invalid,
    #[error("the link has expired")]
    Expired,
}

/// The parts of a link token, before its signature is checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkToken {
    pub purpose: LinkPurpose,
    pub subscriber: u64,
    pub expires_at: Option<Timestamp>,
    signature: Vec<u8>,
}

impl LinkToken {
    /// Reads a token's fields. Check it with [`LinkSigner::verify`].
    pub fn parse(token: &str) -> Result<Self, LinkError> {
        if token.len() > MAX_LINK_TOKEN_BYTES {
            return Err(LinkError::Invalid);
        }
        let mut parts = token.split('.');
        let (Some(purpose), Some(id), Some(expires), Some(signature), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return Err(LinkError::Invalid);
        };
        let purpose = match purpose {
            "c" => LinkPurpose::Confirm,
            "u" => LinkPurpose::Unsubscribe,
            _ => return Err(LinkError::Invalid),
        };
        let subscriber = digits(id).ok_or(LinkError::Invalid)?;
        let expires = digits(expires).ok_or(LinkError::Invalid)?;
        let expires_at = match expires {
            0 => None,
            ms => Some(Timestamp::from_unix_millis(
                i64::try_from(ms).map_err(|_| LinkError::Invalid)?,
            )),
        };
        Ok(Self {
            purpose,
            subscriber,
            expires_at,
            signature: unhex(signature).ok_or(LinkError::Invalid)?,
        })
    }
}

/// Plain decimal digits only, so one value has one spelling.
fn digits(text: &str) -> Option<u64> {
    if text.is_empty() || text.len() > 19 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    if text.len() > 1 && text.starts_with('0') {
        return None;
    }
    text.parse().ok()
}

fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(char::from(DIGITS[usize::from(byte >> 4)]));
        out.push(char::from(DIGITS[usize::from(byte & 0xf)]));
    }
    out
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    if text.len() != 64 {
        return None;
    }
    let value = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        _ => None,
    };
    text.as_bytes()
        .chunks(2)
        .map(|pair| Some(value(pair[0])? << 4 | value(pair[1])?))
        .collect()
}

/// Signs and checks subscriber links with a server secret.
pub struct LinkSigner {
    key: hmac::Key,
}

impl fmt::Debug for LinkSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LinkSigner").finish_non_exhaustive()
    }
}

impl LinkSigner {
    /// A signer keyed by `secret`, which should be at least 32 random bytes
    /// kept by the server.
    pub fn new(secret: &[u8]) -> Self {
        Self {
            key: hmac::Key::new(hmac::HMAC_SHA256, secret),
        }
    }

    fn message(purpose: LinkPurpose, subscriber: u64, expires: i64, nonce: &[u8]) -> Vec<u8> {
        let mut message = format!(
            "uptimeworker-subscriber-link-v1|{}|{subscriber}|{expires}|",
            purpose.letter()
        )
        .into_bytes();
        message.extend_from_slice(nonce);
        message
    }

    /// A token for `subscriber`, whose stored nonce is `nonce`. `None` for
    /// `expires_at` never expires.
    pub fn sign(
        &self,
        purpose: LinkPurpose,
        subscriber: u64,
        nonce: &[u8],
        expires_at: Option<Timestamp>,
    ) -> String {
        let expires = expires_at.map_or(0, |t| t.as_unix_millis().max(1));
        let tag = hmac::sign(
            &self.key,
            &Self::message(purpose, subscriber, expires, nonce),
        );
        format!(
            "{}.{subscriber}.{expires}.{}",
            purpose.letter(),
            hex(tag.as_ref())
        )
    }

    /// Checks a parsed token against the nonce stored for its subscriber,
    /// its purpose and the time. The signature is compared in constant time.
    pub fn verify(
        &self,
        token: &LinkToken,
        purpose: LinkPurpose,
        nonce: &[u8],
        now: Timestamp,
    ) -> Result<(), LinkError> {
        if token.purpose != purpose {
            return Err(LinkError::Invalid);
        }
        let expires = token.expires_at.map_or(0, Timestamp::as_unix_millis);
        hmac::verify(
            &self.key,
            &Self::message(purpose, token.subscriber, expires, nonce),
            &token.signature,
        )
        .map_err(|_| LinkError::Invalid)?;
        match token.expires_at {
            Some(at) if now >= at => Err(LinkError::Expired),
            _ => Ok(()),
        }
    }
}

/// `{base}/subscriptions/confirm/{token}`.
pub fn confirm_url(base: &Url, token: &str) -> Option<Url> {
    under(base, &format!("subscriptions/confirm/{token}"))
}

/// `{base}/subscriptions/unsubscribe/{token}`.
pub fn unsubscribe_url(base: &Url, token: &str) -> Option<Url> {
    under(base, &format!("subscriptions/unsubscribe/{token}"))
}

/// `{base}/api/v1/public/subscriptions/unsubscribe/{token}`, for the
/// `List-Unsubscribe` header: a POST there unsubscribes.
pub fn one_click_url(base: &Url, token: &str) -> Option<Url> {
    under(
        base,
        &format!("api/v1/public/subscriptions/unsubscribe/{token}"),
    )
}

fn under(base: &Url, path: &str) -> Option<Url> {
    let mut base = base.clone();
    if !base.path().ends_with('/') {
        base.set_path(&format!("{}/", base.path()));
    }
    base.set_query(None);
    base.set_fragment(None);
    base.join(path).ok()
}

/// An email to one recipient, ready to send with
/// [`Dispatcher::send_email`](crate::Dispatcher::send_email).
#[derive(Clone, PartialEq, Eq)]
pub struct OutgoingEmail {
    pub to: String,
    pub subject: String,
    pub text: String,
    pub html: String,
    /// Sent as `List-Unsubscribe` with one-click `List-Unsubscribe-Post`.
    pub unsubscribe: Option<Url>,
}

impl fmt::Debug for OutgoingEmail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OutgoingEmail")
            .field("subject", &self.subject)
            .field("has_unsubscribe", &self.unsubscribe.is_some())
            .finish_non_exhaustive()
    }
}

/// What a notice email is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Notice {
    /// A listed service went down.
    Down { service: String },
    /// A listed service recovered.
    Recovered { service: String },
    /// Planned maintenance started.
    MaintenanceStarted {
        title: String,
        description: String,
        ends_at: Timestamp,
    },
}

/// Keeps page-supplied text to one short line for a subject.
fn line(text: &str, max: usize) -> String {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let flat = flat.trim();
    if flat.chars().count() <= max {
        flat.to_owned()
    } else {
        let cut: String = flat.chars().take(max.saturating_sub(1)).collect();
        format!("{}…", cut.trim_end())
    }
}

/// A time as an HTTP date, such as `Sun, 06 Dec 2026 17:00:00 GMT`.
fn http_date(at: Timestamp) -> String {
    let millis = u64::try_from(at.as_unix_millis()).unwrap_or(0);
    httpdate::fmt_http_date(std::time::UNIX_EPOCH + std::time::Duration::from_millis(millis))
}

/// Asks `to` to confirm a subscription to `page_title`.
pub fn confirmation_email(to: &str, page_title: &str, confirm: &Url) -> OutgoingEmail {
    let page = line(page_title, 120);
    let text = format!(
        "Someone, hopefully you, asked to get emails from the {page} status page when a \
         service goes down or recovers.\n\nConfirm your subscription:\n{confirm}\n\n\
         If you did not ask for this, ignore this email and you will hear nothing more."
    );
    let html = format!(
        "<p>Someone, hopefully you, asked to get emails from the <strong>{}</strong> status \
         page when a service goes down or recovers.</p><p><a href=\"{}\">Confirm your \
         subscription</a></p><p>If you did not ask for this, ignore this email and you will \
         hear nothing more.</p>",
        html_escape(&page),
        html_escape(confirm.as_str())
    );
    OutgoingEmail {
        to: to.to_owned(),
        subject: format!("Confirm your subscription to {page}"),
        text,
        html,
        unsubscribe: None,
    }
}

/// Tells `to` about `notice` on `page_title`, with an unsubscribe link
/// in the body (`unsubscribe`) and a one-click one in the headers
/// (`one_click`).
pub fn notice_email(
    to: &str,
    page_title: &str,
    notice: &Notice,
    page: Option<&Url>,
    unsubscribe: &Url,
    one_click: &Url,
) -> OutgoingEmail {
    let title = line(page_title, 120);
    let (subject, body) = match notice {
        Notice::Down { service } => {
            let service = line(service, 120);
            (
                format!("{service} is down"),
                format!("{service} is not responding. We will email you when it recovers."),
            )
        }
        Notice::Recovered { service } => {
            let service = line(service, 120);
            (
                format!("{service} has recovered"),
                format!("{service} is responding normally again."),
            )
        }
        Notice::MaintenanceStarted {
            title: window,
            description,
            ends_at,
        } => {
            let window = line(window, 120);
            let mut body = format!(
                "Planned maintenance has started: {window}. It is expected to end at {}.",
                http_date(*ends_at)
            );
            if !description.trim().is_empty() {
                body.push_str("\n\n");
                body.push_str(description.trim());
            }
            (format!("Maintenance started: {window}"), body)
        }
    };
    let subject = format!("[{title}] {subject}");
    let mut text = body.clone();
    let mut html = format!("<p>{}</p>", html_escape(&body).replace('\n', "<br>"));
    if let Some(page) = page {
        text.push_str(&format!("\n\nStatus page: {page}"));
        html.push_str(&format!(
            "<p><a href=\"{}\">View the status page</a></p>",
            html_escape(page.as_str())
        ));
    }
    text.push_str(&format!(
        "\n\nYou get this because you subscribed to {title}. Unsubscribe: {unsubscribe}"
    ));
    html.push_str(&format!(
        "<p style=\"color:#666;font-size:12px\">You get this because you subscribed to {}. \
         <a href=\"{}\">Unsubscribe</a></p>",
        html_escape(&title),
        html_escape(unsubscribe.as_str())
    ));
    OutgoingEmail {
        to: to.to_owned(),
        subject,
        text,
        html,
        unsubscribe: Some(one_click.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(ms: i64) -> Timestamp {
        Timestamp::from_unix_millis(ms)
    }

    #[test]
    fn links_round_trip_and_reject_tampering() {
        let signer = LinkSigner::new(b"0123456789abcdef0123456789abcdef");
        let nonce = b"nonce-1";
        let token = signer.sign(LinkPurpose::Confirm, 42, nonce, Some(ts(1_000)));
        let parsed = LinkToken::parse(&token).unwrap();
        assert_eq!(parsed.subscriber, 42);
        assert_eq!(
            signer.verify(&parsed, LinkPurpose::Confirm, nonce, ts(999)),
            Ok(())
        );
        assert_eq!(
            signer.verify(&parsed, LinkPurpose::Confirm, nonce, ts(1_000)),
            Err(LinkError::Expired)
        );
        // Wrong purpose, nonce or key.
        assert_eq!(
            signer.verify(&parsed, LinkPurpose::Unsubscribe, nonce, ts(0)),
            Err(LinkError::Invalid)
        );
        assert_eq!(
            signer.verify(&parsed, LinkPurpose::Confirm, b"other", ts(0)),
            Err(LinkError::Invalid)
        );
        let other = LinkSigner::new(b"another key that is long enough!");
        assert_eq!(
            other.verify(&parsed, LinkPurpose::Confirm, nonce, ts(0)),
            Err(LinkError::Invalid)
        );
        // Changing the id, expiry or purpose breaks the signature.
        for tampered in [
            token.replacen(".42.", ".43.", 1),
            token.replacen(".1000.", ".9999999.", 1),
            token.replacen("c.", "u.", 1),
        ] {
            let parsed = LinkToken::parse(&tampered).unwrap();
            assert_eq!(
                signer.verify(&parsed, parsed.purpose, nonce, ts(0)),
                Err(LinkError::Invalid),
                "{tampered}"
            );
        }
    }

    #[test]
    fn unsubscribe_links_do_not_expire() {
        let signer = LinkSigner::new(b"0123456789abcdef0123456789abcdef");
        let token = signer.sign(LinkPurpose::Unsubscribe, 7, b"n", None);
        assert!(token.starts_with("u.7.0."));
        let parsed = LinkToken::parse(&token).unwrap();
        assert_eq!(
            signer.verify(&parsed, LinkPurpose::Unsubscribe, b"n", ts(i64::MAX)),
            Ok(())
        );
    }

    #[test]
    fn malformed_tokens_are_invalid() {
        let sig = "a".repeat(64);
        for bad in [
            String::new(),
            "c.1.0".into(),
            format!("x.1.0.{sig}"),
            format!("c.01.0.{sig}"),
            format!("c.-1.0.{sig}"),
            format!("c.1.0.{}", "A".repeat(64)),
            format!("c.1.0.{sig}.extra"),
            format!("c.1.0.{}", "a".repeat(63)),
            format!("c.1.0.{}", "a".repeat(200)),
        ] {
            assert_eq!(LinkToken::parse(&bad), Err(LinkError::Invalid), "{bad}");
        }
    }

    #[test]
    fn urls_sit_under_the_base_path() {
        let base = Url::parse("https://up.example.com/uptime?x=1").unwrap();
        assert_eq!(
            unsubscribe_url(&base, "u.1.0.ab").unwrap().as_str(),
            "https://up.example.com/uptime/subscriptions/unsubscribe/u.1.0.ab"
        );
        let root = Url::parse("https://up.example.com").unwrap();
        assert_eq!(
            confirm_url(&root, "c.1.2.ab").unwrap().as_str(),
            "https://up.example.com/subscriptions/confirm/c.1.2.ab"
        );
        assert_eq!(
            one_click_url(&base, "u.1.0.ab").unwrap().as_str(),
            "https://up.example.com/uptime/api/v1/public/subscriptions/unsubscribe/u.1.0.ab"
        );
    }

    #[test]
    fn notices_carry_unsubscribe_links_and_escape_text() {
        let unsubscribe = Url::parse("https://up.example.com/subscriptions/unsubscribe/u").unwrap();
        let one_click =
            Url::parse("https://up.example.com/api/v1/public/subscriptions/unsubscribe/u").unwrap();
        let email = notice_email(
            "a@example.com",
            "Acme <Status>",
            &Notice::Down {
                service: "API\r\nBcc: x@evil.example".into(),
            },
            None,
            &unsubscribe,
            &one_click,
        );
        assert_eq!(
            email.subject,
            "[Acme <Status>] API  Bcc: x@evil.example is down"
        );
        assert!(!email.subject.contains('\n'));
        assert!(email.html.contains("Acme &lt;Status&gt;"));
        assert!(email.text.contains(unsubscribe.as_str()));
        assert!(email.html.contains(unsubscribe.as_str()));
        assert_eq!(email.unsubscribe.as_ref(), Some(&one_click));
        let confirm = confirmation_email(
            "a@example.com",
            "Acme",
            &Url::parse("https://up.example.com/subscriptions/confirm/c").unwrap(),
        );
        assert!(confirm.text.contains("/subscriptions/confirm/c"));
        assert_eq!(confirm.unsubscribe, None);
    }
}

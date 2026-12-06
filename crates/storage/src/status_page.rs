//! Public status pages.
//!
//! A page is served at its slug, and optionally at a custom hostname. Both
//! are unique across all accounts, because they are what a visitor's request
//! is routed by. Storage validates and normalises them: slugs are lowercase,
//! and hostnames are lowercased before storing and looking up.

use uptimeworker_core::{MonitorId, Timestamp};

use crate::account::MAX_NAME_BYTES;
use crate::error::StorageError;
use crate::id::{AccountId, StatusPageId};

/// A status page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusPage {
    pub id: StatusPageId,
    pub account: AccountId,
    pub slug: String,
    pub title: String,
    pub description: String,
    /// Unpublished pages are visible to the account's users only. Lookups by
    /// slug or hostname return them too; the web crate checks this flag.
    pub published: bool,
    pub custom_hostname: Option<String>,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

/// A status page's editable fields, for create and update.
#[derive(Debug, Clone)]
pub struct StatusPageInput {
    pub slug: String,
    pub title: String,
    pub description: String,
    pub published: bool,
    pub custom_hostname: Option<String>,
}

/// A monitor shown on a status page. Order is the order of the list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusPageMonitor {
    pub monitor: MonitorId,
    /// Shown instead of the monitor's own name, which may be internal.
    pub display_name: Option<String>,
}

/// Longest description, in bytes.
pub const MAX_DESCRIPTION_BYTES: usize = 5_000;
/// Most monitors on one page.
pub const MAX_PAGE_MONITORS: usize = 500;

impl StatusPageInput {
    /// Checks the fields and returns the input with the hostname lowercased.
    pub(crate) fn normalized(&self) -> Result<Self, StorageError> {
        if !is_valid_slug(&self.slug) {
            return Err(StorageError::Invalid(
                "the slug must be 1-63 lowercase letters, digits or inner hyphens",
            ));
        }
        crate::account::check_name(&self.title)?;
        if self.description.len() > MAX_DESCRIPTION_BYTES {
            return Err(StorageError::Invalid("the description is too long"));
        }
        let custom_hostname = match &self.custom_hostname {
            None => None,
            Some(host) => Some(normalize_hostname(host)?),
        };
        Ok(Self {
            custom_hostname,
            ..self.clone()
        })
    }
}

/// Whether `slug` is a DNS-label-like slug: 1–63 of `a-z`, `0-9` and `-`,
/// not starting or ending with `-`.
pub fn is_valid_slug(slug: &str) -> bool {
    is_label(slug) && !slug.bytes().any(|b| b.is_ascii_uppercase())
}

fn is_label(label: &str) -> bool {
    (1..=63).contains(&label.len())
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        && !label.starts_with('-')
        && !label.ends_with('-')
}

/// Lowercases a hostname and checks it has two or more DNS labels and a
/// non-numeric top-level label. Accepts one trailing dot.
pub fn normalize_hostname(host: &str) -> Result<String, StorageError> {
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    let labels: Vec<&str> = host.split('.').collect();
    let valid = host.len() <= 253
        && labels.len() >= 2
        && labels.iter().all(|label| is_label(label))
        && labels
            .last()
            .is_some_and(|tld| !tld.bytes().all(|b| b.is_ascii_digit()));
    if valid {
        Ok(host)
    } else {
        Err(StorageError::Invalid("the hostname is not valid"))
    }
}

pub(crate) fn check_display_name(name: Option<&str>) -> Result<(), StorageError> {
    match name {
        Some(name) if name.trim().is_empty() || name.len() > MAX_NAME_BYTES => {
            Err(StorageError::Invalid("a display name is empty or too long"))
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slugs() {
        for good in ["a", "status", "acme-prod", "0", &"a".repeat(63)] {
            assert!(is_valid_slug(good), "{good:?}");
        }
        for bad in ["", "-a", "a-", "Acme", "a_b", "a.b", "ä", &"a".repeat(64)] {
            assert!(!is_valid_slug(bad), "{bad:?}");
        }
    }

    #[test]
    fn hostnames() {
        assert_eq!(
            normalize_hostname("Status.Example.COM.").unwrap(),
            "status.example.com"
        );
        for bad in [
            "localhost",
            "example..com",
            "-a.example.com",
            "1.2.3.4",
            "a b.com",
            "exa_mple.com",
            "",
        ] {
            assert!(normalize_hostname(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn input_is_normalized() {
        let input = StatusPageInput {
            slug: "acme".into(),
            title: "Acme".into(),
            description: String::new(),
            published: true,
            custom_hostname: Some("STATUS.acme.io".into()),
        };
        assert_eq!(
            input.normalized().unwrap().custom_hostname.as_deref(),
            Some("status.acme.io")
        );
        let bad = StatusPageInput {
            title: " ".into(),
            ..input
        };
        assert!(bad.normalized().is_err());
    }
}

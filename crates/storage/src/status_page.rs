//! Public status pages.
//!
//! A page is served at its slug, and optionally at a custom hostname. Both
//! are unique across all accounts, because they are what a visitor's request
//! is routed by. Storage validates and normalises them: slugs are lowercase,
//! and hostnames are lowercased before storing and looking up.
//!
//! A page lists monitors under named, ordered sections
//! ([`StatusPageSection`]). Pages made before sections existed have one
//! untitled section holding all their monitors.
//! [`set_status_page_monitors`](crate::Storage::set_status_page_monitors)
//! and [`status_page_monitors`](crate::Storage::status_page_monitors) still
//! work on the flat list: setting one replaces the sections with a single
//! section, keeping the first section's name.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uptimefish_core::{MonitorId, Timestamp};

use crate::account::MAX_NAME_BYTES;
use crate::error::StorageError;
use crate::id::{AccountId, SectionId, StatusPageId};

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
    /// Which uptime bars the page shows.
    pub bar_window: BarWindow,
    /// The page's look: plain (the default) or the Uptime Fish look.
    pub look: PageLook,
    /// Whether visitors may subscribe by email. Subscribing also needs the
    /// server to have SMTP configured.
    pub subscriptions_enabled: bool,
    /// Whether the page shows the account's theme pack (the setting
    /// `appearance.theme`). Packs apply to the fish look only.
    pub use_theme: bool,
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
    /// The uptime bars to save, or `None` to leave them: hourly for a new
    /// page, and on an update whatever the stored page has when the write
    /// happens, so leaving them out never undoes a concurrent change.
    pub bar_window: Option<BarWindow>,
    /// The look to save, or `None` to leave it: plain for a new page, and
    /// on an update whatever the stored page has when the write happens,
    /// so leaving it out never undoes a concurrent change.
    pub look: Option<PageLook>,
    /// Whether visitors may subscribe, or `None` to leave it: off for a new
    /// page, and on an update whatever the stored page has when the write
    /// happens.
    pub subscriptions_enabled: Option<bool>,
    /// Whether the page shows the account's theme pack, or `None` to leave
    /// it: off for a new page, and on an update whatever the stored page
    /// has when the write happens.
    pub use_theme: Option<bool>,
}

/// The uptime bars a status page shows for each monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum BarWindow {
    /// 24 hourly bars for the last 24 hours. The default for new pages.
    #[default]
    #[serde(rename = "24h")]
    Hours24,
    /// 90 daily bars for the last 90 UTC days. Pages made before the
    /// setting existed keep this.
    #[serde(rename = "90d")]
    Days90,
}

impl BarWindow {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hours24 => "24h",
            Self::Days90 => "90d",
        }
    }
}

impl fmt::Display for BarWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for BarWindow {
    type Err = StorageError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "24h" => Ok(Self::Hours24),
            "90d" => Ok(Self::Days90),
            _ => Err(StorageError::Invalid("unknown bar window")),
        }
    }
}

/// A status page's look. Visitors' own preferences never change it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PageLook {
    /// The neutral look. The default, and what pages made before the
    /// setting existed keep.
    #[default]
    Plain,
    /// The Uptime Fish look: a tinted palette, a wave and the fish badge.
    Fish,
}

impl PageLook {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Plain => "plain",
            Self::Fish => "fish",
        }
    }
}

impl fmt::Display for PageLook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for PageLook {
    type Err = StorageError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "plain" => Ok(Self::Plain),
            "fish" => Ok(Self::Fish),
            _ => Err(StorageError::Invalid("unknown look")),
        }
    }
}

/// A named, ordered group of monitors on a status page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusPageSection {
    pub id: SectionId,
    /// Shown as the section's heading. Empty shows no heading.
    pub name: String,
    /// In display order.
    pub monitors: Vec<StatusPageMonitor>,
}

/// A section to store, for
/// [`set_status_page_sections`](crate::Storage::set_status_page_sections).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SectionInput {
    pub name: String,
    pub monitors: Vec<StatusPageMonitor>,
}

/// What a page shows, for
/// [`replace_status_page`](crate::Storage::replace_status_page).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageLayout {
    /// One section, named like the page's first section was.
    Monitors(Vec<StatusPageMonitor>),
    Sections(Vec<SectionInput>),
}

impl PageLayout {
    /// Checks the layout without the database: `Invalid` for too many
    /// sections or monitors, a monitor listed twice, or a name too long.
    pub fn check(&self) -> Result<(), StorageError> {
        match self {
            Self::Monitors(monitors) => check_sections(&[SectionInput {
                name: String::new(),
                monitors: monitors.clone(),
            }]),
            Self::Sections(sections) => check_sections(sections),
        }
    }
}

fn check_sections(sections: &[SectionInput]) -> Result<(), StorageError> {
    if sections.len() > MAX_PAGE_SECTIONS {
        return Err(StorageError::Invalid("too many sections on one page"));
    }
    let total: usize = sections.iter().map(|s| s.monitors.len()).sum();
    if total > MAX_PAGE_MONITORS {
        return Err(StorageError::Invalid("too many monitors on one page"));
    }
    let mut seen = std::collections::HashSet::new();
    for section in sections {
        check_section_name(&section.name)?;
        for entry in &section.monitors {
            if !seen.insert(entry.monitor) {
                return Err(StorageError::Invalid("a monitor is listed twice"));
            }
            check_display_name(entry.display_name.as_deref())?;
        }
    }
    Ok(())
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
/// Most sections on one page.
pub const MAX_PAGE_SECTIONS: usize = 50;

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

/// Checks a section name, which may be empty.
pub(crate) fn check_section_name(name: &str) -> Result<(), StorageError> {
    if name.len() > MAX_NAME_BYTES {
        return Err(StorageError::Invalid("a section name is too long"));
    }
    Ok(())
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
    fn bar_windows_round_trip() {
        for window in [BarWindow::Hours24, BarWindow::Days90] {
            assert_eq!(window.as_str().parse::<BarWindow>().unwrap(), window);
            assert_eq!(
                serde_json::to_value(window).unwrap(),
                serde_json::json!(window.as_str())
            );
        }
        assert!("7d".parse::<BarWindow>().is_err());
        assert_eq!(BarWindow::default(), BarWindow::Hours24);
    }

    #[test]
    fn looks_round_trip() {
        for look in [PageLook::Plain, PageLook::Fish] {
            assert_eq!(look.as_str().parse::<PageLook>().unwrap(), look);
            assert_eq!(
                serde_json::to_value(look).unwrap(),
                serde_json::json!(look.as_str())
            );
        }
        assert!("Fish".parse::<PageLook>().is_err());
        assert_eq!(PageLook::default(), PageLook::Plain);
    }

    #[test]
    fn input_is_normalized() {
        let input = StatusPageInput {
            slug: "acme".into(),
            title: "Acme".into(),
            description: String::new(),
            published: true,
            custom_hostname: Some("STATUS.acme.io".into()),
            bar_window: Some(BarWindow::Hours24),
            look: Default::default(),
            subscriptions_enabled: Some(false),
            use_theme: None,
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

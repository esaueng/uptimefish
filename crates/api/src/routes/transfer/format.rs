//! Portable JSON format for exporting and importing an account's configuration,
//! plus the structured report returned by every import.

use std::fmt;
use std::num::NonZeroU32;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uptimefish_core::time::millis;
use uptimefish_core::{Check, Interval, Timestamp};
use uptimefish_storage::BarWindow;

/// Format identifier written into native Uptime Fish exports.
pub const EXPORT_FORMAT: &str = "uptimefish";
/// Current native export schema version.
pub const EXPORT_VERSION: u32 = 1;
/// Largest import payload accepted by the API and dashboard (10 MiB).
pub const MAX_IMPORT_BYTES: usize = 10 * 1024 * 1024;

/// A portable, name-referenced snapshot of one account's configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportBundle {
    pub format: String,
    pub version: u32,
    pub exported_at: Timestamp,
    #[serde(default)]
    pub include_secrets: bool,
    #[serde(default)]
    pub groups: Vec<ExportGroup>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub channels: Vec<ExportChannel>,
    #[serde(default)]
    pub monitors: Vec<ExportMonitor>,
    #[serde(default)]
    pub status_pages: Vec<ExportStatusPage>,
    #[serde(default)]
    pub maintenance: Vec<ExportMaintenance>,
}

/// A dashboard monitor group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportGroup {
    pub name: String,
    #[serde(default)]
    pub position: i64,
}

/// Redacted metadata for a channel exported without secrets.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportChannelRedacted {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipient_count: Option<usize>,
}

/// A notification channel. `config` holds credentials and is present only when
/// exported with `include_secrets = true`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportChannel {
    pub name: String,
    pub kind: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redacted: Option<ExportChannelRedacted>,
}

impl fmt::Debug for ExportChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExportChannel")
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("enabled", &self.enabled)
            .field("has_config", &self.config.is_some())
            .field("redacted", &self.redacted)
            .finish()
    }
}

/// A monitor with its group, tag and channel names.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportMonitor {
    pub name: String,
    pub check: Check,
    pub interval: Interval,
    #[serde(default = "default_timeout", with = "millis")]
    pub timeout: Duration,
    #[serde(default = "default_threshold")]
    pub failure_threshold: NonZeroU32,
    #[serde(default)]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub channels: Vec<String>,
}

/// A public status page and its sections. Exports made while pages had a
/// choice of looks also carry `look`, which is ignored like any other
/// unknown field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportStatusPage {
    pub slug: String,
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub published: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub custom_hostname: Option<String>,
    #[serde(default)]
    pub bar_window: BarWindow,
    #[serde(default)]
    pub subscriptions_enabled: bool,
    #[serde(default)]
    pub use_theme: bool,
    #[serde(default)]
    pub sections: Vec<ExportStatusPageSection>,
}

/// A named group of monitors on an exported status page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportStatusPageSection {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub monitors: Vec<ExportStatusPageMonitor>,
}

/// A monitor entry on an exported status page, referenced by monitor name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportStatusPageMonitor {
    pub monitor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
}

/// A one-off maintenance window, referencing monitors by name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportMaintenance {
    pub title: String,
    #[serde(default)]
    pub description: String,
    pub starts_at: Timestamp,
    pub ends_at: Timestamp,
    #[serde(default)]
    pub monitors: Vec<String>,
}

/// How an import handles items whose name (or slug) already exists in the account.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportMode {
    /// Leave existing items untouched.
    #[default]
    Skip,
    /// Update existing items with the imported settings.
    Overwrite,
}

impl ImportMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Skip => "skip",
            Self::Overwrite => "overwrite",
        }
    }
}

/// Options controlling an import run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImportOptions {
    pub mode: Option<ImportMode>,
    pub dry_run: bool,
}

/// Which backup format the importer detected.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImportSourceFormat {
    #[serde(rename = "uptimefish")]
    UptimeFish,
    #[serde(rename = "uptimeworker")]
    UptimeWorker,
    #[serde(rename = "uptime_kuma")]
    UptimeKuma,
}

impl ImportSourceFormat {
    pub const fn label(self) -> &'static str {
        match self {
            Self::UptimeFish => "Uptime Fish",
            Self::UptimeWorker => "Uptime Worker",
            Self::UptimeKuma => "Uptime Kuma",
        }
    }
}

/// Kind of object reported in an [`ImportItem`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportItemKind {
    Group,
    Tag,
    Channel,
    Monitor,
    StatusPage,
    Maintenance,
}

impl ImportItemKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Group => "Group",
            Self::Tag => "Tag",
            Self::Channel => "Channel",
            Self::Monitor => "Monitor",
            Self::StatusPage => "Status page",
            Self::Maintenance => "Maintenance",
        }
    }
}

/// Outcome of one imported object.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportItemStatus {
    Created,
    Updated,
    Reused,
    Skipped,
    Unsupported,
    Failed,
}

impl ImportItemStatus {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Created => "Created",
            Self::Updated => "Updated",
            Self::Reused => "Existing",
            Self::Skipped => "Skipped",
            Self::Unsupported => "Unsupported",
            Self::Failed => "Failed",
        }
    }
}

/// One row of the import report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportItem {
    pub kind: ImportItemKind,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_type: Option<String>,
    pub status: ImportItemStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    /// Newly issued ping URL when creating a heartbeat monitor. Shown once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ping_url: Option<String>,
}

/// Totals across an import run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportCounts {
    pub groups_created: usize,
    pub groups_reused: usize,
    pub groups_failed: usize,
    pub tags_created: usize,
    pub tags_reused: usize,
    pub tags_failed: usize,
    pub channels_created: usize,
    pub channels_updated: usize,
    pub channels_skipped: usize,
    pub channels_unsupported: usize,
    pub channels_failed: usize,
    pub monitors_created: usize,
    pub monitors_updated: usize,
    pub monitors_skipped: usize,
    pub monitors_unsupported: usize,
    pub monitors_failed: usize,
    pub status_pages_created: usize,
    pub status_pages_updated: usize,
    pub status_pages_skipped: usize,
    pub status_pages_failed: usize,
    pub maintenance_created: usize,
    pub maintenance_skipped: usize,
    pub maintenance_unsupported: usize,
    pub maintenance_failed: usize,
}

impl ImportCounts {
    pub fn total_imported(&self) -> usize {
        self.groups_created
            + self.tags_created
            + self.channels_created
            + self.channels_updated
            + self.monitors_created
            + self.monitors_updated
            + self.status_pages_created
            + self.status_pages_updated
            + self.maintenance_created
    }

    pub fn total_issues(&self) -> usize {
        self.groups_failed
            + self.tags_failed
            + self.channels_unsupported
            + self.channels_failed
            + self.monitors_unsupported
            + self.monitors_failed
            + self.status_pages_failed
            + self.maintenance_unsupported
            + self.maintenance_failed
    }
}

/// Summary returned by an import (or dry-run preview).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportReport {
    pub source_format: ImportSourceFormat,
    pub dry_run: bool,
    pub mode: ImportMode,
    pub counts: ImportCounts,
    pub items: Vec<ImportItem>,
}

const fn default_true() -> bool {
    true
}

const fn default_timeout() -> Duration {
    Duration::from_secs(10)
}

const fn default_threshold() -> NonZeroU32 {
    NonZeroU32::MIN
}

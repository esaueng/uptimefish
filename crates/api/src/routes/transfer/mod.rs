//! Portable account export and import, including migration from legacy
//! Uptime Worker (`wgsglobalservices/uptimeworker`) and Uptime Kuma JSON
//! backups.
//!
//! Exports are name-referenced JSON documents (version 1) containing groups,
//! tags, notification channels, monitors, status pages and upcoming/active
//! maintenance windows. Over HTTP, channel secrets are always left out, as
//! every other channel read does; only an operator with direct database
//! access can export them, through the `uptimefish export` command.
//!
//! Imports auto-detect native Uptime Fish exports, Uptime Worker API /
//! bundle payloads and Uptime Kuma backups, validate every item through the
//! same rules as the regular endpoints, support `dry_run` preview and
//! `skip` / `overwrite` duplicate handling, and return a per-item report.

pub mod format;
mod legacy;

use std::collections::{BTreeSet, HashMap, HashSet};

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::Value;
use uptimefish_core::{Monitor, MonitorId};
use uptimefish_notify::ChannelConfig as NotifyChannelConfig;
use uptimefish_storage::{
    ChannelId, MAX_DESCRIPTION_BYTES, MAX_LABELS, MAX_NAME_BYTES, MaintenanceFilter,
    MonitorGroupId, Page, Role, StatusPageId, TagId, is_valid_slug, normalize_hostname,
};

pub use format::{
    EXPORT_FORMAT, EXPORT_VERSION, ExportBundle, ExportChannel, ExportChannelRedacted, ExportGroup,
    ExportMaintenance, ExportMonitor, ExportStatusPage, ExportStatusPageMonitor,
    ExportStatusPageSection, ImportCounts, ImportItem, ImportItemKind, ImportItemStatus,
    ImportMode, ImportOptions, ImportReport, ImportSourceFormat, MAX_IMPORT_BYTES,
};

use self::legacy::{
    ParsedChannel, ParsedMaintenance, ParsedMonitor, ParsedStatusPage, parse_import,
};
use super::channels::{ChannelChange, create_channel, set_monitor_channels, update_channel};
use super::groups::create_monitor_group;
use super::maintenance::{MIN_WINDOW_LENGTH, WindowInput, create_window};
use super::monitors::{create_monitor, update_monitor};
use super::pages::{
    PageInput, PageMonitor, PageSection, check_shape as check_page_shape, create_status_page,
    update_status_page,
};
use crate::auth::{Admin, CurrentUser, RequireRole};
use crate::error::ApiError;
use crate::extract::{Json, Query};
use crate::state::ApiState;

/// Summary counts shown on the Settings -> Import & export page.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AccountExportCounts {
    pub monitors: usize,
    pub groups: usize,
    pub tags: usize,
    pub channels: usize,
    pub status_pages: usize,
    pub maintenance: usize,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExportQuery {}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ImportQuery {
    mode: Option<ImportMode>,
    #[serde(default)]
    dry_run: bool,
}

/// `GET /api/v1/export`.
pub(super) async fn export_handler(
    State(state): State<ApiState>,
    current: CurrentUser,
    Query(ExportQuery {}): Query<ExportQuery>,
) -> Result<Response, ApiError> {
    let bundle = export_account(&state, &current).await?;
    Ok(axum::Json(bundle).into_response())
}

/// `POST /api/v1/import`.
pub(super) async fn import_handler(
    State(state): State<ApiState>,
    current: RequireRole<Admin>,
    Query(query): Query<ImportQuery>,
    Json(payload): Json<Value>,
) -> Result<Response, ApiError> {
    let report = import_account(
        &state,
        &current,
        payload,
        ImportOptions {
            mode: query.mode,
            dry_run: query.dry_run,
        },
    )
    .await?;
    Ok((StatusCode::OK, axum::Json(report)).into_response())
}

/// Counts the exportable resources in the caller's account.
pub async fn account_counts(
    state: &ApiState,
    current: &CurrentUser,
) -> Result<AccountExportCounts, ApiError> {
    let storage = state.storage();
    let account = current.account();
    let now = state.now();
    let groups = storage.groups(account).await?.len();
    let tags = storage.tags(account).await?.len();
    let channels = storage.channels(account).await?.len();
    let monitors = storage.monitors(account).await?.len();
    let status_pages = storage.status_pages(account).await?.len();
    let maintenance = storage
        .maintenance_windows(account, MaintenanceFilter::Current(now), Page::new(1000, 0))
        .await?
        .len();
    Ok(AccountExportCounts {
        monitors,
        groups,
        tags,
        channels,
        status_pages,
        maintenance,
    })
}

/// Exports the caller's account configuration as a portable JSON bundle.
/// Notification channel secrets are left out, as every channel read leaves
/// them out.
pub async fn export_account(
    state: &ApiState,
    current: &CurrentUser,
) -> Result<ExportBundle, ApiError> {
    export_bundle(state, current, false).await
}

/// Exports like [`export_account`], with notification channel secrets.
///
/// Only for operators who already hold the database, such as the
/// `uptimefish export` command; never serve this over HTTP, where stored
/// channel secrets are write-only.
pub async fn export_account_with_secrets(
    state: &ApiState,
    current: &CurrentUser,
) -> Result<ExportBundle, ApiError> {
    current.require(Role::Owner)?;
    export_bundle(state, current, true).await
}

async fn export_bundle(
    state: &ApiState,
    current: &CurrentUser,
    include_secrets: bool,
) -> Result<ExportBundle, ApiError> {
    let storage = state.storage();
    let account = current.account();
    let now = state.now();

    let groups = storage.groups(account).await?;
    let group_names: HashMap<MonitorGroupId, String> =
        groups.iter().map(|g| (g.id, g.name.clone())).collect();

    let tags = storage.tags(account).await?;
    let tag_names: HashMap<TagId, String> = tags.iter().map(|t| (t.id, t.name.clone())).collect();

    let channels = storage.channels(account).await?;
    let export_channels: Vec<ExportChannel> = channels
        .iter()
        .map(|channel| {
            if include_secrets {
                ExportChannel {
                    name: channel.name.clone(),
                    kind: channel.kind.clone(),
                    enabled: channel.enabled,
                    config: Some(channel.config.expose().clone()),
                    redacted: None,
                }
            } else {
                let redacted =
                    serde_json::from_value::<NotifyChannelConfig>(channel.config.expose().clone())
                        .ok()
                        .map(|cfg| {
                            let info = cfg.redacted();
                            ExportChannelRedacted {
                                kind: info.kind.to_owned(),
                                recipient_count: info.recipient_count,
                            }
                        });
                ExportChannel {
                    name: channel.name.clone(),
                    kind: channel.kind.clone(),
                    enabled: channel.enabled,
                    config: None,
                    redacted,
                }
            }
        })
        .collect();

    let records = storage.monitors(account).await?;
    // Monitors are referenced by name in the bundle, and names need not be
    // unique; give repeats a suffix so each keeps its own references.
    let unique = unique_names(records.iter().map(|r| r.monitor.name.as_str()));
    let monitor_names: HashMap<MonitorId, String> =
        records.iter().map(|r| r.monitor.id).zip(unique).collect();

    let mut tags_by_monitor: HashMap<MonitorId, Vec<String>> = HashMap::new();
    for (monitor_id, tag_id) in storage.monitor_tags(account).await? {
        if let Some(name) = tag_names.get(&tag_id) {
            tags_by_monitor
                .entry(monitor_id)
                .or_default()
                .push(name.clone());
        }
    }

    let mut export_monitors = Vec::with_capacity(records.len());
    for record in &records {
        let id = record.monitor.id;
        let mut monitor_tags = tags_by_monitor.remove(&id).unwrap_or_default();
        monitor_tags.sort();
        let mut monitor_channels: Vec<String> = storage
            .monitor_channels(account, id)
            .await?
            .into_iter()
            .map(|c| c.name)
            .collect();
        monitor_channels.sort();
        export_monitors.push(ExportMonitor {
            name: monitor_names[&id].clone(),
            check: record.monitor.check.clone(),
            interval: record.monitor.interval,
            timeout: record.monitor.timeout,
            failure_threshold: record.monitor.failure_threshold,
            paused: record.monitor.paused,
            group: record.group.and_then(|gid| group_names.get(&gid).cloned()),
            tags: monitor_tags,
            channels: monitor_channels,
        });
    }

    let pages = storage.status_pages(account).await?;
    let mut export_pages = Vec::with_capacity(pages.len());
    for page in pages {
        let sections = storage.status_page_sections(account, page.id).await?;
        let export_sections = sections
            .into_iter()
            .map(|section| ExportStatusPageSection {
                name: section.name,
                monitors: section
                    .monitors
                    .into_iter()
                    .filter_map(|m| {
                        let name = monitor_names.get(&m.monitor)?.clone();
                        Some(ExportStatusPageMonitor {
                            monitor: name,
                            display_name: m.display_name,
                        })
                    })
                    .collect(),
            })
            .collect();
        export_pages.push(ExportStatusPage {
            slug: page.slug,
            title: page.title,
            description: page.description,
            published: page.published,
            custom_hostname: page.custom_hostname,
            bar_window: page.bar_window,
            look: page.look,
            subscriptions_enabled: page.subscriptions_enabled,
            use_theme: page.use_theme,
            sections: export_sections,
        });
    }

    let windows = storage
        .maintenance_windows(account, MaintenanceFilter::Current(now), Page::new(1000, 0))
        .await?;
    let export_maintenance = windows
        .into_iter()
        .map(|window| ExportMaintenance {
            title: window.title,
            description: window.description,
            starts_at: window.starts_at,
            ends_at: window.ends_at,
            monitors: window
                .monitors
                .into_iter()
                .filter_map(|mid| monitor_names.get(&mid).cloned())
                .collect(),
        })
        .collect();

    Ok(ExportBundle {
        format: EXPORT_FORMAT.to_owned(),
        version: EXPORT_VERSION,
        exported_at: now,
        include_secrets,
        groups: groups
            .into_iter()
            .map(|g| ExportGroup {
                name: g.name,
                position: g.position,
            })
            .collect(),
        tags: tags.into_iter().map(|t| t.name).collect(),
        channels: export_channels,
        monitors: export_monitors,
        status_pages: export_pages,
        maintenance: export_maintenance,
    })
}

/// Imports an Uptime Fish, Uptime Worker, or Uptime Kuma JSON payload into
/// the caller's account. Requires owner or admin.
pub async fn import_account(
    state: &ApiState,
    current: &CurrentUser,
    payload: Value,
    options: ImportOptions,
) -> Result<ImportReport, ApiError> {
    current.require(Role::Admin)?;
    let parsed = parse_import(payload).map_err(ApiError::invalid)?;
    let mode = options.mode.or(parsed.payload_mode).unwrap_or_default();
    let dry_run = options.dry_run || parsed.payload_dry_run.unwrap_or(false);
    let source_format = parsed.source_format;

    let storage = state.storage();
    let account = current.account();
    let now = state.now();

    let mut group_ids: HashMap<String, MonitorGroupId> = storage
        .groups(account)
        .await?
        .into_iter()
        .map(|g| (g.name.to_lowercase(), g.id))
        .collect();
    let mut known_groups: HashSet<String> = group_ids.keys().cloned().collect();

    let mut tag_ids: HashMap<String, TagId> = storage
        .tags(account)
        .await?
        .into_iter()
        .map(|t| (t.name.to_lowercase(), t.id))
        .collect();
    let mut known_tags: HashSet<String> = tag_ids.keys().cloned().collect();

    let mut channel_ids: HashMap<String, ChannelId> = storage
        .channels(account)
        .await?
        .into_iter()
        .map(|c| (c.name.to_lowercase(), c.id))
        .collect();
    let mut known_channels: HashSet<String> = channel_ids.keys().cloned().collect();

    let mut monitor_ids: HashMap<String, MonitorId> = storage
        .monitors(account)
        .await?
        .into_iter()
        .map(|r| (r.monitor.name.to_lowercase(), r.monitor.id))
        .collect();
    let mut known_monitors: HashSet<String> = monitor_ids.keys().cloned().collect();
    let mut planned_monitors = storage.count_monitors(account).await?;

    let mut page_ids: HashMap<String, StatusPageId> = storage
        .status_pages(account)
        .await?
        .into_iter()
        .map(|p| (p.slug.to_lowercase(), p.id))
        .collect();
    let mut planned_pages: HashSet<String> = HashSet::new();

    let mut existing_windows: HashSet<(String, i64, i64)> = storage
        .maintenance_windows(account, MaintenanceFilter::Current(now), Page::new(1000, 0))
        .await?
        .into_iter()
        .map(|w| {
            (
                w.title.to_lowercase(),
                w.starts_at.as_unix_millis(),
                w.ends_at.as_unix_millis(),
            )
        })
        .collect();

    let mut counts = ImportCounts::default();
    let mut items = Vec::new();

    // 1. Groups.
    let mut ordered_groups = parsed.groups;
    ordered_groups.sort_by_key(|g| g.position);
    for group in ordered_groups {
        let name = group.name.trim().to_owned();
        if name.is_empty() {
            continue;
        }
        let key = name.to_lowercase();
        if known_groups.contains(&key) {
            counts.groups_reused += 1;
            items.push(ImportItem {
                kind: ImportItemKind::Group,
                name,
                source_type: None,
                status: ImportItemStatus::Reused,
                reason: Some("group already exists".into()),
                warnings: Vec::new(),
                id: group_ids.get(&key).map(|id| id.get()),
                ping_url: None,
            });
            continue;
        }
        if name.len() > MAX_NAME_BYTES {
            counts.groups_failed += 1;
            items.push(ImportItem {
                kind: ImportItemKind::Group,
                name,
                source_type: None,
                status: ImportItemStatus::Failed,
                reason: Some("group name is too long".into()),
                warnings: Vec::new(),
                id: None,
                ping_url: None,
            });
            continue;
        }
        if known_groups.len() >= MAX_LABELS as usize {
            counts.groups_failed += 1;
            items.push(ImportItem {
                kind: ImportItemKind::Group,
                name,
                source_type: None,
                status: ImportItemStatus::Failed,
                reason: Some("maximum number of groups reached".into()),
                warnings: Vec::new(),
                id: None,
                ping_url: None,
            });
            continue;
        }
        if dry_run {
            known_groups.insert(key);
            counts.groups_created += 1;
            items.push(ImportItem {
                kind: ImportItemKind::Group,
                name,
                source_type: None,
                status: ImportItemStatus::Created,
                reason: None,
                warnings: Vec::new(),
                id: None,
                ping_url: None,
            });
        } else {
            match create_monitor_group(state, current, &name).await {
                Ok(created) => {
                    known_groups.insert(key.clone());
                    group_ids.insert(key, created.id);
                    counts.groups_created += 1;
                    items.push(ImportItem {
                        kind: ImportItemKind::Group,
                        name: created.name,
                        source_type: None,
                        status: ImportItemStatus::Created,
                        reason: None,
                        warnings: Vec::new(),
                        id: Some(created.id.get()),
                        ping_url: None,
                    });
                }
                Err(error) => {
                    counts.groups_failed += 1;
                    items.push(ImportItem {
                        kind: ImportItemKind::Group,
                        name,
                        source_type: None,
                        status: ImportItemStatus::Failed,
                        reason: Some(error.message().to_owned()),
                        warnings: Vec::new(),
                        id: None,
                        ping_url: None,
                    });
                }
            }
        }
    }

    // 2. Tags.
    for raw_tag in parsed.tags {
        let name = raw_tag.trim().to_owned();
        if name.is_empty() {
            continue;
        }
        let key = name.to_lowercase();
        if known_tags.contains(&key) {
            counts.tags_reused += 1;
            items.push(ImportItem {
                kind: ImportItemKind::Tag,
                name,
                source_type: None,
                status: ImportItemStatus::Reused,
                reason: Some("tag already exists".into()),
                warnings: Vec::new(),
                id: tag_ids.get(&key).map(|id| id.get()),
                ping_url: None,
            });
            continue;
        }
        if name.len() > MAX_NAME_BYTES {
            counts.tags_failed += 1;
            items.push(ImportItem {
                kind: ImportItemKind::Tag,
                name,
                source_type: None,
                status: ImportItemStatus::Failed,
                reason: Some("tag name is too long".into()),
                warnings: Vec::new(),
                id: None,
                ping_url: None,
            });
            continue;
        }
        if known_tags.len() >= MAX_LABELS as usize {
            counts.tags_failed += 1;
            items.push(ImportItem {
                kind: ImportItemKind::Tag,
                name,
                source_type: None,
                status: ImportItemStatus::Failed,
                reason: Some("maximum number of tags reached".into()),
                warnings: Vec::new(),
                id: None,
                ping_url: None,
            });
            continue;
        }
        if dry_run {
            known_tags.insert(key);
            counts.tags_created += 1;
            items.push(ImportItem {
                kind: ImportItemKind::Tag,
                name,
                source_type: None,
                status: ImportItemStatus::Created,
                reason: None,
                warnings: Vec::new(),
                id: None,
                ping_url: None,
            });
        } else {
            match storage.create_tag(account, &name, now).await {
                Ok(created) => {
                    known_tags.insert(key.clone());
                    tag_ids.insert(key, created.id);
                    counts.tags_created += 1;
                    items.push(ImportItem {
                        kind: ImportItemKind::Tag,
                        name: created.name,
                        source_type: None,
                        status: ImportItemStatus::Created,
                        reason: None,
                        warnings: Vec::new(),
                        id: Some(created.id.get()),
                        ping_url: None,
                    });
                }
                Err(error) => {
                    let api_err = ApiError::from(error);
                    counts.tags_failed += 1;
                    items.push(ImportItem {
                        kind: ImportItemKind::Tag,
                        name,
                        source_type: None,
                        status: ImportItemStatus::Failed,
                        reason: Some(api_err.message().to_owned()),
                        warnings: Vec::new(),
                        id: None,
                        ping_url: None,
                    });
                }
            }
        }
    }

    // 3. Notification channels.
    for parsed_channel in parsed.channels {
        match parsed_channel {
            ParsedChannel::Skipped {
                name,
                source_type,
                reason,
            } => {
                counts.channels_skipped += 1;
                items.push(ImportItem {
                    kind: ImportItemKind::Channel,
                    name,
                    source_type,
                    status: ImportItemStatus::Skipped,
                    reason: Some(reason),
                    warnings: Vec::new(),
                    id: None,
                    ping_url: None,
                });
            }
            ParsedChannel::Unsupported {
                name,
                source_type,
                reason,
            } => {
                counts.channels_unsupported += 1;
                items.push(ImportItem {
                    kind: ImportItemKind::Channel,
                    name,
                    source_type,
                    status: ImportItemStatus::Unsupported,
                    reason: Some(reason),
                    warnings: Vec::new(),
                    id: None,
                    ping_url: None,
                });
            }
            ParsedChannel::Failed {
                name,
                source_type,
                reason,
            } => {
                counts.channels_failed += 1;
                items.push(ImportItem {
                    kind: ImportItemKind::Channel,
                    name,
                    source_type,
                    status: ImportItemStatus::Failed,
                    reason: Some(reason),
                    warnings: Vec::new(),
                    id: None,
                    ping_url: None,
                });
            }
            ParsedChannel::Ready {
                channel,
                source_type,
                warnings,
            } => {
                let name = channel.name.trim().to_owned();
                let key = name.to_lowercase();
                let existing_id = channel_ids.get(&key).copied();
                let exists = known_channels.contains(&key);
                if exists && mode == ImportMode::Skip {
                    counts.channels_skipped += 1;
                    items.push(ImportItem {
                        kind: ImportItemKind::Channel,
                        name,
                        source_type,
                        status: ImportItemStatus::Skipped,
                        reason: Some("a channel with this name already exists".into()),
                        warnings,
                        id: existing_id.map(|id| id.get()),
                        ping_url: None,
                    });
                    continue;
                }
                let Some(config_value) = channel.config else {
                    counts.channels_skipped += 1;
                    items.push(ImportItem {
                        kind: ImportItemKind::Channel,
                        name,
                        source_type,
                        status: ImportItemStatus::Skipped,
                        reason: Some("channel configuration secrets are missing".into()),
                        warnings,
                        id: None,
                        ping_url: None,
                    });
                    continue;
                };
                if name.is_empty() || name.len() > MAX_NAME_BYTES {
                    counts.channels_failed += 1;
                    items.push(ImportItem {
                        kind: ImportItemKind::Channel,
                        name,
                        source_type,
                        status: ImportItemStatus::Failed,
                        reason: Some("channel name is empty or too long".into()),
                        warnings,
                        id: None,
                        ping_url: None,
                    });
                    continue;
                }
                match serde_json::from_value::<NotifyChannelConfig>(config_value.clone()) {
                    Ok(cfg) => {
                        if let Err(error) = cfg.validate_for(&state.config().network) {
                            counts.channels_failed += 1;
                            items.push(ImportItem {
                                kind: ImportItemKind::Channel,
                                name,
                                source_type,
                                status: ImportItemStatus::Failed,
                                reason: Some(error.to_string()),
                                warnings,
                                id: None,
                                ping_url: None,
                            });
                            continue;
                        }
                    }
                    Err(error) => {
                        counts.channels_failed += 1;
                        items.push(ImportItem {
                            kind: ImportItemKind::Channel,
                            name,
                            source_type,
                            status: ImportItemStatus::Failed,
                            reason: Some(format!("invalid channel config: {error}")),
                            warnings,
                            id: None,
                            ping_url: None,
                        });
                        continue;
                    }
                }

                if dry_run {
                    if exists {
                        counts.channels_updated += 1;
                        items.push(ImportItem {
                            kind: ImportItemKind::Channel,
                            name,
                            source_type,
                            status: ImportItemStatus::Updated,
                            reason: None,
                            warnings,
                            id: existing_id.map(|id| id.get()),
                            ping_url: None,
                        });
                    } else {
                        known_channels.insert(key);
                        counts.channels_created += 1;
                        items.push(ImportItem {
                            kind: ImportItemKind::Channel,
                            name,
                            source_type,
                            status: ImportItemStatus::Created,
                            reason: None,
                            warnings,
                            id: None,
                            ping_url: None,
                        });
                    }
                } else if let Some(id) = existing_id {
                    let change = ChannelChange {
                        name: Some(name.clone()),
                        enabled: Some(channel.enabled),
                        config: Some(config_value),
                    };
                    match update_channel(state, current, id, change).await {
                        Ok(updated) => {
                            counts.channels_updated += 1;
                            items.push(ImportItem {
                                kind: ImportItemKind::Channel,
                                name: updated.name,
                                source_type,
                                status: ImportItemStatus::Updated,
                                reason: None,
                                warnings,
                                id: Some(updated.id.get()),
                                ping_url: None,
                            });
                        }
                        Err(error) => {
                            counts.channels_failed += 1;
                            items.push(ImportItem {
                                kind: ImportItemKind::Channel,
                                name,
                                source_type,
                                status: ImportItemStatus::Failed,
                                reason: Some(error.message().to_owned()),
                                warnings,
                                id: None,
                                ping_url: None,
                            });
                        }
                    }
                } else {
                    match create_channel(state, current, &name, channel.enabled, config_value).await
                    {
                        Ok(created) => {
                            known_channels.insert(key.clone());
                            channel_ids.insert(key, created.id);
                            counts.channels_created += 1;
                            items.push(ImportItem {
                                kind: ImportItemKind::Channel,
                                name: created.name,
                                source_type,
                                status: ImportItemStatus::Created,
                                reason: None,
                                warnings,
                                id: Some(created.id.get()),
                                ping_url: None,
                            });
                        }
                        Err(error) => {
                            counts.channels_failed += 1;
                            items.push(ImportItem {
                                kind: ImportItemKind::Channel,
                                name,
                                source_type,
                                status: ImportItemStatus::Failed,
                                reason: Some(error.message().to_owned()),
                                warnings,
                                id: None,
                                ping_url: None,
                            });
                        }
                    }
                }
            }
        }
    }

    // 4. Monitors.
    for parsed_monitor in parsed.monitors {
        match parsed_monitor {
            ParsedMonitor::Unsupported {
                name,
                source_type,
                reason,
            } => {
                counts.monitors_unsupported += 1;
                items.push(ImportItem {
                    kind: ImportItemKind::Monitor,
                    name,
                    source_type,
                    status: ImportItemStatus::Unsupported,
                    reason: Some(reason),
                    warnings: Vec::new(),
                    id: None,
                    ping_url: None,
                });
            }
            ParsedMonitor::Failed {
                name,
                source_type,
                reason,
            } => {
                counts.monitors_failed += 1;
                items.push(ImportItem {
                    kind: ImportItemKind::Monitor,
                    name,
                    source_type,
                    status: ImportItemStatus::Failed,
                    reason: Some(reason),
                    warnings: Vec::new(),
                    id: None,
                    ping_url: None,
                });
            }
            ParsedMonitor::Ready {
                monitor,
                source_type,
                mut warnings,
            } => {
                let exported = *monitor;
                let name = exported.name.trim().to_owned();
                let key = name.to_lowercase();
                let existing_id = monitor_ids.get(&key).copied();
                let exists = known_monitors.contains(&key);

                if exists && mode == ImportMode::Skip {
                    counts.monitors_skipped += 1;
                    items.push(ImportItem {
                        kind: ImportItemKind::Monitor,
                        name,
                        source_type,
                        status: ImportItemStatus::Skipped,
                        reason: Some("a monitor with this name already exists".into()),
                        warnings,
                        id: existing_id.map(|id| id.get()),
                        ping_url: None,
                    });
                    continue;
                }

                let model = Monitor {
                    id: existing_id.unwrap_or(MonitorId(0)),
                    name: name.clone(),
                    check: exported.check,
                    interval: exported.interval,
                    timeout: exported.timeout,
                    failure_threshold: exported.failure_threshold,
                    paused: exported.paused,
                };
                if let Err(error) = model.validate() {
                    counts.monitors_failed += 1;
                    items.push(ImportItem {
                        kind: ImportItemKind::Monitor,
                        name,
                        source_type,
                        status: ImportItemStatus::Failed,
                        reason: Some(error.to_string()),
                        warnings,
                        id: None,
                        ping_url: None,
                    });
                    continue;
                }
                let limit_check = if exists {
                    state.config().limits.allow_settings(&model)
                } else {
                    state.config().limits.allow_new(&model, planned_monitors)
                };
                if let Err(error) = limit_check {
                    counts.monitors_failed += 1;
                    items.push(ImportItem {
                        kind: ImportItemKind::Monitor,
                        name,
                        source_type,
                        status: ImportItemStatus::Failed,
                        reason: Some(error.to_string()),
                        warnings,
                        id: None,
                        ping_url: None,
                    });
                    continue;
                }

                // Resolve group, tags, and channels (warning on missing references).
                let resolved_group = exported.group.as_ref().and_then(|group_name| {
                    let gkey = group_name.trim().to_lowercase();
                    if known_groups.contains(&gkey) {
                        group_ids.get(&gkey).copied()
                    } else {
                        warnings.push(format!("group '{group_name}' was not available"));
                        None
                    }
                });
                let mut resolved_tags = Vec::new();
                for tag_name in &exported.tags {
                    let tkey = tag_name.trim().to_lowercase();
                    if let Some(tid) = tag_ids.get(&tkey) {
                        resolved_tags.push(*tid);
                    } else if !known_tags.contains(&tkey) {
                        warnings.push(format!("tag '{tag_name}' was not available"));
                    }
                }
                let mut resolved_channels = Vec::new();
                let mut channels_missing = false;
                for channel_name in &exported.channels {
                    let ckey = channel_name.trim().to_lowercase();
                    if let Some(cid) = channel_ids.get(&ckey) {
                        resolved_channels.push(*cid);
                    } else if !known_channels.contains(&ckey) {
                        channels_missing = true;
                        warnings.push(format!(
                            "channel '{channel_name}' was not imported; link a channel manually"
                        ));
                    }
                }

                if dry_run {
                    if exists {
                        counts.monitors_updated += 1;
                        items.push(ImportItem {
                            kind: ImportItemKind::Monitor,
                            name,
                            source_type,
                            status: ImportItemStatus::Updated,
                            reason: None,
                            warnings,
                            id: existing_id.map(|id| id.get()),
                            ping_url: None,
                        });
                    } else {
                        planned_monitors = planned_monitors.saturating_add(1);
                        known_monitors.insert(key);
                        counts.monitors_created += 1;
                        items.push(ImportItem {
                            kind: ImportItemKind::Monitor,
                            name,
                            source_type,
                            status: ImportItemStatus::Created,
                            reason: None,
                            warnings,
                            id: None,
                            ping_url: None,
                        });
                    }
                    continue;
                }

                let outcome = if let Some(_id) = existing_id {
                    update_monitor(state, current, model, Some(exported.paused))
                        .await
                        .map(|(record, ping)| (record, ping, true))
                } else {
                    create_monitor(state, current, model)
                        .await
                        .map(|(record, ping)| (record, ping, false))
                };

                match outcome {
                    Ok((record, ping, was_update)) => {
                        let id = record.monitor.id;
                        if let Some(gid) = resolved_group
                            && let Err(error) = storage
                                .set_monitors_group(account, &[id], Some(gid), now)
                                .await
                        {
                            warnings.push(format!(
                                "could not assign group: {}",
                                ApiError::from(error).message()
                            ));
                        } else if was_update
                            && exported.group.is_none()
                            && record.group.is_some()
                            && let Err(error) =
                                storage.set_monitors_group(account, &[id], None, now).await
                        {
                            warnings.push(format!(
                                "could not clear group: {}",
                                ApiError::from(error).message()
                            ));
                        }
                        if (!resolved_tags.is_empty() || was_update)
                            && let Err(error) =
                                storage.set_monitor_tags(account, id, &resolved_tags).await
                        {
                            warnings.push(format!(
                                "could not apply tags: {}",
                                ApiError::from(error).message()
                            ));
                        }
                        // On an update the links become the imported set, but
                        // only when every listed channel is here: otherwise
                        // the monitor keeps the links it has, so it never
                        // loses its alerts to a channel that failed.
                        let replace_channels = if was_update {
                            !channels_missing
                        } else {
                            !resolved_channels.is_empty()
                        };
                        if was_update && channels_missing {
                            warnings.push(
                                "kept the monitor's notification channels, as not every listed channel was imported"
                                    .into(),
                            );
                        }
                        if replace_channels
                            && let Err(error) = set_monitor_channels(
                                state,
                                current,
                                id,
                                resolved_channels.into_iter().collect::<BTreeSet<_>>(),
                            )
                            .await
                        {
                            warnings.push(format!(
                                "could not link notification channels: {}",
                                error.message()
                            ));
                        }

                        if was_update {
                            counts.monitors_updated += 1;
                        } else {
                            planned_monitors = planned_monitors.saturating_add(1);
                            known_monitors.insert(key.clone());
                            monitor_ids.insert(key, id);
                            counts.monitors_created += 1;
                        }
                        items.push(ImportItem {
                            kind: ImportItemKind::Monitor,
                            name: record.monitor.name,
                            source_type,
                            status: if was_update {
                                ImportItemStatus::Updated
                            } else {
                                ImportItemStatus::Created
                            },
                            reason: None,
                            warnings,
                            id: Some(id.get()),
                            ping_url: ping.map(|p| p.ping_url().to_owned()),
                        });
                    }
                    Err(error) => {
                        counts.monitors_failed += 1;
                        items.push(ImportItem {
                            kind: ImportItemKind::Monitor,
                            name,
                            source_type,
                            status: ImportItemStatus::Failed,
                            reason: Some(error.message().to_owned()),
                            warnings,
                            id: None,
                            ping_url: None,
                        });
                    }
                }
            }
        }
    }

    // 5. Status pages.
    for parsed_page in parsed.status_pages {
        match parsed_page {
            ParsedStatusPage::Failed { name, reason } => {
                counts.status_pages_failed += 1;
                items.push(ImportItem {
                    kind: ImportItemKind::StatusPage,
                    name,
                    source_type: None,
                    status: ImportItemStatus::Failed,
                    reason: Some(reason),
                    warnings: Vec::new(),
                    id: None,
                    ping_url: None,
                });
            }
            ParsedStatusPage::Ready { page, mut warnings } => {
                let slug = page.slug.trim().to_lowercase();
                let title = page.title.trim().to_owned();
                let display_label = if title.is_empty() {
                    slug.clone()
                } else {
                    format!("{title} (/{slug})")
                };
                if !is_valid_slug(&slug) {
                    counts.status_pages_failed += 1;
                    items.push(ImportItem {
                        kind: ImportItemKind::StatusPage,
                        name: display_label,
                        source_type: None,
                        status: ImportItemStatus::Failed,
                        reason: Some(
                            "the slug must be 1-63 lowercase letters, digits or inner hyphens"
                                .into(),
                        ),
                        warnings,
                        id: None,
                        ping_url: None,
                    });
                    continue;
                }
                if title.is_empty() || title.len() > MAX_NAME_BYTES {
                    counts.status_pages_failed += 1;
                    items.push(ImportItem {
                        kind: ImportItemKind::StatusPage,
                        name: display_label,
                        source_type: None,
                        status: ImportItemStatus::Failed,
                        reason: Some("status page title is empty or too long".into()),
                        warnings,
                        id: None,
                        ping_url: None,
                    });
                    continue;
                }
                if page.description.len() > MAX_DESCRIPTION_BYTES {
                    counts.status_pages_failed += 1;
                    items.push(ImportItem {
                        kind: ImportItemKind::StatusPage,
                        name: display_label,
                        source_type: None,
                        status: ImportItemStatus::Failed,
                        reason: Some("status page description is too long".into()),
                        warnings,
                        id: None,
                        ping_url: None,
                    });
                    continue;
                }
                if let Some(host) = &page.custom_hostname
                    && normalize_hostname(host).is_err()
                {
                    counts.status_pages_failed += 1;
                    items.push(ImportItem {
                        kind: ImportItemKind::StatusPage,
                        name: display_label,
                        source_type: None,
                        status: ImportItemStatus::Failed,
                        reason: Some(format!("custom hostname '{host}' is not valid")),
                        warnings,
                        id: None,
                        ping_url: None,
                    });
                    continue;
                }

                let existing_id = page_ids.get(&slug).copied();
                // A dry run saves nothing, so remember its planned slugs to
                // predict a repeat the way a real import treats it.
                let planned = planned_pages.contains(&slug);
                if (existing_id.is_some() || planned) && mode == ImportMode::Skip {
                    counts.status_pages_skipped += 1;
                    items.push(ImportItem {
                        kind: ImportItemKind::StatusPage,
                        name: display_label,
                        source_type: None,
                        status: ImportItemStatus::Skipped,
                        reason: Some("a status page with this slug already exists".into()),
                        warnings,
                        id: existing_id.map(|id| id.get()),
                        ping_url: None,
                    });
                    continue;
                }

                let mut seen_on_page = HashSet::new();
                let mut sections = Vec::new();
                let mut bad_display_name = None;
                for section in page.sections {
                    let mut monitors = Vec::new();
                    for entry in section.monitors {
                        let mkey = entry.monitor.trim().to_lowercase();
                        if !seen_on_page.insert(mkey.clone()) {
                            continue;
                        }
                        // Checked here as well as by the page itself, so the
                        // reason names the monitor as the file does: a
                        // monitor a dry run plans to create has no id yet.
                        if bad_display_name.is_none()
                            && entry.display_name.as_deref().is_some_and(|name| {
                                name.trim().is_empty() || name.trim().len() > MAX_NAME_BYTES
                            })
                        {
                            bad_display_name = Some(format!(
                                "the display name of monitor '{}' is empty or too long",
                                entry.monitor.trim()
                            ));
                        }
                        if let Some(mid) = monitor_ids.get(&mkey) {
                            monitors.push(PageMonitor {
                                monitor: *mid,
                                display_name: entry.display_name,
                            });
                        } else if dry_run && known_monitors.contains(&mkey) {
                            // A monitor the dry run plans to create has no id
                            // yet; keep its entry so the page's checks see it
                            // as the import will. Nothing is stored.
                            monitors.push(PageMonitor {
                                monitor: MonitorId(0),
                                display_name: entry.display_name,
                            });
                        } else if !known_monitors.contains(&mkey) {
                            warnings.push(format!(
                                "monitor '{}' was not imported and was omitted from this status page",
                                entry.monitor
                            ));
                        }
                    }
                    if !monitors.is_empty() || !section.name.trim().is_empty() {
                        sections.push(PageSection {
                            name: section.name,
                            monitors,
                        });
                    }
                }

                if let Some(reason) = bad_display_name {
                    counts.status_pages_failed += 1;
                    items.push(ImportItem {
                        kind: ImportItemKind::StatusPage,
                        name: display_label,
                        source_type: None,
                        status: ImportItemStatus::Failed,
                        reason: Some(reason),
                        warnings,
                        id: None,
                        ping_url: None,
                    });
                    continue;
                }

                let input = PageInput {
                    slug: slug.clone(),
                    title,
                    description: page.description,
                    published: page.published,
                    custom_hostname: page.custom_hostname,
                    monitors: Vec::new(),
                    sections: Some(sections),
                    bar_window: Some(page.bar_window),
                    look: Some(page.look),
                    subscriptions_enabled: Some(page.subscriptions_enabled),
                    use_theme: Some(page.use_theme),
                };

                if dry_run {
                    // Refuse what the import would refuse, so a page that
                    // would fail neither counts nor holds its slug.
                    if let Err(error) = check_page_shape(state, &input) {
                        counts.status_pages_failed += 1;
                        items.push(ImportItem {
                            kind: ImportItemKind::StatusPage,
                            name: display_label,
                            source_type: None,
                            status: ImportItemStatus::Failed,
                            reason: Some(error.message().to_owned()),
                            warnings,
                            id: None,
                            ping_url: None,
                        });
                        continue;
                    }
                    if existing_id.is_some() || !planned_pages.insert(slug.clone()) {
                        counts.status_pages_updated += 1;
                        items.push(ImportItem {
                            kind: ImportItemKind::StatusPage,
                            name: display_label,
                            source_type: None,
                            status: ImportItemStatus::Updated,
                            reason: None,
                            warnings,
                            id: existing_id.map(|id| id.get()),
                            ping_url: None,
                        });
                    } else {
                        counts.status_pages_created += 1;
                        items.push(ImportItem {
                            kind: ImportItemKind::StatusPage,
                            name: display_label,
                            source_type: None,
                            status: ImportItemStatus::Created,
                            reason: None,
                            warnings,
                            id: None,
                            ping_url: None,
                        });
                    }
                    continue;
                }

                let result = if let Some(id) = existing_id {
                    update_status_page(state, current, id, input)
                        .await
                        .map(|p| (p, true))
                } else {
                    create_status_page(state, current, input)
                        .await
                        .map(|p| (p, false))
                };

                match result {
                    Ok((saved, was_update)) => {
                        if was_update {
                            counts.status_pages_updated += 1;
                        } else {
                            page_ids.insert(slug, saved.id);
                            counts.status_pages_created += 1;
                        }
                        items.push(ImportItem {
                            kind: ImportItemKind::StatusPage,
                            name: display_label,
                            source_type: None,
                            status: if was_update {
                                ImportItemStatus::Updated
                            } else {
                                ImportItemStatus::Created
                            },
                            reason: None,
                            warnings,
                            id: Some(saved.id.get()),
                            ping_url: None,
                        });
                    }
                    Err(error) => {
                        counts.status_pages_failed += 1;
                        items.push(ImportItem {
                            kind: ImportItemKind::StatusPage,
                            name: display_label,
                            source_type: None,
                            status: ImportItemStatus::Failed,
                            reason: Some(error.message().to_owned()),
                            warnings,
                            id: None,
                            ping_url: None,
                        });
                    }
                }
            }
        }
    }

    // 6. Maintenance windows.
    let min_window_ms = i64::try_from(MIN_WINDOW_LENGTH.as_millis()).unwrap_or(60_000);
    for parsed_window in parsed.maintenance {
        match parsed_window {
            ParsedMaintenance::Unsupported {
                name,
                source_type,
                reason,
            } => {
                counts.maintenance_unsupported += 1;
                items.push(ImportItem {
                    kind: ImportItemKind::Maintenance,
                    name,
                    source_type,
                    status: ImportItemStatus::Unsupported,
                    reason: Some(reason),
                    warnings: Vec::new(),
                    id: None,
                    ping_url: None,
                });
            }
            ParsedMaintenance::Failed { name, reason } => {
                counts.maintenance_failed += 1;
                items.push(ImportItem {
                    kind: ImportItemKind::Maintenance,
                    name,
                    source_type: None,
                    status: ImportItemStatus::Failed,
                    reason: Some(reason),
                    warnings: Vec::new(),
                    id: None,
                    ping_url: None,
                });
            }
            ParsedMaintenance::Ready {
                window,
                mut warnings,
            } => {
                let title = window.title.trim().to_owned();
                if window.ends_at <= now {
                    counts.maintenance_skipped += 1;
                    items.push(ImportItem {
                        kind: ImportItemKind::Maintenance,
                        name: title,
                        source_type: None,
                        status: ImportItemStatus::Skipped,
                        reason: Some("maintenance window has already ended".into()),
                        warnings,
                        id: None,
                        ping_url: None,
                    });
                    continue;
                }
                let duration_ms = window
                    .ends_at
                    .as_unix_millis()
                    .saturating_sub(window.starts_at.as_unix_millis());
                if duration_ms < min_window_ms {
                    counts.maintenance_failed += 1;
                    items.push(ImportItem {
                        kind: ImportItemKind::Maintenance,
                        name: title,
                        source_type: None,
                        status: ImportItemStatus::Failed,
                        reason: Some("maintenance window must last at least 1 minute".into()),
                        warnings,
                        id: None,
                        ping_url: None,
                    });
                    continue;
                }
                let dedup_key = (
                    title.to_lowercase(),
                    window.starts_at.as_unix_millis(),
                    window.ends_at.as_unix_millis(),
                );
                if existing_windows.contains(&dedup_key) {
                    counts.maintenance_skipped += 1;
                    items.push(ImportItem {
                        kind: ImportItemKind::Maintenance,
                        name: title,
                        source_type: None,
                        status: ImportItemStatus::Skipped,
                        reason: Some("a matching maintenance window already exists".into()),
                        warnings,
                        id: None,
                        ping_url: None,
                    });
                    continue;
                }

                let mut resolved_monitors = Vec::new();
                for mname in &window.monitors {
                    let mkey = mname.trim().to_lowercase();
                    if let Some(mid) = monitor_ids.get(&mkey) {
                        resolved_monitors.push(*mid);
                    } else if !known_monitors.contains(&mkey) {
                        warnings.push(format!(
                            "monitor '{mname}' was not imported and was omitted from this window"
                        ));
                    }
                }

                if dry_run {
                    existing_windows.insert(dedup_key);
                    counts.maintenance_created += 1;
                    items.push(ImportItem {
                        kind: ImportItemKind::Maintenance,
                        name: title,
                        source_type: None,
                        status: ImportItemStatus::Created,
                        reason: None,
                        warnings,
                        id: None,
                        ping_url: None,
                    });
                    continue;
                }

                let input = WindowInput {
                    title: title.clone(),
                    description: window.description,
                    starts_at: window.starts_at,
                    ends_at: window.ends_at,
                    monitors: resolved_monitors,
                };
                match create_window(state, current, input).await {
                    Ok(created) => {
                        existing_windows.insert(dedup_key);
                        counts.maintenance_created += 1;
                        items.push(ImportItem {
                            kind: ImportItemKind::Maintenance,
                            name: created.title,
                            source_type: None,
                            status: ImportItemStatus::Created,
                            reason: None,
                            warnings,
                            id: Some(created.id.get()),
                            ping_url: None,
                        });
                    }
                    Err(error) => {
                        counts.maintenance_failed += 1;
                        items.push(ImportItem {
                            kind: ImportItemKind::Maintenance,
                            name: title,
                            source_type: None,
                            status: ImportItemStatus::Failed,
                            reason: Some(error.message().to_owned()),
                            warnings,
                            id: None,
                            ping_url: None,
                        });
                    }
                }
            }
        }
    }

    Ok(ImportReport {
        source_format,
        dry_run,
        mode,
        counts,
        items,
    })
}

/// Makes names unique, ignoring case, in their order: a repeat gets the
/// first free suffix ` (2)`, ` (3)`, ….
pub(super) fn unique_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let names: Vec<&str> = names.into_iter().map(str::trim).collect();
    let mut taken: HashSet<String> = HashSet::new();
    let mut out = Vec::with_capacity(names.len());
    // Names that appear once keep their spelling even when a suffixed
    // repeat earlier in the list could have claimed it.
    let mut counts: HashMap<String, usize> = HashMap::new();
    for name in &names {
        *counts.entry(name.to_lowercase()).or_default() += 1;
    }
    for name in names {
        let key = name.to_lowercase();
        if taken.insert(key.clone()) {
            out.push(name.to_owned());
            continue;
        }
        let mut n = 2usize;
        loop {
            let candidate = format!("{name} ({n})");
            let candidate_key = candidate.to_lowercase();
            if !counts.contains_key(&candidate_key) && taken.insert(candidate_key) {
                out.push(candidate);
                break;
            }
            n += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::unique_names;

    #[test]
    fn repeated_names_get_a_suffix_that_no_other_name_uses() {
        assert_eq!(
            unique_names(["API", "api", "API (2)", "Web", "API"]),
            ["API", "api (3)", "API (2)", "Web", "API (4)"]
        );
    }
}

//! Parses native Uptime Fish exports as well as legacy Uptime Worker
//! (`wgsglobalservices/uptimeworker`) and Uptime Kuma JSON payloads into a
//! common import plan.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::num::NonZeroU32;
use std::time::Duration;

use serde_json::{Map, Value};
use uptimefish_core::monitor::{MAX_TIMEOUT, MIN_TIMEOUT};
use uptimefish_core::{
    Check, DnsCheck, DnsRecordType, HeartbeatCheck, HttpCheck, HttpMethod, Interval, JsonExpect,
    JsonMatch, KeywordMatch, StatusRange, TcpCheck, Timestamp, TlsCheck,
};
use uptimefish_storage::{BarWindow, PageLook, is_valid_slug, normalize_hostname};
use url::Url;

use super::format::{
    EXPORT_FORMAT, EXPORT_VERSION, ExportBundle, ExportChannel, ExportGroup, ExportMaintenance,
    ExportMonitor, ExportStatusPage, ExportStatusPageMonitor, ExportStatusPageSection, ImportMode,
    ImportSourceFormat,
};

const UPTIME_WORKER_REDACTED_SECRET: &str = "__UPTIME_WORKER_NOTIFICATION_SECRET_STORED__";
const DEFAULT_INTERVAL_SECS: u32 = 60;
const DEFAULT_TIMEOUT_SECS: u64 = 10;
const DEFAULT_TLS_MIN_DAYS: u32 = 14;
const DEFAULT_HEARTBEAT_GRACE_SECS: u64 = 60;

/// Everything parsed from an import payload before touching storage.
#[derive(Debug)]
pub(super) struct ParsedImport {
    pub source_format: ImportSourceFormat,
    /// Duplicate-handling mode requested inside the payload, if any.
    pub payload_mode: Option<ImportMode>,
    pub payload_dry_run: Option<bool>,
    pub groups: Vec<ExportGroup>,
    pub tags: Vec<String>,
    pub channels: Vec<ParsedChannel>,
    pub monitors: Vec<ParsedMonitor>,
    pub status_pages: Vec<ParsedStatusPage>,
    pub maintenance: Vec<ParsedMaintenance>,
}

#[derive(Debug)]
pub(super) enum ParsedChannel {
    Ready {
        channel: ExportChannel,
        source_type: Option<String>,
        warnings: Vec<String>,
    },
    Skipped {
        name: String,
        source_type: Option<String>,
        reason: String,
    },
    Unsupported {
        name: String,
        source_type: Option<String>,
        reason: String,
    },
    Failed {
        name: String,
        source_type: Option<String>,
        reason: String,
    },
}

#[derive(Debug)]
pub(super) enum ParsedMonitor {
    Ready {
        monitor: Box<ExportMonitor>,
        source_type: Option<String>,
        warnings: Vec<String>,
    },
    Unsupported {
        name: String,
        source_type: Option<String>,
        reason: String,
    },
    Failed {
        name: String,
        source_type: Option<String>,
        reason: String,
    },
}

#[derive(Debug)]
pub(super) enum ParsedStatusPage {
    Ready {
        page: ExportStatusPage,
        warnings: Vec<String>,
    },
    Failed {
        name: String,
        reason: String,
    },
}

#[derive(Debug)]
pub(super) enum ParsedMaintenance {
    Ready {
        window: ExportMaintenance,
        warnings: Vec<String>,
    },
    Unsupported {
        name: String,
        source_type: Option<String>,
        reason: String,
    },
    Failed {
        name: String,
        reason: String,
    },
}

/// Parses an Uptime Fish, Uptime Worker, or Uptime Kuma JSON payload.
pub(super) fn parse_import(value: Value) -> Result<ParsedImport, String> {
    let (inner, payload_mode, payload_dry_run) = unwrap_envelope(value)?;

    if let Some(obj) = inner.as_object() {
        if obj.get("format").and_then(Value::as_str) == Some(EXPORT_FORMAT) {
            return parse_native(inner, payload_mode, payload_dry_run);
        }
        if obj.contains_key("monitorList") || obj.contains_key("notificationList") {
            return parse_legacy_object(
                obj,
                ImportSourceFormat::UptimeKuma,
                payload_mode,
                payload_dry_run,
            );
        }
        if obj.contains_key("monitors")
            || obj.contains_key("notifications")
            || obj.contains_key("statusPages")
            || obj.contains_key("statusPageDetails")
            || obj.contains_key("maintenances")
            || obj.contains_key("tags")
        {
            return parse_legacy_object(
                obj,
                ImportSourceFormat::UptimeWorker,
                payload_mode,
                payload_dry_run,
            );
        }
        return Err("unrecognized JSON export format: expected an Uptime Fish export, an Uptime Worker export/API response, or an Uptime Kuma backup".into());
    }

    if let Some(array) = inner.as_array() {
        let mut synthetic = Map::new();
        synthetic.insert("monitors".into(), Value::Array(array.clone()));
        return parse_legacy_object(
            &synthetic,
            ImportSourceFormat::UptimeWorker,
            payload_mode,
            payload_dry_run,
        );
    }

    Err("import payload must be a JSON object or an array of monitors".into())
}

fn unwrap_envelope(value: Value) -> Result<(Value, Option<ImportMode>, Option<bool>), String> {
    let Some(obj) = value.as_object() else {
        return Ok((value, None, None));
    };

    let mode = match obj
        .get("mode")
        .or_else(|| obj.get("importHandle"))
        .and_then(Value::as_str)
    {
        Some(raw) => Some(parse_mode_str(raw)?),
        None => None,
    };
    let dry_run = obj.get("dry_run").and_then(Value::as_bool);

    // Explicit `{ "data": ... }` wrapper (used by API clients or nested JSON).
    if let Some(data) = obj.get("data")
        && (data.is_object() || data.is_array())
        && !obj.contains_key("format")
        && !obj.contains_key("monitors")
        && !obj.contains_key("monitorList")
    {
        return Ok((data.clone(), mode, dry_run));
    }

    Ok((value, mode, dry_run))
}

fn parse_mode_str(raw: &str) -> Result<ImportMode, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "skip" | "keep" => Ok(ImportMode::Skip),
        "overwrite" | "replace" => Ok(ImportMode::Overwrite),
        other => Err(format!(
            "unknown import mode '{other}' (expected 'skip' or 'overwrite')"
        )),
    }
}

fn parse_native(
    value: Value,
    payload_mode: Option<ImportMode>,
    payload_dry_run: Option<bool>,
) -> Result<ParsedImport, String> {
    let version = value
        .get("version")
        .and_then(Value::as_u64)
        .ok_or_else(|| "Uptime Fish export is missing a numeric 'version' field".to_owned())?;
    if version != u64::from(EXPORT_VERSION) {
        return Err(format!(
            "unsupported Uptime Fish export version {version} (this server supports version {EXPORT_VERSION})"
        ));
    }

    let bundle: ExportBundle = serde_json::from_value(value)
        .map_err(|error| format!("invalid Uptime Fish export: {error}"))?;

    let channels = bundle
        .channels
        .into_iter()
        .map(|channel| {
            let source_type = Some(channel.kind.clone());
            if channel.config.is_none() {
                ParsedChannel::Skipped {
                    name: channel.name,
                    source_type,
                    reason: "channel was exported without secrets; recreate or re-export with secrets included"
                        .into(),
                }
            } else {
                ParsedChannel::Ready {
                    channel,
                    source_type,
                    warnings: Vec::new(),
                }
            }
        })
        .collect();

    let monitors = bundle
        .monitors
        .into_iter()
        .map(|monitor| {
            let source_type = Some(check_type_label(&monitor.check).to_owned());
            ParsedMonitor::Ready {
                monitor: Box::new(monitor),
                source_type,
                warnings: Vec::new(),
            }
        })
        .collect();

    let status_pages = bundle
        .status_pages
        .into_iter()
        .map(|page| ParsedStatusPage::Ready {
            page,
            warnings: Vec::new(),
        })
        .collect();

    let maintenance = bundle
        .maintenance
        .into_iter()
        .map(|window| ParsedMaintenance::Ready {
            window,
            warnings: Vec::new(),
        })
        .collect();

    Ok(ParsedImport {
        source_format: ImportSourceFormat::UptimeFish,
        payload_mode,
        payload_dry_run,
        groups: bundle.groups,
        tags: bundle.tags,
        channels,
        monitors,
        status_pages,
        maintenance,
    })
}

fn check_type_label(check: &Check) -> &'static str {
    match check {
        Check::Http(_) => "http",
        Check::Keyword { .. } => "keyword",
        Check::Json { .. } => "json",
        Check::Tcp(_) => "tcp",
        Check::Dns(_) => "dns",
        Check::Tls(_) => "tls",
        Check::Heartbeat(_) => "heartbeat",
    }
}

fn parse_legacy_object(
    root: &Map<String, Value>,
    source_format: ImportSourceFormat,
    payload_mode: Option<ImportMode>,
    payload_dry_run: Option<bool>,
) -> Result<ParsedImport, String> {
    let raw_monitors = root
        .get("monitors")
        .or_else(|| root.get("monitorList"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);

    // 1. Collect legacy tags from top-level `tags` and per-monitor `tags`.
    let mut tag_set: BTreeSet<String> = BTreeSet::new();
    let mut tags: Vec<String> = Vec::new();
    let mut push_tag = |name: String| {
        let trimmed = name.trim();
        if !trimmed.is_empty() && tag_set.insert(trimmed.to_lowercase()) {
            tags.push(trimmed.to_owned());
        }
    };
    if let Some(raw_tags) = root.get("tags").and_then(Value::as_array) {
        for entry in raw_tags {
            if let Some(name) = entry
                .as_str()
                .or_else(|| entry.get("name").and_then(Value::as_str))
            {
                push_tag(name.to_owned());
            }
        }
    }

    // 2. Collect legacy notification channels and build an id -> channel name index.
    let raw_notifications = root
        .get("notifications")
        .or_else(|| root.get("notificationList"))
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let mut notification_names_by_id: HashMap<i64, String> = HashMap::new();
    let mut channels: Vec<ParsedChannel> = Vec::new();
    for entry in raw_notifications {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let (parsed, id, name) = parse_legacy_notification(obj);
        if let (Some(id), Some(name)) = (id, name) {
            notification_names_by_id.insert(id, name);
        }
        channels.push(parsed);
    }

    // 3. Index `type == "group"` rows and resolve nested group paths.
    let mut group_nodes: HashMap<i64, (String, Option<i64>)> = HashMap::new();
    let mut group_order: Vec<i64> = Vec::new();
    let mut monitor_names_by_id: HashMap<i64, String> = HashMap::new();

    // Status pages and maintenance refer to monitors by name once imported,
    // and two legacy monitors may share one; give repeats a suffix so each
    // keeps its own references.
    let named: Vec<(usize, String)> = raw_monitors
        .iter()
        .enumerate()
        .filter_map(|(index, entry)| {
            let obj = entry.as_object()?;
            if str_field(obj, &["type"]).is_some_and(|t| t.eq_ignore_ascii_case("group")) {
                return None;
            }
            let name = str_field(obj, &["name"])?;
            (!name.trim().is_empty()).then_some((index, name))
        })
        .collect();
    // A reference by name alone cannot tell repeats apart.
    let mut name_counts: HashMap<String, usize> = HashMap::new();
    for (_, name) in &named {
        *name_counts.entry(name.trim().to_lowercase()).or_default() += 1;
    }
    let ambiguous_names: HashSet<String> = name_counts
        .into_iter()
        .filter_map(|(name, count)| (count > 1).then_some(name))
        .collect();
    let unique_monitor_names: HashMap<usize, String> = named
        .iter()
        .map(|(index, _)| *index)
        .zip(super::unique_names(named.iter().map(|(_, n)| n.as_str())))
        .collect();

    for (index, entry) in raw_monitors.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        let monitor_type = str_field(obj, &["type"]).unwrap_or_default().to_lowercase();
        let name = match unique_monitor_names.get(&index) {
            Some(unique) if monitor_type != "group" => unique.clone(),
            _ => str_field(obj, &["name"]).unwrap_or_default(),
        };
        let id = int_field(obj, &["id"]);
        if monitor_type == "group" {
            if let Some(id) = id
                && !name.is_empty()
            {
                let parent = int_field(obj, &["parent"]);
                group_nodes.insert(id, (name, parent));
                group_order.push(id);
            }
        } else if let Some(id) = id
            && !name.is_empty()
        {
            monitor_names_by_id.insert(id, name);
        }
    }

    let mut group_path_by_id: HashMap<i64, String> = HashMap::new();
    let mut groups: Vec<ExportGroup> = Vec::new();
    let mut group_seen: BTreeSet<String> = BTreeSet::new();
    let mut add_group = |name: String| {
        let trimmed = name.trim();
        if !trimmed.is_empty() && group_seen.insert(trimmed.to_lowercase()) {
            let position = groups.len() as i64;
            groups.push(ExportGroup {
                name: trimmed.to_owned(),
                position,
            });
        }
    };

    for id in &group_order {
        if let Some(resolved) = resolve_group_path(*id, &group_nodes) {
            group_path_by_id.insert(*id, resolved.clone());
            add_group(resolved);
        }
    }

    // Also include group entries that lacked numeric IDs.
    for entry in raw_monitors {
        let Some(obj) = entry.as_object() else {
            continue;
        };
        if str_field(obj, &["type"]).is_some_and(|t| t.eq_ignore_ascii_case("group"))
            && int_field(obj, &["id"]).is_none()
            && let Some(name) = str_field(obj, &["name"])
        {
            add_group(name);
        }
    }

    // 4. Convert non-group monitors.
    let mut monitors: Vec<ParsedMonitor> = Vec::new();
    for (index, entry) in raw_monitors.iter().enumerate() {
        let Some(obj) = entry.as_object() else {
            monitors.push(ParsedMonitor::Failed {
                name: "(unnamed)".into(),
                source_type: None,
                reason: "monitor entry is not a JSON object".into(),
            });
            continue;
        };
        let raw_type = str_field(obj, &["type"]).unwrap_or_default();
        if raw_type.eq_ignore_ascii_case("group") {
            continue;
        }

        let group_name = resolve_monitor_group(obj, &group_path_by_id);
        if let Some(group) = &group_name {
            add_group(group.clone());
        }

        let monitor_tags = extract_monitor_tags(obj);
        for tag in &monitor_tags {
            push_tag(tag.clone());
        }

        let monitor_channels = extract_monitor_channels(obj, &notification_names_by_id);
        let mut parsed = parse_legacy_monitor(obj, group_name, monitor_tags, monitor_channels);
        if let Some(unique) = unique_monitor_names.get(&index) {
            match &mut parsed {
                ParsedMonitor::Ready { monitor, .. } => monitor.name.clone_from(unique),
                ParsedMonitor::Unsupported { name, .. } | ParsedMonitor::Failed { name, .. } => {
                    name.clone_from(unique);
                }
            }
        }
        monitors.push(parsed);
    }

    // 5. Convert status pages (handles both `statusPageDetails` and `statusPages`).
    let mut status_pages: Vec<ParsedStatusPage> = Vec::new();
    let mut seen_slugs: BTreeSet<String> = BTreeSet::new();
    for key in ["statusPageDetails", "statusPages", "status_pages"] {
        // Uptime Worker lists status pages as an object keyed by id.
        let pages: Vec<&Value> = match root.get(key) {
            Some(Value::Array(pages)) => pages.iter().collect(),
            Some(Value::Object(pages)) => pages.values().collect(),
            _ => Vec::new(),
        };
        for entry in pages {
            let Some(obj) = entry.as_object() else {
                continue;
            };
            let parsed = parse_legacy_status_page(obj, &monitor_names_by_id, &ambiguous_names);
            let slug = match &parsed {
                ParsedStatusPage::Ready { page, .. } => page.slug.to_lowercase(),
                ParsedStatusPage::Failed { name, .. } => name.to_lowercase(),
            };
            if seen_slugs.insert(slug) {
                status_pages.push(parsed);
            }
        }
    }

    // 6. Convert maintenance windows.
    let mut maintenance: Vec<ParsedMaintenance> = Vec::new();
    for key in ["maintenances", "maintenance"] {
        if let Some(items) = root.get(key).and_then(Value::as_array) {
            for entry in items {
                let Some(obj) = entry.as_object() else {
                    continue;
                };
                maintenance.push(parse_legacy_maintenance(
                    obj,
                    &monitor_names_by_id,
                    &ambiguous_names,
                ));
            }
        }
    }

    Ok(ParsedImport {
        source_format,
        payload_mode,
        payload_dry_run,
        groups,
        tags,
        channels,
        monitors,
        status_pages,
        maintenance,
    })
}

fn resolve_group_path(id: i64, nodes: &HashMap<i64, (String, Option<i64>)>) -> Option<String> {
    let mut parts = Vec::new();
    let mut visited = BTreeSet::new();
    let mut current = Some(id);
    for _ in 0..10 {
        let Some(cid) = current else { break };
        if !visited.insert(cid) {
            break;
        }
        let Some((name, parent)) = nodes.get(&cid) else {
            break;
        };
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            parts.push(trimmed.to_owned());
        }
        current = *parent;
    }
    if parts.is_empty() {
        return None;
    }
    parts.reverse();
    Some(parts.join(" / "))
}

fn resolve_monitor_group(
    obj: &Map<String, Value>,
    group_path_by_id: &HashMap<i64, String>,
) -> Option<String> {
    if let Some(parent_id) = int_field(obj, &["parent"])
        && let Some(name) = group_path_by_id.get(&parent_id)
    {
        return Some(name.clone());
    }
    if let Some(name) = str_field(
        obj,
        &["groupName", "group_name", "parentName", "parent_name"],
    ) {
        return Some(name);
    }
    if let Some(path) = obj.get("path").and_then(Value::as_array) {
        let parts: Vec<String> = path
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect();
        if parts.len() > 1 {
            return Some(parts[..parts.len() - 1].join(" / "));
        }
    }
    if let Some(path_name) = str_field(obj, &["pathName", "path_name"]) {
        let parts: Vec<&str> = path_name
            .split('/')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if parts.len() > 1 {
            return Some(parts[..parts.len() - 1].join(" / "));
        }
    }
    None
}

fn extract_monitor_tags(obj: &Map<String, Value>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    let Some(tags) = obj.get("tags").and_then(Value::as_array) else {
        return out;
    };
    for tag in tags {
        let formatted = if let Some(s) = tag.as_str() {
            s.trim().to_owned()
        } else if let Some(tag_obj) = tag.as_object() {
            let name = str_field(tag_obj, &["name"]).unwrap_or_default();
            let value = str_field(tag_obj, &["value"]).unwrap_or_default();
            if name.is_empty() {
                String::new()
            } else if value.is_empty() {
                name
            } else {
                format!("{name}: {value}")
            }
        } else {
            String::new()
        };
        if !formatted.is_empty() && seen.insert(formatted.to_lowercase()) {
            out.push(formatted);
        }
    }
    out
}

fn extract_monitor_channels(
    obj: &Map<String, Value>,
    names_by_id: &HashMap<i64, String>,
) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    if let Some(map) = obj.get("notificationIDList").and_then(Value::as_object) {
        for (raw_id, enabled) in map {
            if !value_as_bool(enabled).unwrap_or(false) {
                continue;
            }
            if let Ok(id) = raw_id.parse::<i64>()
                && let Some(name) = names_by_id.get(&id)
                && seen.insert(name.to_lowercase())
            {
                out.push(name.clone());
            }
        }
    }
    out
}

fn parse_legacy_notification(
    obj: &Map<String, Value>,
) -> (ParsedChannel, Option<i64>, Option<String>) {
    let id = int_field(obj, &["id"]);
    let config_map = parse_config_bag(obj.get("config")).unwrap_or_else(|| obj.clone());
    let raw_type = str_field(&config_map, &["type"])
        .or_else(|| str_field(obj, &["type"]))
        .unwrap_or_default();
    let name = str_field(obj, &["name"])
        .or_else(|| str_field(&config_map, &["name"]))
        .unwrap_or_else(|| {
            if raw_type.is_empty() {
                "(unnamed notification)".into()
            } else {
                raw_type.clone()
            }
        });
    let enabled = bool_field(obj, &["active"]).unwrap_or(true);
    let source_type = (!raw_type.is_empty()).then_some(raw_type.clone());

    if contains_redacted_secret(&config_map) {
        return (
            ParsedChannel::Skipped {
                name: name.clone(),
                source_type,
                reason: "notification secrets were redacted by Uptime Worker; recreate this channel in Uptime Fish"
                    .into(),
            },
            id,
            Some(name),
        );
    }

    let mut warnings = Vec::new();
    let mapped = match raw_type.to_ascii_lowercase().as_str() {
        "slack" => {
            let Some(url) = str_field(&config_map, &["slackwebhookURL", "webhookUrl", "url"])
            else {
                return (
                    ParsedChannel::Failed {
                        name: name.clone(),
                        source_type,
                        reason: "Slack notification is missing slackwebhookURL".into(),
                    },
                    id,
                    Some(name),
                );
            };
            serde_json::json!({ "kind": "slack", "url": url })
        }
        "discord" => {
            let Some(url) = str_field(&config_map, &["discordWebhookUrl", "webhookUrl", "url"])
            else {
                return (
                    ParsedChannel::Failed {
                        name: name.clone(),
                        source_type,
                        reason: "Discord notification is missing discordWebhookUrl".into(),
                    },
                    id,
                    Some(name),
                );
            };
            serde_json::json!({ "kind": "discord", "url": url })
        }
        "teams" => {
            let Some(url) = str_field(&config_map, &["webhookUrl", "webhookURL", "url"]) else {
                return (
                    ParsedChannel::Failed {
                        name: name.clone(),
                        source_type,
                        reason: "Microsoft Teams notification is missing webhookUrl".into(),
                    },
                    id,
                    Some(name),
                );
            };
            serde_json::json!({ "kind": "teams", "url": url })
        }
        "telegram" => {
            let Some(bot_token) = str_field(&config_map, &["telegramBotToken", "bot_token"]) else {
                return (
                    ParsedChannel::Failed {
                        name: name.clone(),
                        source_type,
                        reason: "Telegram notification is missing telegramBotToken".into(),
                    },
                    id,
                    Some(name),
                );
            };
            let Some(chat_id) = str_field(&config_map, &["telegramChatID", "chat_id"]) else {
                return (
                    ParsedChannel::Failed {
                        name: name.clone(),
                        source_type,
                        reason: "Telegram notification is missing telegramChatID".into(),
                    },
                    id,
                    Some(name),
                );
            };
            serde_json::json!({ "kind": "telegram", "bot_token": bot_token, "chat_id": chat_id })
        }
        "pushover" => {
            let Some(user_key) = str_field(&config_map, &["pushoveruserkey", "user_key"]) else {
                return (
                    ParsedChannel::Failed {
                        name: name.clone(),
                        source_type,
                        reason: "Pushover notification is missing pushoveruserkey".into(),
                    },
                    id,
                    Some(name),
                );
            };
            let Some(app_token) = str_field(&config_map, &["pushoverapptoken", "app_token"]) else {
                return (
                    ParsedChannel::Failed {
                        name: name.clone(),
                        source_type,
                        reason: "Pushover notification is missing pushoverapptoken".into(),
                    },
                    id,
                    Some(name),
                );
            };
            let priority = int_field(&config_map, &["pushoverpriority", "priority"])
                .and_then(|v| i8::try_from(v).ok())
                .filter(|v| (-2..=2).contains(v));
            serde_json::json!({
                "kind": "pushover",
                "user_key": user_key,
                "app_token": app_token,
                "priority": priority,
            })
        }
        "ntfy" => {
            let Some(topic) = str_field(&config_map, &["ntfytopic", "topic"]) else {
                return (
                    ParsedChannel::Failed {
                        name: name.clone(),
                        source_type,
                        reason: "ntfy notification is missing ntfytopic".into(),
                    },
                    id,
                    Some(name),
                );
            };
            let server_url = str_field(&config_map, &["ntfyserverurl", "server_url"])
                .unwrap_or_else(|| "https://ntfy.sh".into());
            let access_token = str_field(&config_map, &["ntfyaccesstoken", "access_token"]);
            let priority = int_field(&config_map, &["ntfypriority", "priority"])
                .and_then(|v| u8::try_from(v).ok())
                .filter(|v| (1..=5).contains(v));
            serde_json::json!({
                "kind": "ntfy",
                "server_url": server_url,
                "topic": topic,
                "access_token": access_token,
                "priority": priority,
            })
        }
        "webhook" => {
            let Some(url) = str_field(&config_map, &["webhookURL", "webhookUrl", "url"]) else {
                return (
                    ParsedChannel::Failed {
                        name: name.clone(),
                        source_type,
                        reason: "Webhook notification is missing webhookURL".into(),
                    },
                    id,
                    Some(name),
                );
            };
            let headers = match config_map.get("webhookAdditionalHeaders") {
                Some(raw) => match parse_headers(raw) {
                    Ok(headers) => headers,
                    Err(reason) => {
                        warnings.push(format!("webhook headers skipped: {reason}"));
                        Vec::new()
                    }
                },
                None => Vec::new(),
            };
            serde_json::json!({
                "kind": "webhook",
                "url": url,
                "headers": headers,
            })
        }
        "smtp" | "email" => {
            let mut recipients = Vec::new();
            for key in ["smtpTo", "smtpCC", "smtpBCC"] {
                if let Some(raw) = str_field(&config_map, &[key]) {
                    for part in raw.split([',', ';']) {
                        let addr = part.trim();
                        if !addr.is_empty() && !recipients.iter().any(|r| r == addr) {
                            recipients.push(addr.to_owned());
                        }
                    }
                }
            }
            if recipients.is_empty() {
                return (
                    ParsedChannel::Failed {
                        name: name.clone(),
                        source_type,
                        reason: "SMTP notification has no recipient email addresses (smtpTo)"
                            .into(),
                    },
                    id,
                    Some(name),
                );
            }
            warnings.push(
                "Uptime Fish uses the server's SMTP settings; per-channel SMTP host/credentials are not imported"
                    .into(),
            );
            serde_json::json!({
                "kind": "email",
                "recipients": recipients,
            })
        }
        other => {
            return (
                ParsedChannel::Unsupported {
                    name: name.clone(),
                    source_type,
                    reason: format!(
                        "notification provider '{other}' is not supported in Uptime Fish"
                    ),
                },
                id,
                Some(name),
            );
        }
    };

    let kind = mapped
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or(&raw_type)
        .to_owned();
    (
        ParsedChannel::Ready {
            channel: ExportChannel {
                name: name.clone(),
                kind,
                enabled,
                config: Some(mapped),
                redacted: None,
            },
            source_type,
            warnings,
        },
        id,
        Some(name),
    )
}

fn parse_config_bag(value: Option<&Value>) -> Option<Map<String, Value>> {
    match value? {
        Value::Object(map) => Some(map.clone()),
        Value::String(text) => serde_json::from_str::<Value>(text)
            .ok()
            .and_then(|parsed| parsed.as_object().cloned()),
        _ => None,
    }
}

fn contains_redacted_secret(map: &Map<String, Value>) -> bool {
    if let Some(fields) = map.get("__secretFields").and_then(Value::as_array)
        && !fields.is_empty()
    {
        return true;
    }
    map.values().any(value_contains_redacted)
}

fn value_contains_redacted(value: &Value) -> bool {
    match value {
        Value::String(s) => s.contains(UPTIME_WORKER_REDACTED_SECRET),
        Value::Array(items) => items.iter().any(value_contains_redacted),
        Value::Object(map) => map.values().any(value_contains_redacted),
        _ => false,
    }
}

fn parse_legacy_monitor(
    obj: &Map<String, Value>,
    group: Option<String>,
    tags: Vec<String>,
    channels: Vec<String>,
) -> ParsedMonitor {
    let raw_type = str_field(obj, &["type"]).unwrap_or_default();
    let name = str_field(obj, &["name"]).unwrap_or_else(|| "(unnamed)".into());
    let source_type = (!raw_type.is_empty()).then_some(raw_type.clone());
    if name.trim().is_empty() || name == "(unnamed)" && str_field(obj, &["name"]).is_none() {
        return ParsedMonitor::Failed {
            name,
            source_type,
            reason: "monitor is missing a name".into(),
        };
    }

    let mut warnings = Vec::new();

    // Interval, timeout, failure threshold and paused flag.
    let raw_interval = int_field(obj, &["interval"])
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(DEFAULT_INTERVAL_SECS);
    let clamped_interval = raw_interval.clamp(Interval::MIN.as_secs(), Interval::MAX.as_secs());
    if clamped_interval != raw_interval {
        warnings.push(format!(
            "interval adjusted from {raw_interval}s to {clamped_interval}s to fit Uptime Fish limits"
        ));
    }
    let interval = Interval::from_secs(clamped_interval)
        .expect("clamped interval is within Interval::MIN..=Interval::MAX");

    let raw_timeout_secs = int_field(obj, &["timeout"])
        .and_then(|v| u64::try_from(v).ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_TIMEOUT_SECS);
    let max_timeout_secs = MAX_TIMEOUT
        .as_secs()
        .min(u64::from(interval.as_secs()).saturating_sub(1))
        .max(MIN_TIMEOUT.as_secs());
    let clamped_timeout_secs = raw_timeout_secs.clamp(MIN_TIMEOUT.as_secs(), max_timeout_secs);
    if clamped_timeout_secs != raw_timeout_secs {
        warnings.push(format!(
            "timeout adjusted from {raw_timeout_secs}s to {clamped_timeout_secs}s (must be 1-60s and below interval)"
        ));
    }
    let timeout = Duration::from_secs(clamped_timeout_secs);

    let maxretries = int_field(obj, &["maxretries", "max_retries"])
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(0);
    let failure_threshold =
        NonZeroU32::new(maxretries.saturating_add(1)).unwrap_or(NonZeroU32::MIN);

    let active = bool_field(obj, &["active"]).unwrap_or(true);
    let paused = !active;

    // Non-fatal compatibility warnings.
    if bool_field(obj, &["ignoreTls", "ignore_tls"]).unwrap_or(false) {
        warnings.push("ignoreTls is not supported; TLS certificates will be verified".into());
    }
    if bool_field(obj, &["upsideDown", "upside_down"]).unwrap_or(false) {
        warnings.push("upsideDown mode is not supported in Uptime Fish".into());
    }
    if let Some(auth) = str_field(obj, &["authMethod", "auth_method"])
        && !auth.eq_ignore_ascii_case("none")
    {
        warnings.push(format!(
            "HTTP authMethod '{auth}' was not migrated; configure custom headers if needed"
        ));
    }
    if bool_field(obj, &["accessSecretEnabled"]).unwrap_or(false) {
        warnings.push(
            "Uptime Worker's access secret header (X-Uptime-Worker-Token) was not migrated; add it to this monitor's headers, or the check may be refused"
                .into(),
        );
    }
    if let Some(profile) = str_field(obj, &["networkProfileId", "network_profile_id"]) {
        warnings.push(format!(
            "Uptime Worker network profile '{profile}' was not migrated; configure Private networks or a Push agent if needed"
        ));
    }
    if int_field(obj, &["proxyId", "proxy_id"]).is_some() {
        warnings.push("HTTP proxy settings are not supported in Uptime Fish".into());
    }

    let check = match raw_type.to_ascii_lowercase().as_str() {
        "http" => match build_http_check(obj, false, &mut warnings) {
            Ok(http) => Check::Http(http),
            Err(reason) => {
                return ParsedMonitor::Failed {
                    name,
                    source_type,
                    reason,
                };
            }
        },
        "keyword" => {
            let http = match build_http_check(obj, true, &mut warnings) {
                Ok(http) => http,
                Err(reason) => {
                    return ParsedMonitor::Failed {
                        name,
                        source_type,
                        reason,
                    };
                }
            };
            let Some(keyword) = str_field(obj, &["keyword"]) else {
                return ParsedMonitor::Failed {
                    name,
                    source_type,
                    reason: "keyword monitor is missing a keyword".into(),
                };
            };
            let invert = bool_field(obj, &["invertKeyword", "invert_keyword"]).unwrap_or(false);
            let case_sensitive =
                bool_field(obj, &["caseSensitive", "case_sensitive"]).unwrap_or(true);
            Check::Keyword {
                http,
                keyword: KeywordMatch {
                    text: keyword,
                    case_sensitive,
                    present: !invert,
                },
            }
        }
        "json-query" | "json" => {
            let http = match build_http_check(obj, true, &mut warnings) {
                Ok(http) => http,
                Err(reason) => {
                    return ParsedMonitor::Failed {
                        name,
                        source_type,
                        reason,
                    };
                }
            };
            let raw_path = str_field(obj, &["jsonPath", "json_path"]).unwrap_or_else(|| "$".into());
            let pointer = match jsonpath_to_pointer(&raw_path) {
                Ok(pointer) => pointer,
                Err(reason) => {
                    return ParsedMonitor::Unsupported {
                        name,
                        source_type,
                        reason,
                    };
                }
            };
            if let Some(op) = str_field(obj, &["jsonPathOperator", "json_path_operator"])
                && !matches!(op.as_str(), "==" | "=" | "eq")
            {
                warnings.push(format!(
                    "jsonPathOperator '{op}' was converted to equality (Uptime Fish supports equals/exists)"
                ));
            }
            let expect = match obj
                .get("expectedValue")
                .or_else(|| obj.get("expected_value"))
            {
                None | Some(Value::Null) => JsonExpect::Exists,
                Some(Value::String(s)) if s.is_empty() => JsonExpect::Exists,
                Some(Value::String(s)) => {
                    // Uptime Kuma / Worker stores expectedValue as a string; preserve
                    // JSON booleans/numbers if that matches what APIs return, or string.
                    let parsed = parse_expected_json_value(s);
                    JsonExpect::Equals(parsed)
                }
                Some(other) => JsonExpect::Equals(other.clone()),
            };
            Check::Json {
                http,
                json: JsonMatch { pointer, expect },
            }
        }
        "port" | "tcp" => {
            let Some(host) = str_field(obj, &["hostname", "host"]) else {
                return ParsedMonitor::Failed {
                    name,
                    source_type,
                    reason: "TCP/port monitor is missing a hostname".into(),
                };
            };
            let Some(port) = int_field(obj, &["port"]).and_then(|p| u16::try_from(p).ok()) else {
                return ParsedMonitor::Failed {
                    name,
                    source_type,
                    reason: "TCP/port monitor is missing a valid port (1-65535)".into(),
                };
            };
            Check::Tcp(TcpCheck { host, port })
        }
        "dns" => {
            let Some(dns_name) = str_field(obj, &["hostname", "host", "dns_name"]) else {
                return ParsedMonitor::Failed {
                    name,
                    source_type,
                    reason: "DNS monitor is missing a hostname".into(),
                };
            };
            let raw_record =
                str_field(obj, &["dns_resolve_type", "record_type"]).unwrap_or_else(|| "A".into());
            let Some(record_type) = parse_dns_record_type(&raw_record) else {
                return ParsedMonitor::Unsupported {
                    name,
                    source_type,
                    reason: format!(
                        "DNS record type '{raw_record}' is not supported in Uptime Fish"
                    ),
                };
            };
            let expected_values = str_field(obj, &["dns_last_result", "expectedValue"])
                .into_iter()
                .collect();
            Check::Dns(DnsCheck {
                name: dns_name,
                record_type,
                expected_values,
            })
        }
        "tls" | "https-cert" => {
            let host = str_field(obj, &["hostname", "host"]).or_else(|| {
                str_field(obj, &["url"])
                    .and_then(|u| Url::parse(&u).ok())
                    .and_then(|u| u.host_str().map(str::to_owned))
            });
            let Some(host) = host else {
                return ParsedMonitor::Failed {
                    name,
                    source_type,
                    reason: "TLS monitor is missing a hostname".into(),
                };
            };
            let port = int_field(obj, &["port"])
                .and_then(|p| u16::try_from(p).ok())
                .filter(|&p| p > 0)
                .unwrap_or(443);
            let min_days_remaining = int_field(obj, &["min_days_remaining", "expiryDays"])
                .and_then(|d| u32::try_from(d).ok())
                .unwrap_or(DEFAULT_TLS_MIN_DAYS);
            Check::Tls(TlsCheck {
                host,
                port,
                sni: str_field(obj, &["sni"]),
                min_days_remaining,
            })
        }
        "push" | "heartbeat" => {
            let grace_secs = int_field(obj, &["grace"])
                .and_then(|g| u64::try_from(g).ok())
                .unwrap_or(DEFAULT_HEARTBEAT_GRACE_SECS);
            warnings.push(
                "heartbeat monitors receive a new ping URL in Uptime Fish; update your caller after import"
                    .into(),
            );
            Check::Heartbeat(HeartbeatCheck {
                grace: Duration::from_secs(grace_secs.min(86_400)),
            })
        }
        "ping" => {
            let target = str_field(obj, &["hostname", "host"]).unwrap_or_default();
            let fallback = obj.get("twingatePingFallbackPorts").and_then(|v| match v {
                Value::Array(arr) => {
                    let ports: Vec<String> = arr
                        .iter()
                        .filter_map(|p| p.as_u64().map(|n| n.to_string()))
                        .collect();
                    (!ports.is_empty()).then(|| ports.join(", "))
                }
                Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
                _ => None,
            });
            let reason = match (target.is_empty(), fallback) {
                (false, Some(ports)) => format!(
                    "ICMP ping is not supported in Uptime Fish (target: {target}, fallback ports: {ports}); recreate as a TCP check on an open port"
                ),
                (false, None) => format!(
                    "ICMP ping is not supported in Uptime Fish (target: {target}); recreate as a TCP check on an open port"
                ),
                (true, _) => {
                    "ICMP ping is not supported in Uptime Fish; recreate as a TCP check on an open port"
                        .into()
                }
            };
            return ParsedMonitor::Unsupported {
                name,
                source_type,
                reason,
            };
        }
        "websocket-upgrade" => {
            return ParsedMonitor::Unsupported {
                name,
                source_type,
                reason: "WebSocket upgrade checks are not supported in Uptime Fish".into(),
            };
        }
        other => {
            return ParsedMonitor::Unsupported {
                name,
                source_type,
                reason: format!("monitor type '{other}' is not supported in Uptime Fish"),
            };
        }
    };

    ParsedMonitor::Ready {
        monitor: Box::new(ExportMonitor {
            name,
            check,
            interval,
            timeout,
            failure_threshold,
            paused,
            group,
            tags,
            channels,
        }),
        source_type,
        warnings,
    }
}

fn build_http_check(
    obj: &Map<String, Value>,
    needs_body: bool,
    warnings: &mut Vec<String>,
) -> Result<HttpCheck, String> {
    let raw_url =
        str_field(obj, &["url"]).ok_or_else(|| "HTTP monitor is missing a URL".to_owned())?;
    let url = Url::parse(&raw_url).map_err(|error| format!("invalid URL '{raw_url}': {error}"))?;

    let raw_method = str_field(obj, &["method"]).unwrap_or_else(|| "GET".into());
    let method = match raw_method.to_ascii_uppercase().as_str() {
        "GET" => HttpMethod::Get,
        "HEAD" if !needs_body => HttpMethod::Head,
        "HEAD" => {
            warnings.push(
                "changed HTTP method from HEAD to GET because body checks require GET".into(),
            );
            HttpMethod::Get
        }
        other => {
            return Err(format!(
                "HTTP method '{other}' is not supported in Uptime Fish (only GET and HEAD are supported)"
            ));
        }
    };

    if str_field(obj, &["body"]).is_some() {
        warnings.push("HTTP request body was ignored (Uptime Fish only sends GET/HEAD)".into());
    }

    let headers = match obj.get("headers") {
        Some(raw) => parse_headers(raw)?,
        None => Vec::new(),
    };

    let accepted_status = obj
        .get("accepted_statuscodes")
        .or_else(|| obj.get("accepted_status_codes"))
        .map(parse_status_ranges)
        .transpose()?
        .filter(|ranges| !ranges.is_empty())
        .unwrap_or_else(|| vec![StatusRange::SUCCESS]);

    let follow_redirects = int_field(obj, &["maxredirects", "max_redirects"]) != Some(0);

    Ok(HttpCheck {
        url,
        method,
        headers,
        accepted_status,
        follow_redirects,
    })
}

fn parse_headers(value: &Value) -> Result<Vec<(String, String)>, String> {
    match value {
        Value::Null => Ok(Vec::new()),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return Ok(Vec::new());
            }
            if trimmed.starts_with('{') || trimmed.starts_with('[') {
                let parsed: Value = serde_json::from_str(trimmed)
                    .map_err(|error| format!("invalid headers JSON: {error}"))?;
                return parse_headers(&parsed);
            }
            let mut out = Vec::new();
            for line in trimmed.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let Some((k, v)) = line.split_once(':') else {
                    return Err(format!("invalid header line '{line}'"));
                };
                out.push((k.trim().to_owned(), v.trim().to_owned()));
            }
            Ok(out)
        }
        Value::Object(map) => {
            let mut out = Vec::with_capacity(map.len());
            for (k, v) in map {
                let val = match v {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    Value::Bool(b) => b.to_string(),
                    Value::Null => continue,
                    other => other.to_string(),
                };
                out.push((k.trim().to_owned(), val));
            }
            Ok(out)
        }
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                if let Some(pair) = item.as_array()
                    && pair.len() == 2
                    && let (Some(k), Some(v)) = (pair[0].as_str(), pair[1].as_str())
                {
                    out.push((k.trim().to_owned(), v.to_owned()));
                } else if let Some(obj) = item.as_object()
                    && let (Some(k), Some(v)) =
                        (str_field(obj, &["name", "key"]), str_field(obj, &["value"]))
                {
                    out.push((k, v));
                }
            }
            Ok(out)
        }
        _ => Err("headers must be a JSON object, string, or array".into()),
    }
}

fn parse_status_ranges(value: &Value) -> Result<Vec<StatusRange>, String> {
    let tokens: Vec<String> = match value {
        Value::Null => Vec::new(),
        Value::String(s) => s
            .split(',')
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .collect(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(s) => Some(s.trim().to_owned()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            })
            .filter(|s| !s.is_empty())
            .collect(),
        _ => return Err("accepted_statuscodes must be an array or string".into()),
    };

    let mut out = Vec::with_capacity(tokens.len());
    for token in tokens {
        if let Some((start, end)) = token.split_once('-') {
            let min: u16 = start
                .trim()
                .parse()
                .map_err(|_| format!("invalid status range '{token}'"))?;
            let max: u16 = end
                .trim()
                .parse()
                .map_err(|_| format!("invalid status range '{token}'"))?;
            out.push(StatusRange { min, max });
        } else {
            let code: u16 = token
                .parse()
                .map_err(|_| format!("invalid status code '{token}'"))?;
            out.push(StatusRange::single(code));
        }
    }
    Ok(out)
}

/// Converts a simple JSONPath expression (such as `$.status` or `$.data[0].ok`)
/// into an RFC 6901 JSON Pointer (`/status`, `/data/0/ok`).
pub(super) fn jsonpath_to_pointer(raw: &str) -> Result<String, String> {
    let path = raw.trim();
    if path.is_empty() || path == "$" {
        return Ok(String::new());
    }
    if path.starts_with('/') {
        return Ok(path.to_owned());
    }
    if path.contains("..") || path.contains('*') || path.contains('?') || path.contains('@') {
        return Err(format!(
            "JSONPath '{path}' uses wildcards, recursion, or filters that cannot be converted to an RFC 6901 JSON Pointer"
        ));
    }

    let rest = path.strip_prefix('$').unwrap_or(path);
    let bytes = rest.as_bytes();
    let mut i = 0;
    let mut pointer = String::new();

    while i < bytes.len() {
        match bytes[i] {
            b'.' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b'.' && bytes[i] != b'[' {
                    i += 1;
                }
                if i == start {
                    return Err(format!(
                        "could not convert JSONPath '{path}' to a JSON Pointer"
                    ));
                }
                push_pointer_segment(&mut pointer, &rest[start..i]);
            }
            b'[' => {
                i += 1;
                if i >= bytes.len() {
                    return Err(format!("unterminated '[' in JSONPath '{path}'"));
                }
                if bytes[i] == b'"' || bytes[i] == b'\'' {
                    let quote = bytes[i];
                    i += 1;
                    let mut seg = String::new();
                    let mut closed = false;
                    while i < bytes.len() {
                        if bytes[i] == b'\\' && i + 1 < bytes.len() {
                            seg.push(bytes[i + 1] as char);
                            i += 2;
                            continue;
                        }
                        if bytes[i] == quote {
                            i += 1;
                            closed = true;
                            break;
                        }
                        let ch = rest[i..].chars().next().unwrap();
                        seg.push(ch);
                        i += ch.len_utf8();
                    }
                    if !closed || i >= bytes.len() || bytes[i] != b']' {
                        return Err(format!(
                            "invalid quoted bracket segment in JSONPath '{path}'"
                        ));
                    }
                    i += 1;
                    push_pointer_segment(&mut pointer, &seg);
                } else {
                    let start = i;
                    while i < bytes.len() && bytes[i] != b']' {
                        i += 1;
                    }
                    if i >= bytes.len() {
                        return Err(format!("unterminated '[' in JSONPath '{path}'"));
                    }
                    let token = rest[start..i].trim();
                    if token.is_empty()
                        || token.contains(':')
                        || !token.bytes().all(|b| b.is_ascii_digit())
                    {
                        return Err(format!(
                            "JSONPath bracket expression '[{token}]' cannot be converted to a JSON Pointer"
                        ));
                    }
                    i += 1;
                    push_pointer_segment(&mut pointer, token);
                }
            }
            _ => {
                let start = i;
                while i < bytes.len() && bytes[i] != b'.' && bytes[i] != b'[' {
                    i += 1;
                }
                push_pointer_segment(&mut pointer, &rest[start..i]);
            }
        }
    }

    Ok(pointer)
}

fn push_pointer_segment(pointer: &mut String, segment: &str) {
    pointer.push('/');
    for ch in segment.chars() {
        match ch {
            '~' => pointer.push_str("~0"),
            '/' => pointer.push_str("~1"),
            other => pointer.push(other),
        }
    }
}

fn parse_expected_json_value(raw: &str) -> Value {
    let trimmed = raw.trim();
    if trimmed == "true" {
        return Value::Bool(true);
    }
    if trimmed == "false" {
        return Value::Bool(false);
    }
    if trimmed == "null" {
        return Value::Null;
    }
    if let Ok(num) = trimmed.parse::<i64>() {
        return Value::Number(num.into());
    }
    if trimmed.contains('.')
        && let Ok(num) = trimmed.parse::<f64>()
        && let Some(number) = serde_json::Number::from_f64(num)
    {
        return Value::Number(number);
    }
    Value::String(raw.to_owned())
}

fn parse_dns_record_type(raw: &str) -> Option<DnsRecordType> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "A" => Some(DnsRecordType::A),
        "AAAA" => Some(DnsRecordType::Aaaa),
        "CNAME" => Some(DnsRecordType::Cname),
        "MX" => Some(DnsRecordType::Mx),
        "TXT" => Some(DnsRecordType::Txt),
        "NS" => Some(DnsRecordType::Ns),
        _ => None,
    }
}

fn parse_legacy_status_page(
    obj: &Map<String, Value>,
    monitor_names_by_id: &HashMap<i64, String>,
    ambiguous_names: &HashSet<String>,
) -> ParsedStatusPage {
    // Handle both `StatusPageData` (`{ config, publicGroupList }`) and flat `StatusPageConfig`.
    let cfg = obj.get("config").and_then(Value::as_object).unwrap_or(obj);
    let raw_slug = str_field(cfg, &["slug"]).unwrap_or_default().to_lowercase();
    let title = str_field(cfg, &["title"]).unwrap_or_else(|| raw_slug.clone());

    if !is_valid_slug(&raw_slug) {
        return ParsedStatusPage::Failed {
            name: if title.is_empty() {
                "(unnamed status page)".into()
            } else {
                title
            },
            reason: format!(
                "status page slug '{raw_slug}' is not valid (must be 1-63 lowercase letters, digits, or inner hyphens)"
            ),
        };
    }

    let mut warnings = Vec::new();
    let custom_hostname = cfg
        .get("domainNameList")
        .and_then(Value::as_array)
        .and_then(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .find(|s| !s.trim().is_empty())
        })
        .or_else(|| cfg.get("custom_hostname").and_then(Value::as_str))
        .and_then(|host| match normalize_hostname(host.trim()) {
            Ok(valid) => Some(valid),
            Err(_) => {
                warnings.push(format!("ignored invalid custom hostname '{host}'"));
                None
            }
        });

    let mut sections = Vec::new();
    let mut seen_monitors = BTreeSet::new();
    if let Some(groups) = obj
        .get("publicGroupList")
        .or_else(|| cfg.get("publicGroupList"))
        .and_then(Value::as_array)
    {
        for group in groups {
            let Some(group_obj) = group.as_object() else {
                continue;
            };
            let section_name = str_field(group_obj, &["name"]).unwrap_or_default();
            let mut monitors = Vec::new();
            if let Some(list) = group_obj.get("monitorList").and_then(Value::as_array) {
                for item in list {
                    let Some(m_obj) = item.as_object() else {
                        continue;
                    };
                    let resolved_name = int_field(m_obj, &["id"])
                        .and_then(|id| monitor_names_by_id.get(&id).cloned())
                        .or_else(|| {
                            str_field(m_obj, &["name"])
                                .and_then(|n| by_name(n, ambiguous_names, &mut warnings))
                        });
                    let Some(monitor_name) = resolved_name else {
                        continue;
                    };
                    if !seen_monitors.insert(monitor_name.to_lowercase()) {
                        continue;
                    }
                    let display_name = str_field(m_obj, &["name"])
                        .filter(|shown| !shown.eq_ignore_ascii_case(&monitor_name));
                    monitors.push(ExportStatusPageMonitor {
                        monitor: monitor_name,
                        display_name,
                    });
                }
            }
            if !monitors.is_empty() || !section_name.is_empty() {
                sections.push(ExportStatusPageSection {
                    name: section_name,
                    monitors,
                });
            }
        }
    }

    ParsedStatusPage::Ready {
        page: ExportStatusPage {
            slug: raw_slug,
            title,
            description: str_field(cfg, &["description"]).unwrap_or_default(),
            published: bool_field(cfg, &["published"]).unwrap_or(true),
            custom_hostname,
            bar_window: BarWindow::Hours24,
            look: PageLook::Plain,
            subscriptions_enabled: bool_field(
                cfg,
                &["subscriptionEnabled", "subscriptions_enabled"],
            )
            .unwrap_or(false),
            use_theme: false,
            sections,
        },
        warnings,
    }
}

fn parse_legacy_maintenance(
    obj: &Map<String, Value>,
    monitor_names_by_id: &HashMap<i64, String>,
    ambiguous_names: &HashSet<String>,
) -> ParsedMaintenance {
    let mut warnings = Vec::new();
    let title = str_field(obj, &["title"]).unwrap_or_else(|| "(unnamed maintenance)".into());
    let strategy = str_field(obj, &["strategy"]).unwrap_or_else(|| "single".into());
    if !strategy.eq_ignore_ascii_case("single") {
        return ParsedMaintenance::Unsupported {
            name: title,
            source_type: Some(strategy.clone()),
            reason: format!(
                "maintenance strategy '{strategy}' is not supported (Uptime Fish supports one-off maintenance windows)"
            ),
        };
    }

    let slot = obj
        .get("timeslotList")
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_object);
    let raw_start = slot
        .and_then(|s| s.get("startDate"))
        .or_else(|| obj.get("starts_at"))
        .or_else(|| obj.get("start_date"));
    let raw_end = slot
        .and_then(|s| s.get("endDate"))
        .or_else(|| obj.get("ends_at"))
        .or_else(|| obj.get("end_date"));

    let Some(starts_at) = raw_start.and_then(parse_timestamp_value) else {
        return ParsedMaintenance::Failed {
            name: title,
            reason: "maintenance window is missing a valid start timestamp".into(),
        };
    };
    let Some(ends_at) = raw_end.and_then(parse_timestamp_value) else {
        return ParsedMaintenance::Failed {
            name: title,
            reason: "maintenance window is missing a valid end timestamp".into(),
        };
    };

    let mut monitors = Vec::new();
    let mut seen = BTreeSet::new();
    for key in ["monitors", "monitorIds", "monitor_ids"] {
        if let Some(list) = obj.get(key).and_then(Value::as_array) {
            for item in list {
                let by_id = item
                    .as_i64()
                    .or_else(|| item.as_object().and_then(|m| int_field(m, &["id"])))
                    .and_then(|id| monitor_names_by_id.get(&id).cloned());
                let resolved = match by_id {
                    Some(name) => Some(name),
                    None => item
                        .as_str()
                        .map(|n| n.trim().to_owned())
                        .or_else(|| item.as_object().and_then(|m| str_field(m, &["name"])))
                        .and_then(|n| by_name(n, ambiguous_names, &mut warnings)),
                };
                if let Some(name) = resolved
                    && !name.is_empty()
                    && seen.insert(name.to_lowercase())
                {
                    monitors.push(name);
                }
            }
        }
    }

    ParsedMaintenance::Ready {
        window: ExportMaintenance {
            title,
            description: str_field(obj, &["description"]).unwrap_or_default(),
            starts_at,
            ends_at,
            monitors,
        },
        warnings,
    }
}

/// A monitor referred to by name alone, unless more than one monitor has
/// that name: then which one is meant is unknown, and it is left out.
fn by_name(
    name: String,
    ambiguous: &HashSet<String>,
    warnings: &mut Vec<String>,
) -> Option<String> {
    if ambiguous.contains(&name.trim().to_lowercase()) {
        warnings.push(format!(
            "more than one monitor is named '{name}', so it was left out; add the right one by hand"
        ));
        None
    } else {
        Some(name)
    }
}

/// Parses Unix milliseconds, SQLite UTC (`YYYY-MM-DD HH:MM:SS`), or RFC 3339 timestamps.
pub(super) fn parse_timestamp_value(value: &Value) -> Option<Timestamp> {
    if let Some(ms) = value.as_i64() {
        return Some(Timestamp::from_unix_millis(ms));
    }
    let text = value.as_str()?.trim();
    if let Ok(ms) = text.parse::<i64>() {
        return Some(Timestamp::from_unix_millis(ms));
    }
    parse_iso_or_sqlite_utc(text)
}

fn parse_iso_or_sqlite_utc(text: &str) -> Option<Timestamp> {
    // Expected: YYYY-MM-DD[T| ]HH:MM:SS[.fff][Z|+HH:MM|-HH:MM]
    if text.len() < 19 {
        return None;
    }
    let bytes = text.as_bytes();
    if bytes[4] != b'-'
        || bytes[7] != b'-'
        || (bytes[10] != b'T' && bytes[10] != b't' && bytes[10] != b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let year: i64 = text[0..4].parse().ok()?;
    let month: u32 = text[5..7].parse().ok()?;
    let day: u32 = text[8..10].parse().ok()?;
    let hour: u32 = text[11..13].parse().ok()?;
    let minute: u32 = text[14..16].parse().ok()?;
    let second: u32 = text[17..19].parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }

    let mut rest = &text[19..];
    let mut millis: i64 = 0;
    if let Some(after_dot) = rest.strip_prefix('.') {
        let digits: String = after_dot.chars().take_while(char::is_ascii_digit).collect();
        if digits.is_empty() {
            return None;
        }
        let mut padded = digits.chars().take(3).collect::<String>();
        while padded.len() < 3 {
            padded.push('0');
        }
        millis = padded.parse().ok()?;
        rest = &after_dot[digits.len()..];
    }

    let offset_secs: i64 = if rest.is_empty() || rest == "Z" || rest == "z" {
        0
    } else if rest.len() == 6
        && (rest.starts_with('+') || rest.starts_with('-'))
        && rest.as_bytes()[3] == b':'
    {
        let sign = if rest.starts_with('+') { 1 } else { -1 };
        let oh: i64 = rest[1..3].parse().ok()?;
        let om: i64 = rest[4..6].parse().ok()?;
        if oh > 23 || om > 59 {
            return None;
        }
        sign * (oh * 3600 + om * 60)
    } else {
        return None;
    };

    let days = days_from_civil(year, month, day)?;
    let secs = days * 86_400 + i64::from(hour) * 3600 + i64::from(minute) * 60 + i64::from(second)
        - offset_secs;
    Some(Timestamp::from_unix_millis(secs * 1000 + millis))
}

/// Howard Hinnant's civil-to-days algorithm (days since 1970-01-01).
fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    let max_day = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => return None,
    };
    if day == 0 || day > max_day {
        return None;
    }
    let y = year - i64::from(month <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

fn str_field(obj: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    for key in keys {
        if let Some(val) = obj.get(*key).and_then(Value::as_str) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn int_field(obj: &Map<String, Value>, keys: &[&str]) -> Option<i64> {
    for key in keys {
        let Some(val) = obj.get(*key) else { continue };
        if let Some(n) = val.as_i64() {
            return Some(n);
        }
        if let Some(n) = val.as_u64().and_then(|u| i64::try_from(u).ok()) {
            return Some(n);
        }
        if let Some(s) = val.as_str()
            && let Ok(n) = s.trim().parse::<i64>()
        {
            return Some(n);
        }
    }
    None
}

fn bool_field(obj: &Map<String, Value>, keys: &[&str]) -> Option<bool> {
    for key in keys {
        if let Some(val) = obj.get(*key).and_then(value_as_bool) {
            return Some(val);
        }
    }
    None
}

fn value_as_bool(val: &Value) -> Option<bool> {
    match val {
        Value::Bool(b) => Some(*b),
        Value::Number(n) => n.as_i64().map(|v| v != 0),
        Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "on" => Some(true),
            "false" | "0" | "no" | "off" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn jsonpath_converts_simple_paths_and_rejects_wildcards() {
        assert_eq!(jsonpath_to_pointer("$").unwrap(), "");
        assert_eq!(jsonpath_to_pointer("$.status").unwrap(), "/status");
        assert_eq!(
            jsonpath_to_pointer("$.checks[0].ok").unwrap(),
            "/checks/0/ok"
        );
        assert_eq!(
            jsonpath_to_pointer(r#"$.meta["a/b"]['c~d']"#).unwrap(),
            "/meta/a~1b/c~0d"
        );
        assert_eq!(
            jsonpath_to_pointer("/already/pointer").unwrap(),
            "/already/pointer"
        );
        assert!(jsonpath_to_pointer("$.items[*].ok").is_err());
        assert!(jsonpath_to_pointer("$..status").is_err());
        assert!(jsonpath_to_pointer("$.items[?(@.ok)]").is_err());
    }

    #[test]
    fn parses_sqlite_and_rfc3339_timestamps() {
        let a = parse_timestamp_value(&json!("2026-06-15 12:30:00")).unwrap();
        let b = parse_timestamp_value(&json!("2026-06-15T12:30:00Z")).unwrap();
        let c = parse_timestamp_value(&json!("2026-06-15T14:30:00+02:00")).unwrap();
        assert_eq!(a, b);
        assert_eq!(b, c);
        assert!(parse_timestamp_value(&json!("2026-02-29 00:00:00")).is_none());
        assert!(parse_timestamp_value(&json!("2024-02-29 00:00:00")).is_some());
    }

    #[test]
    fn parses_uptimeworker_monitors_groups_tags_and_redacted_notifications() {
        let payload = json!({
            "monitors": [
                {
                    "id": 1,
                    "name": "INTERNAL SERVICES",
                    "type": "group",
                    "active": true,
                    "parent": null
                },
                {
                    "id": 2,
                    "name": "Atlas Chat",
                    "type": "http",
                    "url": "https://atlas.example.com/health",
                    "method": "GET",
                    "headers": "{\"X-Env\":\"prod\"}",
                    "accepted_statuscodes": ["200-299"],
                    "interval": 60,
                    "timeout": 30,
                    "maxretries": 2,
                    "active": true,
                    "parent": 1,
                    "tags": [{ "id": 1, "name": "tier", "value": "core" }],
                    "notificationIDList": { "7": true }
                },
                {
                    "id": 3,
                    "name": "Conference Computer",
                    "type": "ping",
                    "hostname": "10.0.0.5",
                    "active": false,
                    "parent": 1,
                    "twingatePingFallbackPorts": [443, 3389]
                }
            ],
            "notifications": [
                {
                    "id": 7,
                    "name": "Ops Teams",
                    "active": true,
                    "config": "{\"type\":\"teams\",\"webhookUrl\":\"__UPTIME_WORKER_NOTIFICATION_SECRET_STORED__\",\"__secretFields\":[\"webhookUrl\"]}"
                }
            ]
        });

        let parsed = parse_import(payload).unwrap();
        assert_eq!(parsed.source_format, ImportSourceFormat::UptimeWorker);
        assert_eq!(parsed.groups.len(), 1);
        assert_eq!(parsed.groups[0].name, "INTERNAL SERVICES");
        assert_eq!(parsed.tags, vec!["tier: core"]);
        assert_eq!(parsed.channels.len(), 1);
        assert!(matches!(parsed.channels[0], ParsedChannel::Skipped { .. }));
        assert_eq!(parsed.monitors.len(), 2);

        match &parsed.monitors[0] {
            ParsedMonitor::Ready { monitor, .. } => {
                assert_eq!(monitor.name, "Atlas Chat");
                assert_eq!(monitor.group.as_deref(), Some("INTERNAL SERVICES"));
                assert_eq!(monitor.failure_threshold.get(), 3);
                assert_eq!(monitor.channels, vec!["Ops Teams"]);
                assert_eq!(monitor.tags, vec!["tier: core"]);
                assert!(!monitor.paused);
            }
            other => panic!("expected Ready monitor, got {other:?}"),
        }
        match &parsed.monitors[1] {
            ParsedMonitor::Unsupported { name, reason, .. } => {
                assert_eq!(name, "Conference Computer");
                assert!(reason.contains("10.0.0.5"));
                assert!(reason.contains("443, 3389"));
            }
            other => panic!("expected Unsupported ping monitor, got {other:?}"),
        }
    }
    /// The lists as Uptime Worker's API sends them: status pages are an
    /// object keyed by id, and one page's details may be missing.
    #[test]
    fn reads_uptimeworker_status_pages_keyed_by_id_and_warns_of_its_access_secret() {
        let parsed = parse_import(json!({
            "monitors": [{
                "id": 3,
                "name": "Site",
                "type": "http",
                "url": "https://example.com/",
                "accessSecretEnabled": true
            }],
            "statusPages": {
                "1": { "id": 1, "slug": "default", "title": "Status Page" },
                "2": { "id": 2, "slug": "main", "title": "Our status" }
            },
            "statusPageDetails": [{
                "config": { "id": 2, "slug": "main", "title": "Our status" },
                "publicGroupList": [{ "name": "Sites", "monitorList": [{ "id": 3 }] }]
            }]
        }))
        .unwrap();

        let pages: Vec<(&str, usize)> = parsed
            .status_pages
            .iter()
            .map(|page| match page {
                ParsedStatusPage::Ready { page, .. } => (page.slug.as_str(), page.sections.len()),
                other => panic!("expected a page, got {other:?}"),
            })
            .collect();
        assert_eq!(pages, [("main", 1), ("default", 0)]);
        match &parsed.monitors[0] {
            ParsedMonitor::Ready { warnings, .. } => {
                assert!(warnings.iter().any(|w| w.contains("X-Uptime-Worker-Token")));
            }
            other => panic!("expected Ready monitor, got {other:?}"),
        }
    }
}

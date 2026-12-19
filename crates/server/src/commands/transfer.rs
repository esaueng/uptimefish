//! `uptimefish export` and `uptimefish import`: export or import the default
//! account's configuration from the command line, including legacy Uptime
//! Worker and Uptime Kuma JSON backups.

use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use uptimefish_api::actions::{
    ImportItemStatus, ImportMode, ImportOptions, ImportReport, MAX_IMPORT_BYTES, export_account,
    export_account_with_secrets, import_account,
};
use uptimefish_api::auth::{AuthMethod, CurrentUser};
use uptimefish_api::{ApiConfig, ApiState, Clock, SystemClock};
use uptimefish_notify::Dispatcher;
use uptimefish_storage::{PasswordHash, Role, SessionId, User, UserId};

use super::CommandError;
use crate::config::{Config, NOTIFICATION_TIMEOUT};
use crate::database::Database;

/// Builds a synthetic owner actor for the default account so CLI commands
/// run through the exact same validation and storage paths as the API.
fn cli_owner(account: uptimefish_storage::AccountId) -> CurrentUser {
    let now = SystemClock.now();
    CurrentUser {
        user: User {
            id: UserId(0),
            account,
            email: "cli@local".into(),
            password_hash: PasswordHash::new("$argon2id$v=19$m=19456,t=2,p=1$cli$cli")
                .expect("placeholder PHC password hash is valid"),
            role: Role::Owner,
            created_at: now,
            updated_at: now,
        },
        method: AuthMethod::Session(SessionId(0)),
    }
}

fn api_state(config: &Config, database: &Database) -> Result<ApiState, CommandError> {
    let dispatcher = Arc::new(Dispatcher::new(
        config.checks.network.clone(),
        NOTIFICATION_TIMEOUT,
        config.smtp.as_ref(),
    )?);
    let mut api_config = ApiConfig::new(config.server.base_url.clone());
    api_config.network = config.checks.network.clone();
    api_config.agents_enabled = config.agents.enabled;
    Ok(ApiState::new(database.storage(), dispatcher, api_config))
}

/// Exports the default account's configuration as pretty-printed JSON.
pub async fn export(config: &Config, include_secrets: bool) -> Result<String, CommandError> {
    let database = Database::open(&config.database, config.migrate)
        .await
        .map_err(CommandError::Database)?;
    let result = async {
        let storage = database.storage();
        let account = storage
            .ensure_default_account(SystemClock.now())
            .await
            .map_err(CommandError::Storage)?;
        let state = api_state(config, &database)?;
        let actor = cli_owner(account.id);
        let bundle = if include_secrets {
            export_account_with_secrets(&state, &actor).await
        } else {
            export_account(&state, &actor).await
        }
        .map_err(|e| CommandError::Invalid(e.message().to_owned()))?;
        serde_json::to_string_pretty(&bundle)
            .map_err(|e| CommandError::Invalid(format!("could not format export JSON: {e}")))
    }
    .await;
    database.close().await;
    result
}

/// Imports an Uptime Fish, Uptime Worker, or Uptime Kuma JSON file (or `-`
/// for stdin) into the default account.
pub async fn import(
    config: &Config,
    file: &Path,
    stdin: impl Read,
    mode: ImportMode,
    dry_run: bool,
) -> Result<ImportReport, CommandError> {
    let text = read_input(file, stdin)?;
    if text.len() > MAX_IMPORT_BYTES {
        return Err(CommandError::Invalid(
            "input is larger than the 10 MiB import limit".into(),
        ));
    }
    let payload: serde_json::Value = serde_json::from_str(&text)
        .map_err(|e| CommandError::Invalid(format!("{} is not valid JSON: {e}", file.display())))?;

    let database = Database::open(&config.database, config.migrate)
        .await
        .map_err(CommandError::Database)?;
    let result = async {
        let storage = database.storage();
        let account = storage
            .ensure_default_account(SystemClock.now())
            .await
            .map_err(CommandError::Storage)?;
        let state = api_state(config, &database)?;
        let actor = cli_owner(account.id);
        import_account(
            &state,
            &actor,
            payload,
            ImportOptions {
                mode: Some(mode),
                dry_run,
            },
        )
        .await
        .map_err(|e| CommandError::Invalid(e.message().to_owned()))
    }
    .await;
    database.close().await;
    result
}

fn read_input(file: &Path, mut stdin: impl Read) -> Result<String, CommandError> {
    if file == Path::new("-") {
        let mut text = String::new();
        stdin
            .read_to_string(&mut text)
            .map_err(|e| CommandError::Invalid(format!("could not read standard input: {e}")))?;
        Ok(text)
    } else {
        std::fs::read_to_string(file)
            .map_err(|e| CommandError::Invalid(format!("could not read {}: {e}", file.display())))
    }
}

/// Formats an [`ImportReport`] as a concise terminal summary.
pub fn format_report(report: &ImportReport) -> String {
    let mut out = String::new();
    let heading = if report.dry_run {
        format!(
            "Dry run ({} format, mode={}) — no changes written",
            report.source_format.label(),
            report.mode.as_str()
        )
    } else {
        format!(
            "Import complete ({} format, mode={})",
            report.source_format.label(),
            report.mode.as_str()
        )
    };
    out.push_str(&heading);
    out.push('\n');

    let c = &report.counts;
    out.push_str(&format!(
        "  monitors: {} created, {} updated, {} skipped, {} unsupported, {} failed\n",
        c.monitors_created,
        c.monitors_updated,
        c.monitors_skipped,
        c.monitors_unsupported,
        c.monitors_failed
    ));
    out.push_str(&format!(
        "  groups: {} created, {} existing | tags: {} created, {} existing\n",
        c.groups_created, c.groups_reused, c.tags_created, c.tags_reused
    ));
    out.push_str(&format!(
        "  channels: {} created, {} updated, {} skipped, {} unsupported, {} failed\n",
        c.channels_created,
        c.channels_updated,
        c.channels_skipped,
        c.channels_unsupported,
        c.channels_failed
    ));
    out.push_str(&format!(
        "  status pages: {} created, {} updated, {} skipped, {} failed | maintenance: {} created, {} skipped, {} unsupported, {} failed",
        c.status_pages_created,
        c.status_pages_updated,
        c.status_pages_skipped,
        c.status_pages_failed,
        c.maintenance_created,
        c.maintenance_skipped,
        c.maintenance_unsupported,
        c.maintenance_failed
    ));

    for item in &report.items {
        if let Some(url) = &item.ping_url {
            out.push_str(&format!("\n  heartbeat ping URL for {}: {url}", item.name));
        }
        if matches!(
            item.status,
            ImportItemStatus::Unsupported | ImportItemStatus::Failed
        ) || !item.warnings.is_empty()
        {
            out.push_str(&format!(
                "\n  [{}] {} ({})",
                item.status.label(),
                item.name,
                item.kind.label()
            ));
            if let Some(reason) = &item.reason {
                out.push_str(&format!(": {reason}"));
            }
            for warning in &item.warnings {
                out.push_str(&format!("; warning: {warning}"));
            }
        }
    }

    out
}

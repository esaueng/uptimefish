//! Settings -> Import & export: download an account snapshot or import
//! from Uptime Fish, Uptime Worker (`wgsglobalservices/uptimeworker`), or
//! Uptime Kuma JSON backups.

use askama::Template;
use axum::extract::{Multipart, Query, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use uptimefish_api::actions::{
    AccountExportCounts, ImportItem, ImportItemStatus, ImportMode, ImportOptions, ImportReport,
    MAX_IMPORT_BYTES, account_counts, export_account, import_account,
};

use super::{html, html_with};
use crate::auth::SignedIn;
use crate::error::WebError;
use crate::forms::FieldErrors;
use crate::layout::Layout;
use crate::state::WebState;

/// Extra multipart overhead allowed above `MAX_IMPORT_BYTES` for boundaries
/// and form fields.
pub(crate) const MAX_MULTIPART_BYTES: usize = MAX_IMPORT_BYTES + 256 * 1024;

/// Keep the uploaded/pasted JSON in the form after a dry-run preview up to
/// this size so the user can review and click Import immediately.
const MAX_PREVIEW_ECHO_BYTES: usize = 2 * 1024 * 1024;

/// One-line console snippet for exporting all resources from a signed-in
/// Uptime Worker (`wgsglobalservices/uptimeworker`) browser session.
const UPTIME_WORKER_SNIPPET: &str = r#"(async()=>{const g=async u=>(await fetch(u,{credentials:"include"})).json();const[m,t,n,sp,mt]=await Promise.all([g("/api/monitors"),g("/api/tags"),g("/api/notifications"),g("/api/status-pages"),g("/api/maintenances")]);const statusPageDetails=await Promise.all((sp.statusPages||[]).map(p=>g("/api/status-page/"+encodeURIComponent(p.slug)).catch(()=>({config:p}))));const b=new Blob([JSON.stringify({monitors:m.monitors||[],tags:t.tags||[],notifications:n.notifications||[],statusPages:sp.statusPages||[],statusPageDetails,maintenances:mt.maintenances||[]},null,2)],{type:"application/json"});const a=document.createElement("a");a.href=URL.createObjectURL(b);a.download="uptimeworker-export.json";a.click();})();"#;

#[derive(Debug, Default, Deserialize)]
pub(crate) struct ExportParams {
    include_secrets: Option<String>,
}

impl ExportParams {
    fn include_secrets(&self) -> bool {
        self.include_secrets
            .as_deref()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "on" | "1" | "true"))
    }
}

struct ReportItemView {
    kind: &'static str,
    name: String,
    source_type: String,
    status_label: &'static str,
    badge_class: &'static str,
    notes: Vec<String>,
}

struct PingIssuedView {
    name: String,
    url: String,
}

struct ReportView {
    dry_run: bool,
    source_format: &'static str,
    mode: &'static str,
    summary_class: &'static str,
    headline: String,
    details: Vec<String>,
    pings: Vec<PingIssuedView>,
    items: Vec<ReportItemView>,
}

impl ReportView {
    fn from_report(report: ImportReport) -> Self {
        let c = &report.counts;
        let mut details = Vec::new();
        let push_part = |list: &mut Vec<String>, count: usize, singular: &str, plural: &str| {
            if count > 0 {
                list.push(format!(
                    "{count} {}",
                    if count == 1 { singular } else { plural }
                ));
            }
        };
        let verb = if report.dry_run {
            "to create"
        } else {
            "created"
        };
        let upd_verb = if report.dry_run {
            "to update"
        } else {
            "updated"
        };
        if c.monitors_created > 0 {
            details.push(format!("{} monitors {verb}", c.monitors_created));
        }
        if c.monitors_updated > 0 {
            details.push(format!("{} monitors {upd_verb}", c.monitors_updated));
        }
        push_part(
            &mut details,
            c.monitors_skipped,
            "monitor skipped",
            "monitors skipped",
        );
        push_part(
            &mut details,
            c.monitors_unsupported,
            "monitor unsupported",
            "monitors unsupported",
        );
        push_part(
            &mut details,
            c.monitors_failed,
            "monitor failed",
            "monitors failed",
        );
        if c.groups_created > 0 {
            details.push(format!("{} groups {verb}", c.groups_created));
        }
        if c.tags_created > 0 {
            details.push(format!("{} tags {verb}", c.tags_created));
        }
        if c.channels_created > 0 {
            details.push(format!("{} channels {verb}", c.channels_created));
        }
        if c.channels_updated > 0 {
            details.push(format!("{} channels {upd_verb}", c.channels_updated));
        }
        push_part(
            &mut details,
            c.channels_skipped,
            "channel skipped",
            "channels skipped",
        );
        push_part(
            &mut details,
            c.channels_unsupported,
            "channel unsupported",
            "channels unsupported",
        );
        push_part(
            &mut details,
            c.channels_failed,
            "channel failed",
            "channels failed",
        );
        if c.status_pages_created > 0 {
            details.push(format!("{} status pages {verb}", c.status_pages_created));
        }
        if c.status_pages_updated > 0 {
            details.push(format!(
                "{} status pages {upd_verb}",
                c.status_pages_updated
            ));
        }
        push_part(
            &mut details,
            c.status_pages_skipped,
            "status page skipped",
            "status pages skipped",
        );
        push_part(
            &mut details,
            c.status_pages_failed,
            "status page failed",
            "status pages failed",
        );
        if c.maintenance_created > 0 {
            details.push(format!(
                "{} maintenance windows {verb}",
                c.maintenance_created
            ));
        }
        push_part(
            &mut details,
            c.maintenance_skipped,
            "maintenance window skipped",
            "maintenance windows skipped",
        );
        push_part(
            &mut details,
            c.maintenance_unsupported,
            "maintenance window unsupported",
            "maintenance windows unsupported",
        );
        push_part(
            &mut details,
            c.maintenance_failed,
            "maintenance window failed",
            "maintenance windows failed",
        );

        let headline = if report.dry_run {
            format!(
                "Preview ready ({} format) — nothing has been saved yet.",
                report.source_format.label()
            )
        } else {
            format!("Import complete ({} format).", report.source_format.label())
        };
        let summary_class = if report.counts.total_issues() > 0 {
            "warn"
        } else {
            "success"
        };

        let mut pings = Vec::new();
        let items = report
            .items
            .into_iter()
            .map(|item| {
                if let Some(url) = &item.ping_url {
                    pings.push(PingIssuedView {
                        name: item.name.clone(),
                        url: url.clone(),
                    });
                }
                to_item_view(item, report.dry_run)
            })
            .collect();

        Self {
            dry_run: report.dry_run,
            source_format: report.source_format.label(),
            mode: report.mode.as_str(),
            summary_class,
            headline,
            details,
            pings,
            items,
        }
    }
}

fn to_item_view(item: ImportItem, dry_run: bool) -> ReportItemView {
    let (status_label, badge_class) = match item.status {
        ImportItemStatus::Created => (if dry_run { "Will create" } else { "Created" }, "badge-up"),
        ImportItemStatus::Updated => (
            if dry_run { "Will update" } else { "Updated" },
            "badge-maint",
        ),
        ImportItemStatus::Reused => ("Existing", "badge-paused"),
        ImportItemStatus::Skipped => ("Skipped", "badge-paused"),
        ImportItemStatus::Unsupported => ("Unsupported", "badge-warn"),
        ImportItemStatus::Failed => ("Failed", "badge-down"),
    };
    let mut notes = Vec::new();
    if let Some(reason) = item.reason {
        notes.push(reason);
    }
    notes.extend(item.warnings);
    ReportItemView {
        kind: item.kind.label(),
        name: item.name,
        source_type: item.source_type.unwrap_or_default(),
        status_label,
        badge_class,
        notes,
    }
}

#[derive(Template)]
#[template(path = "transfer.html")]
struct TransferPage {
    layout: Layout,
    counts: AccountExportCounts,
    mode: String,
    pasted_json: String,
    uptimeworker_snippet: &'static str,
    errors: FieldErrors,
    report: Option<ReportView>,
}

async fn render_page(
    state: &WebState,
    user: &SignedIn,
    mode: String,
    pasted_json: String,
    errors: FieldErrors,
    report: Option<ReportView>,
) -> Result<TransferPage, WebError> {
    let counts = account_counts(state.api(), user).await?;
    Ok(TransferPage {
        layout: Layout::signed_in("Import & export", "transfer", user),
        counts,
        mode,
        pasted_json,
        uptimeworker_snippet: UPTIME_WORKER_SNIPPET,
        errors,
        report,
    })
}

/// `GET /settings/transfer`.
pub(crate) async fn show(
    State(state): State<WebState>,
    user: SignedIn,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let page = render_page(
        &state,
        &user,
        "skip".into(),
        String::new(),
        FieldErrors::default(),
        None,
    )
    .await?;
    html(&page)
}

/// `GET /settings/transfer/export`: downloads the account's JSON export.
pub(crate) async fn export_download(
    State(state): State<WebState>,
    user: SignedIn,
    Query(params): Query<ExportParams>,
) -> Result<Response, WebError> {
    user.require_admin()?;
    let bundle = export_account(state.api(), &user, params.include_secrets()).await?;
    let body = serde_json::to_vec_pretty(&bundle).map_err(|error| {
        tracing::error!(%error, "export serialization failed");
        WebError::from(uptimefish_api::ApiError::internal())
    })?;
    let filename = if params.include_secrets() {
        "attachment; filename=\"uptimefish-export-with-secrets.json\""
    } else {
        "attachment; filename=\"uptimefish-export.json\""
    };
    Ok((
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            ),
            (
                header::CONTENT_DISPOSITION,
                HeaderValue::from_static(filename),
            ),
        ],
        body,
    )
        .into_response())
}

/// `POST /settings/transfer/import`: previews or executes an import from an
/// uploaded JSON file or pasted JSON text.
pub(crate) async fn import_submit(
    State(state): State<WebState>,
    user: SignedIn,
    mut form: Multipart,
) -> Result<Response, WebError> {
    user.require_admin()?;

    let mut file_bytes: Option<Vec<u8>> = None;
    let mut pasted_text = String::new();
    let mut mode_str = "skip".to_owned();
    let mut action = "import".to_owned();

    loop {
        let field = match form.next_field().await {
            Ok(Some(field)) => field,
            Ok(None) => break,
            Err(_) => {
                let mut errors = FieldErrors::default();
                errors.add("", "The upload could not be read. Try again.");
                let page = render_page(&state, &user, mode_str, pasted_text, errors, None).await?;
                return html_with(StatusCode::BAD_REQUEST, &page);
            }
        };
        let Some(name) = field.name().map(str::to_owned) else {
            continue;
        };
        match name.as_str() {
            "file" => {
                let mut bytes = Vec::new();
                let mut field = field;
                loop {
                    match field.chunk().await {
                        Ok(Some(chunk)) => {
                            if bytes.len() + chunk.len() > MAX_IMPORT_BYTES {
                                let mut errors = FieldErrors::default();
                                errors.add("file", "The file is larger than the 10 MiB limit.");
                                let page =
                                    render_page(&state, &user, mode_str, pasted_text, errors, None)
                                        .await?;
                                return html_with(StatusCode::PAYLOAD_TOO_LARGE, &page);
                            }
                            bytes.extend_from_slice(&chunk);
                        }
                        Ok(None) => break,
                        Err(_) => {
                            let mut errors = FieldErrors::default();
                            errors.add("file", "The uploaded file could not be read.");
                            let page =
                                render_page(&state, &user, mode_str, pasted_text, errors, None)
                                    .await?;
                            return html_with(StatusCode::BAD_REQUEST, &page);
                        }
                    }
                }
                if !bytes.is_empty() {
                    file_bytes = Some(bytes);
                }
            }
            "json" => match field.text().await {
                Ok(text) => {
                    if text.len() > MAX_IMPORT_BYTES {
                        let mut errors = FieldErrors::default();
                        errors.add("json", "The pasted JSON is larger than the 10 MiB limit.");
                        let page =
                            render_page(&state, &user, mode_str, String::new(), errors, None)
                                .await?;
                        return html_with(StatusCode::PAYLOAD_TOO_LARGE, &page);
                    }
                    pasted_text = text;
                }
                Err(_) => {
                    let mut errors = FieldErrors::default();
                    errors.add("json", "The pasted JSON could not be read.");
                    let page =
                        render_page(&state, &user, mode_str, String::new(), errors, None).await?;
                    return html_with(StatusCode::BAD_REQUEST, &page);
                }
            },
            "mode" => {
                if let Ok(value) = field.text().await {
                    mode_str = value;
                }
            }
            "action" => {
                if let Ok(value) = field.text().await {
                    action = value;
                }
            }
            _ => {}
        }
    }

    let mode = match mode_str.trim().to_ascii_lowercase().as_str() {
        "overwrite" => ImportMode::Overwrite,
        _ => {
            mode_str = "skip".into();
            ImportMode::Skip
        }
    };
    let dry_run = action.trim().eq_ignore_ascii_case("preview");

    let raw_text = if let Some(bytes) = file_bytes {
        match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(_) => {
                let mut errors = FieldErrors::default();
                errors.add("file", "The file must be UTF-8 encoded JSON.");
                let page = render_page(&state, &user, mode_str, pasted_text, errors, None).await?;
                return html_with(StatusCode::UNPROCESSABLE_ENTITY, &page);
            }
        }
    } else {
        pasted_text.clone()
    };

    if raw_text.trim().is_empty() {
        let mut errors = FieldErrors::default();
        errors.add("file", "Choose a JSON file or paste JSON below.");
        let page = render_page(&state, &user, mode_str, pasted_text, errors, None).await?;
        return html_with(StatusCode::UNPROCESSABLE_ENTITY, &page);
    }

    let payload: serde_json::Value = match serde_json::from_str(&raw_text) {
        Ok(value) => value,
        Err(error) => {
            let mut errors = FieldErrors::default();
            errors.add("json", format!("Invalid JSON: {error}"));
            let echo = if raw_text.len() <= MAX_PREVIEW_ECHO_BYTES {
                raw_text
            } else {
                String::new()
            };
            let page = render_page(&state, &user, mode_str, echo, errors, None).await?;
            return html_with(StatusCode::UNPROCESSABLE_ENTITY, &page);
        }
    };

    match import_account(
        state.api(),
        &user,
        payload,
        ImportOptions {
            mode: Some(mode),
            dry_run,
        },
    )
    .await
    {
        Ok(report) => {
            let echo = if dry_run && raw_text.len() <= MAX_PREVIEW_ECHO_BYTES {
                raw_text
            } else {
                String::new()
            };
            let page = render_page(
                &state,
                &user,
                mode_str,
                echo,
                FieldErrors::default(),
                Some(ReportView::from_report(report)),
            )
            .await?;
            html(&page)
        }
        Err(error) => {
            let mut errors = FieldErrors::default();
            errors.add("", crate::error::sentence(error.message()));
            let echo = if raw_text.len() <= MAX_PREVIEW_ECHO_BYTES {
                raw_text
            } else {
                String::new()
            };
            let page = render_page(&state, &user, mode_str, echo, errors, None).await?;
            html_with(StatusCode::UNPROCESSABLE_ENTITY, &page)
        }
    }
}

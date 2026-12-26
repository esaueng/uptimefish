//! Settings -> Import & export: download an account snapshot or import
//! from Uptime Fish, Uptime Worker (`wgsglobalservices/uptimeworker`), or
//! Uptime Kuma JSON backups.

use std::error::Error;

use askama::Template;
use axum::extract::multipart::MultipartError;
use axum::extract::{Multipart, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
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

const NOT_JSON: &str = "This is not a JSON file. Choose the .json file you exported.";

/// Keep the uploaded/pasted JSON in the form after a dry-run preview up to
/// this size so the user can review and click Import immediately.
const MAX_PREVIEW_ECHO_BYTES: usize = 2 * 1024 * 1024;

/// One-line console snippet for exporting all resources from a signed-in
/// Uptime Worker (`wgsglobalservices/uptimeworker`) browser session. Its
/// status pages come as an object keyed by id, not as a list.
const UPTIME_WORKER_SNIPPET: &str = r#"(async()=>{const g=async u=>(await fetch(u,{credentials:"include"})).json();const[m,t,n,sp,mt]=await Promise.all([g("/api/monitors"),g("/api/tags"),g("/api/notifications"),g("/api/status-pages"),g("/api/maintenances")]);const pages=Object.values(sp.statusPages||{});const statusPageDetails=await Promise.all(pages.map(p=>g("/api/status-page/"+encodeURIComponent(p.slug)).then(d=>d.config?d:{config:p}).catch(()=>({config:p}))));const b=new Blob([JSON.stringify({monitors:m.monitors||[],tags:t.tags||[],notifications:n.notifications||[],statusPages:pages,statusPageDetails,maintenances:mt.maintenances||[]},null,2)],{type:"application/json"});const a=document.createElement("a");a.href=URL.createObjectURL(b);a.download="uptimeworker-export.json";a.click();})();"#;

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
    summary_class: &'static str,
    headline: String,
    details: Vec<String>,
    pings: Vec<PingIssuedView>,
    items: Vec<ReportItemView>,
}

impl ReportView {
    fn from_report(report: ImportReport) -> Self {
        let c = &report.counts;
        let (create, update) = if report.dry_run {
            ("to create", "to update")
        } else {
            ("created", "updated")
        };
        let parts = [
            (c.monitors_created, "monitor", "monitors", create),
            (c.monitors_updated, "monitor", "monitors", update),
            (c.monitors_skipped, "monitor", "monitors", "skipped"),
            (c.monitors_unsupported, "monitor", "monitors", "unsupported"),
            (c.monitors_failed, "monitor", "monitors", "failed"),
            (c.groups_created, "group", "groups", create),
            (c.tags_created, "tag", "tags", create),
            (c.channels_created, "channel", "channels", create),
            (c.channels_updated, "channel", "channels", update),
            (c.channels_skipped, "channel", "channels", "skipped"),
            (c.channels_unsupported, "channel", "channels", "unsupported"),
            (c.channels_failed, "channel", "channels", "failed"),
            (
                c.status_pages_created,
                "status page",
                "status pages",
                create,
            ),
            (
                c.status_pages_updated,
                "status page",
                "status pages",
                update,
            ),
            (
                c.status_pages_skipped,
                "status page",
                "status pages",
                "skipped",
            ),
            (
                c.status_pages_failed,
                "status page",
                "status pages",
                "failed",
            ),
            (
                c.maintenance_created,
                "maintenance window",
                "maintenance windows",
                create,
            ),
            (
                c.maintenance_skipped,
                "maintenance window",
                "maintenance windows",
                "skipped",
            ),
            (
                c.maintenance_unsupported,
                "maintenance window",
                "maintenance windows",
                "unsupported",
            ),
            (
                c.maintenance_failed,
                "maintenance window",
                "maintenance windows",
                "failed",
            ),
        ];
        let details = parts
            .into_iter()
            .filter(|(count, ..)| *count > 0)
            .map(|(count, one, many, what)| {
                format!("{count} {} {what}", if count == 1 { one } else { many })
            })
            .collect();

        let headline = if report.dry_run {
            format!(
                "Preview ready ({} format). Nothing has been saved yet.",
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

impl TransferPage {
    /// Whether this page answers a preview.
    fn previewed(&self) -> bool {
        self.report.as_ref().is_some_and(|report| report.dry_run)
    }

    /// Whether what was previewed is still in the form, ready to import. A
    /// large file is not echoed, so it has to be chosen again.
    fn can_import_now(&self) -> bool {
        self.previewed() && !self.pasted_json.is_empty()
    }

    /// Whether the steps are folded away under a report, which is then what
    /// matters on the page.
    fn steps_folded(&self) -> bool {
        self.report.is_some() && (self.can_import_now() || !self.previewed())
    }
}

/// Whether an upload could not be read because it goes over the body limit.
/// `MultipartError::status` misses it once a layer has wrapped the body.
fn is_too_large(error: &MultipartError) -> bool {
    let mut cause = error.source();
    while let Some(error) = cause {
        if error.is::<http_body_util::LengthLimitError>() {
            return true;
        }
        cause = error.source();
    }
    false
}

/// The answer to an upload that could not be read.
fn refused(too_large: bool) -> StatusCode {
    if too_large {
        StatusCode::PAYLOAD_TOO_LARGE
    } else {
        StatusCode::BAD_REQUEST
    }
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
) -> Result<Response, WebError> {
    user.require_admin()?;
    let bundle = export_account(state.api(), &user).await?;
    let body = serde_json::to_vec_pretty(&bundle).map_err(|error| {
        tracing::error!(%error, "export serialization failed");
        WebError::from(uptimefish_api::ApiError::internal())
    })?;
    let filename = "attachment; filename=\"uptimefish-export.json\"";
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
            Err(error) => {
                let too_large = is_too_large(&error);
                let mut errors = FieldErrors::default();
                errors.add(
                    "",
                    if too_large {
                        "The upload is larger than the 10 MiB limit."
                    } else {
                        "The upload could not be read. Try again."
                    },
                );
                let page = render_page(&state, &user, mode_str, pasted_text, errors, None).await?;
                return html_with(refused(too_large), &page);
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
                        Err(error) => {
                            let too_large = is_too_large(&error);
                            let mut errors = FieldErrors::default();
                            errors.add(
                                "file",
                                if too_large {
                                    "The file is larger than the 10 MiB limit."
                                } else {
                                    "The uploaded file could not be read."
                                },
                            );
                            let page =
                                render_page(&state, &user, mode_str, pasted_text, errors, None)
                                    .await?;
                            return html_with(refused(too_large), &page);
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
                Err(error) => {
                    let too_large = is_too_large(&error);
                    let mut errors = FieldErrors::default();
                    errors.add(
                        "json",
                        if too_large {
                            "The pasted JSON is larger than the 10 MiB limit."
                        } else {
                            "The pasted JSON could not be read."
                        },
                    );
                    let page =
                        render_page(&state, &user, mode_str, String::new(), errors, None).await?;
                    return html_with(refused(too_large), &page);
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

    let from_file = file_bytes.is_some();
    let raw_text = if let Some(bytes) = file_bytes {
        match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(_) => {
                let mut errors = FieldErrors::default();
                errors.add("file", NOT_JSON);
                let page = render_page(&state, &user, mode_str, pasted_text, errors, None).await?;
                return html_with(StatusCode::UNPROCESSABLE_ENTITY, &page);
            }
        }
    } else {
        pasted_text.clone()
    };

    if raw_text.trim().is_empty() {
        let mut errors = FieldErrors::default();
        errors.add(
            "file",
            "Choose the .json file you exported, or paste its JSON below.",
        );
        let page = render_page(&state, &user, mode_str, pasted_text, errors, None).await?;
        return html_with(StatusCode::UNPROCESSABLE_ENTITY, &page);
    }

    let payload: serde_json::Value = match serde_json::from_str(&raw_text) {
        Ok(value) => value,
        Err(error) => {
            let mut errors = FieldErrors::default();
            let (field, message) = if from_file {
                ("file", NOT_JSON)
            } else {
                (
                    "json",
                    "This is not JSON. Paste everything in the .json file you exported.",
                )
            };
            errors.add(field, format!("{message} What went wrong: {error}."));
            // What was pasted stays to be corrected; another file is chosen.
            let echo = if !from_file && raw_text.len() <= MAX_PREVIEW_ECHO_BYTES {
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

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::guard::truncate_utf8;
use crate::local_http::get_json;
use crate::sandbox::strip_verbatim_prefix;
use crate::task_bus::TaskTemplate;

use super::session::HealthResponse;
use super::watchdog::execute_delegate_internal;
use super::{
    DelegateError, DelegateErrorKind, EXIT_CANCELLED, EXIT_CDP_UNAVAILABLE, EXIT_COMPLETED,
    EXIT_COMPLETED_UNREPORTED, EXIT_FAILED, EXIT_GATE_MISMATCH, EXIT_GATEWAY_UNREACHABLE,
    EXIT_LOCAL_ERROR, EXIT_NEEDS_HUMAN, EXIT_NEEDS_INPUT, EXIT_REVIEW_REJECTED, EXIT_TIMED_OUT,
    EXIT_WORKSPACE_CONFLICT, OutputFormat, emit_error_json, exit_reason_for_code,
    parse_web_model_candidates,
};

#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum StringOrVec {
    One(String),
    Many(Vec<String>),
}

impl StringOrVec {
    fn into_vec(self) -> Vec<String> {
        match self {
            Self::One(s) => vec![s],
            Self::Many(v) => v,
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct BatchDefaults {
    pub workspace: Option<PathBuf>,
    pub ui_mode: Option<String>,
    pub web_model: Option<StringOrVec>,
    pub mention: Option<String>,
    pub timeout_sec: Option<u64>,
    pub approval_timeout_sec: Option<u64>,
    pub acceptance_timeout_sec: Option<u64>,
    pub max_acceptance_retries: Option<u32>,
    pub cross_review: Option<bool>,
    pub review_model: Option<StringOrVec>,
    pub review_timeout_sec: Option<u64>,
    pub fail_on_review_blocker: Option<bool>,
    #[serde(default)]
    pub attach_any: Option<bool>,
    #[serde(default)]
    pub isolate: Option<bool>,
    #[serde(default)]
    pub base_ref: Option<String>,
    #[serde(default)]
    pub export_patch_only: Option<bool>,
    #[serde(default)]
    pub share_cargo_target: Option<bool>,
    #[serde(default)]
    pub cache_ttl_sec: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct BatchTaskItem {
    pub id: Option<String>,
    pub prompt: Option<String>,
    pub task_file: Option<PathBuf>,
    pub template: Option<TaskTemplate>,
    pub mode: Option<String>,
    pub workspace: Option<PathBuf>,
    #[serde(default, alias = "constraints")]
    pub constraint: Vec<String>,
    #[serde(default, alias = "acceptance_commands")]
    pub acceptance: Vec<String>,
    #[serde(default, alias = "acceptance_criteria")]
    pub acceptance_note: Vec<String>,
    pub acceptance_cwd: Option<String>,
    pub acceptance_timeout_sec: Option<u64>,
    pub max_acceptance_retries: Option<u32>,
    pub timeout_sec: Option<u64>,
    pub web_model: Option<StringOrVec>,
    pub ui_mode: Option<String>,
    pub cross_review: Option<bool>,
    pub fail_on_review_blocker: Option<bool>,
    pub continue_on_error: Option<bool>,
    #[serde(default, alias = "attachments")]
    pub attach: Vec<String>,
    #[serde(default)]
    pub attach_any: Option<bool>,
    #[serde(default)]
    pub isolate: Option<bool>,
    #[serde(default)]
    pub base_ref: Option<String>,
    #[serde(default)]
    pub export_patch_only: Option<bool>,
    #[serde(default)]
    pub share_cargo_target: Option<bool>,
    #[serde(default)]
    pub cache_ttl_sec: Option<u64>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct BatchManifest {
    pub batch_id: Option<String>,
    pub stop_on_error: Option<bool>,
    #[serde(default)]
    pub defaults: BatchDefaults,
    pub tasks: Vec<BatchTaskItem>,
}

#[derive(Clone, Debug)]
pub struct BatchCliOptions {
    pub batch_file: PathBuf,
    pub port: u16,
    pub cdp_port: u16,
    pub mention: Option<String>,
    pub ui_mode: Option<String>,
    pub web_model_candidates: Vec<String>,
    pub stop_on_error: bool,
    pub max_stdout_bytes: usize,
    pub report_path: Option<PathBuf>,
    pub format: OutputFormat,
    pub selectors_path: Option<PathBuf>,
    pub resume: bool,
    pub cache_ttl_sec: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchItemCompact {
    pub id: String,
    pub index: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    pub status: String,
    pub exit_code: i32,
    pub exit_reason: String,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BatchDelegateReport {
    pub batch_id: String,
    pub status: String,
    pub exit_code: i32,
    pub exit_reason: String,
    pub total: usize,
    pub succeeded: usize,
    pub failed: usize,
    pub skipped: usize,
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report_path: Option<String>,
    pub items: Vec<BatchItemCompact>,
}

fn generate_batch_id() -> String {
    let mut bytes = [0u8; 3];
    rand::fill(&mut bytes);
    format!(
        "batch_{}_{:02x}{:02x}{:02x}",
        Utc::now().format("%Y%m%d_%H%M%S"),
        bytes[0],
        bytes[1],
        bytes[2]
    )
}

pub fn batch_exit_code_priority(code: i32) -> u8 {
    match code {
        EXIT_NEEDS_HUMAN => 12,
        EXIT_GATEWAY_UNREACHABLE => 11,
        EXIT_CDP_UNAVAILABLE => 10,
        EXIT_GATE_MISMATCH => 9,
        EXIT_WORKSPACE_CONFLICT => 8,
        EXIT_REVIEW_REJECTED => 7,
        EXIT_FAILED => 6,
        EXIT_TIMED_OUT => 5,
        EXIT_NEEDS_INPUT => 4,
        EXIT_COMPLETED_UNREPORTED => 3,
        EXIT_CANCELLED => 2,
        EXIT_COMPLETED => 0,
        _ => 1,
    }
}

pub fn aggregate_batch_exit_code(codes: &[i32]) -> i32 {
    codes
        .iter()
        .copied()
        .filter(|&c| c != EXIT_COMPLETED)
        .max_by_key(|&c| batch_exit_code_priority(c))
        .unwrap_or(EXIT_COMPLETED)
}

fn is_blocking_batch_exit(code: i32) -> bool {
    matches!(
        code,
        EXIT_NEEDS_HUMAN | EXIT_GATEWAY_UNREACHABLE | EXIT_CDP_UNAVAILABLE
    )
}

pub fn serialize_bounded_batch_json(report: &BatchDelegateReport, max_bytes: usize) -> String {
    if let Ok(pretty) = serde_json::to_string_pretty(report)
        && pretty.len() <= max_bytes
    {
        return pretty;
    }
    let mut trimmed = report.clone();
    if let Ok(compact) = serde_json::to_string(&trimmed)
        && compact.len() <= max_bytes
    {
        return compact;
    }
    for cap in [128usize, 48, 0] {
        for item in &mut trimmed.items {
            if cap == 0 {
                item.summary = None;
            } else if let Some(ref mut s) = item.summary {
                *s = truncate_utf8(s, cap, "…");
            }
        }
        if let Ok(compact) = serde_json::to_string(&trimmed)
            && compact.len() <= max_bytes
        {
            return compact;
        }
    }
    for item in &mut trimmed.items {
        item.report_path = None;
    }
    if let Ok(compact) = serde_json::to_string(&trimmed)
        && compact.len() <= max_bytes
    {
        return compact;
    }
    while trimmed.items.len() > 1 {
        trimmed.items.pop();
        if let Ok(compact) = serde_json::to_string(&trimmed)
            && compact.len() <= max_bytes
        {
            return compact;
        }
    }
    trimmed.items.clear();
    serde_json::to_string(&trimmed).unwrap_or_else(|_| "{}".into())
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct BatchCheckpoint {
    batch_id: String,
    items: Vec<BatchItemCompact>,
}

fn batch_checkpoint_path(workspace_root: Option<&Path>, batch_id: &str) -> PathBuf {
    let base = workspace_root
        .unwrap_or(Path::new("."))
        .join(".mcp-trash")
        .join("reports");
    base.join(format!("batch_{batch_id}.checkpoint.json"))
}

fn load_batch_checkpoint(
    workspace_root: Option<&Path>,
    batch_id: &str,
) -> std::collections::HashMap<String, BatchItemCompact> {
    let path = batch_checkpoint_path(workspace_root, batch_id);
    let Ok(raw) = fs::read_to_string(&path) else {
        return std::collections::HashMap::new();
    };
    let Ok(cp) = serde_json::from_str::<BatchCheckpoint>(&raw) else {
        return std::collections::HashMap::new();
    };
    cp.items
        .into_iter()
        .filter(|it| it.exit_code == EXIT_COMPLETED && it.status != "skipped")
        .map(|it| (it.id.clone(), it))
        .collect()
}

fn save_batch_checkpoint(
    workspace_root: Option<&Path>,
    batch_id: &str,
    items: &[BatchItemCompact],
) {
    let target = batch_checkpoint_path(workspace_root, batch_id);
    let Some(parent) = target.parent() else {
        return;
    };
    if fs::create_dir_all(parent).is_err() {
        return;
    }
    let cp = BatchCheckpoint {
        batch_id: batch_id.to_owned(),
        items: items.to_vec(),
    };
    let Ok(bytes) = serde_json::to_vec_pretty(&cp) else {
        return;
    };
    let Ok(mut tmp) = NamedTempFile::new_in(parent) else {
        return;
    };
    if tmp.write_all(&bytes).is_err() {
        return;
    }
    let _ = tmp.persist(&target);
}

fn write_batch_report(
    report: &mut BatchDelegateReport,
    workspace_root: Option<&Path>,
    override_path: Option<&Path>,
) -> Option<String> {
    let raw_target = match override_path {
        Some(p) if p.is_absolute() => p.to_path_buf(),
        Some(p) => workspace_root.unwrap_or(Path::new(".")).join(p),
        None => workspace_root
            .unwrap_or(Path::new("."))
            .join(".mcp-trash")
            .join("reports")
            .join(format!("{}.json", report.batch_id)),
    };
    let parent = raw_target.parent()?;
    if fs::create_dir_all(parent).is_err() {
        return None;
    }
    let abs_target = fs::canonicalize(parent)
        .ok()
        .and_then(|p| raw_target.file_name().map(|name| p.join(name)))
        .unwrap_or_else(|| raw_target.clone());
    let display_path = strip_verbatim_prefix(&abs_target).display().to_string();
    report.report_path = Some(display_path.clone());
    let Ok(bytes) = serde_json::to_vec_pretty(report) else {
        return None;
    };
    let Ok(mut temp) = NamedTempFile::new_in(parent) else {
        return None;
    };
    if temp.write_all(&bytes).is_err() || temp.as_file().sync_all().is_err() {
        return None;
    }
    if temp.persist(&abs_target).is_err() {
        return None;
    }
    Some(display_path)
}
pub async fn run_delegate_batch(cli: BatchCliOptions) -> i32 {
    let started = Instant::now();
    let raw = match fs::read_to_string(&cli.batch_file) {
        Ok(s) => s,
        Err(err) => {
            let de = DelegateError::new(
                DelegateErrorKind::LocalError,
                format!(
                    "failed to read batch file {}: {err}",
                    cli.batch_file.display()
                ),
            );
            eprintln!("gemlatch delegate-batch: {}", de.message);
            if cli.format == OutputFormat::Json {
                println!("{}", emit_error_json(&de));
            }
            return EXIT_LOCAL_ERROR;
        }
    };
    let manifest: BatchManifest = match serde_json::from_str(&raw) {
        Ok(m) => m,
        Err(err) => {
            let de = DelegateError::new(
                DelegateErrorKind::LocalError,
                format!("invalid batch manifest JSON: {err}"),
            );
            eprintln!("gemlatch delegate-batch: {}", de.message);
            if cli.format == OutputFormat::Json {
                println!("{}", emit_error_json(&de));
            }
            return EXIT_LOCAL_ERROR;
        }
    };
    if manifest.tasks.is_empty() {
        let de = DelegateError::new(
            DelegateErrorKind::LocalError,
            "batch manifest must contain at least one task",
        );
        eprintln!("gemlatch delegate-batch: {}", de.message);
        if cli.format == OutputFormat::Json {
            println!("{}", emit_error_json(&de));
        }
        return EXIT_LOCAL_ERROR;
    }

    let manifest_dir = cli
        .batch_file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut resolved_prompts = Vec::with_capacity(manifest.tasks.len());
    for (idx, item) in manifest.tasks.iter().enumerate() {
        let item_label = item
            .id
            .clone()
            .unwrap_or_else(|| format!("item_{}", idx + 1));
        if let Some(mode) = item.mode.as_deref()
            && !matches!(mode, "new" | "continue")
        {
            let de = DelegateError::new(
                DelegateErrorKind::LocalError,
                format!("task '{item_label}' has unsupported mode '{mode}'"),
            );
            eprintln!("gemlatch delegate-batch: {}", de.message);
            if cli.format == OutputFormat::Json {
                println!("{}", emit_error_json(&de));
            }
            return EXIT_LOCAL_ERROR;
        }
        let prompt = match (&item.prompt, &item.task_file) {
            (Some(p), None) if !p.trim().is_empty() => p.clone(),
            (None, Some(tf)) => {
                let path = if tf.is_absolute() {
                    tf.clone()
                } else {
                    manifest_dir.join(tf)
                };
                match fs::read_to_string(&path) {
                    Ok(content) if !content.trim().is_empty() => content,
                    Ok(_) => {
                        let de = DelegateError::new(
                            DelegateErrorKind::LocalError,
                            format!("task '{item_label}' task_file {} is empty", path.display()),
                        );
                        eprintln!("gemlatch delegate-batch: {}", de.message);
                        if cli.format == OutputFormat::Json {
                            println!("{}", emit_error_json(&de));
                        }
                        return EXIT_LOCAL_ERROR;
                    }
                    Err(err) => {
                        let de = DelegateError::new(
                            DelegateErrorKind::LocalError,
                            format!(
                                "task '{item_label}' cannot read task_file {}: {err}",
                                path.display()
                            ),
                        );
                        eprintln!("gemlatch delegate-batch: {}", de.message);
                        if cli.format == OutputFormat::Json {
                            println!("{}", emit_error_json(&de));
                        }
                        return EXIT_LOCAL_ERROR;
                    }
                }
            }
            _ => {
                let de = DelegateError::new(
                    DelegateErrorKind::LocalError,
                    format!(
                        "task '{item_label}' must specify either non-empty prompt or task_file"
                    ),
                );
                eprintln!("gemlatch delegate-batch: {}", de.message);
                if cli.format == OutputFormat::Json {
                    println!("{}", emit_error_json(&de));
                }
                return EXIT_LOCAL_ERROR;
            }
        };
        resolved_prompts.push(prompt);
    }
    let batch_id = manifest
        .batch_id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(generate_batch_id);
    let global_stop_on_error = cli.stop_on_error || manifest.stop_on_error.unwrap_or(false);

    let health_root = get_json::<HealthResponse>(cli.port, "/health", Duration::from_secs(2))
        .await
        .ok()
        .and_then(|h| h.root)
        .map(PathBuf::from);
    let report_workspace_root = manifest.defaults.workspace.clone().or(health_root);

    let default_models = if !cli.web_model_candidates.is_empty() {
        cli.web_model_candidates.clone()
    } else if let Some(m) = manifest.defaults.web_model.clone() {
        parse_web_model_candidates(&m.into_vec())
    } else {
        Vec::new()
    };
    let default_review_models = manifest
        .defaults
        .review_model
        .clone()
        .map(|m| parse_web_model_candidates(&m.into_vec()))
        .unwrap_or_default();

    let completed_checkpoint = if cli.resume {
        load_batch_checkpoint(report_workspace_root.as_deref(), &batch_id)
    } else {
        std::collections::HashMap::new()
    };

    let mut items_out: Vec<BatchItemCompact> = Vec::with_capacity(manifest.tasks.len());
    let mut error_codes: Vec<i32> = Vec::new();
    let mut abort_reason: Option<String> = None;

    for (idx, (item, prompt)) in manifest.tasks.into_iter().zip(resolved_prompts).enumerate() {
        let item_id = item
            .id
            .clone()
            .unwrap_or_else(|| format!("item_{}", idx + 1));
        if let Some(prev) = completed_checkpoint.get(&item_id) {
            eprintln!(
                "[GemLatch] Resuming batch '{batch_id}': skipping already completed item '{item_id}'."
            );
            let mut resumed = prev.clone();
            resumed.index = idx;
            items_out.push(resumed);
            continue;
        }
        if let Some(ref reason) = abort_reason {
            items_out.push(BatchItemCompact {
                id: item_id,
                index: idx,
                task_id: None,
                status: "skipped".into(),
                exit_code: EXIT_LOCAL_ERROR,
                exit_reason: "skipped".into(),
                duration_ms: 0,
                report_path: None,
                summary: Some(reason.clone()),
            });
            continue;
        }

        let item_models = item
            .web_model
            .clone()
            .map(|m| parse_web_model_candidates(&m.into_vec()))
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| default_models.clone());
        let continue_chat = item.mode.as_deref() == Some("continue");
        let attachments: Vec<String> = item
            .attach
            .into_iter()
            .map(|raw| {
                if !raw.starts_with('@') && !Path::new(&raw).is_absolute() {
                    let candidate = manifest_dir.join(&raw);
                    if candidate.exists() {
                        return candidate.to_string_lossy().into_owned();
                    }
                }
                raw
            })
            .collect();
        let attach_any = item
            .attach_any
            .or(manifest.defaults.attach_any)
            .unwrap_or(false);
        let item_opts = super::DelegateOptions {
            prompt,
            constraints: item.constraint,
            acceptance_criteria: item.acceptance_note,
            acceptance_commands: item.acceptance,
            acceptance_cwd: item.acceptance_cwd,
            acceptance_timeout_sec: item
                .acceptance_timeout_sec
                .or(manifest.defaults.acceptance_timeout_sec)
                .unwrap_or(180),
            max_acceptance_retries: item
                .max_acceptance_retries
                .or(manifest.defaults.max_acceptance_retries)
                .unwrap_or(3),
            template: item.template,
            context_files: vec![],
            attachments,
            attach_any,
            review_feedback: None,
            port: cli.port,
            cdp_port: cli.cdp_port,
            mention: cli
                .mention
                .clone()
                .or_else(|| manifest.defaults.mention.clone()),
            ui_mode: item
                .ui_mode
                .or_else(|| cli.ui_mode.clone())
                .or_else(|| manifest.defaults.ui_mode.clone()),
            web_model_candidates: item_models,
            continue_chat,
            force: false,
            wait_if_busy_sec: super::DEFAULT_WAIT_IF_BUSY_SEC,
            timeout_sec: item
                .timeout_sec
                .or(manifest.defaults.timeout_sec)
                .unwrap_or(600),
            wait_for_approval: super::parse_wait_for_approval(
                false,
                std::env::var("GEMLATCH_WAIT_FOR_APPROVAL").ok().as_deref(),
            ),
            approval_timeout_sec: manifest.defaults.approval_timeout_sec.unwrap_or(180),
            cache_ttl_sec: item
                .cache_ttl_sec
                .or(manifest.defaults.cache_ttl_sec)
                .unwrap_or(cli.cache_ttl_sec),
            nudge_once: true,
            allow_text_sentinel: false,
            format: cli.format,
            selectors_path: cli.selectors_path.clone(),
            workspace: item
                .workspace
                .or_else(|| manifest.defaults.workspace.clone()),
            report_path: None,
            max_stdout_bytes: cli.max_stdout_bytes,
            cross_review: item
                .cross_review
                .or(manifest.defaults.cross_review)
                .unwrap_or(false),
            review_model_candidates: default_review_models.clone(),
            review_timeout_sec: manifest.defaults.review_timeout_sec.unwrap_or(300),
            fail_on_review_blocker: item
                .fail_on_review_blocker
                .or(manifest.defaults.fail_on_review_blocker)
                .unwrap_or(false),
            persist_session: true,
            batch_id: Some(batch_id.clone()),
            batch_index: Some(idx),
            allowed_write_globs: Vec::new(),
            forbidden_paths: Vec::new(),
            managed: if item.isolate.or(manifest.defaults.isolate).unwrap_or(false) {
                let item_timeout = item
                    .timeout_sec
                    .or(manifest.defaults.timeout_sec)
                    .unwrap_or(600);
                let item_review = item
                    .cross_review
                    .or(manifest.defaults.cross_review)
                    .unwrap_or(false);
                let review_timeout = manifest.defaults.review_timeout_sec.unwrap_or(300);
                Some(crate::runtime_state::ManagedTaskRequest {
                    isolate: true,
                    base_ref: item
                        .base_ref
                        .clone()
                        .or_else(|| manifest.defaults.base_ref.clone()),
                    export_patch_only: item
                        .export_patch_only
                        .or(manifest.defaults.export_patch_only)
                        .unwrap_or(false),
                    share_cargo_target: item
                        .share_cargo_target
                        .or(manifest.defaults.share_cargo_target)
                        .unwrap_or(false),
                    timeout_sec: item_timeout
                        .saturating_add(if item_review { review_timeout } else { 0 })
                        .saturating_add(60),
                    worker_pid: Some(std::process::id()),
                })
            } else {
                None
            },
            detach: false,
            lease_owner: None,
        };

        let item_started = Instant::now();
        match execute_delegate_internal(item_opts).await {
            Ok(rep) => {
                let code = rep.exit_code;
                let reason = rep.exit_reason.clone();
                if code != EXIT_COMPLETED {
                    error_codes.push(code);
                    let should_stop = is_blocking_batch_exit(code)
                        || item.continue_on_error == Some(false)
                        || (item.continue_on_error.is_none() && global_stop_on_error);
                    if should_stop {
                        abort_reason = Some(format!(
                            "Aborted after '{item_id}' exited with {code} ({reason})"
                        ));
                    }
                }
                items_out.push(BatchItemCompact {
                    id: item_id,
                    index: idx,
                    task_id: Some(rep.task_id),
                    status: reason.clone(),
                    exit_code: code,
                    exit_reason: reason,
                    duration_ms: rep.duration_ms,
                    report_path: rep.report_path,
                    summary: Some(truncate_utf8(&rep.summary, 200, "…")),
                });
            }
            Err(err) => {
                let code = err.kind.exit_code();
                let reason = err.kind.reason().to_owned();
                error_codes.push(code);
                let should_stop = is_blocking_batch_exit(code)
                    || item.continue_on_error == Some(false)
                    || (item.continue_on_error.is_none() && global_stop_on_error);
                if should_stop {
                    abort_reason = Some(format!(
                        "Aborted after '{item_id}' failed with {code} ({reason})"
                    ));
                }
                items_out.push(BatchItemCompact {
                    id: item_id,
                    index: idx,
                    task_id: None,
                    status: reason.clone(),
                    exit_code: code,
                    exit_reason: reason,
                    duration_ms: item_started.elapsed().as_millis() as u64,
                    report_path: None,
                    summary: Some(truncate_utf8(&err.message, 200, "…")),
                });
            }
        }
        save_batch_checkpoint(report_workspace_root.as_deref(), &batch_id, &items_out);
    }

    let total = items_out.len();
    let succeeded = items_out
        .iter()
        .filter(|i| i.exit_code == EXIT_COMPLETED && i.status != "skipped")
        .count();
    let skipped = items_out.iter().filter(|i| i.status == "skipped").count();
    let failed = total.saturating_sub(succeeded + skipped);
    let batch_exit_code = aggregate_batch_exit_code(&error_codes);
    let batch_exit_reason = exit_reason_for_code(batch_exit_code).to_owned();
    let batch_status = if batch_exit_code == EXIT_COMPLETED {
        "completed".to_owned()
    } else if skipped > 0 {
        "aborted".to_owned()
    } else {
        "failed".to_owned()
    };

    let mut report = BatchDelegateReport {
        batch_id,
        status: batch_status,
        exit_code: batch_exit_code,
        exit_reason: batch_exit_reason,
        total,
        succeeded,
        failed,
        skipped,
        duration_ms: started.elapsed().as_millis() as u64,
        report_path: None,
        items: items_out,
    };
    write_batch_report(
        &mut report,
        report_workspace_root.as_deref(),
        cli.report_path.as_deref(),
    );

    match cli.format {
        OutputFormat::Json => {
            println!(
                "{}",
                serialize_bounded_batch_json(&report, cli.max_stdout_bytes)
            );
        }
        OutputFormat::Markdown => {
            let mut out = format!(
                "## GemLatch Batch Report (`{}`)\n- **Status**: `{}` (exit={} `{}`)\n- **Counts**: {}/{} succeeded, {} failed, {} skipped\n",
                report.batch_id,
                report.status,
                report.exit_code,
                report.exit_reason,
                report.succeeded,
                report.total,
                report.failed,
                report.skipped
            );
            if let Some(ref path) = report.report_path {
                out.push_str(&format!("- **Full Report**: `{path}`\n"));
            }
            for item in &report.items {
                out.push_str(&format!(
                    "- **{}** (`{}`): exit={} `{}` ({}ms)\n",
                    item.id, item.index, item.exit_code, item.exit_reason, item.duration_ms
                ));
            }
            println!(
                "{}",
                truncate_utf8(&out, cli.max_stdout_bytes, "\n[truncated]")
            );
        }
    }

    batch_exit_code
}

#[cfg(test)]
mod checkpoint_tests {
    use super::*;

    #[test]
    fn batch_checkpoint_roundtrip_only_resumes_completed_items() {
        let dir = tempfile::tempdir().unwrap();
        let items = vec![
            BatchItemCompact {
                id: "repo_a".into(),
                index: 0,
                task_id: Some("task_1".into()),
                status: "completed".into(),
                exit_code: EXIT_COMPLETED,
                exit_reason: "completed".into(),
                duration_ms: 1200,
                report_path: None,
                summary: Some("A done".into()),
            },
            BatchItemCompact {
                id: "repo_b".into(),
                index: 1,
                task_id: Some("task_2".into()),
                status: "timed_out".into(),
                exit_code: EXIT_TIMED_OUT,
                exit_reason: "timed_out".into(),
                duration_ms: 5000,
                report_path: None,
                summary: Some("B timeout".into()),
            },
        ];
        save_batch_checkpoint(Some(dir.path()), "nightly_1", &items);
        let loaded = load_batch_checkpoint(Some(dir.path()), "nightly_1");
        assert!(loaded.contains_key("repo_a"));
        assert!(!loaded.contains_key("repo_b"));
        assert_eq!(loaded["repo_a"].summary.as_deref(), Some("A done"));
    }
}

use std::collections::BTreeMap;
use std::fs::{self, Permissions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use similar::TextDiff;
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

use super::args::{PatchEdit, RollbackLastArgs, SafePatchArgs};
use super::helpers::{bounded, poisoned, problem, read_text, reject_reserved_with_mode};
use super::{AgentTools, MAX_FILE_BYTES, MUTATION_RESPONSE_BYTES, ToolError, ToolResult, ToolText};
use crate::guard::truncate_utf8;
use crate::read_output::sha256_hex;
use crate::redact::{TextKind, introduces_placeholder};
use crate::sandbox::SandboxPath;
use crate::write_fence::{WriteFence, normalize_relative};

impl AgentTools {
    pub async fn safe_patch(&self, args: SafePatchArgs, cancel: CancellationToken) -> String {
        self.bounded_mutation_text(self.safe_patch_inner(args, cancel).await)
            .text
    }

    pub(super) async fn safe_patch_inner(
        &self,
        args: SafePatchArgs,
        cancel: CancellationToken,
    ) -> ToolResult<ToolText> {
        let _operation = self.mutation.lock().await;
        self.check_mutation()?;
        if cancel.is_cancelled() {
            return Err(problem("patch cancelled; no files changed"));
        }
        if let Some(preset) = &args.verify {
            self.executor.validate_verify(preset)?;
        }
        // No await inside preflight/commit: dropping a cancelled MCP future
        // cannot strand a partially applied batch between rename operations.
        let task_fence = self
            .task_bus
            .as_ref()
            .map(|bus| match self.bound_task_id.as_deref() {
                Some(id) => bus.write_fence_for_task(id),
                None => bus.active_write_fence(),
            })
            .transpose()?;
        let mut fences = vec![&self.fence];
        if let Some(fence) = &task_fence {
            fences.push(fence);
        }
        let (
            snapshot_id,
            ToolText {
                text: diff,
                mut redacted,
            },
        ) = self.commit_patch(args.edits, &fences, &cancel)?;
        let mut verify_failed = false;
        let mut suffix = String::new();
        if let Some(preset) = &args.verify {
            let result = self.executor.execute(preset, &[], None, cancel).await;
            suffix.push_str(&format!("\n[VERIFY RESULT] {preset}\n"));
            match result {
                Ok(result) => {
                    redacted += result.redacted;
                    let rendered = result.render();
                    if let Err(error) = self.ledger.lock().map_err(poisoned)?.record_verification(
                        preset,
                        result.passed(),
                        &rendered,
                    ) {
                        suffix.push_str(&format!(
                            "[LEDGER ERROR] verification ran but state was not saved: {error}\n"
                        ));
                    }
                    suffix.push_str(&rendered);
                    verify_failed = !result.passed();
                }
                Err(error) => {
                    let message = format!("[execution error] {error}");
                    if let Err(error) = self
                        .ledger
                        .lock()
                        .map_err(poisoned)?
                        .record_verification(preset, false, &message)
                    {
                        suffix.push_str(&format!("[LEDGER ERROR] {error}\n"));
                    }
                    suffix.push_str(&message);
                    verify_failed = true;
                }
            }
        }
        let guidance = match (&snapshot_id, verify_failed) {
            (Some(id), true) => format!(
                "\n[files kept; use rollback_last with snapshot_id={id} to restore this patch]\n"
            ),
            (None, true) => "\n[verification failed on unchanged files]\n".into(),
            _ => String::new(),
        };
        let header = snapshot_id.map_or_else(
            || "[NO CHANGES]\n".to_owned(),
            |id| format!("[SNAPSHOT] {id}\n"),
        );
        // Verification must remain visible even if a unified diff exceeds 32KiB.
        let (suffix, hits) = self.redactor.redact_counted(TextKind::Output, &suffix);
        redacted += hits;
        let suffix = truncate_utf8(&suffix, 20 * 1024, "\n[verification output truncated]");
        let budget =
            MUTATION_RESPONSE_BYTES.saturating_sub(header.len() + suffix.len() + guidance.len());
        Ok(ToolText {
            text: format!(
                "{header}{}{suffix}{guidance}",
                truncate_utf8(&diff, budget, "\n[diff truncated; narrow edits]")
            ),
            redacted,
        })
    }

    fn commit_patch(
        &self,
        edits: Vec<PatchEdit>,
        fences: &[&WriteFence],
        cancel: &CancellationToken,
    ) -> ToolResult<(Option<String>, ToolText)> {
        if edits.is_empty() {
            return Err(problem("safe_patch requires at least one edit"));
        }
        let mut files: Vec<PreparedFile> = Vec::new();
        let mut indices = BTreeMap::new();
        // Phase 1: all counts and paths are checked in memory, sequentially for
        // edits to the same file. No snapshots/temp files/ledger writes here.
        for edit in edits {
            if cancel.is_cancelled() {
                return Err(problem("patch cancelled; no files changed"));
            }
            if introduces_placeholder(&edit.old_str, &edit.new_str) {
                return Err(problem(
                    "safe_patch cannot write back redaction placeholders; no files changed",
                ));
            }
            if let Some(expected) = &edit.expected_sha256 {
                if edit.create {
                    return Err(problem(
                        "expected_sha256 cannot be combined with create=true",
                    ));
                }
                if !(8..=64).contains(&expected.len())
                    || !expected.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err(problem(
                        "expected_sha256 must be an 8–64 digit hexadecimal prefix",
                    ));
                }
            }
            if edit.create {
                if !edit.old_str.is_empty() {
                    return Err(problem("create=true requires empty old_str"));
                }
                if edit.expect.is_some() {
                    return Err(problem("expect cannot be combined with create=true"));
                }
                if edit.new_str.len() as u64 > MAX_FILE_BYTES {
                    return Err(problem(
                        "patched file exceeds 8MiB safety limit; no files changed",
                    ));
                }
                let path = self.resolve_path_for_create(&edit.path)?;
                self.check_write_fence(&path, fences)?;
                let relative = self.relative(&path);
                if indices.contains_key(&path) {
                    return Err(problem(format!(
                        "{relative}: file already staged for creation"
                    )));
                }
                let index = files.len();
                files.push(PreparedFile {
                    path: path.clone(),
                    relative,
                    original: String::new(),
                    updated: edit.new_str,
                    permissions: None,
                    existed: false,
                });
                indices.insert(path, index);
                continue;
            }
            if edit.old_str.is_empty() {
                return Err(problem("old_str must not be empty"));
            }
            let path = {
                let unrestricted = self.sandbox.is_unrestricted();
                reject_reserved_with_mode(Path::new(&edit.path), unrestricted)?;
                let candidate = self.sandbox.resolve_for_write(&edit.path)?;
                if indices.contains_key(&candidate) {
                    candidate
                } else {
                    self.resolve_path(&edit.path)?
                }
            };
            self.check_write_fence(&path, fences)?;
            let index = match indices.get(&path).copied() {
                Some(index) => index,
                None => {
                    let original = read_text(&path)?;
                    let permissions = fs::metadata(&path)?.permissions();
                    let index = files.len();
                    files.push(PreparedFile {
                        path: path.clone(),
                        relative: self.relative(&path),
                        updated: original.clone(),
                        original,
                        permissions: Some(permissions),
                        existed: true,
                    });
                    indices.insert(path, index);
                    index
                }
            };
            let file = &mut files[index];
            if let Some(expected) = &edit.expected_sha256 {
                let actual = sha256_hex(file.original.as_bytes());
                if !actual.starts_with(&expected.to_ascii_lowercase()) {
                    return Err(problem(format!(
                        "[CONFLICT] {}: file changed since read (expected {expected}, actual {actual}); re-read before patching",
                        file.relative
                    )));
                }
            }
            let mut matches = Vec::with_capacity(20);
            let mut count = 0usize;
            for (offset, _) in file.updated.match_indices(&edit.old_str) {
                if count < 20 {
                    matches.push(offset);
                }
                count += 1;
            }
            let expected = edit.expect.unwrap_or(1);
            if count != expected {
                let lines = matches
                    .iter()
                    .take(20)
                    .map(|&offset| {
                        (file.updated[..offset]
                            .bytes()
                            .filter(|byte| *byte == b'\n')
                            .count()
                            + 1)
                        .to_string()
                    })
                    .collect::<Vec<_>>();
                return Err(problem(format!(
                    "{}: expected {expected} matches, actual {}; lines: [{}]{}; no files changed",
                    file.relative,
                    count,
                    lines.join(", "),
                    if count > 20 { " (first 20)" } else { "" }
                )));
            }
            let unchanged = file.updated.len() - count * edit.old_str.len();
            let size = count
                .checked_mul(edit.new_str.len())
                .and_then(|n| n.checked_add(unchanged));
            if size.is_none_or(|n| n as u64 > MAX_FILE_BYTES) {
                return Err(problem(
                    "patched file exceeds 8MiB safety limit; no files changed",
                ));
            }
            file.updated = file.updated.replace(&edit.old_str, &edit.new_str);
        }
        files.retain(|file| !file.existed || file.original != file.updated);
        if files.is_empty() {
            return Ok((
                None,
                ToolText {
                    text: String::new(),
                    redacted: 0,
                },
            ));
        }
        ensure_unchanged(&self.sandbox, &files)?;
        if cancel.is_cancelled() {
            return Err(problem("patch cancelled; no files changed"));
        }
        let paths = files
            .iter()
            .map(|file| file.path.clone())
            .collect::<Vec<_>>();
        let mut staged = Vec::with_capacity(files.len());
        for file in &files {
            if !file.existed {
                let parent = file.path.parent().ok_or_else(|| {
                    problem(format!("missing parent directory for {}", file.relative))
                })?;
                fs::create_dir_all(parent)?;
                if self.sandbox.resolve_for_write(&file.path)? != file.path {
                    return Err(problem(format!(
                        "{} parent changed to unsafe path during staging",
                        file.relative
                    )));
                }
            }
            staged.push(stage_text(
                &file.path,
                &file.updated,
                file.permissions.as_ref(),
            )?);
        }
        let mut response = ToolText {
            text: String::new(),
            redacted: 0,
        };
        let mut records = Vec::with_capacity(files.len());
        for (index, file) in files.iter().enumerate() {
            if cancel.is_cancelled() {
                return Err(problem("patch cancelled; no files changed"));
            }
            let keep = index >= files.len().saturating_sub(crate::state::RECENT_LIMIT);
            let mut record = String::new();
            if keep || response.text.len() <= MUTATION_RESPONSE_BYTES {
                let (old_text, old_header) = if file.existed {
                    (file.original.as_str(), format!("a/{}", file.relative))
                } else {
                    ("", "/dev/null".to_owned())
                };
                let diff = TextDiff::from_lines(old_text, &file.updated)
                    .unified_diff()
                    .context_radius(3)
                    .header(&old_header, &format!("b/{}", file.relative))
                    .to_string();
                // Redact complete files before clipping to preserve multi-line matches.
                let (diff, hits) = self.redactor.redact_diff(&diff);
                response.redacted += hits;
                if response.text.len() <= MUTATION_RESPONSE_BYTES {
                    if index != 0 {
                        response.text.push('\n');
                    }
                    response.text.push_str(&truncate_utf8(
                        &diff,
                        MUTATION_RESPONSE_BYTES + 1,
                        "\n[diff truncated]",
                    ));
                }
                if keep {
                    record = truncate_utf8(&diff, 32768, "\n[diff truncated]");
                }
            }
            records.push((file.relative.clone(), record));
        }
        ensure_unchanged(&self.sandbox, &files)?;
        let mut transaction = self.snapshots.begin_patch(&paths, &staged)?;
        let snapshot_id = transaction.id().to_owned();
        if let Err(error) = ensure_unchanged(&self.sandbox, &files) {
            return Err(compensate(transaction, 0, error));
        }
        for (index, (file, temporary)) in files.iter().zip(staged).enumerate() {
            let write_result = (|| -> ToolResult<()> {
                if cancel.is_cancelled() {
                    return Err(problem("patch cancelled"));
                }
                transaction.before_write(index)?;
                if file.existed {
                    if !file.matches_original(&self.sandbox)? {
                        return Err(problem(format!(
                            "{} changed externally during commit",
                            file.relative
                        )));
                    }
                    temporary.persist(&file.path).map_err(|error| error.error)?;
                } else {
                    if self.sandbox.resolve_for_write(&file.path)? != file.path {
                        return Err(problem(format!(
                            "{} changed externally during commit",
                            file.relative
                        )));
                    }
                    match fs::symlink_metadata(&file.path) {
                        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                        Ok(_) => {
                            return Err(problem(format!(
                                "{} created externally during commit",
                                file.relative
                            )));
                        }
                        Err(error) => return Err(error.into()),
                    }
                    temporary
                        .persist_noclobber(&file.path)
                        .map_err(|error| error.error)?;
                }
                Ok(())
            })();
            if let Err(error) = write_result {
                return Err(compensate(transaction, index, error));
            }
        }
        let mut ledger = match self.ledger.lock() {
            Ok(ledger) => ledger,
            Err(error) => return Err(compensate(transaction, files.len(), poisoned(error).into())),
        };
        let previous = ledger.data().clone();
        if let Err(error) = ledger.record_edits(&records, &snapshot_id) {
            return Err(compensate(transaction, files.len(), Box::new(error)));
        }
        if let Err(error) = transaction.commit() {
            if let Err(ledger_error) = ledger.commit(previous) {
                return Err(compensate(
                    transaction,
                    files.len(),
                    problem(format!("{error}; ledger recovery failed: {ledger_error}")),
                ));
            }
            return Err(compensate(transaction, files.len(), Box::new(error)));
        }
        Ok((Some(snapshot_id), response))
    }

    fn check_write_fence(&self, path: &Path, fences: &[&WriteFence]) -> ToolResult<()> {
        if self.confine_writes_to_root && path.strip_prefix(self.sandbox.root()).is_err() {
            return Err(problem(
                "isolated workspace confines writes to the task worktree root",
            ));
        }
        if fences.iter().all(|fence| fence.is_empty()) {
            return Ok(());
        }
        let relative = path
            .strip_prefix(self.sandbox.root())
            .map_err(|_| problem("safe_patch write fence requires a workspace-relative target"))?;
        WriteFence::check_layers(&normalize_relative(relative), fences).map_err(|error| {
            problem(format!(
                "{}: {error}; no files changed",
                self.relative(path)
            ))
        })
    }

    pub async fn rollback_last(&self, args: RollbackLastArgs) -> String {
        let output = self.rollback_last_inner(args).await;
        let output = output.map(|text| self.redactor.redact(TextKind::Source, &text));
        bounded(output)
    }

    pub(super) async fn rollback_last_inner(&self, args: RollbackLastArgs) -> ToolResult<String> {
        let _operation = self.mutation.lock().await;
        self.check_mutation_for_restore()?;
        let id = match args.snapshot_id {
            Some(id) => id,
            None => self.snapshots.most_recent_id()?,
        };
        // Persist invalidation before the first possible filesystem change. Even a
        // compensated failure or interrupted operation must not leave a green check.
        self.ledger
            .lock()
            .map_err(poisoned)?
            .record_edits(&[], &id)?;
        let report = self.snapshots.restore_snapshot_detailed(Some(&id))?;
        if report.status != "restored" {
            let mut receipt = serde_json::to_value(&report)?;
            let total_files = report.files.len();
            // Keep a valid JSON receipt even for large restores. The durable
            // journal carries the full list and is named before the inline list.
            while serde_json::to_vec(&receipt)?.len() > 24 * 1024 {
                let files = receipt["files"].as_array_mut().expect("restore files");
                if files.is_empty() {
                    break;
                }
                files.truncate(files.len() / 2);
            }
            receipt["total_files"] = serde_json::json!(total_files);
            receipt["files_truncated"] = serde_json::json!(
                receipt["files"].as_array().expect("restore files").len() < total_files
            );
            return Err(problem(format!(
                "[RESTORE {}] {}\n{}",
                report.status.to_uppercase(),
                id,
                serde_json::to_string(&receipt)?
            )));
        }
        if let Err(error) = self.ledger.lock().map_err(poisoned)?.record_rollback(&id) {
            return Ok(format!(
                "[RESTORED] {id}\n[LEDGER ERROR] files restored, state not saved: {error}"
            ));
        }
        Ok(format!(
            "[RESTORED] {id}\nprevious check is stale; run cargo_check to revalidate"
        ))
    }
}

struct PreparedFile {
    path: PathBuf,
    relative: String,
    original: String,
    updated: String,
    permissions: Option<Permissions>,
    existed: bool,
}

impl PreparedFile {
    fn matches_original(&self, sandbox: &SandboxPath) -> ToolResult<bool> {
        Ok(sandbox.resolve_existing_in_root(&self.path)? == self.path
            && Some(fs::metadata(&self.path)?.permissions()) == self.permissions
            && fs::read(&self.path)? == self.original.as_bytes())
    }
}

fn ensure_unchanged(sandbox: &SandboxPath, files: &[PreparedFile]) -> ToolResult<()> {
    for file in files {
        if file.existed {
            if !file.matches_original(sandbox)? {
                return Err(problem(format!(
                    "{} changed externally; no files changed",
                    file.relative
                )));
            }
        } else {
            if sandbox.resolve_for_write(&file.path)? != file.path {
                return Err(problem(format!(
                    "{} changed externally; no files changed",
                    file.relative
                )));
            }
            match fs::symlink_metadata(&file.path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Ok(_) => {
                    return Err(problem(format!(
                        "{} created externally; no files changed",
                        file.relative
                    )));
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}

fn stage_text(
    path: &Path,
    text: &str,
    permissions: Option<&Permissions>,
) -> io::Result<NamedTempFile> {
    let mut temporary = tempfile::Builder::new()
        .prefix(".gemlatch-stage-")
        .tempfile_in(
            path.parent()
                .ok_or_else(|| io::Error::other("missing file parent"))?,
        )?;
    temporary.write_all(text.as_bytes())?;
    if let Some(permissions) = permissions {
        temporary.as_file().set_permissions(permissions.clone())?;
    }
    temporary.as_file().sync_all()?;
    Ok(temporary)
}

fn compensate(
    transaction: crate::snapshot::PatchTransaction<'_>,
    written: usize,
    cause: ToolError,
) -> ToolError {
    let id = transaction.id().to_owned();
    let detail = match transaction.abort(written) {
        Ok(report) if !report.pending => "all applied writes restored".to_owned(),
        Ok(report) => format!(
            "RECOVERY REQUIRED: {} (see {})",
            report.error.unwrap_or_default(),
            report.journal_path.display()
        ),
        Err(error) => format!("RECOVERY REQUIRED: {error}"),
    };
    problem(format!("commit failed: {cause}; {detail}; snapshot: {id}"))
}

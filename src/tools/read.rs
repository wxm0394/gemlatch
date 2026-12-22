use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use base64::{Engine, engine::general_purpose::STANDARD};
use grep_regex::RegexMatcher;
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use ignore::overrides::OverrideBuilder;
use regex::Regex;
use rmcp::model::ContentBlock;
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use super::args::{
    BatchReadArgs, CodeContextArgs, CodeOutlineArgs, CodeSearchArgs, ReadImageArgs,
    WorkspaceSnapshotArgs,
};
use super::helpers::{clip_chars, poisoned, problem, read_lossy, read_text, walk};
use super::{AgentTools, GitDiffArgs, MAX_FILE_BYTES, TRUNCATED, ToolResult, ToolText};
use crate::guard::truncate_utf8;
use crate::redact::{TextKind, text_kind_for_path};
use crate::sandbox::{ReadablePath, strip_verbatim_prefix};

const DEFAULT_IMAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const CONTEXT_SYMBOL_FILES: usize = 256;
const CONTEXT_MATCH_FILES: usize = 1024;
const CONTEXT_RESULT_LIMIT: usize = 512;
const CONTEXT_SCAN_BYTES: usize = 64 * 1024 * 1024;
const CONTEXT_SOURCE_CACHE_BYTES: usize = 2 * 1024 * 1024;

impl AgentTools {
    pub async fn workspace_snapshot(&self, args: WorkspaceSnapshotArgs) -> String {
        self.bounded_text(
            self.workspace_snapshot_inner(args, &CancellationToken::new())
                .await,
        )
        .text
    }

    pub(super) async fn workspace_snapshot_inner(
        &self,
        args: WorkspaceSnapshotArgs,
        cancel: &CancellationToken,
    ) -> ToolResult<ToolText> {
        let _operation = self.mutation.lock().await;
        let resolved = self.resolve_read_path(args.subpath.as_deref().unwrap_or("."))?;
        let path = resolved.path.as_path();
        let depth = usize::from(args.depth.unwrap_or(3));
        let max_entries = args.max_entries.unwrap_or(500);
        let mut builder = walk(path, &self.sandbox);
        builder.max_depth(Some(depth));
        let mut tree = format!("[WORKSPACE TREE] {}\n", resolved.display_path);
        if let Some(branch) = &self.isolation_branch {
            tree.push_str(&format!("[ISOLATED WORKSPACE] {branch}\n"));
        }
        let mut count = 0;
        let mut folded = false;
        for entry in builder.build() {
            if cancel.is_cancelled() {
                return Err(problem("execution was cancelled"));
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tree.push_str(&format!("[walk warning] {error}\n"));
                    continue;
                }
            };
            if entry.depth() == 0 {
                if path.is_file() {
                    tree.push_str(&format!("{}\n", entry.file_name().to_string_lossy()));
                }
                continue;
            }
            if count >= max_entries || tree.len() >= 19 * 1024 {
                folded = true;
                break;
            }
            let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
            tree.push_str(&format!(
                "{}{}{}{}\n",
                "  ".repeat(entry.depth().saturating_sub(1)),
                entry.file_name().to_string_lossy(),
                if is_dir { "/" } else { "" },
                if is_dir && entry.depth() == depth {
                    " … [depth folded]"
                } else {
                    ""
                },
            ));
            count += 1;
        }
        if depth == 0 && path.is_dir() {
            folded = true;
        }
        if folded {
            tree.push_str("[entries folded; narrow subpath or increase depth/max_entries]\n");
        }
        let (tree, mut hits) = self.redactor.redact_counted(TextKind::Source, &tree);
        let tree = truncate_utf8(&tree, 20 * 1024, "\n[tree folded; narrow subpath]");
        let git_target = if self.sandbox.is_unrestricted() {
            if path.is_dir() {
                path
            } else {
                path.parent().unwrap_or(self.sandbox.root())
            }
        } else {
            self.sandbox.root()
        };
        let mut git = String::new();
        // A workspace can be a subdirectory of a repository. The pathspec
        // below always limits status/diff to this workspace, not its siblings.
        // An extra read-only directory is not the workspace repository, so the
        // workspace's own status/diff is never attached to it.
        if !resolved.in_extra_read_root
            && git_target
                .ancestors()
                .any(|path| path.join(".git").exists())
        {
            for (label, args) in [
                ("git status --short", vec!["status", "--short", "--", "."]),
                ("git diff --stat", vec!["diff", "--stat", "--", "."]),
            ] {
                let args = args.into_iter().map(str::to_owned).collect::<Vec<_>>();
                git.push_str(&format!("\n[{label}]\n"));
                let output = match self.executor.validate_readonly("git_readonly", &args) {
                    Ok(()) => {
                        if git_target == self.sandbox.root() {
                            match self
                                .executor
                                .execute("git_readonly", &args, Some(2000), cancel.clone())
                                .await
                            {
                                Ok(result) if result.passed() => result.output,
                                Ok(result) => format!("[git unavailable] {}", result.render()),
                                Err(error) => format!("[git unavailable] {error}"),
                            }
                        } else {
                            let mut cmd = tokio::process::Command::new("git");
                            cmd.current_dir(crate::sandbox::strip_verbatim_prefix(git_target))
                                .args(&args)
                                .env("GIT_PAGER", "")
                                .env("GIT_TERMINAL_PROMPT", "0")
                                .env("GIT_OPTIONAL_LOCKS", "0");
                            match crate::process::run_with_capture(
                                cmd,
                                2000,
                                4800,
                                crate::process::CaptureMode::Prefix,
                                cancel.clone(),
                            )
                            .await
                            {
                                Ok(r) if r.exit_code == Some(0) && !r.timed_out && !r.cancelled => {
                                    format!("{}{}", r.stdout, r.stderr)
                                }
                                Ok(r) => format!(
                                    "[git unavailable] exit={:?}: {}",
                                    r.exit_code, r.stderr
                                ),
                                Err(error) => format!("[git unavailable] {error}"),
                            }
                        }
                    }
                    Err(error) => format!("[git unavailable] {error}"),
                };
                let (output, count) = self.redactor.redact_counted(TextKind::Output, &output);
                hits += count;
                git.push_str(&truncate_utf8(&output, 4800, "\n[git output truncated]"));
                git.push('\n');
            }
        }
        let summary = self.ledger.lock().map_err(poisoned)?.render_summary();
        let aliases = self.sandbox.read_root_aliases();
        let read_roots_section = if aliases.is_empty() {
            String::new()
        } else {
            format!("\n[EXTRA READ ROOTS (read-only)]\n{}\n", aliases.join("\n"))
        };
        // Explicitly reserve the tail for the ledger, even on a huge tree/diff.
        let preflight = if args.include_preflight.unwrap_or(false) {
            crate::preflight::summarize(
                path,
                !resolved.in_extra_read_root,
                &self.sandbox,
                &self.redactor,
                cancel,
            )
            .await
        } else {
            String::new()
        };
        let body = format!("{preflight}{tree}{git}{read_roots_section}");
        let (body, redacted) = self.redactor.redact_counted(TextKind::Output, &body);
        let (summary, summary_hits) = self.redactor.redact_counted(TextKind::Output, &summary);
        hits += summary_hits;
        let summary = truncate_utf8(
            &summary,
            self.response_bytes.saturating_sub(128),
            "\n[ledger truncated]",
        );
        let body = truncate_utf8(
            &body,
            self.response_bytes.saturating_sub(summary.len() + 1),
            TRUNCATED,
        );
        let text = format!("{body}\n{summary}");
        Ok(ToolText {
            text,
            redacted: redacted + hits,
        })
    }

    pub(super) fn read_image_inner(
        &self,
        args: ReadImageArgs,
        cancel: &CancellationToken,
    ) -> ToolResult<Vec<ContentBlock>> {
        if cancel.is_cancelled() {
            return Err(problem("execution was cancelled"));
        }
        let limit = args.max_bytes.unwrap_or(DEFAULT_IMAGE_BYTES);
        if limit == 0 || limit > MAX_IMAGE_BYTES {
            return Err(problem(format!(
                "max_bytes must be between 1 and {MAX_IMAGE_BYTES} (8 MiB)"
            )));
        }
        let resolved = self.resolve_read_path(&args.path)?;

        let file = File::open(&resolved.path)?;
        if !file.metadata()?.is_file() {
            return Err(problem(format!(
                "not a regular file: {}",
                resolved.display_path
            )));
        }
        let mut bytes = Vec::new();
        file.take((limit as u64) + 1).read_to_end(&mut bytes)?;
        if bytes.len() > limit {
            return Err(problem(format!(
                "image {} exceeds max_bytes limit ({limit} bytes)",
                resolved.display_path
            )));
        }

        let (mime_type, width, height) = parse_image_header(&bytes).map_err(|reason| {
            problem(format!(
                "unsupported or invalid image {}: {reason}",
                resolved.display_path
            ))
        })?;
        let metadata = format!(
            "path: {}\nmime_type: {}\ndimensions: {}x{}\nbytes: {}",
            resolved.display_path,
            mime_type,
            width,
            height,
            bytes.len()
        );
        let mut text_out = self.redactor.redact(TextKind::Source, &metadata);
        if should_run_ocr(args.ocr) {
            match run_local_ocr(&resolved.path, cancel) {
                Ok(ocr_text) => {
                    let redacted_ocr = self.redactor.redact(TextKind::Output, &ocr_text);
                    let trimmed = redacted_ocr.trim();
                    if trimmed.is_empty() {
                        text_out.push_str("\n\n[OCR TEXT]\n(no text detected)");
                    } else {
                        let bounded = truncate_utf8(trimmed, 16 * 1024, "\n[ocr output truncated]");
                        text_out.push_str("\n\n[OCR TEXT]\n");
                        text_out.push_str(&bounded);
                    }
                }
                Err(reason) => {
                    let safe_reason = self.redactor.redact(TextKind::Output, &reason);
                    text_out.push_str("\n\n[OCR UNAVAILABLE] ");
                    text_out.push_str(&safe_reason);
                }
            }
        }
        let b64 = STANDARD.encode(&bytes);
        Ok(vec![
            ContentBlock::text(text_out),
            ContentBlock::image(b64, mime_type),
        ])
    }

    pub fn code_outline(&self, args: CodeOutlineArgs) -> String {
        self.bounded_text(self.code_outline_inner(args, &CancellationToken::new()))
            .text
    }

    fn resolve_walk_entry(&self, path: &Path, output: &mut String) -> Option<ReadablePath> {
        match self.sandbox.resolve_existing_readable(path) {
            Ok(path) => Some(path),
            Err(error) => {
                output.push_str(&format!(
                    "[walk warning] {}: {error}\n",
                    self.relative(path)
                ));
                None
            }
        }
    }

    pub(super) fn code_outline_inner(
        &self,
        args: CodeOutlineArgs,
        cancel: &CancellationToken,
    ) -> ToolResult<ToolText> {
        let resolved = self.resolve_read_path(args.subpath.as_deref().unwrap_or("."))?;
        let path = resolved.path.as_path();
        let fallback = if path.is_file() {
            path.parent().unwrap_or(path)
        } else {
            path
        };
        let owning_root = self.owning_root(&resolved, fallback);
        let max_files = args.max_files.unwrap_or(40);
        let mut output = String::new();
        let mut count = 0;
        let mut redacted = 0usize;
        for entry in walk(path, &self.sandbox).build() {
            if cancel.is_cancelled() {
                return Err(problem("execution was cancelled"));
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    output.push_str(&format!("[walk warning] {error}\n"));
                    continue;
                }
            };
            // `dist` is skipped relative to the root that owns the file, so a
            // read root whose own ancestors contain `dist` is not hidden.
            if !entry.file_type().is_some_and(|kind| kind.is_file())
                || !crate::symbols::supported(entry.path())
                || entry.path().to_string_lossy().ends_with(".d.ts")
                || entry
                    .path()
                    .strip_prefix(owning_root)
                    .unwrap_or(entry.path())
                    .components()
                    .any(|part| {
                        part.as_os_str()
                            .to_string_lossy()
                            .eq_ignore_ascii_case("dist")
                    })
            {
                continue;
            }
            if count >= max_files || output.len() >= self.response_bytes {
                output.push_str("[files folded; narrow subpath or increase max_files]\n");
                break;
            }
            let Some(safe_path) = self.resolve_walk_entry(entry.path(), &mut output) else {
                continue;
            };
            if self.redactor.is_sensitive_file(&safe_path.path) {
                continue;
            }
            let relative = safe_path.display_path.clone();
            let source = match read_text(&safe_path.path) {
                Ok(text) => text,
                Err(error) => {
                    output.push_str(&format!("{relative}: [read warning] {error}\n"));
                    continue;
                }
            };
            let mut signatures = Vec::new();
            if safe_path.path.extension().is_some_and(|ext| ext == "rs") {
                match syn::parse_file(&source) {
                    Ok(ast) => signatures.extend(
                        crate::symbols::rust_symbols(&ast.items)
                            .into_iter()
                            .map(|item| item.outline(true)),
                    ),
                    Err(error) => {
                        signatures.push(format!(
                            "[syntax-fallback] {}",
                            clip_chars(&error.to_string(), 120)
                        ));
                        outline_fallback(&source, &mut signatures);
                    }
                }
            } else {
                signatures = crate::symbols::extract(&safe_path.path, &source)
                    .unwrap_or_default()
                    .into_iter()
                    .map(|item| item.outline(true))
                    .collect();
            }
            let (line, hits) = self.redactor.redact_counted(
                TextKind::Source,
                &format!("{relative}: {}\n", signatures.join(" | ")),
            );
            redacted += hits;
            output.push_str(&line);
            count += 1;
        }
        if count == 0 && output.is_empty() {
            output.push_str("(no supported source files)\n");
        }
        let (text, additional) = self.redactor.redact_counted(TextKind::Source, &output);
        Ok(ToolText {
            text,
            redacted: redacted + additional,
        })
    }

    pub fn code_search(&self, args: CodeSearchArgs) -> String {
        self.bounded_text(self.code_search_inner(args, &CancellationToken::new()))
            .text
    }

    pub(super) fn code_search_inner(
        &self,
        args: CodeSearchArgs,
        cancel: &CancellationToken,
    ) -> ToolResult<ToolText> {
        let resolved = self.resolve_read_path(args.subpath.as_deref().unwrap_or("."))?;
        let path = resolved.path.as_path();
        let matcher = RegexMatcher::new(&args.pattern)?;
        let context = usize::from(args.context.unwrap_or(2));
        let max_hits = args.max_hits.unwrap_or(60);
        let filter = if let Some(glob) = &args.glob {
            if glob.starts_with('!') || glob.is_empty() {
                return Err(problem("glob must be a nonempty positive glob"));
            }
            // Globs are relative to the workspace root, or to the search
            // subpath when it lives outside it (extra read roots, unrestricted).
            let override_root = if path.starts_with(self.sandbox.root()) {
                self.sandbox.root()
            } else if path.is_file() {
                path.parent().unwrap_or(path)
            } else {
                path
            };
            let mut builder = OverrideBuilder::new(override_root);
            builder.add(glob)?;
            Some(builder.build()?)
        } else {
            None
        };
        let mut output = String::new();
        let mut hits = 0;
        let mut redacted = 0usize;
        let mut limited = max_hits == 0;
        let mut searcher = SearcherBuilder::new();
        searcher
            .line_number(true)
            .before_context(context)
            .after_context(context)
            .binary_detection(BinaryDetection::quit(b'\0'))
            .heap_limit(Some(MAX_FILE_BYTES as usize));
        let mut searcher = searcher.build();
        let preview = Regex::new(&args.pattern).ok();
        for entry in walk(path, &self.sandbox).build() {
            if cancel.is_cancelled() {
                return Err(problem("execution was cancelled"));
            }
            if hits >= max_hits || output.len() >= self.response_bytes {
                limited = true;
                break;
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    output.push_str(&format!("[walk warning] {error}\n"));
                    continue;
                }
            };
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            if filter
                .as_ref()
                .is_some_and(|filter| !filter.matched(entry.path(), false).is_whitelist())
            {
                continue;
            }
            let Some(safe_path) = self.resolve_walk_entry(entry.path(), &mut output) else {
                continue;
            };
            if self.redactor.is_sensitive_file(&safe_path.path) {
                continue;
            }
            let relative = safe_path.display_path.clone();
            // The whole file is redacted before matching, so a multi-line
            // secret is hidden even when only one of its lines is a hit.
            let source = match read_lossy(&safe_path.path) {
                Ok(Some(source)) => source,
                Ok(None) => continue,
                Err(error) => {
                    output.push_str(&format!("{relative}: [search warning] {error}\n"));
                    continue;
                }
            };
            let (source, secrets) = self
                .redactor
                .redact_counted(text_kind_for_path(&safe_path.path), &source);
            redacted += secrets;
            let mut sink = SearchSink::new(
                max_hits - hits,
                context,
                self.response_bytes.saturating_sub(output.len()),
                preview.as_ref(),
                relative.len(),
            );
            if let Err(error) =
                searcher.search_reader(&matcher, Cursor::new(source.as_bytes()), &mut sink)
            {
                output.push_str(&format!("{relative}: [search warning] {error}\n"));
                continue;
            }
            if sink.binary {
                continue;
            }
            for (line, text) in sink.rows {
                output.push_str(&format!("{relative}:{line}: {text}\n"));
                if output.len() >= self.response_bytes {
                    limited = true;
                    break;
                }
            }
            hits += sink.hits;
            limited |= sink.limited;
        }
        if limited {
            output.push_str("[hits/output limited; narrow pattern or subpath]\n");
        }
        if hits == 0 && output.is_empty() {
            output.push_str("(no matches)\n");
        }
        let (text, additional) = self.redactor.redact_counted(TextKind::Source, &output);
        Ok(ToolText {
            text,
            redacted: redacted + additional,
        })
    }

    pub fn code_context(&self, args: CodeContextArgs) -> String {
        self.bounded_text(self.code_context_inner(args, &CancellationToken::new()))
            .text
    }

    pub(super) fn code_context_inner(
        &self,
        args: CodeContextArgs,
        cancel: &CancellationToken,
    ) -> ToolResult<ToolText> {
        let CodeContextArgs {
            patterns,
            symbols,
            paths,
            subpath,
            include,
            max_bytes,
            cursor,
        } = args;
        let max_bytes = max_bytes.unwrap_or(24 * 1024);
        if !(512..=self.response_bytes).contains(&max_bytes) {
            return Err(problem(format!(
                "max_bytes must be between 512 and {}",
                self.response_bytes
            )));
        }
        let include =
            include.unwrap_or_else(|| vec!["workspace".into(), "symbols".into(), "matches".into()]);
        if include.iter().any(|part| {
            !matches!(
                part.as_str(),
                "workspace" | "symbols" | "matches" | "fragments"
            )
        }) {
            return Err(problem(
                "include entries must be workspace, symbols, matches, or fragments",
            ));
        }

        let patterns = patterns.unwrap_or_default();
        if patterns.len() > 16 {
            return Err(problem("code_context accepts at most 16 patterns"));
        }
        let mut compiled_patterns = Vec::with_capacity(patterns.len());
        for pattern in &patterns {
            if pattern.is_empty() || pattern.len() > 512 || pattern.chars().any(char::is_control) {
                return Err(problem(
                    "patterns entries must be 1..=512 non-control characters",
                ));
            }
            compiled_patterns.push((
                pattern.clone(),
                Regex::new(pattern).map_err(|error| {
                    problem(format!("invalid code_context pattern '{pattern}': {error}"))
                })?,
            ));
        }

        let symbols = symbols.unwrap_or_default();
        if symbols.len() > 16 {
            return Err(problem("code_context accepts at most 16 symbols"));
        }
        for symbol in &symbols {
            if symbol.is_empty() || symbol.len() > 128 || symbol.chars().any(char::is_control) {
                return Err(problem(
                    "symbols entries must be 1..=128 non-control characters",
                ));
            }
        }

        let subpath = self.resolve_read_path(subpath.as_deref().unwrap_or("."))?;
        let raw_paths = paths.unwrap_or_default();
        if raw_paths.len() > 8 {
            return Err(problem("code_context accepts at most 8 paths"));
        }
        let mut path_anchors = Vec::<ParsedCodeContextAnchor>::new();
        let mut scopes = Vec::<ContextScope>::new();
        for raw in raw_paths {
            if raw.is_empty() || raw.len() > 512 || raw.chars().any(char::is_control) {
                return Err(problem(
                    "paths entries must be 1..=512 non-control characters",
                ));
            }
            let (base, range, symbol) = parse_code_context_anchor(&raw)?;
            let resolved = self.resolve_read_path(&base)?;
            if !resolved.path.starts_with(&subpath.path) {
                return Err(problem(format!(
                    "path anchor '{}' is outside code_context subpath '{}'",
                    resolved.display_path, subpath.display_path
                )));
            }
            if range.is_some() && !resolved.path.is_file() {
                return Err(problem("code_context line ranges must refer to a file"));
            }
            scopes.push(ContextScope {
                root: resolved.path,
                lines: range,
            });
            path_anchors.push((base, range, symbol));
        }
        if include
            .iter()
            .any(|part| matches!(part.as_str(), "symbols" | "matches" | "fragments"))
            && patterns.is_empty()
            && symbols.is_empty()
            && path_anchors.is_empty()
        {
            return Err(problem(
                "code_context requires at least one explicit anchor: patterns, symbols, or paths",
            ));
        }

        if scopes.is_empty() {
            scopes.push(ContextScope {
                root: subpath.path.clone(),
                lines: None,
            });
        }
        let roots = scopes
            .iter()
            .map(|scope| &scope.root)
            .collect::<BTreeSet<_>>();

        let request_fingerprint = crate::read_output::sha256_hex(
            serde_json::to_string(&serde_json::json!({
                "patterns": &patterns,
                "symbols": &symbols,
                "subpath": &subpath.path,
                "include": &include,
                "paths": path_anchors.iter().map(|(path, range, symbol)| {
                    serde_json::json!({"path": path, "range": range, "symbol": symbol})
                }).collect::<Vec<_>>(),
                "max_bytes": max_bytes,
            }))
            .expect("serializable context request")
            .as_bytes(),
        );
        let (offset, expected_version) = match cursor.as_deref() {
            None => (0, None),
            Some(cursor) => {
                let mut parts = cursor.split(':');
                if parts.next() != Some("v2") || parts.next() != Some(&request_fingerprint[..16]) {
                    return Err(problem(
                        "code_context cursor does not match this request; restart without a cursor",
                    ));
                }
                let version = parts.next().filter(|version| version.len() == 16);
                let offset = parts.next().and_then(|offset| offset.parse::<usize>().ok());
                let (Some(version), Some(offset), None) = (version, offset, parts.next()) else {
                    return Err(problem("invalid code_context cursor"));
                };
                (offset, Some(version))
            }
        };

        let workspace = code_context_workspace_identity(&subpath.path);
        let mut sections = Vec::<serde_json::Value>::new();
        let mut symbol_fragment_candidates = Vec::<(String, usize, usize)>::new();
        let mut match_fragment_candidates = Vec::<(String, usize)>::new();
        let mut coverage = BTreeSet::new();
        let mut snapshot = Sha256::new();
        // Within this request, share a bounded set of exact UTF-8 sources
        // between symbol, match and fragment evidence. Each caller still
        // resolves paths and applies its normal redaction rules independently.
        let mut source_cache = BTreeMap::<PathBuf, String>::new();
        let mut source_cache_bytes = 0usize;
        let mut redacted = 0usize;
        if include.iter().any(|part| part == "workspace") {
            let (path, hits) = self
                .redactor
                .redact_counted(TextKind::Source, &subpath.display_path);
            redacted += hits;
            sections.push(serde_json::json!({
                "kind": "workspace",
                "path": path,
                "base_head": workspace["base_head"],
                "dirty": workspace["dirty"],
                "git_available": workspace["git_available"],
                "reason": workspace["reason"],
            }));
        }

        if include.iter().any(|part| part == "symbols") {
            let mut seen_paths = BTreeSet::new();
            let mut scanned = 0usize;
            let mut scanned_bytes = 0usize;
            let mut symbol_count = 0usize;
            'symbol_scan: for root in &roots {
                for entry in walk(root, &self.sandbox).build() {
                    if cancel.is_cancelled() {
                        return Err(problem("execution was cancelled"));
                    }
                    let Ok(entry) = entry else {
                        coverage.insert("read_error");
                        continue;
                    };
                    if !entry.file_type().is_some_and(|kind| kind.is_file())
                        || !crate::symbols::supported(entry.path())
                        || entry.path().to_string_lossy().ends_with(".d.ts")
                    {
                        continue;
                    }
                    let Ok(resolved) = self.sandbox.resolve_existing_readable(entry.path()) else {
                        coverage.insert("read_error");
                        continue;
                    };
                    if self.redactor.is_sensitive_file(&resolved.path)
                        || !seen_paths.insert(resolved.path.clone())
                    {
                        continue;
                    }
                    if scanned == CONTEXT_SYMBOL_FILES || scanned_bytes >= CONTEXT_SCAN_BYTES {
                        coverage.insert("scan_limit");
                        break 'symbol_scan;
                    }
                    scanned += 1;
                    let Ok(raw) = read_text(&resolved.path) else {
                        coverage.insert("read_error");
                        continue;
                    };
                    scanned_bytes += raw.len();
                    snapshot_context_file(&mut snapshot, "symbol", &resolved.display_path, &raw);
                    let Some(extracted) = crate::symbols::extract(&resolved.path, &raw) else {
                        continue;
                    };
                    let (safe_path, path_hits) = self
                        .redactor
                        .redact_counted(TextKind::Source, &resolved.display_path);
                    redacted += path_hits;
                    for symbol in extracted {
                        let (start_line, end_line) = symbol.lines;
                        let mut path_only = false;
                        let mut symbol_match = false;
                        let mut in_scope = false;
                        for (i, scope) in scopes.iter().enumerate() {
                            if !scope.contains(&resolved.path, start_line, end_line) {
                                continue;
                            }
                            in_scope = true;
                            if let Some((_, _, anchor)) = path_anchors.get(i) {
                                if let Some(name) = anchor {
                                    symbol_match |= crate::context_files::simple_symbol_matches(
                                        &symbol.name,
                                        name,
                                    );
                                } else if symbols.is_empty() && compiled_patterns.is_empty() {
                                    path_only = true;
                                }
                            }
                        }
                        if !in_scope {
                            continue;
                        }
                        symbol_match |= symbols.iter().any(|name| {
                            crate::context_files::simple_symbol_matches(&symbol.name, name)
                        });
                        let pattern_match = compiled_patterns
                            .iter()
                            .find(|(_, regex)| regex.is_match(&symbol.display));
                        if !symbol_match && pattern_match.is_none() && !path_only {
                            continue;
                        }
                        if symbol_count == CONTEXT_RESULT_LIMIT {
                            coverage.insert("symbol_limit");
                            break 'symbol_scan;
                        }
                        symbol_count += 1;
                        let reason = if symbol_match {
                            "symbol_match".to_owned()
                        } else if let Some((pattern, _)) = pattern_match {
                            format!("pattern:{pattern}")
                        } else {
                            "path_anchor".to_owned()
                        };
                        let (text, text_hits) = self
                            .redactor
                            .redact_counted(TextKind::Source, &symbol.display);
                        redacted += text_hits;
                        let digest = crate::read_output::sha256_hex(
                            format!("{start_line}:{end_line}:{}", symbol.display).as_bytes(),
                        );
                        sections.push(serde_json::json!({
                            "kind": "symbol",
                            "path": safe_path,
                            "start_line": start_line,
                            "end_line": end_line,
                            "name": symbol.name,
                            "text": text,
                            "sha256_prefix": &digest[..16],
                            "reason": reason,
                        }));
                        symbol_fragment_candidates.push((
                            resolved.display_path.clone(),
                            start_line,
                            end_line,
                        ));
                    }
                    if source_cache_bytes + raw.len() <= CONTEXT_SOURCE_CACHE_BYTES {
                        source_cache_bytes += raw.len();
                        source_cache.insert(resolved.path, raw);
                    }
                }
            }
        }

        if include.iter().any(|part| part == "matches") && !compiled_patterns.is_empty() {
            let mut seen_paths = BTreeSet::new();
            let mut scanned = 0usize;
            let mut scanned_bytes = 0usize;
            let mut matched = 0usize;
            'match_scan: for root in &roots {
                for entry in walk(root, &self.sandbox).build() {
                    if cancel.is_cancelled() {
                        return Err(problem("execution was cancelled"));
                    }
                    let Ok(entry) = entry else {
                        coverage.insert("read_error");
                        continue;
                    };
                    if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                        continue;
                    }
                    let Ok(resolved) = self.sandbox.resolve_existing_readable(entry.path()) else {
                        coverage.insert("read_error");
                        continue;
                    };
                    if self.redactor.is_sensitive_file(&resolved.path)
                        || !seen_paths.insert(resolved.path.clone())
                    {
                        continue;
                    }
                    if scanned == CONTEXT_MATCH_FILES || scanned_bytes >= CONTEXT_SCAN_BYTES {
                        coverage.insert("scan_limit");
                        break 'match_scan;
                    }
                    scanned += 1;
                    let uncached;
                    let raw = if let Some(raw) = source_cache.get(&resolved.path) {
                        raw.as_str()
                    } else {
                        uncached = match read_lossy(&resolved.path) {
                            Ok(Some(raw)) => raw,
                            Ok(None) => continue,
                            Err(_) => {
                                coverage.insert("read_error");
                                continue;
                            }
                        };
                        &uncached
                    };
                    scanned_bytes += raw.len();
                    snapshot_context_file(&mut snapshot, "match", &resolved.display_path, raw);
                    // Redact the whole file before searching so a single matched
                    // line cannot expose part of a multiline secret.
                    let (safe, hits) = self
                        .redactor
                        .redact_counted(text_kind_for_path(&resolved.path), raw);
                    redacted += hits;
                    let (path, path_hits) = self
                        .redactor
                        .redact_counted(TextKind::Source, &resolved.display_path);
                    redacted += path_hits;
                    for (index, line) in safe.lines().enumerate() {
                        if cancel.is_cancelled() {
                            return Err(problem("execution was cancelled"));
                        }
                        let line_number = index + 1;
                        if !scopes
                            .iter()
                            .any(|scope| scope.contains(&resolved.path, line_number, line_number))
                        {
                            continue;
                        }
                        let Some((pattern, found)) =
                            compiled_patterns.iter().find_map(|(pattern, regex)| {
                                regex.find(line).map(|found| (pattern, found))
                            })
                        else {
                            continue;
                        };
                        if matched == CONTEXT_RESULT_LIMIT {
                            coverage.insert("match_limit");
                            break 'match_scan;
                        }
                        matched += 1;
                        let text = search_line_preview(line, Some(found));
                        let digest = crate::read_output::sha256_hex(
                            format!("{path}:{line_number}: {text}").as_bytes(),
                        );
                        sections.push(serde_json::json!({
                            "kind": "match",
                            "path": path,
                            "line": line_number,
                            "text": text,
                            "sha256_prefix": &digest[..16],
                            "reason": format!("pattern:{pattern}"),
                        }));
                        match_fragment_candidates
                            .push((resolved.display_path.clone(), line_number));
                    }
                }
            }
        }

        let explicit_fragments = include.iter().any(|part| part == "fragments");
        let symbol_evidence = sections
            .iter()
            .filter(|section| section["kind"] == "symbol")
            .count();
        let match_evidence = sections
            .iter()
            .filter(|section| section["kind"] == "match")
            .count();
        let evidence_count = symbol_evidence.saturating_add(match_evidence);
        let converged_fragments = !explicit_fragments
            && coverage.is_empty()
            && path_anchors.iter().all(|(_, range, _)| range.is_none())
            && evidence_count > 0
            && evidence_count <= 3;
        if explicit_fragments || converged_fragments {
            let mut requests = Vec::<(String, Option<(usize, usize)>, Option<String>, &str)>::new();
            if explicit_fragments {
                for (path, range, symbol) in &path_anchors {
                    if range.is_some() || symbol.is_some() {
                        requests.push((path.clone(), *range, symbol.clone(), "explicit_anchor"));
                    } else {
                        requests.push((path.clone(), None, None, "explicit_path"));
                    }
                }
            }
            if requests.is_empty() && symbol_fragment_candidates.len() == 1 {
                for (path, start, end) in symbol_fragment_candidates.iter().take(1) {
                    requests.push((
                        path.clone(),
                        Some((*start, *end)),
                        None,
                        "converged_symbol_hit",
                    ));
                }
            }
            if requests.is_empty() {
                for (path, line) in match_fragment_candidates.iter().take(3) {
                    requests.push((
                        path.clone(),
                        Some((line.saturating_sub(2).max(1), line.saturating_add(4))),
                        None,
                        "converged_match",
                    ));
                }
            }
            let mut seen_fragments = std::collections::BTreeSet::new();
            for (path, range, symbol, reason) in requests {
                if cancel.is_cancelled() {
                    return Err(problem("execution was cancelled"));
                }
                let resolved = self.resolve_read_path(&path)?;
                if !resolved.path.is_file() {
                    continue;
                }
                let uncached;
                let raw = if let Some(raw) = source_cache.get(&resolved.path) {
                    raw.as_str()
                } else {
                    uncached = read_text(&resolved.path)?;
                    &uncached
                };
                snapshot_context_file(&mut snapshot, "fragment", &resolved.display_path, raw);
                let digest = crate::read_output::sha256_hex(raw.as_bytes());
                let (safe, hits) = self
                    .redactor
                    .redact_counted(text_kind_for_path(&resolved.path), raw);
                redacted += hits;
                let lines = safe.lines().collect::<Vec<_>>();
                let total = lines.len();
                let (start, end) = if let Some((start, end)) = range {
                    if start == 0 || end < start {
                        return Err(problem("fragment ranges must be 1-based with end >= start"));
                    }
                    if start > total {
                        continue;
                    }
                    (start, end.min(total))
                } else if let Some(symbol) = symbol {
                    let Some(extracted) = crate::symbols::extract(&resolved.path, raw) else {
                        coverage.insert("symbols_unsupported");
                        continue;
                    };
                    let found = match crate::context_files::unique_symbol(&extracted, &symbol) {
                        Ok(found) => found,
                        Err(reason) => {
                            coverage.insert(reason);
                            continue;
                        }
                    };
                    (found.lines.0, found.lines.1.min(total))
                } else {
                    if total > 200 {
                        coverage.insert("fragment_limit");
                    }
                    (1, total.min(200))
                };
                if start == 0 || end < start || end > total {
                    continue;
                }
                if !seen_fragments.insert((resolved.path.clone(), start, end)) {
                    continue;
                }
                let text = lines[start - 1..end].join("\n");
                let (safe_path, path_hits) = self
                    .redactor
                    .redact_counted(TextKind::Source, &resolved.display_path);
                redacted += path_hits;
                sections.push(serde_json::json!({
                    "kind": "fragment",
                    "path": safe_path,
                    "start_line": start,
                    "end_line": end,
                    "sha256_prefix": &digest[..16],
                    "text": text,
                    "reason": reason,
                }));
            }
        }

        // Bind the cursor to this result set and the actual bytes read,
        // not just HEAD or a dirty flag that stays true across edits.
        snapshot.update(serde_json::to_vec(&(&workspace, &sections, &coverage))?);
        let version = snapshot
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        if expected_version.is_some_and(|expected| expected != &version[..16]) {
            return Err(problem(
                "code_context evidence changed; restart without a cursor",
            ));
        }
        if offset > sections.len() {
            return Err(problem(
                "code_context cursor is beyond the available results",
            ));
        }
        let fingerprint = format!("{}:{}", &request_fingerprint[..16], &version[..16]);
        let mut next = offset;
        let mut section_bytes = 0usize;
        while next < sections.len() {
            if cancel.is_cancelled() {
                return Err(problem("execution was cancelled"));
            }
            let candidate_bytes = section_bytes
                + serde_json::to_vec(&sections[next])?.len()
                + usize::from(next > offset);
            // An empty array is included in the envelope size; add only its
            // elements and separating commas.
            let envelope = code_context_response(
                &workspace,
                &[],
                &coverage,
                next + 1,
                sections.len(),
                &fingerprint,
            );
            if serde_json::to_vec(&envelope)?.len() + candidate_bytes > max_bytes {
                break;
            }
            section_bytes = candidate_bytes;
            next += 1;
        }
        if next == offset && next < sections.len() {
            return Err(problem(
                "max_bytes is too small for the next complete evidence section",
            ));
        }
        let response = code_context_response(
            &workspace,
            &sections[offset..next],
            &coverage,
            next,
            sections.len(),
            &fingerprint,
        );
        let serialized = serde_json::to_string(&response)?;
        let (text, output_hits) = self.redactor.redact_counted(TextKind::Output, &serialized);
        redacted += output_hits;
        if text.len() > max_bytes {
            return Err(problem(
                "max_bytes is too small for response metadata; reduce requested paths or increase max_bytes",
            ));
        }
        Ok(ToolText { text, redacted })
    }

    pub fn batch_read(&self, args: BatchReadArgs) -> String {
        self.bounded_text(self.batch_read_inner(args, &CancellationToken::new()))
            .text
    }

    pub(super) fn batch_read_inner(
        &self,
        args: BatchReadArgs,
        cancel: &CancellationToken,
    ) -> ToolResult<ToolText> {
        if args.items.len() > 8 {
            return Err(problem("batch_read accepts at most 8 fragments"));
        }
        let mut fragments = Vec::new();
        let mut cache = std::collections::HashMap::new();
        let mut redacted = 0usize;
        for item in args.items {
            if cancel.is_cancelled() {
                return Err(problem("execution was cancelled"));
            }
            let resolved = self.resolve_read_path(&item.path)?;
            let (path, path_hits) = self
                .redactor
                .redact_counted(TextKind::Source, &resolved.display_path);
            redacted += path_hits;
            let (text, sha256, total) = match cache.entry(resolved.path.clone()) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let raw = read_text(&resolved.path)?;
                    let sha256 = crate::read_output::sha256_hex(raw.as_bytes());
                    let total = raw.lines().count();
                    let (safe, secrets) = self
                        .redactor
                        .redact_counted(text_kind_for_path(&resolved.path), &raw);
                    redacted += secrets;
                    entry.insert((
                        Arc::new(crate::read_output::IndexedText::from(safe)),
                        sha256[..16].to_owned(),
                        total,
                    ))
                }
            };
            let total = *total;
            let start = item.start_line.unwrap_or(1);
            if start == 0 || item.end_line.is_some_and(|end| end < start) {
                return Err(problem(
                    "line ranges must be 1-based with end_line >= start_line",
                ));
            }
            let end = item.end_line.unwrap_or(total).min(total);
            fragments.push(crate::read_output::Fragment {
                path,
                text: text.clone(),
                start,
                end,
                sha256: sha256.clone(),
                total,
            });
        }
        Ok(ToolText {
            text: crate::read_output::render(&fragments, self.response_bytes, cancel)?,
            redacted,
        })
    }

    pub async fn git_diff(&self, args: GitDiffArgs, cancel: CancellationToken) -> String {
        // git_diff applies its own per-call limit and structured footer; it is
        // never re-truncated through the generic read-only output wrapper.
        self.git_diff_inner(args, cancel).await.text
    }

    pub(super) async fn git_diff_inner(
        &self,
        args: GitDiffArgs,
        cancel: CancellationToken,
    ) -> ToolText {
        let _operation = self.mutation.lock().await;
        let max_bytes = args.max_bytes.unwrap_or(self.response_bytes);
        match crate::git_diff::diff(
            &self.sandbox,
            args,
            self.response_bytes,
            &self.redactor,
            cancel,
        )
        .await
        {
            Ok((text, redacted)) => ToolText { text, redacted },
            Err(error) => {
                let (text, redacted) = self
                    .redactor
                    .redact_counted(TextKind::Source, &format!("[ERROR] {error}"));
                ToolText {
                    text: truncate_utf8(&text, max_bytes.max(256), TRUNCATED),
                    redacted,
                }
            }
        }
    }
}

type ParsedCodeContextAnchor = (String, Option<(usize, usize)>, Option<String>);

struct ContextScope {
    root: PathBuf,
    lines: Option<(usize, usize)>,
}

impl ContextScope {
    fn contains(&self, path: &Path, start: usize, end: usize) -> bool {
        path.starts_with(&self.root)
            && self
                .lines
                .is_none_or(|(lower, upper)| start >= lower && end <= upper)
    }
}

fn snapshot_context_file(snapshot: &mut Sha256, kind: &str, path: &str, source: &str) {
    for part in [kind, path, source] {
        snapshot.update(part.len().to_le_bytes());
        snapshot.update(part.as_bytes());
    }
}

fn parse_code_context_anchor(raw: &str) -> ToolResult<ParsedCodeContextAnchor> {
    let (path, range) = if let Some((candidate, range)) = raw.rsplit_once(':')
        && range.contains('-')
        && range
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'-')
    {
        let Some((start, end)) = range.split_once('-') else {
            return Err(problem("invalid code_context line range"));
        };
        let start = start
            .parse::<usize>()
            .map_err(|_| problem("invalid code_context line range start"))?;
        let end = end
            .parse::<usize>()
            .map_err(|_| problem("invalid code_context line range end"))?;
        if start == 0 || end < start {
            return Err(problem(
                "code_context line ranges must be 1-based with end >= start",
            ));
        }
        (candidate, Some((start, end)))
    } else {
        (raw, None)
    };
    let (path, symbol) = if let Some((path, symbol)) = path.rsplit_once('#') {
        if symbol.is_empty() || symbol.len() > 128 || symbol.chars().any(char::is_control) {
            return Err(problem(
                "code_context symbol anchors must be 1..=128 non-control characters",
            ));
        }
        (path, Some(symbol.to_owned()))
    } else {
        (path, None)
    };
    if path.is_empty() {
        return Err(problem(
            "code_context path anchors require a non-empty path",
        ));
    }
    Ok((path.to_owned(), range, symbol))
}

fn code_context_workspace_identity(path: &Path) -> serde_json::Value {
    fn clean_command(cwd: &Path) -> std::process::Command {
        let mut command = crate::process::background_git();
        command
            .current_dir(cwd)
            .args(["--no-pager", "-c", "core.quotePath=false"])
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0");
        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_EXTERNAL_DIFF",
            "GIT_CONFIG_COUNT",
            "GIT_CONFIG_PARAMETERS",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_NAMESPACE",
        ] {
            command.env_remove(name);
        }
        command
    }

    let cwd = if path.is_dir() {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    // Porcelain v2 supplies both HEAD and the changed records regardless
    // of the starting subdirectory; obtain them together in one Git process.
    let status = clean_command(cwd)
        .args([
            "status",
            "--porcelain=v2",
            "--branch",
            "--untracked-files=normal",
            "-z",
        ])
        .output();
    let Ok(status) = status else {
        return serde_json::json!({
            "base_head": null,
            "dirty": null,
            "git_available": false,
            "reason": "git executable unavailable",
        });
    };
    if !status.status.success() {
        let inside = clean_command(cwd)
            .args(["rev-parse", "--is-inside-work-tree"])
            .output()
            .is_ok_and(|output| output.status.success() && output.stdout.starts_with(b"true"));
        return serde_json::json!({
            "base_head": null,
            "dirty": null,
            "git_available": inside,
            "reason": if inside { "clean_or_status_unavailable" } else { "path is not inside a Git worktree" },
        });
    }
    let mut base_head = None;
    let mut dirty = false;
    for record in status
        .stdout
        .split(|byte| *byte == 0)
        .filter(|record| !record.is_empty())
    {
        if let Some(oid) = record.strip_prefix(b"# branch.oid ")
            && matches!(oid.len(), 40 | 64)
            && oid.iter().all(u8::is_ascii_hexdigit)
        {
            base_head = std::str::from_utf8(oid).ok();
        }
        if !record.starts_with(b"# ") {
            dirty = true;
            // Porcelain advertises all headers before the first file record;
            // do not interpret a rename's subsequent old filename as a header.
            break;
        }
    }
    serde_json::json!({
        "base_head": base_head,
        "dirty": dirty,
        "git_available": true,
        "reason": if dirty { "working_tree_dirty" } else { "clean_or_status_unavailable" },
    })
}

fn code_context_response(
    workspace: &serde_json::Value,
    page: &[serde_json::Value],
    coverage: &BTreeSet<&str>,
    next: usize,
    total: usize,
    fingerprint: &str,
) -> serde_json::Value {
    let has_more = next < total;
    let mut omitted = coverage
        .iter()
        .map(|reason| serde_json::json!({"path": ".", "reason": reason}))
        .collect::<Vec<_>>();
    if has_more {
        omitted.push(serde_json::json!({"path": ".", "reason": "budget"}));
    }
    serde_json::json!({
        "schema_version": 1,
        "workspace": workspace,
        "sections": page,
        "omitted": omitted,
        "truncated": has_more || !coverage.is_empty(),
        "next_cursor": has_more.then(|| format!("v2:{fingerprint}:{next}")),
    })
}

fn search_line_preview(raw: &str, found: Option<regex::Match<'_>>) -> String {
    if raw.len() > 200
        && let Some(found) = found
        && raw[..found.end()].chars().take(200).count() >= 200
    {
        let start = raw[..found.start()]
            .char_indices()
            .rev()
            .nth(39)
            .map_or(0, |(index, _)| index);
        let column = raw[..found.start()].chars().count() + 1;
        format!("... [col {column}] {}", clip_chars(&raw[start..], 200))
    } else {
        clip_chars(raw, 200)
    }
}

fn outline_fallback(source: &str, output: &mut Vec<String>) {
    static DECLARATION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
        r#"^\s*(?:pub(?:\([^)]*\))?\s+)?(?:(?:async|unsafe|safe|const|default|auto)\s+|extern(?:\s+\"[^\"]*\")?\s+)*(?:mod|struct|enum|trait|impl|fn)\b"#
    ).expect("static outline expression")
    });
    for (index, line) in source.lines().enumerate() {
        if DECLARATION.is_match(line) {
            let header = line.split(['{', ';']).next().unwrap_or(line).trim();
            output.push(format!("L{} {}", index + 1, clip_chars(header, 500)));
        }
    }
}

struct SearchSink<'a> {
    preview: Option<&'a Regex>,
    path_len: usize,
    rows: Vec<(u64, String)>,
    hits: usize,
    max_hits: usize,
    context: usize,
    last_hit: u64,
    binary: bool,
    limited: bool,
    bytes: usize,
    max_bytes: usize,
}

impl<'a> SearchSink<'a> {
    fn new(
        max_hits: usize,
        context: usize,
        max_bytes: usize,
        preview: Option<&'a Regex>,
        path_len: usize,
    ) -> Self {
        Self {
            preview,
            path_len,
            rows: Vec::new(),
            hits: 0,
            max_hits,
            context,
            last_hit: 0,
            binary: false,
            limited: false,
            bytes: 0,
            max_bytes,
        }
    }

    fn push(&mut self, line: u64, bytes: &[u8], matched: bool) -> bool {
        if self.rows.last().is_some_and(|(last, _)| *last == line) {
            return true;
        }
        if self.bytes >= self.max_bytes {
            self.limited = true;
            return false;
        }
        let raw = String::from_utf8_lossy(bytes);
        let raw = raw.trim_end_matches(['\n', '\r']);
        let found = if matched && raw.len() > 200 {
            self.preview.and_then(|regex| regex.find(raw))
        } else {
            None
        };
        let text = search_line_preview(raw, found);
        self.bytes += text.len() + self.path_len + 8;
        self.rows.push((line, text));
        true
    }
}

impl Sink for SearchSink<'_> {
    type Error = io::Error;

    fn matched(&mut self, _: &Searcher, found: &SinkMatch<'_>) -> io::Result<bool> {
        let line = found.line_number().unwrap_or(1);
        if self.hits >= self.max_hits {
            self.limited = true;
            if line > self.last_hit.saturating_add(self.context as u64) {
                return Ok(false);
            }
        } else {
            self.hits += 1;
            self.last_hit = line;
        }
        Ok(self.push(line, found.bytes(), true))
    }

    fn context(&mut self, _: &Searcher, context: &SinkContext<'_>) -> io::Result<bool> {
        let line = context.line_number().unwrap_or(1);
        if self.hits >= self.max_hits && line > self.last_hit.saturating_add(self.context as u64) {
            self.limited = true;
            return Ok(false);
        }
        Ok(self.push(line, context.bytes(), false))
    }

    fn binary_data(&mut self, _: &Searcher, _: u64) -> io::Result<bool> {
        self.binary = true;
        Ok(false)
    }
}

fn parse_image_header(bytes: &[u8]) -> Result<(&'static str, u32, u32), &'static str> {
    if bytes.is_empty() {
        return Err("empty file");
    }

    // PNG: 8-byte signature + IHDR chunk (width, height as BE u32)
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        if bytes.len() < 24 || &bytes[12..16] != b"IHDR" {
            return Err("truncated or invalid PNG IHDR header");
        }
        let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if width == 0 || height == 0 {
            return Err("PNG has zero dimensions");
        }
        return Ok(("image/png", width, height));
    }

    // JPEG: SOI (FF D8 FF) + segment walk to SOF (0xC0..=0xCF excluding C4/C8/CC)
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        let mut pos = 2usize;
        while pos < bytes.len() {
            if bytes[pos] != 0xFF {
                return Err("corrupt JPEG marker stream");
            }
            while pos < bytes.len() && bytes[pos] == 0xFF {
                pos += 1;
            }
            if pos >= bytes.len() {
                break;
            }
            let marker = bytes[pos];
            pos += 1;
            if marker == 0xD9 || marker == 0xDA {
                break;
            }
            if marker == 0x01 || (0xD0..=0xD8).contains(&marker) {
                continue;
            }
            if pos + 2 > bytes.len() {
                return Err("truncated JPEG segment length");
            }
            let seg_len = usize::from(u16::from_be_bytes([bytes[pos], bytes[pos + 1]]));
            if seg_len < 2 || pos + seg_len > bytes.len() {
                return Err("truncated JPEG segment");
            }
            if (0xC0..=0xCF).contains(&marker) && !matches!(marker, 0xC4 | 0xC8 | 0xCC) {
                if seg_len < 7 {
                    return Err("truncated JPEG SOF segment");
                }
                let height = u32::from(u16::from_be_bytes([bytes[pos + 3], bytes[pos + 4]]));
                let width = u32::from(u16::from_be_bytes([bytes[pos + 5], bytes[pos + 6]]));
                if width == 0 || height == 0 {
                    return Err("JPEG has zero dimensions");
                }
                return Ok(("image/jpeg", width, height));
            }
            pos += seg_len;
        }
        return Err("missing JPEG SOF frame header");
    }

    // WebP: RIFF....WEBP + VP8 / VP8L / VP8X
    if bytes.len() >= 16 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        match &bytes[12..16] {
            b"VP8 " => {
                if bytes.len() < 30 || bytes[23..26] != [0x9D, 0x01, 0x2A] {
                    return Err("truncated or invalid WebP VP8 header");
                }
                let width = u32::from(u16::from_le_bytes([bytes[26], bytes[27]]) & 0x3FFF);
                let height = u32::from(u16::from_le_bytes([bytes[28], bytes[29]]) & 0x3FFF);
                if width == 0 || height == 0 {
                    return Err("WebP VP8 has zero dimensions");
                }
                return Ok(("image/webp", width, height));
            }
            b"VP8L" => {
                if bytes.len() < 25 || bytes[20] != 0x2F {
                    return Err("truncated or invalid WebP VP8L header");
                }
                let bits = u32::from_le_bytes([bytes[21], bytes[22], bytes[23], bytes[24]]);
                let width = (bits & 0x3FFF) + 1;
                let height = ((bits >> 14) & 0x3FFF) + 1;
                return Ok(("image/webp", width, height));
            }
            b"VP8X" => {
                if bytes.len() < 30 {
                    return Err("truncated WebP VP8X header");
                }
                let width = 1
                    + (u32::from(bytes[24])
                        | (u32::from(bytes[25]) << 8)
                        | (u32::from(bytes[26]) << 16));
                let height = 1
                    + (u32::from(bytes[27])
                        | (u32::from(bytes[28]) << 8)
                        | (u32::from(bytes[29]) << 16));
                return Ok(("image/webp", width, height));
            }
            _ => return Err("unsupported WebP chunk"),
        }
    }

    // GIF: GIF87a / GIF89a + Logical Screen Descriptor (LE u16)
    if bytes.len() >= 10 && (&bytes[0..6] == b"GIF87a" || &bytes[0..6] == b"GIF89a") {
        let width = u32::from(u16::from_le_bytes([bytes[6], bytes[7]]));
        let height = u32::from(u16::from_le_bytes([bytes[8], bytes[9]]));
        if width == 0 || height == 0 {
            return Err("GIF has zero dimensions");
        }
        return Ok(("image/gif", width, height));
    }

    Err(
        "only PNG, JPEG, WebP, and GIF images are supported (SVG/HTML/HEIC/BMP/text/unknown binaries are rejected)",
    )
}

fn should_run_ocr(requested: Option<bool>) -> bool {
    if let Some(flag) = requested {
        return flag;
    }
    std::env::var("GEMLATCH_AUTO_OCR").is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

fn run_local_ocr(path: &Path, cancel: &CancellationToken) -> Result<String, String> {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let mut cmd = Command::new("tesseract");
    cmd.arg(strip_verbatim_prefix(path))
        .arg("stdout")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Ok(lang) = std::env::var("GEMLATCH_OCR_LANG") {
        let trimmed = lang.trim();
        if !trimmed.is_empty()
            && trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '+' | '-'))
        {
            cmd.arg("-l").arg(trimmed);
        }
    }

    let mut child = cmd.spawn().map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            "tesseract binary not found on PATH; install tesseract-ocr to enable offline OCR"
                .to_owned()
        } else {
            format!("failed to start tesseract: {err}")
        }
    })?;

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if cancel.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return Err("OCR cancelled".to_owned());
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stdout_buf = Vec::new();
                if let Some(stdout) = child.stdout.take() {
                    let _ = stdout.take(32 * 1024).read_to_end(&mut stdout_buf);
                }
                if !status.success() {
                    let mut stderr_buf = Vec::new();
                    if let Some(stderr) = child.stderr.take() {
                        let _ = stderr.take(4096).read_to_end(&mut stderr_buf);
                    }
                    let msg = String::from_utf8_lossy(&stderr_buf).trim().to_owned();
                    return Err(if msg.is_empty() {
                        format!("tesseract exited with status {status}")
                    } else {
                        format!("tesseract failed: {msg}")
                    });
                }
                return Ok(String::from_utf8_lossy(&stdout_buf).into_owned());
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("tesseract timed out after 15s".to_owned());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("failed waiting for tesseract: {err}"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn walk_entry_removed_after_listing_warns_and_leaves_other_entries_readable() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        let allowlist = temp.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
        let tools = AgentTools::new(&root, &allowlist).unwrap();
        let removed = root.join("a_removed.rs");
        fs::write(&removed, "fn removed() {}\n").unwrap();
        fs::write(root.join("z_valid.rs"), "fn valid() {}\n").unwrap();
        let entries = walk(tools.root(), tools.sandbox())
            .build()
            .skip(1)
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        assert_eq!(entries.len(), 2);
        fs::remove_file(&removed).unwrap();

        let mut output = String::new();
        let readable = entries
            .iter()
            .filter_map(|entry| tools.resolve_walk_entry(entry.path(), &mut output))
            .collect::<Vec<_>>();
        assert_eq!(readable.len(), 1);
        assert_eq!(readable[0].display_path, "z_valid.rs");
        assert!(
            output.starts_with("[walk warning] a_removed.rs: "),
            "{output}"
        );
    }

    #[test]
    fn code_context_returns_structured_evidence_and_request_bound_cursor() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir(&root).unwrap();
        for index in 0..4 {
            fs::write(
                root.join(format!("file{index}.txt")),
                format!("evidence {index}\n"),
            )
            .unwrap();
        }
        let allowlist = temp.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
        let tools = AgentTools::new(&root, &allowlist).unwrap();
        let args = CodeContextArgs {
            patterns: None,
            symbols: None,
            subpath: None,
            include: Some(vec!["fragments".into()]),
            paths: Some((0..4).map(|index| format!("file{index}.txt")).collect()),
            max_bytes: Some(600),
            cursor: None,
        };
        let first: serde_json::Value = serde_json::from_str(
            &tools
                .code_context_inner(args, &CancellationToken::new())
                .unwrap()
                .text,
        )
        .unwrap();
        assert_eq!(first["schema_version"], 1);
        assert_eq!(first["sections"][0]["kind"], "fragment");
        assert_eq!(first["truncated"], true);
        let cursor = first["next_cursor"].as_str().unwrap().to_owned();
        let next_args = CodeContextArgs {
            patterns: None,
            symbols: None,
            subpath: None,
            include: Some(vec!["fragments".into()]),
            paths: Some((0..4).map(|index| format!("file{index}.txt")).collect()),
            max_bytes: Some(600),
            cursor: Some(cursor),
        };
        let next: serde_json::Value = serde_json::from_str(
            &tools
                .code_context_inner(next_args, &CancellationToken::new())
                .unwrap()
                .text,
        )
        .unwrap();
        assert_ne!(first["sections"][0]["path"], next["sections"][0]["path"]);
        assert!(
            tools
                .code_context_inner(
                    CodeContextArgs {
                        patterns: Some(vec!["other".into()]),
                        symbols: None,
                        subpath: None,
                        include: Some(vec!["fragments".into()]),
                        paths: Some((0..4).map(|index| format!("file{index}.txt")).collect()),
                        max_bytes: Some(512),
                        cursor: first["next_cursor"].as_str().map(str::to_owned),
                    },
                    &CancellationToken::new()
                )
                .is_err()
        );
    }

    #[test]
    fn code_context_auto_inlines_only_converged_symbol_or_pattern_evidence() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/auth.rs"),
            "pub fn authenticate() {\n    verify_token();\n}\n\npub fn verify_token() -> bool {\n    true\n}\n",
        )
        .unwrap();
        let allowlist = temp.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
        let tools = AgentTools::new(&root, &allowlist).unwrap();

        let converged: serde_json::Value = serde_json::from_str(
            &tools
                .code_context_inner(
                    CodeContextArgs {
                        patterns: None,
                        symbols: Some(vec!["authenticate".into()]),
                        paths: Some(vec!["src/auth.rs".into()]),
                        subpath: None,
                        include: None,
                        max_bytes: Some(8_000),
                        cursor: None,
                    },
                    &CancellationToken::new(),
                )
                .unwrap()
                .text,
        )
        .unwrap();
        let sections = converged["sections"].as_array().unwrap();
        assert!(sections.iter().any(|section| section["kind"] == "symbol"));
        assert!(
            sections.iter().any(|section| section["kind"] == "fragment"
                && section["reason"] == "converged_symbol_hit"),
            "{converged}"
        );

        fs::write(
            root.join("src/many.rs"),
            (0..6)
                .map(|index| format!("needle {index}\n"))
                .collect::<String>(),
        )
        .unwrap();
        let broad: serde_json::Value = serde_json::from_str(
            &tools
                .code_context_inner(
                    CodeContextArgs {
                        patterns: Some(vec!["needle".into()]),
                        symbols: None,
                        paths: Some(vec!["src/many.rs".into()]),
                        subpath: None,
                        include: None,
                        max_bytes: Some(8_000),
                        cursor: None,
                    },
                    &CancellationToken::new(),
                )
                .unwrap()
                .text,
        )
        .unwrap();
        assert!(
            broad["sections"]
                .as_array()
                .unwrap()
                .iter()
                .all(|section| section["kind"] != "fragment"),
            "{broad}"
        );
    }

    #[test]
    fn code_context_respects_explicit_fragments_sensitive_paths_and_strict_budget() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("root");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(
            root.join("src/large.rs"),
            (1..=80)
                .map(|line| format!("line {line:02} {}", "x".repeat(30)))
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .unwrap();
        fs::write(root.join(".env"), "NEEDLE=fixture-only-value\n").unwrap();
        let allowlist = temp.path().join("allowlist.toml");
        fs::write(&allowlist, include_str!("../../allowlist.toml")).unwrap();
        let tools = AgentTools::new(&root, &allowlist).unwrap();

        let ranged: serde_json::Value = serde_json::from_str(
            &tools
                .code_context_inner(
                    CodeContextArgs {
                        patterns: None,
                        symbols: None,
                        paths: Some(vec!["src/large.rs:3-5".into()]),
                        subpath: None,
                        include: Some(vec!["fragments".into()]),
                        max_bytes: Some(2_000),
                        cursor: None,
                    },
                    &CancellationToken::new(),
                )
                .unwrap()
                .text,
        )
        .unwrap();
        assert_eq!(ranged["sections"][0]["start_line"], 3);
        assert_eq!(ranged["sections"][0]["end_line"], 5);
        assert!(
            ranged["sections"][0]["text"]
                .as_str()
                .unwrap()
                .contains("line 03")
        );

        let sensitive: serde_json::Value = serde_json::from_str(
            &tools
                .code_context_inner(
                    CodeContextArgs {
                        patterns: Some(vec!["NEEDLE".into()]),
                        symbols: None,
                        paths: None,
                        subpath: None,
                        include: Some(vec!["matches".into()]),
                        max_bytes: Some(4_000),
                        cursor: None,
                    },
                    &CancellationToken::new(),
                )
                .unwrap()
                .text,
        )
        .unwrap();
        assert!(
            sensitive["sections"]
                .as_array()
                .unwrap()
                .iter()
                .all(|section| section["path"] != ".env"),
            "{sensitive}"
        );
        assert!(!sensitive.to_string().contains("fixture-only-value"));
    }
}


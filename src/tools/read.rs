use std::fs::File;
use std::io::{self, Cursor, Read};
use std::path::Path;
use std::sync::{Arc, LazyLock};

use base64::{Engine, engine::general_purpose::STANDARD};
use grep_regex::RegexMatcher;
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use ignore::overrides::OverrideBuilder;
use regex::Regex;
use rmcp::model::ContentBlock;
use tokio_util::sync::CancellationToken;

use super::args::{
    BatchReadArgs, CodeOutlineArgs, CodeSearchArgs, ReadImageArgs, WorkspaceSnapshotArgs,
};
use super::helpers::{clip_chars, poisoned, problem, read_lossy, read_text, walk};
use super::{AgentTools, GitDiffArgs, MAX_FILE_BYTES, TRUNCATED, ToolResult, ToolText};
use crate::guard::truncate_utf8;
use crate::redact::{TextKind, text_kind_for_path};
use crate::sandbox::{ReadablePath, strip_verbatim_prefix};

const DEFAULT_IMAGE_BYTES: usize = 2 * 1024 * 1024;
const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;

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
        let text = if matched
            && raw.len() > 200
            && let Some(found) = self.preview.and_then(|regex| regex.find(raw))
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
        };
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
}

//! Framework-aware test and build output compactor.
//!
//! Folds repetitive passing test lines and compiler progress spam for Cargo,
//! pytest, Go test, and Jest/Vitest/TypeScript while preserving errors,
//! failure details, and final summaries. Never splits UTF-8 code points or
//! `[REDACTED...]` placeholders.

use std::sync::LazyLock;

use regex::Regex;

/// Default byte cap for compacted command output returned by `scoped_exec` or `shell_exec`.
pub const DEFAULT_COMPACT_MAX_BYTES: usize = 12 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactedOutput {
    pub text: String,
    pub framework: &'static str,
    pub compacted: bool,
    pub folded_lines: usize,
}

static ANSI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").expect("valid ANSI regex"));

static REDACTED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\[REDACTED[^\]]*\]").expect("valid redaction marker regex"));

fn strip_ansi(raw: &str) -> String {
    if !raw.contains('\x1b') {
        return raw.to_owned();
    }
    ANSI_RE.replace_all(raw, "").into_owned()
}

fn detect_framework(text: &str) -> &'static str {
    if text.contains("test result:")
        || text.contains("error[E")
        || text.contains("Running unittests")
        || text.lines().any(|line| {
            let trimmed = line.trim_start();
            trimmed.starts_with("Compiling ")
                || trimmed.starts_with("Checking ")
                || trimmed.starts_with("Finished ")
        })
    {
        return "cargo";
    }
    if text.contains("=== test session starts ===")
        || text.contains("=== FAILURES ===")
        || text.contains("=== short test summary info ===")
        || text.lines().any(|line| {
            let trimmed = line.trim();
            trimmed.ends_with(" PASSED")
                || trimmed.contains(" PASSED [")
                || trimmed.ends_with(" FAILED")
                || trimmed.contains(" FAILED [")
        })
    {
        return "pytest";
    }
    if text.contains("--- PASS:")
        || text.contains("--- FAIL:")
        || text.contains("=== RUN   ")
        || text
            .lines()
            .any(|line| line.starts_with("ok  \t") || line.starts_with("FAIL\t"))
    {
        return "go_test";
    }
    if text.contains("error TS")
        || text.lines().any(|line| {
            let trimmed = line.trim_start();
            trimmed.starts_with("PASS ")
                || trimmed.starts_with("FAIL ")
                || trimmed.starts_with("✓ ")
                || trimmed.starts_with("√ ")
                || trimmed.starts_with("Test Files ")
        })
    {
        return "js_test";
    }
    "generic"
}

fn is_high_signal_line(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.contains("error[")
        || lower.starts_with("error:")
        || lower.starts_with("error ")
        || lower.contains("failed")
        || lower.contains("failures:")
        || lower.contains("panicked at")
        || lower.contains("test result:")
        || lower.contains("assertionerror")
        || lower.contains("traceback")
        || lower.starts_with("fail ")
        || lower.starts_with("fail\t")
        || lower.contains("--- fail:")
        || lower.starts_with("warning:")
        || lower.starts_with("=== failures")
        || lower.starts_with("=== errors")
        || lower.starts_with("=== short test summary")
}

fn is_foldable_noise_line(framework: &str, line: &str) -> bool {
    if is_high_signal_line(line) {
        return false;
    }
    let trimmed = line.trim();
    match framework {
        "cargo" => {
            trimmed.starts_with("Compiling ")
                || trimmed.starts_with("Checking ")
                || trimmed.starts_with("Downloading ")
                || trimmed.starts_with("Downloaded ")
                || trimmed.starts_with("Updating ")
                || trimmed.starts_with("Locking ")
                || trimmed.starts_with("Fresh ")
                || trimmed.starts_with("Blocking waiting for file lock")
                || (trimmed.starts_with("test ")
                    && (trimmed.ends_with(" ... ok") || trimmed.ends_with(" ... ignored")))
        }
        "pytest" => {
            trimmed.ends_with(" PASSED")
                || trimmed.ends_with(" SKIPPED")
                || trimmed.ends_with(" XFAIL")
                || trimmed.contains(" PASSED [")
                || trimmed.contains(" SKIPPED [")
                || trimmed.contains(" XFAIL [")
        }
        "go_test" => {
            trimmed.starts_with("=== RUN ")
                || trimmed.starts_with("=== PAUSE ")
                || trimmed.starts_with("=== CONT ")
                || trimmed.starts_with("--- PASS:")
                || trimmed.starts_with("--- SKIP:")
                || line.starts_with("ok  \t")
        }
        "js_test" => {
            trimmed.starts_with("✓ ")
                || trimmed.starts_with("√ ")
                || trimmed.starts_with("PASS ")
        }
        _ => false,
    }
}

fn floor_utf8(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn ceil_utf8(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index < text.len() && !text.is_char_boundary(index) {
        index += 1;
    }
    index
}

fn trim_head_safe(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut cut = floor_utf8(text, max_bytes);
    for m in REDACTED_RE.find_iter(text) {
        if m.start() < cut && cut < m.end() {
            cut = m.start();
            break;
        }
    }
    &text[..cut]
}

fn trim_tail_safe(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = ceil_utf8(text, text.len().saturating_sub(max_bytes));
    for m in REDACTED_RE.find_iter(text) {
        if m.start() < start && start < m.end() {
            start = m.end();
            break;
        }
    }
    &text[start..]
}

fn bound_head_tail(text: &str, max_bytes: usize) -> (String, bool) {
    if max_bytes == 0 {
        return (String::new(), !text.is_empty());
    }
    if text.len() <= max_bytes {
        return (text.to_owned(), false);
    }
    let marker = "\n... [middle output compacted; pass compact=false for full output] ...\n";
    if max_bytes <= marker.len() + 32 {
        return (trim_tail_safe(text, max_bytes).to_owned(), true);
    }
    let budget = max_bytes - marker.len();
    let head_budget = (budget * 30) / 100;
    let tail_budget = budget - head_budget;

    let raw_head = trim_head_safe(text, head_budget);
    let head = match raw_head.rfind('\n') {
        Some(pos) if pos > 0 => &raw_head[..pos],
        _ => raw_head,
    };

    let raw_tail = trim_tail_safe(text, tail_budget);
    let tail = match raw_tail.find('\n') {
        Some(pos) if pos + 1 < raw_tail.len() => &raw_tail[pos + 1..],
        _ => raw_tail,
    };

    let mut out = String::with_capacity(head.len() + marker.len() + tail.len());
    out.push_str(head);
    out.push_str(marker);
    out.push_str(tail);
    if out.len() > max_bytes {
        return (trim_tail_safe(&out, max_bytes).to_owned(), true);
    }
    (out, true)
}

/// Compact noisy build/test command output while preserving errors and summaries.
pub fn compact_command_output(raw: &str, max_bytes: usize) -> CompactedOutput {
    if raw.is_empty() {
        return CompactedOutput {
            text: String::new(),
            framework: "generic",
            compacted: false,
            folded_lines: 0,
        };
    }

    let cleaned = strip_ansi(raw).replace("\r\n", "\n").replace('\r', "\n");
    let framework = detect_framework(&cleaned);

    let mut out_lines: Vec<String> = Vec::new();
    let mut noise_run: Vec<&str> = Vec::new();
    let mut folded_lines = 0usize;

    let flush_run = |noise_run: &mut Vec<&str>,
                     out_lines: &mut Vec<String>,
                     folded_lines: &mut usize| {
        if noise_run.len() >= 3 {
            let count = noise_run.len();
            *folded_lines += count;
            out_lines.push(format!(
                "[... {count} passing/progress lines folded; pass compact=false for full output ...]"
            ));
        } else {
            for line in noise_run.iter() {
                out_lines.push((*line).to_owned());
            }
        }
        noise_run.clear();
    };

    for line in cleaned.lines() {
        let trimmed_end = line.trim_end();
        if is_foldable_noise_line(framework, trimmed_end) {
            noise_run.push(trimmed_end);
        } else {
            flush_run(&mut noise_run, &mut out_lines, &mut folded_lines);
            out_lines.push(trimmed_end.to_owned());
        }
    }
    flush_run(&mut noise_run, &mut out_lines, &mut folded_lines);

    let joined = out_lines.join("\n");
    let (bounded, trimmed) = bound_head_tail(&joined, max_bytes);
    let compacted = folded_lines > 0 || trimmed;

    CompactedOutput {
        text: if compacted {
            bounded
        } else {
            raw.to_owned()
        },
        framework,
        compacted,
        folded_lines,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folds_cargo_compile_and_passing_tests_while_keeping_failures() {
        let raw = "\
   Compiling serde v1.0.0
   Compiling tokio v1.0.0
   Compiling axum v0.8.0
   Compiling gemlatch v0.6.2
running 5 tests
test alpha ... ok
test beta ... ok
test gamma ... ok
test delta ... FAILED
test epsilon ... ok

failures:
---- delta stdout ----
thread 'delta' panicked at src/lib.rs:42:5:
assertion `left == right` failed

test result: FAILED. 4 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out";

        let res = compact_command_output(raw, 4096);
        assert_eq!(res.framework, "cargo");
        assert!(res.compacted);
        assert!(res.folded_lines >= 7);
        assert!(res.text.contains("test delta ... FAILED"));
        assert!(res.text.contains("panicked at src/lib.rs:42:5"));
        assert!(res.text.contains("test result: FAILED. 4 passed; 1 failed"));
        assert!(!res.text.contains("test alpha ... ok"));
    }

    #[test]
    fn folds_pytest_passing_lines_and_keeps_summary() {
        let raw = "\
=== test session starts ===
tests/test_a.py::test_1 PASSED [ 20%]
tests/test_a.py::test_2 PASSED [ 40%]
tests/test_a.py::test_3 PASSED [ 60%]
tests/test_a.py::test_4 FAILED [ 80%]
=== FAILURES ===
AssertionError: expected 1 == 2
=== 1 failed, 3 passed in 0.42s ===";

        let res = compact_command_output(raw, 4096);
        assert_eq!(res.framework, "pytest");
        assert!(res.compacted);
        assert_eq!(res.folded_lines, 3);
        assert!(res.text.contains("tests/test_a.py::test_4 FAILED"));
        assert!(res.text.contains("AssertionError: expected 1 == 2"));
        assert!(!res.text.contains("test_1 PASSED"));
    }

    #[test]
    fn folds_go_test_passing_lines_and_keeps_failures() {
        let raw = "\
=== RUN   TestOne
--- PASS: TestOne (0.00s)
=== RUN   TestTwo
--- PASS: TestTwo (0.00s)
=== RUN   TestBroken
--- FAIL: TestBroken (0.01s)
    main_test.go:18: got 2, want 3
FAIL\texample.com/pkg\t0.02s";

        let res = compact_command_output(raw, 4096);
        assert_eq!(res.framework, "go_test");
        assert!(res.compacted);
        assert!(res.text.contains("--- FAIL: TestBroken"));
        assert!(res.text.contains("main_test.go:18: got 2, want 3"));
    }

    #[test]
    fn preserves_redaction_markers_under_byte_limit() {
        let filler = "x".repeat(400);
        let raw = format!("{filler}\ntoken=[REDACTED:LITERAL]\n{filler}");
        let res = compact_command_output(&raw, 200);
        assert!(res.compacted);
        assert!(res.text.len() <= 200);
        assert!(!res.text.contains("[REDACT\n"));
        assert!(!res.text.ends_with("[RED"));
    }

    #[test]
    fn short_generic_output_is_untouched() {
        let raw = "hello world\nall good";
        let res = compact_command_output(raw, 4096);
        assert_eq!(res.framework, "generic");
        assert!(!res.compacted);
        assert_eq!(res.text, raw);
    }
}

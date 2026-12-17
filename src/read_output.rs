//! Complete-line batch output with a machine-readable continuation footer.
use std::fmt::Write;
use std::io;
use std::sync::Arc;

use serde_json::json;
use sha2::{Digest, Sha256};

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        write!(hex, "{byte:02x}").expect("writing to String");
    }
    hex
}
use tokio_util::sync::CancellationToken;

pub(crate) struct IndexedText {
    text: String,
    offsets: Vec<usize>,
}
impl From<String> for IndexedText {
    fn from(text: String) -> Self {
        let offsets = text
            .split_inclusive('\n')
            .scan(0, |offset, row| {
                let start = *offset;
                *offset += row.len();
                Some(start)
            })
            .collect();
        Self { text, offsets }
    }
}
impl IndexedText {
    fn line(&self, index: usize) -> &str {
        let Some(start) = self.offsets.get(index) else {
            return "";
        };
        let end = self
            .offsets
            .get(index + 1)
            .copied()
            .unwrap_or(self.text.len());
        let row = &self.text[*start..end];
        row.strip_suffix("\r\n")
            .or_else(|| row.strip_suffix('\n'))
            .unwrap_or(row)
    }
}

pub(crate) struct Fragment {
    pub path: String,
    pub text: Arc<IndexedText>,
    pub sha256: String,
    pub total: usize,
    pub start: usize,
    pub end: usize,
}

pub(crate) fn render(
    fragments: &[Fragment],
    max_bytes: usize,
    cancel: &CancellationToken,
) -> io::Result<String> {
    let totals = fragments.iter().map(|f| f.total).collect::<Vec<_>>();
    let mut output = String::new();
    let mut last = vec![None; fragments.len()];
    // A checkpoint is always a complete header or source line, never partial UTF-8.
    let mut checkpoints = Vec::new();
    let mut minimum = None;
    let mut limited = false;
    'files: for (index, fragment) in fragments.iter().enumerate() {
        let total = totals[index];
        let header = format!(
            "=== {} [Lines {}-{} / {total}, sha256:{}] ===\n",
            fragment.path, fragment.start, fragment.end, fragment.sha256,
        );
        if minimum.is_none() && fragment.start <= fragment.end {
            let row = fragment.text.line(fragment.start - 1);
            minimum = Some((
                &fragment.path,
                fragment.start,
                header.len() + format!("L{}: ", fragment.start).len() + row.len() + 1,
            ));
        }
        if output.len().saturating_add(header.len()) > max_bytes {
            limited = true;
            break;
        }
        output.push_str(&header);
        checkpoints.push((output.len(), index, None));
        if fragment.start > fragment.end {
            let note = "(no lines in requested range)\n";
            if output.len().saturating_add(note.len()) > max_bytes {
                limited = true;
                break;
            }
            output.push_str(note);
            checkpoints.push((output.len(), index, None));
        }
        for line in fragment.start..=fragment.end {
            let text = fragment.text.line(line - 1);
            if cancel.is_cancelled() {
                return Err(io::Error::other("execution was cancelled"));
            }
            let row = format!("L{line}: {text}\n");
            if output.len().saturating_add(row.len()) > max_bytes {
                limited = true;
                break 'files;
            }
            output.push_str(&row);
            last[index] = Some(line);
            checkpoints.push((output.len(), index, Some(line)));
        }
    }
    if !limited {
        return Ok(output);
    }
    // Remove complete rows as necessary to reserve the entire structured footer.
    // This includes not-yet-started files, so no requested fragment is lost.
    while let Some((length, index, row)) = checkpoints.pop() {
        if last.iter().all(Option::is_none) {
            break;
        }

        let resume = fragments
            .iter()
            .zip(last.iter().copied())
            .enumerate()
            .filter_map(|(index, (fragment, last))| {
                let next = last.map_or(fragment.start, |line| line + 1);
                (next <= fragment.end).then(|| {
                    json!({
                        "path": fragment.path,
                        "last_output_line": last,
                        "remaining_start_line": next,
                        "remaining_end_line": fragment.end,
                        "total_lines": totals[index],
                    })
                })
            })
            .collect::<Vec<_>>();
        let footer = format!(
            "\n[BATCH_READ_TRUNCATION]\n{}\n",
            json!({
                "truncated": true,
                "max_bytes": max_bytes,
                "reason": "complete-line byte budget; resume using remaining line ranges",
                "resume": resume,
            })
        );
        if length.saturating_add(footer.len()) <= max_bytes {
            output.truncate(length);
            output.push_str(&footer);
            return Ok(output);
        }
        if let Some(line) = row {
            last[index] = (line > fragments[index].start).then_some(line - 1);
        }
    }
    if let Some((path, line, required)) = minimum {
        return Err(io::Error::other(format!(
            "batch_read cannot fit a complete line plus continuation metadata; {path} line {line} requires at least {required} bytes when requested alone; increase max_response_bytes or narrow the range"
        )));
    }
    Err(io::Error::other(
        "max_response_bytes is too small for batch_read continuation metadata; increase the limit or shorten the request",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_lines_and_all_pending_files_survive_truncation() {
        let fragments = vec![
            Fragment {
                path: "中文.txt".into(),
                text: Arc::new("中文一行\n".repeat(100).into()),
                total: 100,
                sha256: "0123456789abcdef".into(),
                start: 2,
                end: 99,
            },
            Fragment {
                path: "next.txt".into(),
                text: Arc::new("next\nlast\n".to_owned().into()),
                total: 2,
                sha256: "0123456789abcdef".into(),
                start: 1,
                end: 2,
            },
        ];
        let output = render(&fragments, 1024, &CancellationToken::new()).unwrap();
        assert!(output.len() <= 1024);
        let (body, footer) = output.split_once("\n[BATCH_READ_TRUNCATION]\n").unwrap();
        let metadata: serde_json::Value = serde_json::from_str(footer).unwrap();
        let last: usize = body
            .lines()
            .filter_map(|line| line.strip_prefix('L')?.split_once(':')?.0.parse().ok())
            .next_back()
            .unwrap();
        assert_eq!(metadata["resume"][0]["last_output_line"], last);
        assert_eq!(metadata["resume"][0]["remaining_start_line"], last + 1);
        assert_eq!(metadata["resume"][0]["remaining_end_line"], 99);
        assert_eq!(metadata["resume"][1]["path"], "next.txt");
        assert!(metadata["resume"][1]["last_output_line"].is_null());
    }

    #[test]
    fn oversized_first_line_is_not_partially_reported_as_read() {
        let fragments = vec![Fragment {
            path: "long.txt".into(),
            text: Arc::new("中".repeat(1000).into()),
            total: 1,
            sha256: "0123456789abcdef".into(),
            start: 1,
            end: 1,
        }];
        let error = render(&fragments, 512, &CancellationToken::new()).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("long.txt line 1 requires at least")
        );
    }
}

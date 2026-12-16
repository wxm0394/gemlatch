use crate::symbols::{Symbol, hash};

fn make_symbol(
    name: String,
    public: bool,
    display: String,
    lines: (usize, usize),
    body: &str,
) -> Symbol {
    Symbol {
        name,
        public,
        signature_hash: hash(display.as_bytes()),
        full_hash: hash(body.as_bytes()),
        display,
        lines,
        overload: None,
    }
}

fn line_slice(lines: &[&str], start_1: usize, end_1: usize) -> String {
    let s = start_1.saturating_sub(1).min(lines.len());
    let e = end_1.min(lines.len());
    if s >= e {
        String::new()
    } else {
        lines[s..e].join("\n")
    }
}

fn clean_display(raw: &str) -> String {
    raw.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Extract classes, functions, and methods from Python source using indentation blocks.
pub(crate) fn python_symbols(source: &str) -> Vec<Symbol> {
    let lines: Vec<&str> = source.lines().collect();
    let mut symbols = Vec::new();
    let mut in_triple: Option<&str> = None;

    struct PyScope {
        indent: usize,
        name: String,
        is_class: bool,
    }
    let mut scopes: Vec<PyScope> = Vec::new();

    // First pass: collect (idx, indent, qualified_name, short_name, display, is_class)
    struct PyDecl {
        start_idx: usize,
        indent: usize,
        name: String,
        public: bool,
        display: String,
    }
    let mut decls: Vec<PyDecl> = Vec::new();

    for (idx, &raw) in lines.iter().enumerate() {
        let trimmed = raw.trim();
        if let Some(delim) = in_triple {
            if trimmed.contains(delim) {
                in_triple = None;
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // Detect start of standalone triple-quoted string/docstring
        for delim in ["\"\"\"", "'''"] {
            if let Some(rest) = trimmed.strip_prefix(delim) {
                if !rest.contains(delim) {
                    in_triple = Some(delim);
                }
                break;
            }
        }
        if in_triple.is_some() {
            continue;
        }

        let indent = raw.len() - raw.trim_start_matches([' ', '\t']).len();
        while scopes.last().is_some_and(|s| s.indent >= indent) {
            scopes.pop();
        }

        let (kind, rest) = if let Some(r) = trimmed.strip_prefix("class ") {
            ("class", r)
        } else if let Some(r) = trimmed.strip_prefix("async def ") {
            ("async def", r)
        } else if let Some(r) = trimmed.strip_prefix("def ") {
            ("def", r)
        } else {
            continue;
        };

        let short_name: String = rest
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if short_name.is_empty() {
            continue;
        }

        let class_prefix: Vec<&str> = scopes
            .iter()
            .filter(|s| s.is_class)
            .map(|s| s.name.as_str())
            .collect();
        let qualified = if class_prefix.is_empty() {
            short_name.clone()
        } else {
            format!("{}::{short_name}", class_prefix.join("::"))
        };
        let public = !short_name.starts_with('_')
            || (short_name.starts_with("__") && short_name.ends_with("__"));
        let sig = trimmed.trim_end_matches(':').trim();
        let display = clean_display(sig);

        decls.push(PyDecl {
            start_idx: idx,
            indent,
            name: qualified,
            public,
            display,
        });
        scopes.push(PyScope {
            indent,
            name: short_name,
            is_class: kind == "class",
        });
    }

    for decl in decls {
        let mut end_idx = decl.start_idx;
        for (j, &raw) in lines.iter().enumerate().skip(decl.start_idx + 1) {
            let trimmed = raw.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let indent = raw.len() - raw.trim_start_matches([' ', '\t']).len();
            if indent <= decl.indent {
                break;
            }
            end_idx = j;
        }
        let start_line = decl.start_idx + 1;
        let end_line = end_idx + 1;
        let body = line_slice(&lines, start_line, end_line);
        symbols.push(make_symbol(
            decl.name,
            decl.public,
            decl.display,
            (start_line, end_line),
            &body,
        ));
    }

    symbols
}

/// Strip `//`, `/* ... */`, string/char literals from a line while tracking block-comment state,
/// returning the net brace delta `(opens, closes)` and sanitized code text.
fn strip_c_like_line(line: &str, in_block_comment: &mut bool, allow_backtick: bool) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    let mut quote: Option<u8> = None;

    while i < bytes.len() {
        if *in_block_comment {
            if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                *in_block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(q) = quote {
            if bytes[i] == b'\\' && q != b'`' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            break;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            *in_block_comment = true;
            i += 2;
            continue;
        }
        if bytes[i] == b'"' || bytes[i] == b'\'' || (allow_backtick && bytes[i] == b'`') {
            quote = Some(bytes[i]);
            i += 1;
            continue;
        }
        if let Some(ch) = line[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

fn find_matching_brace_line(sanitized: &[String], start_idx: usize) -> usize {
    let mut depth: i32 = 0;
    let mut seen_open = false;
    for (idx, line) in sanitized.iter().enumerate().skip(start_idx) {
        for ch in line.chars() {
            if ch == '{' {
                depth += 1;
                seen_open = true;
            } else if ch == '}' {
                depth -= 1;
                if seen_open && depth <= 0 {
                    return idx;
                }
            }
        }
    }
    start_idx
}

/// Extract functions, methods, structs, interfaces, and type declarations from Go source.
pub(crate) fn go_symbols(source: &str) -> Vec<Symbol> {
    let lines: Vec<&str> = source.lines().collect();
    let mut in_block = false;
    let sanitized: Vec<String> = lines
        .iter()
        .map(|l| strip_c_like_line(l, &mut in_block, true))
        .collect();

    let mut symbols = Vec::new();
    let mut depth: i32 = 0;

    for (idx, clean) in sanitized.iter().enumerate() {
        let trimmed = clean.trim();
        if depth == 0 && !trimmed.is_empty() {
            if let Some(rest) = trimmed.strip_prefix("func ") {
                let (qual_name, short_name) = parse_go_func_name(rest);
                if !short_name.is_empty() {
                    let end_idx = if clean.contains('{') {
                        find_matching_brace_line(&sanitized, idx)
                    } else {
                        idx
                    };
                    let sig = trimmed.split('{').next().unwrap_or(trimmed).trim();
                    let public = short_name
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_uppercase());
                    let body = line_slice(&lines, idx + 1, end_idx + 1);
                    symbols.push(make_symbol(
                        qual_name,
                        public,
                        clean_display(sig),
                        (idx + 1, end_idx + 1),
                        &body,
                    ));
                }
            } else if let Some(rest) = trimmed.strip_prefix("type ") {
                let short_name: String = rest
                    .trim_start()
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if !short_name.is_empty() {
                    let end_idx = if clean.contains('{') {
                        find_matching_brace_line(&sanitized, idx)
                    } else {
                        idx
                    };
                    let sig = trimmed.split('{').next().unwrap_or(trimmed).trim();
                    let public = short_name
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_ascii_uppercase());
                    let body = line_slice(&lines, idx + 1, end_idx + 1);
                    symbols.push(make_symbol(
                        short_name,
                        public,
                        clean_display(sig),
                        (idx + 1, end_idx + 1),
                        &body,
                    ));
                }
            }
        }
        for ch in clean.chars() {
            if ch == '{' {
                depth += 1;
            } else if ch == '}' {
                depth = (depth - 1).max(0);
            }
        }
    }

    symbols
}

fn parse_go_func_name(rest: &str) -> (String, String) {
    let rest = rest.trim_start();
    if let Some(after_lparen) = rest.strip_prefix('(')
        && let Some((recv_part, after_rparen)) = after_lparen.split_once(')')
    {
        let recv_type = recv_part
            .split_whitespace()
            .last()
            .unwrap_or("")
            .trim_start_matches('*')
            .split('[')
            .next()
            .unwrap_or("");
        let method: String = after_rparen
            .trim_start()
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        let qualified = if recv_type.is_empty() {
            method.clone()
        } else {
            format!("{recv_type}::{method}")
        };
        return (qualified, method);
    }
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    (name.clone(), name)
}

const CPP_CONTROL_KEYWORDS: &[&str] = &[
    "if",
    "for",
    "while",
    "switch",
    "catch",
    "else",
    "return",
    "sizeof",
    "decltype",
    "alignof",
    "static_assert",
    "do",
    "try",
    "case",
    "delete",
];

fn extract_ident_before_paren(prefix: &str) -> Option<String> {
    let trimmed = prefix.trim_end();
    if trimmed.is_empty() {
        return None;
    }
    let start = trimmed
        .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == ':' || c == '~'))
        .map_or(0, |i| i + 1);
    let candidate = trimmed[start..].trim_start_matches(':');
    if candidate.is_empty() {
        return None;
    }
    let leaf = candidate.rsplit("::").next().unwrap_or(candidate);
    if leaf.is_empty()
        || leaf.chars().next().is_some_and(|c| c.is_ascii_digit())
        || CPP_CONTROL_KEYWORDS.contains(&leaf)
    {
        return None;
    }
    Some(candidate.to_owned())
}

/// Extract namespaces, classes/structs/enums, functions/methods, and `#define` macros from C/C++.
pub(crate) fn cpp_symbols(source: &str) -> Vec<Symbol> {
    let lines: Vec<&str> = source.lines().collect();
    let mut in_block = false;
    let sanitized: Vec<String> = lines
        .iter()
        .map(|l| strip_c_like_line(l, &mut in_block, false))
        .collect();

    struct CppScope {
        depth_after_open: i32,
        name: String,
    }

    let mut symbols = Vec::new();
    let mut scopes: Vec<CppScope> = Vec::new();
    let mut depth: i32 = 0;

    for (idx, clean) in sanitized.iter().enumerate() {
        let trimmed = clean.trim();
        let raw_trimmed = lines[idx].trim();

        // Preprocessor #define macros at top level
        if depth == 0
            && let Some(rest) = raw_trimmed.strip_prefix("#define ")
        {
            let macro_name: String = rest
                .trim_start()
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            if !macro_name.is_empty() {
                let sig = clean_display(raw_trimmed);
                symbols.push(make_symbol(
                    macro_name,
                    true,
                    sig,
                    (idx + 1, idx + 1),
                    raw_trimmed,
                ));
            }
        }

        let current_scope_depth = scopes.last().map_or(0, |s| s.depth_after_open);
        let at_decl_depth = depth == current_scope_depth;

        if at_decl_depth && !trimmed.is_empty() && !trimmed.starts_with('#') {
            let scope_prefix = || -> String {
                scopes
                    .iter()
                    .map(|s| s.name.as_str())
                    .collect::<Vec<_>>()
                    .join("::")
            };

            // 1. namespace / class / struct / enum / union declarations with body
            let container = trimmed
                .strip_prefix("namespace ")
                .map(|r| ("namespace", r))
                .or_else(|| trimmed.strip_prefix("class ").map(|r| ("class", r)))
                .or_else(|| trimmed.strip_prefix("struct ").map(|r| ("struct", r)))
                .or_else(|| {
                    trimmed
                        .strip_prefix("enum class ")
                        .map(|r| ("enum class", r))
                })
                .or_else(|| trimmed.strip_prefix("enum ").map(|r| ("enum", r)))
                .or_else(|| trimmed.strip_prefix("union ").map(|r| ("union", r)));

            if let Some((kind, rest)) = container
                && !trimmed.ends_with(';')
            {
                let name: String = rest
                    .trim_start()
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == ':')
                    .collect();
                if !name.is_empty() {
                    let opens_here = clean.contains('{');
                    let opens_next = !opens_here
                        && sanitized
                            .get(idx + 1)
                            .is_some_and(|next| next.trim().starts_with('{'));
                    if opens_here || opens_next {
                        let open_idx = if opens_here { idx } else { idx + 1 };
                        let end_idx = find_matching_brace_line(&sanitized, open_idx);
                        let prefix = scope_prefix();
                        let qualified = if prefix.is_empty() {
                            name.clone()
                        } else {
                            format!("{prefix}::{name}")
                        };
                        let sig = clean_display(trimmed.split('{').next().unwrap_or(trimmed));
                        let body = line_slice(&lines, idx + 1, end_idx + 1);
                        symbols.push(make_symbol(
                            qualified,
                            true,
                            sig,
                            (idx + 1, end_idx + 1),
                            &body,
                        ));
                        if kind != "enum" && kind != "enum class" {
                            scopes.push(CppScope {
                                depth_after_open: depth + 1,
                                name,
                            });
                        }
                    }
                }
            } else if let Some(lparen) = trimmed.find('(')
                && trimmed.contains(')')
                && !trimmed.starts_with("typedef ")
                && !trimmed.starts_with("using ")
                && !trimmed.starts_with("return ")
                && !trimmed.contains('=')
            {
                // 2. Function / method definition (with `{` on this line or next line)
                let opens_here = clean.contains('{');
                let opens_next = !opens_here
                    && !trimmed.ends_with(';')
                    && sanitized
                        .get(idx + 1)
                        .is_some_and(|next| next.trim().starts_with('{'));
                if (opens_here || opens_next)
                    && let Some(fn_name) = extract_ident_before_paren(&trimmed[..lparen])
                {
                    let open_idx = if opens_here { idx } else { idx + 1 };
                    let end_idx = find_matching_brace_line(&sanitized, open_idx);
                    let prefix = scope_prefix();
                    let qualified = if prefix.is_empty() || fn_name.contains("::") {
                        fn_name
                    } else {
                        format!("{prefix}::{fn_name}")
                    };
                    let sig = clean_display(trimmed.split('{').next().unwrap_or(trimmed));
                    let body = line_slice(&lines, idx + 1, end_idx + 1);
                    let public = !qualified.starts_with('_');
                    symbols.push(make_symbol(
                        qualified,
                        public,
                        sig,
                        (idx + 1, end_idx + 1),
                        &body,
                    ));
                }
            }
        }

        for ch in clean.chars() {
            if ch == '{' {
                depth += 1;
            } else if ch == '}' {
                depth = (depth - 1).max(0);
                while scopes.last().is_some_and(|s| depth < s.depth_after_open) {
                    scopes.pop();
                }
            }
        }
    }

    symbols
}

#[cfg(test)]
mod tests {
    use super::{cpp_symbols, go_symbols, python_symbols};

    #[test]
    fn python_symbols_extracts_classes_methods_and_skips_docstrings() {
        let src = r#"
class Engine:
    """
    def fake_in_docstring():
        pass
    """
    def __init__(self, name):
        self.name = name

    async def _internal(self):
        return 1

def helper(x: int) -> int:
    return x + 1
"#;
        let syms = python_symbols(src);
        let names: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["Engine", "Engine::__init__", "Engine::_internal", "helper"]
        );
        assert!(syms[0].public);
        assert!(syms[1].public);
        assert!(!syms[2].public);
        assert!(syms[3].public);
        assert_eq!(syms[3].lines, (13, 14));
    }

    #[test]
    fn go_symbols_extracts_types_funcs_and_receiver_methods() {
        let src = r#"package router

// func FakeCommented() {}
type Router struct {
    Name string
}

func (r *Router) Dispatch(req string) error {
    if req == "" {
        return nil
    }
    return nil
}

func helper() int {
    return 42
}
"#;
        let syms = go_symbols(src);
        let names: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["Router", "Router::Dispatch", "helper"]);
        assert!(syms[0].public);
        assert!(syms[1].public);
        assert!(!syms[2].public);
        assert_eq!(syms[1].lines, (8, 13));
    }

    #[test]
    fn cpp_symbols_extracts_namespaces_classes_methods_and_macros() {
        let src = r#"#define MAX_SQUADS 16

namespace malazan {
class TacticalOverlay {
public:
    void render(int frame) {
        if (frame > 0) {
            return;
        }
    }
};

int compute_cover(int x, int y)
{
    return x + y;
}
}
"#;
        let syms = cpp_symbols(src);
        let names: Vec<&str> = syms.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "MAX_SQUADS",
                "malazan",
                "malazan::TacticalOverlay",
                "malazan::TacticalOverlay::render",
                "malazan::compute_cover",
            ]
        );
        assert_eq!(syms[3].lines, (6, 10));
        assert_eq!(syms[4].lines, (13, 16));
    }
}

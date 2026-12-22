use std::path::Path;

#[allow(dead_code)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ContextAnchor {
    pub(crate) path: String,
    pub(crate) start_line: Option<usize>,
    pub(crate) end_line: Option<usize>,
    pub(crate) symbol: Option<String>,
}

#[allow(dead_code)]
impl ContextAnchor {
    pub(crate) fn normalized(&self, relative_path: &str) -> String {
        if let (Some(start), Some(end)) = (self.start_line, self.end_line) {
            format!("{relative_path}:{start}-{end}")
        } else if let Some(symbol) = &self.symbol {
            format!("{relative_path}#{symbol}")
        } else {
            relative_path.to_owned()
        }
    }
}

#[allow(dead_code)]
pub(crate) fn parse_context_anchor(raw: &str) -> Result<ContextAnchor, String> {
    if raw.is_empty() || raw.len() > 512 || raw.chars().any(char::is_control) {
        return Err("context path must be 1..=512 non-control characters".into());
    }
    let (path, range) = if let Some((candidate, range)) = raw.rsplit_once(':')
        && range.contains('-')
        && range
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'-')
    {
        let Some((start, end)) = range.split_once('-') else {
            return Err("invalid context line range".into());
        };
        let start = start
            .parse::<usize>()
            .map_err(|_| "invalid context line range start".to_owned())?;
        let end = end
            .parse::<usize>()
            .map_err(|_| "invalid context line range end".to_owned())?;
        if start == 0 || end < start {
            return Err("context line ranges must be 1-based with end >= start".into());
        }
        (candidate, Some((start, end)))
    } else {
        (raw, None)
    };
    let (path, symbol) = if let Some((path, symbol)) = path.rsplit_once('#') {
        if symbol.is_empty() || symbol.len() > 128 || symbol.chars().any(char::is_control) {
            return Err("context symbol anchors must be 1..=128 non-control characters".into());
        }
        (path, Some(symbol.to_owned()))
    } else {
        (path, None)
    };
    if path.is_empty() {
        return Err("context path cannot be empty".into());
    }
    if Path::new(path)
        .components()
        .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err("context path contains an unsafe component".into());
    }
    Ok(ContextAnchor {
        path: path.to_owned(),
        start_line: range.map(|(start, _)| start),
        end_line: range.map(|(_, end)| end),
        symbol,
    })
}

pub(crate) fn simple_symbol_matches(candidate: &str, requested: &str) -> bool {
    // Ignore generic arguments, but preserve the owner and any following method.
    fn normalize(value: &str) -> String {
        let mut depth = 0usize;
        let mut name = String::new();
        for ch in value.trim().chars() {
            match ch {
                '<' => depth += 1,
                '>' if depth > 0 => depth -= 1,
                _ if depth == 0 && !ch.is_whitespace() => name.push(ch),
                _ => {}
            }
        }
        name.replace("::", ".")
    }
    let requested = normalize(requested);
    let candidate = normalize(candidate);
    !requested.is_empty()
        && (candidate == requested
            || (!requested.contains('.')
                && candidate.rsplit('.').next() == Some(requested.as_str())))
}

pub(crate) fn unique_symbol<'a>(
    symbols: &'a [crate::symbols::Symbol],
    requested: &str,
) -> Result<&'a crate::symbols::Symbol, &'static str> {
    let mut matches = symbols
        .iter()
        .filter(|s| simple_symbol_matches(&s.name, requested));
    let first = matches.next().ok_or("symbol_not_found")?;
    if matches.next().is_some() {
        return Err("symbol_ambiguous");
    }
    Ok(first)
}

#[allow(dead_code)]
pub(crate) fn suggest_auto_context_paths(
    explicit: &[ContextAnchor],
    exists: impl Fn(&str) -> bool,
) -> Vec<(String, &'static str)> {
    let mut candidates = Vec::<(String, &'static str)>::new();
    let mut add = |path: String, reason: &'static str| {
        if !candidates.iter().any(|(existing, _)| existing == &path) && exists(&path) {
            candidates.push((path, reason));
        }
    };

    for anchor in explicit {
        let path = Path::new(&anchor.path);
        let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
            continue;
        };
        let extension = path.extension().and_then(|value| value.to_str());
        match extension {
            Some("rs") => {
                add(format!("tests/{stem}.rs"), "auto:associated_test");
                add(format!("tests/{stem}_test.rs"), "auto:associated_test");
                if let Some(parent) = path.parent() {
                    add(
                        parent
                            .join(format!("{stem}_tests.rs"))
                            .to_string_lossy()
                            .replace('\\', "/"),
                        "auto:associated_test",
                    );
                }
            }
            Some("ts" | "tsx" | "js" | "jsx") => {
                let ext = extension.unwrap_or("ts");
                for suffix in ["test", "spec"] {
                    if let Some(parent) = path.parent() {
                        add(
                            parent
                                .join(format!("{stem}.{suffix}.{ext}"))
                                .to_string_lossy()
                                .replace('\\', "/"),
                            "auto:associated_test",
                        );
                        add(
                            parent
                                .join("__tests__")
                                .join(format!("{stem}.{suffix}.{ext}"))
                                .to_string_lossy()
                                .replace('\\', "/"),
                            "auto:associated_test",
                        );
                    }
                    add(
                        format!("tests/{stem}.{suffix}.{ext}"),
                        "auto:associated_test",
                    );
                }
            }
            _ => {}
        }
    }
    for config in [
        "Cargo.toml",
        "rust-toolchain.toml",
        "rust-toolchain",
        ".cargo/config.toml",
        "package.json",
        "tsconfig.json",
        "deno.json",
        "pyproject.toml",
    ] {
        add(config.to_owned(), "auto:key_config");
    }
    candidates
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ranges_symbols_and_windows_drive_paths() {
        let range = parse_context_anchor("src/auth.rs:18-72").unwrap();
        assert_eq!(range.path, "src/auth.rs");
        assert_eq!((range.start_line, range.end_line), (Some(18), Some(72)));
        let symbol = parse_context_anchor("src/auth.rs#authenticate").unwrap();
        assert_eq!(symbol.symbol.as_deref(), Some("authenticate"));
        let windows = parse_context_anchor(r"C:\repo\src\auth.rs:2-4").unwrap();
        assert_eq!(windows.path, r"C:\repo\src\auth.rs");
        assert!(parse_context_anchor("src/auth.rs:0-4").is_err());
        assert!(parse_context_anchor("../secret").is_err());
    }

    #[test]
    fn symbol_matching_tolerates_generics_and_qualifiers() {
        assert!(simple_symbol_matches("AuthService<T>", "AuthService"));
        assert!(simple_symbol_matches("B < T >::run", "B::run"));
        assert!(!simple_symbol_matches("A::run", "B::run"));
        assert!(!simple_symbol_matches(
            "authenticate",
            "AuthService::authenticate"
        ));
        assert!(simple_symbol_matches(
            "AuthService.authenticate",
            "authenticate"
        ));
        assert!(!simple_symbol_matches("authorize", "authenticate"));
    }
}

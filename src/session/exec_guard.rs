//! Parsing and reporting helpers for the recursive-scan guard in `exec.rs`.
//! Kept in a separate module so the guard stays bounded and `exec.rs` retains
//! headroom under the repository file-size invariant.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ScanTool {
    Ripgrep,
    Grep,
    Find,
    Other,
}

#[derive(Clone, Debug)]
pub(super) enum RootScanKind {
    /// Tools that ignore `.gitignore` (`du`, `find`, `grep -r`, `ls -R`).
    IgnoresGitignore { excluded: Vec<String> },
    /// `rg`, which respects `.gitignore` unless `-u` / `--no-ignore` is passed.
    Ripgrep { no_ignore: bool, excluded: Vec<String> },
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct IgnoredScan {
    pub(super) directories: Vec<String>,
    pub(super) tool: ScanTool,
}

pub(super) fn scan_tool_for(name: &str) -> ScanTool {
    match name {
        "rg" => ScanTool::Ripgrep,
        "grep" | "egrep" | "fgrep" => ScanTool::Grep,
        "find" => ScanTool::Find,
        _ => ScanTool::Other,
    }
}

fn expand_brace_alternatives(pattern: &str) -> Vec<String> {
    if let Some(open) = pattern.find('{') {
        if let Some(close_rel) = pattern[open + 1..].find('}') {
            let close = open + 1 + close_rel;
            let prefix = &pattern[..open];
            let suffix = &pattern[close + 1..];
            return pattern[open + 1..close]
                .split(',')
                .map(|part| format!("{prefix}{part}{suffix}"))
                .collect();
        }
    }
    vec![pattern.to_owned()]
}

/// Normalize one directory name from an exclusion rule. Paths with more than
/// one component are ignored by design: a rule such as `!src/artifacts/**`
/// must not authorize skipping the root-level `artifacts` directory.
fn normalize_excluded_dir(raw: &str) -> Option<String> {
    let mut value = raw.trim().trim_matches(['"', '\'']).replace('\\', "/");
    while let Some(stripped) = value.strip_prefix("./") {
        value = stripped.to_owned();
    }
    let mut trimmed = value.trim_start_matches('/').trim_end_matches('/');
    if let Some(stripped) = trimmed.strip_suffix("/**") {
        trimmed = stripped;
    }
    if let Some(stripped) = trimmed.strip_suffix("/*") {
        trimmed = stripped;
    }
    let trimmed = trimmed.trim_matches('/');
    if trimmed.is_empty() || trimmed.contains('/') {
        return None;
    }
    Some(trimmed.to_owned())
}

pub(super) fn record_rg_glob(raw: &str, out: &mut Vec<String>) {
    let pattern = raw.trim().trim_matches(['"', '\'']);
    let Some(negated) = pattern.strip_prefix('!') else { return; };
    for item in expand_brace_alternatives(negated) {
        if let Some(dir) = normalize_excluded_dir(&item) {
            if !out.iter().any(|existing| existing.eq_ignore_ascii_case(&dir)) {
                out.push(dir);
            }
        }
    }
}

pub(super) fn record_grep_exclude_dir(raw: &str, out: &mut Vec<String>) {
    let cleaned = raw.trim().trim_matches(['"', '\'']);
    let (braced, body) = match cleaned.strip_prefix('{').and_then(|rest| rest.strip_suffix('}')) {
        Some(body) => (true, body),
        None => (false, cleaned),
    };
    let parts: Vec<&str> = if braced { body.split(',').collect() } else { vec![body] };
    for part in parts {
        let part = part.trim().trim_matches(['"', '\'']);
        let part = part.trim_start_matches("./").trim_start_matches('/').trim_end_matches('/');
        if part.is_empty() || part.contains('/') {
            continue;
        }
        if !out.iter().any(|existing| existing.eq_ignore_ascii_case(part)) {
            out.push(part.to_owned());
        }
    }
}

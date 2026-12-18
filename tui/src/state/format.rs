use super::ToolCardItem;
use ratatui::text::Span;
use std::collections::BTreeMap;

pub fn summarize_tool_group(tools: &[ToolCardItem]) -> (String, u64, bool, bool) {
    summarize_tool_counts(tools.iter())
}

/// The same summary over any sequence of tool cards, so a folded process group can tally the
/// tools of several groups without cloning them.
pub fn summarize_tool_counts<'a>(
    tools: impl IntoIterator<Item = &'a ToolCardItem>,
) -> (String, u64, bool, bool) {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut total_ms = 0u64;
    let mut has_fail = false;
    let mut pass_count = 0usize;
    // What the group actually did, in the order it did it: the collapsed row is the only thing a
    // reader sees, so file names and the last verification beat a bare tally of tool names.
    let mut edited: Vec<String> = Vec::new();
    let mut last_valid: Option<&str> = None;
    for t in tools {
        *counts.entry(t.tool.as_str()).or_insert(0) += 1;
        total_ms = total_ms.saturating_add(t.duration_ms);
        if t.status == "fail" {
            has_fail = true;
        } else if t.status == "pass" {
            pass_count += 1;
        }
        if matches!(t.tool.as_str(), "edit" | "write") {
            if let Some(name) = file_basename(&t.target) {
                if !edited.contains(&name) {
                    edited.push(name);
                }
            }
        }
        if t.tool == "valid" {
            last_valid = Some(t.status.as_str());
        }
    }
    let mut parts = Vec::new();
    if !edited.is_empty() {
        let shown: Vec<String> = edited.iter().take(3).cloned().collect();
        let mut label = format!("edited {}", shown.join(", "));
        if edited.len() > shown.len() {
            label.push_str(&format!(" +{}", edited.len() - shown.len()));
        }
        parts.push(label);
    } else if let Some(&reads) = counts.get("read") {
        parts.push(format!("{reads} read"));
    }
    if let Some(&execs) = counts.get("exec") {
        parts.push(format!("{execs} exec"));
    }
    if let Some(status) = last_valid {
        parts.push(format!(
            "valid {}",
            if status == "fail" { "FAIL" } else { "PASS" }
        ));
    }
    if parts.is_empty() {
        // A group of only rollbacks (or anything unrecognised) still needs a label.
        for key in ["read", "edit", "write", "exec", "valid", "rb"] {
            if let Some(&n) = counts.get(key) {
                parts.push(format!("{n} {key}"));
            }
        }
    }
    (parts.join(" · "), total_ms, has_fail, !has_fail && pass_count > 0)
}

/// Last path segment of a tool target, so a long path does not crowd the collapsed row out.
fn file_basename(target: &str) -> Option<String> {
    let name = target.rsplit(['/', '\\']).next().unwrap_or(target).trim();
    (!name.is_empty()).then(|| name.to_owned())
}

pub fn format_compact_tokens(n: u64) -> String {
    if n >= 100_000 {
        format!("{}K", (n + 500) / 1000)
    } else if n >= 1_000 {
        let k = n as f64 / 1000.0;
        let s = format!("{k:.1}");
        format!("{}K", s.strip_suffix(".0").unwrap_or(&s))
    } else {
        n.to_string()
    }
}

pub(super) fn estimate_tokens(delta: &str) -> f64 {
    let mut est: f64 = 0.0;
    for ch in delta.chars() {
        if ch.is_ascii() {
            est += 0.25;
        } else {
            est += 0.7;
        }
    }
    est.max(0.25)
}

pub fn slice_by_display_cols(text: &str, col_start: usize, col_end: usize) -> String {
    if col_start >= col_end {
        return String::new();
    }
    let mut out = String::new();
    let mut col = 0usize;
    for ch in text.chars() {
        let mut buf = [0u8; 4];
        let encoded = ch.encode_utf8(&mut buf);
        let w = Span::raw(&*encoded).width().max(1);
        let ch_end = col + w;
        if ch_end > col_start && col < col_end {
            out.push(ch);
        }
        col = ch_end;
        if col >= col_end {
            break;
        }
    }
    out
}

pub(super) fn compact_path_label(path: &str) -> String {
    let norm = path.replace('\\', "/");
    let parts: Vec<&str> = norm.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() <= 2 {
        norm
    } else {
        format!("…/{}", parts[parts.len() - 1])
    }
}

pub(super) fn compact_cwd(cwd: &str) -> String {
    let norm = cwd.replace('\\', "/");
    let parts: Vec<&str> = norm.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() <= 2 {
        norm
    } else {
        format!("…/{}/{}", parts[parts.len() - 2], parts[parts.len() - 1])
    }
}

pub(super) fn short_tool_name(name: &str) -> &str {
    match name {
        "validate" => "valid",
        "rollback" => "rb",
        other => other,
    }
}

pub(super) fn extract_tool_target(name: &str, raw_args: &str) -> String {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw_args) else {
        return name.to_owned();
    };
    if let Some(p) = val["path"].as_str() {
        return p.to_owned();
    }
    if let Some(c) = val["check"].as_str() {
        return c.to_owned();
    }
    if let Some(cmd) = val["command"].as_str() {
        let short = cmd.lines().next().unwrap_or(cmd);
        return short.chars().take(36).collect();
    }
    if let Some(r) = val["result_ref"].as_str() {
        return r.to_owned();
    }
    if let Some(files) = val["files"].as_array() {
        return format!("{} files", files.len());
    }
    if let Some(paths) = val["paths"].as_array() {
        return format!("{} paths", paths.len());
    }
    name.to_owned()
}

pub(super) fn summarize_tool_call(
    name: &str,
    status: &str,
    delivery: Option<&str>,
    error_code: Option<&str>,
    response_bytes: usize,
) -> (String, String) {
    if status != "ok" {
        return (
            "fail".to_owned(),
            error_code.unwrap_or("ERR").to_owned(),
        );
    }
    if name == "validate" {
        return ("pass".to_owned(), "PASS".to_owned());
    }
    if delivery == Some("folded") {
        return ("folded".to_owned(), format!("folded {}B", response_bytes));
    }
    ("ok".to_owned(), format!("{}B", response_bytes))
}

use super::ToolCardItem;
use ratatui::text::Span;
use std::collections::BTreeMap;

pub fn summarize_tool_group(tools: &[ToolCardItem]) -> (String, u64, bool, bool) {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut total_ms = 0u64;
    let mut has_fail = false;
    let mut pass_count = 0usize;
    for t in tools {
        *counts.entry(t.tool.as_str()).or_insert(0) += 1;
        total_ms = total_ms.saturating_add(t.duration_ms);
        if t.status == "fail" {
            has_fail = true;
        } else if t.status == "pass" {
            pass_count += 1;
        }
    }
    let mut parts = Vec::new();
    for key in ["read", "edit", "write", "exec", "valid", "rb"] {
        if let Some(&n) = counts.get(key) {
            if key == "valid" {
                if has_fail {
                    parts.push(format!("{n} valid FAIL"));
                } else if pass_count > 0 {
                    parts.push(format!("{n} valid PASS"));
                } else {
                    parts.push(format!("{n} valid"));
                }
            } else {
                parts.push(format!("{n} {key}"));
            }
        }
    }
    (parts.join(" · "), total_ms, has_fail, !has_fail && pass_count > 0)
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


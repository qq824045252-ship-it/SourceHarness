use super::ToolCardItem;
use ratatui::text::Span;
use std::collections::BTreeMap;

/// A compact, display-oriented tally of one or more tool calls.
///
/// The renderer keeps the total and each tool kind neutral, and paints only the actual
/// failure count in red so a partial failure can never be mistaken for a failed group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolGroupSummary {
    pub total: usize,
    pub counts: Vec<(String, usize)>,
    pub total_ms: u64,
    pub fail_count: usize,
    pub pass_count: usize,
    pub preview: Option<String>,
}

impl ToolGroupSummary {
    pub fn has_fail(&self) -> bool {
        self.fail_count > 0
    }

    pub fn all_pass(&self) -> bool {
        self.fail_count == 0 && self.pass_count > 0
    }

    /// Collapsed label: a single tool kind is named once, mixed kinds keep the total first.
    pub fn label(&self) -> String {
        if self.total == 0 {
            return "0 tools".to_owned();
        }
        if self.counts.len() == 1 {
            let (kind, count) = &self.counts[0];
            return format!("{count} {kind}");
        }
        let kinds: Vec<String> = self
            .counts
            .iter()
            .map(|(kind, count)| format!("{count} {kind}"))
            .collect();
        format!("{} tool calls · {}", self.total, kinds.join(" · "))
    }
}

pub fn summarize_tool_group(tools: &[ToolCardItem]) -> ToolGroupSummary {
    summarize_tool_counts(tools.iter())
}

/// The same summary over any sequence of tool cards, so a folded process group can tally the
/// tools of several groups without cloning them.
pub fn summarize_tool_counts<'a>(
    tools: impl IntoIterator<Item = &'a ToolCardItem>,
) -> ToolGroupSummary {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    let mut total = 0usize;
    let mut total_ms = 0u64;
    let mut fail_count = 0usize;
    let mut pass_count = 0usize;
    let mut edited: Vec<String> = Vec::new();
    let mut fail_preview: Option<String> = None;
    let mut first_target: Option<String> = None;
    for t in tools {
        total += 1;
        *counts.entry(t.tool.as_str()).or_insert(0) += 1;
        total_ms = total_ms.saturating_add(t.duration_ms);
        if t.status == "fail" {
            fail_count += 1;
            if fail_preview.is_none() {
                let target = t.target.trim();
                let summary = t.summary.trim();
                fail_preview = Some(if target.is_empty() {
                    summary.to_owned()
                } else if summary.is_empty() {
                    target.to_owned()
                } else {
                    format!("{target} · {summary}")
                });
            }
        } else if matches!(t.status.as_str(), "pass" | "ok" | "folded") {
            pass_count += 1;
        }
        if matches!(t.tool.as_str(), "edit" | "write") {
            if let Some(name) = file_basename(&t.target) {
                if !edited.contains(&name) {
                    edited.push(name);
                }
            }
        }
        if first_target.is_none() {
            let target = t.target.trim();
            if !target.is_empty() {
                first_target = Some(target.to_owned());
            }
        }
    }
    let preview = if let Some(fail) = fail_preview {
        Some(fail)
    } else if !edited.is_empty() {
        let shown: Vec<String> = edited.iter().take(3).cloned().collect();
        let mut label = shown.join(", ");
        if edited.len() > shown.len() {
            label.push_str(&format!(" +{}", edited.len() - shown.len()));
        }
        Some(label)
    } else {
        first_target
    };
    let counts = counts
        .into_iter()
        .map(|(kind, count)| (kind.to_owned(), count))
        .collect();
    ToolGroupSummary {
        total,
        counts,
        total_ms,
        fail_count,
        pass_count,
        preview,
    }
}

/// Last path segment of a tool target, so a long path does not crowd the collapsed row out.
fn file_basename(target: &str) -> Option<String> {
    let name = target.rsplit(['/', '\\']).next().unwrap_or(target).trim();
    (!name.is_empty()).then(|| name.to_owned())
}

/// One duration format for every timer in the TUI:
/// `<1s` is milliseconds, `<60s` is tenths of a second, and longer spans become `XmYs`.
pub fn format_duration_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1_000.0)
    } else {
        let secs = ms / 1_000;
        format!("{}m{}s", secs / 60, secs % 60)
    }
}

pub fn format_duration_secs(secs: f64) -> String {
    format_duration_ms((secs.max(0.0) * 1_000.0).round() as u64)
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

/// Truncates `text` to at most `max_w` display columns, appending `…` when shortened.
pub fn truncate_to_display_width(text: &str, max_w: usize) -> String {
    if Span::raw(text).width() <= max_w {
        return text.to_owned();
    }
    if max_w == 0 {
        return String::new();
    }
    let budget = max_w.saturating_sub(1);
    let mut out = String::new();
    let mut w = 0usize;
    for ch in text.chars() {
        let mut buf = [0u8; 4];
        let encoded = ch.encode_utf8(&mut buf);
        let cw = Span::raw(&*encoded).width().max(1);
        if w + cw > budget {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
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
    name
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
        return truncate_to_display_width(short, 36);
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
    _name: &str,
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
    if delivery == Some("folded") {
        return ("folded".to_owned(), format!("folded {}B", response_bytes));
    }
    ("ok".to_owned(), format!("{}B", response_bytes))
}

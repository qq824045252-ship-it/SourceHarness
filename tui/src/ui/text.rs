use crate::state::{HitTarget, TextSelection};
use super::{FG_PRIMARY, EMERALD, CYAN, SKY, BG_SELECT, FG_SELECT};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

pub(super) fn clip_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

pub(super) fn fit_display_width(text: &str, max_w: usize) -> String {
    if Span::raw(text).width() <= max_w {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut w = 0usize;
    let budget = max_w.saturating_sub(1);
    for ch in text.chars() {
        let cw = Span::raw(ch.to_string()).width().max(1);
        if w + cw > budget {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

pub(super) fn wrap_plain_to_width(text: &str, max_w: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let mut cur = String::new();
    let mut w = 0usize;
    for ch in text.chars() {
        if ch == '\n' {
            rows.push(std::mem::take(&mut cur));
            w = 0;
            continue;
        }
        let cw = Span::raw(ch.to_string()).width().max(1);
        if w + cw > max_w && !cur.is_empty() {
            rows.push(std::mem::take(&mut cur));
            w = 0;
        }
        cur.push(ch);
        w += cw;
    }
    if !cur.is_empty() || rows.is_empty() {
        rows.push(cur);
    }
    rows
}

pub(super) fn render_markdown_lines(text: &str, streaming: bool) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let mut in_code = false;
    let raw_lines: Vec<&str> = text.lines().collect();
    let total = raw_lines.len();

    for (idx, line) in raw_lines.iter().enumerate() {
        let is_last = idx + 1 == total;
        if line.trim_start().starts_with("```") {
            in_code = !in_code;
            continue;
        }
        let mut spans: Vec<Span<'static>> = if in_code {
            vec![Span::styled(format!("   {line}"), Style::default().fg(CYAN))]
        } else if let Some(h) = line.strip_prefix("### ") {
            vec![Span::styled(
                format!(" {h}"),
                Style::default().fg(FG_PRIMARY).add_modifier(Modifier::BOLD),
            )]
        } else if let Some(h) = line.strip_prefix("## ") {
            vec![Span::styled(
                format!(" {h}"),
                Style::default().fg(EMERALD).add_modifier(Modifier::BOLD),
            )]
        } else if let Some(h) = line.strip_prefix("# ") {
            vec![Span::styled(
                format!(" {h}"),
                Style::default().fg(EMERALD).add_modifier(Modifier::BOLD),
            )]
        } else if let Some(rest) = line.strip_prefix("- ") {
            let mut v = vec![Span::styled("  • ", Style::default().fg(EMERALD))];
            v.extend(parse_inline_spans(rest));
            v
        } else {
            let mut v = vec![Span::raw(" ")];
            v.extend(parse_inline_spans(line));
            v
        };
        if streaming && is_last {
            spans.push(Span::styled("▌", Style::default().fg(EMERALD)));
        }
        out.push(Line::from(spans));
    }
    if out.is_empty() && streaming {
        out.push(Line::from(vec![
            Span::raw(" "),
            Span::styled("▌", Style::default().fg(EMERALD)),
        ]));
    }
    out
}

pub(super) fn parse_inline_spans(text: &str) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        let next_code = rest.find('`');
        let next_bold = rest.find("**");
        let code_first = match (next_code, next_bold) {
            (Some(c), Some(b)) => c < b,
            (Some(_), None) => true,
            _ => false,
        };
        if code_first {
            let c = next_code.unwrap_or(0);
            if c > 0 {
                spans.push(Span::styled(rest[..c].to_owned(), Style::default().fg(FG_PRIMARY)));
            }
            let after = &rest[c + 1..];
            if let Some(end) = after.find('`') {
                spans.push(Span::styled(after[..end].to_owned(), Style::default().fg(SKY)));
                rest = &after[end + 1..];
            } else {
                spans.push(Span::styled(rest[c..].to_owned(), Style::default().fg(FG_PRIMARY)));
                break;
            }
        } else if let Some(b) = next_bold {
            if b > 0 {
                spans.push(Span::styled(rest[..b].to_owned(), Style::default().fg(FG_PRIMARY)));
            }
            let after = &rest[b + 2..];
            if let Some(end) = after.find("**") {
                spans.push(Span::styled(
                    after[..end].to_owned(),
                    Style::default().fg(FG_PRIMARY).add_modifier(Modifier::BOLD),
                ));
                rest = &after[end + 2..];
            } else {
                spans.push(Span::styled(rest[b..].to_owned(), Style::default().fg(FG_PRIMARY)));
                break;
            }
        } else {
            spans.push(Span::styled(rest.to_owned(), Style::default().fg(FG_PRIMARY)));
            break;
        }
    }
    spans
}

pub(super) fn line_plain_text(line: &Line<'_>) -> String {
    let mut out = String::new();
    for span in &line.spans {
        out.push_str(span.content.as_ref());
    }
    out
}

/// Projects a document-space selection onto the visible page that starts at `view_start`.
/// Rows outside the viewport are simply skipped, so the selection survives scrolling.
pub(super) fn apply_selection_highlight(
    page: &mut [Line<'static>],
    sel: TextSelection,
    view_start: usize,
) {
    if page.is_empty() {
        return;
    }
    let ((c0, r0), (c1, r1)) = sel.normalized();
    let view_end = view_start + page.len() - 1;
    if r1 < view_start || r0 > view_end {
        return;
    }
    let first_doc = r0.max(view_start);
    let last_doc = r1.min(view_end);
    let sel_style = Style::default().bg(BG_SELECT).fg(FG_SELECT);

    for doc_row in first_doc..=last_doc {
        let line = &mut page[doc_row - view_start];
        let col_start = if doc_row == r0 { c0 as usize } else { 0 };
        let col_end = if doc_row == r1 { c1 as usize } else { usize::MAX };
        if col_start >= col_end {
            continue;
        }
        let mut new_spans: Vec<Span<'static>> = Vec::new();
        let mut col = 0usize;
        for span in std::mem::take(&mut line.spans) {
            let base_style = span.style;
            let mut buf_str = String::new();
            let mut buf_selected = false;
            for ch in span.content.chars() {
                let mut enc = [0u8; 4];
                let s = ch.encode_utf8(&mut enc);
                let w = Span::raw(&*s).width().max(1);
                let ch_end = col + w;
                let is_sel = ch_end > col_start && col < col_end;
                if !buf_str.is_empty() && is_sel != buf_selected {
                    let st = if buf_selected { sel_style } else { base_style };
                    new_spans.push(Span::styled(std::mem::take(&mut buf_str), st));
                }
                buf_selected = is_sel;
                buf_str.push(ch);
                col = ch_end;
            }
            if !buf_str.is_empty() {
                let st = if buf_selected { sel_style } else { base_style };
                new_spans.push(Span::styled(buf_str, st));
            }
        }
        line.spans = new_spans;
    }
}

pub(super) fn wrap_tagged_lines_exact(
    lines: Vec<(Line<'static>, Option<HitTarget>)>,
    width: u16,
) -> Vec<(Line<'static>, Option<HitTarget>)> {
    let mut out = Vec::with_capacity(lines.len());
    for (line, hit) in lines {
        for wrapped in wrap_lines_exact(vec![line], width) {
            out.push((wrapped, hit));
        }
    }
    out
}

pub(super) fn wrap_lines_exact(lines: Vec<Line<'static>>, width: u16) -> Vec<Line<'static>> {
    let max_w = width.max(1) as usize;
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        if line.spans.is_empty() {
            out.push(Line::raw(""));
            continue;
        }
        let mut cur_spans: Vec<Span<'static>> = Vec::new();
        let mut cur_w = 0usize;
        let mut emitted = false;
        for span in line.spans {
            let style = span.style;
            let mut chunk = String::new();
            for ch in span.content.chars() {
                let mut buf = [0u8; 4];
                let encoded = ch.encode_utf8(&mut buf);
                let ch_w = Span::raw(&*encoded).width().max(1);
                if cur_w + ch_w > max_w && (cur_w > 0 || !chunk.is_empty()) {
                    if !chunk.is_empty() {
                        cur_spans.push(Span::styled(std::mem::take(&mut chunk), style));
                    }
                    out.push(Line::from(std::mem::take(&mut cur_spans)));
                    cur_w = 0;
                    emitted = true;
                }
                chunk.push(ch);
                cur_w += ch_w;
            }
            if !chunk.is_empty() {
                cur_spans.push(Span::styled(chunk, style));
            }
        }
        if !cur_spans.is_empty() || !emitted {
            out.push(Line::from(cur_spans));
        }
    }
    out
}

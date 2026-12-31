use crate::state::TextSelection;
use super::{
    AMBER, BG_SELECT, BORDER_SUBTLE, CYAN, EMERALD, FG_DIM, FG_MUTED, FG_PRIMARY, FG_SELECT, ROSE,
    SKY,
};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

/// Added and removed lines in a diff get a tinted band, dark enough to sit under body text.
pub(super) const DIFF_ADD_BG: Color = Color::Rgb(16, 42, 32);
pub(super) const DIFF_DEL_BG: Color = Color::Rgb(46, 20, 26);

pub(super) fn fit_display_width(text: &str, max_w: usize) -> String {
    if Span::raw(text).width() <= max_w {
        return text.to_owned();
    }
    if max_w == 0 {
        return String::new();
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TableAlign {
    Left,
    Center,
    Right,
}

/// Header cells, column alignments, body rows, and the index of the first line after the block.
type ParsedTable = (Vec<String>, Vec<TableAlign>, Vec<Vec<String>>, usize);

pub(super) fn render_markdown_lines(
    text: &str,
    streaming: bool,
    max_w: usize,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let mut in_code = false;
    // Only fences that carry an info string get the bracket lines, so plain ``` blocks keep
    // the flat look they had before.
    let mut fence_labeled = false;
    // Info string of the open fence, which picks the highlighter for the lines inside it.
    let mut code_lang = String::new();
    let raw_lines: Vec<&str> = text.lines().collect();
    let total = raw_lines.len();
    let mut idx = 0usize;

    while idx < total {
        let line = raw_lines[idx];
        if line.trim_start().starts_with("```") {
            let info = line.trim_start().trim_start_matches("```").trim();
            let mut spans: Vec<Span<'static>> = Vec::new();
            if in_code {
                in_code = false;
                if fence_labeled {
                    fence_labeled = false;
                    spans.push(Span::styled("   ╰─", Style::default().fg(BORDER_SUBTLE)));
                }
            } else {
                in_code = true;
                code_lang = info.to_ascii_lowercase();
                if !info.is_empty() {
                    fence_labeled = true;
                    spans.push(Span::styled("   ╭─ ", Style::default().fg(BORDER_SUBTLE)));
                    spans.push(Span::styled(info.to_owned(), Style::default().fg(FG_MUTED)));
                }
            }
            // A fence that ends the buffer would otherwise swallow the streaming caret.
            if streaming && idx + 1 == total {
                if spans.is_empty() {
                    out.push(Line::from(vec![
                        Span::raw(" "),
                        Span::styled("▌", Style::default().fg(EMERALD)),
                    ]));
                } else {
                    spans.push(Span::styled("▌", Style::default().fg(EMERALD)));
                }
            }
            if !spans.is_empty() {
                out.push(Line::from(spans));
            }
            idx += 1;
            continue;
        }

        // 仅在非代码块中识别 GFM 表格：必须看到完整分隔行才切表格，避免流式首行闪烁
        if !in_code && idx + 1 < total {
            if let Some((headers, aligns, rows, next_idx)) = parse_table_block(&raw_lines, idx) {
                let is_at_end = next_idx == total;
                out.extend(render_table_block(&headers, &aligns, &rows, max_w));
                if streaming && is_at_end {
                    out.push(Line::from(vec![
                        Span::raw(" "),
                        Span::styled("▌", Style::default().fg(EMERALD)),
                    ]));
                }
                idx = next_idx;
                continue;
            }
        }

        let is_last = idx + 1 == total;
        let trimmed = line.trim();
        let mut spans: Vec<Span<'static>> = if in_code {
            if is_diff_lang(&code_lang) {
                diff_line_spans(line)
            } else {
                let mut v = vec![Span::raw("   ")];
                v.extend(highlight_code_line(line, &code_lang));
                v
            }
        } else if is_horizontal_rule(trimmed) {
            let rule_w = max_w.saturating_sub(2).max(3);
            vec![Span::styled(
                format!(" {}", "─".repeat(rule_w)),
                Style::default().fg(BORDER_SUBTLE),
            )]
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
        } else if let Some(quote) = line.strip_prefix("> ") {
            let mut v = vec![Span::styled("  │ ", Style::default().fg(BORDER_SUBTLE))];
            v.extend(parse_inline_spans(quote));
            v
        } else if let Some(rest) = line.strip_prefix("- ") {
            let mut v = vec![Span::styled("  • ", Style::default().fg(EMERALD))];
            v.extend(parse_inline_spans(rest));
            v
        } else if let Some((marker, rest)) = split_ordered_item(line) {
            let mut v = vec![Span::styled(format!(" {marker} "), Style::default().fg(EMERALD))];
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
        idx += 1;
    }

    if out.is_empty() && streaming {
        out.push(Line::from(vec![
            Span::raw(" "),
            Span::styled("▌", Style::default().fg(EMERALD)),
        ]));
    }
    out
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    trimmed.len() >= 3
        && (trimmed.chars().all(|c| c == '-' || c == ' ') && trimmed.contains("---")
            || trimmed.chars().all(|c| c == '*' || c == ' ') && trimmed.contains("***"))
}

/// Keywords tinted in the light highlighter below. A fence without a language is left alone, so
/// this list never has to cover every language: it only needs to make C-like code readable.
const CODE_KEYWORDS: [&str; 30] = [
    "fn", "let", "mut", "pub", "struct", "enum", "impl", "match", "if", "else", "return", "async",
    "await", "func", "type", "import", "const", "def", "use", "mod", "trait", "for", "while",
    "loop", "in", "where", "var", "class", "static", "self",
];

fn is_diff_lang(lang: &str) -> bool {
    lang.starts_with("diff") || lang.starts_with("patch")
}

/// Comment marker for the fence's language family, empty for a fence with no language.
fn comment_marker(lang: &str) -> &'static str {
    if lang.is_empty() {
        ""
    } else if lang.starts_with("py")
        || lang.starts_with("sh")
        || lang.starts_with("bash")
        || lang.starts_with("toml")
        || lang.starts_with("yaml")
        || lang.starts_with("yml")
        || lang.starts_with("rb")
        || lang.starts_with("ini")
        || lang.starts_with("conf")
    {
        "#"
    } else if lang.starts_with("sql") || lang.starts_with("lua") {
        "--"
    } else {
        "//"
    }
}

/// End byte of a string literal starting at `rest[0]`, or the whole slice when it is unterminated.
fn string_literal_end(rest: &str, quote: char) -> usize {
    let mut chars = rest.char_indices();
    chars.next();
    let mut escaped = false;
    for (idx, ch) in chars {
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == quote {
            return idx + ch.len_utf8();
        }
    }
    rest.len()
}

fn is_code_keyword(word: &str) -> bool {
    CODE_KEYWORDS.contains(&word)
}

/// Splits one line of fenced code into tinted spans without touching the text itself.
///
/// The scan is deliberately shallow - comments, strings, numbers and a keyword list - because a
/// real parser would cost far more than this tint is worth. Every branch slices the line at a
/// char boundary and pushes that slice verbatim, so the spans always concatenate back to the
/// original line and wrapping plus the streaming caret keep working.
fn highlight_code_line(line: &str, lang: &str) -> Vec<Span<'static>> {
    let body = Style::default().fg(FG_PRIMARY);
    let comment = comment_marker(lang);
    if lang.is_empty() {
        return vec![Span::styled(line.to_owned(), body)];
    }
    let mut out = Vec::new();
    let mut rest = line;
    while !rest.is_empty() {
        if !comment.is_empty() && rest.starts_with(comment) {
            out.push(Span::styled(rest.to_owned(), Style::default().fg(FG_DIM)));
            break;
        }
        let ch = rest.chars().next().unwrap_or(' ');
        if ch == '"' || ch == '\'' {
            let end = string_literal_end(rest, ch);
            out.push(Span::styled(rest[..end].to_owned(), Style::default().fg(AMBER)));
            rest = &rest[end..];
            continue;
        }
        if ch.is_ascii_digit() {
            let end = rest
                .char_indices()
                .take_while(|(i, c)| *i == 0 || c.is_ascii_digit() || *c == '.' || *c == '_')
                .map(|(i, c)| i + c.len_utf8())
                .last()
                .unwrap_or(0);
            out.push(Span::styled(rest[..end].to_owned(), Style::default().fg(CYAN)));
            rest = &rest[end..];
            continue;
        }
        if ch.is_alphabetic() || ch == '_' {
            let end = rest
                .char_indices()
                .take_while(|(i, c)| *i == 0 || c.is_alphanumeric() || *c == '_')
                .map(|(i, c)| i + c.len_utf8())
                .last()
                .unwrap_or(0);
            let word = &rest[..end];
            let style = if is_code_keyword(word) {
                Style::default().fg(SKY)
            } else {
                body
            };
            out.push(Span::styled(word.to_owned(), style));
            rest = &rest[end..];
            continue;
        }
        // Punctuation and spaces: group the run so a line does not explode into single spans.
        let mut end = ch.len_utf8();
        while end < rest.len() {
            let next = rest[end..].chars().next().unwrap_or(' ');
            if next == '"'
                || next == '\''
                || next.is_alphanumeric()
                || next == '_'
                || (!comment.is_empty() && rest[end..].starts_with(comment))
            {
                break;
            }
            end += next.len_utf8();
        }
        out.push(Span::styled(rest[..end].to_owned(), body));
        rest = &rest[end..];
    }
    out
}

/// One line of a diff block: file headers, hunk headers, and the added/removed bands.
fn diff_line_spans(line: &str) -> Vec<Span<'static>> {
    let style = if line.starts_with("+++") || line.starts_with("---") {
        Style::default().fg(FG_MUTED).add_modifier(Modifier::BOLD)
    } else if line.starts_with("@@") {
        Style::default().fg(CYAN)
    } else if line.starts_with('+') {
        Style::default().fg(EMERALD).bg(DIFF_ADD_BG)
    } else if line.starts_with('-') {
        Style::default().fg(ROSE).bg(DIFF_DEL_BG)
    } else {
        Style::default().fg(FG_PRIMARY)
    };
    vec![Span::styled(format!("   {line}"), style)]
}

/// `1. text` or `12) text` becomes (`" 1."`, `"text"`).
///
/// The marker number is right-aligned to two digits so items 1-9 and 10+ start their text in the
/// same column, and at most two digits are accepted so a line like `2026. 年度总结` stays prose.
fn split_ordered_item(line: &str) -> Option<(String, &str)> {
    let digits = line.len() - line.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    if !(1..=2).contains(&digits) {
        return None;
    }
    let rest = &line[digits..];
    let body = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") "))?;
    Some((format!("{:>2}.", &line[..digits]), body))
}

fn split_table_row(line: &str) -> Vec<String> {
    let mut s = line.trim();
    if let Some(rest) = s.strip_prefix('|') {
        s = rest;
    }
    if s.ends_with('|') && !s.ends_with(r"\|") {
        s = &s[..s.len() - 1];
    }

    let mut cells = Vec::new();
    let mut cur = String::new();
    let mut escaped = false;
    for ch in s.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if ch == '|' {
            cells.push(cur.trim().to_owned());
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    if escaped {
        cur.push('\\');
    }
    cells.push(cur.trim().to_owned());
    cells
}

fn parse_delimiter_row(line: &str) -> Option<Vec<TableAlign>> {
    if !line.contains('|') {
        return None;
    }
    let cells = split_table_row(line);
    if cells.is_empty() {
        return None;
    }
    let mut aligns = Vec::with_capacity(cells.len());
    for cell in cells {
        let c = cell.trim();
        if c.is_empty() || !c.contains('-') {
            return None;
        }
        let left = c.starts_with(':');
        let right = c.ends_with(':');
        let inner = c.trim_start_matches(':').trim_end_matches(':');
        if inner.is_empty() || !inner.chars().all(|ch| ch == '-') {
            return None;
        }
        aligns.push(match (left, right) {
            (true, true) => TableAlign::Center,
            (false, true) => TableAlign::Right,
            _ => TableAlign::Left,
        });
    }
    Some(aligns)
}

fn parse_table_block(
    lines: &[&str],
    start: usize,
) -> Option<ParsedTable> {
    let header_line = lines[start];
    if !header_line.contains('|') {
        return None;
    }
    let aligns = parse_delimiter_row(lines[start + 1])?;
    let mut headers = split_table_row(header_line);
    let ncols = headers.len().max(aligns.len());
    if ncols == 0 {
        return None;
    }
    headers.resize(ncols, String::new());
    let mut norm_aligns = aligns;
    norm_aligns.resize(ncols, TableAlign::Left);

    let mut rows = Vec::new();
    let mut idx = start + 2;
    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with("```") || !line.contains('|') {
            break;
        }
        let mut cells = split_table_row(line);
        cells.resize(ncols, String::new());
        rows.push(cells);
        idx += 1;
    }
    Some((headers, norm_aligns, rows, idx))
}

fn spans_display_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| Span::raw(s.content.as_ref()).width()).sum()
}

fn wrap_spans_to_width(spans: Vec<Span<'static>>, max_w: usize) -> Vec<Vec<Span<'static>>> {
    let chars = chars_from_spans(&spans);
    if chars.is_empty() {
        return vec![Vec::new()];
    }
    wrap_styled_chars(chars, max_w.max(1))
        .into_iter()
        .map(|row| {
            let mut out = Vec::new();
            for atom in &row {
                out.extend(atom_to_spans(atom));
            }
            out
        })
        .collect()
}

/// 优先压缩最宽的列，保留短列（如状态/耗时/数字列）不被误伤。
fn allocate_column_widths(natural: &[usize], budget: usize) -> Vec<usize> {
    let mut widths = natural.to_vec();
    while widths.iter().sum::<usize>() > budget {
        let candidate = widths
            .iter()
            .enumerate()
            .filter(|&(_, &w)| w > 4)
            .max_by_key(|&(_, &w)| w)
            .or_else(|| {
                widths
                    .iter()
                    .enumerate()
                    .filter(|&(_, &w)| w > 1)
                    .max_by_key(|&(_, &w)| w)
            });
        match candidate {
            Some((i, _)) => widths[i] -= 1,
            None => break,
        }
    }
    widths
}

fn render_table_block(
    headers: &[String],
    aligns: &[TableAlign],
    rows: &[Vec<String>],
    max_w: usize,
) -> Vec<Line<'static>> {
    let ncols = headers.len();
    if ncols == 0 {
        return Vec::new();
    }
    // 左侧保留 1 格缩进；每列占 " cell " + 边框，总边框开销为 3 * ncols + 1
    let table_budget = max_w.saturating_sub(1);
    let overhead = 3 * ncols + 1;
    let min_col_w = 4usize;

    // 极端窄屏自动降级为键值对卡片，避免表格挤烂
    if table_budget < overhead + ncols * min_col_w {
        return render_narrow_table(headers, rows, max_w);
    }

    let header_spans: Vec<Vec<Span<'static>>> = headers
        .iter()
        .map(|h| {
            parse_inline_spans(h)
                .into_iter()
                .map(|s| Span::styled(s.content.into_owned(), s.style.add_modifier(Modifier::BOLD)))
                .collect()
        })
        .collect();

    let body_spans: Vec<Vec<Vec<Span<'static>>>> = rows
        .iter()
        .map(|row| row.iter().map(|c| parse_inline_spans(c)).collect())
        .collect();

    let mut natural = vec![1usize; ncols];
    for (c, cell) in header_spans.iter().enumerate() {
        natural[c] = natural[c].max(spans_display_width(cell));
    }
    for row in &body_spans {
        for (c, cell) in row.iter().enumerate() {
            natural[c] = natural[c].max(spans_display_width(cell));
        }
    }

    let col_widths = allocate_column_widths(&natural, table_budget - overhead);
    let border_style = Style::default().fg(BORDER_SUBTLE);

    let make_border = |left: &str, mid: &str, right: &str| -> Line<'static> {
        let mut s = String::from(" ");
        s.push_str(left);
        for (i, &w) in col_widths.iter().enumerate() {
            if i > 0 {
                s.push_str(mid);
            }
            s.push_str(&"─".repeat(w + 2));
        }
        s.push_str(right);
        Line::from(Span::styled(s, border_style))
    };

    let emit_row = |out: &mut Vec<Line<'static>>, cells: &[Vec<Span<'static>>]| {
        let wrapped: Vec<Vec<Vec<Span<'static>>>> = cells
            .iter()
            .enumerate()
            .map(|(c, cell)| wrap_spans_to_width(cell.clone(), col_widths[c]))
            .collect();
        let height = wrapped.iter().map(|c| c.len()).max().unwrap_or(1);

        for r in 0..height {
            let mut spans: Vec<Span<'static>> = vec![
                Span::raw(" "),
                Span::styled("│", border_style),
            ];
            for c in 0..ncols {
                let col_w = col_widths[c];
                let cell_line = wrapped[c].get(r).cloned().unwrap_or_default();
                let line_w = spans_display_width(&cell_line);
                let pad = col_w.saturating_sub(line_w);
                let (pad_l, pad_r) = match aligns[c] {
                    TableAlign::Left => (0, pad),
                    TableAlign::Right => (pad, 0),
                    TableAlign::Center => (pad / 2, pad - pad / 2),
                };
                spans.push(Span::raw(" ".repeat(1 + pad_l)));
                spans.extend(cell_line);
                spans.push(Span::raw(" ".repeat(1 + pad_r)));
                spans.push(Span::styled("│", border_style));
            }
            out.push(Line::from(spans));
        }
    };

    let mut out = Vec::new();
    out.push(make_border("┌", "┬", "┐"));
    emit_row(&mut out, &header_spans);
    out.push(make_border("├", "┼", "┤"));
    for row in &body_spans {
        emit_row(&mut out, row);
    }
    out.push(make_border("└", "┴", "┘"));
    out
}

fn render_narrow_table(
    headers: &[String],
    rows: &[Vec<String>],
    max_w: usize,
) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let sep = "─".repeat(max_w.saturating_sub(3).clamp(4, 24));
    for (idx, row) in rows.iter().enumerate() {
        if idx > 0 {
            out.push(Line::from(Span::styled(
                format!("  {sep}"),
                Style::default().fg(BORDER_SUBTLE),
            )));
        }
        for (h, val) in headers.iter().zip(row.iter()) {
            let mut spans = vec![
                Span::raw("  "),
                Span::styled(
                    format!("{h}: "),
                    Style::default().fg(FG_MUTED).add_modifier(Modifier::BOLD),
                ),
            ];
            spans.extend(parse_inline_spans(val));
            out.push(Line::from(spans));
        }
    }
    out
}

pub(super) fn parse_inline_spans(text: &str) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    parse_inline_into(text, Style::default().fg(FG_PRIMARY), &mut spans);
    spans
}

/// Recursive inline parser so `**bold**` and `*italic*` can contain `` `code` `` (and the
/// other way round) while every span keeps the combined style.
fn parse_inline_into(text: &str, style: Style, out: &mut Vec<Span<'static>>) {
    let mut i = 0usize;
    let mut plain = String::new();
    let flush = |plain: &mut String, out: &mut Vec<Span<'static>>| {
        if !plain.is_empty() {
            out.push(Span::styled(std::mem::take(plain), style));
        }
    };
    while i < text.len() {
        let rest = &text[i..];
        if let Some(after_tick) = rest.strip_prefix('`') {
            if let Some(rel_end) = after_tick.find('`') {
                flush(&mut plain, out);
                let code = &after_tick[..rel_end];
                out.push(Span::styled(code.to_owned(), style.fg(SKY)));
                i += 1 + rel_end + 1;
                continue;
            }
            plain.push('`');
            i += 1;
            continue;
        }
        if rest.starts_with("**") || rest.starts_with("__") {
            let marker = &rest[..2];
            let body = &rest[2..];
            if let Some(rel_end) = find_closing_marker(body, marker) {
                flush(&mut plain, out);
                parse_inline_into(
                    &body[..rel_end],
                    style.add_modifier(Modifier::BOLD),
                    out,
                );
                i += 2 + rel_end + 2;
                continue;
            }
            plain.push_str(marker);
            i += 2;
            continue;
        }
        if rest.starts_with('*') || rest.starts_with('_') {
            let marker = rest.chars().next().unwrap_or('*');
            let marker_len = marker.len_utf8();
            let body = &rest[marker_len..];
            // Single underscore inside a word (`foo_bar`) is not emphasis.
            let prev_is_word = text[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric());
            let next_is_word = body.chars().next().is_some_and(|c| c.is_alphanumeric());
            let intra_word = marker == '_' && prev_is_word && next_is_word;
            if !intra_word {
                if let Some(rel_end) = find_closing_single(body, marker) {
                    flush(&mut plain, out);
                    parse_inline_into(
                        &body[..rel_end],
                        style.add_modifier(Modifier::ITALIC),
                        out,
                    );
                    i += marker_len + rel_end + marker.len_utf8();
                    continue;
                }
            }
            plain.push(marker);
            i += marker_len;
            continue;
        }
        let ch = rest.chars().next().unwrap_or(' ');
        plain.push(ch);
        i += ch.len_utf8();
    }
    flush(&mut plain, out);
}

/// Finds a closing inline marker while ignoring anything inside a backtick code span.
fn find_closing_marker(text: &str, marker: &str) -> Option<usize> {
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        if let Some(after_tick) = rest.strip_prefix('`') {
            if let Some(rel) = after_tick.find('`') {
                i += 1 + rel + 1;
                continue;
            }
            return None;
        }
        if rest.starts_with(marker) {
            return Some(i);
        }
        let ch = rest.chars().next()?;
        i += ch.len_utf8();
    }
    None
}

fn find_closing_single(text: &str, marker: char) -> Option<usize> {
    let mut i = 0usize;
    while i < text.len() {
        let rest = &text[i..];
        if let Some(after_tick) = rest.strip_prefix('`') {
            if let Some(rel) = after_tick.find('`') {
                i += 1 + rel + 1;
                continue;
            }
            return None;
        }
        let ch = rest.chars().next()?;
        if ch == marker {
            // Do not close on the first half of a double marker.
            if marker == '*' && rest.starts_with("**") {
                i += 2;
                continue;
            }
            if marker == '_' && rest.starts_with("__") {
                i += 2;
                continue;
            }
            return Some(i);
        }
        i += ch.len_utf8();
    }
    None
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

#[derive(Clone)]
struct StyledChar {
    ch: char,
    style: Style,
    width: usize,
}

#[derive(Clone)]
struct WrapAtom {
    chars: Vec<StyledChar>,
    width: usize,
    forbid_start: bool,
    forbid_end: bool,
}

fn char_width(ch: char) -> usize {
    let mut buf = [0u8; 4];
    let encoded = ch.encode_utf8(&mut buf);
    Span::raw(&*encoded).width().max(1)
}

fn is_closing_punct(ch: char) -> bool {
    matches!(
        ch,
        '。' | '，' | '、' | '；' | '：' | '！' | '？' | '）' | '》' | '】' | '」' | '』'
            | '〉' | '”' | '’' | '…' | ')' | ']' | '}'
    )
}

fn is_opening_punct(ch: char) -> bool {
    matches!(
        ch,
        '（' | '《' | '【' | '「' | '『' | '〈' | '“' | '‘' | '(' | '[' | '{'
    )
}

fn is_break_delimiter(ch: char) -> bool {
    matches!(ch, '/' | '\\' | '-')
}

fn chars_from_spans(spans: &[Span<'_>]) -> Vec<StyledChar> {
    let mut out = Vec::new();
    for span in spans {
        for ch in span.content.chars() {
            out.push(StyledChar {
                ch,
                style: span.style,
                width: char_width(ch),
            });
        }
    }
    out
}

/// Splits styled text into atomic pieces at sensible break opportunities: whitespace (kept with
/// the preceding word), CJK glyphs, ellipses, and runs ended by path-like delimiters.
fn tokenize_styled(chars: Vec<StyledChar>) -> Vec<WrapAtom> {
    let mut atoms: Vec<WrapAtom> = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let ch = chars[i].ch;
        if ch.is_whitespace() {
            let start = i;
            while i < chars.len() && chars[i].ch.is_whitespace() {
                i += 1;
            }
            let part = chars[start..i].to_vec();
            let w = part.iter().map(|c| c.width).sum();
            if let Some(last) = atoms.last_mut() {
                last.chars.extend(part);
                last.width += w;
            } else {
                atoms.push(WrapAtom {
                    chars: part,
                    width: w,
                    forbid_start: false,
                    forbid_end: false,
                });
            }
            continue;
        }
        if ch == '…' || (ch == '.' && chars.get(i + 1).is_some_and(|c| c.ch == '.')) {
            let start = i;
            while i < chars.len() && (chars[i].ch == '.' || chars[i].ch == '…') {
                i += 1;
            }
            let part = chars[start..i].to_vec();
            let w = part.iter().map(|c| c.width).sum();
            atoms.push(WrapAtom {
                chars: part,
                width: w,
                forbid_start: false,
                forbid_end: false,
            });
            continue;
        }
        if char_width(ch) >= 2 || is_closing_punct(ch) || is_opening_punct(ch) {
            let part = vec![chars[i].clone()];
            let w = part[0].width;
            atoms.push(WrapAtom {
                chars: part,
                width: w,
                forbid_start: is_closing_punct(ch),
                forbid_end: is_opening_punct(ch),
            });
            i += 1;
            continue;
        }
        // Latin word or path segment: break after `/`, `\` or `-`, never mid-word unless the
        // whole token is wider than the terminal even on a fresh row.
        let start = i;
        let mut saw_delim = false;
        while i < chars.len() {
            let c = chars[i].ch;
            if c.is_whitespace() || char_width(c) >= 2 || is_closing_punct(c) || is_opening_punct(c)
            {
                break;
            }
            if c == '.' && chars.get(i + 1).is_some_and(|next| next.ch == '.') {
                break;
            }
            if c == '…' {
                break;
            }
            i += 1;
            if is_break_delimiter(c) {
                saw_delim = true;
                break;
            }
        }
        if i == start {
            i += 1;
        }
        let part = chars[start..i].to_vec();
        let w = part.iter().map(|c| c.width).sum();
        let only_closing = !saw_delim
            && part.len() == 1
            && is_closing_punct(part[0].ch);
        atoms.push(WrapAtom {
            chars: part,
            width: w,
            forbid_start: only_closing,
            forbid_end: false,
        });
    }
    atoms
}

fn split_atom(atom: &WrapAtom, max_w: usize) -> Vec<WrapAtom> {
    let limit = max_w.max(1);
    let mut pieces = Vec::new();
    let mut cur: Vec<StyledChar> = Vec::new();
    let mut cur_w = 0usize;
    for ch in &atom.chars {
        if cur_w + ch.width > limit && !cur.is_empty() {
            pieces.push(WrapAtom {
                chars: std::mem::take(&mut cur),
                width: cur_w,
                forbid_start: false,
                forbid_end: false,
            });
            cur_w = 0;
        }
        cur.push(ch.clone());
        cur_w += ch.width;
    }
    if !cur.is_empty() {
        let mut last = WrapAtom {
            chars: cur,
            width: cur_w,
            forbid_start: false,
            forbid_end: atom.forbid_end,
        };
        if pieces.is_empty() {
            last.forbid_start = atom.forbid_start;
        }
        pieces.push(last);
    }
    pieces
}

fn atom_to_spans(atom: &WrapAtom) -> Vec<Span<'static>> {
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut chunk = String::new();
    let mut style = Style::default();
    for ch in &atom.chars {
        if !chunk.is_empty() && ch.style != style {
            spans.push(Span::styled(std::mem::take(&mut chunk), style));
        }
        style = ch.style;
        chunk.push(ch.ch);
    }
    if !chunk.is_empty() {
        spans.push(Span::styled(chunk, style));
    }
    spans
}

fn row_to_line(row: Vec<WrapAtom>) -> Line<'static> {
    let mut spans = Vec::new();
    for atom in &row {
        spans.extend(atom_to_spans(atom));
    }
    Line::from(spans)
}

fn wrap_styled_chars(chars: Vec<StyledChar>, max_w: usize) -> Vec<Vec<WrapAtom>> {
    let limit = max_w.max(1);
    let mut pieces: Vec<WrapAtom> = Vec::new();
    for atom in tokenize_styled(chars) {
        if atom.width > limit {
            pieces.extend(split_atom(&atom, limit));
        } else {
            pieces.push(atom);
        }
    }
    let mut rows: Vec<Vec<WrapAtom>> = Vec::new();
    let mut cur: Vec<WrapAtom> = Vec::new();
    let mut cur_w = 0usize;
    for atom in pieces {
        if cur_w + atom.width <= limit {
            cur_w += atom.width;
            cur.push(atom);
            continue;
        }
        if !cur.is_empty() {
            let needs_carry = atom.forbid_start
                || cur.last().is_some_and(|last| last.forbid_end);
            if needs_carry {
                let mut carry: Vec<WrapAtom> = Vec::new();
                let mut carry_w = 0usize;
                while let Some(last) = cur.pop() {
                    cur_w = cur_w.saturating_sub(last.width);
                    carry_w += last.width;
                    let start_bad = last.forbid_start;
                    carry.insert(0, last);
                    let prev_end_bad = cur.last().is_some_and(|prev| prev.forbid_end);
                    if (!start_bad && !prev_end_bad) || cur.is_empty() {
                        break;
                    }
                }
                if carry_w + atom.width <= limit {
                    if !cur.is_empty() {
                        rows.push(std::mem::take(&mut cur));
                    }
                    cur = carry;
                    cur.push(atom);
                    cur_w = cur.iter().map(|piece| piece.width).sum();
                    continue;
                }
                // Too wide to keep both together: let the combined run break only as a last
                // resort, which still keeps the punctuation attached to preceding text.
                if !cur.is_empty() {
                    rows.push(std::mem::take(&mut cur));
                }
                let mut combined_chars: Vec<StyledChar> = Vec::new();
                for part in carry {
                    combined_chars.extend(part.chars);
                }
                combined_chars.extend(atom.chars);
                let combined = WrapAtom {
                    width: combined_chars.iter().map(|c| c.width).sum(),
                    chars: combined_chars,
                    forbid_start: false,
                    forbid_end: false,
                };
                let chunks = split_atom(&combined, limit);
                let last_chunk = chunks.len().saturating_sub(1);
                for (idx, chunk) in chunks.into_iter().enumerate() {
                    if idx == last_chunk {
                        cur_w = chunk.width;
                        cur.push(chunk);
                    } else {
                        rows.push(vec![chunk]);
                    }
                }
                continue;
            }
            rows.push(std::mem::take(&mut cur));
        }
        cur_w = atom.width;
        cur.push(atom);
    }
    if !cur.is_empty() || rows.is_empty() {
        rows.push(cur);
    }
    rows
}

pub(super) fn wrap_lines_exact(lines: Vec<Line<'static>>, width: u16) -> Vec<Line<'static>> {
    let max_w = width.max(1) as usize;
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        if line.spans.is_empty() {
            out.push(Line::raw(""));
            continue;
        }
        let chars = chars_from_spans(&line.spans);
        if chars.is_empty() {
            out.push(Line::raw(""));
            continue;
        }
        for row in wrap_styled_chars(chars, max_w) {
            out.push(row_to_line(row));
        }
    }
    out
}

#[cfg(test)]
mod markdown_table_tests {
    use super::*;

    #[test]
    fn table_renders_box_borders_and_cjk_alignment() {
        let md = "\
| 框架 | 耗时 | 说明 |
| :--- | ---: | :--- |
| MyGo | 0.8ms | 原生 **D3D11** 流式 |
| `nsh` | 2.2ms | Direct2D 后端 |";

        let lines = render_markdown_lines(md, false, 80);
        assert!(lines.len() >= 6);
        // 所有表格行的终端显示宽度必须严格一致（验证中英文混排不错位）
        let widths: Vec<usize> = lines.iter().map(Line::width).collect();
        assert!(widths.iter().all(|&w| w == widths[0]), "widths mismatch: {widths:?}");
        assert!(line_plain_text(&lines[0]).starts_with(" ┌"));
        assert!(line_plain_text(lines.last().unwrap()).starts_with(" └"));
    }

    #[test]
    fn table_wraps_wide_cells_within_max_width() {
        let md = "\
| 名称 | 详细说明 |
| --- | --- |
| A | 这是一段非常非常长的中文和 English 混合描述文本，用来验证单元格内部折行 |";

        let max_w = 40;
        let lines = render_markdown_lines(md, false, max_w);
        assert!(lines.len() > 5, "expected wrapped multi-line cell");
        for l in &lines {
            assert!(
                l.width() <= max_w,
                "line exceeded max_w ({} > {max_w}): {}",
                l.width(),
                line_plain_text(l)
            );
        }
    }

    #[test]
    fn table_narrow_viewport_falls_back_to_stacked_rows() {
        let md = "\
| A | B | C | D |
| - | - | - | - |
| 1 | 2 | 3 | 4 |";

        let lines = render_markdown_lines(md, false, 20);
        let joined: String = lines.iter().map(line_plain_text).collect::<Vec<_>>().join("\n");
        assert!(joined.contains("A: 1"));
        assert!(joined.contains("D: 4"));
    }

    #[test]
    fn streaming_incomplete_table_header_does_not_flicker() {
        let md = "| 框架 | 耗时 |";
        let lines = render_markdown_lines(md, true, 80);
        assert_eq!(lines.len(), 1);
        let plain = line_plain_text(&lines[0]);
        assert!(!plain.contains('┌'));
        assert!(plain.ends_with('▌'));
    }
}

#[cfg(test)]
mod markdown_block_tests {
    use super::*;

    #[test]
    fn fenced_code_block_shows_its_language_label() {
        let md = "说明\n```rust\nfn main() {}\n```\n结束";
        let lines = render_markdown_lines(md, false, 80);
        let plain: Vec<String> = lines.iter().map(line_plain_text).collect();
        assert_eq!(plain, [" 说明", "   ╭─ rust", "   fn main() {}", "   ╰─", " 结束"]);
    }

    #[test]
    fn unlabeled_fence_keeps_the_flat_look_and_hides_the_marker() {
        let md = "```\nplain code\n```";
        let lines = render_markdown_lines(md, false, 80);
        let plain: Vec<String> = lines.iter().map(line_plain_text).collect();
        assert_eq!(plain, ["   plain code"]);
    }

    #[test]
    fn ordered_list_markers_line_up_and_keep_their_numbers() {
        let md = "1. 第一步\n2. 第二步\n10) 第十步";
        let lines = render_markdown_lines(md, false, 80);
        let plain: Vec<String> = lines.iter().map(line_plain_text).collect();
        assert_eq!(plain, ["  1. 第一步", "  2. 第二步", " 10. 第十步"]);
    }

    #[test]
    fn year_prefixed_line_is_not_mistaken_for_a_list_item() {
        let lines = render_markdown_lines("2026. 年度总结", false, 80);
        assert_eq!(line_plain_text(&lines[0]), " 2026. 年度总结");
    }

    #[test]
    fn streaming_caret_survives_a_trailing_fence() {
        let lines = render_markdown_lines("```rust", true, 80);
        assert_eq!(lines.len(), 1);
        assert_eq!(line_plain_text(&lines[0]), "   ╭─ rust▌");
    }

    #[test]
    fn streaming_caret_survives_a_trailing_bare_fence() {
        let lines = render_markdown_lines("```\ncode\n```", true, 80);
        let plain: Vec<String> = lines.iter().map(line_plain_text).collect();
        assert_eq!(plain, ["   code", " ▌"]);
    }

    #[test]
    fn fenced_code_tinting_keeps_every_character_and_the_caret() {
        let md = "```rust\nfn main() { let s = \"hi\"; // note\n```";
        let lines = render_markdown_lines(md, true, 80);
        let plain: Vec<String> = lines.iter().map(line_plain_text).collect();
        // Splitting the line into spans must not drop, duplicate or reorder a character.
        assert_eq!(plain[0], "   ╭─ rust");
        assert_eq!(plain[1], "   fn main() { let s = \"hi\"; // note");
        assert!(plain[2].ends_with('▌'), "the streaming caret must survive tinting");

        let spans = highlight_code_line("fn main() { let s = \"hi\"; // note", "rust");
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, "fn main() { let s = \"hi\"; // note");
        let style_of = |needle: &str| {
            spans
                .iter()
                .find(|span| span.content.as_ref() == needle)
                .unwrap_or_else(|| panic!("missing span {needle}"))
                .style
                .fg
        };
        assert_eq!(style_of("fn"), Some(SKY));
        assert_eq!(style_of("\"hi\""), Some(crate::ui::AMBER));
        assert_eq!(style_of("// note"), Some(FG_DIM));
        let punctuation = spans
            .iter()
            .find(|span| span.content.contains('{'))
            .expect("a span must carry the brace");
        assert_eq!(punctuation.style.fg, Some(FG_PRIMARY));
    }

    #[test]
    fn diff_blocks_tint_headers_hunks_and_changed_lines() {
        let md = "```diff\n--- a/tui/src/lib.rs\n+++ b/tui/src/lib.rs\n@@ -1 +1 @@\n-old line\n+new line\n```";
        let lines = render_markdown_lines(md, false, 80);
        let line_with = |needle: &str| {
            lines
                .iter()
                .find(|line| line_plain_text(line).contains(needle))
                .unwrap_or_else(|| panic!("missing line {needle}"))
        };

        let added = line_with("+new line").spans[0].style;
        assert_eq!(added.bg, Some(DIFF_ADD_BG));
        assert_eq!(added.fg, Some(EMERALD));
        let removed = line_with("-old line").spans[0].style;
        assert_eq!(removed.bg, Some(DIFF_DEL_BG));
        assert_eq!(removed.fg, Some(ROSE));
        assert_eq!(line_with("@@ -1 +1 @@").spans[0].style.fg, Some(CYAN));
        assert_eq!(line_with("+++ b/tui/src/lib.rs").spans[0].style.fg, Some(FG_MUTED));
    }
}

#[cfg(test)]
mod inline_wrap_tests {
    use super::*;

    #[test]
    fn nested_bold_and_inline_code_keep_both_styles() {
        let spans = parse_inline_spans(
            "**systemd-xdg-autostart-generator 并不把 `.disabled` 后缀当作禁用**",
        );
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(!joined.contains('`'), "backticks must be consumed: {joined:?}");
        assert!(joined.contains(".disabled"));
        let code = spans
            .iter()
            .find(|span| span.content.contains(".disabled"))
            .expect("code span nested in bold");
        assert_eq!(code.style.fg, Some(SKY));
        assert!(
            code.style.add_modifier.contains(Modifier::BOLD),
            "nested code keeps the outer bold modifier"
        );

        let italic = parse_inline_spans("请看 *斜体 `code` 文本*");
        let code = italic
            .iter()
            .find(|span| span.content == "code")
            .expect("code span nested in italic");
        assert_eq!(code.style.fg, Some(SKY));
        assert!(code.style.add_modifier.contains(Modifier::ITALIC));
    }

    #[test]
    fn wrapping_moves_whole_english_words_and_breaks_paths_at_slashes() {
        let wrapped = wrap_lines_exact(
            vec![Line::raw("aaaa bbbb StatusNotifierItem")],
            20,
        );
        let rows: Vec<String> = wrapped.iter().map(line_plain_text).collect();
        assert_eq!(rows, vec!["aaaa bbbb ", "StatusNotifierItem"]);

        let wrapped = wrap_lines_exact(
            vec![Line::raw("see ~/Pictures/nshsnap/dir")],
            18,
        );
        let rows: Vec<String> = wrapped.iter().map(line_plain_text).collect();
        assert_eq!(rows, vec!["see ~/Pictures/", "nshsnap/dir"]);
        assert!(
            rows.iter().all(|row| !row.starts_with("res/") && !row.ends_with("~/Pictu")),
            "paths must break on a slash, not mid-word: {rows:?}"
        );
    }

    #[test]
    fn ellipsis_stays_whole_when_it_wraps() {
        let wrapped = wrap_lines_exact(vec![Line::raw("abcdef...gh")], 7);
        let rows: Vec<String> = wrapped.iter().map(line_plain_text).collect();
        assert_eq!(rows, vec!["abcdef", "...gh"]);
        assert!(
            !rows.iter().any(|row| row == ".." || row == "."),
            "ellipsis must never split across rows: {rows:?}"
        );
    }

    #[test]
    fn kinsoku_keeps_closing_punctuation_off_the_next_line_start() {
        for punct in ['。', '，', '、', '）', '》', '】', '」'] {
            let text = format!("一二三四五{punct}");
            let wrapped = wrap_lines_exact(vec![Line::raw(text.clone())], 10);
            let rows: Vec<String> = wrapped.iter().map(line_plain_text).collect();
            assert_eq!(rows.len(), 2, "{rows:?}");
            assert_eq!(rows[0], "一二三四", "{rows:?}");
            assert_eq!(rows[1], format!("五{punct}"), "{rows:?}");
        }
    }

    #[test]
    fn kinsoku_never_leaves_an_opening_bracket_at_line_end() {
        let wrapped = wrap_lines_exact(vec![Line::raw("一二三四（六")], 10);
        let rows: Vec<String> = wrapped.iter().map(line_plain_text).collect();
        assert_eq!(rows, vec!["一二三四", "（六"]);
    }
}

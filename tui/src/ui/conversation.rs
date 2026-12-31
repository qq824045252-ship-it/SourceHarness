use crate::scrollbar::ScrollbarGeometry;
use crate::state::{
    format_duration_ms, format_duration_secs, summarize_tool_group, ActivityMode, AppState,
    ConversationEntry, HitTarget, PaneRect, ProcessGroup, RunOutcome, ToolGroupSummary,
};
use super::{
    to_pane_rect, BG_MAIN, BG_TOP, BG_USER, BORDER_SUBTLE, CYAN, EMERALD, FG_DIM, FG_FAINT,
    FG_MUTED, FG_PRIMARY, FG_USER, AMBER, ROSE, SKY,
};
use super::text::{
    apply_selection_highlight, fit_display_width, line_plain_text, render_markdown_lines,
    wrap_lines_exact, DIFF_ADD_BG, DIFF_DEL_BG,
};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

/// Row label and gutter of an own-prompt band.
const USER_BAND_HEAD: &str = "▌ you";
const USER_BAND_GUTTER: &str = "▌ ";

pub(super) fn render_conversation(frame: &mut Frame, area: Rect, state: &mut AppState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(1)])
        .split(area);
    // The last column is reserved for the scroll column, so wrapping uses width - 1.
    let band_w = chunks[0].width.saturating_sub(1) as usize;

    let mut tagged: Vec<(Line<'static>, Option<HitTarget>)> = Vec::new();
    // Indices into `tagged` that start an own-prompt band; mapped to wrapped rows below.
    let mut user_marks: Vec<usize> = Vec::new();
    // `tagged` index ranges whose wrapped rows carry the prompt band background.
    let mut band_ranges: Vec<(usize, usize)> = Vec::new();
    let entry_count = state.entries.len();
    if state.entries.is_empty() {
        tagged.push((Line::raw(""), None));
        tagged.push((
            Line::from(vec![
                Span::styled("  SourceHarness ", Style::default().fg(FG_PRIMARY).add_modifier(Modifier::BOLD)),
                Span::styled("session ready. Type a prompt below to begin.", Style::default().fg(FG_DIM)),
            ]),
            None,
        ));
    }

    // Consecutive Thinking + tool steps fold into one summary row. The grouping is recomputed
    // from the log every frame and the expansion keys are revalidated against it, because an
    // entry index stops naming the same group as soon as the log is rebuilt.
    let group_list = state.process_groups();
    state.reconcile_process_groups(&group_list);
    let live_group_indent = group_list
        .iter()
        .rev()
        .find(|group| group.streaming)
        .map(|group| {
            if state.is_process_group_expanded(group.start) {
                "  "
            } else {
                ""
            }
        })
        .unwrap_or("");
    let mut group_indent: Vec<&'static str> = vec![""; entry_count];
    for group in &group_list {
        if state.is_process_group_expanded(group.start) {
            for indent in group_indent.iter_mut().take(group.end + 1).skip(group.start) {
                *indent = "  ";
            }
        }
    }
    let mut group_iter = group_list.iter().peekable();
    let mut entry_idx = 0usize;
    while entry_idx < entry_count {
        // One pass per entry, and the increment happens here so every branch below advances:
        // a folded run jumps the cursor past the members it hid.
        let idx = entry_idx;
        entry_idx += 1;
        let entry = &state.entries[idx];
        // The summary row of a folded run is drawn once, when the walk reaches its first
        // member. While it stays folded it is also the row every member scrolls to.
        if let Some(group) = group_iter.next_if(|group| group.start == idx) {
            let expanded = state.is_process_group_expanded(group.start);
            tagged.push((Line::raw(""), None));
            tagged.push((
                process_group_line(group, expanded, state.spinner()),
                Some(HitTarget::ProcessGroupHeader(group.start)),
            ));
            if !expanded {
                entry_idx = group.end + 1;
                continue;
            }
        }
        let indent = group_indent[idx];
        match entry {
            ConversationEntry::User { text } => {
                // Own prompts get a filled band plus a gutter bar so the eye can find them while
                // scanning an otherwise uniformly dark log. The band is widened to the whole row
                // on the buffer below, so nothing has to be padded here.
                tagged.push((Line::raw(""), None));
                user_marks.push(tagged.len());
                let band_from = tagged.len();
                tagged.push((
                    Line::from(Span::styled(
                        USER_BAND_HEAD,
                        Style::default().fg(EMERALD).bg(BG_USER).add_modifier(Modifier::BOLD),
                    )),
                    None,
                ));
                for part in text.lines() {
                    tagged.push((
                        Line::from(vec![
                            Span::styled(USER_BAND_GUTTER, Style::default().fg(EMERALD).bg(BG_USER)),
                            Span::styled(
                                part.to_owned(),
                                Style::default().fg(FG_USER).bg(BG_USER).add_modifier(Modifier::BOLD),
                            ),
                        ]),
                        None,
                    ));
                }
                band_ranges.push((band_from, tagged.len()));
            }
            ConversationEntry::Thinking {
                text,
                duration_sec,
                streaming,
                collapsed,
            } => {
                tagged.push((Line::raw(""), None));
                let arrow = if *collapsed { "▸" } else { "▾" };
                let line_count = text.lines().count().max(1);
                let lines_label = if line_count == 1 {
                    "1 line".to_owned()
                } else {
                    format!("{line_count} lines")
                };
                let (label, label_color) = if *streaming {
                    (format!("{} Thinking", state.spinner()), AMBER)
                } else {
                    ("Thought".to_owned(), FG_MUTED)
                };
                tagged.push((
                    Line::from(vec![
                        Span::styled(format!("{indent} {arrow} "), Style::default().fg(FG_DIM)),
                        Span::styled(label, Style::default().fg(label_color)),
                        Span::styled(" · ", Style::default().fg(FG_FAINT)),
                        Span::styled(lines_label, Style::default().fg(FG_DIM)),
                        Span::styled(
                            format!("  {}", format_duration_secs(*duration_sec)),
                            Style::default().fg(FG_DIM),
                        ),
                    ]),
                    Some(HitTarget::ThinkingHeader(idx)),
                ));
                if !collapsed {
                    for (idx, part) in text.lines().enumerate() {
                        let mut spans = vec![Span::styled(
                            format!("{indent}   {part}"),
                            Style::default().fg(FG_MUTED),
                        )];
                        if *streaming && idx + 1 == line_count {
                            spans.push(Span::styled("▌", Style::default().fg(AMBER)));
                        }
                        tagged.push((Line::from(spans), None));
                    }
                }
            }
            ConversationEntry::ToolGroup {
                tools,
                expanded,
                selected_tool,
                ..
            } => {
                if tools.is_empty() {
                    continue;
                }
                tagged.push((Line::raw(""), None));
                let summary = summarize_tool_group(tools);
                let arrow = if *expanded { "▾" } else { "▸" };
                let mut header_spans = vec![Span::styled(
                    format!("{indent} {arrow} "),
                    Style::default().fg(FG_DIM),
                )];
                push_tool_summary_spans(&mut header_spans, &summary);
                header_spans.push(Span::styled(
                    format!("  {}", format_duration_ms(summary.total_ms)),
                    Style::default().fg(FG_DIM),
                ));
                tagged.push((
                    Line::from(header_spans),
                    Some(HitTarget::ToolGroupHeader(idx)),
                ));

                if *expanded {
                    for (tool_pos, t) in tools.iter().enumerate() {
                        let is_sel = tool_pos == *selected_tool;
                        let passed = card_is_pass(&t.status);
                        let failed = t.status == "fail";
                        let glyph = if passed {
                            "✓"
                        } else if failed {
                            "✗"
                        } else if t.expanded {
                            "▾"
                        } else {
                            "▸"
                        };
                        let glyph_color = if passed {
                            EMERALD
                        } else if failed {
                            ROSE
                        } else {
                            FG_DIM
                        };
                        let tool_color = match t.tool.as_str() {
                            "edit" | "write" => AMBER,
                            _ => SKY,
                        };
                        let row_bg = if is_sel { BG_TOP } else { BG_MAIN };
                        let mut spans = vec![
                            Span::styled(format!("{indent}   │ "), Style::default().fg(BORDER_SUBTLE).bg(row_bg)),
                            Span::styled(format!("{glyph} "), Style::default().fg(glyph_color).bg(row_bg)),
                            Span::styled(format!("{:<7} ", t.turn_step), Style::default().fg(FG_DIM).bg(row_bg)),
                            Span::styled(format!("{:<6} ", t.tool), Style::default().fg(tool_color).bg(row_bg)),
                            Span::styled(t.target.clone(), Style::default().fg(FG_PRIMARY).bg(row_bg)),
                            Span::styled(
                                format!(" ({}) ", t.summary),
                                Style::default().fg(if passed { EMERALD } else if failed { ROSE } else { FG_DIM }).bg(row_bg),
                            ),
                            Span::styled(
                                format_duration_ms(t.duration_ms),
                                Style::default().fg(FG_DIM).bg(row_bg),
                            ),
                        ];
                        if is_sel && t.result_ref.is_some() {
                            spans.push(Span::styled(
                                " [click/Ctrl+O]",
                                Style::default().fg(FG_DIM).bg(row_bg),
                            ));
                        }
                        let item_hit = Some(HitTarget::ToolItem {
                            entry_idx: idx,
                            tool_idx: tool_pos,
                        });
                        tagged.push((Line::from(spans), item_hit));

                        if t.expanded {
                            if let Some(details) = &t.detail_lines {
                                for dl in details {
                                    let dl_style = if dl.starts_with("@@") {
                                        Style::default().fg(CYAN)
                                    } else if dl.starts_with('+') {
                                        Style::default().fg(EMERALD).bg(DIFF_ADD_BG)
                                    } else if dl.starts_with('-') {
                                        Style::default().fg(ROSE).bg(DIFF_DEL_BG)
                                    } else if dl.starts_with('✓') {
                                        Style::default().fg(EMERALD)
                                    } else if dl.starts_with('✗') {
                                        Style::default().fg(ROSE)
                                    } else {
                                        Style::default().fg(FG_MUTED)
                                    };
                                    tagged.push((
                                        Line::from(vec![
                                            Span::styled(format!("{indent}   │   │ "), Style::default().fg(BORDER_SUBTLE)),
                                            Span::styled(dl.clone(), dl_style),
                                        ]),
                                        None,
                                    ));
                                }
                            } else if t.result_ref.is_some() {
                                tagged.push((
                                    Line::from(vec![
                                        Span::styled(format!("{indent}   │   │ "), Style::default().fg(BORDER_SUBTLE)),
                                        Span::styled("Loading inspect preview...", Style::default().fg(FG_DIM)),
                                    ]),
                                    None,
                                ));
                            } else {
                                tagged.push((
                                    Line::from(vec![
                                        Span::styled(format!("{indent}   │   │ "), Style::default().fg(BORDER_SUBTLE)),
                                        Span::styled(
                                            format!("{} {} ({})", t.tool, t.target, t.summary),
                                            Style::default().fg(FG_DIM),
                                        ),
                                    ]),
                                    None,
                                ));
                            }
                        }
                    }
                }
            }
            ConversationEntry::Assistant { text, streaming } => {
                tagged.push((Line::raw(""), None));
                for line in render_markdown_lines(text, *streaming, band_w.max(1)) {
                    tagged.push((line, None));
                }
            }
            ConversationEntry::Steer { text } => {
                tagged.push((
                    Line::from(vec![
                        Span::styled(" ↳ steer: ", Style::default().fg(AMBER)),
                        Span::styled(text.clone(), Style::default().fg(AMBER)),
                    ]),
                    None,
                ));
            }
            ConversationEntry::System { text } => {
                let style = if text.starts_with("✓ Done") {
                    Style::default().fg(EMERALD).add_modifier(Modifier::BOLD)
                } else if text.starts_with('✗') {
                    Style::default().fg(ROSE)
                } else if text.starts_with('⏸') {
                    Style::default().fg(AMBER)
                } else {
                    Style::default().fg(FG_MUTED)
                };
                tagged.push((Line::from(Span::styled(format!(" {text}"), style)), None));
            }
        }
    }

    let visible_height = chunks[0].height as usize;
    // Wrap line by line so a pre-wrap index can be mapped to its absolute wrapped row: this is
    // what lets a multi-line prompt keep exactly one jump target.
    let mut visual_tagged: Vec<(Line<'static>, Option<HitTarget>)> = Vec::with_capacity(tagged.len());
    let mut user_rows: Vec<usize> = Vec::with_capacity(user_marks.len());
    // Parallel to `visual_tagged`: whether that wrapped row belongs to a prompt band.
    let mut band_rows: Vec<bool> = Vec::with_capacity(tagged.len());
    let mut next_mark = user_marks.iter().copied().peekable();
    for (idx, (line, hit)) in tagged.into_iter().enumerate() {
        let row = visual_tagged.len();
        if next_mark.peek() == Some(&idx) {
            next_mark.next();
            user_rows.push(row);
        }
        let in_band = band_ranges.iter().any(|(from, to)| idx >= *from && idx < *to);
        for wrapped in wrap_lines_exact(vec![line], band_w.max(1) as u16) {
            visual_tagged.push((wrapped, hit));
            band_rows.push(in_band);
        }
    }
    let total_lines = visual_tagged.len();
    let max_scroll = total_lines.saturating_sub(visible_height);
    let offset_from_bottom = (state.scroll_from_bottom as usize).min(max_scroll);
    let start = max_scroll.saturating_sub(offset_from_bottom);
    let end = (start + visible_height).min(total_lines);

    // A width change rewraps every line, so absolute visual indices shift and the
    // highlight would land on unrelated rows.
    if state.convo_area.width != 0 && state.convo_area.width != chunks[0].width {
        state.selection = None;
    }
    state.convo_max_scroll = max_scroll;
    state.convo_scroll_start = start;
    state.convo_area = to_pane_rect(chunks[0]);
    state.convo_hits.clear();
    state.convo_lines.clear();
    state.convo_lines.reserve(total_lines);
    for (line, _) in &visual_tagged {
        state.convo_lines.push(line_plain_text(line));
    }
    // Absolute wrapped rows that head an own-prompt band, used by Ctrl+Up / Ctrl+Down.
    state.convo_user_rows = user_rows;
    let mut page: Vec<Line<'static>> = Vec::with_capacity(end - start);
    for (line, hit) in &visual_tagged[start..end] {
        state.convo_hits.push(*hit);
        page.push(line.clone());
    }
    if let Some(sel) = state.selection {
        if !sel.is_empty() {
            apply_selection_highlight(&mut page, sel, start);
        }
    }

    let convo = Paragraph::new(page).style(Style::default().bg(BG_MAIN).fg(FG_PRIMARY));
    frame.render_widget(convo, chunks[0]);
    fill_prompt_bands(frame.buffer_mut(), chunks[0], band_w, &band_rows[start..end]);

    // Scroll column: shows how much log sits above and below the viewport, and only exists
    // while the log overflows. The geometry is kept on the state so the mouse handler
    // hit-tests the exact thumb that was drawn.
    state.convo_scrollbar = None;
    if max_scroll > 0 && chunks[0].height > 1 {
        let track = PaneRect {
            x: chunks[0].x.saturating_add(chunks[0].width.saturating_sub(1)),
            y: chunks[0].y,
            width: 1,
            height: chunks[0].height,
        };
        if let Some(geometry) = ScrollbarGeometry::layout(track, total_lines, visible_height, start) {
            super::draw_scroll_column(frame.buffer_mut(), geometry);
            state.convo_scrollbar = Some(geometry);
        }
    }

    // Mutually-exclusive inline activity line. The left text is clipped against the actual
    // terminal width with an ellipsis, leaving the right-side TTFT pinned and visible.
    let activity_indent = if state.activity == ActivityMode::Thinking {
        live_group_indent
    } else {
        ""
    };
    let left_act = if let Some(toast) = state.active_copy_toast() {
        Span::styled(format!(" {toast}"), Style::default().fg(EMERALD))
    } else {
        match state.activity {
            ActivityMode::Thinking => {
                if let Some(progress) = &state.running_tool_progress {
                    Span::styled(
                        format!("{activity_indent} {} {}", state.spinner(), progress),
                        Style::default().fg(SKY),
                    )
                } else {
                    Span::styled(
                        format!(
                            "{activity_indent} {} Thinking... {}",
                            state.spinner(),
                            format_duration_secs(state.elapsed_sec())
                        ),
                        Style::default().fg(AMBER),
                    )
                }
            }
            ActivityMode::Streaming => Span::styled(
                " ▸ Streaming conclusion",
                Style::default().fg(EMERALD),
            ),
            ActivityMode::Idle => match &state.last_run_outcome {
                Some(RunOutcome::Done { wall_ms, turns, steps }) => Span::styled(
                    format!(
                        " ✓ Finished in {} ({turns}T · {steps}S) · Ready",
                        format_duration_ms(*wall_ms)
                    ),
                    Style::default().fg(EMERALD),
                ),
                Some(RunOutcome::Failed { .. }) => Span::styled(
                    " ✗ Last run failed · Ready for next prompt",
                    Style::default().fg(ROSE),
                ),
                Some(RunOutcome::Paused { round, .. }) => Span::styled(
                    format!(" ⏸ Paused at T{round} · type /resume or prompt"),
                    Style::default().fg(AMBER),
                ),
                None => Span::styled(" ○ Idle · Ready for next prompt", Style::default().fg(FG_FAINT)),
            },
            ActivityMode::Exited => Span::styled(" Session exited", Style::default().fg(FG_DIM)),
        }
    };
    let total_w = chunks[1].width as usize;
    let ttft_text = match state.metrics.ttft_sec {
        Some(s) => format!("TTFT {s:.1}s "),
        None => "TTFT -- ".to_owned(),
    };
    let ttft_w = Span::raw(&ttft_text).width();
    let max_left = total_w.saturating_sub(ttft_w + 1).max(1);
    let clipped_left = fit_display_width(left_act.content.as_ref(), max_left);
    let left_span = Span::styled(clipped_left, left_act.style);
    let pad = total_w.saturating_sub(left_span.width() + ttft_w);
    let act_line = Paragraph::new(Line::from(vec![
        left_span,
        Span::raw(" ".repeat(pad)),
        Span::styled(ttft_text, Style::default().fg(FG_DIM)),
    ]))
    .style(Style::default().bg(BG_MAIN));
    frame.render_widget(act_line, chunks[1]);
}

/// Pushes the neutral tool tally, its short high-signal preview, and only the actual failure
/// count in red, so a partial failure never paints the whole total red.
pub(super) fn push_tool_summary_spans(
    spans: &mut Vec<Span<'static>>,
    summary: &ToolGroupSummary,
) {
    spans.push(Span::styled(summary.label(), Style::default().fg(FG_PRIMARY)));
    if let Some(preview) = &summary.preview {
        spans.push(Span::styled(" · ", Style::default().fg(FG_FAINT)));
        spans.push(Span::styled(preview.clone(), Style::default().fg(FG_MUTED)));
    }
    if summary.fail_count > 0 {
        spans.push(Span::styled(" · ", Style::default().fg(FG_FAINT)));
        spans.push(Span::styled(
            format!("{} failed", summary.fail_count),
            Style::default().fg(ROSE),
        ));
    }
}

/// One row standing in for a folded run of Thinking and tool steps.
///
/// Two folded layouts share this row: closed it is the whole group, open it is the header the
/// members hang under. The counts, the worst outcome and the elapsed time are what a reader
/// needs before deciding whether the detail is worth opening.
fn process_group_line(group: &ProcessGroup, expanded: bool, spinner: &str) -> Line<'static> {
    let arrow = if expanded { "▾" } else { "▸" };
    let hint = if expanded { "[Tab] collapse" } else { "[Tab] expand" };
    let mut spans = vec![Span::styled(format!(" {arrow} "), Style::default().fg(FG_DIM))];
    let mut wrote = false;
    if group.streaming {
        spans.push(Span::styled(
            format!("{spinner} Working"),
            Style::default().fg(AMBER),
        ));
        wrote = true;
    }
    if group.thought_count > 0 {
        if wrote {
            spans.push(Span::styled(" · ", Style::default().fg(FG_FAINT)));
        }
        spans.push(Span::styled(
            count_label(group.thought_count, "thought", "thoughts"),
            Style::default().fg(FG_PRIMARY),
        ));
        wrote = true;
    }
    if group.tool_count > 0 {
        if wrote {
            spans.push(Span::styled(" · ", Style::default().fg(FG_FAINT)));
        }
        push_tool_summary_spans(&mut spans, &group.summary);
        wrote = true;
    }
    if !wrote {
        // Two empty tool groups are still two steps; never draw an anonymous arrow.
        spans.push(Span::styled(
            count_label(group.member_count(), "step", "steps"),
            Style::default().fg(FG_MUTED),
        ));
    }
    if !group.streaming {
        spans.push(Span::styled(
            format!("  {}", format_duration_ms(group.spent_ms().round() as u64)),
            Style::default().fg(FG_DIM),
        ));
    }
    spans.push(Span::styled(
        format!("  {hint}"),
        Style::default().fg(FG_DIM),
    ));
    Line::from(spans)
}

fn card_is_pass(status: &str) -> bool {
    matches!(status, "pass" | "ok" | "folded")
}

fn count_label(count: usize, one: &str, many: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{count} {many}")
    }
}

/// Widens every own-prompt row to a full-pane band by writing the background straight into the
/// rendered buffer.
///
/// Padding the spans instead is not enough: a wide glyph (every CJK character) occupies two
/// cells, and the paragraph writer only styles the leading one, so the band came out speckled.
/// The buffer pass also covers the trailing gutter after the text, which a span-based fill
/// cannot reach without measuring every wrapped row exactly.
fn fill_prompt_bands(
    buf: &mut ratatui::buffer::Buffer,
    area: Rect,
    band_w: usize,
    rows: &[bool],
) {
    if area.width < 2 {
        return;
    }
    for (offset, in_band) in rows.iter().enumerate() {
        if !in_band {
            continue;
        }
        let y = area.y.saturating_add(offset as u16);
        if y >= area.y.saturating_add(area.height) {
            break;
        }
        for x in area.x..area.x.saturating_add(band_w as u16) {
            buf[(x, y)].set_bg(BG_USER);
        }
        // A wrapped continuation row has no gutter of its own, so the bar is restored here to
        // keep the band looking continuous instead of starting mid-word.
        let gutter = &mut buf[(area.x, y)];
       if gutter.symbol().trim().is_empty() {
           gutter.set_symbol("▌").set_fg(EMERALD);
       }
   }
}

use crate::scrollbar::ScrollbarGeometry;
use crate::state::{summarize_tool_group, ActivityMode, AppState, ConversationEntry, HitTarget, PaneRect, RunOutcome, ScrollMarker, ScrollMarkerKind};
use super::{BG_MAIN, BG_TOP, BG_USER, FG_USER, BORDER_SUBTLE, FG_PRIMARY, FG_MUTED, FG_DIM, FG_FAINT, CYAN, EMERALD, SKY, AMBER, ROSE, to_pane_rect};
use super::text::{clip_chars, fit_display_width, render_markdown_lines, line_plain_text, apply_selection_highlight, wrap_lines_exact, DIFF_ADD_BG, DIFF_DEL_BG};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;
use std::collections::HashMap;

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
    // Steps worth marking on the scroll column, keyed by the `tagged` line they start at.
    let mut raw_marks: Vec<(usize, ScrollMarkerKind, String, String, usize)> = Vec::new();
    // First `tagged` line of every entry, so a timeline node can find its own row.
    let mut entry_starts: Vec<(usize, usize)> = Vec::new();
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

    for (entry_idx, entry) in state.entries.iter().enumerate() {
        entry_starts.push((entry_idx, tagged.len()));
        match entry {
            ConversationEntry::User { text } => {
                // Own prompts get a filled band plus a gutter bar so the eye can find them while
                // scanning an otherwise uniformly dark log. The band is widened to the whole row
                // on the buffer below, so nothing has to be padded here.
                tagged.push((Line::raw(""), None));
                user_marks.push(tagged.len());
                let band_from = tagged.len();
                raw_marks.push((
                    band_from,
                    ScrollMarkerKind::Prompt,
                    "You".to_owned(),
                    clip_chars(text.lines().next().unwrap_or_default(), 32),
                    entry_idx,
                ));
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
                let hint = if *collapsed {
                    "click/Ctrl+K expand"
                } else {
                    "click/Ctrl+K collapse"
                };
                tagged.push((
                    Line::from(vec![
                        Span::styled(format!(" {arrow} "), Style::default().fg(FG_DIM)),
                        Span::styled(label, Style::default().fg(label_color)),
                        Span::styled(" · ", Style::default().fg(FG_FAINT)),
                        Span::styled(lines_label, Style::default().fg(FG_DIM)),
                        Span::styled(
                            format!("   {hint}  {duration_sec:.1}s"),
                            Style::default().fg(FG_FAINT),
                        ),
                    ]),
                    Some(HitTarget::ThinkingHeader(entry_idx)),
                ));
                if !collapsed {
                    for (idx, part) in text.lines().enumerate() {
                        let mut spans = vec![Span::styled(
                            format!("   {part}"),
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
                let (breakdown, total_ms, has_fail, all_pass) = summarize_tool_group(tools);
                // Mark the group header, not the blank separator above it: that is the row the
                // reader recognises as "this step", and the row a click should scroll to.
                let header_at = tagged.len();
                let edits_files = tools
                    .iter()
                    .any(|tool| matches!(tool.tool.as_str(), "edit" | "write"));
                raw_marks.push((
                    header_at,
                    if has_fail {
                        ScrollMarkerKind::Fail
                    } else if edits_files {
                        ScrollMarkerKind::Edit
                    } else {
                        ScrollMarkerKind::Pass
                    },
                    tools
                        .last()
                        .map(|tool| format!("{} · {} {}", tool.turn_step, tool.tool, tool.target))
                        .unwrap_or_else(|| "Tool call".to_owned()),
                    format!("{breakdown} · {total_ms}ms"),
                    entry_idx,
                ));
                let arrow = if *expanded { "▾" } else { "▸" };
                let count_label = if tools.len() == 1 {
                    "1 tool call".to_owned()
                } else {
                    format!("{} tool calls", tools.len())
                };
                let summary_color = if has_fail {
                    ROSE
                } else if all_pass {
                    EMERALD
                } else {
                    FG_DIM
                };
                let hint = if *expanded { "click/Tab collapse" } else { "click/Tab expand" };
                tagged.push((
                    Line::from(vec![
                        Span::styled(format!(" {arrow} "), Style::default().fg(FG_DIM)),
                        Span::styled(count_label, Style::default().fg(FG_PRIMARY)),
                        Span::styled(" · ", Style::default().fg(FG_FAINT)),
                        Span::styled(breakdown, Style::default().fg(summary_color)),
                        Span::styled(format!("   {hint}  {total_ms}ms"), Style::default().fg(FG_DIM)),
                    ]),
                    Some(HitTarget::ToolGroupHeader(entry_idx)),
                ));

                if *expanded {
                    for (idx, t) in tools.iter().enumerate() {
                        let is_sel = idx == *selected_tool;
                        let glyph = if t.status == "pass" {
                            "✓"
                        } else if t.status == "fail" {
                            "✗"
                        } else if t.expanded {
                            "▾"
                        } else {
                            "▸"
                        };
                        let glyph_color = if t.status == "pass" {
                            EMERALD
                        } else if t.status == "fail" {
                            ROSE
                        } else {
                            FG_DIM
                        };
                        let tool_color = match t.tool.as_str() {
                            "valid" => EMERALD,
                            "edit" | "write" => AMBER,
                            _ => SKY,
                        };
                        let row_bg = if is_sel { BG_TOP } else { BG_MAIN };
                        let mut spans = vec![
                            Span::styled("   │ ", Style::default().fg(BORDER_SUBTLE).bg(row_bg)),
                            Span::styled(format!("{glyph} "), Style::default().fg(glyph_color).bg(row_bg)),
                            Span::styled(format!("{:<7} ", t.turn_step), Style::default().fg(FG_DIM).bg(row_bg)),
                            Span::styled(format!("{:<6} ", t.tool), Style::default().fg(tool_color).bg(row_bg)),
                            Span::styled(t.target.clone(), Style::default().fg(FG_PRIMARY).bg(row_bg)),
                            Span::styled(
                                format!(" ({}) ", t.summary),
                                Style::default().fg(if t.status == "pass" { EMERALD } else if t.status == "fail" { ROSE } else { FG_DIM }).bg(row_bg),
                            ),
                            Span::styled(format!("{}ms", t.duration_ms), Style::default().fg(FG_DIM).bg(row_bg)),
                        ];
                        if is_sel && t.result_ref.is_some() {
                            spans.push(Span::styled(" [click/Ctrl+O]", Style::default().fg(FG_FAINT).bg(row_bg)));
                        }
                        let item_hit = Some(HitTarget::ToolItem {
                            entry_idx,
                            tool_idx: idx,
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
                                            Span::styled("   │   │ ", Style::default().fg(BORDER_SUBTLE)),
                                            Span::styled(dl.clone(), dl_style),
                                        ]),
                                        None,
                                    ));
                                }
                            } else if t.result_ref.is_some() {
                                tagged.push((
                                    Line::from(vec![
                                        Span::styled("   │   │ ", Style::default().fg(BORDER_SUBTLE)),
                                        Span::styled("Loading inspect preview...", Style::default().fg(FG_DIM)),
                                    ]),
                                    None,
                                ));
                            } else {
                                tagged.push((
                                    Line::from(vec![
                                        Span::styled("   │   │ ", Style::default().fg(BORDER_SUBTLE)),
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
                // Handoffs and rollbacks are the steps worth spotting from the right edge: they
                // are where the run changed direction, and where `r` / `b` will act.
                if text.contains("Handoff") || text.contains("Rolled back") {
                    let title = if text.contains("Handoff") { "Handoff" } else { "Rollback" };
                    raw_marks.push((
                        tagged.len(),
                        ScrollMarkerKind::Handoff,
                        title.to_owned(),
                        clip_chars(text, 40),
                        entry_idx,
                    ));
                }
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
    let mut next_entry = entry_starts.into_iter().peekable();
    let mut next_step = raw_marks.into_iter().peekable();
    let mut entry_rows = vec![0usize; entry_count];
    let mut markers: Vec<ScrollMarker> = Vec::new();
    for (idx, (line, hit)) in tagged.into_iter().enumerate() {
        let row = visual_tagged.len();
        if next_mark.peek() == Some(&idx) {
            next_mark.next();
            user_rows.push(row);
        }
        while next_entry.peek().is_some_and(|&(_, at)| at == idx) {
            if let Some((entry, _)) = next_entry.next() {
                entry_rows[entry] = row;
            }
        }
        while next_step.peek().is_some_and(|mark| mark.0 == idx) {
            if let Some((_, kind, title, summary, entry)) = next_step.next() {
                markers.push(ScrollMarker {
                    visual_row: row,
                    track_row: 0,
                    kind,
                    title,
                    summary,
                    entry_idx: Some(entry),
                    timeline_flat_idx: None,
                });
            }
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
    // Absolute wrapped rows of every entry, used by the timeline tree to locate a step.
    state.convo_entry_rows = entry_rows;
    let mut page: Vec<Line<'static>> = Vec::with_capacity(end - start);
    for (line, hit) in &visual_tagged[start..end] {
        state.convo_hits.push(*hit);
        page.push(line.clone());
    }
    // A marker/timeline jump leaves a brief highlight on the row it landed on, including when
    // the viewport was already clamped at the bottom and could not scroll any further.
    let flash_page_row = state
        .active_convo_flash_row()
        .filter(|row| *row >= start && *row < end)
        .map(|row| row - start);
    if let Some(offset) = flash_page_row {
        let line = &mut page[offset];
        let flash_style = Style::default()
            .bg(BG_TOP)
            .fg(FG_PRIMARY)
            .add_modifier(Modifier::BOLD);
        for span in &mut line.spans {
            span.style = span.style.bg(BG_TOP).add_modifier(Modifier::BOLD);
        }
        let pad = band_w.saturating_sub(line.width());
        if pad > 0 {
            line.spans.push(Span::styled(" ".repeat(pad), flash_style));
        }
        // A prompt band would otherwise repaint the row in its own background on top of the
        // flash, so let the flash win for this one frame.
        band_rows[start + offset] = false;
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
    let mut step_markers: Vec<ScrollMarker> = Vec::new();
    if max_scroll > 0 && chunks[0].height > 1 {
        let track = PaneRect {
            x: chunks[0].x.saturating_add(chunks[0].width.saturating_sub(1)),
            y: chunks[0].y,
            width: 1,
            height: chunks[0].height,
        };
        if let Some(geometry) = ScrollbarGeometry::layout(track, total_lines, visible_height, start) {
            // A dot and its timeline node describe one step, so resolve the node here: clicking
            // the dot then selects the node that `r` / `b` would act on.
            let mut entry_to_flat: HashMap<usize, usize> = HashMap::new();
            for (flat_idx, (_, node)) in state.flat_timeline_nodes().iter().enumerate() {
                if let Some(entry) = node.entry_idx {
                    entry_to_flat.entry(entry).or_insert(flat_idx);
                }
            }
            let denom = total_lines.saturating_sub(1).max(1);
            let span = geometry.track.height.saturating_sub(1) as usize;
            for mut marker in markers {
                let offset = (marker.visual_row.min(denom) * span) / denom;
                marker.track_row = track.y.saturating_add(offset as u16);
                marker.timeline_flat_idx = marker
                    .entry_idx
                    .and_then(|entry| entry_to_flat.get(&entry).copied());
                step_markers.push(marker);
            }
            super::draw_convo_overview_scrollbar(
                frame.buffer_mut(),
                geometry,
                &step_markers,
                state.hovered_convo_marker,
            );
            state.convo_scrollbar = Some(geometry);
        }
    }
    // Without a column there is nothing to hover or click, so the marks are dropped with it.
    state.convo_markers = step_markers;

    // Hover card for the step under the pointer, clamped inside the log pane.
    if let Some(marker) = state
        .hovered_convo_marker
        .and_then(|idx| state.convo_markers.get(idx))
    {
        draw_marker_card(frame, chunks[0], marker);
    }

    // Mutually-exclusive inline activity line
    let left_act = if let Some(toast) = state.active_copy_toast() {
        Span::styled(format!(" {toast}"), Style::default().fg(EMERALD))
    } else {
        match state.activity {
            ActivityMode::Thinking => {
                if let Some(progress) = &state.running_tool_progress {
                    let max_chars = (chunks[1].width as usize).saturating_sub(14).max(16);
                    let clipped = clip_chars(progress, max_chars);
                    Span::styled(
                        format!(" {} {}", state.spinner(), clipped),
                        Style::default().fg(SKY),
                    )
                } else {
                    Span::styled(
                        format!(" {} Thinking... {:.1}s", state.spinner(), state.elapsed_sec()),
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
                    format!(" ✓ Finished in {:.1}s ({turns}T · {steps}S) · Ready", *wall_ms as f64 / 1000.0),
                    Style::default().fg(EMERALD),
                ),
                Some(RunOutcome::Failed { .. }) => Span::styled(
                    " ✗ Last run failed · Ready for next prompt",
                    Style::default().fg(ROSE),
                ),
                Some(RunOutcome::Paused { round, .. }) => Span::styled(
                    format!(" ⏸ Paused at T{round} · type :resume or prompt"),
                    Style::default().fg(AMBER),
                ),
                None => Span::styled(" ○ Idle · Ready for next prompt", Style::default().fg(FG_FAINT)),
            },
            ActivityMode::Exited => Span::styled(" Session exited", Style::default().fg(FG_DIM)),
        }
    };
    let ttft_text = match state.metrics.ttft_sec {
        Some(s) => format!("TTFT {s:.1}s "),
        None => "TTFT -- ".to_owned(),
    };
    let pad = (chunks[1].width as usize)
        .saturating_sub(left_act.width() + Span::raw(&ttft_text).width());
    let act_line = Paragraph::new(Line::from(vec![
        left_act,
        Span::raw(" ".repeat(pad)),
        Span::styled(ttft_text, Style::default().fg(FG_DIM)),
    ]))
    .style(Style::default().bg(BG_MAIN));
    frame.render_widget(act_line, chunks[1]);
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

/// Draws the hover card for one scroll-column marker.
///
/// The card floats inside the log pane to the left of the column and never leaves it, so a marker
/// near the top or bottom edge keeps its card fully readable instead of being clipped away.
fn draw_marker_card(frame: &mut Frame, area: Rect, marker: &ScrollMarker) {
    let pop_w = 40u16.min(area.width.saturating_sub(3));
    let pop_h = 4u16;
    if pop_w < 18 || area.height < pop_h + 1 {
        return;
    }
    let pop_x = area
        .x
        .saturating_add(area.width.saturating_sub(pop_w + 2));
    let max_y = area.y.saturating_add(area.height.saturating_sub(pop_h));
    let pop_y = marker.track_row.saturating_sub(1).clamp(area.y, max_y);
    let rect = Rect::new(pop_x, pop_y, pop_w, pop_h);
    let inner_w = pop_w.saturating_sub(2) as usize;
    // A wide glyph straddling the card's left edge owns both of its cells, so the border corner
    // written over the second half would be pushed a column right and leave a ragged edge. The
    // clear rect therefore reaches one column further left.
    frame.render_widget(
        Clear,
        Rect::new(
            rect.x.saturating_sub(1),
            rect.y,
            rect.width.saturating_add(1),
            rect.height,
        ),
    );
    let card = Paragraph::new(vec![
        Line::from(Span::styled(
            fit_display_width(&marker.title, inner_w),
            Style::default().fg(FG_PRIMARY).add_modifier(Modifier::BOLD),
        )),
        Line::from(Span::styled(
            fit_display_width(&marker.summary, inner_w),
            Style::default().fg(FG_MUTED),
        )),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .border_style(Style::default().fg(BORDER_SUBTLE))
            .style(Style::default().bg(BG_TOP)),
    );
    frame.render_widget(card, rect);
}

use crate::state::{summarize_tool_group, ActivityMode, AppState, ConversationEntry, HitTarget, RunOutcome};
use super::{BG_MAIN, BG_TOP, BORDER_SUBTLE, FG_PRIMARY, FG_MUTED, FG_DIM, FG_FAINT, EMERALD, SKY, AMBER, ROSE, to_pane_rect};
use super::text::{clip_chars, render_markdown_lines, line_plain_text, apply_selection_highlight, wrap_tagged_lines_exact};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph};
use ratatui::Frame;

pub(super) fn render_conversation(frame: &mut Frame, area: Rect, state: &mut AppState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(3), Constraint::Length(1)])
        .split(area);

    let mut tagged: Vec<(Line<'static>, Option<HitTarget>)> = Vec::new();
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
        match entry {
            ConversationEntry::User { text } => {
                tagged.push((Line::raw(""), None));
                for (i, part) in text.lines().enumerate() {
                    let prefix = if i == 0 { " › " } else { "   " };
                    tagged.push((
                        Line::from(vec![
                            Span::styled(prefix, Style::default().fg(EMERALD).add_modifier(Modifier::BOLD)),
                            Span::styled(
                                part.to_owned(),
                                Style::default().fg(FG_PRIMARY).add_modifier(Modifier::BOLD),
                            ),
                        ]),
                        None,
                    ));
                }
            }
            ConversationEntry::Thinking {
                text,
                duration_sec,
                streaming,
                collapsed,
            } => {
                tagged.push((Line::raw(""), None));
                let arrow = if *collapsed { "▸" } else { "▾" };
                tagged.push((
                    Line::from(vec![
                        Span::styled(format!(" {arrow} "), Style::default().fg(FG_DIM)),
                        Span::styled("Thinking ", Style::default().fg(FG_MUTED)),
                        Span::styled(format!("{duration_sec:.1}s"), Style::default().fg(FG_FAINT)),
                    ]),
                    Some(HitTarget::ThinkingHeader(entry_idx)),
                ));
                if !collapsed {
                    let line_count = text.lines().count().max(1);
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
                                    let dl_color = if dl.starts_with('+') || dl.starts_with('✓') {
                                        EMERALD
                                    } else if dl.starts_with('-') || dl.starts_with('✗') {
                                        ROSE
                                    } else {
                                        FG_MUTED
                                    };
                                    tagged.push((
                                        Line::from(vec![
                                            Span::styled("   │   │ ", Style::default().fg(BORDER_SUBTLE)),
                                            Span::styled(dl.clone(), Style::default().fg(dl_color)),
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
                for line in render_markdown_lines(text, *streaming) {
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
    let visual_tagged = wrap_tagged_lines_exact(tagged, chunks[0].width.saturating_sub(1).max(1));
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

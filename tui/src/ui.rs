use crate::state::{
    format_compact_tokens, summarize_tool_group, ActivityMode, AppState, ConversationEntry,
    FocusPane, HitTarget, PaneRect, RunOutcome, TextSelection, TimelineNodeKind,
};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Frame;

const BG_MAIN: Color = Color::Rgb(11, 14, 20);
const BG_TOP: Color = Color::Rgb(14, 18, 26);
const BG_SIDEBAR: Color = Color::Rgb(13, 16, 23);
const BG_BOTTOM: Color = Color::Rgb(9, 12, 17);
const BORDER_SUBTLE: Color = Color::Rgb(39, 39, 42);
const FG_PRIMARY: Color = Color::Rgb(228, 228, 231);
const FG_MUTED: Color = Color::Rgb(161, 161, 170);
const FG_DIM: Color = Color::Rgb(113, 113, 122);
const FG_FAINT: Color = Color::Rgb(82, 82, 91);
const EMERALD: Color = Color::Rgb(52, 211, 153);
const CYAN: Color = Color::Rgb(103, 232, 249);
const SKY: Color = Color::Rgb(125, 211, 252);
const AMBER: Color = Color::Rgb(252, 211, 77);
const ROSE: Color = Color::Rgb(251, 113, 133);
const BG_SELECT: Color = Color::Rgb(45, 86, 148);
const FG_SELECT: Color = Color::Rgb(255, 255, 255);

fn to_pane_rect(r: Rect) -> PaneRect {
    PaneRect {
        x: r.x,
        y: r.y,
        width: r.width,
        height: r.height,
    }
}

pub fn draw(frame: &mut Frame, state: &mut AppState) {
    let area = frame.area();
    state.sidebar_pane_area = PaneRect::default();
    state.sidebar_area = PaneRect::default();
    state.sidebar_hits.clear();
    state.timeline_max_scroll = 0;

    let avail_input_w = area.width.saturating_sub(10).max(16) as usize;
    let visual_input_rows: usize = if state.input.is_empty() {
        1
    } else {
        state
            .input
            .split('\n')
            .map(|l| {
                let w = Span::raw(l).width();
                w.div_ceil(avail_input_w).max(1)
            })
            .sum()
    };
    let input_rows = visual_input_rows.clamp(1, 6) as u16;
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),              // Top Identity Bar (1 line + bottom border)
            Constraint::Min(8),                 // Middle Split: Main Conversation + Timeline Sidebar
            Constraint::Length(input_rows + 1), // Full-Width Input Area (top border + 1..3 lines)
            Constraint::Length(3),              // Bottom Telemetry + Quiet Keyhint Baseline
        ])
        .split(area);

    render_top_bar(frame, vertical[0], state);

    if state.sidebar_open && area.width >= 70 {
        let sidebar_w = (area.width / 4).clamp(26, 32);
        let middle = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(40), Constraint::Length(sidebar_w)])
            .split(vertical[1]);
        render_conversation(frame, middle[0], state);
        render_sidebar(frame, middle[1], state);
    } else {
        render_conversation(frame, vertical[1], state);
    }

    render_input(frame, vertical[2], state);
    render_bottom_bar(frame, vertical[3], state);
}

fn render_top_bar(frame: &mut Frame, area: Rect, state: &AppState) {
    let m = &state.metrics;
    let mut left_spans = vec![
        Span::styled(" SourceHarness", Style::default().fg(FG_PRIMARY).add_modifier(Modifier::BOLD)),
        Span::styled(" v2.4 ", Style::default().fg(FG_DIM)),
        Span::styled("· ", Style::default().fg(FG_FAINT)),
        Span::styled(m.workspace_dir.as_str(), Style::default().fg(SKY)),
        Span::styled(" / ", Style::default().fg(FG_FAINT)),
        Span::styled(m.task_name.as_str(), Style::default().fg(AMBER)),
    ];

    let (badge_text, badge_style) = match state.activity {
        ActivityMode::Thinking => (
            format!(" {} RUNNING {:.1}s ", state.spinner(), state.elapsed_sec()),
            Style::default()
                .fg(BG_MAIN)
                .bg(AMBER)
                .add_modifier(Modifier::BOLD),
        ),
        ActivityMode::Streaming => (
            " ▸ STREAMING ".to_owned(),
            Style::default()
                .fg(BG_MAIN)
                .bg(CYAN)
                .add_modifier(Modifier::BOLD),
        ),
        ActivityMode::Exited => (
            " ✗ DISCONNECTED ".to_owned(),
            Style::default()
                .fg(FG_SELECT)
                .bg(ROSE)
                .add_modifier(Modifier::BOLD),
        ),
        ActivityMode::Idle => match &state.last_run_outcome {
            Some(RunOutcome::Done { wall_ms, .. }) => (
                format!(" ✓ DONE {:.1}s ", *wall_ms as f64 / 1000.0),
                Style::default()
                    .fg(BG_MAIN)
                    .bg(EMERALD)
                    .add_modifier(Modifier::BOLD),
            ),
            Some(RunOutcome::Failed { wall_ms }) => (
                format!(" ✗ FAILED {:.1}s ", *wall_ms as f64 / 1000.0),
                Style::default()
                    .fg(FG_SELECT)
                    .bg(ROSE)
                    .add_modifier(Modifier::BOLD),
            ),
            Some(RunOutcome::Paused { .. }) => (
                " ⏸ PAUSED ".to_owned(),
                Style::default()
                    .fg(BG_MAIN)
                    .bg(AMBER)
                    .add_modifier(Modifier::BOLD),
            ),
            None => (
                " ○ IDLE ".to_owned(),
                Style::default().fg(FG_DIM).bg(BG_TOP),
            ),
        },
    };

    let right_text = if state.sidebar_open {
        format!(" ◆ {} ", m.model)
    } else {
        format!(
            " ◆ {} · E{} · T{}/{} · {}S ",
            m.model, m.epoch, m.turn, m.max_turns, m.total_steps
        )
    };
    let left_len: usize = left_spans.iter().map(Span::width).sum();
    let right_len = Span::raw(&badge_text).width() + Span::raw(&right_text).width();
    let pad = (area.width as usize).saturating_sub(left_len + right_len);
    if pad > 0 {
        left_spans.push(Span::raw(" ".repeat(pad)));
    }
    left_spans.push(Span::styled(badge_text, badge_style));
    left_spans.push(Span::styled(right_text, Style::default().fg(CYAN)));

    let bar = Paragraph::new(Line::from(left_spans))
        .style(Style::default().bg(BG_TOP))
        .block(
            Block::default()
                .borders(Borders::BOTTOM)
                .border_style(Style::default().fg(BORDER_SUBTLE))
                .style(Style::default().bg(BG_TOP)),
        );
    frame.render_widget(bar, area);
}

fn render_conversation(frame: &mut Frame, area: Rect, state: &mut AppState) {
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

    state.convo_area = to_pane_rect(chunks[0]);
    state.convo_hits.clear();
    state.convo_visible_lines.clear();
    let mut page: Vec<Line<'static>> = Vec::with_capacity(end - start);
    for (line, hit) in &visual_tagged[start..end] {
        state.convo_hits.push(*hit);
        state.convo_visible_lines.push(line_plain_text(line));
        page.push(line.clone());
    }
    if let Some(sel) = state.selection {
        if !sel.is_empty() {
            apply_selection_highlight(&mut page, sel);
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

fn clip_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let taken: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{taken}…")
    } else {
        taken
    }
}

fn fit_display_width(text: &str, max_w: usize) -> String {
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

fn wrap_plain_to_width(text: &str, max_w: usize) -> Vec<String> {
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

fn render_sidebar(frame: &mut Frame, area: Rect, state: &mut AppState) {
    state.sidebar_pane_area = to_pane_rect(area);
    let focused = state.focus == FocusPane::Timeline;
    let border_color = if focused { CYAN } else { BORDER_SUBTLE };
    let block = Block::default()
        .borders(Borders::LEFT)
        .border_style(Style::default().fg(border_color))
        .style(Style::default().bg(BG_SIDEBAR));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let footer_h = if focused { 4 } else { 2 };
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(3),
            Constraint::Length(footer_h),
        ])
        .split(inner);

    // Sidebar header
    let turn_num = state.metrics.turn;
    let rot_gc_pct = state.metrics.rot_gc_pct;
    let ledger_str = state.metrics.active_ledger.as_deref().unwrap_or("—");
    let hdr_lines = vec![
        Line::from(vec![
            Span::styled(" Timeline", Style::default().fg(FG_PRIMARY).add_modifier(Modifier::BOLD)),
            Span::styled(
                if focused { " [FOCUS]" } else { "  Ctrl+B" },
                Style::default().fg(if focused { CYAN } else { FG_DIM }),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                format!(
                    " E{} · T{}/{} · {}S ",
                    state.metrics.epoch,
                    state.metrics.turn,
                    state.metrics.max_turns,
                    state.metrics.total_steps
                ),
                Style::default().fg(FG_PRIMARY),
            ),
            Span::styled(ledger_str, Style::default().fg(AMBER)),
        ]),
    ];
    let header = Paragraph::new(hdr_lines)
        .style(Style::default().bg(BG_SIDEBAR))
        .block(
            Block::default()
                .borders(Borders::BOTTOM)
                .border_style(Style::default().fg(BORDER_SUBTLE)),
        );
    frame.render_widget(header, parts[0]);

    // Epoch tree (wrapped + viewport-scrolled to follow bottom or focused selection)
    let tree_w = parts[1].width.max(1);
    let mut visual_tree: Vec<(Line<'static>, Option<HitTarget>)> = Vec::new();
    let mut selected_visual_row: Option<usize> = None;
    let mut flat_idx = 0usize;
    for (ep_idx, ep) in state.epochs.iter().enumerate() {
        let icon_color = if ep.active {
            EMERALD
        } else if ep.icon == "✂" {
            AMBER
        } else {
            FG_DIM
        };
        let fold_glyph = if ep.collapsed { "▸" } else { "▾" };
        let mut ep_spans = vec![
            Span::styled(format!(" {fold_glyph}"), Style::default().fg(FG_DIM)),
            Span::styled(format!("{} ", ep.icon), Style::default().fg(icon_color)),
            Span::styled(
                format!("E{} ", ep.epoch),
                Style::default()
                    .fg(if ep.active { EMERALD } else { FG_PRIMARY })
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!("{}T·{}S ", ep.turns, ep.steps), Style::default().fg(FG_DIM)),
        ];
        if ep.collapsed && !ep.children.is_empty() {
            ep_spans.push(Span::styled(
                format!("({})", ep.children.len()),
                Style::default().fg(FG_FAINT),
            ));
        } else if ep.active {
            ep_spans.push(Span::styled("active", Style::default().fg(EMERALD)));
        } else if let Some(tag) = &ep.ledger_tag {
            ep_spans.push(Span::styled(tag.clone(), Style::default().fg(AMBER)));
        }
        visual_tree.extend(wrap_tagged_lines_exact(
            vec![(Line::from(ep_spans), Some(HitTarget::TimelineEpoch(ep_idx)))],
            tree_w,
        ));

        if ep.collapsed {
            flat_idx += ep.children.len();
            visual_tree.push((Line::raw(""), None));
            continue;
        }

        let child_count = ep.children.len();
        for (child_pos, node) in ep.children.iter().enumerate() {
            let node_flat_idx = flat_idx;
            let is_sel = focused && node_flat_idx == state.selected_timeline_idx;
            let is_last_child = child_pos + 1 == child_count && !ep.active;
            if is_sel {
                selected_visual_row = Some(visual_tree.len());
            }
            flat_idx += 1;
            let row_bg = if is_sel || node.expanded { BG_TOP } else { BG_SIDEBAR };
            let tone = match node.kind {
                TimelineNodeKind::RunStart => SKY,
                TimelineNodeKind::Edit | TimelineNodeKind::ExecChanged => AMBER,
                TimelineNodeKind::ExecOk => FG_MUTED,
                TimelineNodeKind::ExecFail | TimelineNodeKind::ValidFail => ROSE,
                TimelineNodeKind::ValidPass => EMERALD,
                TimelineNodeKind::Rollback => AMBER,
                TimelineNodeKind::Merge => CYAN,
            };
            let anchor = match (node.kind, node.target_seq, node.seq) {
                (TimelineNodeKind::Rollback, Some(t), _) => format!(" →#{t}"),
                (_, _, Some(s)) => format!(" #{s}"),
                _ => String::new(),
            };
            let node_hit = Some(HitTarget::TimelineNode(node_flat_idx));
            let branch_glyph = if node.kind == TimelineNodeKind::RunStart {
                " ├─"
            } else if is_last_child {
                " └─"
            } else {
                " ├─"
            };
            let fold_glyph = if node.expanded { "▾ " } else { "▸ " };
            let prefix_w = Span::raw(branch_glyph).width() + Span::raw(fold_glyph).width();
            let anchor_w = Span::raw(&anchor).width();
            let max_label_w = (tree_w as usize).saturating_sub(prefix_w + anchor_w).max(6);
            let single_label = fit_display_width(&node.label, max_label_w);
            let mut label_style = Style::default().fg(tone).bg(row_bg);
            if node.kind == TimelineNodeKind::RunStart || node.expanded || is_sel {
                label_style = label_style.add_modifier(Modifier::BOLD);
            }
            visual_tree.push((
                Line::from(vec![
                    Span::styled(
                        branch_glyph,
                        Style::default()
                            .fg(if is_sel { CYAN } else { BORDER_SUBTLE })
                            .bg(row_bg),
                    ),
                    Span::styled(
                        fold_glyph,
                        Style::default()
                            .fg(if node.expanded { CYAN } else { FG_DIM })
                            .bg(row_bg),
                    ),
                    Span::styled(single_label, label_style),
                    Span::styled(anchor, Style::default().fg(FG_FAINT).bg(row_bg)),
                ]),
                node_hit,
            ));

            let cont_prefix = if is_last_child { "     " } else { " │   " };
            let detail_w = (tree_w as usize).saturating_sub(Span::raw(cont_prefix).width()).max(8);
            if node.expanded {
                for part in wrap_plain_to_width(&node.detail, detail_w) {
                    visual_tree.push((
                        Line::from(vec![
                            Span::styled(cont_prefix, Style::default().fg(BORDER_SUBTLE).bg(row_bg)),
                            Span::styled(part, Style::default().fg(FG_PRIMARY).bg(row_bg)),
                        ]),
                        node_hit,
                    ));
                }
                if node.target_seq.or(node.seq).is_some() {
                    visual_tree.push((
                        Line::from(vec![
                            Span::styled(cont_prefix, Style::default().fg(BORDER_SUBTLE).bg(row_bg)),
                            Span::styled("[r] rollback  [b] branch", Style::default().fg(AMBER).bg(row_bg)),
                        ]),
                        node_hit,
                    ));
                }
            }
            for bname in &node.branches {
                let btext = fit_display_width(&format!("⎇ {bname}"), detail_w);
                visual_tree.push((
                    Line::from(vec![
                        Span::styled(cont_prefix, Style::default().fg(BORDER_SUBTLE).bg(row_bg)),
                        Span::styled(btext, Style::default().fg(CYAN).bg(row_bg)),
                    ]),
                    node_hit,
                ));
            }
        }

        if ep.active {
            let live_line = match state.activity {
                ActivityMode::Thinking => {
                    if let Some(progress) = &state.running_tool_progress {
                        Line::from(vec![
                            Span::styled("  │ ", Style::default().fg(BORDER_SUBTLE)),
                            Span::styled(
                                format!("{} {}", state.spinner(), progress),
                                Style::default().fg(SKY),
                            ),
                        ])
                    } else {
                        Line::from(vec![
                            Span::styled("  │ ", Style::default().fg(BORDER_SUBTLE)),
                            Span::styled(
                                format!("{} T{} thinking {:.1}s", state.spinner(), turn_num, state.elapsed_sec()),
                                Style::default().fg(AMBER),
                            ),
                        ])
                    }
                }
                ActivityMode::Streaming => Line::from(vec![
                    Span::styled("  │ ", Style::default().fg(BORDER_SUBTLE)),
                    Span::styled(format!("▸ T{} streaming live", turn_num), Style::default().fg(EMERALD)),
                ]),
                ActivityMode::Idle | ActivityMode::Exited => Line::from(vec![
                    Span::styled("  │ ", Style::default().fg(BORDER_SUBTLE)),
                    Span::styled(format!("· T{} ready", turn_num), Style::default().fg(FG_FAINT)),
                ]),
            };
            visual_tree.extend(wrap_tagged_lines_exact(vec![(live_line, None)], tree_w));
        }
        visual_tree.push((Line::raw(""), None));
    }

    let visible_h = parts[1].height as usize;
    let total_rows = visual_tree.len();
    let max_start = total_rows.saturating_sub(visible_h);
    state.timeline_max_scroll = max_start.min(u16::MAX as usize) as u16;
    let offset_from_bottom = (state.timeline_scroll_from_bottom as usize).min(max_start);
    let mut start = max_start.saturating_sub(offset_from_bottom);
    if focused && state.timeline_follow_selection {
        if let Some(row) = selected_visual_row {
            if row < start {
                start = row;
            } else if visible_h > 0 && row >= start + visible_h {
                start = (row + 1).saturating_sub(visible_h).min(max_start);
            }
            state.timeline_scroll_from_bottom =
                max_start.saturating_sub(start).min(u16::MAX as usize) as u16;
        }
        state.timeline_follow_selection = false;
    } else {
        state.timeline_scroll_from_bottom = offset_from_bottom.min(u16::MAX as usize) as u16;
    }
    let end = (start + visible_h).min(total_rows);

    state.sidebar_area = to_pane_rect(parts[1]);
    state.sidebar_hits.clear();
    let mut tree_page: Vec<Line<'static>> = Vec::with_capacity(end - start);
    for (line, hit) in &visual_tree[start..end] {
        state.sidebar_hits.push(*hit);
        tree_page.push(line.clone());
    }

    let tree = Paragraph::new(tree_page).style(Style::default().bg(BG_SIDEBAR));
    frame.render_widget(tree, parts[1]);

    // Sidebar footer
    let footer_lines = if focused {
        if let Some((_, node)) = state.selected_timeline_node() {
            let target_seq = node.target_seq.or(node.seq);
            let pending = state
                .pending_rollback
                .as_ref()
                .filter(|p| Some(p.to_event) == target_seq);
            if let Some(preview) = pending {
                let summary = if preview.paths.is_empty() {
                    format!(" Rollback #{}: no file diffs", preview.to_event)
                } else {
                    let shown: Vec<&str> = preview.paths.iter().take(2).map(String::as_str).collect();
                    let extra = if preview.paths.len() > 2 {
                        format!(" +{}", preview.paths.len() - 2)
                    } else {
                        String::new()
                    };
                    format!(
                        " Rollback #{} ({} files): {}{}",
                        preview.to_event,
                        preview.paths.len(),
                        shown.join(", "),
                        extra
                    )
                };
                vec![
                    Line::from(Span::styled(summary, Style::default().fg(AMBER))),
                    Line::from(Span::styled(
                        " [r] Confirm rollback  [Esc] Cancel",
                        Style::default().fg(ROSE).add_modifier(Modifier::BOLD),
                    )),
                    Line::from(Span::styled(" [↑/↓] Select another node", Style::default().fg(FG_DIM))),
                ]
            } else {
                let detail_line = if let Some(last_branch) = node.branches.last() {
                    format!(" {} · --session {last_branch}", node.detail)
                } else {
                    format!(" {}", node.detail)
                };
                let actions = if target_seq.is_some() {
                    " [r] Rollback  [b] Branch  [h] Handoff"
                } else {
                    " [h] Handoff  (no checkpoint seq)"
                };
                vec![
                    Line::from(Span::styled(detail_line, Style::default().fg(FG_MUTED))),
                    Line::from(Span::styled(actions, Style::default().fg(AMBER))),
                    Line::from(Span::styled(" [↑/↓] Select  [Esc] Back", Style::default().fg(FG_DIM))),
                ]
            }
        } else {
            vec![
                Line::from(Span::styled(" No timeline nodes yet", Style::default().fg(FG_DIM))),
                Line::from(Span::styled(" [h] Handoff  [Esc] Back", Style::default().fg(AMBER))),
            ]
        }
    } else {
        vec![Line::from(vec![
            Span::styled(" L1 Working Set  ", Style::default().fg(FG_DIM)),
            Span::styled(format!("rot_gc {}%", rot_gc_pct), Style::default().fg(FG_FAINT)),
        ])]
    };
    let footer = Paragraph::new(footer_lines)
        .style(Style::default().bg(BG_SIDEBAR))
        .wrap(Wrap { trim: false })
        .block(
            Block::default()
                .borders(Borders::TOP)
                .border_style(Style::default().fg(BORDER_SUBTLE)),
        );
    frame.render_widget(footer, parts[2]);
}

fn render_input(frame: &mut Frame, area: Rect, state: &mut AppState) {
    state.input_area = PaneRect { x: area.x, y: area.y, width: area.width, height: area.height };
    let running = state.is_running();
    let label = if running { " Steer ▸ " } else { " Prompt ▸ " };
    let label_color = if running { AMBER } else { EMERALD };
    let border_color = if running {
        AMBER
    } else {
        match state.last_run_outcome {
            Some(RunOutcome::Done { .. }) => EMERALD,
            Some(RunOutcome::Failed { .. }) => ROSE,
            Some(RunOutcome::Paused { .. }) => AMBER,
            None => BORDER_SUBTLE,
        }
    };
    let placeholder = if running {
        "Running · send mid-run steer without interrupting..."
    } else if matches!(state.last_run_outcome, Some(RunOutcome::Done { .. })) {
        "Task finished · enter next prompt..."
    } else {
        "Enter prompt..."
    };

    let label_w = Span::raw(label).width();
    state.input_label_width = label_w as u16;
    let indent = " ".repeat(label_w);
    let content_w = (area.width as usize).saturating_sub(label_w).max(8);

    let mut visual_lines: Vec<Line<'static>> = Vec::new();
    let mut visual_row_cols: Vec<Vec<(u16, usize)>> = Vec::new();
    let mut cursor_vrow: usize = 0;
    let mut cursor_vcol: usize = 0;
    if state.input.is_empty() {
        visual_lines.push(Line::from(vec![
            Span::styled(label, Style::default().fg(label_color).add_modifier(Modifier::BOLD)),
            Span::styled(placeholder, Style::default().fg(FG_FAINT)),
        ]));
    } else {
        let target_byte = state.cursor_byte.min(state.input.len());
        let sel_range = state.input_selection_range();
        let mut byte_pos = 0usize;
        let mut cursor_placed = false;
        let mut is_first_row = true;

        for part in state.input.split('\n') {
            let line_start = byte_pos;
            let line_end = byte_pos + part.len();
            let mut seg_start = 0usize;
            let mut seg_w = 0usize;
            let mut rows_for_part: Vec<(usize, usize)> = Vec::new();

            for (rel_idx, ch) in part.char_indices() {
                let cw = Span::raw(ch.to_string()).width().max(1);
                if seg_w + cw > content_w && rel_idx > seg_start {
                    rows_for_part.push((seg_start, rel_idx));
                    seg_start = rel_idx;
                    seg_w = cw;
                } else {
                    seg_w += cw;
                }
            }
            rows_for_part.push((seg_start, part.len()));

            for (r_start, r_end) in rows_for_part {
                let slice = &part[r_start..r_end];
                let row_idx = visual_lines.len();
                let abs_start = line_start + r_start;
                let abs_end = line_start + r_end;
                if !cursor_placed && target_byte >= abs_start && target_byte <= abs_end {
                    cursor_vrow = row_idx;
                    cursor_vcol = Span::raw(&part[r_start..(target_byte - line_start)]).width();
                    cursor_placed = true;
                }
                let mut spans = if is_first_row {
                    is_first_row = false;
                    vec![Span::styled(
                        label,
                        Style::default().fg(label_color).add_modifier(Modifier::BOLD),
                    )]
                } else {
                    vec![Span::raw(indent.clone())]
                };
                if let Some((s_start, s_end)) = sel_range {
                    let ov_start = s_start.max(abs_start).min(abs_end) - abs_start;
                    let ov_end = s_end.max(abs_start).min(abs_end) - abs_start;
                    if ov_start < ov_end {
                        if ov_start > 0 {
                            spans.push(Span::styled(
                                slice[..ov_start].to_owned(),
                                Style::default().fg(FG_PRIMARY),
                            ));
                        }
                        spans.push(Span::styled(
                            slice[ov_start..ov_end].to_owned(),
                            Style::default().fg(FG_PRIMARY).bg(BG_SELECT),
                        ));
                        if ov_end < slice.len() {
                            spans.push(Span::styled(
                                slice[ov_end..].to_owned(),
                                Style::default().fg(FG_PRIMARY),
                            ));
                        }
                    } else {
                        spans.push(Span::styled(slice.to_owned(), Style::default().fg(FG_PRIMARY)));
                    }
                } else {
                    spans.push(Span::styled(slice.to_owned(), Style::default().fg(FG_PRIMARY)));
                }
                let mut col_map = Vec::with_capacity(slice.len() + 1);
                let mut cur_w = 0u16;
                for (rel_i, ch) in slice.char_indices() {
                    col_map.push((cur_w, abs_start + rel_i));
                    cur_w = cur_w.saturating_add(Span::raw(ch.to_string()).width().max(1) as u16);
                }
                col_map.push((cur_w, abs_end));
                visual_row_cols.push(col_map);
                visual_lines.push(Line::from(spans));
            }
            byte_pos = line_end + 1;
        }
    }

    let total_rows = visual_lines.len();
    let visible_rows = area.height.saturating_sub(1).max(1) as usize;
    let max_scroll = total_rows.saturating_sub(visible_rows);
    state.input_max_scroll = max_scroll.min(u16::MAX as usize) as u16;
    let scroll_y = if state.input_follow_tail {
        max_scroll
    } else {
        (state.input_scroll as usize).min(max_scroll)
    };
    state.input_scroll = scroll_y.min(u16::MAX as usize) as u16;

    let end_row = (scroll_y + visible_rows).min(total_rows);
    let visible_slice: Vec<Line<'static>> = visual_lines[scroll_y..end_row].to_vec();
    state.input_row_cols = if visual_row_cols.is_empty() {
        Vec::new()
    } else {
        visual_row_cols[scroll_y..end_row.min(visual_row_cols.len())].to_vec()
    };

    let mut block = Block::default()
        .borders(Borders::TOP)
        .border_style(Style::default().fg(border_color))
        .style(Style::default().bg(BG_TOP));
    if total_rows > visible_rows {
        let title = format!(" ↑/↓ {}-{}/{} lines ", scroll_y + 1, end_row, total_rows);
        block = block.title_top(Line::from(Span::styled(title, Style::default().fg(FG_DIM))).right_aligned());
    }
    let input_widget = Paragraph::new(visible_slice)
        .style(Style::default().bg(BG_TOP))
        .block(block);
    frame.render_widget(input_widget, area);

    if state.focus == FocusPane::Input
        && state.activity != ActivityMode::Exited
        && cursor_vrow >= scroll_y
        && cursor_vrow < end_row
    {
        let row_offset = (cursor_vrow - scroll_y) as u16;
        let cx = area
            .x
            .saturating_add(label_w as u16)
            .saturating_add(cursor_vcol as u16)
            .min(area.x.saturating_add(area.width.saturating_sub(1)));
        let cy = area.y.saturating_add(1).saturating_add(row_offset);
        if cy < area.y.saturating_add(area.height) {
            frame.set_cursor_position((cx, cy));
        }
    }
}

fn render_bottom_bar(frame: &mut Frame, area: Rect, state: &AppState) {
    let m = &state.metrics;
    let ctx_pct = ((m.ctx_tokens as f64 / m.ctx_window.max(1) as f64) * 100.0)
        .round()
        .clamp(0.0, 100.0) as usize;
    let filled = if m.ctx_tokens > 0 {
        ((ctx_pct + 5) / 10).clamp(1, 10)
    } else {
        0
    };
    let gauge_color = if ctx_pct >= 85 {
        ROSE
    } else if ctx_pct >= 65 {
        AMBER
    } else {
        EMERALD
    };
    let uncached_in = m.in_tokens.saturating_sub(m.cache_tokens);
    let cache_pct = if m.in_tokens > 0 {
        (m.cache_tokens as f64 / m.in_tokens as f64) * 100.0
    } else {
        0.0
    };
    let tok_text = if m.tok_per_sec <= 0.05 {
        "-- tok/s ".to_owned()
    } else if m.tok_calibrated {
        format!("{:.1} tok/s ", m.tok_per_sec)
    } else {
        format!("~{} tok/s ", m.tok_per_sec.round() as u64)
    };
    let tok_color = if m.tok_calibrated { EMERALD } else { CYAN };

    let mut row1 = vec![
        Span::styled(" Ctx ", Style::default().fg(FG_DIM)),
        Span::styled("▓".repeat(filled), Style::default().fg(gauge_color)),
        Span::styled("░".repeat(10 - filled), Style::default().fg(BORDER_SUBTLE)),
        Span::styled(format!(" {ctx_pct}% "), Style::default().fg(FG_PRIMARY)),
        Span::styled(
            format!(
                "({}/{}) ",
                format_compact_tokens(m.ctx_tokens),
                format_compact_tokens(m.ctx_window as u64)
            ),
            Style::default().fg(FG_DIM),
        ),
        Span::styled("· ", Style::default().fg(FG_FAINT)),
        Span::styled(format!("In {} ", format_compact_tokens(uncached_in)), Style::default().fg(FG_MUTED)),
        Span::styled(
            format!("Cache {} ", format_compact_tokens(m.cache_tokens)),
            Style::default().fg(FG_MUTED),
        ),
        Span::styled(format!("({cache_pct:.1}%) "), Style::default().fg(EMERALD)),
        Span::styled(format!("Out {}", format_compact_tokens(m.out_tokens)), Style::default().fg(FG_MUTED)),
    ];

    let left_len: usize = row1.iter().map(Span::width).sum();
    let pad = (area.width as usize).saturating_sub(left_len + Span::raw(&tok_text).width());
    if pad > 0 {
        row1.push(Span::raw(" ".repeat(pad)));
    }
    row1.push(Span::styled(
        tok_text,
        Style::default().fg(tok_color).add_modifier(Modifier::BOLD),
    ));

    let hints = if state.is_running() {
        " Enter steer · Esc stop · Drag/Ctrl+Y copy · Click/Tab tools · Click/Ctrl+T timeline · Ctrl+C quit"
    } else {
        " Enter send · Esc stop · Drag/Ctrl+Y copy · Click/Tab tools · Click/Ctrl+T timeline · Ctrl+C quit"
    };
    let row2 = Line::from(Span::styled(hints, Style::default().fg(FG_FAINT)));

    let bar = Paragraph::new(vec![Line::from(row1), row2])
        .style(Style::default().bg(BG_BOTTOM))
        .block(
            Block::default()
                .borders(Borders::TOP)
                .border_style(Style::default().fg(BORDER_SUBTLE))
                .style(Style::default().bg(BG_BOTTOM)),
        );
    frame.render_widget(bar, area);
}

fn render_markdown_lines(text: &str, streaming: bool) -> Vec<Line<'static>> {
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

fn parse_inline_spans(text: &str) -> Vec<Span<'static>> {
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

fn line_plain_text(line: &Line<'_>) -> String {
    let mut out = String::new();
    for span in &line.spans {
        out.push_str(span.content.as_ref());
    }
    out
}

fn apply_selection_highlight(page: &mut [Line<'static>], sel: TextSelection) {
    if page.is_empty() {
        return;
    }
    let ((c0, r0), (c1, r1)) = sel.normalized();
    let last_row = page.len().saturating_sub(1);
    let start_row = (r0 as usize).min(last_row);
    let end_row = (r1 as usize).min(last_row);
    let sel_style = Style::default().bg(BG_SELECT).fg(FG_SELECT);

    for (row_idx, line) in page.iter_mut().enumerate().take(end_row + 1).skip(start_row) {
        let col_start = if row_idx == start_row { c0 as usize } else { 0 };
        let col_end = if row_idx == end_row { c1 as usize } else { usize::MAX };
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

fn wrap_tagged_lines_exact(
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

fn wrap_lines_exact(lines: Vec<Line<'static>>, width: u16) -> Vec<Line<'static>> {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::WireEvent;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn sample_state() -> AppState {
        let mut state = AppState::new();
        state.apply_wire(WireEvent::SessionReady {
            session: "render-test".to_owned(),
            cwd: "C:/repo".to_owned(),
            model: "stub-model".to_owned(),
            context_window: 128_000,
            max_turns: 50,
            rot_gc_pct: 40,
        });
        state.apply_wire(WireEvent::TurnStart { turn: 1 });
        state.apply_wire(WireEvent::ReasoningDelta { delta: "weighing the options".to_owned() });
        state.apply_wire(WireEvent::TextDelta {
            delta: "Answer with **bold**, `code`, and a trailing 🚀".to_owned(),
        });
        state.apply_wire(WireEvent::ToolCall {
            turn: 1,
            event_seq: 10,
            checkpoint_seq: None,
            workspace_changed: false,
            name: "read".to_owned(),
            arguments: r#"{"path":"src/main.rs"}"#.to_owned(),
            status: "ok".to_owned(),
            delivery: Some("folded".to_owned()),
            result_ref: Some("r1".to_owned()),
            error_code: None,
            response_bytes: 2048,
            duration_ms: 12,
        });
        state.apply_wire(WireEvent::ToolCall {
            turn: 1,
            event_seq: 12,
            checkpoint_seq: Some(11),
            workspace_changed: false,
            name: "validate".to_owned(),
            arguments: r#"{"check":"unit"}"#.to_owned(),
            status: "failed".to_owned(),
            delivery: None,
            result_ref: Some("r2".to_owned()),
            error_code: Some("FAILED".to_owned()),
            response_bytes: 64,
            duration_ms: 120,
        });
        state.apply_wire(WireEvent::TurnComplete {
            input_tokens: 10_000,
            cached_input_tokens: 8_500,
            output_tokens: 200,
            latency_ms: 2_500,
        });
        state.apply_wire(WireEvent::Handoff {
            epoch: 1,
            trigger: "manual".to_owned(),
            degraded: false,
            seed_bytes: 900,
            ledger_tag: Some("D1/X0".to_owned()),
        });
        state.apply_wire(WireEvent::InspectResult {
            result_ref: "r1".to_owned(),
            status: "ok".to_owned(),
            content: Some("  1 | fn main() {}".to_owned()),
            error: None,
            truncated: false,
        });
        state.apply_wire(WireEvent::RunEnd {
            status: "ok".to_owned(),
            reason: None,
            wall_ms: 1_200,
        });
        state
    }

    fn render_at(width: u16, height: u16, state: &mut AppState) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, state)).unwrap();
        let buffer = terminal.backend().buffer();
        let area = buffer.area();
        let mut out = String::new();
        for y in 0..area.height {
            for x in 0..area.width {
                out.push_str(buffer[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn draws_all_panes_at_common_and_tiny_sizes() {
        let mut state = sample_state();
        let wide = render_at(120, 36, &mut state);
        assert!(wide.contains("SourceHarness"));
        assert!(wide.contains("DONE"));
        assert!(wide.contains("Timeline"));
        assert!(wide.contains("Prompt"));
        assert!(wide.contains("stub-model"));

        // Sidebar open but too narrow: conversation must reclaim the full width.
        state.sidebar_open = true;
        let narrow = render_at(60, 20, &mut state);
        assert!(narrow.contains("SourceHarness"));
        let tiny = render_at(40, 12, &mut state);
        assert!(!tiny.trim().is_empty());

        // Focused timeline pane with an expanded tool detail.
        state.focus = FocusPane::Timeline;
        let _ = state.toggle_selected_tool_detail();
        let focused = render_at(100, 30, &mut state);
        assert!(focused.contains("Timeline"));
    }

    #[test]
    fn inline_spans_survive_unbalanced_markup() {
        let spans = parse_inline_spans("`open **bold** tail **unclosed");
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("tail"));
        let spans = parse_inline_spans("plain `code` **bold** end");
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(text.contains("code") && text.contains("bold") && text.contains("end"));
    }

    fn rendered_with_activity(activity: ActivityMode, outcome: Option<RunOutcome>) -> String {
        let mut state = sample_state();
        state.activity = activity;
        state.last_run_outcome = outcome;
        render_at(160, 36, &mut state)
    }

    #[test]
    fn top_bar_badge_names_the_run_state() {
        let running = rendered_with_activity(ActivityMode::Thinking, None);
        assert!(running.contains("RUNNING"), "no RUNNING badge:\n{running}");
        let streaming = rendered_with_activity(ActivityMode::Streaming, None);
        assert!(streaming.contains("STREAMING"), "no STREAMING badge:\n{streaming}");
        let exited = rendered_with_activity(ActivityMode::Exited, None);
        assert!(exited.contains("DISCONNECTED"), "no DISCONNECTED badge:\n{exited}");
        let idle = rendered_with_activity(ActivityMode::Idle, None);
        assert!(idle.contains("IDLE"), "no IDLE badge:\n{idle}");

        let done = rendered_with_activity(
            ActivityMode::Idle,
            Some(RunOutcome::Done { wall_ms: 1_200, turns: 2, steps: 5 }),
        );
        assert!(done.contains("DONE 1.2s"), "no DONE badge with duration:\n{done}");
        assert!(
            done.contains("Finished in 1.2s (2T · 5S)"),
            "done line should report turns and steps:\n{done}"
        );

        let failed = rendered_with_activity(ActivityMode::Idle, Some(RunOutcome::Failed { wall_ms: 900 }));
        assert!(failed.contains("FAILED 0.9s"), "no FAILED badge with duration:\n{failed}");
        assert!(
            failed.contains("Last run failed"),
            "failed line missing:\n{failed}"
        );

        let paused = rendered_with_activity(ActivityMode::Idle, Some(RunOutcome::Paused { round: 3 }));
        assert!(paused.contains("PAUSED"), "no PAUSED badge:\n{paused}");
        assert!(paused.contains("Paused at T3"), "paused line missing round:\n{paused}");
    }

    #[test]
    fn wrap_lines_exact_never_exceeds_viewport_width_and_keeps_tail() {
        let lines = vec![
            Line::raw(""),
            Line::from("杭州今天天气晴朗温度二十二度湿度百分之四十七风速八公里每小时"),
        ];
        let wrapped = wrap_lines_exact(lines, 20);
        // 28 CJK chars = 56 cols; at width 20 -> 3 visual rows + 1 empty line = 4 rows.
        assert_eq!(wrapped.len(), 4);
        assert!(wrapped.iter().all(|l| l.width() <= 20));
        assert!(wrapped.last().unwrap().to_string().ends_with("每小时"));
    }

    #[test]
    fn conversation_pane_scrolls_between_the_true_head_and_tail() {
        let mut state = sample_state();
        state.sidebar_open = false;
        state.entries.clear();
        for i in 0..40 {
            state.entries.push(ConversationEntry::Assistant {
                text: format!("L{i:02} 杭州今天天气晴朗温度二十二度湿度百分之四十七风速八公里每小时"),
                streaming: false,
            });
        }

        state.scroll_from_bottom = 0;
        let tail = render_at(60, 20, &mut state);
        assert!(tail.contains("L39"), "tail of the log must stay visible");

        state.scroll_from_bottom = u16::MAX;
        let head = render_at(60, 20, &mut state);
        assert!(head.contains("L00"), "scrolling up must reach the first line");
        assert!(!head.contains("L39"));
    }

    #[test]
    fn sidebar_scrolls_to_latest_nodes_when_unfocused() {
        let mut state = sample_state();
        for i in 1..=30 {
            state.apply_wire(WireEvent::ToolCall {
                turn: 2,
                event_seq: 100 + i * 2,
                checkpoint_seq: Some(99 + i * 2),
                workspace_changed: true,
                name: "edit".to_owned(),
                arguments: format!(r#"{{"path":"src/file_{i:02}.rs"}}"#),
                status: "ok".to_owned(),
                delivery: None,
                result_ref: None,
                error_code: None,
                response_bytes: 32,
                duration_ms: 4,
            });
        }
        let rendered = render_at(110, 22, &mut state);
        assert!(rendered.contains("file_30.rs"), "latest timeline node must stay visible");

        // Scrolling timeline up must reach earlier nodes independently of selection/focus.
        state.scroll_timeline(100);
        let top_view = render_at(110, 22, &mut state);
        assert!(top_view.contains("E0"), "scrolling timeline up must reach the top epoch");
        assert!(!top_view.contains("file_30.rs"));

        // Scrolling back down must immediately return toward the latest nodes.
        state.scroll_timeline(-100);
        let bottom_view = render_at(110, 22, &mut state);
        assert!(bottom_view.contains("file_30.rs"));
    }

    #[test]
    fn mouse_hit_maps_cover_tool_groups_timeline_nodes_and_selection_copy() {
        let mut state = sample_state();
        let _ = render_at(120, 36, &mut state);

        // Conversation hit map must expose the ToolGroup header and allow expanding it.
        let tg_hit = state
            .convo_hits
            .iter()
            .flatten()
            .copied()
            .find(|h| matches!(h, HitTarget::ToolGroupHeader(_)));
        let Some(HitTarget::ToolGroupHeader(entry_idx)) = tg_hit else {
            panic!("expected ToolGroupHeader in convo_hits");
        };
        state.toggle_tool_group_at(entry_idx);
        let _ = render_at(120, 36, &mut state);
        let tool_hit = state
            .convo_hits
            .iter()
            .flatten()
            .copied()
            .find(|h| matches!(h, HitTarget::ToolItem { .. }));
        assert!(tool_hit.is_some(), "expanded tool group must expose ToolItem hit targets");

        // Timeline hit map must expose Epoch and Node targets and expand node details on click.
        let node_hit = state
            .sidebar_hits
            .iter()
            .flatten()
            .copied()
            .find(|h| matches!(h, HitTarget::TimelineNode(_)));
        let Some(HitTarget::TimelineNode(flat_idx)) = node_hit else {
            panic!("expected TimelineNode in sidebar_hits");
        };
        state.click_timeline_node(flat_idx);
        let expanded_view = render_at(120, 36, &mut state);
        assert!(expanded_view.contains("[r] rollback"), "clicked timeline node must expand inline");

        // Selection over a rendered conversation line must extract exact text.
        let answer_row = state
            .convo_visible_lines
            .iter()
            .position(|l| l.contains("Answer with"))
            .expect("answer row visible") as u16;
        state.selection = Some(TextSelection {
            anchor: (1, answer_row),
            cursor: (12, answer_row),
            dragging: false,
        });
        let copied = state.extract_selection_text().expect("selection text");
        assert_eq!(copied, "Answer with");
    }

    #[test]
    fn cjk_cursor_uses_display_width() {
        assert_eq!(Span::raw("没看懂啊为什么").width(), 14);
        assert_eq!(Span::raw(" Prompt ▸ ").width(), 10);
    }

    #[test]
    fn selection_ending_at_the_next_rows_start_drops_the_empty_tail() {
        let mut state = sample_state();
        state.convo_visible_lines = vec!["alpha".to_owned(), "beta".to_owned(), "gamma".to_owned()];

        // Released at column 0 of the row after the selection: no trailing newline.
        state.selection = Some(TextSelection {
            anchor: (2, 0),
            cursor: (0, 2),
            dragging: false,
        });
        assert_eq!(state.extract_selection_text().as_deref(), Some("pha\nbeta"));

        // Released below the last rendered row: that row stays whole instead of ending early.
        state.selection = Some(TextSelection {
            anchor: (1, 0),
            cursor: (9, 3),
            dragging: false,
        });
        assert_eq!(
            state.extract_selection_text().as_deref(),
            Some("lpha\nbeta\ngamma")
        );
    }

    #[test]
    fn pointer_rows_translate_into_pane_hit_targets() {
        use crate::state::PointerPane;

        let mut state = sample_state();
        let _ = render_at(120, 36, &mut state);

        let sidebar_col = state.sidebar_area.x + 1;
        for offset in [0usize, 1, 2] {
            let row = state.sidebar_area.y + offset as u16;
            assert_eq!(state.pointer_pane(sidebar_col, row), PointerPane::Sidebar);
            assert_eq!(
                state.hit_at(sidebar_col, row),
                state.sidebar_hits.get(offset).copied().flatten()
            );
        }
        assert!(state
            .sidebar_hits
            .iter()
            .flatten()
            .any(|h| matches!(h, HitTarget::TimelineEpoch(_))));

        let convo_col = state.convo_area.x + 1;
        let convo_row = state.convo_area.y + 2;
        assert_eq!(
            state.pointer_pane(convo_col, convo_row),
            PointerPane::Conversation
        );
        assert_eq!(
            state.hit_at(convo_col, convo_row),
            state.convo_hits.get(2).copied().flatten()
        );

        // Rows past the frame belong to neither pane, so they resolve to no target.
        assert_eq!(state.pointer_pane(convo_col, 200), PointerPane::Outside);
        assert_eq!(state.hit_at(convo_col, 200), None);
    }
}

use crate::scrollbar::ScrollbarGeometry;
use crate::state::{
    ActivityMode, AppState, FocusPane, HitTarget, PaneRect, TimelineChildNode, TimelineNodeKind,
    TimelineTreeRow,
};
use super::{BG_TOP, BG_SIDEBAR, BORDER_SUBTLE, FG_PRIMARY, FG_MUTED, FG_DIM, FG_FAINT, EMERALD, CYAN, SKY, AMBER, ROSE, to_pane_rect};
use super::text::{fit_display_width, wrap_plain_to_width, wrap_tagged_lines_exact};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Frame;

fn node_tone(kind: TimelineNodeKind) -> Color {
    match kind {
        TimelineNodeKind::RunStart => SKY,
        TimelineNodeKind::Edit | TimelineNodeKind::ExecChanged => AMBER,
        TimelineNodeKind::ExecOk => FG_MUTED,
        TimelineNodeKind::ExecFail | TimelineNodeKind::ValidFail => ROSE,
        TimelineNodeKind::ValidPass => EMERALD,
        TimelineNodeKind::Rollback => AMBER,
        TimelineNodeKind::Merge => CYAN,
    }
}

fn node_anchor(node: &TimelineChildNode) -> String {
    match (node.kind, node.target_seq, node.seq) {
        (TimelineNodeKind::Rollback, Some(target), _) => format!(" →#{target}"),
        (_, _, Some(seq)) => format!(" #{seq}"),
        _ => String::new(),
    }
}

fn node_row_bg(node: &TimelineChildNode, is_selected: bool) -> Color {
    if is_selected || node.expanded {
        BG_TOP
    } else {
        BG_SIDEBAR
    }
}

fn branch_label(state: &AppState, name: &str) -> String {
    let mut label = name.to_owned();
    if let Some(meta) = state.branch_meta.get(name) {
        if meta.steps > 0 {
            label.push_str(&format!(" · {}S", meta.steps));
        }
        if let Some(lesson) = meta
            .lesson
            .as_deref()
            .map(str::trim)
            .filter(|lesson| !lesson.is_empty())
        {
            let first = lesson.lines().next().unwrap_or(lesson);
            label.push_str(&format!(" · {first}"));
        }
    }
    label
}

#[allow(clippy::too_many_arguments)]
fn push_node_rows(
    visual_tree: &mut Vec<(Line<'static>, Option<HitTarget>)>,
    node: &TimelineChildNode,
    flat_idx: usize,
    is_selected: bool,
    tree_w: usize,
    prefix_spans: Vec<Span<'static>>,
    prefix_width: usize,
    detail_prefix: &str,
) {
    let row_bg = node_row_bg(node, is_selected);
    let anchor = node_anchor(node);
    let anchor_w = Span::raw(&anchor).width();
    let max_label_w = tree_w
        .saturating_sub(prefix_width + anchor_w)
        .max(1);
    let single_label = fit_display_width(&node.label, max_label_w);
    let mut label_style = Style::default().fg(node_tone(node.kind)).bg(row_bg);
    if node.kind == TimelineNodeKind::RunStart || node.expanded || is_selected {
        label_style = label_style.add_modifier(Modifier::BOLD);
    }
    let mut spans = prefix_spans;
    spans.push(Span::styled(single_label, label_style));
    spans.push(Span::styled(
        anchor,
        Style::default().fg(FG_FAINT).bg(row_bg),
    ));
    visual_tree.push((Line::from(spans), Some(HitTarget::TimelineNode(flat_idx))));

    if node.expanded {
        let detail_w = tree_w
            .saturating_sub(Span::raw(detail_prefix).width())
            .max(4);
        for part in wrap_plain_to_width(&node.detail, detail_w) {
            visual_tree.push((
                Line::from(vec![
                    Span::styled(
                        detail_prefix.to_owned(),
                        Style::default().fg(BORDER_SUBTLE).bg(row_bg),
                    ),
                    Span::styled(part, Style::default().fg(FG_PRIMARY).bg(row_bg)),
                ]),
                Some(HitTarget::TimelineNode(flat_idx)),
            ));
        }
        if node.target_seq.or(node.seq).is_some() {
            let hint = fit_display_width(
                "[r] rollback  [b] branch+go  [B] branch",
                detail_w,
            );
            visual_tree.push((
                Line::from(vec![
                    Span::styled(
                        detail_prefix.to_owned(),
                        Style::default().fg(BORDER_SUBTLE).bg(row_bg),
                    ),
                    Span::styled(hint, Style::default().fg(AMBER).bg(row_bg)),
                ]),
                Some(HitTarget::TimelineNode(flat_idx)),
            ));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn push_branch_row(
    visual_tree: &mut Vec<(Line<'static>, Option<HitTarget>)>,
    state: &AppState,
    name: &str,
    parent_flat_idx: usize,
    branch_idx: usize,
    is_last_branch: bool,
    continues_trunk: bool,
    tree_w: usize,
) {
    let base = if continues_trunk { " │ " } else { "   " };
    let connector = if is_last_branch { "╰─" } else { "├─" };
    let prefix = format!("{base}{connector}⎇ ");
    let label = branch_label(state, name);
    let max_w = tree_w
        .saturating_sub(Span::raw(&prefix).width())
        .max(1);
    let fitted = fit_display_width(&label, max_w);
    visual_tree.push((
        Line::from(vec![
            Span::styled(prefix, Style::default().fg(CYAN)),
            Span::styled(fitted, Style::default().fg(CYAN)),
        ]),
        Some(HitTarget::TimelineBranch {
            flat_idx: parent_flat_idx,
            branch_idx,
        }),
    ));
}

fn push_epoch_footer(
    visual_tree: &mut Vec<(Line<'static>, Option<HitTarget>)>,
    tree_w: usize,
    state: &AppState,
    active: bool,
    collapsed: bool,
) {
    let turn_num = state.metrics.turn;
    if active && !collapsed {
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
                            format!(
                                "{} T{} thinking {:.1}s",
                                state.spinner(),
                                turn_num,
                                state.elapsed_sec()
                            ),
                            Style::default().fg(AMBER),
                        ),
                    ])
                }
            }
            ActivityMode::Streaming => Line::from(vec![
                Span::styled("  │ ", Style::default().fg(BORDER_SUBTLE)),
                Span::styled(
                    format!("▸ T{} streaming live", turn_num),
                    Style::default().fg(EMERALD),
                ),
            ]),
            ActivityMode::Idle | ActivityMode::Exited => Line::from(vec![
                Span::styled("  │ ", Style::default().fg(BORDER_SUBTLE)),
                Span::styled(
                    format!("· T{} ready", turn_num),
                    Style::default().fg(FG_FAINT),
                ),
            ]),
        };
        visual_tree.extend(wrap_tagged_lines_exact(vec![(live_line, None)], tree_w as u16));
    }
    visual_tree.push((Line::raw(""), None));
}

pub(super) fn render_sidebar(frame: &mut Frame, area: Rect, state: &mut AppState) {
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
                if state.metrics.max_turns == 0 {
                    format!(
                        " E{} · T{} · {}S ",
                        state.metrics.epoch, state.metrics.turn, state.metrics.total_steps
                    )
                } else {
                    format!(
                        " E{} · T{}/{} · {}S ",
                        state.metrics.epoch,
                        state.metrics.turn,
                        state.metrics.max_turns,
                        state.metrics.total_steps
                    )
                },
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

    // Epoch tree (wrapped + viewport-scrolled to follow bottom or focused selection). The last
    // column is reserved for the scroll lane, so the layout does not flip when a thumb
    // appears; the lane is only painted while the tree overflows.
    let tree_w = parts[1].width.saturating_sub(1).max(1) as usize;
    let flat_nodes: Vec<TimelineChildNode> = state
        .flat_timeline_nodes()
        .into_iter()
        .map(|(_, node)| node.clone())
        .collect();
    let tree_rows = state.build_timeline_tree_rows();
    let mut visual_tree: Vec<(Line<'static>, Option<HitTarget>)> = Vec::new();
    let mut selected_visual_row: Option<usize> = None;
    let mut current_epoch: Option<usize> = None;

    for row in tree_rows {
        match row {
            TimelineTreeRow::EpochHeader { epoch_idx } => {
                if let Some(prev) = current_epoch.replace(epoch_idx) {
                    let ep = &state.epochs[prev];
                    push_epoch_footer(
                        &mut visual_tree,
                        tree_w,
                        state,
                        ep.active,
                        ep.collapsed,
                    );
                }
                let ep = &state.epochs[epoch_idx];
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
                    Span::styled(
                        format!("{}T·{}S ", ep.turns, ep.steps),
                        Style::default().fg(FG_DIM),
                    ),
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
                    vec![(
                        Line::from(ep_spans),
                        Some(HitTarget::TimelineEpoch(epoch_idx)),
                    )],
                    tree_w as u16,
                ));
            }
            TimelineTreeRow::TrunkNode {
                flat_idx,
                is_last_in_epoch,
                has_forks_below,
                ..
            } => {
                let Some(node) = flat_nodes.get(flat_idx) else {
                    continue;
                };
                let is_selected = focused && flat_idx == state.selected_timeline_idx;
                if is_selected {
                    selected_visual_row = Some(visual_tree.len());
                }
                let row_bg = node_row_bg(node, is_selected);
                let lead = if node.kind == TimelineNodeKind::RunStart || !is_last_in_epoch
                {
                    " ├"
                } else {
                    " └"
                };
                let connector = format!("{lead}{}", if has_forks_below { "┬" } else { "─" });
                let fold = if node.expanded { "▾ " } else { "▸ " };
                let connector_color = if has_forks_below || is_selected {
                    CYAN
                } else {
                    BORDER_SUBTLE
                };
                let prefix_spans = vec![
                    Span::styled(
                        connector.clone(),
                        Style::default().fg(connector_color).bg(row_bg),
                    ),
                    Span::styled(
                        fold,
                        Style::default()
                            .fg(if node.expanded { CYAN } else { FG_DIM })
                            .bg(row_bg),
                    ),
                ];
                let prefix_width = Span::raw(&connector).width() + Span::raw(fold).width();
                let detail_prefix = if is_last_in_epoch { "     " } else { " │   " };
                push_node_rows(
                    &mut visual_tree,
                    node,
                    flat_idx,
                    is_selected,
                    tree_w,
                    prefix_spans,
                    prefix_width,
                    detail_prefix,
                );
            }
            TimelineTreeRow::DiscardedGroupHeader {
                rollback_seq,
                rollback_flat_idx: _,
                target_seq,
                step_count,
                expanded,
                continues_trunk,
            } => {
                let branch_count = state.discarded_group_branch_count(rollback_seq);
                let base = if continues_trunk { " │ " } else { "   " };
                let glyph = if expanded { "╰─▾ " } else { "╰─▸ " };
                let prefix = format!("{base}{glyph}");
                let branch_note = if branch_count == 0 {
                    String::new()
                } else if branch_count == 1 {
                    " · 1 branch".to_owned()
                } else {
                    format!(" · {branch_count} branches")
                };
                let prefix_width = Span::raw(&prefix).width();
                let max_w = tree_w.saturating_sub(prefix_width).max(1);
                let full_label =
                    format!("✗ discarded ({step_count}S{branch_note}) →#{target_seq}");
                let label_style = Style::default()
                    .fg(if expanded { AMBER } else { FG_DIM })
                    .add_modifier(Modifier::BOLD);
                let hit = Some(HitTarget::TimelineDiscardedGroup(rollback_seq));
                if Span::raw(&full_label).width() <= max_w {
                    let fitted = fit_display_width(&full_label, max_w);
                    visual_tree.push((
                        Line::from(vec![
                            Span::styled(prefix, Style::default().fg(FG_DIM)),
                            Span::styled(fitted, label_style),
                        ]),
                        hit,
                    ));
                } else {
                    // The sidebar is narrow by design. Wrap rather than cut off the branch
                    // count and target, so a hidden child branch can always be found here.
                    let head = fit_display_width(
                        &format!("✗ discarded ({step_count}S)"),
                        max_w,
                    );
                    visual_tree.push((
                        Line::from(vec![
                            Span::styled(prefix, Style::default().fg(FG_DIM)),
                            Span::styled(head, label_style),
                        ]),
                        hit,
                    ));
                    let tail = if branch_count > 0 {
                        format!(
                            "· {branch_count} branch{} →#{target_seq}",
                            if branch_count == 1 { "" } else { "es" }
                        )
                    } else {
                        format!("→#{target_seq}")
                    };
                    let tail = fit_display_width(&tail, max_w);
                    visual_tree.push((
                        Line::from(vec![
                            Span::styled(" ".repeat(prefix_width), Style::default().fg(FG_DIM)),
                            Span::styled(tail, label_style),
                        ]),
                        hit,
                    ));
                }
            }
            TimelineTreeRow::DiscardedChildNode {
                flat_idx,
                is_last_in_group,
                continues_trunk,
            } => {
                let Some(node) = flat_nodes.get(flat_idx) else {
                    continue;
                };
                let is_selected = focused && flat_idx == state.selected_timeline_idx;
                if is_selected {
                    selected_visual_row = Some(visual_tree.len());
                }
                let row_bg = node_row_bg(node, is_selected);
                let group_base = if continues_trunk { " │ " } else { "   " };
                let prefix = format!(
                    "{group_base}  {}",
                    if is_last_in_group { "╰─ " } else { "├─ " }
                );
                let prefix_width = Span::raw(&prefix).width();
                let prefix_span = Span::styled(
                    prefix,
                    Style::default()
                        .fg(if is_selected { CYAN } else { BORDER_SUBTLE })
                        .bg(row_bg),
                );
                let detail_prefix = format!(
                    "{group_base}  {}",
                    if is_last_in_group { "   " } else { "│  " }
                );
                push_node_rows(
                    &mut visual_tree,
                    node,
                    flat_idx,
                    is_selected,
                    tree_w,
                    vec![prefix_span],
                    prefix_width,
                    &detail_prefix,
                );
            }
            TimelineTreeRow::BranchLeaf {
                parent_flat_idx,
                branch_idx,
                name,
                is_last_branch,
                continues_trunk,
            } => {
                push_branch_row(
                    &mut visual_tree,
                    state,
                    &name,
                    parent_flat_idx,
                    branch_idx,
                    is_last_branch,
                    continues_trunk,
                    tree_w,
                );
            }
        }
    }
    if let Some(prev) = current_epoch {
        let ep = &state.epochs[prev];
        push_epoch_footer(
            &mut visual_tree,
            tree_w,
            state,
            ep.active,
            ep.collapsed,
        );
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

    if max_start > 0 && parts[1].width > 1 && parts[1].height > 1 {
        let track = PaneRect {
            x: parts[1].x.saturating_add(parts[1].width.saturating_sub(1)),
            y: parts[1].y,
            width: 1,
            height: parts[1].height,
        };
        if let Some(geometry) = ScrollbarGeometry::layout(track, total_rows, visible_h, start) {
            super::draw_scroll_column(frame.buffer_mut(), geometry);
            state.timeline_scrollbar = Some(geometry);
        }
    }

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

use super::text::fit_display_width;
use super::{
    to_pane_rect, AMBER, BG_MAIN, BG_SELECT, BG_SIDEBAR, BG_TOP, BORDER_SUBTLE, CYAN, EMERALD,
    FG_DIM, FG_FAINT, FG_MUTED, FG_PRIMARY, FG_SELECT, ROSE, SKY,
};
use crate::state::{AppState, PaneRect, SessionModalMode};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
use ratatui::Frame;
use source_harness::session::SessionStatus;
use std::time::{SystemTime, UNIX_EPOCH};

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_048_576 {
        format!("{:.1}M", bytes as f64 / 1_048_576.0)
    } else if bytes >= 1024 {
        format!("{:.1}K", bytes as f64 / 1024.0)
    } else {
        format!("{bytes}B")
    }
}

fn format_age(updated_ms: u64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let secs = now.saturating_sub(updated_ms) / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else if secs < 86_400 {
        format!("{}h", secs / 3600)
    } else {
        format!("{}d", secs / 86_400)
    }
}

fn centered_modal_rect(area: Rect) -> Rect {
    let w = ((area.width as usize * 80) / 100)
        .clamp(46, 96)
        .min(area.width.saturating_sub(2) as usize)
        .max(20.min(area.width as usize)) as u16;
    let h = ((area.height as usize * 76) / 100)
        .clamp(12, 28)
        .min(area.height.saturating_sub(2) as usize)
        .max(8.min(area.height as usize)) as u16;
    let x = area.x + area.width.saturating_sub(w) / 2;
    let y = area.y + area.height.saturating_sub(h) / 2;
    Rect::new(x, y, w, h)
}

pub(super) fn render_sessions_modal(frame: &mut Frame, area: Rect, state: &mut AppState) {
    let modal = centered_modal_rect(area);
    state.session_picker.modal_area = to_pane_rect(modal);
    state.session_picker.list_area = PaneRect::default();
    state.session_picker.row_hits.clear();

    frame.render_widget(Clear, modal);

    let rows = state.visible_session_rows();
    let total = rows.len();
    let archived_tag = if state.session_picker.include_archived {
        " +archived"
    } else {
        ""
    };
    let title = format!(" Sessions ({total}{archived_tag}) ");

    let outer = Block::default()
        .title(Span::styled(
            title,
            Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
        ))
        .borders(Borders::ALL)
        .border_style(Style::default().fg(CYAN))
        .style(Style::default().bg(BG_SIDEBAR));
    let inner = outer.inner(modal);
    frame.render_widget(outer, modal);

    if inner.height < 4 || inner.width < 12 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2), // Filter / inline prompt bar
            Constraint::Min(1),    // Scrollable session tree list
            Constraint::Length(2), // Footer keyhints
        ])
        .split(inner);

    // Top bar: filter or active inline prompt / delete confirmation
    let top_line = match &state.session_picker.mode {
        SessionModalMode::Browse => {
            if state.session_picker.filter.is_empty() {
                Line::from(vec![
                    Span::styled(" Filter: ", Style::default().fg(CYAN)),
                    Span::styled(
                        "Type to filter by name, title, or model…",
                        Style::default().fg(FG_FAINT),
                    ),
                ])
            } else {
                Line::from(vec![
                    Span::styled(" Filter: ", Style::default().fg(CYAN)),
                    Span::styled(
                        state.session_picker.filter.as_str(),
                        Style::default().fg(FG_PRIMARY).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled("▌", Style::default().fg(CYAN)),
                ])
            }
        }
        SessionModalMode::NewInput(buf) => Line::from(vec![
            Span::styled(
                " New session (blank=auto): ",
                Style::default().fg(EMERALD).add_modifier(Modifier::BOLD),
            ),
            Span::styled(buf.as_str(), Style::default().fg(FG_PRIMARY)),
            Span::styled("▌", Style::default().fg(EMERALD)),
        ]),
        SessionModalMode::RenameInput { target, input } => Line::from(vec![
            Span::styled(
                format!(" Rename `{target}` → "),
                Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
            ),
            Span::styled(input.as_str(), Style::default().fg(FG_PRIMARY)),
            Span::styled("▌", Style::default().fg(AMBER)),
        ]),
        SessionModalMode::TitleInput { target, input } => Line::from(vec![
            Span::styled(
                format!(" Title `{target}`: "),
                Style::default().fg(SKY).add_modifier(Modifier::BOLD),
            ),
            Span::styled(input.as_str(), Style::default().fg(FG_PRIMARY)),
            Span::styled("▌", Style::default().fg(SKY)),
        ]),
        SessionModalMode::ConfirmDelete { target } => Line::from(vec![
            Span::styled(
                format!(" Delete `{target}`? "),
                Style::default().fg(ROSE).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "[Ctrl+D / Enter] Confirm delete  [Esc] Cancel",
                Style::default().fg(FG_PRIMARY).bg(ROSE),
            ),
        ]),
    };

    let filter_bar = Paragraph::new(top_line)
        .style(Style::default().bg(BG_TOP))
        .block(
            Block::default()
                .borders(Borders::BOTTOM)
                .border_style(Style::default().fg(BORDER_SUBTLE))
                .style(Style::default().bg(BG_TOP)),
        );
    frame.render_widget(filter_bar, chunks[0]);

    // Session list body
    let list_area = chunks[1];
    state.session_picker.list_area = to_pane_rect(list_area);
    let visible_h = list_area.height as usize;

    if total > 0 {
        state.session_picker.selected_idx = state.session_picker.selected_idx.min(total - 1);
    } else {
        state.session_picker.selected_idx = 0;
    }
    let sel = state.session_picker.selected_idx;
    if visible_h > 0 {
        if sel < state.session_picker.scroll_offset {
            state.session_picker.scroll_offset = sel;
        } else if sel >= state.session_picker.scroll_offset + visible_h {
            state.session_picker.scroll_offset = sel + 1 - visible_h;
        }
        let max_off = total.saturating_sub(visible_h);
        state.session_picker.scroll_offset = state.session_picker.scroll_offset.min(max_off);
    }

    let mut list_lines: Vec<Line<'static>> = Vec::with_capacity(visible_h);
    if rows.is_empty() {
        list_lines.push(Line::from(Span::styled(
            "  No matching sessions. Press Ctrl+N to create a new session.",
            Style::default().fg(FG_DIM),
        )));
    } else {
        let start = state.session_picker.scroll_offset;
        let end = (start + visible_h).min(total);
        let row_w = list_area.width as usize;

        for (idx, row) in rows.iter().enumerate().take(end).skip(start) {
            let s = &row.summary;
            let is_sel = idx == sel;
            let bg = if is_sel { BG_SELECT } else { BG_SIDEBAR };
            let fg_main = if is_sel {
                FG_SELECT
            } else if s.name == state.metrics.task_name {
                AMBER
            } else if s.archived {
                FG_DIM
            } else {
                FG_PRIMARY
            };
            let fg_sub = if is_sel { FG_SELECT } else { FG_MUTED };
            let fg_meta = if is_sel { FG_SELECT } else { FG_DIM };

            let pin_glyph = if s.pinned { "★ " } else { "  " };
            let (status_glyph, status_color) = if s.name == state.metrics.task_name {
                ("●", if is_sel { FG_SELECT } else { CYAN })
            } else {
                match s.status {
                    SessionStatus::Running => ("●", if is_sel { FG_SELECT } else { EMERALD }),
                    SessionStatus::Done => ("✓", if is_sel { FG_SELECT } else { EMERALD }),
                    SessionStatus::Paused => ("⏸", if is_sel { FG_SELECT } else { AMBER }),
                    SessionStatus::Interrupted => ("⚡", if is_sel { FG_SELECT } else { ROSE }),
                    SessionStatus::Empty => ("○", if is_sel { FG_SELECT } else { FG_DIM }),
                }
            };

            let tree_prefix = if row.depth == 0 {
                String::new()
            } else {
                let indent = "  ".repeat(row.depth.saturating_sub(1));
                let conn = if row.is_last_sibling { "└─ ⎇ " } else { "├─ ⎇ " };
                format!("{indent}{conn}")
            };

            let right_meta = format!(
                " E{}·R{}  {:>3}  {:>5} ",
                s.epoch_count,
                s.run_count,
                format_age(s.updated_ms),
                format_bytes(s.disk_bytes)
            );
            let right_w = Span::raw(&right_meta).width();
            let left_budget = row_w.saturating_sub(right_w + 1);

            let arch_badge = if s.archived { " [arch]" } else { "" };
            let name_col = format!("{tree_prefix}{}{arch_badge}", s.name);
            let title_col = if s.display_title != s.name {
                format!("  {}", s.display_title)
            } else {
                String::new()
            };

            let fixed_w = Span::raw(" ").width()
                + Span::raw(pin_glyph).width()
                + Span::raw(status_glyph).width()
                + 1;
            let text_budget = left_budget.saturating_sub(fixed_w).max(6);
            let name_w = Span::raw(&name_col).width();
            let (shown_name, shown_title) = if name_w >= text_budget {
                (fit_display_width(&name_col, text_budget), String::new())
            } else {
                let rem = text_budget.saturating_sub(name_w);
                let title_fit = if rem > 3 && !title_col.is_empty() {
                    fit_display_width(&title_col, rem)
                } else {
                    String::new()
                };
                (name_col, title_fit)
            };

            let mut spans = vec![
                Span::styled(" ", Style::default().bg(bg)),
                Span::styled(
                    pin_glyph,
                    Style::default()
                        .fg(if is_sel { FG_SELECT } else { AMBER })
                        .bg(bg),
                ),
                Span::styled(
                    format!("{status_glyph} "),
                    Style::default().fg(status_color).bg(bg),
                ),
                Span::styled(
                    shown_name,
                    Style::default()
                        .fg(fg_main)
                        .bg(bg)
                        .add_modifier(if is_sel || s.name == state.metrics.task_name {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                ),
            ];
            if !shown_title.is_empty() {
                spans.push(Span::styled(shown_title, Style::default().fg(fg_sub).bg(bg)));
            }

            let cur_w: usize = spans.iter().map(Span::width).sum();
            let pad = row_w.saturating_sub(cur_w + right_w);
            if pad > 0 {
                spans.push(Span::styled(" ".repeat(pad), Style::default().bg(bg)));
            }
            spans.push(Span::styled(right_meta, Style::default().fg(fg_meta).bg(bg)));

            list_lines.push(Line::from(spans));
            state.session_picker.row_hits.push(Some(idx));
        }
    }

    let list_widget = Paragraph::new(list_lines).style(Style::default().bg(BG_SIDEBAR));
    frame.render_widget(list_widget, list_area);

    // Footer keyhints
    let hint_text = match &state.session_picker.mode {
        SessionModalMode::Browse => {
            " Enter switch · Ctrl+N new · Ctrl+R rename · Ctrl+E title · Ctrl+P pin · Ctrl+A archive · Ctrl+H archived · Ctrl+D del · Esc close"
        }
        SessionModalMode::ConfirmDelete { .. } => {
            " Enter / Ctrl+D confirm permanent delete · Esc cancel"
        }
        _ => " Enter confirm · Esc cancel",
    };
    let footer = Paragraph::new(Line::from(Span::styled(
        fit_display_width(hint_text, chunks[2].width as usize),
        Style::default().fg(FG_DIM),
    )))
    .style(Style::default().bg(BG_MAIN))
    .block(
        Block::default()
            .borders(Borders::TOP)
            .border_style(Style::default().fg(BORDER_SUBTLE))
            .style(Style::default().bg(BG_MAIN)),
    );
    frame.render_widget(footer, chunks[2]);
}

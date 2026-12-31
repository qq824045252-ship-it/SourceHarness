use crate::state::{ActivityMode, AppState, FocusPane, PaneRect, RunOutcome};
use super::{BG_TOP, BORDER_SUBTLE, FG_PRIMARY, FG_DIM, EMERALD, AMBER, ROSE, BG_SELECT};
use ratatui::layout::{Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph};
use ratatui::Frame;

pub(super) fn render_input(frame: &mut Frame, area: Rect, state: &mut AppState) {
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
        // The cursor stays on the cell after the label while the placeholder starts one cell
        // later, so a block cursor never reverses the placeholder's first letter into looking
        // like real typed input.
        visual_lines.push(Line::from(vec![
            Span::styled(label, Style::default().fg(label_color).add_modifier(Modifier::BOLD)),
            Span::raw(" "),
            Span::styled(placeholder, Style::default().fg(FG_DIM)),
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

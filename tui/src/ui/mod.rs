mod conversation;
mod input;
mod sessions;
mod sidebar;
mod text;
#[cfg(test)]
mod tests;

use crate::state::{
    format_compact_tokens, ActivityMode, AppState, Completion, FocusPane, PaneRect, RunOutcome,
    ScrollMarker, ScrollMarkerKind, COMMAND_TABLE,
};
use crate::scrollbar::ScrollbarGeometry;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph};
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
/// Own-prompt band: a green-tinted block so what the user typed cannot be
/// confused with assistant prose, which stays on the plain background.
const BG_USER: Color = Color::Rgb(20, 40, 33);
const FG_USER: Color = Color::Rgb(209, 250, 229);
/// Conversation scroll column: bright thumb, faint track.
const SCROLL_THUMB: Color = Color::Rgb(148, 163, 184);

fn to_pane_rect(r: Rect) -> PaneRect {
    PaneRect {
        x: r.x,
        y: r.y,
        width: r.width,
        height: r.height,
    }
}

/// Paints a scroll column straight into the buffer. The conversation and the timeline sidebar
/// share it so a pane's painted thumb and its hit-tested thumb are always the same cells.
/// Only the symbol and foreground change: the pane's paragraph already owns the background.
pub(super) fn draw_scroll_column(buf: &mut ratatui::buffer::Buffer, geometry: ScrollbarGeometry) {
    let x = geometry.track.x;
    for row in geometry.track.y..geometry.track.y.saturating_add(geometry.track.height) {
        let (symbol, color) = if geometry.holds_thumb(row) {
            ("█", SCROLL_THUMB)
        } else {
            ("│", BORDER_SUBTLE)
        };
        buf[(x, row)].set_symbol(symbol).set_fg(color);
    }
}

/// Paints the conversation scroll column with the run's steps layered on top of the thumb.
///
/// One look at the right edge then answers both questions at once: where the viewport sits, and
/// where the failures, edits, handoffs and passes are. Where several steps collapse onto the same
/// cell the worst outcome wins, so a red node is never hidden under a green one, and a cell that
/// holds the thumb keeps a background band so the overlay never erases the viewport.
pub(super) fn draw_convo_overview_scrollbar(
    buf: &mut ratatui::buffer::Buffer,
    geometry: ScrollbarGeometry,
    markers: &[ScrollMarker],
    hovered: Option<usize>,
) {
    draw_scroll_column(buf, geometry);
    let x = geometry.track.x;
    let bottom = geometry.track.y.saturating_add(geometry.track.height);
    for row in geometry.track.y..bottom {
        let Some((idx, marker)) = markers
            .iter()
            .enumerate()
            .filter(|(_, marker)| marker.track_row == row)
            .max_by_key(|(_, marker)| (marker.kind.priority(), marker.visual_row))
        else {
            continue;
        };
        let color = match marker.kind {
            ScrollMarkerKind::Fail => ROSE,
            ScrollMarkerKind::Handoff => AMBER,
            ScrollMarkerKind::Edit => SKY,
            ScrollMarkerKind::Pass => EMERALD,
            ScrollMarkerKind::Prompt => FG_MUTED,
        };
        let cell = &mut buf[(x, row)];
        cell.set_symbol(if hovered == Some(idx) { "●" } else { "▪" });
        cell.set_fg(color);
        if geometry.holds_thumb(row) {
            cell.set_bg(BORDER_SUBTLE);
        }
    }
}

pub fn draw(frame: &mut Frame, state: &mut AppState) {
    let area = frame.area();
    state.sidebar_pane_area = PaneRect::default();
    state.sidebar_area = PaneRect::default();
    state.top_session_pill_area = PaneRect::default();
    state.sidebar_hits.clear();
    state.timeline_max_scroll = 0;
    state.timeline_scrollbar = None;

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
        conversation::render_conversation(frame, middle[0], state);
        sidebar::render_sidebar(frame, middle[1], state);
    } else {
        conversation::render_conversation(frame, vertical[1], state);
    }

    input::render_input(frame, vertical[2], state);
    render_bottom_bar(frame, vertical[3], state);

    if state.focus == FocusPane::Sessions {
        sessions::render_sessions_modal(frame, area, state);
    }
    render_overlays(frame, state);
}

/// Draws the `?` cheat sheet and the `:` completion popup on top of the panes.
fn render_overlays(frame: &mut Frame, state: &AppState) {
    if let Some(completion) = &state.completion {
        render_completion_popup(frame, completion, state.input_area);
    }
    if state.help_open {
        render_help_overlay(frame);
    }
}

fn help_row(key: &str, detail: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("  {key:<16}"), Style::default().fg(CYAN)),
        Span::styled(detail.to_owned(), Style::default().fg(FG_MUTED)),
    ])
}

/// The cheat sheet lists the keys that never appear in the chrome, next to every `:` command.
fn render_help_overlay(frame: &mut Frame) {
    const GLOBAL: [(&str, &str); 5] = [
        ("Ctrl+S", "session picker"),
        ("Ctrl+T / Ctrl+B", "timeline tree"),
        ("Ctrl+↑ / Ctrl+↓", "jump between prompts"),
        ("Ctrl+Y", "copy the last answer"),
        ("? / F1", "this cheat sheet"),
    ];
    const TIMELINE: [(&str, &str); 4] = [
        ("r", "preview, then confirm rollback"),
        ("b", "snapshot branch and fork"),
        ("B", "fork the conversation only"),
        ("h", "manual handoff"),
    ];

    let mut left: Vec<Line<'static>> =
        GLOBAL.iter().map(|(key, detail)| help_row(key, detail)).collect();
    left.push(Line::raw(""));
    left.extend(TIMELINE.iter().map(|(key, detail)| help_row(key, detail)));
    let right: Vec<Line<'static>> = COMMAND_TABLE
        .iter()
        .map(|(name, detail, needs_arg)| {
            let key = if *needs_arg {
                format!("{name} …")
            } else {
                (*name).to_owned()
            };
            help_row(&key, detail)
        })
        .collect();

    let area = frame.area();
    let height = (left.len().max(right.len()) as u16)
        .saturating_add(2)
        .min(area.height);
    let width = 74u16.min(area.width).max(24);
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    let rect = Rect::new(x, y, width, height);
    frame.render_widget(Clear, rect);
    frame.render_widget(
        Block::default()
            .borders(Borders::ALL)
            .title(" keys ")
            .border_style(Style::default().fg(BORDER_SUBTLE))
            .style(Style::default().bg(BG_TOP)),
        rect,
    );
    let inner = Block::default().borders(Borders::ALL).inner(rect);
    let halves = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(inner);
    frame.render_widget(Paragraph::new(left), halves[0]);
    frame.render_widget(Paragraph::new(right), halves[1]);
}

/// The command list sits directly above the input box, so the eye never leaves what it types.
fn render_completion_popup(frame: &mut Frame, completion: &Completion, input: PaneRect) {
    if completion.items.is_empty() || input.width < 8 {
        return;
    }
    let widest = completion
        .items
        .iter()
        .map(|item| {
            Span::raw(item.insert.as_str()).width() + Span::raw(item.detail.as_str()).width() + 6
        })
        .max()
        .unwrap_or(24) as u16;
    let width = widest.min(frame.area().width.saturating_sub(2)).max(24);
    let visible = completion.items.len().min(8);
    let height = visible as u16 + 2;
    let y = input.y.saturating_sub(height).max(frame.area().y);
    let rect = Rect::new(input.x.saturating_add(1), y, width, height);
    frame.render_widget(Clear, rect);

    let first = completion.selected.saturating_sub(visible - 1);
    let rows: Vec<Line<'static>> = completion
        .items
        .iter()
        .skip(first)
        .take(visible)
        .enumerate()
        .map(|(offset, item)| {
            let selected = first + offset == completion.selected;
            let name_style = if selected {
                Style::default().fg(FG_PRIMARY).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(FG_MUTED)
            };
            Line::from(vec![
                Span::styled(if selected { "▸ " } else { "  " }, Style::default().fg(EMERALD)),
                Span::styled(item.insert.clone(), name_style),
                Span::styled(format!("  {}", item.detail), Style::default().fg(FG_DIM)),
            ])
        })
        .collect();
    frame.render_widget(
        Paragraph::new(rows).block(
            Block::default()
                .borders(Borders::ALL)
                .title(completion.title())
                .border_style(Style::default().fg(BORDER_SUBTLE))
                .style(Style::default().bg(BG_TOP)),
        ),
        rect,
    );
}

fn render_top_bar(frame: &mut Frame, area: Rect, state: &mut AppState) {
    let m = &state.metrics;
    let mut left_spans = vec![
        Span::styled(" SourceHarness", Style::default().fg(FG_PRIMARY).add_modifier(Modifier::BOLD)),
        Span::styled(concat!(" v", env!("CARGO_PKG_VERSION"), " "), Style::default().fg(FG_DIM)),
        Span::styled("· ", Style::default().fg(FG_FAINT)),
        Span::styled(m.workspace_dir.as_str(), Style::default().fg(SKY)),
        Span::styled(" / ", Style::default().fg(FG_FAINT)),
    ];
    let pill_start_w: usize = left_spans.iter().map(Span::width).sum();
    left_spans.push(Span::styled(
        m.task_name.as_str(),
        Style::default().fg(AMBER).add_modifier(Modifier::BOLD),
    ));
    if let Some(parent) = &m.parent_session {
        left_spans.push(Span::styled(
            format!(" ⎇ {parent}"),
            Style::default().fg(CYAN),
        ));
    }
    left_spans.push(Span::styled(" [Ctrl+S]", Style::default().fg(FG_DIM)));
    let pill_end_w: usize = left_spans.iter().map(Span::width).sum();
    state.top_session_pill_area = PaneRect {
        x: area.x.saturating_add(pill_start_w as u16),
        y: area.y,
        width: pill_end_w.saturating_sub(pill_start_w) as u16,
        height: 1,
    };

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

    let turn_tag = if m.max_turns == 0 {
        format!("T{}", m.turn)
    } else {
        format!("T{}/{}", m.turn, m.max_turns)
    };
    let right_text = if state.sidebar_open {
        format!(" ◆ {} ", m.model)
    } else {
        format!(
            " ◆ {} · E{} · {} · {}S ",
            m.model, m.epoch, turn_tag, m.total_steps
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

    // The jump hint sits early in the line so it survives truncation on a narrow terminal;
    // the bar clips rather than wraps, so trailing hints are the ones that drop off.
    let hints = if state.is_running() {
        " Enter steer · Esc stop · Ctrl+↑↓ jump prompt · Ctrl+S sessions · Ctrl+Y copy · Tab tools · Ctrl+T timeline · Ctrl+C quit"
    } else {
        " Enter send · Esc stop · Ctrl+↑↓ jump prompt · Ctrl+S sessions · Ctrl+Y copy · Tab tools · Ctrl+T timeline · Ctrl+C quit"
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

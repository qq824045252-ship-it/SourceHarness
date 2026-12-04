use crate::clipboard::copy_and_report;
use crate::protocol::BackendClient;
use crate::state::{ActivityMode, AppState, FocusPane, HitTarget, PointerPane, TextSelection};
use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEventKind};

pub(crate) enum KeyOutcome {
    Continue,
    Quit,
}

pub(crate) fn handle_key(
    state: &mut AppState,
    backend: &mut BackendClient,
    key: crossterm::event::KeyEvent,
) -> KeyOutcome {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    if ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C')) {
        return KeyOutcome::Quit;
    }
    if ctrl && matches!(key.code, KeyCode::Char('b') | KeyCode::Char('B')) {
        state.toggle_sidebar();
        return KeyOutcome::Continue;
    }
    if ctrl && matches!(key.code, KeyCode::Char('t') | KeyCode::Char('T')) {
        if !state.sidebar_open {
            state.toggle_sidebar();
        }
        state.focus = if state.focus == FocusPane::Timeline {
            state.pending_rollback = None;
            FocusPane::Input
        } else {
            FocusPane::Timeline
        };
        // Reveal the selected node when the pane takes focus, not on the first arrow key.
        state.timeline_follow_selection = state.focus == FocusPane::Timeline;
        return KeyOutcome::Continue;
    }
    if ctrl && matches!(key.code, KeyCode::Char('o') | KeyCode::Char('O')) {
        if let Some(reference) = state.toggle_selected_tool_detail() {
            let _ = backend.send_inspect(&reference);
        }
        return KeyOutcome::Continue;
    }
    if ctrl && matches!(key.code, KeyCode::Char('k') | KeyCode::Char('K')) {
        state.toggle_latest_thinking();
        return KeyOutcome::Continue;
    }
    if ctrl && matches!(key.code, KeyCode::Char('y') | KeyCode::Char('Y')) {
        let to_copy = state
            .extract_selection_text()
            .or_else(|| state.latest_assistant_text().map(str::to_owned));
        if let Some(text) = to_copy {
            copy_and_report(state, &text);
        } else {
            state.set_copy_toast("Nothing to copy yet".to_owned());
        }
        return KeyOutcome::Continue;
    }
    if key.code == KeyCode::PageUp {
        state.scroll_from_bottom = state.scroll_from_bottom.saturating_add(10);
        return KeyOutcome::Continue;
    }
    if key.code == KeyCode::PageDown {
        state.scroll_from_bottom = state.scroll_from_bottom.saturating_sub(10);
        return KeyOutcome::Continue;
    }
    if key.code == KeyCode::Tab && !ctrl && !alt {
        state.toggle_latest_tool_group();
        return KeyOutcome::Continue;
    }

    if state.focus == FocusPane::Timeline {
        match key.code {
            KeyCode::Esc => {
                if state.pending_rollback.is_some() {
                    state.pending_rollback = None;
                } else {
                    state.focus = FocusPane::Input;
                }
            }
            KeyCode::Up => state.move_timeline_selection(-1),
            KeyCode::Down => state.move_timeline_selection(1),
            KeyCode::Enter | KeyCode::Char(' ') => state.toggle_selected_timeline_node_expanded(),
            KeyCode::Char('r') => {
                if let Some((_, node)) = state.selected_timeline_node() {
                    if let Some(target) = node.target_seq.or(node.seq) {
                        let confirmed = state
                            .pending_rollback
                            .as_ref()
                            .is_some_and(|p| p.to_event == target);
                        if confirmed {
                            state.pending_rollback = None;
                            if let Err(err) = backend.send_rollback(target) {
                                state.push_system(format!("✗ rollback failed: {err}"));
                            }
                        } else if let Err(err) = backend.send_rollback_preview(target) {
                            state.push_system(format!("✗ rollback preview failed: {err}"));
                        }
                    }
                }
            }
            KeyCode::Char('b') => {
                if let Some((_, node)) = state.selected_timeline_node() {
                    if let Some(seq) = node.seq {
                        let branch_name = format!("exp-from-{seq}");
                        if let Err(err) = backend.send_branch(seq, &branch_name) {
                            state.push_system(format!("✗ branch failed: {err}"));
                        }
                    }
                }
            }
            KeyCode::Char('h') => {
                if let Err(err) = backend.send_handoff(Some("Manual checkpoint from TUI")) {
                    state.push_system(format!("✗ handoff failed: {err}"));
                }
            }
            _ => {}
        }
        return KeyOutcome::Continue;
    }

    // Input pane keys
    match key.code {
        KeyCode::Esc => {
            if state.is_running() {
                if let Err(err) = backend.send_cancel() {
                    state.push_system(format!("✗ cancel failed: {err}"));
                } else {
                    state.push_system("⏹ Cancelling current run...".to_owned());
                }
            } else {
                state.selection = None;
            }
        }
        KeyCode::Up if alt => state.cycle_selected_tool(-1),
        KeyCode::Down if alt => state.cycle_selected_tool(1),
        KeyCode::Up => state.scroll_input(-1),
        KeyCode::Down => state.scroll_input(1),
        KeyCode::Enter if shift || alt => state.insert_char('\n'),
        KeyCode::Enter => {
            let text = state.take_input();
            let trimmed = text.trim();
            if trimmed.is_empty() {
                return KeyOutcome::Continue;
            }
            if trimmed == ":resume" {
                let _ = backend.send_resume();
                state.push_system("Resuming session...".to_owned());
                return KeyOutcome::Continue;
            }
            if trimmed == ":stop" || trimmed == ":cancel" {
                if let Err(err) = backend.send_cancel() {
                    state.push_system(format!("✗ cancel failed: {err}"));
                } else {
                    state.push_system("⏹ Cancelling current run...".to_owned());
                }
                return KeyOutcome::Continue;
            }
            if trimmed == ":handoff" {
                let _ = backend.send_handoff(None);
                return KeyOutcome::Continue;
            }
            if trimmed == ":copy" {
                if let Some(text) = state.latest_assistant_text().map(str::to_owned) {
                    copy_and_report(state, &text);
                } else {
                    state.set_copy_toast("No assistant reply to copy".to_owned());
                }
                return KeyOutcome::Continue;
            }
            if trimmed == ":quit" || trimmed == ":exit" {
                return KeyOutcome::Quit;
            }
            if state.is_running()
                || matches!(state.last_run_outcome, Some(crate::state::RunOutcome::Paused { .. }))
            {
                let resuming_pause = !state.is_running();
                state.push_steer(trimmed.to_owned());
                if resuming_pause {
                    state.last_run_outcome = None;
                    state.activity = ActivityMode::Thinking;
                    state.phase_started = Some(std::time::Instant::now());
                }
                if let Err(err) = backend.send_steer(trimmed) {
                    state.push_system(format!("✗ steer failed: {err}"));
                    if resuming_pause {
                        state.activity = ActivityMode::Idle;
                    }
                }
            } else {
                state.push_user_prompt(trimmed.to_owned());
                if let Err(err) = backend.send_prompt(trimmed) {
                    state.push_system(format!("✗ prompt failed: {err}"));
                    state.activity = ActivityMode::Idle;
                }
            }
        }
        KeyCode::Char('a' | 'A') if ctrl => state.select_all_input(),
        KeyCode::Char('u' | 'U') if ctrl => state.clear_input(),
        KeyCode::Char('w' | 'W') if ctrl => state.delete_prev_word(),
        KeyCode::Backspace => state.backspace(),
        KeyCode::Delete => state.delete_forward(),
        KeyCode::Left => state.move_cursor_left(shift),
        KeyCode::Right => state.move_cursor_right(shift),
        KeyCode::Home => state.move_cursor_home(shift),
        KeyCode::End => state.move_cursor_end(shift),
        KeyCode::Char(c) if !ctrl => state.insert_char(c),
        _ => {}
    }
    KeyOutcome::Continue
}

pub(crate) fn handle_mouse(
    state: &mut AppState,
    backend: &mut BackendClient,
    m: crossterm::event::MouseEvent,
) {
    match m.kind {
        MouseEventKind::ScrollUp => match state.pointer_pane(m.column, m.row) {
            PointerPane::Sidebar => state.scroll_timeline(3),
            PointerPane::Input => state.scroll_input(-2),
            _ => {
                state.selection = None;
                state.scroll_from_bottom = state.scroll_from_bottom.saturating_add(3);
            }
        },
        MouseEventKind::ScrollDown => match state.pointer_pane(m.column, m.row) {
            PointerPane::Sidebar => state.scroll_timeline(-3),
            PointerPane::Input => state.scroll_input(2),
            _ => {
                state.selection = None;
                state.scroll_from_bottom = state.scroll_from_bottom.saturating_sub(3);
            }
        },
        MouseEventKind::Down(MouseButton::Left) => {
            match state.pointer_pane(m.column, m.row) {
                PointerPane::Sidebar => {
                    state.selection = None;
                    match state.hit_at(m.column, m.row) {
                        Some(HitTarget::TimelineEpoch(ep_idx)) => {
                            state.focus = FocusPane::Timeline;
                            state.toggle_epoch_collapsed(ep_idx);
                        }
                        Some(HitTarget::TimelineNode(flat_idx)) => {
                            state.click_timeline_node(flat_idx);
                        }
                        _ => {
                            state.focus = FocusPane::Timeline;
                        }
                    }
                }
                PointerPane::Conversation => {
                    state.focus = FocusPane::Input;
                    state.pending_rollback = None;
                    let rel = (m.column - state.convo_area.x, m.row - state.convo_area.y);
                    state.selection = Some(TextSelection {
                        anchor: rel,
                        cursor: rel,
                        dragging: true,
                    });
                }
                PointerPane::Input => {
                    state.selection = None;
                    state.focus = FocusPane::Input;
                    state.pending_rollback = None;
                    let byte = state.input_byte_at(m.column, m.row);
                    state.cursor_byte = byte;
                    state.input_sel_anchor = Some(byte);
                    state.input_dragging = true;
                }
                PointerPane::Outside => {
                    state.selection = None;
                    state.input_dragging = false;
                    state.focus = FocusPane::Input;
                    state.pending_rollback = None;
                }
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if state.input_dragging {
                if m.row < state.input_area.y.saturating_add(1) {
                    state.scroll_input(-1);
                } else if m.row >= state.input_area.y.saturating_add(state.input_area.height) {
                    state.scroll_input(1);
                }
                state.cursor_byte = state.input_byte_at(m.column, m.row);
                return;
            }
            if let Some(sel) = &mut state.selection {
                if sel.dragging && state.convo_area.width > 0 && state.convo_area.height > 0 {
                    let clamped_col = m.column.clamp(
                        state.convo_area.x,
                        state.convo_area.x.saturating_add(state.convo_area.width),
                    ) - state.convo_area.x;
                    let clamped_row = m.row.clamp(
                        state.convo_area.y,
                        state.convo_area.y.saturating_add(state.convo_area.height.saturating_sub(1)),
                    ) - state.convo_area.y;
                    sel.cursor = (clamped_col, clamped_row);
                }
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            if state.input_dragging {
                state.input_dragging = false;
                if state.input_sel_anchor == Some(state.cursor_byte) {
                    state.input_sel_anchor = None;
                }
                return;
            }
            let Some(mut sel) = state.selection else {
                return;
            };
            if !sel.dragging {
                return;
            }
            sel.dragging = false;
            if sel.is_empty() {
                state.selection = None;
                let rel_row = sel.anchor.1 as usize;
                match state.convo_hits.get(rel_row).copied().flatten() {
                    Some(HitTarget::ThinkingHeader(entry_idx)) => {
                        state.toggle_thinking_at(entry_idx);
                    }
                    Some(HitTarget::ToolGroupHeader(entry_idx)) => {
                        state.toggle_tool_group_at(entry_idx);
                    }
                    Some(HitTarget::ToolItem {
                        entry_idx,
                        tool_idx,
                    }) => {
                        if let Some(reference) = state.toggle_tool_detail_at(entry_idx, tool_idx) {
                            let _ = backend.send_inspect(&reference);
                        }
                    }
                    _ => {}
                }
            } else {
                state.selection = Some(sel);
                if let Some(text) = state.extract_selection_text() {
                    copy_and_report(state, &text);
                }
            }
        }
        _ => {}
    }
}

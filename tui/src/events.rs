use crate::clipboard::copy_and_report;
use crate::protocol::BackendClient;
use crate::state::{
    ActivityMode, AppState, FocusPane, HitTarget, PendingMarkerClick, PointerPane, SessionModalMode,
    TextSelection,
};
use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEventKind};
use source_harness::session::MetaPatch;
use std::time::{Duration, Instant};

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
    if ctrl && matches!(key.code, KeyCode::Char('s') | KeyCode::Char('S')) {
        if state.focus == FocusPane::Sessions {
            state.focus = FocusPane::Input;
            state.session_picker.mode = SessionModalMode::Browse;
        } else {
            open_session_picker(state, backend);
        }
        return KeyOutcome::Continue;
    }

    if key.code == KeyCode::F(1) {
        state.help_open = !state.help_open;
        return KeyOutcome::Continue;
    }
    if state.help_open {
        // The cheat sheet owns the keyboard while it is up: Esc or `?` closes it, everything
        // else is swallowed so a stray keystroke cannot reach the prompt behind it.
        if matches!(key.code, KeyCode::Esc | KeyCode::Char('?')) {
            state.help_open = false;
        }
        return KeyOutcome::Continue;
    }
    if state.focus == FocusPane::Sessions {
        handle_session_modal_key(state, backend, key);
        return KeyOutcome::Continue;
    }
    if state.focus == FocusPane::Input {
        // `?` only asks for help on an empty prompt; otherwise it is a character the user means.
        if key.code == KeyCode::Char('?') && !ctrl && !alt && state.input.is_empty() {
            state.help_open = true;
            return KeyOutcome::Continue;
        }
        if state.completion.is_some() {
            match key.code {
                KeyCode::Up => {
                    state.move_completion(-1);
                    return KeyOutcome::Continue;
                }
                KeyCode::Down => {
                    state.move_completion(1);
                    return KeyOutcome::Continue;
                }
                KeyCode::Tab => {
                    state.accept_completion();
                    return KeyOutcome::Continue;
                }
                KeyCode::Esc => {
                    // The popup closes before the input pane sees Esc, so a cancel needs a
                    // second press instead of firing while the user was only dismissing the list.
                    state.completion = None;
                    return KeyOutcome::Continue;
                }
                KeyCode::Enter => {
                    // A command that takes no argument runs through the ordinary Enter path
                    // below; one that does only fills the input and waits for the argument.
                    if state.accept_completion() {
                        return KeyOutcome::Continue;
                    }
                }
                _ => {}
            }
        }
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
        state.scroll_convo(10);
        return KeyOutcome::Continue;
    }
    if key.code == KeyCode::PageDown {
        state.scroll_convo(-10);
        return KeyOutcome::Continue;
    }
    // Prompt jumps: the wheel is fiddly on some mice, so own prompts are reachable by key.
    if ctrl && key.code == KeyCode::Up {
        state.jump_to_prompt(-1);
        return KeyOutcome::Continue;
    }
    if ctrl && key.code == KeyCode::Down {
        state.jump_to_prompt(1);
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
                        if let Err(err) = backend.send_branch(seq, &branch_name, true, true) {
                            state.push_system(format!("✗ branch failed: {err}"));
                        }
                    }
                }
            }
            KeyCode::Char('B') => {
                if let Some((_, node)) = state.selected_timeline_node() {
                    if let Some(seq) = node.seq {
                        let branch_name = format!("exp-from-{seq}");
                        if let Err(err) = backend.send_branch(seq, &branch_name, false, false) {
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
            if trimmed == ":sessions" {
                open_session_picker(state, backend);
                return KeyOutcome::Continue;
            }
            if trimmed == ":new" || trimmed.starts_with(":new ") {
                let arg = trimmed.strip_prefix(":new").unwrap_or("").trim();
                let name_opt = (!arg.is_empty()).then_some(arg);
                if let Err(err) = backend.send_new_session(name_opt, None, None) {
                    state.push_system(format!("✗ new session failed: {err}"));
                }
                return KeyOutcome::Continue;
            }
            if let Some(rest) = trimmed.strip_prefix(":switch ") {
                let target = rest.trim();
                if target.is_empty() {
                    state.push_system("Usage: :switch <session-name>".to_owned());
                } else if let Err(err) = backend.send_switch_session(target, false) {
                    state.push_system(format!("✗ switch failed: {err}"));
                }
                return KeyOutcome::Continue;
            }
            if let Some(rest) = trimmed.strip_prefix(":rename ") {
                let new_name = rest.trim();
                if new_name.is_empty() {
                    state.push_system("Usage: :rename <new-name>".to_owned());
                } else if let Err(err) = backend.send_rename_session(None, new_name) {
                    state.push_system(format!("✗ rename failed: {err}"));
                }
                return KeyOutcome::Continue;
            }
            if let Some(rest) = trimmed.strip_prefix(":title ") {
                let title = rest.trim().to_owned();
                let patch = MetaPatch {
                    title: Some((!title.is_empty()).then_some(title)),
                    ..Default::default()
                };
                if let Err(err) = backend.send_update_session(None, patch, false) {
                    state.push_system(format!("✗ title update failed: {err}"));
                }
                return KeyOutcome::Continue;
            }
            if trimmed == ":archive" {
                let patch = MetaPatch {
                    archived: Some(true),
                    ..Default::default()
                };
                if let Err(err) = backend.send_update_session(None, patch, true) {
                    state.push_system(format!("✗ archive failed: {err}"));
                }
                return KeyOutcome::Continue;
            }
            if let Some(rest) = trimmed.strip_prefix(":delete ") {
                let target = rest.trim();
                if target.is_empty() {
                    state.push_system("Usage: :delete <session-name>".to_owned());
                } else if let Err(err) = backend.send_delete_session(target, false) {
                    state.push_system(format!("✗ delete failed: {err}"));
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
    state.sync_completion();
    KeyOutcome::Continue
}

pub(crate) fn handle_mouse(
    state: &mut AppState,
    backend: &mut BackendClient,
    m: crossterm::event::MouseEvent,
) {
    if state.focus == FocusPane::Sessions {
        match m.kind {
            MouseEventKind::ScrollUp => state.move_session_selection(-1),
            MouseEventKind::ScrollDown => state.move_session_selection(1),
            MouseEventKind::Down(MouseButton::Left) => {
                if !state.session_picker.modal_area.contains(m.column, m.row) {
                    state.focus = FocusPane::Input;
                    state.session_picker.mode = SessionModalMode::Browse;
                    return;
                }
                if state.session_picker.list_area.contains(m.column, m.row) {
                    let rel_row = (m.row - state.session_picker.list_area.y) as usize;
                    if let Some(Some(row_idx)) = state.session_picker.row_hits.get(rel_row).copied() {
                        let is_double = state
                            .session_picker
                            .last_click
                            .is_some_and(|(prev, at)| prev == row_idx && at.elapsed() <= Duration::from_millis(450));
                        state.session_picker.selected_idx = row_idx;
                        state.session_picker.last_click = Some((row_idx, Instant::now()));
                        if is_double && state.session_picker.mode == SessionModalMode::Browse {
                            let rows = state.visible_session_rows();
                            if let Some(row) = rows.get(row_idx) {
                                let name = row.summary.name.clone();
                                state.focus = FocusPane::Input;
                                if let Err(err) = backend.send_switch_session(&name, false) {
                                    state.push_system(format!("✗ switch failed: {err}"));
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        return;
    }

    if handle_scrollbar_mouse(state, m) {
        return;
    }

    match m.kind {
        MouseEventKind::ScrollUp => match state.pointer_pane(m.column, m.row) {
            PointerPane::Sidebar => state.scroll_timeline(3),
            PointerPane::Input => state.scroll_input(-2),
            _ => {
                state.scroll_convo(3);
                // A held drag keeps extending the selection into the newly revealed rows.
                if let Some(pos) = state.convo_doc_pos(m.column, m.row) {
                    if let Some(sel) = &mut state.selection {
                        if sel.dragging {
                            sel.cursor = pos;
                        }
                    }
                }
            }
        },
        MouseEventKind::ScrollDown => match state.pointer_pane(m.column, m.row) {
            PointerPane::Sidebar => state.scroll_timeline(-3),
            PointerPane::Input => state.scroll_input(2),
            _ => {
                state.scroll_convo(-3);
                if let Some(pos) = state.convo_doc_pos(m.column, m.row) {
                    if let Some(sel) = &mut state.selection {
                        if sel.dragging {
                            sel.cursor = pos;
                        }
                    }
                }
            }
        },
        MouseEventKind::Down(MouseButton::Left) => {
            match state.pointer_pane(m.column, m.row) {
                PointerPane::TopBar => {
                    state.selection = None;
                    open_session_picker(state, backend);
                }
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
                        Some(HitTarget::TimelineDiscardedGroup(rollback_seq)) => {
                            state.focus = FocusPane::Timeline;
                            state.toggle_discarded_group(rollback_seq);
                        }
                        Some(HitTarget::TimelineBranch {
                            flat_idx,
                            branch_idx,
                        }) => {
                            if let Some(branch_name) = state.branch_name_at(flat_idx, branch_idx) {
                                state.focus = FocusPane::Input;
                                if let Err(err) = backend.send_switch_session(&branch_name, false) {
                                    state.push_system(format!("✗ branch switch failed: {err}"));
                                }
                            }
                        }
                        _ => {
                            state.focus = FocusPane::Timeline;
                        }
                    }
                }
                PointerPane::Conversation => {
                    state.focus = FocusPane::Input;
                    state.pending_rollback = None;
                    if let Some(pos) = state.convo_doc_pos(m.column, m.row) {
                        state.selection = Some(TextSelection {
                            anchor: pos,
                            cursor: pos,
                            dragging: true,
                        });
                    }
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
            if state.selection.is_some_and(|s| s.dragging)
                && state.convo_area.width > 0
                && state.convo_area.height > 0
            {
                // Dragging past the top or bottom edge auto-scrolls, so a plain drag
                // without the wheel can select across screenfuls.
                if m.row < state.convo_area.y {
                    state.scroll_convo(1);
                } else if m.row >= state.convo_area.y.saturating_add(state.convo_area.height) {
                    state.scroll_convo(-1);
                }
                if let Some(pos) = state.convo_doc_pos(m.column, m.row) {
                    if let Some(sel) = &mut state.selection {
                        sel.cursor = pos;
                    }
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
                // Hit maps cover the viewport only, so the document row has to be mapped back.
                let rel_row = sel.anchor.1.saturating_sub(state.convo_scroll_start);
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

/// Handles the pane scroll columns before the generic pane dispatch.
///
/// The columns own their cells: a press must start a drag instead of a text selection or a
/// timeline node toggle, and every drag or release that follows must keep tracking the thumb
/// even after the pointer has left the column. Returns whether the event was consumed.
fn handle_scrollbar_mouse(state: &mut AppState, m: crossterm::event::MouseEvent) -> bool {
    if state.focus == FocusPane::Sessions {
        return false;
    }
    match m.kind {
        MouseEventKind::Moved => {
            // Hover only changes state; the next frame draws the card.
            state.update_convo_marker_hover(m.column, m.row);
            false
        }
        MouseEventKind::Down(MouseButton::Left) => {
            // Every fresh press starts a new interaction. A dot inside the thumb remembers the
            // click until release, so grabbing the thumb still drags while a click without
            // movement jumps to the step; a dot outside the thumb jumps immediately.
            state.pending_marker_click = None;
            if let Some(idx) = state.convo_marker_index_at(m.column, m.row) {
                let on_thumb = state
                    .convo_scrollbar
                    .is_some_and(|geometry| geometry.holds_thumb(m.row));
                let (row, entry_idx, flat_idx) = {
                    let marker = &state.convo_markers[idx];
                    (
                        marker.visual_row,
                        marker.entry_idx,
                        marker.timeline_flat_idx,
                    )
                };
                if !on_thumb {
                    state.jump_to_convo_marker(row, entry_idx, flat_idx);
                    return true;
                }
                state.pending_marker_click = Some(PendingMarkerClick {
                    press_row: m.row,
                    visual_row: row,
                    entry_idx,
                    timeline_flat_idx: flat_idx,
                });
            }
            if state.begin_convo_scrollbar_drag(m.column, m.row) {
                state.focus = FocusPane::Input;
                state.pending_rollback = None;
                return true;
            }
            if state.begin_timeline_scrollbar_drag(m.column, m.row) {
                // Dragging the sidebar is a scrolling gesture; it leaves focus and any pending
                // rollback confirmation alone.
                return true;
            }
            // A release that happened outside the terminal can leave a drag behind; every
            // fresh press starts a new interaction.
            state.convo_scrollbar_drag = None;
            state.timeline_scrollbar_drag = None;
            false
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if state.convo_scrollbar_drag.is_some() {
                if state
                    .pending_marker_click
                    .is_some_and(|pending| pending.press_row != m.row)
                {
                    state.pending_marker_click = None;
                }
                state.move_convo_scrollbar_to(m.row);
                return true;
            }
            if state.timeline_scrollbar_drag.is_some() {
                state.pending_marker_click = None;
                state.move_timeline_scrollbar_to(m.row);
                return true;
            }
            false
        }
        MouseEventKind::Up(MouseButton::Left) => {
            let pending = state.pending_marker_click.take();
            let ended_convo = state.end_convo_scrollbar_drag();
            let ended_timeline = state.end_timeline_scrollbar_drag();
            if let Some(click) = pending {
                state.jump_to_convo_marker(
                    click.visual_row,
                    click.entry_idx,
                    click.timeline_flat_idx,
                );
                return true;
            }
            ended_convo || ended_timeline
        }
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
            // The wheel takes over from a held thumb instead of dragging against a stale grab.
            state.convo_scrollbar_drag = None;
            state.timeline_scrollbar_drag = None;
            state.pending_marker_click = None;
            false
        }
        _ => false,
    }
}

fn open_session_picker(state: &mut AppState, backend: &mut BackendClient) {
    state.focus = FocusPane::Sessions;
    state.pending_rollback = None;
    state.convo_scrollbar_drag = None;
    state.timeline_scrollbar_drag = None;
    state.pending_marker_click = None;
    state.session_picker.mode = SessionModalMode::Browse;
    state.session_picker.filter.clear();
    if let Err(err) = backend.send_list_sessions(state.session_picker.include_archived) {
        state.push_system(format!("✗ failed to list sessions: {err}"));
    }
}

fn handle_session_modal_key(
    state: &mut AppState,
    backend: &mut BackendClient,
    key: crossterm::event::KeyEvent,
) {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    match state.session_picker.mode.clone() {
        SessionModalMode::NewInput(mut buf) => {
            match key.code {
                KeyCode::Esc => state.session_picker.mode = SessionModalMode::Browse,
                KeyCode::Enter => {
                    let trimmed = buf.trim();
                    let name_opt = (!trimmed.is_empty()).then_some(trimmed);
                    state.session_picker.mode = SessionModalMode::Browse;
                    state.focus = FocusPane::Input;
                    if let Err(err) = backend.send_new_session(name_opt, None, None) {
                        state.push_system(format!("✗ new session failed: {err}"));
                    }
                }
                KeyCode::Backspace => {
                    buf.pop();
                    state.session_picker.mode = SessionModalMode::NewInput(buf);
                }
                KeyCode::Char(c) if !ctrl && !alt => {
                    buf.push(c);
                    state.session_picker.mode = SessionModalMode::NewInput(buf);
                }
                _ => {}
            }
            return;
        }
        SessionModalMode::RenameInput { target, mut input } => {
            match key.code {
                KeyCode::Esc => state.session_picker.mode = SessionModalMode::Browse,
                KeyCode::Enter => {
                    let trimmed = input.trim();
                    state.session_picker.mode = SessionModalMode::Browse;
                    if !trimmed.is_empty() && trimmed != target {
                        if let Err(err) = backend.send_rename_session(Some(&target), trimmed) {
                            state.push_system(format!("✗ rename failed: {err}"));
                        }
                    }
                }
                KeyCode::Backspace => {
                    input.pop();
                    state.session_picker.mode = SessionModalMode::RenameInput { target, input };
                }
                KeyCode::Char(c) if !ctrl && !alt => {
                    input.push(c);
                    state.session_picker.mode = SessionModalMode::RenameInput { target, input };
                }
                _ => {}
            }
            return;
        }
        SessionModalMode::TitleInput { target, mut input } => {
            match key.code {
                KeyCode::Esc => state.session_picker.mode = SessionModalMode::Browse,
                KeyCode::Enter => {
                    let trimmed = input.trim().to_owned();
                    state.session_picker.mode = SessionModalMode::Browse;
                    let patch = MetaPatch {
                        title: Some((!trimmed.is_empty()).then_some(trimmed)),
                        ..Default::default()
                    };
                    if let Err(err) = backend.send_update_session(Some(&target), patch, false) {
                        state.push_system(format!("✗ title update failed: {err}"));
                    }
                }
                KeyCode::Backspace => {
                    input.pop();
                    state.session_picker.mode = SessionModalMode::TitleInput { target, input };
                }
                KeyCode::Char(c) if !ctrl && !alt => {
                    input.push(c);
                    state.session_picker.mode = SessionModalMode::TitleInput { target, input };
                }
                _ => {}
            }
            return;
        }
        SessionModalMode::ConfirmDelete { target } => {
            match key.code {
                KeyCode::Esc => state.session_picker.mode = SessionModalMode::Browse,
                KeyCode::Enter => {
                    state.session_picker.mode = SessionModalMode::Browse;
                    if let Err(err) = backend.send_delete_session(&target, true) {
                        state.push_system(format!("✗ delete failed: {err}"));
                    }
                }
                KeyCode::Char('d' | 'D') if ctrl => {
                    state.session_picker.mode = SessionModalMode::Browse;
                    if let Err(err) = backend.send_delete_session(&target, true) {
                        state.push_system(format!("✗ delete failed: {err}"));
                    }
                }
                _ => {}
            }
            return;
        }
        SessionModalMode::Browse => {}
    }

    let rows = state.visible_session_rows();
    let selected_summary = rows
        .get(state.session_picker.selected_idx.min(rows.len().saturating_sub(1)))
        .map(|r| r.summary.clone());

    match key.code {
        KeyCode::Esc => {
            if !state.session_picker.filter.is_empty() {
                state.session_picker.filter.clear();
                state.session_picker.selected_idx = 0;
            } else {
                state.focus = FocusPane::Input;
            }
        }
        KeyCode::Up => state.move_session_selection(-1),
        KeyCode::Down => state.move_session_selection(1),
        KeyCode::Enter => {
            if let Some(s) = selected_summary {
                state.focus = FocusPane::Input;
                if let Err(err) = backend.send_switch_session(&s.name, false) {
                    state.push_system(format!("✗ switch failed: {err}"));
                }
            }
        }
        KeyCode::Char('n' | 'N') if ctrl => {
            state.session_picker.mode = SessionModalMode::NewInput(String::new());
        }
        KeyCode::Char('r' | 'R') if ctrl => {
            if let Some(s) = selected_summary {
                state.session_picker.mode = SessionModalMode::RenameInput {
                    target: s.name.clone(),
                    input: s.name,
                };
            }
        }
        KeyCode::Char('e' | 'E') if ctrl => {
            if let Some(s) = selected_summary {
                state.session_picker.mode = SessionModalMode::TitleInput {
                    target: s.name,
                    input: s.title.unwrap_or_default(),
                };
            }
        }
        KeyCode::Char('p' | 'P') if ctrl => {
            if let Some(s) = selected_summary {
                let patch = MetaPatch {
                    pinned: Some(!s.pinned),
                    ..Default::default()
                };
                if let Err(err) = backend.send_update_session(Some(&s.name), patch, false) {
                    state.push_system(format!("✗ pin failed: {err}"));
                }
            }
        }
        KeyCode::Char('a' | 'A') if ctrl => {
            if let Some(s) = selected_summary {
                let patch = MetaPatch {
                    archived: Some(!s.archived),
                    ..Default::default()
                };
                if let Err(err) = backend.send_update_session(Some(&s.name), patch, false) {
                    state.push_system(format!("✗ archive failed: {err}"));
                }
            }
        }
        KeyCode::Char('h' | 'H') if ctrl => {
            state.session_picker.include_archived = !state.session_picker.include_archived;
            if let Err(err) = backend.send_list_sessions(state.session_picker.include_archived) {
                state.push_system(format!("✗ list failed: {err}"));
            }
        }
        KeyCode::Char('d' | 'D') if ctrl => {
            if let Some(s) = selected_summary {
                state.session_picker.mode = SessionModalMode::ConfirmDelete { target: s.name };
            }
        }
        KeyCode::Delete => {
            if let Some(s) = selected_summary {
                state.session_picker.mode = SessionModalMode::ConfirmDelete { target: s.name };
            }
        }
        KeyCode::Backspace => {
            state.session_picker.filter.pop();
            state.session_picker.selected_idx = 0;
        }
        KeyCode::Char(c) if !ctrl && !alt => {
            state.session_picker.filter.push(c);
            state.session_picker.selected_idx = 0;
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scrollbar::ScrollbarGeometry;
    use crate::state::{PaneRect, ScrollMarker, ScrollMarkerKind};
    use crossterm::event::MouseEvent;

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn step_marker(track_row: u16, kind: ScrollMarkerKind, visual_row: usize) -> ScrollMarker {
        ScrollMarker {
            visual_row,
            track_row,
            kind,
            title: "T1·S1 · edit src/lib.rs".to_owned(),
            summary: "1 edit · 4ms".to_owned(),
            entry_idx: Some(0),
            timeline_flat_idx: None,
        }
    }

    /// 100 log rows in a 20-row track, 50 rows visible, parked at the tail.
    fn scrollable_state() -> AppState {
        let mut state = AppState::new();
        state.convo_area = PaneRect {
            x: 0,
            y: 2,
            width: 30,
            height: 20,
        };
        state.convo_max_scroll = 50;
        state.convo_scroll_start = 50;
        state.convo_scrollbar = ScrollbarGeometry::layout(
            PaneRect {
                x: 29,
                y: 2,
                width: 1,
                height: 20,
            },
            100,
            50,
            50,
        );
        state
    }

    #[test]
    fn scroll_column_press_drag_and_release_scroll_the_log() {
        let mut state = scrollable_state();
        let column = state.convo_scrollbar.expect("fixture must overflow").track;
        assert_eq!(state.convo_scrollbar.unwrap().thumb_y, 12);

        // Pressing the thumb starts a drag without moving the log.
        let press = mouse(MouseEventKind::Down(MouseButton::Left), column.x, 12);
        assert!(handle_scrollbar_mouse(&mut state, press));
        assert!(state.convo_scrollbar_drag.is_some());
        assert_eq!(state.convo_scroll_start, 50);

        // Dragging to the top row moves the viewport to the head of the log.
        let to_top = mouse(MouseEventKind::Drag(MouseButton::Left), column.x, column.y);
        assert!(handle_scrollbar_mouse(&mut state, to_top));
        assert_eq!(state.convo_scroll_start, 0);
        assert_eq!(state.scroll_from_bottom, 50);

        // Dragging back to the bottom pins the viewport at the tail.
        let to_bottom = mouse(
            MouseEventKind::Drag(MouseButton::Left),
            column.x,
            column.y + column.height - 1,
        );
        assert!(handle_scrollbar_mouse(&mut state, to_bottom));
        assert_eq!(state.convo_scroll_start, 50);
        assert_eq!(state.scroll_from_bottom, 0);

        // Release ends the drag, and a later release reaches the selection handler instead.
        let release = mouse(MouseEventKind::Up(MouseButton::Left), column.x, column.y + 1);
        assert!(handle_scrollbar_mouse(&mut state, release));
        assert!(state.convo_scrollbar_drag.is_none());
        assert!(!handle_scrollbar_mouse(&mut state, release));
    }

    #[test]
    fn pressing_the_bare_track_jumps_to_that_part_of_the_log() {
        let mut state = scrollable_state();
        let column = state.convo_scrollbar.expect("fixture must overflow").track;

        // Row 7 sits above the thumb (rows 12..22), so the press jumps towards the head and
        // then keeps dragging from that anchor.
        let jump = mouse(MouseEventKind::Down(MouseButton::Left), column.x, 7);
        assert!(handle_scrollbar_mouse(&mut state, jump));
        assert_eq!(state.convo_scroll_start, 25);
        assert!(state.convo_scrollbar_drag.is_some());
    }

    #[test]
    fn ordinary_presses_are_left_to_text_selection() {
        let mut state = scrollable_state();
        let column = state.convo_scrollbar.expect("fixture must overflow").track;

        // Beside the column and with no drag in flight the handler must not consume anything.
        assert!(!handle_scrollbar_mouse(
            &mut state,
            mouse(MouseEventKind::Down(MouseButton::Left), column.x - 1, 7)
        ));
        assert!(!handle_scrollbar_mouse(
            &mut state,
            mouse(MouseEventKind::Drag(MouseButton::Left), column.x, 7)
        ));

        // A drag left behind by a release outside the terminal must not swallow a new press.
        assert!(handle_scrollbar_mouse(
            &mut state,
            mouse(MouseEventKind::Down(MouseButton::Left), column.x, 12)
        ));
        assert!(!handle_scrollbar_mouse(
            &mut state,
            mouse(MouseEventKind::Down(MouseButton::Left), column.x - 1, 7)
        ));
        assert!(
            state.convo_scrollbar_drag.is_none(),
            "a press elsewhere starts a new interaction"
        );

        // The session modal owns the pointer while it is open.
        state.focus = FocusPane::Sessions;
        assert!(!handle_scrollbar_mouse(
            &mut state,
            mouse(MouseEventKind::Down(MouseButton::Left), column.x, 7)
        ));
    }

    /// 70 timeline rows in a 20-row sidebar track, 10 visible, parked at the tail.
    fn with_timeline_scrollbar(mut state: AppState) -> AppState {
        state.timeline_max_scroll = 60;
        state.timeline_scroll_from_bottom = 0;
        state.timeline_scrollbar = ScrollbarGeometry::layout(
            PaneRect {
                x: 49,
                y: 2,
                width: 1,
                height: 20,
            },
            70,
            10,
            60,
        );
        state
    }

    #[test]
    fn sidebar_scroll_column_drags_without_taking_focus() {
        let mut state = with_timeline_scrollbar(scrollable_state());
        let column = state
            .timeline_scrollbar
            .expect("fixture must overflow")
            .track;
        assert_eq!(state.timeline_scrollbar.unwrap().thumb_y, 20);

        // Pressing the thumb starts a drag; the sidebar keeps the keyboard focus it had.
        let press = mouse(MouseEventKind::Down(MouseButton::Left), column.x, 20);
        assert!(handle_scrollbar_mouse(&mut state, press));
        assert!(state.timeline_scrollbar_drag.is_some());
        assert_eq!(state.focus, FocusPane::Input);
        assert_eq!(state.timeline_scroll_from_bottom, 0);

        // Dragging to the top row scrolls the tree to its head, and back down to the tail.
        let to_top = mouse(MouseEventKind::Drag(MouseButton::Left), column.x, column.y);
        assert!(handle_scrollbar_mouse(&mut state, to_top));
        assert_eq!(state.timeline_scroll_from_bottom, 60);
        let to_bottom = mouse(
            MouseEventKind::Drag(MouseButton::Left),
            column.x,
            column.y + column.height - 1,
        );
        assert!(handle_scrollbar_mouse(&mut state, to_bottom));
        assert_eq!(state.timeline_scroll_from_bottom, 0);

        let release = mouse(MouseEventKind::Up(MouseButton::Left), column.x, column.y + 1);
        assert!(handle_scrollbar_mouse(&mut state, release));
        assert!(state.timeline_scrollbar_drag.is_none());
    }

    #[test]
    fn collapsed_steps_keep_the_worst_outcome_on_one_track_cell() {
        let mut state = scrollable_state();
        let column = state.convo_scrollbar.expect("fixture must overflow").track;
        state.convo_markers = vec![
            step_marker(column.y + 5, ScrollMarkerKind::Pass, 10),
            step_marker(column.y + 5, ScrollMarkerKind::Edit, 20),
            step_marker(column.y + 5, ScrollMarkerKind::Fail, 30),
        ];

        // Three steps on one cell: the failure has to be the one the reader sees and picks.
        let idx = state
            .convo_marker_index_at(column.x, column.y + 5)
            .expect("collision row must be hit");
        assert_eq!(state.convo_markers[idx].kind, ScrollMarkerKind::Fail);
        assert!(state.convo_marker_index_at(column.x - 1, column.y + 5).is_none());
    }

    #[test]
    fn hovering_a_dot_raises_its_card_and_leaving_drops_it() {
        let mut state = scrollable_state();
        let column = state.convo_scrollbar.expect("fixture must overflow").track;
        state.convo_markers = vec![step_marker(column.y + 4, ScrollMarkerKind::Edit, 12)];

        handle_scrollbar_mouse(&mut state, mouse(MouseEventKind::Moved, column.x, column.y + 4));
        assert_eq!(state.hovered_convo_marker, Some(0));

        // Sliding off the column, and sliding onto bare track with no step, both clear the card.
        handle_scrollbar_mouse(&mut state, mouse(MouseEventKind::Moved, column.x, column.y + 6));
        assert_eq!(state.hovered_convo_marker, None);
        handle_scrollbar_mouse(&mut state, mouse(MouseEventKind::Moved, column.x - 2, column.y + 4));
        assert_eq!(state.hovered_convo_marker, None);
    }

    #[test]
    fn clicking_a_dot_scrolls_the_log_to_that_exact_step() {
        let mut state = scrollable_state();
        let column = state.convo_scrollbar.expect("fixture must overflow").track;
        let mut marker = step_marker(column.y + 7, ScrollMarkerKind::Pass, 33);
        marker.timeline_flat_idx = Some(4);
        state.convo_markers = vec![marker];

        // A bare-track press on this row used to jump proportionally (row 7 lands on 25).
        let click = mouse(MouseEventKind::Down(MouseButton::Left), column.x, column.y + 7);
        assert!(handle_scrollbar_mouse(&mut state, click));
        assert_eq!(state.convo_scroll_start, 33);
        assert_eq!(state.selected_timeline_idx, 4);
        // Selecting a step is not a drag: the thumb stays where it is.
        assert!(state.convo_scrollbar_drag.is_none());
    }

    #[test]
    fn clicking_a_marker_inside_the_thumb_jumps_on_release() {
        let mut state = scrollable_state();
        let column = state.convo_scrollbar.expect("fixture must overflow").track;
        let marker_row = column.y + 15;
        assert!(
            state
                .convo_scrollbar
                .is_some_and(|geometry| geometry.holds_thumb(marker_row)),
            "fixture must put the marker on the thumb"
        );
        let mut marker = step_marker(marker_row, ScrollMarkerKind::Fail, 33);
        marker.timeline_flat_idx = Some(4);
        state.convo_markers = vec![marker];
        state.convo_entry_rows = vec![33];

        let press = mouse(MouseEventKind::Down(MouseButton::Left), column.x, marker_row);
        assert!(handle_scrollbar_mouse(&mut state, press));
        assert_eq!(state.convo_scroll_start, 50, "a press alone must not jump");
        assert!(state.pending_marker_click.is_some());
        assert!(state.convo_scrollbar_drag.is_some());

        let release = mouse(MouseEventKind::Up(MouseButton::Left), column.x, marker_row);
        assert!(handle_scrollbar_mouse(&mut state, release));
        assert_eq!(state.convo_scroll_start, 33);
        assert_eq!(state.selected_timeline_idx, 4);
        assert_eq!(state.active_convo_flash_row(), Some(33));
        assert!(state.convo_scrollbar_drag.is_none());
        assert!(state.pending_marker_click.is_none());
    }

    #[test]
    fn dragging_from_a_marker_inside_the_thumb_scrolls_instead_of_jumping() {
        let mut state = scrollable_state();
        let column = state.convo_scrollbar.expect("fixture must overflow").track;
        let marker_row = column.y + 15;
        let mut marker = step_marker(marker_row, ScrollMarkerKind::Pass, 33);
        marker.timeline_flat_idx = Some(4);
        state.convo_markers = vec![marker];
        state.convo_entry_rows = vec![33];
        state.selected_timeline_idx = 0;

        let press = mouse(MouseEventKind::Down(MouseButton::Left), column.x, marker_row);
        assert!(handle_scrollbar_mouse(&mut state, press));
        let drag = mouse(MouseEventKind::Drag(MouseButton::Left), column.x, column.y);
        assert!(handle_scrollbar_mouse(&mut state, drag));
        assert!(
            state.pending_marker_click.is_none(),
            "moving to another row turns the press into a drag"
        );
        assert_eq!(state.convo_scroll_start, 0);

        let release = mouse(MouseEventKind::Up(MouseButton::Left), column.x, column.y);
        assert!(handle_scrollbar_mouse(&mut state, release));
        assert_eq!(state.selected_timeline_idx, 0, "a drag must not select a node");
        assert!(state.active_convo_flash_row().is_none());
    }

    #[test]
    fn clicking_a_marker_outside_thumb_still_jumps_immediately_on_down() {
        let mut state = scrollable_state();
        let column = state.convo_scrollbar.expect("fixture must overflow").track;
        let marker_row = column.y + 5;
        assert!(
            !state
                .convo_scrollbar
                .is_some_and(|geometry| geometry.holds_thumb(marker_row)),
            "fixture must put the marker outside the thumb"
        );
        let mut marker = step_marker(marker_row, ScrollMarkerKind::Edit, 33);
        marker.timeline_flat_idx = Some(2);
        state.convo_markers = vec![marker];
        state.convo_entry_rows = vec![33];

        let press = mouse(MouseEventKind::Down(MouseButton::Left), column.x, marker_row);
        assert!(handle_scrollbar_mouse(&mut state, press));
        assert_eq!(state.convo_scroll_start, 33);
        assert_eq!(state.selected_timeline_idx, 2);
        assert_eq!(state.active_convo_flash_row(), Some(33));
        assert!(state.convo_scrollbar_drag.is_none());
        assert!(state.pending_marker_click.is_none());
    }

    #[test]
    fn marker_click_near_bottom_sets_flash_even_when_scroll_clamps() {
        let mut state = scrollable_state();
        let column = state.convo_scrollbar.expect("fixture must overflow").track;
        let marker_row = column.y + 5;
        let marker = step_marker(marker_row, ScrollMarkerKind::Pass, 60);
        state.convo_markers = vec![marker];
        state.convo_entry_rows = vec![60];

        let click = mouse(MouseEventKind::Down(MouseButton::Left), column.x, marker_row);
        assert!(handle_scrollbar_mouse(&mut state, click));
        assert_eq!(
            state.convo_scroll_start, 50,
            "the target is already inside the bottom screen, so the viewport clamps"
        );
        assert_eq!(state.active_convo_flash_row(), Some(60));
    }
}

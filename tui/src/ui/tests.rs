use super::text::*;
use super::*;
use crate::protocol::WireEvent;
use crate::state::{
    BranchMeta, ConversationEntry, ConvoRowFlash, FocusPane, HitTarget, TextSelection,
    TimelineChildNode, TimelineEpoch, TimelineNodeKind, ToolCardItem,
};
use ratatui::backend::TestBackend;
use ratatui::Terminal;
use std::time::Instant;

fn sample_state() -> AppState {
    let mut state = AppState::new();
    state.apply_wire(WireEvent::SessionReady {
        session: "render-test".to_owned(),
        cwd: "C:/repo".to_owned(),
        model: "stub-model".to_owned(),
        context_window: 128_000,
        max_turns: 50,
        rot_gc_pct: 40,
        title: None,
        parent_session: None,
        renamed_from: None,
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
    // The scroll lane takes one column from every label, so nodes are matched by their stable
    // prefix rather than the full path.
    assert!(rendered.contains("file_30"), "latest timeline node must stay visible");

    // Scrolling timeline up must reach earlier nodes independently of selection/focus.
    state.scroll_timeline(100);
    let top_view = render_at(110, 22, &mut state);
    assert!(top_view.contains("E0"), "scrolling timeline up must reach the top epoch");
    assert!(!top_view.contains("file_30"));

    // Scrolling back down must immediately return toward the latest nodes.
    state.scroll_timeline(-100);
    let bottom_view = render_at(110, 22, &mut state);
    assert!(bottom_view.contains("file_30"));
}

#[test]
fn sidebar_scroll_column_is_drawn_in_a_reserved_lane_and_drags() {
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

    let tail_buffer = render_buffer(110, 22, &mut state);
    let tail = state
        .timeline_scrollbar
        .expect("overflowing timeline draws a column");
    let x = tail.track.x;
    assert_eq!(
        x,
        state.sidebar_area.x + state.sidebar_area.width - 1,
        "the scroll lane is the sidebar's last column"
    );
    assert_eq!(tail_buffer[(x, tail.thumb_y)].symbol(), "█");
    assert_eq!(
        state.hit_at(x, state.sidebar_area.y),
        None,
        "the scroll lane never belongs to a timeline row"
    );

    // Grab the thumb and drag it to the top of the track: the tree rewinds to its head and the
    // repainted thumb lands where the pointer holds it.
    assert!(state.begin_timeline_scrollbar_drag(x, tail.thumb_y));
    state.move_timeline_scrollbar_to(tail.track.y);
    let head_buffer = render_buffer(110, 22, &mut state);
    let head = state
        .timeline_scrollbar
        .expect("column stays drawn");
    assert_eq!(head.thumb_y, head.track.y);
    assert_eq!(head_buffer[(x, head.track.y)].symbol(), "█");
    assert!(state.end_timeline_scrollbar_drag());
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
        .convo_lines
        .iter()
        .position(|l| l.contains("Answer with"))
        .expect("answer row visible");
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
    state.convo_lines = vec!["alpha".to_owned(), "beta".to_owned(), "gamma".to_owned()];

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
fn selection_persists_across_scroll_and_extracts_offscreen_lines() {
    let mut state = sample_state();
    state.sidebar_open = false;
    state.entries.clear();
    state.entries.push(ConversationEntry::Assistant {
        text: (1..=40)
            .map(|i| format!("line-{i:02} payload"))
            .collect::<Vec<_>>()
            .join("\n"),
        streaming: false,
    });
    let _ = render_at(100, 20, &mut state);
    assert!(state.convo_max_scroll > 5, "fixture must overflow the viewport");

    let bottom_row = state.convo_lines.len() - 1;
    state.selection = Some(TextSelection {
        anchor: (20, bottom_row),
        cursor: (20, bottom_row),
        dragging: true,
    });

    // Scroll up while dragging: the anchor row leaves the viewport, the cursor follows the pointer.
    state.scroll_convo(12);
    let top_in_view = state.convo_scroll_start;
    if let Some(sel) = &mut state.selection {
        sel.cursor = (0, top_in_view);
        sel.dragging = false;
    }

    let _ = render_at(100, 20, &mut state);
    assert!(state.selection.is_some(), "scrolling must not clear the selection");
    let copied = state.extract_selection_text().expect("cross-page text");
    assert!(
        copied.contains("line-40 payload"),
        "must include the off-screen anchor row"
    );
    assert!(
        copied.lines().count() > state.convo_area.height as usize,
        "selection must span more lines than a single viewport"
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

#[test]
fn renders_session_picker_modal_and_top_bar_session_pill() {
    use crate::state::{PointerPane, SessionModalMode};
    use source_harness::session::{SessionStatus, SessionSummary};

    let mut state = sample_state();
    state.metrics.parent_session = Some("main".to_owned());
    let top_screen = render_at(120, 36, &mut state);
    assert!(top_screen.contains("render-test"));
    assert!(top_screen.contains("⎇ main"));
    assert!(top_screen.contains("[Ctrl+S]"));
    assert!(state.top_session_pill_area.width > 0);
    assert_eq!(
        state.pointer_pane(state.top_session_pill_area.x, state.top_session_pill_area.y),
        PointerPane::TopBar
    );

    // Populate sessions and open the Session Picker modal
    state.apply_wire(WireEvent::SessionList {
        active: "render-test".to_owned(),
        sessions: vec![
            SessionSummary {
                name: "main".to_owned(),
                title: Some("Primary work".to_owned()),
                auto_title: None,
                display_title: "Primary work".to_owned(),
                status: SessionStatus::Done,
                pause_reason: None,
                pinned: true,
                archived: false,
                is_current: false,
                is_locked: false,
                created_ms: 1000,
                updated_ms: 2000,
                event_count: 10,
                run_count: 2,
                epoch_count: 1,
                last_model: Some("stub-model".to_owned()),
                disk_bytes: 4096,
                branch: None,
                children: vec!["render-test".to_owned()],
            },
            SessionSummary {
                name: "render-test".to_owned(),
                title: None,
                auto_title: Some("Render experiment".to_owned()),
                display_title: "Render experiment".to_owned(),
                status: SessionStatus::Running,
                pause_reason: None,
                pinned: false,
                archived: false,
                is_current: true,
                is_locked: true,
                created_ms: 1500,
                updated_ms: 2500,
                event_count: 4,
                run_count: 1,
                epoch_count: 1,
                last_model: Some("stub-model".to_owned()),
                disk_bytes: 2048,
                branch: None,
                children: Vec::new(),
            },
        ],
    });
    state.focus = FocusPane::Sessions;
    let modal_screen = render_at(120, 36, &mut state);
    assert!(modal_screen.contains("Sessions (2)"));
    assert!(modal_screen.contains("Primary work"));
    assert!(modal_screen.contains("render-test"));
    assert_eq!(state.session_picker.row_hits.len(), 2);

    state.session_picker.mode = SessionModalMode::ConfirmDelete {
        target: "main".to_owned(),
    };
    let confirm_screen = render_at(120, 36, &mut state);
    assert!(confirm_screen.contains("Delete `main`?"));
}

/// Renders and keeps the buffer so cell backgrounds can be inspected.
fn render_buffer(width: u16, height: u16, state: &mut AppState) -> ratatui::buffer::Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| draw(frame, state)).unwrap();
    terminal.backend().buffer().clone()
}

#[test]
fn own_prompt_is_a_full_width_band_that_answers_do_not_share() {
    let mut state = sample_state();
    state.sidebar_open = false;
    state.entries.clear();
    state.entries.push(ConversationEntry::User {
        text: "rebuild the binary please".to_owned(),
    });
    state.entries.push(ConversationEntry::Assistant {
        text: "Done, the release binary is rebuilt.".to_owned(),
        streaming: false,
    });
    let buffer = render_buffer(80, 18, &mut state);

    let convo = state.convo_area;
    let band_right = convo.x + convo.width - 1;
    // Locate the prompt row and check the band spans the pane instead of just the text.
    let mut prompt_row = None;
    for y in convo.y..convo.y + convo.height {
        let mut row = String::new();
        for x in convo.x..band_right {
            row.push_str(buffer[(x, y)].symbol());
        }
        if row.contains("you") {
            prompt_row = Some(y);
            break;
        }
    }
    let prompt_row = prompt_row.expect("prompt band header must be visible");

    let left_cell = &buffer[(convo.x, prompt_row)];
    let far_right = &buffer[(band_right - 1, prompt_row)];
    assert_eq!(
        left_cell.bg, far_right.bg,
        "band must fill the whole row, not stop at the text"
    );
    assert_ne!(left_cell.bg, ratatui::style::Color::Rgb(11, 14, 20), "band needs its own background");

    // The answer must stay on the plain log background so the two are unmistakable.
    let answer_row = (prompt_row + 2..convo.y + convo.height)
        .find(|&y| {
            let mut row = String::new();
            for x in convo.x..band_right {
                row.push_str(buffer[(x, y)].symbol());
            }
            row.contains("rebuilt")
        })
        .expect("answer line must be visible");
    assert_ne!(
        buffer[(convo.x + 2, answer_row)].bg,
        left_cell.bg,
        "assistant text must not share the prompt band background"
    );
}

#[test]
fn scroll_column_appears_only_when_the_log_overflows() {
    let mut state = sample_state();
    state.sidebar_open = false;
    let fits = render_buffer(80, 18, &mut state);
    let track_x = state.convo_area.x + state.convo_area.width - 1;
    let fits_col: String = (state.convo_area.y..state.convo_area.y + state.convo_area.height)
        .map(|y| fits[(track_x, y)].symbol().to_owned())
        .collect();
    assert!(
        !fits_col.contains('█'),
        "no scroll thumb when everything fits: {fits_col:?}"
    );

    state.entries.push(ConversationEntry::Assistant {
        text: (1..=40).map(|i| format!("overflow-{i:02}")).collect::<Vec<_>>().join("\n"),
        streaming: false,
    });
    let tall = render_buffer(80, 18, &mut state);
    let tall_col: String = (state.convo_area.y..state.convo_area.y + state.convo_area.height)
        .map(|y| tall[(track_x, y)].symbol().to_owned())
        .collect();
    assert!(
        tall_col.contains('█'),
        "overflowing log needs a visible thumb: {tall_col:?}"
    );
}

#[test]
fn scroll_column_thumb_is_drawn_where_a_drag_can_grab_it() {
    let mut state = sample_state();
    state.sidebar_open = false;
    state.entries.clear();
    state.entries.push(ConversationEntry::Assistant {
        text: (1..=80)
            .map(|i| format!("drag-{i:02}"))
            .collect::<Vec<_>>()
            .join("\n"),
        streaming: false,
    });

    let tail_buffer = render_buffer(80, 20, &mut state);
    let tail = state.convo_scrollbar.expect("overflowing log draws a column");
    let x = tail.track.x;
    let column = |buffer: &ratatui::buffer::Buffer| -> String {
        (tail.track.y..tail.track.y + tail.track.height)
            .map(|y| buffer[(x, y)].symbol().to_owned())
            .collect()
    };
    assert_eq!(
        tail.thumb_y,
        tail.track.y + tail.track.height - tail.thumb_height,
        "the thumb starts at the tail, where the log opens"
    );
    assert_eq!(tail_buffer[(x, tail.thumb_y)].symbol(), "█");
    assert!(column(&tail_buffer).chars().all(|c| c == '│' || c == '█'));

    // Grab the thumb and drag it to the top of the track: the head of the log scrolls in and
    // the repainted thumb sits on the row the pointer holds.
    assert!(state.begin_convo_scrollbar_drag(x, tail.thumb_y));
    state.move_convo_scrollbar_to(tail.track.y);
    let head_buffer = render_buffer(80, 20, &mut state);
    let head = state.convo_scrollbar.expect("column stays drawn");
    assert_eq!(head.thumb_y, head.track.y);
    assert_eq!(head_buffer[(x, head.track.y)].symbol(), "█");
    assert_eq!(head_buffer[(x, head.track.y + 1)].symbol(), "│");

    // Dragging back to the last row returns to the tail and releasing ends the drag.
    state.move_convo_scrollbar_to(tail.track.y + tail.track.height - 1);
    let bottom_buffer = render_buffer(80, 20, &mut state);
    let bottom = state.convo_scrollbar.expect("column stays drawn");
    assert_eq!(
        bottom.thumb_y,
        bottom.track.y + bottom.track.height - bottom.thumb_height
    );
    assert_eq!(bottom_buffer[(x, bottom.thumb_y)].symbol(), "█");
    assert!(state.end_convo_scrollbar_drag());
    assert!(state.convo_scrollbar_drag.is_none());
}

#[test]
fn prompt_jumps_walk_backwards_and_forwards_between_prompts() {
    let mut state = sample_state();
    state.sidebar_open = false;
    state.entries.clear();
    for i in 0..6 {
        state.entries.push(ConversationEntry::User { text: format!("prompt-{i}") });
        state.entries.push(ConversationEntry::Assistant {
            text: (0..8).map(|j| format!("answer-{i}-{j}")).collect::<Vec<_>>().join("\n"),
            streaming: false,
        });
    }
    let _ = render_at(80, 18, &mut state);
    assert_eq!(state.convo_user_rows.len(), 6, "every prompt needs a jump target");
    assert!(state.convo_max_scroll > 0, "fixture must overflow");

    // From the tail, walking backwards must visit strictly earlier prompts.
    let tail_start = state.convo_scroll_start;
    state.jump_to_prompt(-1);
    let first_jump = state.convo_scroll_start;
    assert!(first_jump < tail_start, "Ctrl+Up must move towards the head");
    state.jump_to_prompt(-1);
    assert!(state.convo_scroll_start < first_jump, "each Ctrl+Up must advance further");

    // And walking forwards returns towards the tail.
    let before = state.convo_scroll_start;
    state.jump_to_prompt(1);
    assert!(state.convo_scroll_start > before, "Ctrl+Down must move towards the tail");
}

/// Cells whose background must equal `want`, skipping the trailing half of a wide glyph:
/// ratatui's backend diff never writes those cells, so only the leading cell carries style.
fn band_cells(buf: &ratatui::buffer::Buffer, y: u16, x0: u16, x1: u16) -> Vec<ratatui::style::Color> {
    let mut out = Vec::new();
    let mut x = x0;
    while x < x1 {
        let sym = buf[(x, y)].symbol().to_owned();
        let w = ratatui::text::Line::raw(sym.as_str()).width().max(1);
        out.push(buf[(x, y)].bg);
        x = x.saturating_add(w as u16);
    }
    out
}

#[test]
fn own_prompt_band_covers_the_whole_row_including_a_cjk_prompt() {
    let mut state = sample_state();
    state.sidebar_open = false;
    state.entries.clear();
    state.entries.push(ConversationEntry::User {
        text: "我发的内容几乎无法辨认 能否做个明显的区分".to_owned(),
    });
    state.entries.push(ConversationEntry::Assistant {
        text: "已经改好了".to_owned(),
        streaming: false,
    });
    let buffer = render_buffer(80, 18, &mut state);
    let convo = state.convo_area;
    let band_w = convo.width.saturating_sub(1);

    let mut text_row = None;
    for y in convo.y..convo.y + convo.height {
        let mut row = String::new();
        for x in convo.x..convo.x + band_w {
            row.push_str(buffer[(x, y)].symbol());
        }
        if row.replace(' ', "").contains("无法辨认") {
            text_row = Some(y);
            break;
        }
    }
    let text_row = text_row.expect("prompt text row must be visible");

    // Every leading cell of the prompt row, CJK included, must carry the band background.
    for bg in band_cells(&buffer, text_row, convo.x, convo.x + band_w) {
        assert_eq!(bg, ratatui::style::Color::Rgb(20, 40, 33), "band has a gap");
    }

    // The prompt header ("▌ you") and the answer keep their own backgrounds.
    let header_row = text_row - 1;
    assert_eq!(
        buffer[(convo.x, header_row)].bg,
        ratatui::style::Color::Rgb(20, 40, 33)
    );
    let answer_row = (text_row + 2..convo.y + convo.height)
        .find(|&y| {
            let mut row = String::new();
            for x in convo.x..convo.x + band_w {
                row.push_str(buffer[(x, y)].symbol());
            }
            row.replace(' ', "").contains("已经改好")
        })
        .expect("answer must be visible");
    assert_ne!(
        buffer[(convo.x + 1, answer_row)].bg,
        ratatui::style::Color::Rgb(20, 40, 33),
        "assistant text must not sit on the prompt band"
    );
}

/// The sample run repeated until the log outgrows a short terminal, so the scroll column exists.
fn overflowing_state() -> AppState {
    let mut state = sample_state();
    for turn in 2..14 {
        state.apply_wire(WireEvent::TurnStart { turn });
        state.apply_wire(WireEvent::ToolCall {
            turn,
            event_seq: 10 + turn,
            checkpoint_seq: Some(11 + turn),
            workspace_changed: false,
            name: "validate".to_owned(),
            arguments: r#"{"check":"unit"}"#.to_owned(),
            status: "failed".to_owned(),
            delivery: None,
            result_ref: Some(format!("r{turn}")),
            error_code: Some("FAILED".to_owned()),
            response_bytes: 64,
            duration_ms: 120,
        });
        state.apply_wire(WireEvent::TextDelta {
            delta: format!("第 {turn} 轮回答"),
        });
        state.apply_wire(WireEvent::TurnComplete {
            input_tokens: 1_000,
            cached_input_tokens: 0,
            output_tokens: 20,
            latency_ms: 100,
        });
    }
    state
}

#[test]
fn the_scroll_column_stays_a_plain_draggable_thumb() {
    let mut state = overflowing_state();
    let _ = render_at(80, 24, &mut state);
    let geometry = state
        .convo_scrollbar
        .expect("the repeated run must overflow a 24-row terminal");
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| draw(frame, &mut state)).unwrap();
    let buffer = terminal.backend().buffer();
    let track = geometry.track;

    // Only the thumb and its bare track may reach the column: no overview dot, and therefore
    // nothing for a hover card to describe.
    let mut painted = String::new();
    for row in track.y..track.y.saturating_add(track.height) {
        let symbol = buffer[(track.x, row)].symbol().to_owned();
        assert!(
            symbol == "█" || symbol == "│",
            "row {row} painted {symbol:?} instead of the plain thumb or track"
        );
        painted.push_str(&symbol);
    }
    assert!(!painted.contains('▪'), "no step dot is painted: {painted:?}");
    assert!(!painted.contains('●'), "no hovered step dot is painted: {painted:?}");
    let frame_text = render_at(80, 24, &mut state);
    assert!(
        !frame_text.contains('┌'),
        "no hover card is drawn over the log any more"
    );

    // The plain thumb still supports both gestures: grab-and-drag, and click-to-locate.
    let thumb_row = geometry.thumb_y;
    assert!(state.begin_convo_scrollbar_drag(track.x, thumb_row));
    assert!(state.end_convo_scrollbar_drag());
    let parked = state.convo_scroll_start;
    assert!(state.begin_convo_scrollbar_drag(track.x, track.y));
    assert!(state.end_convo_scrollbar_drag());
    assert!(
        state.convo_scroll_start < parked,
        "a bare-track press must still jump towards the head of the log"
    );
}

fn tool_card(tool: &str, target: &str) -> ToolCardItem {
    ToolCardItem {
        turn_step: "T1·S1".to_owned(),
        tool: tool.to_owned(),
        target: target.to_owned(),
        summary: "ok".to_owned(),
        status: "pass".to_owned(),
        duration_ms: 0,
        result_ref: None,
        detail_lines: None,
        expanded: false,
    }
}

/// The alternating Thought / tool-call rows of one long reasoning stretch, twice over.
fn process_group_state() -> AppState {
    let mut state = AppState::new();
    state.sidebar_open = false;
    state.entries.extend([
        ConversationEntry::User {
            text: "wire up the exporter".to_owned(),
        },
        ConversationEntry::Thinking {
            text: "first look around".to_owned(),
            duration_sec: 4.0,
            streaming: false,
            collapsed: true,
        },
        ConversationEntry::ToolGroup {
            tools: vec![tool_card("exec", "cargo test")],
            expanded: false,
            selected_tool: 0,
        },
        ConversationEntry::Thinking {
            text: "the failure is in the writer".to_owned(),
            duration_sec: 9.4,
            streaming: false,
            collapsed: true,
        },
        ConversationEntry::ToolGroup {
            tools: vec![tool_card("edit", "src/writer.rs")],
            expanded: false,
            selected_tool: 0,
        },
        ConversationEntry::Assistant {
            text: "Exporter wired up.".to_owned(),
            streaming: false,
        },
    ]);
    state
}

#[test]
fn process_group_merges_consecutive_thinking_and_tools_by_default() {
    let mut state = process_group_state();
    let _ = render_at(100, 30, &mut state);

    // One row stands in for the whole stretch, and it counts what it hides.
    let prompt_row = state
        .convo_lines
        .iter()
        .position(|line| line.contains("wire up the exporter"))
        .expect("the prompt is in the log");
    let answer_row = state
        .convo_lines
        .iter()
        .position(|line| line.contains("Exporter wired up."))
        .expect("the answer is in the log");
    let between: Vec<&String> = state.convo_lines[prompt_row + 1..answer_row]
        .iter()
        .filter(|line| !line.trim().is_empty())
        .collect();
    assert_eq!(
        between.len(),
        1,
        "four steps must collapse to one row, found {between:?}"
    );
    let summary = between[0];
    assert!(summary.contains("2 thoughts"), "the thought count is kept: {summary}");
    assert!(summary.contains("2 tool calls"), "the tool count is kept: {summary}");
    assert!(summary.contains("13.4s"), "thinking + tool time is kept: {summary}");
    assert!(
        summary.contains("click/Tab expand"),
        "the folded row says how to open it: {summary}"
    );
    assert!(!summary.contains("Thought"), "no member header survives: {summary}");
    assert!(
        !state.convo_lines.iter().any(|line| line.contains("first look around")),
        "member detail stays hidden while folded"
    );

    // Every member entry resolves to that one row, so a timeline jump to any step still lands
    // on something the reader can see.
    let summary_row = prompt_row + 1 + state.convo_lines[prompt_row + 1..answer_row]
        .iter()
        .position(|line| line == summary)
        .unwrap();
    for (entry, row) in state.convo_entry_rows.iter().enumerate().take(5).skip(1) {
        assert_eq!(
            *row, summary_row,
            "entry {entry} must map to the folded summary row"
        );
    }
}

/// Empty tool groups reach the render walk too; they must not stall it or print a bare arrow.
#[test]
fn a_group_of_empty_steps_still_renders_one_row() {
    let mut state = AppState::new();
    state.sidebar_open = false;
    state.entries = vec![
        ConversationEntry::User {
            text: "start".to_owned(),
        },
        ConversationEntry::ToolGroup {
            tools: Vec::new(),
            expanded: false,
            selected_tool: 0,
        },
        ConversationEntry::ToolGroup {
            tools: Vec::new(),
            expanded: false,
            selected_tool: 0,
        },
    ];
    let view = render_at(80, 18, &mut state);
    assert!(
        view.contains("2 steps"),
        "a run with no thoughts and no tools still names its size: {view}"
    );
    assert_eq!(state.convo_entry_rows[1], state.convo_entry_rows[2]);
}

#[test]
fn clicking_process_group_header_toggles_expand_and_collapse() {
    let mut state = process_group_state();
    let _ = render_at(100, 30, &mut state);
    let hit = state
        .convo_hits
        .iter()
        .flatten()
        .copied()
        .find(|hit| matches!(hit, HitTarget::ProcessGroupHeader(_)))
        .expect("the folded row must be a click target");
    let HitTarget::ProcessGroupHeader(start) = hit else {
        unreachable!()
    };
    assert_eq!(start, 1, "the group is keyed by its first entry");

    assert!(state.toggle_process_group(start), "the first click opens the group");
    let expanded = render_at(100, 30, &mut state);
    assert!(
        expanded.contains("▾ 2 thoughts · 2 tool calls"),
        "the header reports the open state: {expanded}"
    );
    assert!(
        expanded.contains("click/Tab collapse"),
        "the header still says how to fold it again"
    );
    assert!(
        expanded.contains("Thought · 1 line"),
        "each thought keeps its own header: {expanded}"
    );
    assert!(
        state.convo_hits.iter().flatten().any(|hit| matches!(hit, HitTarget::ThinkingHeader(_))),
        "each thought keeps its own click target"
    );
    assert!(
        state.convo_hits.iter().flatten().any(|hit| matches!(hit, HitTarget::ToolGroupHeader(_))),
        "each tool group keeps its own click target"
    );
    assert!(
        expanded.contains("  ▸ 1 tool call"),
        "members are indented under the header: {expanded}"
    );

    // The member still owns its own toggle: opening the thought reveals its text.
    let thought = state
        .convo_hits
        .iter()
        .flatten()
        .copied()
        .find(|hit| matches!(hit, HitTarget::ThinkingHeader(_)))
        .expect("a member thought is a click target");
    let HitTarget::ThinkingHeader(thought_idx) = thought else {
        unreachable!()
    };
    state.toggle_thinking_at(thought_idx);
    let member_view = render_at(100, 30, &mut state);
    assert!(
        member_view.contains("first look around"),
        "an opened thought shows its text inside the group: {member_view}"
    );

    assert!(!state.toggle_process_group(start), "the second click folds it back");
    let folded = render_at(100, 30, &mut state);
    assert!(
        !folded.contains("first look around"),
        "the detail is hidden again once the group is folded"
    );
}

#[test]
fn clicking_timeline_node_auto_expands_enclosing_process_group() {
    let mut state = process_group_state();
    let mut node = TimelineChildNode {
        kind: TimelineNodeKind::Edit,
        label: "✎ writer".to_owned(),
        seq: Some(2),
        target_seq: None,
        detail: "edit of src/writer.rs".to_owned(),
        branches: Vec::new(),
        expanded: false,
        entry_idx: Some(3),
    };
    node.entry_idx = Some(3);
    state.epochs = vec![TimelineEpoch {
        epoch: 0,
        icon: "◉".to_owned().leak() as &'static str,
        turns: 1,
        steps: 4,
        ledger_tag: None,
        active: true,
        collapsed: false,
        children: vec![
            TimelineChildNode {
                kind: TimelineNodeKind::RunStart,
                label: "▶ R1".to_owned(),
                seq: Some(1),
                target_seq: None,
                detail: "run start".to_owned(),
                branches: Vec::new(),
                expanded: false,
                entry_idx: Some(0),
            },
            node,
        ],
    }];
    let _ = render_at(100, 30, &mut state);
    let folded_row = state.convo_entry_rows[3];

    state.click_timeline_node(1);
    assert!(
        state.expanded_process_groups.contains(&1),
        "the node sits inside the folded group, so that group has to open"
    );
    let after = render_at(100, 30, &mut state);
    assert!(
        after.contains("▾ 2 thoughts · 2 tool calls"),
        "the group under the clicked node is open: {after}"
    );
    let row = state.convo_entry_rows[3];
    assert_ne!(row, folded_row, "the opened member has its own row now");
    assert_eq!(
        state.convo_scroll_start,
        row.min(state.convo_max_scroll),
        "the log followed the node to its row"
    );
    assert_eq!(state.active_convo_flash_row(), Some(row));
    assert!(state.pending_convo_entry.is_none(), "the jump is resolved once");
}

#[test]
fn the_help_overlay_lists_the_hidden_keys_and_every_command() {
    let mut state = sample_state();
    state.help_open = true;
    let screen = render_at(110, 32, &mut state);
    assert!(screen.contains("Ctrl+Y"), "the overlay lists the copy key");
    assert!(screen.contains(":switch"), "the overlay lists every command");
    assert!(screen.contains("manual handoff"), "the timeline keys are listed too");

    state.help_open = false;
    let plain = render_at(110, 32, &mut state);
    // The chrome already mentions some keys, so the check uses a phrase only the overlay has.
    assert!(!plain.contains("this cheat sheet"), "the cheat sheet is gone once closed");
}

#[test]
fn the_command_popup_shows_above_the_input_box() {
    let mut state = sample_state();
    state.input = ":sw".to_owned();
    state.cursor_byte = 3;
    state.sync_completion();
    // The first frame records the input box the popup anchors to.
    let _ = render_at(110, 32, &mut state);
    let screen = render_at(110, 32, &mut state);
    assert!(screen.contains(":switch"), "the matching command must be listed");
    assert!(
        screen.contains("switch to another session"),
        "each row carries its one-line explanation"
    );
}

#[test]
fn thinking_is_collapsed_by_default_and_expands_on_toggle() {
    let mut state = sample_state();
    state.sidebar_open = false;

    let collapsed_view = render_at(120, 36, &mut state);
    assert!(
        !collapsed_view.contains("weighing the options"),
        "thinking body must be hidden while collapsed:\n{collapsed_view}"
    );
    assert!(
        collapsed_view.contains("▸ Thought · 1 line"),
        "collapsed header missing summary:\n{collapsed_view}"
    );
    assert!(
        collapsed_view.contains("click/Ctrl+K expand"),
        "collapsed header missing expand hint:\n{collapsed_view}"
    );

    state.toggle_latest_thinking();
    let expanded_view = render_at(120, 36, &mut state);
    assert!(
        expanded_view.contains("weighing the options"),
        "expanded view must show thinking body:\n{expanded_view}"
    );
    assert!(
        expanded_view.contains("▾ Thought · 1 line"),
        "expanded header missing summary:\n{expanded_view}"
    );
    assert!(
        expanded_view.contains("click/Ctrl+K collapse"),
        "expanded header missing collapse hint:\n{expanded_view}"
    );
}

#[test]
fn flashed_conversation_row_gets_a_visible_highlight() {
    let mut state = sample_state();
    state.sidebar_open = false;
    state.entries.clear();
    state.entries.push(ConversationEntry::User {
        text: "hello".to_owned(),
    });
    state.entries.push(ConversationEntry::Assistant {
        text: "flash target line".to_owned(),
        streaming: false,
    });
    let _ = render_at(80, 18, &mut state);
    state.jump_convo_to_row(0);
    state.convo_row_flash = Some(ConvoRowFlash {
        entry_idx: Some(1),
        fallback_visual_row: 0,
        started_at: Instant::now(),
    });
    let buffer = render_buffer(80, 18, &mut state);
    let flash_row = state
        .active_convo_flash_row()
        .expect("a fresh jump must leave a flash");
    let local = flash_row
        .checked_sub(state.convo_scroll_start)
        .expect("the flash row must be at or below the viewport start");
    assert!(
        local < state.convo_area.height as usize,
        "the flash target must be inside the viewport"
    );
    let y = state.convo_area.y + local as u16;
    let cell = &buffer[(state.convo_area.x + 1, y)];
    assert_eq!(
        cell.bg, BG_TOP,
        "the flashed row must carry a visible highlight background"
    );
}

fn render_tree_node(
    kind: TimelineNodeKind,
    label: &str,
    seq: usize,
    target_seq: Option<usize>,
    branches: Vec<String>,
) -> TimelineChildNode {
    TimelineChildNode {
        kind,
        label: label.to_owned(),
        seq: Some(seq),
        target_seq,
        detail: format!("detail for {label}"),
        branches,
        expanded: false,
        entry_idx: None,
    }
}

#[test]
fn branch_tree_rendering_respects_narrow_sidebar_width() {
    let mut state = sample_state();
    let mut children = vec![
        render_tree_node(
            TimelineNodeKind::RunStart,
            "▶ 中文分支起点，带着很长的中文标签",
            1,
            None,
            vec!["exp-from-1".to_owned(), "另一条中文支线".to_owned()],
        ),
        render_tree_node(
            TimelineNodeKind::Edit,
            "✎ 被回滚的第一次尝试",
            2,
            None,
            vec!["exp-from-2".to_owned()],
        ),
        render_tree_node(
            TimelineNodeKind::Rollback,
            "↺ rollback",
            3,
            Some(1),
            Vec::new(),
        ),
        render_tree_node(
            TimelineNodeKind::Edit,
            "✎ 被回滚的第二次尝试",
            4,
            None,
            vec!["exp-from-4".to_owned()],
        ),
        render_tree_node(
            TimelineNodeKind::Rollback,
            "↺ rollback",
            5,
            Some(1),
            Vec::new(),
        ),
    ];
    for seq in 6..40 {
        let mut branches = Vec::new();
        if seq % 7 == 0 {
            branches.push(format!("exp-from-{seq}"));
        }
        children.push(render_tree_node(
            TimelineNodeKind::Edit,
            &format!("✎ 中文编辑文件_{seq:02}"),
            seq,
            None,
            branches,
        ));
    }
    state.epochs = vec![TimelineEpoch {
        epoch: 0,
        icon: "◉",
        turns: 1,
        steps: children.len(),
        ledger_tag: None,
        active: true,
        children,
        collapsed: false,
    }];
    state.sidebar_open = true;
    state.focus = FocusPane::Input;

    let _ = render_at(120, 28, &mut state);
    state.scroll_timeline(1000);
    let top = render_at(120, 28, &mut state);
    assert!(top.contains("Timeline"));
    assert!(
        top.contains("discarded"),
        "the folded rollback group must be visible at the top:\n{top}"
    );
    assert!(
        top.contains("1 branch"),
        "the folded group must keep its branch count visible in the narrow sidebar:\n{top}"
    );
    assert!(
        top.replace(' ', "").contains("中文分支起点"),
        "CJK labels must render without panic or overflow:\n{top}"
    );

    let sidebar = state.sidebar_area;
    assert_eq!(
        sidebar.width + 1,
        30,
        "a 120-column screen gives the sidebar 30 columns (one is its left border)"
    );
    let geometry = state
        .timeline_scrollbar
        .expect("the long branch tree must overflow and draw a scroll column");
    assert_eq!(
        geometry.track.x,
        sidebar.x + sidebar.width - 1,
        "the scroll column must sit in the reserved last column"
    );
    assert_eq!(geometry.track.y, sidebar.y);
    assert_eq!(geometry.track.height, sidebar.height);

    let buffer = render_buffer(120, 28, &mut state);
    for y in sidebar.y..sidebar.y + sidebar.height {
        let symbol = buffer[(geometry.track.x, y)].symbol();
        assert!(
            matches!(symbol, "│" | "█"),
            "the reserved scroll lane must not be overwritten by tree content: {symbol:?} at row {y}"
        );
    }
}

#[test]
fn discarded_group_header_is_a_hit_target_and_expands() {
    let mut state = sample_state();
    state.epochs = vec![TimelineEpoch {
        epoch: 0,
        icon: "◉",
        turns: 1,
        steps: 4,
        ledger_tag: None,
        active: true,
        children: vec![
            render_tree_node(
                TimelineNodeKind::RunStart,
                "▶ R1",
                1,
                None,
                Vec::new(),
            ),
            render_tree_node(
                TimelineNodeKind::Edit,
                "discarded step",
                2,
                None,
                Vec::new(),
            ),
            render_tree_node(
                TimelineNodeKind::Rollback,
                "↺ rollback",
                3,
                Some(1),
                Vec::new(),
            ),
            render_tree_node(
                TimelineNodeKind::Edit,
                "▶ trunk continues",
                4,
                None,
                Vec::new(),
            ),
        ],
        collapsed: false,
    }];
    state.focus = FocusPane::Input;
    let _ = render_at(120, 36, &mut state);
    let rollback_seq = state
        .sidebar_hits
        .iter()
        .flatten()
        .find_map(|hit| match hit {
            HitTarget::TimelineDiscardedGroup(seq) => Some(*seq),
            _ => None,
        })
        .expect("the folded rollback header must be clickable");
    assert!(!state
        .sidebar_hits
        .iter()
        .flatten()
        .any(|hit| matches!(hit, HitTarget::TimelineNode(1))));

    state.toggle_discarded_group(rollback_seq);
    let expanded = render_at(120, 36, &mut state);
    assert!(expanded.contains("discarded step"));
    assert!(state
        .sidebar_hits
        .iter()
        .flatten()
        .any(|hit| matches!(hit, HitTarget::TimelineNode(1))));
}

#[test]
fn branch_leaf_shows_optional_steps_and_lesson() {
    let mut state = sample_state();
    state.epochs = vec![TimelineEpoch {
        epoch: 0,
        icon: "◉",
        turns: 1,
        steps: 1,
        ledger_tag: None,
        active: true,
        children: vec![render_tree_node(
            TimelineNodeKind::RunStart,
            "▶ R1",
            1,
            None,
            vec!["exp-from-1".to_owned()],
        )],
        collapsed: false,
    }];
    state.branch_meta.insert(
        "exp-from-1".to_owned(),
        BranchMeta {
            name: "exp-from-1".to_owned(),
            steps: 5,
            lesson: Some("ok".to_owned()),
        },
    );
    state.focus = FocusPane::Input;
    let view = render_at(120, 36, &mut state);
    assert!(view.contains("exp-from-1"), "branch name must stay visible");
    assert!(view.contains("5S"), "branch steps must be shown:\n{view}");
    assert!(view.contains("ok"), "branch lesson must be shown:\n{view}");
}

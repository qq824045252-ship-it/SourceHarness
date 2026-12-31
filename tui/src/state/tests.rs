use crate::protocol::WireEvent;
use crate::scrollbar::ScrollbarGeometry;
use super::*;

#[test]
fn groups_consecutive_tools_and_summarizes_them() {
    let mut state = AppState::new();
    state.apply_wire(WireEvent::TurnStart { turn: 1 });
    state.apply_wire(WireEvent::ToolCall {
        turn: 1,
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
        name: "exec".to_owned(),
        arguments: r#"{"command":"cargo test"}"#.to_owned(),
        status: "ok".to_owned(),
        delivery: None,
        result_ref: Some("r2".to_owned()),
        error_code: None,
        response_bytes: 64,
        duration_ms: 120,
    });
    assert_eq!(state.entries.len(), 1);
    let ConversationEntry::ToolGroup { tools, expanded, .. } = &state.entries[0] else {
        panic!("expected tool group");
    };
    assert_eq!(tools.len(), 2);
    assert!(!expanded);
    let summary = summarize_tool_group(tools);
    assert_eq!(summary.label(), "2 tool calls · 1 exec · 1 read");
    assert_eq!(summary.total_ms, 132);
    assert_eq!(summary.fail_count, 0);
    assert!(!summary.has_fail());
    assert_eq!(state.metrics.total_steps, 2);
}

#[test]
fn calibrates_tok_per_sec_on_turn_complete() {
    let mut state = AppState::new();
    state.apply_wire(WireEvent::TurnStart { turn: 1 });
    state.metrics.ttft_sec = Some(0.5);
    state.apply_wire(WireEvent::TurnComplete {
        input_tokens: 10_000,
        cached_input_tokens: 8_500,
        output_tokens: 200,
        latency_ms: 2_500,
    });
    assert!(state.metrics.tok_calibrated);
    assert!((state.metrics.tok_per_sec - 100.0).abs() < 0.1);
    assert_eq!(state.metrics.ctx_tokens, 10_000);
}

#[test]
fn session_switch_resets_state_while_rename_preserves_conversation() {
    let mut state = AppState::new();
    state.apply_wire(WireEvent::SessionReady {
        session: "alpha".to_owned(),
        cwd: "/repo".to_owned(),
        model: "m1".to_owned(),
        context_window: 64_000,
        title: Some("Alpha".to_owned()),
        parent_session: None,
        renamed_from: None,
    });
    state.push_user_prompt("hello".to_owned());
    assert_eq!(state.entries.len(), 1);

    // Active-session rename preserves conversation entries.
    state.apply_wire(WireEvent::SessionReady {
        session: "alpha-renamed".to_owned(),
        cwd: "/repo".to_owned(),
        model: "m1".to_owned(),
        context_window: 64_000,
        title: Some("Alpha".to_owned()),
        parent_session: None,
        renamed_from: Some("alpha".to_owned()),
    });
    assert_eq!(state.metrics.task_name, "alpha-renamed");
    assert_eq!(state.entries.len(), 1);

    // Switching to another session resets conversation and token counters.
    state.metrics.in_tokens = 5000;
    state.apply_wire(WireEvent::SessionReady {
        session: "beta".to_owned(),
        cwd: "/repo".to_owned(),
        model: "m1".to_owned(),
        context_window: 64_000,
        title: None,
        parent_session: Some("alpha-renamed".to_owned()),
        renamed_from: None,
    });
    assert_eq!(state.metrics.task_name, "beta");
    assert_eq!(state.metrics.parent_session.as_deref(), Some("alpha-renamed"));
    assert!(state.entries.is_empty());
    assert_eq!(state.metrics.in_tokens, 0);
}

#[test]
fn scroll_convo_clamps_to_the_measured_max_and_keeps_viewport_start_in_sync() {
    let mut state = AppState::new();
    state.convo_max_scroll = 20;

    state.scroll_convo(10);
    assert_eq!(state.scroll_from_bottom, 10);
    assert_eq!(state.convo_scroll_start, 10);

    // Overshooting the head must not bank an invisible backlog: one tick back moves one line.
    state.scroll_convo(100);
    assert_eq!(state.scroll_from_bottom, 20);
    assert_eq!(state.convo_scroll_start, 0);
    state.scroll_convo(-1);
    assert_eq!(state.scroll_from_bottom, 19);
    assert_eq!(state.convo_scroll_start, 1);

    // Past the tail stays pinned at the tail.
    state.scroll_convo(-100);
    assert_eq!(state.scroll_from_bottom, 0);
    assert_eq!(state.convo_scroll_start, 20);
}

#[test]
fn scrollbar_drag_follows_the_grabbed_thumb_and_clamps_to_head_and_tail() {
    let mut state = AppState::new();
    let track = PaneRect {
        x: 39,
        y: 0,
        width: 1,
        height: 20,
    };
    state.convo_max_scroll = 50;
    state.convo_scroll_start = 50;
    state.convo_scrollbar = ScrollbarGeometry::layout(track, 100, 50, 50);

    assert!(
        !state.begin_convo_scrollbar_drag(30, 16),
        "a press beside the column is not a drag"
    );

    // Grab the middle of the thumb (rows 10..20) and drag it up: the grabbed row stays under
    // the pointer instead of jumping to the cursor's absolute position.
    assert!(state.begin_convo_scrollbar_drag(39, 16));
    assert_eq!(state.convo_scroll_start, 50, "grabbing alone does not scroll");
    state.move_convo_scrollbar_to(10);
    let moved = state.convo_scroll_start;
    assert!(moved < 50, "dragging up must move towards the head");
    let geometry = ScrollbarGeometry::layout(track, 100, 50, moved).unwrap();
    assert!(
        geometry.holds_thumb(10),
        "the pointer row must stay on the thumb it grabbed"
    );

    // The head and the tail are reachable and clamp exactly.
    state.move_convo_scrollbar_to(0);
    assert_eq!(state.convo_scroll_start, 0);
    assert_eq!(state.scroll_from_bottom, 50);
    state.move_convo_scrollbar_to(u16::MAX);
    assert_eq!(state.convo_scroll_start, 50);
    assert_eq!(state.scroll_from_bottom, 0);

    // The drag ends exactly once and later pointer moves are ignored.
    assert!(state.end_convo_scrollbar_drag());
    assert!(!state.end_convo_scrollbar_drag());
    state.move_convo_scrollbar_to(0);
    assert_eq!(state.convo_scroll_start, 50);
}

#[test]
fn slash_completion_filters_and_accepts_a_command() {
    let mut state = AppState::new();
    state.input = "/".to_owned();
    state.cursor_byte = 1;
    state.sync_completion();
    assert_eq!(
        state
            .completion
            .as_ref()
            .expect("a bare slash lists every command")
            .items
            .len(),
        COMMAND_TABLE.len()
    );

    state.input = "/sw".to_owned();
    state.cursor_byte = 3;
    state.sync_completion();
    let completion = state.completion.as_ref().expect("/sw must match /switch");
    assert_eq!(completion.items.len(), 1);
    assert_eq!(completion.items[0].insert, "/switch");

    assert!(state.accept_completion(), "an argument-taking command waits");
    assert_eq!(state.input, "/switch ");
    assert_eq!(state.cursor_byte, state.input.len());
    assert!(state.completion.is_none(), "accepting closes the popup");
}

#[test]
fn completion_closes_for_arguments_plain_text_and_finished_commands() {
    let mut state = AppState::new();
    for text in ["/switch main", "hello", "/resume", "/home/user/file.rs"] {
        state.input = text.to_owned();
        state.cursor_byte = text.len();
        state.sync_completion();
        assert!(state.completion.is_none(), "{text} must not offer commands");
    }

    // A command that takes no argument is inserted without the trailing space.
    state.input = "/sto".to_owned();
    state.cursor_byte = 4;
    state.sync_completion();
    assert!(!state.accept_completion(), "/stop needs no argument");
    assert_eq!(state.input, "/stop");
}

#[test]
fn at_completion_replaces_the_token_and_keeps_the_surrounding_text() {
    let mut state = AppState::new();
    state.workspace_files = vec![
        "tui/src/events.rs".to_owned(),
        "src/main.rs".to_owned(),
        "docs/readme.md".to_owned(),
    ];
    state.input = "check @src/ev please".to_owned();
    state.cursor_byte = "check @src/ev".len();
    state.sync_completion();

    let completion = state.completion.as_ref().expect("@ must offer workspace files");
    assert_eq!(completion.items[0].insert, "@tui/src/events.rs");

    assert!(state.accept_completion(), "a path still needs the rest of the sentence");
    // The token is replaced in place: the words before and after survive, and the existing
    // space is not doubled by the separator the completion would normally add.
    assert_eq!(state.input, "check @tui/src/events.rs please");
    assert_eq!(state.cursor_byte, "check @tui/src/events.rs".len());
    assert!(state.completion.is_none());
}

#[test]
fn tool_summary_keeps_totals_neutral_and_names_actual_failures() {
    fn card(tool: &str, target: &str, status: &str) -> ToolCardItem {
        ToolCardItem {
            turn_step: "T1·S1".to_owned(),
            tool: tool.to_owned(),
            target: target.to_owned(),
            summary: if status == "fail" { "FAILED".to_owned() } else { String::new() },
            status: status.to_owned(),
            duration_ms: 5,
            result_ref: None,
            detail_lines: None,
            expanded: false,
        }
    }

    let tools = vec![
        card("read", "src/kernel.rs", "pass"),
        card("edit", "tui/src/text.rs", "pass"),
        card("write", "tui/src/format.rs", "pass"),
        card("exec", "cargo test", "pass"),
    ];
    let summary = summarize_tool_group(&tools);
    assert_eq!(
        summary.label(),
        "4 tool calls · 1 edit · 1 exec · 1 read · 1 write"
    );
    assert_eq!(summary.preview.as_deref(), Some("text.rs, format.rs"));
    assert!(!summary.has_fail());
    assert!(summary.all_pass());

    // A single tool kind is named once, without repeating the total twice.
    let execs = vec![
        card("exec", "cargo test", "pass"),
        card("exec", "cargo test", "fail"),
    ];
    let summary = summarize_tool_group(&execs);
    assert_eq!(summary.label(), "2 exec");
    assert_eq!(summary.total, 2);
    assert_eq!(summary.fail_count, 1);
    assert_eq!(summary.preview.as_deref(), Some("cargo test · FAILED"));
    assert!(summary.has_fail());
    assert!(!summary.all_pass());
}

#[test]
fn duration_format_uses_one_scale_everywhere() {
    assert_eq!(format_duration_ms(0), "0ms");
    assert_eq!(format_duration_ms(999), "999ms");
    assert_eq!(format_duration_ms(1_000), "1.0s");
    assert_eq!(format_duration_ms(1_200), "1.2s");
    assert_eq!(format_duration_ms(59_900), "59.9s");
    assert_eq!(format_duration_ms(60_000), "1m0s");
    assert_eq!(format_duration_ms(105_000), "1m45s");
    assert_eq!(format_duration_ms(300_137), "5m0s");
    assert_eq!(format_duration_secs(1.6), "1.6s");
    assert_eq!(format_duration_secs(0.5), "500ms");
}

#[test]
fn parses_a_notice_wire_event() {
    let event = crate::protocol::parse_wire_event(r#"{"event":"notice","level":"warn","text":"hi"}"#)
        .expect("a notice line must parse");
    match event {
        WireEvent::Notice { level, text } => {
            assert_eq!(level, "warn");
            assert_eq!(text, "hi");
        }
        _ => panic!("wrong event variant"),
    }
}

/// A degraded workspace has to be visible in the transcript: the kernel's
/// stderr never reaches the user.
#[test]
fn a_notice_lands_in_the_transcript_as_a_system_line() {
    let mut state = AppState::new();
    state.apply_wire(WireEvent::Notice {
        level: "warn".to_owned(),
        text: "workspace snapshots disabled: no rollback checkpoints".to_owned(),
    });
    let Some(ConversationEntry::System { text }) = state.entries.last() else {
        panic!("a notice must become a system entry");
    };
    assert!(text.starts_with("⚠ "), "{text}");
    assert!(text.contains("no rollback checkpoints"), "{text}");
}

#[test]
fn reasoning_delta_starts_collapsed_and_toggles() {
    let mut state = AppState::new();
    state.apply_wire(WireEvent::TurnStart { turn: 1 });
    state.apply_wire(WireEvent::ReasoningDelta {
        delta: "first line\nsecond line".to_owned(),
    });
    assert_eq!(state.entries.len(), 1);
    let ConversationEntry::Thinking {
        collapsed,
        streaming,
        text,
        ..
    } = &state.entries[0]
    else {
        panic!("expected Thinking entry");
    };
    assert!(*collapsed, "streaming reasoning must start collapsed");
    assert!(*streaming);
    assert_eq!(text, "first line\nsecond line");

    state.toggle_latest_step();
    let ConversationEntry::Thinking { collapsed, .. } = &state.entries[0] else {
        panic!("expected Thinking entry");
    };
    assert!(!*collapsed, "toggle_latest_step must expand");

    state.toggle_latest_step();
    let ConversationEntry::Thinking { collapsed, .. } = &state.entries[0] else {
        panic!("expected Thinking entry");
    };
    assert!(*collapsed, "second toggle_latest_step must collapse again");
}

fn process_group_entries() -> Vec<ConversationEntry> {
    vec![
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
            tools: vec![ToolCardItem {
                turn_step: "T1·S1".to_owned(),
                tool: "exec".to_owned(),
                target: "cargo test".to_owned(),
                summary: "ok".to_owned(),
                status: "pass".to_owned(),
                duration_ms: 100,
                result_ref: None,
                detail_lines: None,
                expanded: false,
            }],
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
            tools: vec![ToolCardItem {
                turn_step: "T1·S2".to_owned(),
                tool: "edit".to_owned(),
                target: "src/writer.rs".to_owned(),
                summary: "ok".to_owned(),
                status: "fail".to_owned(),
                duration_ms: 300,
                result_ref: None,
                detail_lines: None,
                expanded: false,
            }],
            expanded: false,
            selected_tool: 0,
        },
        ConversationEntry::Assistant {
            text: "Exporter wired up.".to_owned(),
            streaming: false,
        },
    ]
}

#[test]
fn unified_step_toggle_opens_tool_groups_too() {
    let mut state = AppState::new();
    state.entries = process_group_entries();
    state.activity = ActivityMode::Thinking;
    // The newest member is the failed edit group: Ctrl+K/unified toggle opens both the
    // enclosing Working group and that tool group in one press.
    state.toggle_latest_step();
    assert!(state.expanded_process_groups.contains(&1));
    let ConversationEntry::ToolGroup { expanded, .. } = &state.entries[4] else {
        panic!("expected tool group");
    };
    assert!(*expanded);
    state.toggle_latest_step();
    let ConversationEntry::ToolGroup { expanded, .. } = &state.entries[4] else {
        panic!("expected tool group");
    };
    assert!(!*expanded);
}

#[test]
fn process_groups_cover_contiguous_steps_and_leave_lone_ones_alone() {
    let mut state = AppState::new();
    state.entries = process_group_entries();
    let groups = state.process_groups();
    assert_eq!(groups.len(), 1, "one run of four steps: {groups:?}");
    let group = &groups[0];
    assert_eq!((group.start, group.end), (1, 4), "the run starts after the prompt");
    assert_eq!(group.thought_count, 2);
    assert_eq!(group.tool_count, 2);
    assert!(group.has_fail, "a failed step still colours the summary");
    assert!(!group.all_pass);
    assert_eq!(group.total_ms, 400);
    assert!((group.thought_sec - 13.4).abs() < 1e-9);
    assert!((group.spent_ms() - 13_800.0).abs() < 1e-6);
    assert_eq!(state.process_group_containing(3), Some(1));
    assert_eq!(state.process_group_containing(0), None, "a prompt is not a step");

    // A lone thought keeps its own header: folding it would only rename one row.
    state.entries = vec![
        ConversationEntry::User { text: "hello".to_owned() },
        ConversationEntry::Thinking {
            text: "one thought".to_owned(),
            duration_sec: 1.0,
            streaming: false,
            collapsed: true,
        },
        ConversationEntry::Assistant { text: "done".to_owned(), streaming: false },
    ];
    assert!(state.process_groups().is_empty(), "a single step is not a group");
    assert_eq!(state.process_group_containing(1), None);
}

#[test]
fn tab_shortcut_folds_the_newest_process_group() {
    let mut state = AppState::new();
    state.entries = process_group_entries();
    // Tab targets the block the reader is looking at, not the first one in the log.
    assert_eq!(state.toggle_latest_process_group(), Some(1));
    assert!(state.expanded_process_groups.contains(&1));
    assert_eq!(state.toggle_latest_process_group(), Some(1));
    assert!(state.expanded_process_groups.is_empty());
    assert_eq!(state.selection, None, "reflowing drops the absolute-index selection");
}

#[test]
fn process_group_keys_are_revalidated_against_the_current_log() {
    let mut state = AppState::new();
    state.entries = process_group_entries();
    // 1 is the group start, 3 is a member, 7 does not exist.
    state.expanded_process_groups.extend([1, 3, 7]);
    let groups = state.process_groups();
    state.reconcile_process_groups(&groups);
    assert_eq!(state.expanded_process_groups, HashSet::from([1]));

    // The log is rebuilt without any folded run: the key names nothing any more.
    state.entries = vec![ConversationEntry::Assistant { text: "done".to_owned(), streaming: false }];
    let groups = state.process_groups();
    state.reconcile_process_groups(&groups);
    assert!(state.expanded_process_groups.is_empty());
}

#[test]
fn a_live_run_marks_its_newest_group_as_working() {
    let mut state = AppState::new();
    // Truncated before the answer, so the tool group is what the run is working on.
    state.entries = process_group_entries();
    state.entries.truncate(5);
    state.activity = ActivityMode::Thinking;
    let group = state.process_groups().pop().expect("the run still holds one group");
    assert!(group.streaming, "a running turn keeps the newest group live");
    state.activity = ActivityMode::Idle;
    let group = state.process_groups().pop().unwrap();
    assert!(!group.streaming, "an idle view keeps the total instead of the spinner");
}

#[test]
fn spinner_frames_are_centered_single_cell_symbols() {
    for frame in SPINNER_FRAMES {
        assert!(!frame.chars().any(|c| ('\u{2800}'..='\u{28FF}').contains(&c)));
        assert_eq!(ratatui::text::Span::raw(frame).width(), 1);
    }
}

#[test]
fn tool_progress_keeps_the_full_target_preview_and_unified_duration() {
    let mut state = AppState::new();
    let target =
        "echo \"== old binary date/version:\"; ~/Projects/github/snap/packaging/install-linux.sh";
    let preview = "Gtk-WARNING **: Use GtkSettings etc etc etc etc etc etc etc etc etc";
    state.apply_wire(WireEvent::ToolProgress {
        name: "exec".to_owned(),
        target: target.to_owned(),
        elapsed_ms: 105_000,
        preview: preview.to_owned(),
    });
    let progress = state.running_tool_progress.expect("progress label");
    assert!(progress.contains("1m45s"), "{progress}");
    assert!(!progress.contains("105s"), "raw seconds leaked: {progress}");
    assert!(
        progress.contains(target),
        "the renderer clips against the live width, so the state keeps the full target: {progress}"
    );
    assert!(progress.contains(preview), "{progress}");
}

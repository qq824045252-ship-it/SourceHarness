use crate::protocol::WireEvent;
use crate::scrollbar::ScrollbarGeometry;
use super::*;

#[test]
fn groups_consecutive_tools_and_updates_timeline() {
    let mut state = AppState::new();
    state.apply_wire(WireEvent::TurnStart { turn: 1 });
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
    let (breakdown, total_ms, has_fail, _all_pass) = summarize_tool_group(tools);
    assert_eq!(breakdown, "1 read · 1 exec");
    assert_eq!(total_ms, 132);
    assert!(!has_fail);
    assert_eq!(state.epochs[0].steps, 2);
    assert_eq!(state.epochs[0].children.len(), 1);
    assert_eq!(state.epochs[0].children[0].seq, Some(11));
}

#[test]
fn timeline_grows_across_edits_and_exec() {
    let mut state = AppState::new();
    state.apply_wire(WireEvent::UserCheckpoint {
        run: 1,
        checkpoint_seq: 1,
        summary: "Fix parser".to_owned(),
    });
    state.apply_wire(WireEvent::ToolCall {
        turn: 1,
        event_seq: 4,
        checkpoint_seq: Some(3),
        workspace_changed: true,
        name: "edit".to_owned(),
        arguments: r#"{"path":"src/a.rs"}"#.to_owned(),
        status: "ok".to_owned(),
        delivery: None,
        result_ref: None,
        error_code: None,
        response_bytes: 40,
        duration_ms: 5,
    });
    state.apply_wire(WireEvent::ToolCall {
        turn: 1,
        event_seq: 6,
        checkpoint_seq: Some(5),
        workspace_changed: true,
        name: "edit".to_owned(),
        arguments: r#"{"path":"src/b.rs"}"#.to_owned(),
        status: "ok".to_owned(),
        delivery: None,
        result_ref: None,
        error_code: None,
        response_bytes: 40,
        duration_ms: 5,
    });
    state.apply_wire(WireEvent::ToolCall {
        turn: 2,
        event_seq: 8,
        checkpoint_seq: Some(7),
        workspace_changed: false,
        name: "exec".to_owned(),
        arguments: r#"{"command":"cargo test"}"#.to_owned(),
        status: "ok".to_owned(),
        delivery: None,
        result_ref: Some("r1".to_owned()),
        error_code: None,
        response_bytes: 120,
        duration_ms: 200,
    });
    state.apply_wire(WireEvent::ToolCall {
        turn: 2,
        event_seq: 10,
        checkpoint_seq: Some(9),
        workspace_changed: false,
        name: "exec".to_owned(),
        arguments: r#"{"command":"cargo test"}"#.to_owned(),
        status: "ok".to_owned(),
        delivery: None,
        result_ref: Some("r2".to_owned()),
        error_code: None,
        response_bytes: 120,
        duration_ms: 180,
    });
    assert_eq!(state.epochs[0].children.len(), 4);
    assert_eq!(state.epochs[0].children[1].seq, Some(3));
    assert_eq!(state.epochs[0].children[2].seq, Some(5));
    assert_eq!(state.epochs[0].children[3].label, "› cargo test ×2");
    assert_eq!(state.epochs[0].children[3].seq, Some(9));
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
        max_turns: 20,
        rot_gc_pct: 50,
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
        max_turns: 20,
        rot_gc_pct: 50,
        title: Some("Alpha".to_owned()),
        parent_session: None,
        renamed_from: Some("alpha".to_owned()),
    });
    assert_eq!(state.metrics.task_name, "alpha-renamed");
    assert_eq!(state.entries.len(), 1);

    // Switching to another session resets conversation, timeline, and token counters.
    state.metrics.in_tokens = 5000;
    state.apply_wire(WireEvent::SessionReady {
        session: "beta".to_owned(),
        cwd: "/repo".to_owned(),
        model: "m1".to_owned(),
        context_window: 64_000,
        max_turns: 20,
        rot_gc_pct: 50,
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
fn timeline_scrollbar_drag_maps_rows_and_takes_over_selection_follow() {
    let mut state = AppState::new();
    let track = PaneRect {
        x: 49,
        y: 2,
        width: 1,
        height: 20,
    };
    state.timeline_max_scroll = 60;
    state.timeline_scrollbar = ScrollbarGeometry::layout(track, 70, 10, 60);
    state.timeline_follow_selection = true;

    assert!(
        !state.begin_timeline_scrollbar_drag(40, 20),
        "a press beside the column is not a drag"
    );
    assert!(state.begin_timeline_scrollbar_drag(49, 20));
    assert!(
        !state.timeline_follow_selection,
        "a dragged viewport must not snap back to the selection"
    );

    // A middle row keeps the pointer on the thumb it grabbed.
    state.move_timeline_scrollbar_to(11);
    let start = state.timeline_max_scroll as usize - state.timeline_scroll_from_bottom as usize;
    assert_eq!(start, 30);
    let geometry = ScrollbarGeometry::layout(track, 70, 10, start).unwrap();
    assert!(geometry.holds_thumb(11), "the pointer row must stay on the thumb");

    // The head and tail are reachable and clamp exactly.
    state.move_timeline_scrollbar_to(track.y);
    assert_eq!(state.timeline_scroll_from_bottom, 60);
    state.move_timeline_scrollbar_to(u16::MAX);
    assert_eq!(state.timeline_scroll_from_bottom, 0);

    assert!(state.end_timeline_scrollbar_drag());
    assert!(!state.end_timeline_scrollbar_drag());
    state.move_timeline_scrollbar_to(track.y);
    assert_eq!(state.timeline_scroll_from_bottom, 0);
}

#[test]
fn selecting_a_timeline_node_scrolls_the_log_to_its_step() {
    fn linked_node(entry_idx: Option<usize>) -> TimelineChildNode {
        TimelineChildNode {
            kind: TimelineNodeKind::Edit,
            label: "✎ src/lib.rs".to_owned(),
            seq: Some(9),
            detail: "Modified src/lib.rs".to_owned(),
            expanded: false,
            entry_idx,
        }
    }

    let mut state = AppState::new();
    state.convo_max_scroll = 100;
    state.convo_entry_rows = vec![0, 40, 55];
    state.epochs = vec![TimelineEpoch {
        epoch: 0,
        icon: "◉",
        turns: 1,
        steps: 1,
        ledger_tag: None,
        active: true,
        children: vec![linked_node(Some(2))],
        collapsed: false,
    }];

    // The node's entry starts at row 55, so the log lands on that step instead of the tail.
    state.click_timeline_node(0);
    assert_eq!(state.selected_timeline_idx, 0);
    assert_eq!(state.convo_scroll_start, 55);

    // Hydrated nodes carry no conversation row: selecting one must leave the log alone.
    state.epochs[0].children[0] = linked_node(None);
    state.convo_scroll_start = 0;
    state.click_timeline_node(0);
    assert_eq!(state.convo_scroll_start, 0);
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
fn collapsed_group_names_the_edited_files_and_exec_count() {
    fn card(tool: &str, target: &str, status: &str) -> ToolCardItem {
        ToolCardItem {
            turn_step: "T1·S1".to_owned(),
            tool: tool.to_owned(),
            target: target.to_owned(),
            summary: String::new(),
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
    let (breakdown, _, has_fail, all_pass) = summarize_tool_group(&tools);
    // What it touched and how it ended, rather than a tally of tool names.
    assert_eq!(breakdown, "edited text.rs, format.rs · 1 exec");
    assert!(!has_fail);
    assert!(all_pass);

    // A failed tool still surfaces in the group state.
    let failed = vec![card("edit", "a.rs", "pass"), card("exec", "cargo test", "fail")];
    let (breakdown, _, has_fail, all_pass) = summarize_tool_group(&failed);
    assert_eq!(breakdown, "edited a.rs · 1 exec");
    assert!(has_fail);
    assert!(!all_pass);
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

    state.toggle_latest_thinking();
    let ConversationEntry::Thinking { collapsed, .. } = &state.entries[0] else {
        panic!("expected Thinking entry");
    };
    assert!(!*collapsed, "toggle_latest_thinking must expand");

    state.toggle_latest_thinking();
    let ConversationEntry::Thinking { collapsed, .. } = &state.entries[0] else {
        panic!("expected Thinking entry");
    };
    assert!(*collapsed, "second toggle_latest_thinking must collapse again");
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

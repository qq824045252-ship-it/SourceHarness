use crate::protocol::WireEvent;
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
        name: "validate".to_owned(),
        arguments: r#"{"check":"unit"}"#.to_owned(),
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
    let (breakdown, total_ms, has_fail, all_pass) = summarize_tool_group(tools);
    assert_eq!(breakdown, "1 read · 1 valid PASS");
    assert_eq!(total_ms, 132);
    assert!(!has_fail);
    assert!(all_pass);
    assert_eq!(state.epochs[0].steps, 2);
    assert_eq!(state.epochs[0].children.len(), 1);
    assert_eq!(state.epochs[0].children[0].seq, Some(11));
}

#[test]
fn timeline_grows_across_edits_exec_and_attaches_branch_badges() {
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
    state.apply_wire(WireEvent::TimelineAction {
        action: "branch".to_owned(),
        status: "ok".to_owned(),
        detail: serde_json::json!({"session": "exp-from-5", "fork_event": 5}),
    });
    assert_eq!(state.epochs[0].children.len(), 4);
    assert_eq!(state.epochs[0].children[1].seq, Some(3));
    assert_eq!(state.epochs[0].children[2].seq, Some(5));
    assert_eq!(state.epochs[0].children[2].branches, vec!["exp-from-5".to_owned()]);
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
fn timeline_snapshot_hydrates_child_branches() {
    let mut state = AppState::new();
    state.apply_wire(WireEvent::TimelineSnapshot {
        epochs: serde_json::json!([{
            "epoch": 0,
            "icon": "◉",
            "turns": 1,
            "steps": 1,
            "ledger_tag": null,
            "active": true,
            "children": [{
                "kind": "run_start",
                "label": "▶ R1 init",
                "seq": 1,
                "target_seq": null,
                "detail": "Run #1",
                "branches": ["exp-from-1", "exp-from-1-2"]
            }]
        }]),
    });
    assert_eq!(state.branch_name_at(0, 0).as_deref(), Some("exp-from-1"));
    assert_eq!(state.branch_name_at(0, 1).as_deref(), Some("exp-from-1-2"));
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

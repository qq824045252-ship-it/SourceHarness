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

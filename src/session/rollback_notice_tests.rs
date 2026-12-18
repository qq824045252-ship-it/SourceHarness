use super::compact;
use super::{Options, Session};
use serde_json::json;
use std::fs;

/// The TUI's `r` key restores the workspace out-of-band and records a receipt with no tool
/// result. Replay used to account for that receipt silently, so the model kept answering as if
/// every later change still stood. The notice is what puts the rollback back into `cp.input`.
#[test]
fn user_rollback_injects_notice_with_target_event_summary_into_checkpoint_input() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("a.txt"), "a=1\n").unwrap();
    fs::write(root.path().join("b.txt"), "b=1\n").unwrap();
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    let start = super::validation::save_workspace(&session.ctx, &session.journal).unwrap();
    session.journal.append(1, "user", json!({
        "text": "edit both files", "workspace_revision_at_start": start
    })).unwrap();
    let first = compact::modify(&session.ctx, &mut session.journal, 1, "1.1.1", "edit", &json!({
        "path": "a.txt", "changes": [{"old_text": "a=1", "new_text": "a=2"}]
    })).unwrap();
    assert_eq!(first["status"], "ok", "{first}");
    let target_seq = session.journal.events.iter().rev()
        .find(|e| e.kind == "edit_receipt").unwrap().seq;
    let second = compact::modify(&session.ctx, &mut session.journal, 1, "1.1.2", "edit", &json!({
        "path": "b.txt", "changes": [{"old_text": "b=1", "new_text": "b=2"}]
    })).unwrap();
    assert_eq!(second["status"], "ok", "{second}");

    // Exactly what `serve`'s Rollback branch does for the user's `r` key.
    let rolled = super::rollback::run(
        &session.ctx, &mut session.journal, 1, &format!("1.0.rb{target_seq}"),
        &json!({"to_event": target_seq, "initiated_by": "user"}),
    ).unwrap();
    assert_eq!(rolled["status"], "ok", "{rolled}");
    assert_eq!(rolled["initiated_by"], "user", "{rolled}");
    // The checkpoint sits before the first edit, so both files are reverted with it.
    assert_eq!(rolled["paths"], json!(["a.txt", "b.txt"]), "{rolled}");

    let cp = session.checkpoint().unwrap();
    assert!(cp.pending.is_empty(), "a notice must never be left behind as pending");
    let notices: Vec<&str> = cp.input.iter()
        .filter_map(|item| item["content"].as_str())
        .filter(|text| text.contains("[Timeline Rollback Notice]"))
        .collect();
    assert_eq!(notices.len(), 1, "exactly one notice: {:?}", cp.input);
    let notice = notices[0];
    assert!(notice.contains(&format!("#{target_seq}")), "the target event is named: {notice}");
    assert!(notice.contains("edit of a.txt"), "the target event's own summary is quoted: {notice}");
    assert!(notice.contains("b.txt"), "the reverted path is named: {notice}");
    assert_eq!(cp.input.last().unwrap()["content"], json!(notice));
}

/// A rollback that lands inside a multi-call turn must not splice a user message between a
/// `function_call` and the `function_call_output` that answers it: Responses API rejects it.
#[test]
fn user_rollback_after_mid_turn_event_preserves_valid_call_output_pairing() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("a.txt"), "a=1\n").unwrap();
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    let start = super::validation::save_workspace(&session.ctx, &session.journal).unwrap();
    session.journal.append(1, "user", json!({
        "text": "probe twice", "workspace_revision_at_start": start
    })).unwrap();
    let calls = session.journal.store_json(&json!([
        {"type":"function_call","call_id":"probe_a","name":"exec","arguments":r#"{"command":"echo a"}"#},
        {"type":"function_call","call_id":"probe_b","name":"read","arguments":r#"{"path":"a.txt"}"#}
    ])).unwrap();
    session.journal.append(1, "model_response", json!({"round":1,"output":calls})).unwrap();
    let first = session.journal.store_json(&json!({"status":"ok","content":"a"})).unwrap();
    session.journal.append(1, "tool_result", json!({
        "operation": "1.1.1", "call_id": "probe_a", "output": first
    })).unwrap();

    // `probe_b` is still waiting for its output when the user rolls back to the run's start.
    let rolled = super::rollback::run(
        &session.ctx, &mut session.journal, 1, "1.0.rb1",
        &json!({"to_event": 1, "initiated_by": "user"}),
    ).unwrap();
    assert_eq!(rolled["status"], "ok", "{rolled}");
    let second = session.journal.store_json(&json!({"status":"ok","content":"a"})).unwrap();
    session.journal.append(1, "tool_result", json!({
        "operation": "1.1.2", "call_id": "probe_b", "output": second
    })).unwrap();

    let cp = session.checkpoint().unwrap();
    assert!(cp.pending.is_empty(), "both calls must be answered: {:?}", cp.input);
    let first_call = cp.input.iter().position(|item| item["type"] == "function_call")
        .expect("the recorded call must replay");
    let last_output = cp.input.iter().rposition(|item| item["type"] == "function_call_output")
        .expect("both outputs must replay");
    let interleaved = cp.input[first_call..=last_output].iter()
        .any(|item| item["role"] == "user" && item["content"].as_str()
            .is_some_and(|text| text.contains("[Timeline Rollback Notice]")));
    assert!(!interleaved, "the notice must wait for the pending output: {:?}", cp.input);
    let notices: Vec<usize> = cp.input.iter().enumerate()
        .filter(|(_, item)| item["content"].as_str()
            .is_some_and(|text| text.contains("[Timeline Rollback Notice]")))
        .map(|(idx, _)| idx)
        .collect();
    assert_eq!(notices.len(), 1, "exactly one notice: {:?}", cp.input);
    assert!(notices[0] > last_output, "the notice follows the last output: {:?}", cp.input);
}

/// The model's own `rollback` tool call already reaches `cp.input` as its tool output, so replay
/// must not inject a second, user-framed copy of the same event.
#[test]
fn model_rollback_receipt_with_a_tool_result_does_not_inject_a_notice() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("a.txt"), "a=1\n").unwrap();
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    let start = super::validation::save_workspace(&session.ctx, &session.journal).unwrap();
    session.journal.append(1, "user", json!({
        "text": "roll back yourself", "workspace_revision_at_start": start
    })).unwrap();
    let calls = session.journal.store_json(&json!([
        {"type":"function_call","call_id":"rb","name":"rollback","arguments":"{}"}
    ])).unwrap();
    session.journal.append(1, "model_response", json!({"round":1,"output":calls})).unwrap();

    let rolled = super::rollback::run(
        &session.ctx, &mut session.journal, 1, "1.1.1", &json!({"initiated_by": "model"}),
    ).unwrap();
    assert_eq!(rolled["status"], "ok", "{rolled}");
    assert_eq!(rolled["initiated_by"], "model", "{rolled}");
    let output = session.journal.store_json(&rolled).unwrap();
    session.journal.append(1, "tool_result", json!({
        "operation": "1.1.1", "call_id": "rb", "output": output
    })).unwrap();

    let cp = session.checkpoint().unwrap();
    let injected = cp.input.iter().any(|item| item["content"].as_str()
        .is_some_and(|text| text.contains("[Timeline Rollback Notice]")));
    assert!(!injected, "a model-driven rollback must not be framed as the user's: {:?}", cp.input);
}

/// The legacy fallback reads the operation label, so it also has to refuse a receipt that a
/// model call already answered: the tool result for the same operation is the proof.
#[test]
fn a_tool_result_for_the_same_operation_disqualifies_the_legacy_label() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("a.txt"), "a=1\n").unwrap();
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    let start = super::validation::save_workspace(&session.ctx, &session.journal).unwrap();
    let receipt = session.journal.append(1, "rollback_receipt", json!({
        "status": "ok", "operation": "1.0.rb5", "checkpoint_event": 1,
        "target": start, "paths": []
    })).unwrap();
    let receipt = session.journal.events.iter().find(|e| e.seq == receipt).unwrap().clone();
    assert!(session.is_user_rollback(&receipt), "an unanswered .0.rb receipt is the user's");

    session.journal.append(1, "tool_result", json!({
        "operation": "1.0.rb5", "call_id": "rb", "output": start
    })).unwrap();
    let stored = session.journal.events.iter()
        .find(|e| e.kind == "rollback_receipt").unwrap().clone();
    assert!(
        !session.is_user_rollback(&stored),
        "the tool result proves this receipt answered a model call, not the `r` key"
    );
}

/// Logs written before `initiated_by` existed still identify the TUI's rollback by the
/// operation label only the signal path produces.
#[test]
fn legacy_rollback_receipt_without_marker_still_yields_a_notice() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("a.txt"), "a=1\n").unwrap();
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    let start = super::validation::save_workspace(&session.ctx, &session.journal).unwrap();
    session.journal.append(1, "user", json!({
        "text": "first step", "workspace_revision_at_start": start
    })).unwrap();
    session.journal.append(1, "rollback_receipt", json!({
        "status": "ok", "operation": "1.0.rb1", "checkpoint_event": 1,
        "target": start, "paths": []
    })).unwrap();

    let cp = session.checkpoint().unwrap();
    let notice = cp.input.iter()
        .filter_map(|item| item["content"].as_str())
        .find(|text| text.contains("[Timeline Rollback Notice]"))
        .expect("a legacy user rollback must still be announced");
    assert!(notice.contains("#1"), "{notice}");
    assert!(notice.contains("user prompt"), "the target event's summary is quoted: {notice}");
}

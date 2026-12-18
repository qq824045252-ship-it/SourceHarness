use super::{Call, Options, Session};
use serde_json::{json, Value};
use std::fs;

#[test]
fn progress_nudge_escalates_to_stop_directive_on_shorter_cadence_and_parallel_calls() {
    let root = tempfile::tempdir().unwrap();
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    session.journal.append(1, "user", json!({"text": "Fix bug.", "profile": {}})).unwrap();
    let mut cp = session.checkpoint().unwrap();

    // First soft nudge at round 20 (`threshold = 20`).
    cp.round = 20;
    session.progress_nudge(&mut cp, 1).unwrap();
    let first = cp.input.last().unwrap()["content"].as_str().unwrap().to_owned();
    assert!(first.starts_with("Progress check: 20 rounds"), "{first}");
    assert!(!first.contains("STOP calling"), "{first}");

    // Round 25 (+5 rounds < repeat_rounds = 10) does not re-fire yet.
    cp.round = 25;
    let len_before = cp.input.len();
    session.progress_nudge(&mut cp, 1).unwrap();
    assert_eq!(cp.input.len(), len_before);

    // Second nudge escalates to STOP after `threshold / 2 = 10` rounds (round 30, not round 40).
    cp.round = 30;
    session.progress_nudge(&mut cp, 1).unwrap();
    let second = cp.input.last().unwrap()["content"].as_str().unwrap().to_owned();
    assert!(second.starts_with("Progress check: 30 rounds"), "{second}");
    assert!(second.contains("STOP calling exploratory or read-only tools immediately"), "{second}");
    assert!(second.contains("summarize your confirmed findings"), "{second}");

    // Real workspace progress resets escalation; parallel tool batches (30 calls in 10 rounds) trigger early.
    let resp = session.journal.store_json(&json!([])).unwrap();
    session.journal.append(1, "model_response", json!({"request": 1, "round": 31, "output": resp, "raw_response": resp, "final_text": null})).unwrap();
    session.journal.append(1, "edit_receipt", json!({"status": "ok", "source": {"path": "a.txt"}})).unwrap();
    for r in 32..=41 {
        session.journal.append(1, "model_response", json!({"request": r, "round": r, "output": resp, "raw_response": resp, "final_text": null})).unwrap();
        for c in 0..3 {
            session.journal.append(1, "tool_attempt", json!({"operation": format!("1.{r}.{c}"), "round": r, "call_id": format!("c_{r}_{c}"), "name": "read", "arguments": ""})).unwrap();
        }
    }
    cp.round = 41;
    session.progress_nudge(&mut cp, 1).unwrap();
    let parallel_first = cp.input.last().unwrap()["content"].as_str().unwrap().to_owned();
    assert!(parallel_first.contains("10 rounds (30 tool calls)"), "{parallel_first}");
    assert!(!parallel_first.contains("STOP calling"), "first nudge after progress must be soft: {parallel_first}");

    // 20 more parallel calls across just 7 rounds immediately escalates to STOP.
    for r in 42..=48 {
        session.journal.append(1, "model_response", json!({"request": r, "round": r, "output": resp, "raw_response": resp, "final_text": null})).unwrap();
        for c in 0..3 {
            session.journal.append(1, "tool_attempt", json!({"operation": format!("1.{r}.{c}"), "round": r, "call_id": format!("c_{r}_{c}"), "name": "read", "arguments": ""})).unwrap();
        }
    }
    cp.round = 48;
    session.progress_nudge(&mut cp, 1).unwrap();
    let parallel_stop = cp.input.last().unwrap()["content"].as_str().unwrap().to_owned();
    assert!(parallel_stop.contains("17 rounds (51 tool calls)"), "{parallel_stop}");
    assert!(parallel_stop.contains("STOP calling exploratory or read-only tools immediately"), "{parallel_stop}");
}

#[test]
fn continuation_uses_neutral_prompt_after_user_cancelled_with_message() {
    let root = tempfile::tempdir().unwrap();
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    session.journal.append(1, "user", json!({"text": "Fix bug.", "profile": {}})).unwrap();
    let calls = session.journal.store_json(&json!([])).unwrap();
    session.journal.append(1, "model_response", json!({"request": 1, "round": 1, "output": calls, "raw_response": calls, "final_text": null})).unwrap();
    session.journal.append(1, "paused", json!({"reason": "USER_CANCELLED", "round": 1})).unwrap();
    let cp = session.checkpoint().unwrap();

    // Cancelled + user correction/question -> neutral prompt without commanding continuation.
    let cancelled_msg = session.continuation(&cp, &json!({}), Some("不是早就解决了吗?")).unwrap();
    let cancelled_text = cancelled_msg["text"].as_str().unwrap();
    assert!(cancelled_text.contains("Run 1 was cancelled by the user"), "{cancelled_text}");
    assert!(cancelled_text.contains("without resuming the cancelled task"), "{cancelled_text}");
    assert!(cancelled_text.contains("不是早就解决了吗?"), "{cancelled_text}");
    assert!(!cancelled_text.contains("Continue the unfinished task"), "{cancelled_text}");

    // Cancelled + no message -> retains standard continuation prompt.
    let cancelled_blank = session.continuation(&cp, &json!({}), None).unwrap();
    let blank_text = cancelled_blank["text"].as_str().unwrap();
    assert!(blank_text.starts_with("Continue the unfinished task from run 1"), "{blank_text}");

    // Latest pause reason non-cancelled -> retains standard continuation prompt even with correction.
    session.journal.append(1, "paused", json!({"reason": "MODEL_TURN_LIMIT", "round": 2})).unwrap();
    let turn_limit_msg = session.continuation(&cp, &json!({}), Some("Keep going")).unwrap();
    let turn_limit_text = turn_limit_msg["text"].as_str().unwrap();
    assert!(turn_limit_text.starts_with("Continue the unfinished task from run 1"), "{turn_limit_text}");
    assert!(turn_limit_text.contains("User correction to the original task:\nKeep going"), "{turn_limit_text}");
}

#[test]
fn historical_input_image_sliding_window_and_cross_run_downgrade_match_replay() {
    let root = tempfile::tempdir().unwrap();
    let png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01";
    for idx in 1..=3 {
        fs::write(root.path().join(format!("img{idx}.png")), png).unwrap();
    }
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    let user_seq = session.journal.append(1, "user", json!({"text": "Inspect images.", "profile": {}})).unwrap();
    let mut cp = session.checkpoint().unwrap();
    assert_eq!(user_seq, 1);

    let call = |op: &str, idx: usize| Call {
        operation: op.to_owned(),
        call_id: format!("call_{idx}"),
        name: "read".to_owned(),
        raw_args: json!({"path": format!("img{idx}.png")}).to_string(),
    };
    let mut calls_json = Vec::new();
    for idx in 1..=3 {
        calls_json.push(json!({
            "type": "function_call",
            "call_id": format!("call_{idx}"),
            "name": "read",
            "arguments": json!({"path": format!("img{idx}.png")}).to_string(),
        }));
    }
    let resp = session.journal.store_json(&Value::Array(calls_json.clone())).unwrap();
    session.journal.append(1, "model_response", json!({"request": 1, "round": 1, "output": resp, "raw_response": resp, "final_text": null})).unwrap();
    cp.round = 1;
    cp.input.extend(calls_json);
    for idx in 1..=3 {
        let c = call(&format!("1.1.{idx}"), idx);
        let (out, _) = session.execute(1, 1, &c, &mut crate::transport::NoopRunObserver).unwrap();
        cp.push_tool_output(out);
    }

    // At most 2 inline input_image tool outputs stay active; img1 was downgraded, img2 & img3 stay inline.
    let inline_count = cp.input.iter().filter(|item| crate::transport::is_image_tool_output(item)).count();
    assert_eq!(inline_count, 2, "{:?}", cp.input);
    fn output_for<'a>(input: &'a [Value], id: &str) -> &'a Value {
        input.iter().find(|i| i["type"] == "function_call_output" && i["call_id"] == id).unwrap()
    }
    let img1_out = output_for(&cp.input, "call_1")["output"].as_str().unwrap();
    assert!(img1_out.contains("img1.png"), "{img1_out}");
    assert!(img1_out.contains("historical image omitted from active context"), "{img1_out}");
    assert!(crate::transport::is_image_tool_output(output_for(&cp.input, "call_2")));
    assert!(crate::transport::is_image_tool_output(output_for(&cp.input, "call_3")));

    // Cold journal replay must produce the exact same cp.input.
    let replayed = session.checkpoint().unwrap();
    assert_eq!(cp.input, replayed.input);

    // Continuation (e.g. after cancellation) keeps the recent inline images intact.
    let empty_outputs = session.journal.store_json(&json!([])).unwrap();
    let cont_data = json!({
        "text": "Continue",
        "profile": {},
        "continuation": {"run": 1, "round": 1, "outputs": empty_outputs, "correction": null, "carry_steering": true}
    });
    let mut cont_cp = session.checkpoint().unwrap();
    let cont_seq = session.journal.events.len() + 1;
    session.apply_user(&mut cont_cp, 2, cont_seq, &cont_data).unwrap();
    assert_eq!(cont_cp.input.iter().filter(|item| crate::transport::is_image_tool_output(item)).count(), 2);

    // Finish run 1 with usage, then start non-continuation run 2: remaining images are downgraded and last_input_tokens resets.
    let done = session.journal.store_json(&json!([])).unwrap();
    session.journal.append(1, "model_response", json!({
        "request": 2, "round": 2, "output": done, "raw_response": done,
        "usage": {"input_tokens": 50_000}, "final_text": "Seen."
    })).unwrap();
    cp.last_input_tokens = 50_000;
    cp.final_text = Some("Seen.".to_owned());

    let run2_data = json!({"text": "Follow up without images", "profile": {}});
    let run2_seq = session.journal.append(2, "user", run2_data.clone()).unwrap();
    session.apply_user(&mut cp, 2, run2_seq, &run2_data).unwrap();
    assert_eq!(cp.input.iter().filter(|item| crate::transport::is_image_tool_output(item)).count(), 0);
    assert_eq!(cp.last_input_tokens, 0);
    assert_eq!(cp.input, session.checkpoint().unwrap().input);

    // Starting run 3 without stripping any new images preserves last_input_tokens across runs.
    let done3 = session.journal.store_json(&json!([])).unwrap();
    session.journal.append(2, "model_response", json!({
        "request": 3, "round": 1, "output": done3, "raw_response": done3,
        "usage": {"input_tokens": 42_000}, "final_text": "Done."
    })).unwrap();
    cp.last_input_tokens = 42_000;
    cp.final_text = Some("Done.".to_owned());
    let run3_data = json!({"text": "Next text turn", "profile": {}});
    let run3_seq = session.journal.append(3, "user", run3_data.clone()).unwrap();
    session.apply_user(&mut cp, 3, run3_seq, &run3_data).unwrap();
    assert_eq!(cp.last_input_tokens, 42_000);
    assert_eq!(session.checkpoint().unwrap().last_input_tokens, 42_000);
}

#[test]
fn progress_nudge_does_not_hard_stop_when_reading_distinct_new_files() {
    let root = tempfile::tempdir().unwrap();
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    session.journal.append(1, "user", json!({"text": "Audit 40 modules.", "profile": {}})).unwrap();
    let resp = session.journal.store_json(&json!([])).unwrap();
    let mut cp = session.checkpoint().unwrap();

    // Read 42 distinct files across 42 rounds:
    // - Round 20 must NOT fire yet (relaxed to 30 rounds while exploring new files).
    // - Round 30 fires a gentle first nudge (not STOP).
    // - Round 40 fires a gentle convergence nudge because new distinct files are still being read (not STOP).
    for r in 1..=42 {
        session.journal.append(1, "model_response", json!({"request": r, "round": r, "output": resp, "raw_response": resp, "final_text": null})).unwrap();
        session.journal.append(1, "tool_attempt", json!({"operation": format!("1.{r}.1"), "round": r, "call_id": format!("c_{r}"), "name": "read", "arguments": ""})).unwrap();
        session.journal.append(1, "tool_result", json!({
            "operation": format!("1.{r}.1"),
            "round": r,
            "name": "read",
            "status": "ok",
            "live_observation": true,
            "source": {"kind": "workspace", "path": format!("src/mod_{r:02}.rs")},
            "revision": format!("rev_{r}"),
        })).unwrap();
        cp.round = r;
        session.progress_nudge(&mut cp, 1).unwrap();
        if r == 20 {
            assert_eq!(
                session.journal.events.iter().filter(|e| e.kind == "progress_nudge").count(),
                0,
                "active multi-file exploration must not nudge at round 20"
            );
        }
    }

    let nudges: Vec<&str> = session
        .journal
        .events
        .iter()
        .filter(|e| e.kind == "progress_nudge")
        .filter_map(|e| e.data["text"].as_str())
        .collect();
    assert_eq!(nudges.len(), 2, "expected nudges at rounds 30 and 40: {nudges:?}");
    for nudge in &nudges {
        assert!(!nudge.contains("STOP calling"), "distinct multi-file exploration must not emit hard STOP: {nudge}");
    }
    assert!(nudges[1].contains("distinct files read"), "{:?}", nudges[1]);
}

#[test]
fn progress_nudge_still_hard_stops_on_repeated_same_file_reads() {
    let root = tempfile::tempdir().unwrap();
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    session.journal.append(1, "user", json!({"text": "Fix bug.", "profile": {}})).unwrap();
    let resp = session.journal.store_json(&json!([])).unwrap();
    let mut cp = session.checkpoint().unwrap();

    for r in 1..=30 {
        session.journal.append(1, "model_response", json!({"request": r, "round": r, "output": resp, "raw_response": resp, "final_text": null})).unwrap();
        session.journal.append(1, "tool_attempt", json!({"operation": format!("1.{r}.1"), "round": r, "call_id": format!("c_{r}"), "name": "read", "arguments": ""})).unwrap();
        session.journal.append(1, "tool_result", json!({
            "operation": format!("1.{r}.1"),
            "round": r,
            "name": "read",
            "status": "ok",
            "live_observation": true,
            "source": {"kind": "workspace", "path": "src/same.rs"},
            "revision": "rev_same",
        })).unwrap();
        cp.round = r;
        session.progress_nudge(&mut cp, 1).unwrap();
    }

    let nudges: Vec<&str> = session
        .journal
        .events
        .iter()
        .filter(|e| e.kind == "progress_nudge")
        .filter_map(|e| e.data["text"].as_str())
        .collect();
    assert_eq!(nudges.len(), 2, "expected soft nudge at 20 and hard STOP at 30: {nudges:?}");
    assert!(!nudges[0].contains("STOP calling"), "{:?}", nudges[0]);
    assert!(nudges[1].contains("STOP calling exploratory or read-only tools immediately"), "{:?}", nudges[1]);
}

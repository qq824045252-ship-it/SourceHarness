use super::journal::{revision, Journal};
use serde_json::{json, Value};
use std::collections::HashSet;

pub(super) fn compact_candidate(_tool: &str, _args: &Value, result: &Value) -> bool {
    result["status"] == "error" || result["code"] == "JOB_ALREADY_FINISHED"
}

#[allow(clippy::too_many_arguments)]
pub(super) fn compact_signal(
    journal: &Journal, run: usize, round: usize, tool: &str, args: &Value, result: &Value,
    pause_threshold: usize,
) -> Value {
    let pause_threshold = pause_threshold.max(2);
    let detail = json!({"tool":tool,"args":args,"code":result["code"],"exit":result["exit_code"],"streams":result["streams"]});
    let diagnostic = revision(detail.to_string().as_bytes());
    let fingerprint = diagnostic.clone();
    let mut exact = HashSet::from([round as u64]);
    for event in journal.events.iter().rev().take_while(|e| e.run == run) {
        if matches!(event.kind.as_str(), "steer" | "paused" | "handoff")
            || (matches!(event.kind.as_str(), "edit_receipt" | "changeset_receipt") && event.data["status"] == "ok")
        {
            break;
        }
        if event.kind != "tool_result" || event.data["name"] != tool { continue; }
        let Some(prior) = event.data["round"].as_u64() else { continue };
        if prior == round as u64 { continue; }
        let prev = &event.data["guard"];
        if prev["fingerprint"] == fingerprint {
            exact.insert(prior);
        } else {
            break;
        }
    }
    let count = exact.len();
    let state = guard_state(count, pause_threshold);
    json!({"kind":"REPEATED_FAILURE","state":state.label(),"count":count,
        "diagnostic":diagnostic,"fingerprint":fingerprint,"stall":Value::Null})
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum GuardState { Observe, Warn, Pause }

impl GuardState {
    fn label(&self) -> &'static str {
        match self { Self::Observe => "observe", Self::Warn => "warn", Self::Pause => "pause" }
    }
}

fn guard_state(count: usize, pause: usize) -> GuardState {
    if count >= pause { GuardState::Pause } else if count >= pause - 1 { GuardState::Warn } else { GuardState::Observe }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compact_detects_repeated_failure_and_resets_after_edit() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path()).unwrap();
        let args = json!({"path":"a.txt"});
        let err = json!({"status":"error","code":"FILE_NOT_FOUND"});
        for (round, expected) in [(1, "observe"), (2, "observe"), (3, "observe"), (4, "warn"), (5, "pause")] {
            let signal = compact_signal(&journal, 1, round, "read", &args, &err, 5);
            assert_eq!(signal["kind"], "REPEATED_FAILURE");
            assert_eq!(signal["state"], expected);
            journal.append(1, "tool_result", json!({"name":"read","round":round,"guard":signal})).unwrap();
        }
        journal.append(1, "edit_receipt", json!({"operation":"1.6.1","status":"ok"})).unwrap();
        let reset = compact_signal(&journal, 1, 6, "read", &args, &err, 5);
        assert_eq!(reset["state"], "observe");
        assert_eq!(reset["count"], 1);
    }

    #[test]
    fn different_errors_do_not_trigger_stall_pause() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path()).unwrap();
        for (round, code) in [(1, "TEXT_NOT_FOUND"), (2, "INVALID_ARGUMENT"), (3, "AMBIGUOUS_MATCH"), (4, "NO_OP_EDIT"), (5, "TEXT_NOT_FOUND")] {
            let res = json!({"status":"error","code":code});
            let signal = compact_signal(&journal, 1, round, "edit", &json!({"path":"app.py","round":round}), &res, 5);
            assert_eq!(signal["state"], "observe");
            assert_eq!(signal["count"], 1);
            journal.append(1, "tool_result", json!({"name":"edit","round":round,"guard":signal})).unwrap();
        }
    }
}

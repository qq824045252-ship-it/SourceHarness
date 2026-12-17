use super::journal::{revision, Journal};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::OnceLock;

pub(super) fn compact_candidate(tool: &str, args: &Value, result: &Value) -> bool {
    if tool == "validate" && result["passed"] == false {
        return result["workspace_changed_during_check"] != true && result["input_revisions_stable"] != false;
    }
    result["status"] == "error"
        || result["code"] == "JOB_ALREADY_FINISHED"
        || (tool == "exec" && empty_lookup(args, result))
}

fn empty_lookup(args: &Value, result: &Value) -> bool {
    if result["status"] != "ok" || result["preview"] != "" || result["output_complete"] != true {
        return false;
    }
    if let Some(argv) = args["argv"].as_array() {
        let program = argv
            .first()
            .and_then(Value::as_str)
            .and_then(|name| name.rsplit(['/', '\\']).next());
        return program == Some("find")
            && !argv.iter().skip(1).filter_map(Value::as_str).any(|w| {
                matches!(w, "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir" | "-quit")
            });
    }
    let Some(command) = args["command"].as_str() else { return false };
    let mut words = command.split_ascii_whitespace();
    let program = words.next().and_then(|name| name.rsplit(['/', '\\']).next());
    // Quiet grep can find a match cleanly; simple find lookups can return empty with exit 0.
    program == Some("find")
        && !command.contains([';', '|', '&', '<', '>', '$', '\x60', '\n'])
        && !words.any(|w| matches!(w, "-delete" | "-exec" | "-execdir" | "-ok" | "-okdir" | "-quit"))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn compact_signal(
    journal: &Journal, run: usize, round: usize, tool: &str, args: &Value, result: &Value, workspace: &str,
    pause_threshold: usize,
) -> Value {
    let pause_threshold = pause_threshold.max(2);
    if tool == "validate" && result["passed"] == false {
        return validation_signal(journal, run, round, result, workspace, pause_threshold);
    }
    let stall = match tool {
        // A failed exec that still changed the workspace made progress (e.g. a
        // compound command whose early segments committed work before the tail
        // failed); it must not feed the no-progress stall counter. File-level
        // progress already resets the chain via the workspace fingerprint.
        "exec" if (matches!(result["code"].as_str(), Some("EXEC_FAILED" | "EXEC_TIMEOUT")) || empty_lookup(args, result))
            && result["changed"].as_array().is_none_or(Vec::is_empty) => {
            Some("EXEC_WITHOUT_PROGRESS")
        }
        "job" if result["code"] == "JOB_ALREADY_FINISHED" => Some("EXEC_WITHOUT_PROGRESS"),
        "edit" => Some("EDIT_ERROR_STREAK"),
        _ => None,
    };
    let detail = json!({"tool":tool,"args":args,"code":result["code"],"exit":result["exit_code"],"streams":result["streams"]});
    let diagnostic = revision(detail.to_string().as_bytes());
    let fingerprint = revision(format!("{workspace}/{diagnostic}").as_bytes());
    let mut exact = HashSet::from([round as u64]);
    let mut job_rounds = HashSet::from([round as u64]);
    let mut stalled = exact.clone();
    let (mut same_exact, mut same_stall) = (true, stall.is_some());
    for event in journal.events.iter().rev().take_while(|e| e.run == run) {
        if matches!(event.kind.as_str(), "steer" | "paused" | "handoff")
            || (matches!(event.kind.as_str(), "edit_receipt" | "changeset_receipt") && event.data["status"] == "ok")
            || (event.kind == "rollback_receipt" && event.data["from"] != event.data["target"])
            || (event.kind == "validation_receipt" && event.data["passed"] == true)
            || (event.kind == "exec_receipt" && event.data["changed"].as_array().is_some_and(|a| !a.is_empty()))
        {
            break;
        }
        if event.kind != "tool_result" || event.data["name"] != tool { continue; }
        let Some(prior) = event.data["round"].as_u64() else { continue };
        if prior == round as u64 { continue; }
        let prev = &event.data["guard"];
        same_exact &= prev["fingerprint"] == fingerprint;
        if tool == "exec" && stall == Some("EXEC_WITHOUT_PROGRESS") && prev.is_null() {
            // A non-mutating exit-0 exec (`guard: null`, empty `changed`) made no workspace
            // progress; break exact consecutive-command repetition, not the stall counter.
        } else {
            same_stall &= prev["stall"].as_str() == stall && prev["workspace_revision"] == workspace;
            if same_stall { stalled.insert(prior); }
        }
        if tool == "job" && prev["fingerprint"] == fingerprint {
            job_rounds.insert(prior);
        }
        if same_exact { exact.insert(prior); }
        if !same_exact && !same_stall { break; }
    }
    let (mut kind, mut count, mut state) = ("REPEATED_FAILURE", exact.len(), guard_state(exact.len(), pause_threshold));
    if let Some(stall) = stall {
        if tool == "job" {
            // The fingerprint includes the job id, so `exact` keeps b1 and b2
            // separate. Counting `stalled` here would let one extra poll of two
            // different finished jobs masquerade as a single stuck loop.
            let job_state = guard_state(job_rounds.len(), pause_threshold.min(3));
            if job_state > state {
                kind = stall;
                count = job_rounds.len();
                state = job_state;
            }
        } else {
            let exec_threshold = pause_threshold.saturating_mul(2);
            let threshold = if tool == "exec" { exec_threshold } else { pause_threshold };
            let stalled_state = guard_state(stalled.len(), threshold);
            if stalled_state > state {
                kind = stall;
                count = stalled.len();
                state = stalled_state;
            }
        }
    }
    json!({"kind":kind,"state":state.label(),"count":count,"workspace_revision":workspace,
        "diagnostic":diagnostic,"fingerprint":fingerprint,"stall":stall})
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

fn validation_conditions(result: &Value) -> Value {
    json!({"check":result["check"],"program":result["program_revision"],"inputs":result["input_revisions"]})
}

fn normalized_stream(journal: &Journal, hash: &Value) -> Value {
    static VOLATILE: OnceLock<Regex> = OnceLock::new();
    let Some(bytes) = hash.as_str().and_then(|h| journal.get(h).ok()) else { return hash.clone() };
    let Ok(text) = std::str::from_utf8(&bytes) else { return hash.clone() };
    if text.len() > 65_536 { return hash.clone(); }
    let volatile = VOLATILE.get_or_init(|| Regex::new(concat!(
        r"(?i)\b\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?",
        r"|(?P<label>\b(?:timestamp|line|column|pid)[ \t:=#]+)\d+\b",
    )).expect("valid diagnostic pattern"));
    json!(revision(volatile.replace_all(text, "$label<volatile>").as_bytes()))
}

fn validation_signal(journal: &Journal, run: usize, round: usize, result: &Value, workspace: &str, pause_threshold: usize) -> Value {
    let conditions = validation_conditions(result);
    let failed_revision = revision(format!("{workspace}/{conditions}").as_bytes());
    let detail = json!({"conditions":conditions,"exit":result["exit_code"],"timed_out":result["timed_out"],
        "streams":[normalized_stream(journal, &result["streams"]["stdout"]), normalized_stream(journal, &result["streams"]["stderr"])]});
    let diagnostic = revision(detail.to_string().as_bytes());
    let mut repeated_rev = HashSet::from([round as u64]);
    let mut consecutive = repeated_rev.clone();
    let mut same_diag = true;
    for event in journal.events.iter().rev().take_while(|e| e.run == run) {
        match event.kind.as_str() {
            "steer" | "paused" => break,
            "handoff" => same_diag = false,
            "rollback_receipt" if event.data["from"] != event.data["target"] => same_diag = false,
            "validation_receipt" if event.data["passed"] == true
                && event.data["workspace_changed_during_check"] != true
                && validation_conditions(&event.data) == conditions =>
            {
                if event.data["workspace_revision"] == workspace { break; }
                same_diag = false;
            }
            "tool_result" if event.data["name"] == "validate" => {
                let Some(prior) = event.data["round"].as_u64() else { continue };
                if prior == round as u64 { continue; }
                let prev = &event.data["guard"];
                if prev["failed_revision"] == failed_revision { repeated_rev.insert(prior); }
                if prev["check"] == result["check"] {
                    same_diag &= prev["diagnostic"] == diagnostic;
                    if same_diag { consecutive.insert(prior); }
                }
            }
            _ => {}
        }
    }
    let count = repeated_rev.len().max(consecutive.len());
    json!({"kind":"VALIDATION_OSCILLATION","state":guard_state(count, pause_threshold).label(),
        "count":count,"workspace_revision":workspace,"check":result["check"],
        "diagnostic":diagnostic,"failed_revision":failed_revision})
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn compact_detects_failed_workspace_oscillation_across_different_diagnostics() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path()).unwrap();
        for (round, ws, expected) in [
            (1, "a", "observe"), (2, "b", "observe"),
            (3, "a", "observe"), (4, "b", "observe"),
            (5, "a", "observe"), (6, "b", "observe"),
            (7, "a", "warn"), (8, "b", "warn"),
            (9, "a", "pause"),
        ] {
            let result = json!({"check":"test","program_revision":"runner","passed":false,"exit_code":1,"streams":{"stderr":format!("diagnostic {round}")}});
            let signal = compact_signal(&journal, 1, round, "validate", &json!({}), &result, ws, 5);
            assert_eq!(signal["state"], expected);
            journal.append(1, "tool_result", json!({"name":"validate", "round":round, "guard":signal})).unwrap();
        }
        journal.append(1, "steer", json!({"text":"Try a different approach."})).unwrap();
        let after = compact_signal(&journal, 1, 10, "validate", &json!({}), &json!({"check":"test","program_revision":"runner","passed":false,"exit_code":1}), "a", 5);
        assert_eq!(after["state"], "observe");
    }

    #[test]
    fn compact_detects_repeated_failure_and_resets_after_edit() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path()).unwrap();
        let args = json!({"path":"a.txt"});
        let err = json!({"status":"error","code":"FILE_NOT_FOUND"});
        for (round, expected) in [(1, "observe"), (2, "observe"), (3, "observe"), (4, "warn"), (5, "pause")] {
            let signal = compact_signal(&journal, 1, round, "read", &args, &err, "ws-1", 5);
            assert_eq!(signal["kind"], "REPEATED_FAILURE");
            assert_eq!(signal["state"], expected);
            journal.append(1, "tool_result", json!({"name":"read","round":round,"guard":signal})).unwrap();
        }
        journal.append(1, "edit_receipt", json!({"operation":"1.6.1","status":"ok"})).unwrap();
        let reset = compact_signal(&journal, 1, 6, "read", &args, &err, "ws-1", 5);
        assert_eq!(reset["state"], "observe");
        assert_eq!(reset["count"], 1);
    }

    #[test]
    fn compact_detects_edit_error_streak_across_different_errors() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path()).unwrap();
        for (round, code, kind, expected) in [
            (1, "TEXT_NOT_FOUND", "REPEATED_FAILURE", "observe"),
            (2, "INVALID_ARGUMENT", "REPEATED_FAILURE", "observe"),
            (3, "AMBIGUOUS_MATCH", "REPEATED_FAILURE", "observe"),
            (4, "NO_OP_EDIT", "EDIT_ERROR_STREAK", "warn"),
            (5, "TEXT_NOT_FOUND", "EDIT_ERROR_STREAK", "pause"),
        ] {
            let res = json!({"status":"error","code":code});
            let signal = compact_signal(&journal, 1, round, "edit", &json!({"path":"app.py","round":round}), &res, "ws-1", 5);
            assert_eq!(signal["kind"], kind);
            assert_eq!(signal["state"], expected);
            journal.append(1, "tool_result", json!({"name":"edit","round":round,"guard":signal})).unwrap();
        }
    }

    #[test]
    fn compact_treats_repeated_finished_job_polls_as_stalled() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path()).unwrap();
        let args = json!({"action":"poll","id":"b1"});
        let result = json!({"status":"ok","code":"JOB_ALREADY_FINISHED","exit_code":0});
        for (round, expected) in [(1, "observe"), (2, "warn"), (3, "pause")] {
            let signal = compact_signal(&journal, 1, round, "job", &args, &result, "ws-1", 5);
            assert_eq!(signal["state"], expected, "{signal}");
            if expected != "observe" {
                assert_eq!(signal["kind"], "EXEC_WITHOUT_PROGRESS", "{signal}");
            }
            journal.append(1, "tool_result", json!({"name":"job","round":round,"guard":signal})).unwrap();
        }
    }

    #[test]
    fn finished_job_stall_does_not_cross_different_job_ids() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path()).unwrap();
        let first = json!({"action":"poll","id":"b1"});
        let second = json!({"action":"poll","id":"b2"});
        let result = json!({"status":"ok","code":"JOB_ALREADY_FINISHED","exit_code":0});
        let first_signal = compact_signal(&journal, 1, 1, "job", &first, &result, "ws-1", 5);
        journal.append(1, "tool_result", json!({"name":"job","round":1,"guard":first_signal})).unwrap();
        let second_signal = compact_signal(&journal, 1, 2, "job", &second, &result, "ws-1", 5);
        assert_eq!(second_signal["state"], "observe", "a different job id must not inherit the stall: {second_signal}");
        journal.append(1, "tool_result", json!({"name":"job","round":2,"guard":second_signal})).unwrap();
        let first_again = compact_signal(&journal, 1, 3, "job", &first, &result, "ws-1", 5);
        assert_eq!(first_again["kind"], "EXEC_WITHOUT_PROGRESS", "{first_again}");
        assert_eq!(first_again["state"], "warn", "{first_again}");
    }

    #[test]
    fn compact_detects_noisy_validation_oscillation_and_ignores_empty_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path()).unwrap();
        for (round, noise, expected) in [
            (1, "timestamp=100 line 12: missing", "observe"),
            (2, "timestamp=200 line 88: missing", "observe"),
            (3, "timestamp=300 line 99: missing", "observe"),
            (4, "timestamp=400 line 101: missing", "warn"),
            (5, "timestamp=500 line 102: missing", "pause"),
        ] {
            let err_hash = journal.put(noise.as_bytes()).unwrap();
            let res = json!({"check":"ci","program_revision":"p1","passed":false,"exit_code":1,"streams":{"stdout":"","stderr":err_hash}});
            let signal = compact_signal(&journal, 1, round, "validate", &json!({}), &res, &format!("ws-{round}"), 5);
            assert_eq!(signal["kind"], "VALIDATION_OSCILLATION");
            assert_eq!(signal["state"], expected);
            journal.append(1, "tool_result", json!({"name":"validate","round":round,"guard":signal})).unwrap();
            journal.append(1, "rollback_receipt", json!({"from":"base","target":"base","paths":[]})).unwrap();
        }
    }

    #[test]
    fn failed_exec_that_changed_the_workspace_is_not_a_no_progress_stall() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(dir.path()).unwrap();
        let args = json!({"command":"git add . && python failing_tail.py"});
        // The exec failed, but its own receipt reports workspace changes: the
        // early segments made progress, so this must not feed the stall counter.
        let progressed = json!({"status":"error","code":"EXEC_FAILED","exit_code":1,"changed":["a.rs"]});
        let signal = compact_signal(&journal, 1, 1, "exec", &args, &progressed, "ws-2", 5);
        assert!(signal["stall"].is_null(), "{signal}");
        assert_ne!(signal["kind"], "EXEC_WITHOUT_PROGRESS", "{signal}");
        // Without changes the same failure still feeds the stall counter.
        let stalled = json!({"status":"error","code":"EXEC_FAILED","exit_code":1,"changed":[]});
        let signal = compact_signal(&journal, 1, 2, "exec", &args, &stalled, "ws-2", 5);
        assert_eq!(signal["stall"], "EXEC_WITHOUT_PROGRESS", "{signal}");
    }

    #[test]
    fn intervening_exit_zero_non_mutating_exec_does_not_clear_exec_without_progress() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path()).unwrap();
        let stalled_res = json!({"status":"error","code":"EXEC_FAILED","exit_code":1,"changed":[]});

        // Pause threshold = 3 -> exec stall threshold = 6 failed rounds (`observe` 1..=4, `warn` at 5, `pause` at 6).
        for (idx, (fail_round, probe_round, expected_state, expected_count)) in [
            (1, 2, "observe", 1usize),
            (3, 4, "observe", 1usize),
            (5, 6, "observe", 1usize),
            (7, 8, "observe", 1usize),
            (9, 10, "warn", 5usize),
            (11, 12, "pause", 6usize),
        ].into_iter().enumerate() {
            let cmd = json!({"command": format!("cargo test --test case_{idx}")});
            let sig = compact_signal(&journal, 1, fail_round, "exec", &cmd, &stalled_res, "ws-1", 3);
            assert_eq!(sig["state"], expected_state, "round {fail_round}: {sig}");
            assert_eq!(sig["count"], expected_count, "round {fail_round}: {sig}");
            if expected_state != "observe" {
                assert_eq!(sig["kind"], "EXEC_WITHOUT_PROGRESS", "{sig}");
            }
            journal.append(1, "exec_receipt", json!({"status":"error","operation":format!("1.{fail_round}.1"),"exit_code":1,"changed":[]})).unwrap();
            journal.append(1, "tool_result", json!({"name":"exec","round":fail_round,"status":"error","code":"EXEC_FAILED","guard":sig})).unwrap();

            // Intervening read-only exit-0 exec (`guard: null`, `changed: []`) must NOT reset stall!
            journal.append(1, "exec_receipt", json!({"status":"ok","operation":format!("1.{probe_round}.1"),"exit_code":0,"changed":[]})).unwrap();
            journal.append(1, "tool_result", json!({"name":"exec","round":probe_round,"status":"ok","guard":Value::Null})).unwrap();
        }

        // An exit-0 exec that DOES change workspace files resets the stall chain immediately.
        journal.append(1, "exec_receipt", json!({"status":"ok","operation":"1.13.1","exit_code":0,"changed":["src/lib.rs"]})).unwrap();
        journal.append(1, "tool_result", json!({"name":"exec","round":13,"status":"ok","guard":Value::Null})).unwrap();
        let after_mut = compact_signal(&journal, 1, 14, "exec", &json!({"command":"cargo test"}), &stalled_res, "ws-2", 3);
        assert_eq!(after_mut["state"], "observe", "{after_mut}");
        assert_eq!(after_mut["count"], 1, "{after_mut}");
    }
}

use super::compact;
use super::tools::read;
use super::{Options, Session};
use crate::budget::json_byte_len;
use crate::workspace::{WorkspaceConfig, WorkspaceContext};
use super::journal::Journal;
use serde_json::{json, Value};
use std::fs;

/// Opening a session must not hold the workspace lock: several ACP windows
/// share one workspace. The lock is taken per run, so a live guard still
/// refuses a second run while an idle session leaves it free.
#[test]
fn idle_sessions_share_the_workspace_until_a_run_takes_the_lock() {
    let root = tempfile::tempdir().unwrap();
    let first = Session::open(root.path(), "work", Options::default()).unwrap();
    let mut second = Session::open(root.path(), "other", Options::default())
        .expect("idle sessions must coexist in one workspace");

    let path = root.path().join(".sourceharness/workspace.lock");
    let held = super::lock::acquire(&path, std::time::Duration::from_millis(80))
        .expect("an idle session must leave the run lock free");
    let error = second.acquire_run_lock_with_wait(std::time::Duration::from_millis(80))
        .expect_err("a run must be refused while another holder owns the workspace lock");
    assert!(error.starts_with("Workspace already has an active SourceHarness run:"), "{error}");
    drop(held);

    // Once the holder drops, the same call succeeds without any retry loop
    // above the API: the lock is released synchronously by the drop.
    let taken = second.acquire_run_lock_with_wait(std::time::Duration::from_secs(1))
        .expect("a dropped lock must free the workspace immediately");
    drop(taken);
    drop(second);
    drop(first);
}

#[test]
fn restores_receipts_by_operation_in_recorded_completion_order() {
    let root = tempfile::tempdir().unwrap();
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    session.journal.append(1, "user", json!({"text":"Read both files","profile":{}})).unwrap();
    let response = session.journal.store_json(&json!([
        {"type":"function_call","call_id":"read_a","name":"read","arguments":"{}"},
        {"type":"function_call","call_id":"read_b","name":"read","arguments":"{}"}
    ])).unwrap();
    session.journal.append(1, "model_response", json!({"round":1,"output":response})).unwrap();
    for (op, actual, delivered) in [("1.1.2", "raw b", "visible b"), ("1.1.1", "a", "a")] {
        let raw = session.journal.store_json(&json!({"content":actual})).unwrap();
        let model = session.journal.store_json(&json!({"content":delivered})).unwrap();
        session.journal.append(1, "tool_result", json!({"operation":op,"output":raw,"model_output":model})).unwrap();
    }
    let replay = session.checkpoint().unwrap();
    assert!(replay.pending.is_empty());
    assert_eq!(replay.input[3]["call_id"], "read_b");
    assert_eq!(replay.input[3]["output"], json!({"content":"visible b"}).to_string());
    assert_eq!(replay.input[4]["call_id"], "read_a");
}

#[test]
fn overlapping_matches_need_unique_context() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("note.txt");
    fs::write(&path, "caaaa").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();
    let ambiguous = compact::modify(
        &ctx, &mut journal, 1, "1.1.1", "edit",
        &json!({"path":"note.txt","changes":[{"old_text":"aaa","new_text":"b"}]}),
    ).unwrap();
    assert_eq!(ambiguous["code"], "AMBIGUOUS_MATCH");
    assert_eq!(ambiguous["match_byte_starts"], json!([1, 2]));
    let context = ambiguous["context"].as_str().expect("ambiguous context");
    assert!(context.contains("    1 | caaaa"), "{ambiguous}");
    let rendered = compact::present("edit", &ambiguous, None);
    assert!(rendered.as_str().unwrap().contains("Matches at lines 1, 1"), "{rendered}");
    assert!(rendered.as_str().unwrap().contains("Nearby source (line numbers):"), "{rendered}");
    assert_eq!(fs::read_to_string(path).unwrap(), "caaaa");
}

#[test]
fn pages_an_oversized_utf8_line_after_the_live_file_changes() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("output.txt");
    let long = format!("{}\r\n", "字\"".repeat(36_000));
    fs::write(&path, format!("start\r\n{long}end\r\n")).unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();
    let mut reply = read(&ctx, &mut journal, 1, &json!({"path":"output.txt","start_line":2,"line_count":1})).unwrap();
    assert_eq!(reply["delivery"], "folded");
    fs::write(path, "new version").unwrap();
    let rev = reply["revision"].clone();
    let mut got = String::new();
    for _ in 0..16 {
        assert_eq!(reply["revision"], rev);
        assert!(json_byte_len(&reply) <= crate::budget::MAX_RESPONSE_BYTES);
        got.push_str(reply["content"].as_str().unwrap());
        if reply["coverage"]["complete"] == true { break; }
        reply = read(&ctx, &mut journal, 1, &reply["next"]).unwrap();
    }
    assert_eq!(got, long);
}

#[test]
fn recovered_conflict_exposes_the_exact_difference_from_the_intended_version() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("settings.txt");
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();
    let before = journal.put(b"timeout=30\n").unwrap();
    let after = journal.put(b"timeout=60\n").unwrap();
    journal.append(1, "edit_intent", json!({"operation":"1.1.1","path":"settings.txt","before":before,"after":after})).unwrap();
    fs::write(&path, "timeout=60\n# hand edited\n").unwrap();
    let res = compact::modify(&ctx, &mut journal, 1, "1.1.1", "edit", &Value::Null).unwrap();
    assert_eq!(res["code"], "REVISION_CONFLICT");
    assert_eq!(res["planned_revision"], after);
    let obs = read(&ctx, &mut journal, 1, &json!({"result_ref":res["planned_to_current"]["result_ref"]})).unwrap();
    let delta = obs["content"].as_str().unwrap();
    assert!(delta.contains("\n+# hand edited\n"));
    assert!(delta.contains("\n timeout=60\n"));
    assert_eq!(fs::read_to_string(path).unwrap(), "timeout=60\n# hand edited\n");
}

#[test]
fn read_directory_and_history_work_while_explicit_cache_path_remains_readable() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("node_modules/pkg")).unwrap();
    fs::create_dir_all(root.path().join("dist")).unwrap();
    fs::write(root.path().join("node_modules/pkg/index.js"), "ignored").unwrap();
    fs::write(root.path().join("dist/out.txt"), "explicit ok\n").unwrap();
    fs::write(root.path().join("note.txt"), "v1\n").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();

    let dir_out = compact::read(&ctx, &mut journal, 1, &json!({"path":"."})).unwrap();
    let dir_text = dir_out["content"].as_str().unwrap();
    assert!(dir_text.contains("note.txt"));
    assert!(!dir_text.contains("node_modules"));
    assert!(!dir_text.contains("dist/out.txt"));
    assert_eq!(read(&ctx, &mut journal, 1, &json!({"path":"dist/out.txt"})).unwrap()["content"], "explicit ok\n");

    let r1 = compact::read(&ctx, &mut journal, 1, &json!({"path":"note.txt"})).unwrap()["result_ref"].clone();
    fs::write(root.path().join("note.txt"), "v2\n").unwrap();
    let hist = compact::read(&ctx, &mut journal, 2, &json!({"history":true,"path":"note.txt"})).unwrap();
    let hist_text = hist["content"].as_str().unwrap();
    assert!(hist_text.contains(r1.as_str().unwrap()));
    assert_eq!(compact::read(&ctx, &mut journal, 2, &json!({"result_ref":r1})).unwrap()["content"], "v1\n");
}

#[test]
fn stat_cache_racy_clean_detects_same_length_rapid_rewrites() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("fast.txt");
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let journal = Journal::open(&root.path().join(".sourceharness")).unwrap();
    fs::write(&path, "aaaa").unwrap();
    let v1 = super::validation::workspace_version(&ctx, &journal).unwrap();
    fs::write(&path, "bbbb").unwrap();
    let v2 = super::validation::workspace_version(&ctx, &journal).unwrap();
    assert_ne!(v1, v2);
}

#[test]
fn rollback_removes_binary_file_created_by_exec() {
    let root = tempfile::tempdir().unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();
    let base = super::validation::save_workspace(&ctx, &journal).unwrap();
    journal.append(1, "user", json!({"text":"run","workspace_revision_at_start":base})).unwrap();
    let bin = root.path().join("out.bin");
    fs::write(&bin, [0xff_u8, 0x00, 0xfe, 0x80]).unwrap();
    let after = super::validation::save_workspace(&ctx, &journal).unwrap();
    journal.append(1, "exec_receipt", json!({"before_workspace_revision":base,"workspace_revision":after,"operation":"1.1.1"})).unwrap();
    let rb = super::rollback::run(&ctx, &mut journal, 1, "1.2.1", &json!({})).unwrap();
    assert_eq!(rb["status"], "ok");
    assert_eq!(rb["paths"], json!(["out.bin"]));
    assert!(!bin.exists());
}

#[test]
fn read_headers_pattern_search_and_validate_truncation_hints() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("crlf.cfg"), b"a=1\r\nb=2\r\n").unwrap();
    fs::write(root.path().join("ver.txt"), b"1.0.0").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();

    let dir_txt = compact::present("read", &compact::read(&ctx, &mut journal, 1, &json!({"path":"."})).unwrap(), None).as_str().unwrap().to_owned();
    assert!(dir_txt.contains("directory, 2 files, complete"), "{dir_txt}");
    let crlf_res = compact::read(&ctx, &mut journal, 1, &json!({"path":"crlf.cfg"})).unwrap();
    let crlf_txt = compact::present("read", &crlf_res, None).as_str().unwrap().to_owned();
    assert!(crlf_txt.contains("lines 1-2/2, 10B, crlf, r"), "{crlf_txt}");
    let ver_txt = compact::present("read", &compact::read(&ctx, &mut journal, 1, &json!({"path":"ver.txt"})).unwrap(), None).as_str().unwrap().to_owned();
    assert!(ver_txt.contains("no-trailing-newline, r"), "{ver_txt}");

    let lit = compact::read(&ctx, &mut journal, 1, &json!({"path":".","pattern":"b=2"})).unwrap();
    assert!(lit["content"].as_str().unwrap().contains("crlf.cfg:2\tb=2"), "{lit}");
    let rx = compact::read(&ctx, &mut journal, 1, &json!({"path":".","pattern":r"\d+\.\d+\.\d+","regex":true})).unwrap();
    assert!(rx["content"].as_str().unwrap().contains("ver.txt:1\t1.0.0"), "{rx}");
    let by_ref = compact::read(&ctx, &mut journal, 1, &json!({"result_ref":crlf_res["result_ref"],"pattern":"a=1"})).unwrap();
    assert_eq!(by_ref["total_matches"], 1);

    let short_fail = compact::present("validate", &json!({"status":"ok","check":"u","passed":false,"exit_code":1,"preview":"err","result_ref":"r9","output_truncated":false,"output_complete":true}), None).as_str().unwrap().to_owned();
    assert!(!short_fail.contains("Full output:"), "{short_fail}");
    let long_fail = compact::present("validate", &json!({"status":"ok","check":"u","passed":false,"exit_code":1,"preview":"err","result_ref":"r9","output_truncated":true,"output_complete":true}), None).as_str().unwrap().to_owned();
    assert!(long_fail.contains("Full output: read(result_ref=\"r9\")"), "{long_fail}");
}

#[test]
fn exec_supports_stdin_without_workspace_pollution() {
    let root = tempfile::tempdir().unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();
    let cmd = if cfg!(windows) { "findstr \".*\"" } else { "cat" };
    let limits = crate::config::RuntimeLimits::default();
    let res = super::exec::run(&ctx, &mut journal, 1, "1.1.1", &json!({"command": cmd, "stdin": "alpha\nbeta\n"}), &mut crate::transport::NoopRunObserver, None, &limits).unwrap();
    assert_eq!(res["status"], "ok", "{res}");
    assert!(res["preview"].as_str().unwrap().contains("alpha"), "{res}");
    assert!(res["preview"].as_str().unwrap().contains("beta"), "{res}");
    assert_eq!(res["before_workspace_revision"], res["workspace_revision"]);

    let too_big = "x".repeat(super::exec::MAX_STDIN_BYTES + 1);
    let rej = super::exec::run(&ctx, &mut journal, 1, "1.2.1", &json!({"command": cmd, "stdin": too_big}), &mut crate::transport::NoopRunObserver, None, &limits).unwrap();
    assert_eq!(rej["code"], "INVALID_ARGUMENT", "{rej}");
}

#[test]
fn exec_timeout_kills_descendant_process_tree() {
    let root = tempfile::tempdir().unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();
    let cmd = if cfg!(windows) { "cmd /c ping -n 20 127.0.0.1 > nul" } else { "sh -c 'sleep 20'" };
    let started = std::time::Instant::now();
    let res = super::exec::run(&ctx, &mut journal, 1, "1.1.1", &json!({"command": cmd, "timeout_seconds": 1}), &mut crate::transport::NoopRunObserver, None, &crate::config::RuntimeLimits::default()).unwrap();
    assert_eq!(res["code"], "EXEC_TIMEOUT", "{res}");
    assert_eq!(res["timed_out"], true, "{res}");
    assert!(started.elapsed().as_secs_f32() < 5.0, "elapsed={:?}", started.elapsed());
}

#[test]
fn atomic_multi_file_edit_preflight_and_arbitrary_event_rollback() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("a.txt"), "a=1\n").unwrap();
    fs::write(root.path().join("b.txt"), "b=1\n").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness/sessions/tx")).unwrap();
    let start_rev = super::validation::save_workspace(&ctx, &journal).unwrap();
    journal.append(1, "user", json!({"text":"tx","workspace_revision_at_start":start_rev})).unwrap();

    // Preflight failure on second file must leave first file untouched on disk.
    let fail = compact::modify(&ctx, &mut journal, 1, "1.1.1", "edit", &json!({
        "files": [
            {"path": "a.txt", "changes": [{"old_text": "a=1", "new_text": "a=2"}]},
            {"path": "b.txt", "changes": [{"old_text": "missing", "new_text": "b=2"}]}
        ]
    })).unwrap();
    assert_eq!(fail["code"], "TEXT_NOT_FOUND", "{fail}");
    assert_eq!(fail["failed_path"], "b.txt");
    assert_eq!(fail["failed_index"], 1);
    assert_eq!(fs::read_to_string(root.path().join("a.txt")).unwrap(), "a=1\n");

    // Atomic 3-file changeset succeeds and commits all files together.
    let ok = compact::modify(&ctx, &mut journal, 1, "1.2.1", "edit", &json!({
        "files": [
            {"path": "a.txt", "changes": [{"old_text": "a=1", "new_text": "a=2"}]},
            {"path": "b.txt", "changes": [{"old_text": "b=1", "new_text": "b=2"}]},
            {"path": "c.txt", "content": "c=1\n"}
        ]
    })).unwrap();
    assert_eq!(ok["status"], "ok", "{ok}");
    let tx_seq = journal.events.iter().rev().find(|e| e.kind == "changeset_receipt").unwrap().seq;
    let presented = compact::present("edit", &ok, None).as_str().unwrap().to_owned();
    assert!(presented.starts_with("Edited 3 files (tx 1.2.1):"), "{presented}");
    assert_eq!(fs::read_to_string(root.path().join("c.txt")).unwrap(), "c=1\n");

    // Follow-up single edit on a.txt, then rollback specifically to before that edit_receipt.
    let e2 = compact::modify(&ctx, &mut journal, 1, "1.3.1", "edit", &json!({
        "path": "a.txt", "changes": [{"old_text": "a=2", "new_text": "a=3"}]
    })).unwrap();
    assert_eq!(e2["status"], "ok", "{e2}");
    let edit_a3_seq = journal.events.iter().rev().find(|e| e.kind == "edit_receipt").unwrap().seq;
    assert_eq!(fs::read_to_string(root.path().join("a.txt")).unwrap(), "a=3\n");

    let rb_edit = super::rollback::run(&ctx, &mut journal, 1, "1.4.1", &json!({"to_event": edit_a3_seq})).unwrap();
    assert_eq!(rb_edit["status"], "ok", "{rb_edit}");
    assert_eq!(fs::read_to_string(root.path().join("a.txt")).unwrap(), "a=2\n");
    assert_eq!(fs::read_to_string(root.path().join("b.txt")).unwrap(), "b=2\n");
    assert!(root.path().join("c.txt").exists());

    // Rollback to before the entire changeset_receipt atomically reverts all 3 files.
    let rb_tx = super::rollback::run(&ctx, &mut journal, 1, "1.5.1", &json!({"to_event": tx_seq})).unwrap();
    assert_eq!(rb_tx["status"], "ok", "{rb_tx}");
    assert_eq!(fs::read_to_string(root.path().join("a.txt")).unwrap(), "a=1\n");
    assert_eq!(fs::read_to_string(root.path().join("b.txt")).unwrap(), "b=1\n");
    assert!(!root.path().join("c.txt").exists());
}

#[test]
fn rollback_to_an_event_recorded_by_an_earlier_run_restores_that_checkpoint() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("a.txt"), "a=1\n").unwrap();
    fs::write(root.path().join("b.txt"), "b=1\n").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness/sessions/tx")).unwrap();
    let start = super::validation::save_workspace(&ctx, &journal).unwrap();
    journal.append(1, "user", json!({"text":"run one","workspace_revision_at_start":start})).unwrap();
    let first = compact::modify(&ctx, &mut journal, 1, "1.1.1", "edit", &json!({
        "files": [
            {"path": "a.txt", "changes": [{"old_text": "a=1", "new_text": "a=2"}]},
            {"path": "b.txt", "changes": [{"old_text": "b=1", "new_text": "b=2"}]}
        ]
    })).unwrap();
    assert_eq!(first["status"], "ok", "{first}");
    let step_one = super::validation::save_workspace(&ctx, &journal).unwrap();
    journal.append(1, "validation_receipt", json!({
        "passed": true, "workspace_changed_during_check": false, "workspace_revision": step_one
    })).unwrap();
    let step_one_seq = journal.events.iter().rev().find(|e| e.kind == "validation_receipt").unwrap().seq;

    let second_start = super::validation::save_workspace(&ctx, &journal).unwrap();
    journal.append(2, "user", json!({"text":"run two","workspace_revision_at_start":second_start})).unwrap();
    let second = compact::modify(&ctx, &mut journal, 2, "2.1.1", "edit", &json!({
        "path": "b.txt", "changes": [{"old_text": "b=2", "new_text": "b=3"}]
    })).unwrap();
    assert_eq!(second["status"], "ok", "{second}");

    // A new run can name a receipt from run one and get that old checkpoint back.
    let back = super::rollback::run(&ctx, &mut journal, 3, "3.1.1", &json!({"to_event": step_one_seq})).unwrap();
    assert_eq!(back["status"], "ok", "{back}");
    assert_eq!(fs::read_to_string(root.path().join("a.txt")).unwrap(), "a=2\n");
    assert_eq!(fs::read_to_string(root.path().join("b.txt")).unwrap(), "b=2\n");
}

#[test]
fn merge_lock_waits_for_a_short_concurrent_holder_and_reports_busy() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join(".sourceharness/workspace.lock");
    let holder = super::merge::lock_workspace(&path, std::time::Duration::from_secs(2)).unwrap();
    let busy = super::merge::lock_workspace(&path, std::time::Duration::from_millis(80));
    assert!(busy.as_ref().err().is_some_and(|e| e.contains("MERGE_BUSY")), "{busy:?}");
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(150));
        drop(holder);
    });
    let started = std::time::Instant::now();
    let taken = super::merge::lock_workspace(&path, std::time::Duration::from_secs(3)).unwrap();
    assert!(started.elapsed() >= std::time::Duration::from_millis(100), "{:?}", started.elapsed());
    drop(taken);
    release.join().unwrap();
}

#[test]
fn multi_worker_concurrent_merge_write_skew_and_text_conflict() {
    let main_tmp = tempfile::tempdir().unwrap();
    let main_root = main_tmp.path();
    fs::write(main_root.join("api.txt"), "sig=v1\n").unwrap();
    fs::write(main_root.join("service_a.txt"), "a_uses=v1\n").unwrap();

    // External semantic checker outside workspace: every *_uses=vX file must match sig=vX in api.txt.
    let ext = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    let checks = {
        let script = ext.path().join("check_sig.cmd");
        fs::write(&script, concat!(
            "@echo off\r\n",
            "setlocal enabledelayedexpansion\r\n",
            "for /f \"tokens=2 delims==\" %%v in (api.txt) do set SIG=%%v\r\n",
            "for %%f in (service_*.txt) do (\r\n",
            "  findstr /C:\"uses=!SIG!\" \"%%f\" >nul || (echo mismatch in %%f expected !SIG! 1>&2 & exit /b 1)\r\n",
            ")\r\n",
            "echo ok\r\n",
        )).unwrap();
        let mut map = std::collections::BTreeMap::new();
        map.insert("sig".to_owned(), super::validation::Validation {
            program: std::path::PathBuf::from(std::env::var("COMSPEC").unwrap_or_else(|_| "C:\\Windows\\System32\\cmd.exe".to_owned())),
            args: vec!["/C".to_owned(), script.to_string_lossy().into_owned()],
            description: "Signature consistency check".to_owned(),
            artifacts: vec![], inputs: vec![], env: Default::default(), timeout_seconds: Some(15),
        });
        super::Commands(map)
    };
    #[cfg(not(windows))]
    let checks = {
        use std::os::unix::fs::PermissionsExt;
        let script = ext.path().join("check_sig.sh");
        fs::write(&script, concat!(
            "#!/bin/sh\n",
            "sig=$(cut -d= -f2 api.txt)\n",
            "for f in service_*.txt; do\n",
            "  grep -q \"uses=$sig\" \"$f\" || { echo \"mismatch in $f expected $sig\" >&2; exit 1; }\n",
            "done\n",
            "echo ok\n",
        )).unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let mut map = std::collections::BTreeMap::new();
        map.insert("sig".to_owned(), super::validation::Validation {
            program: script, args: vec![], description: "Signature consistency check".to_owned(),
            artifacts: vec![], inputs: vec![], env: Default::default(), timeout_seconds: Some(15),
        });
        super::Commands(map)
    };

    let work_tmp = tempfile::tempdir().unwrap();
    let w1 = work_tmp.path().join("w1");
    let w2 = work_tmp.path().join("w2");
    let w3 = work_tmp.path().join("w3");
    super::spawn_worker(main_root, "w1", &w1).unwrap();
    super::spawn_worker(main_root, "w2", &w2).unwrap();
    super::spawn_worker(main_root, "w3", &w3).unwrap();

    // Verify independent concurrent Sessions can be opened simultaneously across workers.
    {
        let _s1 = super::Session::open(&w1, "s1", super::Options::default()).unwrap();
        let _s2 = super::Session::open(&w2, "s2", super::Options::default()).unwrap();
    }

    // Worker 1 upgrades api.txt + service_a.txt to v2 and merges cleanly.
    fs::write(w1.join("api.txt"), "sig=v2\n").unwrap();
    fs::write(w1.join("service_a.txt"), "a_uses=v2\n").unwrap();
    let m1 = super::merge_worker(main_root, &w1, &checks, None).unwrap();
    assert_eq!(m1.status, "ok", "{m1:?}");
    assert_eq!(fs::read_to_string(main_root.join("api.txt")).unwrap(), "sig=v2\n");

    // Worker 2 (from base v1) creates service_b.txt using OLD v1 signature:
    // zero file overlap -> text merge has 0 conflicts, MUST be blocked by semantic validate gate!
    fs::write(w2.join("service_b.txt"), "b_uses=v1\n").unwrap();
    let m2_fail = super::merge_worker(main_root, &w2, &checks, None).unwrap();
    assert_eq!(m2_fail.status, "validation_failed", "{m2_fail:?}");
    assert_eq!(m2_fail.code.as_deref(), Some("MERGE_VALIDATION_FAILED"));
    assert!(m2_fail.head_changed_paths.contains(&"api.txt".to_owned()));
    assert!(m2_fail.worker_changed_paths.contains(&"service_b.txt".to_owned()));
    assert!(!main_root.join("service_b.txt").exists(), "Mainline must stay untouched on failed merge");

    // Worker 2 adapts to v2 and merges cleanly.
    fs::write(w2.join("service_b.txt"), "b_uses=v2\n").unwrap();
    let m2_ok = super::merge_worker(main_root, &w2, &checks, None).unwrap();
    assert_eq!(m2_ok.status, "ok", "{m2_ok:?}");
    assert_eq!(fs::read_to_string(main_root.join("service_b.txt")).unwrap(), "b_uses=v2\n");

    // Worker 3 (from base v1) edits api.txt incompatibly -> MERGE_CONFLICT, mainline untouched.
    fs::write(w3.join("api.txt"), "sig=v3\n").unwrap();
    let m3 = super::merge_worker(main_root, &w3, &checks, None).unwrap();
    assert_eq!(m3.status, "conflict", "{m3:?}");
    assert_eq!(m3.code.as_deref(), Some("MERGE_CONFLICT"));
    assert_eq!(m3.conflicts, vec!["api.txt"]);
    assert_eq!(fs::read_to_string(main_root.join("api.txt")).unwrap(), "sig=v2\n");
}

#[test]
fn worker_rebase_pulls_mainline_and_blocks_conflicts() {
    let main_tmp = tempfile::tempdir().unwrap();
    let main_root = main_tmp.path();
    fs::write(main_root.join("api.txt"), "sig=v1\n").unwrap();
    fs::write(main_root.join("service_a.txt"), "a_uses=v1\n").unwrap();
    fs::write(main_root.join("service_b.txt"), "b_uses=v1\n").unwrap();

    let work_tmp = tempfile::tempdir().unwrap();
    let w2 = work_tmp.path().join("w2");
    let w3 = work_tmp.path().join("w3");
    super::spawn_worker(main_root, "w2", &w2).unwrap();
    super::spawn_worker(main_root, "w3", &w3).unwrap();

    // Mainline advances api.txt and service_a.txt.
    fs::write(main_root.join("api.txt"), "sig=v2\n").unwrap();
    fs::write(main_root.join("service_a.txt"), "a_uses=v2\n").unwrap();

    // Worker w2 edits disjoint service_b.txt, then rebases to pull mainline's new api.txt.
    fs::write(w2.join("service_b.txt"), "b_uses=v1_pending\n").unwrap();
    let rb = super::rebase_worker(main_root, &w2).unwrap();
    assert_eq!(rb.status, "ok", "{rb:?}");
    assert_eq!(rb.head_changed_paths, vec!["api.txt", "service_a.txt"]);
    assert_eq!(rb.updated_paths, vec!["api.txt", "service_a.txt"]);
    assert_eq!(fs::read_to_string(w2.join("api.txt")).unwrap(), "sig=v2\n");
    assert_eq!(fs::read_to_string(w2.join("service_a.txt")).unwrap(), "a_uses=v2\n");
    assert_eq!(fs::read_to_string(w2.join("service_b.txt")).unwrap(), "b_uses=v1_pending\n");

    let info: super::WorkerInfo = serde_json::from_slice(&fs::read(w2.join(".sourceharness/worker.json")).unwrap()).unwrap();
    assert_eq!(Some(info.base_revision), rb.new_base_revision);

    // Worker w2 adapts service_b.txt and merges cleanly against the updated base_revision.
    fs::write(w2.join("service_b.txt"), "b_uses=v2\n").unwrap();
    let m2 = super::merge_worker(main_root, &w2, &super::Commands::default(), None).unwrap();
    assert_eq!(m2.status, "ok", "{m2:?}");
    assert_eq!(fs::read_to_string(main_root.join("service_b.txt")).unwrap(), "b_uses=v2\n");

    // Worker w3 edits api.txt incompatibly -> rebase rejects with REBASE_CONFLICT and leaves w3 untouched.
    fs::write(w3.join("api.txt"), "sig=v3\n").unwrap();
    let rb_conflict = super::rebase_worker(main_root, &w3).unwrap();
    assert_eq!(rb_conflict.status, "conflict", "{rb_conflict:?}");
    assert_eq!(rb_conflict.code.as_deref(), Some("REBASE_CONFLICT"));
    assert_eq!(rb_conflict.conflicts, vec!["api.txt"]);
    assert_eq!(fs::read_to_string(w3.join("api.txt")).unwrap(), "sig=v3\n");
}

#[test]
fn a_failed_append_rolls_back_the_journal_tail() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("sessions/acceptance");
    let mut journal = Journal::open(&root).unwrap();
    journal.append(1, "user", json!({"text": "one"})).unwrap();
    super::journal::FAIL_NEXT_APPEND.lock().unwrap().replace(super::journal::db_path(&root));
    assert!(journal.append(1, "user", json!({"text": "two"})).is_err());
    assert_eq!(journal.events.len(), 1);
    journal.append(1, "user", json!({"text": "three"})).unwrap();
    drop(journal);
    let (events, _) = super::journal::read_events(&root).unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[1].data["text"], "three");
}

#[test]
fn atomic_writes_replace_content_without_leaving_temporary_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("note.txt");
    super::write_atomic(&path, b"one\n").unwrap();
    super::write_atomic(&path, b"two\n").unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"two\n");
    let names: Vec<String> = fs::read_dir(dir.path()).unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned()).collect();
    assert_eq!(names, vec!["note.txt".to_owned()]);
}

#[test]
fn head_tail_truncation_preserves_head_and_tail_within_budget_and_utf8() {
    let short = "hello\nworld\n";
    let (same, clipped) = crate::budget::truncate_head_tail_utf8(short, 2048, 512);
    assert!(!clipped);
    assert_eq!(same, short);

    let mut body = String::from("HEADER_START\n");
    for i in 0..200 {
        body.push_str(&format!("middle line {i:03} 中文字段 padding_text_here\n"));
    }
    body.push_str("FINAL_ERROR: assertion failed at line 999\n");
    let (preview, clipped) = crate::budget::truncate_head_tail_utf8(&body, 2048, 512);
    assert!(clipped);
    assert!(preview.len() <= 2048, "preview len {} exceeded 2048", preview.len());
    assert!(preview.contains("HEADER_START"), "{preview}");
    assert!(preview.contains("... [omitted "), "{preview}");
    assert!(preview.contains("FINAL_ERROR: assertion failed at line 999"), "{preview}");

    let (tiny, clipped) = crate::budget::truncate_head_tail_utf8("汉字测试".repeat(20).as_str(), 16, 8);
    assert!(clipped);
    assert!(tiny.len() <= 16);
}

#[test]
fn folded_read_attaches_remaining_symbol_outline_and_compact_presents_it() {
    let root = tempfile::tempdir().unwrap();
    let mut src = String::from("pub fn first_fn() {\n");
    for i in 0..1200 {
        src.push_str(&format!("    let _x_{i} = {i}; // padding comment to force folding across page boundary\n"));
    }
    src.push_str("}\n\npub(crate) struct HiddenState {\n    pub count: usize,\n}\n\nimpl HiddenState {\n    pub fn tail_helper(&self) -> usize { self.count }\n}\n");
    fs::write(root.path().join("big.rs"), &src).unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();

    let full = read(&ctx, &mut journal, 1, &json!({"path": "big.rs"})).unwrap();
    assert_eq!(full["delivery"], "folded");
    assert!(json_byte_len(&full) <= crate::budget::MAX_RESPONSE_BYTES);
    let outline = full["outline"].as_array().expect("expected outline array");
    let joined = outline.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
    assert!(joined.contains("pub(crate) struct HiddenState"), "{joined}");
    assert!(joined.contains("pub fn tail_helper"), "{joined}");
    assert!(!joined.contains("pub fn first_fn"), "visible head symbol should not be duplicated: {joined}");

    let rendered = compact::present("read", &full, None).as_str().unwrap().to_owned();
    assert!(rendered.len() <= crate::budget::MAX_RESPONSE_BYTES);
    assert!(rendered.contains("Outline (remaining symbols):"), "{rendered}");
    assert!(rendered.contains("HiddenState"), "{rendered}");

    // Narrow range read must not attach outline.
    let narrow = read(&ctx, &mut journal, 1, &json!({"path": "big.rs", "start_line": 1, "line_count": 5})).unwrap();
    assert!(narrow.get("outline").is_none(), "{narrow}");
}

#[test]
fn search_truncates_long_lines_and_reports_per_file_distribution_without_starvation() {
    let root = tempfile::tempdir().unwrap();
    let mut noisy = String::new();
    for i in 0..35 {
        noisy.push_str(&format!("needle_{i} {}\n", "x".repeat(700)));
    }
    fs::write(root.path().join("a_noisy.txt"), &noisy).unwrap();
    fs::write(root.path().join("z_target.txt"), "needle_important_hit\n").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();

    let res = compact::read(&ctx, &mut journal, 1, &json!({"path": ".", "pattern": "needle_"})).unwrap();
    assert_eq!(res["total_matches"], 36);
    assert_eq!(res["files_matched"], 2);
    let content = res["content"].as_str().unwrap();
    assert!(content.contains("Files: a_noisy.txt (35), z_target.txt (1)"), "{content}");
    assert!(content.contains("z_target.txt:1\tneedle_important_hit"), "{content}");
    assert!(content.contains("..."), "expected long hit line truncation: {content}");
}

#[test]
fn definitions_omit_validate_when_no_checks_are_configured_and_reflect_runtime_limits() {
    let default_limits = crate::config::RuntimeLimits::default();
    let without = compact::definitions(false, &default_limits);
    let names_without: Vec<&str> = without.iter().filter_map(|t| t["name"].as_str()).collect();
    assert!(!names_without.contains(&"validate"), "{names_without:?}");
    assert!(names_without.contains(&"exec"));
    assert!(names_without.contains(&"read"));

    let exec_schema = without.iter().find(|t| t["name"] == "exec").unwrap();
    let timeout_prop = &exec_schema["parameters"]["properties"]["timeout_seconds"];
    assert_eq!(timeout_prop["default"], default_limits.exec_default_timeout_seconds);
    assert_eq!(timeout_prop["maximum"], default_limits.exec_max_timeout_seconds);

    let custom_limits = crate::config::RuntimeLimits {
        exec_default_timeout_seconds: 90,
        exec_max_timeout_seconds: 45,
        ..default_limits
    };
    let with = compact::definitions(true, &custom_limits);
    let names_with: Vec<&str> = with.iter().filter_map(|t| t["name"].as_str()).collect();
    assert!(names_with.contains(&"validate"), "{names_with:?}");
    let custom_exec = with.iter().find(|t| t["name"] == "exec").unwrap();
    assert_eq!(custom_exec["parameters"]["properties"]["timeout_seconds"]["maximum"], 45);
    assert_eq!(custom_exec["parameters"]["properties"]["timeout_seconds"]["default"], 45);
}

#[test]
fn exec_search_no_match_is_ok_and_errors_still_fail() {
    let root = tempfile::tempdir().unwrap();
    #[cfg(windows)]
    let script_path = {
        let p = root.path().join("grep.cmd");
        fs::write(
            &p,
            "@echo off\r\nif \"%1\"==\"-c\" (\r\n  echo 0\r\n  exit /b 1\r\n)\r\nif \"%1\"==\"--bad-regex\" (\r\n  echo grep: invalid regex 1>&2\r\n  exit /b 2\r\n)\r\nif \"%1\"==\"--err1\" (\r\n  echo grep: permission denied 1>&2\r\n  exit /b 1\r\n)\r\nexit /b 1\r\n",
        )
        .unwrap();
        "./grep.cmd"
    };
    #[cfg(not(windows))]
    let script_path = {
        use std::os::unix::fs::PermissionsExt;
        let p = root.path().join("grep");
        fs::write(
            &p,
            "#!/bin/sh\nif [ \"$1\" = \"-c\" ]; then\n  echo 0\n  exit 1\nfi\nif [ \"$1\" = \"--bad-regex\" ]; then\n  echo 'grep: invalid regex' >&2\n  exit 2\nfi\nif [ \"$1\" = \"--err1\" ]; then\n  echo 'grep: permission denied' >&2\n  exit 1\nfi\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        "./grep"
    };
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness/sessions/grep")).unwrap();
    let limits = crate::config::RuntimeLimits::default();

    // Plain no-match: exit 1 with empty stderr -> status ok, clear preview, not loop-guarded.
    let args_nomatch = json!({"command": format!("{script_path} needle file.txt")});
    let res_nomatch = super::exec::run(
        &ctx, &mut journal, 1, "1.1.1", &args_nomatch,
        &mut crate::transport::NoopRunObserver, None, &limits,
    ).unwrap();
    assert_eq!(res_nomatch["status"], "ok", "{res_nomatch}");
    assert_eq!(res_nomatch["exit_code"], 1, "{res_nomatch}");
    assert!(res_nomatch["code"].is_null(), "{res_nomatch}");
    assert_eq!(res_nomatch["preview"], "No matches (exit 1).");
    assert_eq!(compact::present("exec", &res_nomatch, None), "No matches (exit 1).");
    assert!(!super::guard::compact_candidate("exec", &args_nomatch, &res_nomatch));

    // `grep -c` no-match: preserves stdout ("0") with status ok.
    let args_count = json!({"command": format!("{script_path} -c needle file.txt")});
    let res_count = super::exec::run(
        &ctx, &mut journal, 1, "1.2.1", &args_count,
        &mut crate::transport::NoopRunObserver, None, &limits,
    ).unwrap();
    assert_eq!(res_count["status"], "ok", "{res_count}");
    assert_eq!(res_count["exit_code"], 1, "{res_count}");
    assert_eq!(res_count["preview"].as_str().unwrap().trim(), "0");
    assert!(!super::guard::compact_candidate("exec", &args_count, &res_count));

    // Real regex error (exit 2 + stderr): still EXEC_FAILED and loop-guard eligible.
    let args_bad = json!({"command": format!("{script_path} --bad-regex")});
    let res_bad = super::exec::run(
        &ctx, &mut journal, 1, "1.3.1", &args_bad,
        &mut crate::transport::NoopRunObserver, None, &limits,
    ).unwrap();
    assert_eq!(res_bad["status"], "error", "{res_bad}");
    assert_eq!(res_bad["code"], "EXEC_FAILED", "{res_bad}");
    assert_eq!(res_bad["exit_code"], 2, "{res_bad}");
    assert!(super::guard::compact_candidate("exec", &args_bad, &res_bad));

    // Exit 1 with non-empty stderr: still EXEC_FAILED.
    let args_err1 = json!({"command": format!("{script_path} --err1")});
    let res_err1 = super::exec::run(
        &ctx, &mut journal, 1, "1.4.1", &args_err1,
        &mut crate::transport::NoopRunObserver, None, &limits,
    ).unwrap();
    assert_eq!(res_err1["status"], "error", "{res_err1}");
    assert_eq!(res_err1["code"], "EXEC_FAILED", "{res_err1}");
    assert_eq!(res_err1["exit_code"], 1, "{res_err1}");
}

/// Per-stage exits are only observable through the synchronous `mini_shell`
/// backend, and `exec` only routes shell commands there on Windows; the POSIX
/// path runs `sh`, which cannot report them (`pipeline_stage_failures` is empty
/// there by contract).
#[cfg(windows)]
#[test]
fn exec_receipt_surfaces_masked_pipeline_stage_failure() {
    let root = tempfile::tempdir().unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness/sessions/pipe")).unwrap();
    let limits = crate::config::RuntimeLimits::default();
    // Builtins only, so the test runs on every platform without a real suite.
    let args = json!({"command": "false | echo tail && echo DONE"});
    let res = super::exec::run(
        &ctx, &mut journal, 1, "1.1.1", &args,
        &mut crate::transport::NoopRunObserver, None, &limits,
    ).unwrap();
    // POSIX semantics stay intact: status ok, exit 0, `&& echo DONE` ran.
    assert_eq!(res["status"], "ok", "{res}");
    assert_eq!(res["exit_code"], 0, "{res}");
    let stages = res["pipeline_stage_failures"].as_array().unwrap();
    assert_eq!(stages.len(), 1, "{res}");
    assert_eq!(stages[0]["command"], "false");
    assert_eq!(stages[0]["exit_code"], 1);
    let preview = res["preview"].as_str().unwrap();
    assert!(preview.starts_with("warning: a pipeline stage failed while the final exit code was 0"), "{preview}");
    assert!(preview.contains("DONE"), "{preview}");
    // Informational only: an ok receipt is not a loop-guard failure candidate.
    assert!(!super::guard::compact_candidate("exec", &args, &res));
}

#[test]
fn exec_suite_pipe_is_rejected_before_any_intent_or_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness/sessions/suite")).unwrap();
    let limits = crate::config::RuntimeLimits::default();
    let args = json!({"command": "cargo test --workspace 2>&1 | tail -35"});
    let res = super::exec::run(
        &ctx, &mut journal, 1, "1.1.1", &args,
        &mut crate::transport::NoopRunObserver, None, &limits,
    ).unwrap();
    assert_eq!(res["code"], "EXEC_SUITE_PIPE", "{res}");
    assert!(res["reason"].as_str().unwrap().contains("allow_suite_pipe=true"), "{res}");
    assert!(!journal.events.iter().any(|e| e.kind == "exec_intent" || e.kind == "exec_receipt"),
        "the rejection must precede any disk work");
}

#[test]
fn session_instructions_include_static_workspace_root() {
    let root = tempfile::tempdir().unwrap();
    let session = Session::open(root.path(), "ws-root", Options::default()).unwrap();
    let first = session.instructions();
    let second = session.instructions();
    assert_eq!(first, second);
    let defs_first = session.tool_definitions();
    let defs_second = session.tool_definitions();
    assert_eq!(defs_first, defs_second);
    let canonical = crate::workspace::canonicalize_clean(root.path()).unwrap();
    assert!(
        first.contains(&format!("Workspace root (already cwd): {}.", canonical.display())),
        "instructions missing workspace root: {first}"
    );
    drop(session);
    let reopened = Session::open(root.path(), "ws-root", Options::default()).unwrap();
    assert_eq!(reopened.instructions(), first);
    assert_eq!(reopened.tool_definitions(), defs_first);
}

#[test]
fn model_facing_tools_remain_permissive_to_unknown_arguments() {
    let limits = crate::config::RuntimeLimits::default();
    let defs = compact::definitions(true, &limits);
    for def in &defs {
        assert_eq!(
            def["parameters"]["additionalProperties"],
            json!(true),
            "tool schema must keep additionalProperties=true: {}",
            def["name"]
        );
    }
    assert_eq!(
        crate::skills::SkillRegistry::tool_definition()["parameters"]["additionalProperties"],
        json!(true),
        "skill tool schema must keep additionalProperties=true"
    );

    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("demo.txt"), "hello\n").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness/sessions/perm")).unwrap();

    for read_args in [
        json!({"path": "demo.txt", "_unknown_extra": true}),
        json!({"path": "demo.txt", "pattern": "hello", "_unknown_extra": 99}),
        json!({"paths": ["demo.txt"], "_unknown_extra": "ignored"}),
        json!({"history": true, "_unknown_extra": 1}),
    ] {
        let read_res = compact::read(&ctx, &mut journal, 1, &read_args).unwrap();
        assert_eq!(read_res["status"], "ok", "args={read_args} res={read_res}");
    }

    let edit_res = compact::modify(
        &ctx,
        &mut journal,
        1,
        "1.1.1",
        "edit",
        &json!({
            "path": "demo.txt",
            "changes": [{"old_text": "hello", "new_text": "world", "_extra": 1}],
            "_unknown_extra": "ignored"
        }),
    )
    .unwrap();
    assert_eq!(edit_res["status"], "ok", "{edit_res}");

    let write_res = compact::modify(
        &ctx,
        &mut journal,
        1,
        "1.2.1",
        "write",
        &json!({"path": "new.txt", "content": "ok\n", "_unknown_extra": [1, 2]}),
    )
    .unwrap();
    assert_eq!(write_res["status"], "ok", "{write_res}");

    let exec_res = super::exec::run(
        &ctx,
        &mut journal,
        1,
        "1.3.1",
        &json!({"command": "echo hi", "_unknown_extra": "ok"}),
        &mut crate::transport::NoopRunObserver,
        None,
        &limits,
    )
    .unwrap();
    assert_eq!(exec_res["status"], "ok", "{exec_res}");

    let rb_res = super::rollback::run(
        &ctx,
        &mut journal,
        1,
        "1.4.1",
        &json!({"dry_run": true, "_unknown_extra": 42}),
    )
    .unwrap();
    assert_ne!(rb_res["code"], "INVALID_ARGUMENT", "{rb_res}");

    let val_res = compact::validate(
        &ctx,
        &mut journal,
        1,
        "1.5.1",
        &super::Commands::default(),
        &json!({"_unknown_extra": "ok"}),
    )
    .unwrap();
    assert_eq!(val_res["code"], "NO_CHECKS", "{val_res}");
}

#[test]
fn read_search_hints_regex_when_literal_pattern_looks_like_regex() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("sample.rs"), "fn alpha() {}
fn beta() {}
").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness/sessions/re")).unwrap();

    let res = compact::read(&ctx, &mut journal, 1, &json!({"path": "sample.rs", "pattern": "alpha|beta"})).unwrap();
    let content = res["content"].as_str().unwrap();
    assert!(content.contains("pass regex=true"), "{content}");

    let plain = compact::read(&ctx, &mut journal, 1, &json!({"path": "sample.rs", "pattern": "gamma"})).unwrap();
    let plain_content = plain["content"].as_str().unwrap();
    assert!(!plain_content.contains("pass regex=true"), "{plain_content}");
}

#[test]
fn exec_cancel_flag_aborts_and_records_cancelled_receipt() {
    let root = tempfile::tempdir().unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness/sessions/cancel")).unwrap();
    let cmd = if cfg!(windows) { "ping -n 20 127.0.0.1 > nul" } else { "sleep 20" };
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let trigger = cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(120));
        trigger.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    let res = super::exec::run(
        &ctx,
        &mut journal,
        1,
        "1.1.1",
        &json!({"command": cmd, "timeout_seconds": 10}),
        &mut crate::transport::NoopRunObserver,
        Some(cancel.as_ref()),
        &crate::config::RuntimeLimits::default(),
    )
    .unwrap();
    assert_eq!(res["status"], "error", "{res}");
    assert_eq!(res["code"], "EXEC_CANCELLED", "{res}");
    assert_eq!(res["timed_out"], false, "{res}");
}

#[test]
fn replay_filter_keeps_reasoning_summaries_and_drops_only_empty_items() {
    let plaintext = json!({
        "id": "rs_1", "type": "reasoning", "status": "completed",
        "summary": [{"type": "summary_text", "text": "long chain of thought"}]
    });
    let empty_enc = json!({
        "id": "rs_2", "type": "reasoning", "encrypted_content": "",
        "summary": []
    });
    let encrypted = json!({
        "id": "rs_3", "type": "reasoning", "encrypted_content": "gAAAAA_opaque_token",
        "summary": []
    });
    let call = json!({"type": "function_call", "call_id": "c1", "name": "read", "arguments": "{}"});
    let msg = json!({"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "ok"}]});

    // A gateway that does not return encrypted tokens still gives the model its
    // prior checkpoint back through the summary; dropping it loses the plan.
    assert!(super::should_replay_output_item(&plaintext));
    assert!(!super::should_replay_output_item(&empty_enc));
    assert!(super::should_replay_output_item(&encrypted));
    assert!(super::should_replay_output_item(&call));
    assert!(super::should_replay_output_item(&msg));

    // Verify checkpoint replay keeps summary reasoning while dropping empty items.
    let root = tempfile::tempdir().unwrap();
    let mut session = Session::open(root.path(), "reason-replay", Options::default()).unwrap();
    let ws = super::validation::save_workspace(&session.ctx, &session.journal).unwrap();
    session.journal.append(1, "user", json!({
        "text": "hello", "profile": {}, "workspace_revision_at_start": ws
    })).unwrap();
    let out_blob = session.journal.store_json(&json!([plaintext, encrypted, msg])).unwrap();
    session.journal.append(1, "model_response", json!({
        "request": 1, "round": 1, "output": out_blob, "raw_response": out_blob,
        "response_id": "resp_1", "usage": null, "elapsed_ms": 10, "final_text": "ok"
    })).unwrap();

    let cp = session.checkpoint().unwrap();
    assert_eq!(cp.input.len(), 4, "expected user + summary reasoning + encrypted reasoning + message: {:?}", cp.input);
    assert_eq!(cp.input[1]["id"], "rs_1");
    assert_eq!(cp.input[2]["id"], "rs_3");
    assert_eq!(cp.input[3]["type"], "message");
}

#[test]
fn read_returns_lossy_text_for_non_utf8_logs_instead_of_failing_the_file() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("mixed.log"), [b"ok\n".as_slice(), &[0xff, 0xfe], b"\nafter\n"].concat()).unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness/sessions/work")).unwrap();
    let result = read(&ctx, &mut journal, 1, &json!({"path": "mixed.log"})).unwrap();
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(result["encoding"], "utf-8-lossy", "{result}");
    assert!(result["replacement_chars"].as_u64().unwrap() >= 1);
    assert!(result["content"].as_str().unwrap().contains("ok"));
    assert!(result["content"].as_str().unwrap().contains("after"));
}

#[test]
fn read_accepts_an_absolute_file_outside_the_workspace() {
    let root = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    let path = external.path().join("history.log");
    fs::write(&path, "external evidence\n").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness/sessions/work")).unwrap();
    let result = read(&ctx, &mut journal, 1, &json!({"path": path.to_string_lossy()})).unwrap();
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(result["source"]["kind"], "external", "{result}");
    assert!(result["content"].as_str().unwrap().contains("external evidence"));
}

#[test]
fn read_only_exec_skips_workspace_snapshots_and_reports_no_change() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("a.txt"), "alpha\nbeta\n").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness/sessions/work")).unwrap();
    let result = super::exec::run(
        &ctx, &mut journal, 1, "1.1.1", &json!({"command": "sed -n 1p a.txt"}),
        &mut crate::transport::NoopRunObserver, None, &crate::config::RuntimeLimits::default(),
    ).unwrap();
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(result["read_only"], true, "{result}");
    assert_eq!(result["before_workspace_revision"], "", "{result}");
    assert_eq!(result["workspace_revision"], "", "{result}");
    assert_eq!(result["changed"], json!([]), "{result}");
}

/// Excel/WPS scatter `~$<name>` lock files beside an open workbook; they hold a
/// live process handle, not user content. Change tracking, checkpoints, and
/// rollback must ignore them while still reporting the real document.
#[test]
fn exec_receipt_does_not_report_transient_office_lock_files() {
    let root = tempfile::tempdir().unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness/sessions/work")).unwrap();
    let command = "echo ok > report.xlsx && echo lock > '~$report.xlsx'";
    let result = super::exec::run(
        &ctx, &mut journal, 1, "1.1.1", &json!({"command": command}),
        &mut crate::transport::NoopRunObserver, None, &crate::config::RuntimeLimits::default(),
    ).unwrap();
    assert_eq!(result["status"], "ok", "{result}");
    assert!(root.path().join("report.xlsx").is_file(), "the command must write the document");
    assert!(root.path().join("~$report.xlsx").is_file(), "the command must write the lock file");
    assert_eq!(result["changed"], json!(["report.xlsx"]), "{result}");
}

#[test]
fn exec_rejects_recursive_scan_of_an_ignored_build_directory() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("out")).unwrap();
    fs::write(root.path().join("out/big.bin"), "junk").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness/sessions/work")).unwrap();
    let result = super::exec::run(
        &ctx, &mut journal, 1, "1.1.1", &json!({"command": "du -sh out"}),
        &mut crate::transport::NoopRunObserver, None, &crate::config::RuntimeLimits::default(),
    ).unwrap();
    assert_eq!(result["code"], "EXEC_IGNORED_DIRECTORY", "{result}");
    assert_eq!(result["directory"], "out");
}

#[test]
fn parallel_scheduler_batches_read_only_execs_without_validation_checks() {
    let root = tempfile::tempdir().unwrap();
    let session = Session::open(root.path(), "work", Options::default()).unwrap();
    let call = |operation: &str, name: &str, args: Value| super::Call {
        operation: operation.to_owned(), call_id: format!("call-{operation}"),
        name: name.to_owned(), raw_args: args.to_string(),
    };
    let mut pending = std::collections::VecDeque::from(vec![
        call("1.1.1", "exec", json!({"command": "grep -n fn src/main.rs"})),
        call("1.1.2", "exec", json!({"command": "sed -n 1,5p README.md"})),
    ]);
    assert_eq!(session.parallel_prefix_len(&pending), 2, "two read-only execs must form a batch even with no validate tool");
    pending.push_back(call("1.1.3", "exec", json!({"command": "cargo test"})));
    assert_eq!(session.parallel_prefix_len(&pending), 2, "a mutating command ends the parallel prefix");
}

#[test]
fn background_job_start_and_poll_roundtrip_through_the_session() {
    let root = tempfile::tempdir().unwrap();
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    let started = session.start_background(1, "1.1.1", &json!({"command": "echo background-ok", "background": true})).unwrap();
    assert_eq!(started["code"], "JOB_STARTED", "{started}");
    let id = started["job_id"].as_str().unwrap().to_owned();
    let result = session.handle_job(1, &json!({"action": "wait", "id": id, "timeout_seconds": 10})).unwrap();
    assert_eq!(result["status"], "ok", "{result}");
    assert!(result["preview"].as_str().unwrap().contains("background-ok"), "{result}");
    let presented = compact::present("job", &result, None);
    assert!(presented.as_str().unwrap().contains("background-ok"), "{presented}");
    assert!(session.jobs.is_empty());

    // Failed finished background job must preserve exit code, preview, and result_ref.
    let failed_receipt = json!({
        "status": "error", "code": "EXEC_FAILED", "reason": "Command failed.",
        "exit_code": 1, "timed_out": false, "preview": "FAIL test_widget",
        "delivery": "folded", "result_ref": "r9", "total_bytes": 4096, "total_lines": 80,
    });
    let presented_fail = compact::present("job", &failed_receipt, None);
    let fail_text = presented_fail.as_str().unwrap();
    assert!(fail_text.contains("FAIL test_widget"), "{fail_text}");
    assert!(fail_text.contains("exit 1"), "{fail_text}");
    assert!(fail_text.contains("r9"), "{fail_text}");

    let bad_action = session.handle_job(1, &json!({"action": "bogus", "id": "b1"})).unwrap();
    assert_eq!(bad_action["code"], "INVALID_ARGUMENT", "{bad_action}");
}

#[test]
fn finished_background_job_is_idempotent_and_survives_reopen() {
    let root = tempfile::tempdir().unwrap();
    let (id, result_ref) = {
        let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
        let started = session.start_background(1, "1.1.1", &json!({
            "command": "echo durable-background-ok", "background": true
        })).unwrap();
        let id = started["job_id"].as_str().unwrap().to_owned();
        let result = session.handle_job(1, &json!({
            "action": "wait", "id": id, "timeout_seconds": 10
        })).unwrap();
        assert_eq!(result["status"], "ok", "{result}");
        let reference = result["result_ref"].as_str().unwrap().to_owned();

        let again = session.handle_job(1, &json!({"action": "poll", "id": id})).unwrap();
        assert_eq!(again["code"], "JOB_ALREADY_FINISHED", "{again}");
        assert_eq!(again["status"], "ok", "{again}");
        assert_eq!(again["exit_code"], 0, "{again}");
        assert_eq!(again["result_ref"], reference, "{again}");
        let presented = compact::present("job", &again, None);
        let text = presented.as_str().unwrap();
        assert!(text.len() < 512, "same-run repeat must not resend the preview: {text}");
        assert!(text.contains("Already finished"), "{text}");
        assert!(text.contains("read(result_ref="), "{text}");
        (id, reference)
    };

    // The receipt lives in the journal, so a fresh Session must still answer.
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    let after_reopen = session.handle_job(1, &json!({"action": "poll", "id": id})).unwrap();
    assert_eq!(after_reopen["code"], "JOB_ALREADY_FINISHED", "{after_reopen}");
    assert_eq!(after_reopen["status"], "ok", "{after_reopen}");
    assert_eq!(after_reopen["result_ref"], result_ref, "{after_reopen}");
    let presented = compact::present("job", &after_reopen, None);
    assert!(presented.as_str().unwrap().contains("JOB_ALREADY_FINISHED"), "{presented}");
}

#[test]
fn a_job_that_finished_before_its_timeout_is_not_reported_as_timed_out() {
    let root = tempfile::tempdir().unwrap();
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    let started = session.start_background(1, "1.1.1", &json!({
        "command": "echo lazy-collect", "background": true, "timeout_seconds": 1
    })).unwrap();
    let id = started["job_id"].as_str().unwrap().to_owned();

    // The 12-11 runs polled only after the deadline; the job had already
    // exited, yet the receipt said EXEC_TIMEOUT with no exit code.
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let receipt = session.handle_job(1, &json!({"action": "poll", "id": id})).unwrap();
    assert_eq!(receipt["status"], "ok", "{receipt}");
    assert_eq!(receipt["exit_code"], 0, "{receipt}");
    assert_eq!(receipt["timed_out"], false, "{receipt}");
    assert!(receipt["preview"].as_str().unwrap().contains("lazy-collect"), "{receipt}");
    assert!(session.jobs.is_empty(), "a collected job must leave the map");
}

#[test]
fn list_reports_a_finished_job_as_uncollected_and_the_first_poll_still_pays_out() {
    let root = tempfile::tempdir().unwrap();
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    let started = session.start_background(1, "1.1.1", &json!({
        "command": "echo list-uncollected", "background": true, "timeout_seconds": 1
    })).unwrap();
    let id = started["job_id"].as_str().unwrap().to_owned();
    std::thread::sleep(std::time::Duration::from_millis(500));

    let listed = session.handle_job(1, &json!({"action": "list"})).unwrap();
    let content = listed["content"].as_str().unwrap();
    assert!(content.contains("finished, uncollected"), "{content}");
    assert!(!content.contains("still running"), "{content}");

    // `list` observed the exit; the receipt is still owed to the model exactly
    // once (`JOB_ALREADY_FINISHED` is only for jobs collected earlier).
    let receipt = session.handle_job(1, &json!({"action": "poll", "id": id})).unwrap();
    assert_ne!(receipt["code"], "JOB_ALREADY_FINISHED", "{receipt}");
    assert_eq!(receipt["status"], "ok", "{receipt}");
    assert_eq!(receipt["exit_code"], 0, "{receipt}");
    assert!(receipt["preview"].as_str().unwrap().contains("list-uncollected"), "{receipt}");
    let again = session.handle_job(1, &json!({"action": "poll", "id": id})).unwrap();
    assert_eq!(again["code"], "JOB_ALREADY_FINISHED", "{again}");
}

#[test]
fn kill_after_a_normal_exit_keeps_the_real_exit_code() {
    let root = tempfile::tempdir().unwrap();
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    let started = session.start_background(1, "1.1.1", &json!({
        "command": "echo kill-without-cancel", "background": true
    })).unwrap();
    let id = started["job_id"].as_str().unwrap().to_owned();
    // Observe the exit without delivering it: kill must not overwrite a real
    // exit code with EXEC_CANCELLED.
    for _ in 0..200 {
        if session.jobs.get_mut(&id).unwrap().poll_if_needed().unwrap() { break; }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let receipt = session.handle_job(1, &json!({"action": "kill", "id": id})).unwrap();
    assert_eq!(receipt["exit_code"], 0, "{receipt}");
    assert!(receipt["code"].is_null(), "{receipt}");
    assert!(receipt["preview"].as_str().unwrap().contains("kill-without-cancel"), "{receipt}");
}

#[test]
fn job_nudge_separates_running_jobs_from_finished_ones() {
    let only_finished = super::job_nudge_text(&[], &["b2".to_owned()]);
    assert!(!only_finished.contains("still running"), "{only_finished}");
    assert!(only_finished.contains("finished (results not yet read): b2"), "{only_finished}");
    assert!(only_finished.contains("job(action=\"poll\""), "{only_finished}");

    let both = super::job_nudge_text(&["b1".to_owned()], &["b2".to_owned()]);
    assert!(both.contains("still running: b1"), "{both}");
    assert!(both.contains("finished (results not yet read): b2"), "{both}");
}

#[test]
fn job_state_lists_classifies_unread_jobs_by_real_process_state() {
    let root = tempfile::tempdir().unwrap();
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    let started = session.start_background(1, "1.1.1", &json!({
        "command": "echo state-lists", "background": true
    })).unwrap();
    let id = started["job_id"].as_str().unwrap().to_owned();
    let mut finished = Vec::new();
    for _ in 0..200 {
        let (running, done) = session.job_state_lists().unwrap();
        assert!(running.is_empty() || running == vec![id.clone()], "{running:?}");
        if !done.is_empty() {
            finished = done;
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(finished, vec![id], "a finished unread job belongs to the finished list");
}

/// Windows `NUL` is a character device, so `isatty(0)` reports true and Python
/// 3.14's `_pyrepl` waits for input until the timeout. The three shapes that
/// burned 300 s in the 12-11 runs must all come back promptly.
#[cfg(windows)]
#[test]
fn empty_stdin_shapes_finish_instead_of_blocking_python() {
    let root = tempfile::tempdir().unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness/sessions/probe")).unwrap();
    let limits = crate::config::RuntimeLimits::default();
    let mut shapes = vec![
        "python -B -c \"import sys; assert not sys.stdin.isatty()\"".to_owned(),
        "python -B - < /dev/null".to_owned(),
    ];
    // An empty heredoc is executed by Git Bash; without it the shape never
    // reaches Python and the probe would test the shell instead.
    let has_bash = super::runner::find_git_bash().is_some();
    if has_bash {
        shapes.push("python -B - <<'PY'\nPY".to_owned());
    }
    for (index, command) in shapes.iter().enumerate() {
        let receipt = super::exec::run(
            &ctx, &mut journal, 1, &format!("1.1.{}", index + 1),
            &json!({"command": command, "timeout_seconds": 10}),
            &mut crate::transport::NoopRunObserver, None, &limits,
        ).unwrap();
        assert_eq!(receipt["timed_out"], false, "{command}: {receipt}");
        assert_eq!(receipt["exit_code"], 0, "{command}: {receipt}");
    }
}

#[test]
fn rollback_succeeds_after_read_only_exec_receipt() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("a.txt"), "before\n").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness/sessions/rb-ro")).unwrap();
    let start_ws = super::validation::save_workspace(&ctx, &journal).unwrap();
    journal.append(1, "user", json!({"text": "edit then inspect", "workspace_revision_at_start": start_ws})).unwrap();

    let edit = compact::modify(&ctx, &mut journal, 1, "1.1.1", "edit", &json!({
        "path": "a.txt", "changes": [{"old_text": "before", "new_text": "after"}]
    })).unwrap();
    assert_eq!(edit["status"], "ok", "{edit}");
    assert_eq!(fs::read_to_string(root.path().join("a.txt")).unwrap(), "after\n");

    let ro = super::exec::run(
        &ctx, &mut journal, 1, "1.2.1", &json!({"command": "echo hi"}),
        &mut crate::transport::NoopRunObserver, None, &crate::config::RuntimeLimits::default(),
    ).unwrap();
    assert_eq!(ro["read_only"], true, "{ro}");
    assert_eq!(ro["workspace_revision"], "", "{ro}");

    // Second edit after the read-only exec so `rollback(to_event=...)` must walk
    // across the empty-revision `exec_receipt` in `reconstruct_manifest_at`.
    let edit2 = compact::modify(&ctx, &mut journal, 1, "1.2.2", "edit", &json!({
        "path": "a.txt", "changes": [{"old_text": "after", "new_text": "third"}]
    })).unwrap();
    assert_eq!(edit2["status"], "ok", "{edit2}");
    let edit2_seq = journal.events.iter().rev().find(|e| e.kind == "edit_receipt").unwrap().seq;
    let rb_to = super::rollback::run(&ctx, &mut journal, 1, "1.2.3", &json!({"to_event": edit2_seq})).unwrap();
    assert_eq!(rb_to["status"], "ok", "{rb_to}");
    assert_eq!(fs::read_to_string(root.path().join("a.txt")).unwrap(), "after\n");

    let rb = super::rollback::run(&ctx, &mut journal, 1, "1.3.1", &json!({})).unwrap();
    assert_eq!(rb["status"], "ok", "{rb}");
    assert_eq!(fs::read_to_string(root.path().join("a.txt")).unwrap(), "before\n");
}

#[test]
fn read_absolute_path_inside_workspace_stays_workspace_scoped() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("sub")).unwrap();
    fs::write(root.path().join("sub/file.txt"), "inside\n").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness/sessions/abs")).unwrap();

    let abs_file = ctx.root().join("sub/file.txt").display().to_string();
    let res = compact::read(&ctx, &mut journal, 1, &json!({"path": abs_file})).unwrap();
    assert_eq!(res["status"], "ok", "{res}");
    assert_eq!(res["source"]["kind"], "workspace", "{res}");
    assert_eq!(res["source"]["path"], "sub/file.txt", "{res}");

    let abs_dir = ctx.root().join("sub").display().to_string();
    let dir_res = compact::read(&ctx, &mut journal, 1, &json!({"path": abs_dir})).unwrap();
    assert_eq!(dir_res["status"], "ok", "{dir_res}");
    assert_eq!(dir_res["source"]["kind"], "directory", "{dir_res}");
}

#[test]
fn progress_nudge_fires_after_a_read_only_streak_even_after_earlier_edit() {
    let root = tempfile::tempdir().unwrap();
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    session.journal.append(1, "user", json!({"text": "Assess this.", "profile": {}})).unwrap();
    let resp_out = session.journal.store_json(&json!([])).unwrap();
    session.journal.append(1, "model_response", json!({"request":1,"round":1,"output":resp_out,"raw_response":resp_out,"final_text":null})).unwrap();
    // Simulate a real edit_receipt (note: edit_receipt carries no "round" field).
    session.journal.append(1, "edit_receipt", json!({"status":"ok","source":{"path":"a.txt"}})).unwrap();
    let mut cp = session.checkpoint().unwrap();
    cp.round = 21;
    session.progress_nudge(&mut cp, 1).unwrap();
    assert!(cp.input.last().unwrap()["content"].as_str().unwrap().contains("Progress check"));
    assert_eq!(session.journal.events.iter().filter(|e| e.kind == "progress_nudge").count(), 1);

    // Next round immediately after nudge must not re-fire.
    cp.round = 22;
    session.progress_nudge(&mut cp, 1).unwrap();
    assert_eq!(session.journal.events.iter().filter(|e| e.kind == "progress_nudge").count(), 1);

    // Immediately after a handoff at round 25, round 26 must NOT spuriously nudge.
    cp.last_handoff_round = 25;
    cp.epoch_start_event = session.journal.events.len();
    cp.round = 26;
    session.progress_nudge(&mut cp, 1).unwrap();
    assert_eq!(session.journal.events.iter().filter(|e| e.kind == "progress_nudge").count(), 1);
}

#[test]
fn unranged_read_folds_with_cfg_test_outline_while_ranged_read_and_batch_respect_tiers() {
    let root = tempfile::tempdir().unwrap();
    let mut src = String::from("pub fn core_fn() {\n");
    for i in 0..320 {
        src.push_str(&format!("    let _v_{i} = {i}; // padding line to exceed 16 KiB unranged cap\n"));
    }
    src.push_str("}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn sample() {}\n}\n");
    assert!(src.len() > 18_000 && src.len() < 40_000, "size={}", src.len());
    fs::write(root.path().join("lib.rs"), &src).unwrap();
    fs::write(root.path().join("b.rs"), &src).unwrap();
    fs::write(root.path().join("c.rs"), &src).unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();

    // Unranged browse folds at ~14-16 KiB and includes #[cfg(test)] in outline.
    let browse = read(&ctx, &mut journal, 1, &json!({"path": "lib.rs"})).unwrap();
    assert_eq!(browse["delivery"], "folded");
    let outline = browse["outline"].as_array().expect("outline expected");
    let outline_text = outline.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
    assert!(outline_text.contains("#[cfg(test)]"), "{outline_text}");

    // Explicit line range read returns the full ~20 KiB inline without folding.
    let ranged = read(&ctx, &mut journal, 1, &json!({"path": "lib.rs", "start_line": 1, "line_count": 400})).unwrap();
    assert_eq!(ranged["delivery"], "inline");

    // Batch read presentation can use up to MAX_RESPONSE_BYTES (128 KiB) instead of the old 32 KiB cap.
    let batch = compact::read(&ctx, &mut journal, 1, &json!({"paths": ["lib.rs", "b.rs", "c.rs"]})).unwrap();
    let presented = compact::present("read", &batch, None).as_str().unwrap().to_owned();
    assert!(presented.len() <= crate::budget::MAX_RESPONSE_BYTES, "batch len {} exceeded 128 KiB", presented.len());
    assert!(presented.len() > 32_768, "3 folded files should exceed the old 32 KiB cap: {}", presented.len());
}

#[test]
fn batch_read_journals_delivered_ranges_end_to_end_through_the_session() {
    let root = tempfile::tempdir().unwrap();
    let mut paths = Vec::new();
    for file in 0..16 {
        let body = (0..500)
            .map(|line| format!("file{file:02} line{line:03} payload padding data\n"))
            .collect::<String>();
        let name = format!("f{file:02}.txt");
        fs::write(root.path().join(&name), body).unwrap();
        paths.push(name);
    }
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    let call = |operation: &str, args: Value| super::Call {
        operation: operation.to_owned(), call_id: format!("call-{operation}"),
        name: "read".to_owned(), raw_args: args.to_string(),
    };
    let batch = call("1.1.1", json!({"paths": paths}));
    let (output, _) = session.execute(1, 1, &batch, &mut crate::transport::NoopRunObserver).unwrap();
    assert!(output["output"].as_str().unwrap().contains("f00.txt"), "{output}");

    let observed: Vec<(String, u64)> = session.journal.events.iter()
        .find(|event| event.kind == "tool_result" && event.data["operation"] == "1.1.1")
        .and_then(|event| event.data["live_observations"].as_array())
        .expect("batch read must journal live observations")
        .iter()
        .map(|obs| {
            let path = obs["path"].as_str().unwrap().to_owned();
            let end = obs["read_range"][1].as_u64().unwrap_or(0);
            (path, end)
        })
        .collect();
    assert_eq!(observed.len(), 16, "{observed:?}");
    assert!(observed.iter().all(|(_, end)| *end < 12_000), "journal claimed undelivered bytes: {observed:?}");

    // The end-to-end path must not answer with a dedup pointer for bytes the
    // first batch never rendered.
    let tail = call("1.1.2", json!({"path": "f00.txt", "start_byte": 12_000, "end_byte": 14_000}));
    let (output, _) = session.execute(1, 1, &tail, &mut crate::transport::NoopRunObserver).unwrap();
    let text = output["output"].as_str().unwrap();
    assert!(!text.contains("Unchanged since"), "{text}");
    assert!(text.contains("file00 line"), "{text}");
}

#[test]
fn single_read_journals_rendered_bytes_when_the_page_is_budget_truncated() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("short-lines.txt"), "\n".repeat(60_000)).unwrap();
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    let call = |operation: &str, args: Value| super::Call {
        operation: operation.to_owned(), call_id: format!("call-{operation}"),
        name: "read".to_owned(), raw_args: args.to_string(),
    };
    let page = call("1.1.1", json!({
        "path": "short-lines.txt", "start_line": 1, "line_count": 60000
    }));
    let (output, _) = session.execute(1, 1, &page, &mut crate::transport::NoopRunObserver).unwrap();
    let text = output["output"].as_str().unwrap();
    assert!(!text.contains("lines 1-49152/60000"), "header must report rendered lines: {text}");

    let recorded_end = session.journal.events.iter()
        .find(|event| event.kind == "tool_result" && event.data["operation"] == "1.1.1")
        .and_then(|event| event.data["read_range"][1].as_u64())
        .expect("single live read must journal read_range");
    assert!(recorded_end < 30_000, "journal claimed undelivered bytes: {recorded_end}");

    let tail = call("1.1.2", json!({
        "path": "short-lines.txt", "start_byte": 30_000, "end_byte": 40_000
    }));
    let (output, _) = session.execute(1, 1, &tail, &mut crate::transport::NoopRunObserver).unwrap();
    let text = output["output"].as_str().unwrap();
    assert!(!text.contains("Unchanged since"), "unrendered tail must not dedup: {text}");
}

#[test]
fn directory_listing_collapses_high_density_subtrees_and_expands_on_direct_read() {
    let root = tempfile::tempdir().unwrap();
    fs::create_dir_all(root.path().join("src/session")).unwrap();
    fs::create_dir_all(root.path().join("docs/evidence/run1")).unwrap();
    fs::create_dir_all(root.path().join("scripts")).unwrap();
    for i in 0..8 {
        fs::write(root.path().join(format!("src/session/m{i}.rs")), "fn f() {}\n").unwrap();
    }
    for i in 0..40 {
        fs::write(root.path().join(format!("docs/evidence/run1/case_{i:02}.json")), "{}\n").unwrap();
    }
    for i in 0..30 {
        fs::write(root.path().join(format!("scripts/tool_{i:02}.py")), "pass\n").unwrap();
    }
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();

    let top = read(&ctx, &mut journal, 1, &json!({"path": "."})).unwrap();
    let listing = top["content"].as_str().unwrap();
    assert!(listing.contains("src/session/m0.rs"), "small code dir must stay expanded: {listing}");
    assert!(listing.contains("docs/evidence/ (40 files"), "dense subtree must collapse: {listing}");
    assert!(!listing.contains("case_39.json"), "collapsed subtree files must not flood top listing: {listing}");
    assert!(listing.contains("scripts/ (+20 more files"), "dense direct dir must summarize overflow: {listing}");

    // Direct read on the collapsed subtree lists all 40 files verbatim (<= 60).
    let expanded = read(&ctx, &mut journal, 1, &json!({"path": "docs/evidence"})).unwrap();
    let exp_listing = expanded["content"].as_str().unwrap();
    assert!(exp_listing.contains("docs/evidence/run1/case_39.json"), "{exp_listing}");
}

#[test]
fn unchanged_live_read_in_same_epoch_dedupes_until_edit_or_force_or_handoff() {
    let root = tempfile::tempdir().unwrap();
    let body = (0..60).map(|i| format!("let line_{i:02} = \"payload_data_padding_{i:02}\";\n")).collect::<String>();
    assert!(body.len() > 1500);
    fs::write(root.path().join("mod.rs"), &body).unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();

    let first = read(&ctx, &mut journal, 1, &json!({"path": "mod.rs"})).unwrap();
    assert_ne!(first["deduped"], true);
    let rref = first["result_ref"].as_str().unwrap().to_owned();
    journal.append(1, "tool_result", json!({
        "name": "read", "status": "ok", "live_observation": true,
        "source": first["source"], "revision": first["revision"], "result_ref": rref,
        "read_range": [first["range"]["byte_start"], first["range"]["byte_end"]],
    })).unwrap();

    // Second identical read in the same epoch collapses to a 1-line pointer.
    let second = read(&ctx, &mut journal, 1, &json!({"path": "mod.rs"})).unwrap();
    assert_eq!(second["deduped"], true, "{second}");
    let presented = compact::present("read", &second, None).as_str().unwrap().to_owned();
    assert!(presented.contains(&format!("Unchanged since {rref}")), "{presented}");
    assert!(presented.len() < 256);

    // force=true bypasses deduplication and returns full content.
    let forced = read(&ctx, &mut journal, 1, &json!({"path": "mod.rs", "force": true})).unwrap();
    assert_ne!(forced["deduped"], true);
    assert!(forced["content"].as_str().unwrap().contains("let line_59"));

    // After a file change, revision differs so dedup does not trigger.
    fs::write(root.path().join("mod.rs"), format!("{body}// changed\n")).unwrap();
    let after_edit = read(&ctx, &mut journal, 1, &json!({"path": "mod.rs"})).unwrap();
    assert_ne!(after_edit["deduped"], true);
    assert!(after_edit["content"].as_str().unwrap().contains("// changed"));

    // After a handoff boundary, an unchanged read returns full content again.
    journal.append(1, "tool_result", json!({
        "name": "read", "status": "ok", "live_observation": true,
        "source": after_edit["source"], "revision": after_edit["revision"], "result_ref": after_edit["result_ref"],
        "read_range": [after_edit["range"]["byte_start"], after_edit["range"]["byte_end"]],
    })).unwrap();
    journal.append(1, "handoff", json!({"epoch": 1})).unwrap();
    let post_handoff = read(&ctx, &mut journal, 1, &json!({"path": "mod.rs"})).unwrap();
    assert_ne!(post_handoff["deduped"], true);
}

#[test]
fn read_search_supports_ignore_case_and_context_lines() {
    let root = tempfile::tempdir().unwrap();
    fs::write(
        root.path().join("demo.rs"),
        "line1\nline2\nfn HandleToken() {}\nline4\nline5\nline6\nline7\nlet handle_token = 1;\nline9\n",
    )
    .unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();

    let ci = read(&ctx, &mut journal, 1, &json!({
        "path": "demo.rs", "pattern": "handletoken", "ignore_case": true, "context_lines": 1
    })).unwrap();
    assert_eq!(ci["total_matches"], 1, "{ci}");
    let body = ci["content"].as_str().unwrap();
    assert!(body.contains("demo.rs-2\tline2"), "{body}");
    assert!(body.contains("demo.rs:3\tfn HandleToken() {}"), "{body}");
    assert!(body.contains("demo.rs-4\tline4"), "{body}");

    let rx = read(&ctx, &mut journal, 1, &json!({
        "path": "demo.rs", "pattern": "handle_?token", "regex": true, "ignore_case": true, "context_lines": 1
    })).unwrap();
    assert_eq!(rx["total_matches"], 2, "{rx}");
    let rx_body = rx["content"].as_str().unwrap();
    assert!(rx_body.contains("--\n"), "expected hunk separator between distant matches: {rx_body}");
    assert!(rx_body.contains("demo.rs:8\tlet handle_token = 1;"), "{rx_body}");
}

#[test]
fn validate_with_large_unignored_file_reports_unchanged_workspace() {
    let root = tempfile::tempdir().unwrap();
    let check_dir = tempfile::tempdir().unwrap();
    fs::write(root.path().join("lib.rs"), "pub fn ok() {}\n").unwrap();
    let large_size = super::validation::MAX_RETAINED_SNAPSHOT_BYTES + 2048;
    fs::File::create(root.path().join("model.bin")).unwrap().set_len(large_size).unwrap();

    // Create a trivial passing check executable outside the workspace.
    #[cfg(windows)]
    let (program, args) = {
        let cmd_exe = std::env::var_os("COMSPEC")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows\System32\cmd.exe"));
        (cmd_exe, vec!["/C".to_owned(), "echo ok".to_owned()])
    };
    #[cfg(not(windows))]
    let (program, args) = (std::path::PathBuf::from("/bin/sh"), vec!["-c".to_owned(), "echo ok".to_owned()]);
    let _ = check_dir;

    let mut map = std::collections::BTreeMap::new();
    map.insert("unit".to_owned(), super::validation::Validation {
        program,
        args,
        description: "trivial pass".to_owned(),
        artifacts: vec![],
        inputs: vec![],
        env: std::collections::BTreeMap::new(),
        timeout_seconds: Some(30),
    });
    let commands = super::validation::Commands(map);
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness/sessions/val-large")).unwrap();
    let start_ws = super::validation::save_workspace(&ctx, &journal).unwrap();
    journal.append(1, "user", json!({"text": "validate", "workspace_revision_at_start": start_ws})).unwrap();

    // First run goes through sync_snapshot; second concurrent prep goes through copy_workspace.
    let res = super::validation::run(&ctx, &mut journal, 1, "1.1.1", &commands, &json!({"check": "unit"})).unwrap();
    assert_eq!(res["status"], "ok", "{res}");
    assert_eq!(res["passed"], true, "{res}");
    assert_eq!(res["workspace_changed_during_check"], false, "large >8 MiB file must not cause false workspace change: {res}");

    let prep1 = super::validation::prepare_detached(&ctx, &journal, "1.2.1", &commands, "unit").unwrap().unwrap();
    let prep2 = super::validation::prepare_detached(&ctx, &journal, "1.2.2", &commands, "unit").unwrap().unwrap();
    let exec2 = super::validation::execute_prepared(prep2).unwrap();
    let (res2, _) = super::validation::finalize_executed(&ctx, &mut journal, 1, exec2, true).unwrap();
    drop(prep1);
    assert_eq!(res2["passed"], true, "{res2}");
    assert_eq!(res2["workspace_changed_during_check"], false, "concurrent copy_workspace must also agree with workspace_version: {res2}");
}

/// The pre-execution snapshot used to be taken after the child was already
/// running, so a job that wrote on startup could land inside its own "before"
/// revision, `changed` reported nothing, and a failed snapshot leaked a live
/// process. The snapshot must be taken before the spawn.
#[test]
fn background_job_snapshots_before_the_child_and_rolls_back_its_writes() {
    let root = tempfile::tempdir().unwrap();
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    let start_ws = super::validation::save_workspace(&session.ctx, &session.journal).unwrap();
    session.journal.append(1, "user", json!({"text": "write from a background job", "workspace_revision_at_start": start_ws})).unwrap();

    let started = session.start_background(1, "1.1.1", &json!({
        "command": "echo written-by-child > child.txt", "background": true
    })).unwrap();
    assert_eq!(started["code"], "JOB_STARTED", "{started}");
    let id = started["job_id"].as_str().unwrap().to_owned();
    let receipt = session.handle_job(1, &json!({"action": "wait", "id": id, "timeout_seconds": 30})).unwrap();
    assert_eq!(receipt["status"], "ok", "{receipt}");
    assert_eq!(receipt["changed"], json!(["child.txt"]), "{receipt}");

    let before = receipt["before_workspace_revision"].as_str().unwrap();
    assert!(!before.is_empty(), "a mutating background job must snapshot first: {receipt}");
    let manifest: std::collections::BTreeMap<String, String> =
        serde_json::from_slice(&session.journal.get(before).unwrap()).unwrap();
    assert!(!manifest.contains_key("child.txt"), "the pre-execution snapshot already contained the child's write");
    assert!(root.path().join("child.txt").exists(), "the child did write the workspace");

    let rolled = super::rollback::run(&session.ctx, &mut session.journal, 1, "1.2.1", &json!({})).unwrap();
    assert_eq!(rolled["status"], "ok", "{rolled}");
    assert_eq!(rolled["paths"], json!(["child.txt"]), "{rolled}");
    assert!(!root.path().join("child.txt").exists(), "rollback must remove the background write");
}

/// A read-only background job keeps skipping the snapshot entirely.
#[test]
fn read_only_background_job_still_skips_the_workspace_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let mut session = Session::open(root.path(), "work", Options::default()).unwrap();
    let started = session.start_background(1, "1.1.1", &json!({
        "command": "git status --short", "background": true
    })).unwrap();
    assert_eq!(started["code"], "JOB_STARTED", "{started}");
    let id = started["job_id"].as_str().unwrap().to_owned();
    let receipt = session.handle_job(1, &json!({"action": "wait", "id": id, "timeout_seconds": 30})).unwrap();
    assert_eq!(receipt["read_only"], true, "{receipt}");
    assert_eq!(receipt["before_workspace_revision"], "", "{receipt}");
    assert_eq!(receipt["workspace_revision"], "", "{receipt}");
    assert_eq!(receipt["changed"], json!([]), "{receipt}");
}

#[test]
fn oversized_workspace_degrades_snapshots_instead_of_failing_tools() {
    let root = tempfile::tempdir().unwrap();
    for index in 0..5 {
        fs::write(root.path().join(format!("file-{index}.txt")), "seed").unwrap();
    }
    fs::create_dir_all(root.path().join(".sourceharness")).unwrap();
    fs::write(root.path().join(".sourceharness/config.json"), r#"{"max_list_entries":3}"#).unwrap();
    let mut session = Session::open(root.path(), "big", Options::default()).unwrap();
    let ctx = &session.ctx;
    let journal = &mut session.journal;

    // The first checkpoint detects the limit once, then disables snapshots.
    assert_eq!(super::validation::save_workspace_best_effort(ctx, journal).unwrap(), "");
    assert!(ctx.snapshots_disabled());
    assert_eq!(super::validation::save_workspace_best_effort(ctx, journal).unwrap(), "");

    // Strict snapshots used by validate/tests still report the limit.
    let strict = super::validation::save_workspace(ctx, journal).unwrap_err();
    assert!(strict.contains("exceeds validation manifest file limit"), "{strict}");

    // write, edit, read and exec keep working with empty revisions.
    let write = compact::modify(
        ctx, journal, 1, "1.1.1", "write",
        &json!({"path": "new.txt", "content": "ok\n"}),
    ).unwrap();
    assert_eq!(write["status"], "ok", "{write}");
    assert_eq!(fs::read_to_string(root.path().join("new.txt")).unwrap(), "ok\n");

    let edit = compact::modify(
        ctx, journal, 1, "1.1.2", "edit",
        &json!({"path": "file-0.txt", "changes": [{"old_text": "seed", "new_text": "done"}]}),
    ).unwrap();
    assert_eq!(edit["status"], "ok", "{edit}");
    assert_eq!(fs::read_to_string(root.path().join("file-0.txt")).unwrap(), "done");

    let read_reply = read(ctx, journal, 1, &json!({"path": "new.txt"})).unwrap();
    assert_eq!(read_reply["content"], "ok\n");

    let limits = crate::config::RuntimeLimits::default();
    let exec = super::exec::run(
        ctx, journal, 1, "1.1.3", &json!({"command": "echo degraded-ok"}),
        &mut crate::transport::NoopRunObserver, None, &limits,
    ).unwrap();
    assert_eq!(exec["status"], "ok", "{exec}");
    assert!(exec["preview"].as_str().unwrap().contains("degraded-ok"), "{exec}");
    assert_eq!(exec["before_workspace_revision"], "", "{exec}");
    assert_eq!(exec["workspace_revision"], "", "{exec}");

    let rollback = super::rollback::run(ctx, journal, 1, "1.2.1", &json!({})).unwrap();
    assert_eq!(rollback["status"], "error", "{rollback}");
    assert_eq!(rollback["code"], "ROLLBACK_UNAVAILABLE", "{rollback}");
    assert!(rollback["reason"].as_str().unwrap().contains("max_list_entries"), "{rollback}");
}

#[test]
fn read_lists_an_external_directory_one_level_deep() {
    let root = tempfile::tempdir().unwrap();
    let external = tempfile::tempdir().unwrap();
    fs::create_dir_all(external.path().join("nested")).unwrap();
    fs::write(external.path().join("nested/child.txt"), "hidden").unwrap();
    fs::write(external.path().join("top.txt"), "visible").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();

    let reply = read(
        &ctx, &mut journal, 1,
        &json!({"path": external.path().to_str().unwrap()}),
    ).unwrap();
    let listing = reply["content"].as_str().unwrap();
    assert!(listing.contains("(shallow listing, 1 level"), "{listing}");
    assert!(listing.contains("nested/"), "{listing}");
    assert!(listing.contains("top.txt"), "{listing}");
    assert!(!listing.contains("child.txt"), "must not recurse: {listing}");
    assert_eq!(reply["shallow_listing"], true);
    assert_eq!(reply["directory_entries"], 2);
}

#[test]
fn snapshots_disabled_survives_reopening_the_session() {
    let root = tempfile::tempdir().unwrap();
    for index in 0..5 {
        fs::write(root.path().join(format!("file-{index}.txt")), "seed").unwrap();
    }
    fs::create_dir_all(root.path().join(".sourceharness")).unwrap();
    fs::write(root.path().join(".sourceharness/config.json"), r#"{"max_list_entries":3}"#).unwrap();

    let mut session = Session::open(root.path(), "big", Options::default()).unwrap();
    assert!(!session.ctx.snapshots_disabled());
    assert_eq!(super::validation::save_workspace_best_effort(&session.ctx, &session.journal).unwrap(), "");
    assert!(session.ctx.snapshots_disabled());
    session.journal.append(1, "user", json!({
        "text": "first",
        "workspace_revision_at_start": ""
    })).unwrap();
    drop(session);

    // MyBuddy starts a fresh process per turn; the reopened session must not
    // walk the oversized tree again.
    let reopened = Session::open(root.path(), "big", Options::default()).unwrap();
    assert!(reopened.ctx.snapshots_disabled());
    assert_eq!(super::validation::save_workspace_best_effort(&reopened.ctx, &reopened.journal).unwrap(), "");
}

#[test]
fn external_paths_point_at_absolute_reads_and_refuse_outside_writes() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("workspace");
    let sibling = parent.path().join("sibling");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&sibling).unwrap();
    fs::write(sibling.join("note.txt"), "external\n").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(&root)).unwrap();
    let mut journal = Journal::open(&root.join(".sourceharness")).unwrap();

    let relative = read(
        &ctx, &mut journal, 1,
        &json!({"path": "../sibling/note.txt"}),
    ).unwrap();
    assert_eq!(relative["status"], "error", "{relative}");
    assert_eq!(relative["code"], "INVALID_PATH", "{relative}");
    assert!(relative["reason"].as_str().unwrap().contains("absolute path"), "{relative}");

    let absolute = sibling.join("note.txt");
    let external = read(
        &ctx, &mut journal, 1,
        &json!({"path": absolute.to_str().unwrap()}),
    ).unwrap();
    assert_eq!(external["content"], "external\n");

    let edit = compact::modify(
        &ctx, &mut journal, 1, "1.1.1", "edit",
        &json!({"path": "../sibling/note.txt", "changes": [{"old_text": "external", "new_text": "changed"}]}),
    ).unwrap();
    assert_eq!(edit["code"], "INVALID_PATH", "{edit}");
    assert!(edit["reason"].as_str().unwrap().contains("use exec"), "{edit}");
    assert_eq!(fs::read_to_string(&absolute).unwrap(), "external\n");

    let write = compact::modify(
        &ctx, &mut journal, 1, "1.1.2", "write",
        &json!({"path": "../sibling/new.txt", "content": "x"}),
    ).unwrap();
    assert_eq!(write["code"], "INVALID_PATH", "{write}");
    assert!(write["reason"].as_str().unwrap().contains("use exec"), "{write}");
    assert!(!sibling.join("new.txt").exists());
}

/// An entry that Windows cannot stat (a checkout can create a file whose name is
/// the device name `NUL`) used to abort the whole run before the first model
/// call with a bare `os error 1`. The checkpoint now skips it by name.
#[cfg(windows)]
#[test]
fn an_entry_windows_cannot_stat_is_skipped_instead_of_failing_the_run() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("ok.txt"), "ok\n").unwrap();
    fs::create_dir_all(root.path().join("sub")).unwrap();
    fs::write(root.path().join("sub/note.txt"), "note\n").unwrap();
    // `symlink_metadata` on the normal path resolves to the device and fails,
    // so the literal `\\?\` path is the only way to create and remove it.
    // Nesting it inside a subdirectory mirrors the real failure: Documents has
    // no root `.gitignore`, so a checkout's `NUL` was never ignored.
    let literal = format!(r"\\?\{}\sub\NUL", root.path().display());
    fs::write(&literal, "device-named").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let journal = Journal::open(&root.path().join(".sourceharness")).unwrap();

    let revision = super::validation::save_workspace_best_effort(&ctx, &journal)
        .expect("one unstatable entry must not fail the run-start checkpoint");
    assert!(!revision.is_empty(), "the checkpoint must still be written");
    let manifest: std::collections::BTreeMap<String, String> =
        serde_json::from_slice(&journal.get(&revision).unwrap()).unwrap();
    assert_eq!(
        manifest.keys().cloned().collect::<Vec<_>>(),
        vec!["ok.txt".to_owned(), "sub/note.txt".to_owned()]
    );

    // Strict manifests (validate/rollback) tolerate it the same way.
    super::validation::workspace_version(&ctx, &journal)
        .expect("a strict workspace version must survive an unstatable entry");
    let _ = fs::remove_file(&literal);
}

/// A workspace that cannot finish checkpointing inside its budget degrades to
/// "no rollback checkpoints" instead of stalling every run or failing it.
#[test]
fn a_checkpoint_past_its_budget_degrades_instead_of_stalling() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("a.txt"), "a\n").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let journal = Journal::open(&root.path().join(".sourceharness")).unwrap();

    let revision = super::validation::save_workspace_best_effort_within(
        &ctx, &journal, std::time::Duration::ZERO,
    ).expect("an exhausted budget must degrade, not fail");
    assert_eq!(revision, "");
    assert!(ctx.snapshots_disabled(), "the decision is recorded once, not retried per turn");
    assert_eq!(super::validation::save_workspace_best_effort(&ctx, &journal).unwrap(), "");
}

/// Push a file's mtime out of the checkpoint's racy window so stat alone can
/// decide whether it changed.
fn age_file_mtime(path: &std::path::Path, seconds_ago: u64) {
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    let when = std::time::SystemTime::now() - std::time::Duration::from_secs(seconds_ago);
    file.set_times(fs::FileTimes::new().set_modified(when)).unwrap();
}

/// The stat cache is the only way a hash is produced without reading the file:
/// poisoning an entry that still matches on length and mtime must therefore
/// reach the next manifest verbatim.
#[test]
fn a_stat_cache_hit_replaces_the_file_read() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("a.txt");
    fs::write(&path, "aaaa\n").unwrap();
    age_file_mtime(&path, 30);
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let journal = Journal::open(&root.path().join(".sourceharness/sessions/s")).unwrap();
    let manifest = |revision: &str| -> std::collections::BTreeMap<String, String> {
        serde_json::from_slice(&journal.get(revision).unwrap()).unwrap()
    };

    let cold = super::validation::save_workspace(&ctx, &journal).unwrap();
    let real = manifest(&cold)["a.txt"].clone();

    // Keep len+mtime valid, swap the hash, and give the swapped hash stored
    // bytes so the retained-bytes rule still passes.
    let poisoned = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
    let cache_path = root.path().join(".sourceharness/stat-cache.json");
    let mut cache: Value = serde_json::from_slice(&fs::read(&cache_path).unwrap()).unwrap();
    assert_eq!(cache["a.txt"]["hash"], json!(real));
    cache["a.txt"]["hash"] = json!(poisoned);
    fs::write(&cache_path, serde_json::to_vec(&cache).unwrap()).unwrap();
    journal.put_raw_blob_for_test(poisoned, b"poisoned");

    let warm = super::validation::save_workspace(&ctx, &journal).unwrap();
    assert_eq!(manifest(&warm)["a.txt"], poisoned, "a stat match must skip the read");
}

#[test]
fn a_changed_file_is_reread_instead_of_reusing_its_cached_hash() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("a.txt");
    fs::write(&path, "aaaa\n").unwrap();
    age_file_mtime(&path, 30);
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let journal = Journal::open(&root.path().join(".sourceharness/sessions/s")).unwrap();
    let cold = super::validation::save_workspace(&ctx, &journal).unwrap();
    let first: std::collections::BTreeMap<String, String> =
        serde_json::from_slice(&journal.get(&cold).unwrap()).unwrap();

    // Same length, later stamp: exactly what a rewrite looks like to the cache.
    fs::write(&path, "bbbb\n").unwrap();
    age_file_mtime(&path, 60);
    let warm = super::validation::save_workspace(&ctx, &journal).unwrap();
    let second: std::collections::BTreeMap<String, String> =
        serde_json::from_slice(&journal.get(&warm).unwrap()).unwrap();
    assert_ne!(first["a.txt"], second["a.txt"]);
    assert_eq!(second["a.txt"], super::journal::revision(b"bbbb\n"));
}

/// A reused hash is a promise that rollback can serve those bytes: when the
/// blob is gone the checkpoint has to read the file again and store it.
#[test]
fn a_cached_hash_is_not_trusted_when_its_bytes_are_gone() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("a.txt");
    fs::write(&path, "aaaa\n").unwrap();
    age_file_mtime(&path, 30);
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let journal = Journal::open(&root.path().join(".sourceharness/sessions/s")).unwrap();
    let cold = super::validation::save_workspace(&ctx, &journal).unwrap();
    let hash = serde_json::from_slice::<std::collections::BTreeMap<String, String>>(&journal.get(&cold).unwrap()).unwrap()["a.txt"].clone();
    assert!(journal.retains(&hash));

    journal.delete_blob_for_test(&hash);
    assert!(!journal.retains(&hash));
    let warm = super::validation::save_workspace(&ctx, &journal).unwrap();
    assert_eq!(warm, cold, "unchanged content must keep the same revision");
    assert!(journal.retains(&hash), "the bytes the hash names must be stored again");
}

/// The user has to learn that this session has no rollback checkpoints, and
/// has to learn it once — including after reopening the session.
#[test]
fn a_degraded_workspace_reports_itself_once_and_after_reopening() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join("a.txt"), "a\n").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness/sessions/s")).unwrap();

    assert_eq!(
        super::validation::save_workspace_best_effort_within(&ctx, &journal, std::time::Duration::ZERO).unwrap(),
        ""
    );
    let notice = ctx.take_checkpoint_notice().expect("a degraded checkpoint must be reportable");
    assert!(notice.contains("without rollback checkpoints"), "{notice}");
    assert!(ctx.take_checkpoint_notice().is_none(), "one line per session, not one per turn");
    assert_eq!(ctx.checkpoint_notice().as_deref(), Some(notice.as_str()));

    journal.append(1, "user", json!({
        "text": "go", "workspace_revision_at_start": "", "workspace_checkpoint_notice": notice,
    })).unwrap();
    drop(journal);

    let reopened = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let journal = Journal::open(&root.path().join(".sourceharness/sessions/s")).unwrap();
    // `Session::open` marks the context disabled before any checkpoint runs, so
    // the notice has to be restored even then.
    reopened.disable_snapshots();
    assert_eq!(super::validation::save_workspace_best_effort(&reopened, &journal).unwrap(), "");
    assert_eq!(reopened.take_checkpoint_notice().as_deref(), Some(notice.as_str()));
}

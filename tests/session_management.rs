use serde_json::{json, Value};
use source_harness::session::{self, Options, Session};
use std::io::Write;
use std::process::{Command, Stdio};

fn sh_bin() -> &'static str {
    env!("CARGO_BIN_EXE_source_harness")
}

fn run_sh(args: &[&str]) -> (bool, String, String) {
    let out = Command::new(sh_bin())
        .args(args)
        .output()
        .expect("spawn source_harness");
    (
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn cli_session_lifecycle_list_show_rename_pin_archive_export_and_prune() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap();

    // Create a session with prefix + title
    let (ok, stdout, stderr) = run_sh(&[
        "session", "new", "--root", root, "--prefix", "auth", "--title", "OAuth flow", "--json",
    ]);
    assert!(ok, "session new failed: {stderr}");
    let created: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(created["name"], "auth-01");
    assert_eq!(created["title"], "OAuth flow");
    assert_eq!(created["is_current"], true);

    // Second session without switching active pointer
    let (ok, stdout, stderr) = run_sh(&[
        "session", "new", "--root", root, "--name", "scratch", "--no-switch", "--json",
    ]);
    assert!(ok, "session new scratch failed: {stderr}");
    let scratch: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(scratch["name"], "scratch");
    assert_eq!(scratch["is_current"], false);

    // Pin & update title of active session (omitting name defaults to last_session)
    let (ok, _, stderr) = run_sh(&["session", "pin", "--root", root]);
    assert!(ok, "pin failed: {stderr}");
    let (ok, _, stderr) = run_sh(&["session", "title", "--root", root, "OAuth v2"]);
    assert!(ok, "title failed: {stderr}");

    // Show active session as JSON
    let (ok, stdout, stderr) = run_sh(&["session", "show", "--root", root, "--json"]);
    assert!(ok, "show failed: {stderr}");
    let detail: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(detail["name"], "auth-01");
    assert_eq!(detail["title"], "OAuth v2");
    assert_eq!(detail["pinned"], true);

    // List sessions (--json and --tree)
    let (ok, stdout, stderr) = run_sh(&["session", "list", "--root", root, "--json"]);
    assert!(ok, "list json failed: {stderr}");
    let list: Vec<Value> = serde_json::from_str(&stdout).unwrap();
    assert_eq!(list.len(), 2);
    assert_eq!(list[0]["name"], "auth-01"); // pinned first

    let (ok, stdout, stderr) = run_sh(&["session", "list", "--root", root, "--tree"]);
    assert!(ok, "list tree failed: {stderr}");
    assert!(stdout.contains("auth-01"));
    assert!(stdout.contains("scratch"));

    // Rename active session auth-01 -> auth-main
    let (ok, _, stderr) = run_sh(&["session", "rename", "--root", root, "auth-main"]);
    assert!(ok, "rename failed: {stderr}");
    assert_eq!(session::read_last_session(dir.path()).as_deref(), Some("auth-main"));

    // Archive scratch, verify hidden from default list and visible with --all
    let (ok, _, stderr) = run_sh(&["session", "archive", "scratch", "--root", root]);
    assert!(ok, "archive failed: {stderr}");
    let (ok, stdout, _) = run_sh(&["session", "list", "--root", root, "--json"]);
    assert!(ok);
    let active_list: Vec<Value> = serde_json::from_str(&stdout).unwrap();
    assert_eq!(active_list.len(), 1);
    let (ok, stdout, _) = run_sh(&["session", "list", "--root", root, "--all", "--json"]);
    assert!(ok);
    let all_list: Vec<Value> = serde_json::from_str(&stdout).unwrap();
    assert_eq!(all_list.len(), 2);

    // Export markdown & JSON
    let (ok, md, stderr) = run_sh(&["session", "export", "--root", root, "--format", "md"]);
    assert!(ok, "export md failed: {stderr}");
    assert!(md.contains("OAuth v2"));
    let (ok, js, stderr) = run_sh(&["session", "export", "--root", root, "--format", "json"]);
    assert!(ok, "export json failed: {stderr}");
    let exported: Value = serde_json::from_str(&js).unwrap();
    assert_eq!(exported["session"]["name"], "auth-main");

    // Prune archived empty sessions (pinned auth-main must survive)
    let (ok, stdout, stderr) = run_sh(&[
        "session", "prune", "--root", root, "--archived-only", "--empty", "--json",
    ]);
    assert!(ok, "prune failed: {stderr}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["deleted_sessions"], json!(["scratch"]));

    // History --timeline defaults to last_session (auth-main)
    let (ok, _, stderr) = run_sh(&["history", "--root", root, "--timeline"]);
    assert!(ok, "history without --session failed: {stderr}");
}

#[test]
fn serve_stdio_hot_switches_branches_renames_and_deletes_active_session() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap();
    std::fs::write(dir.path().join("note.txt"), "initial\n").unwrap();

    // Seed a session on disk and point last_session at it.
    {
        let s = Session::open(dir.path(), "main", Options::default()).unwrap();
        let _ = session::write_last_session(dir.path(), "main");
        drop(s);
    }

    let mut child = Command::new(sh_bin())
        .args(["serve", "--stdio", "--root", root])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn serve --stdio");

    {
        let mut stdin = child.stdin.take().unwrap();
        let cmds = [
            json!({"cmd": "list_sessions"}),
            json!({"cmd": "new_session", "name": "feature", "title": "Feature work"}),
            json!({"cmd": "update_session", "pinned": true}),
            json!({"cmd": "rename_session", "new_name": "feature-v2"}),
            json!({"cmd": "switch_session", "name": "main"}),
            json!({"cmd": "delete_session", "name": "feature-v2", "force": true}),
            json!({"cmd": "quit"}),
        ];
        for c in cmds {
            writeln!(stdin, "{c}").unwrap();
        }
        stdin.flush().unwrap();
    }

    let output = child.wait_with_output().expect("wait serve --stdio");
    assert!(
        output.status.success(),
        "serve --stdio failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let events: Vec<Value> = stdout
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect();

    assert!(events
        .iter()
        .any(|e| e["event"] == "session_ready" && e["session"] == "main"));
    assert!(events
        .iter()
        .any(|e| e["event"] == "session_action" && e["action"] == "new" && e["status"] == "ok"));
    assert!(events
        .iter()
        .any(|e| e["event"] == "session_ready" && e["session"] == "feature-v2" && e["renamed_from"] == "feature"));
    assert!(events
        .iter()
        .any(|e| e["event"] == "session_action" && e["action"] == "delete" && e["status"] == "ok"));
    assert!(!dir.path().join(".sourceharness/sessions/feature-v2").exists());
    assert_eq!(session::read_last_session(dir.path()).as_deref(), Some("main"));
}

#[test]
fn cli_version_strict_flags_order_independence_and_default_prune_policy() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_str().unwrap();

    // --version and -V report package version
    let (ok, stdout, stderr) = run_sh(&["--version"]);
    assert!(ok, "--version failed: {stderr}");
    assert!(stdout.contains(env!("CARGO_PKG_VERSION")), "{stdout}");
    let (ok, stdout, _) = run_sh(&["-V"]);
    assert!(ok);
    assert!(stdout.contains(env!("CARGO_PKG_VERSION")), "{stdout}");

    // Unknown flags fail with usage exit code 2 instead of being silently ignored
    let out = Command::new(sh_bin())
        .args(["session", "list", "--root", root, "--bogus"])
        .output()
        .expect("spawn source_harness");
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Unknown flag: --bogus"));

    let out = Command::new(sh_bin())
        .args(["agent", "--root", root, "--propmt", "hi"])
        .output()
        .expect("spawn source_harness");
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("Unknown flag: --propmt"));

    // Flag-order independence: `session --root <dir> list` works identically to `session list --root <dir>`
    let (ok, _, stderr) = run_sh(&["session", "--root", root, "new", "--name", "demo"]);
    assert!(ok, "flag-before-subcommand new failed: {stderr}");
    let (ok, stdout, stderr) = run_sh(&["session", "--root", root, "list", "--json"]);
    assert!(ok, "flag-before-subcommand list failed: {stderr}");
    let list: Vec<Value> = serde_json::from_str(&stdout).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["name"], "demo");

    // `session show --session <name>` works as well as positional `<name>`
    let (ok, stdout, stderr) = run_sh(&["session", "show", "--root", root, "--session", "demo", "--json"]);
    assert!(ok, "session show --session failed: {stderr}");
    let detail: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(detail["name"], "demo");

    // `session prune --dry-run` with no explicit criteria uses default policy cleanly
    let (ok, stdout, stderr) = run_sh(&["session", "prune", "--root", root, "--dry-run", "--json"]);
    assert!(ok, "default prune policy failed: {stderr}");
    let report: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["dry_run"], true);
    assert!(report.get("pruned_request_blobs").is_some());
}

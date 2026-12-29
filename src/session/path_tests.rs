use super::compact;
use super::journal::Journal;
use super::tools::read;
use crate::workspace::{WorkspaceConfig, WorkspaceContext};
use serde_json::{json, Value};
use std::fs;

fn next_operation() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!("1.1.{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

fn edit(ctx: &WorkspaceContext, journal: &mut Journal, path: &str, old: &str, new: &str) -> Value {
    compact::modify(
        ctx, journal, 1, &next_operation(), "edit",
        &json!({"path": path, "changes": [{"old_text": old, "new_text": new}]}),
    ).unwrap()
}

fn write_file(ctx: &WorkspaceContext, journal: &mut Journal, path: &str, content: &str) -> Value {
    compact::modify(
        ctx, journal, 1, &next_operation(), "write",
        &json!({"path": path, "content": content}),
    ).unwrap()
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
fn edit_accepts_absolute_path_inside_workspace() {
    let root = tempfile::tempdir().unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();
    fs::write(ctx.root().join("note.txt"), "before\n").unwrap();

    let absolute = ctx.root().join("note.txt");
    let result = edit(&ctx, &mut journal, absolute.to_str().unwrap(), "before", "after");
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(fs::read_to_string(absolute).unwrap(), "after\n");
    assert!(journal.events.iter().any(|event| event.kind == "edit_receipt"));
}

#[test]
fn write_accepts_absolute_path_with_missing_parents() {
    let root = tempfile::tempdir().unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();

    let absolute = ctx.root().join("nested/deep/new.txt");
    let result = write_file(&ctx, &mut journal, absolute.to_str().unwrap(), "created\n");
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(result["outcome"], "committed", "{result}");
    assert_eq!(fs::read_to_string(&absolute).unwrap(), "created\n");
}

#[test]
fn edit_and_write_allow_absolute_paths_outside_workspace_while_blocking_relative_escapes() {
    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("workspace");
    let sibling = parent.path().join("sibling");
    fs::create_dir_all(&root).unwrap();
    fs::create_dir_all(&sibling).unwrap();
    fs::write(sibling.join("note.txt"), "external\n").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(&root)).unwrap();
    let mut journal = Journal::open(&root.join(".sourceharness")).unwrap();

    let existing = sibling.join("note.txt");
    let result = edit(&ctx, &mut journal, existing.to_str().unwrap(), "external", "changed");
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(fs::read_to_string(&existing).unwrap(), "changed\n");

    let missing = sibling.join("nested/deep/new.txt");
    let result = write_file(&ctx, &mut journal, missing.to_str().unwrap(), "created\n");
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(fs::read_to_string(&missing).unwrap(), "created\n");

    // External pattern search on an absolute directory outside the workspace works too.
    let search = read(
        &ctx, &mut journal, 1,
        &json!({"path": sibling.to_str().unwrap(), "pattern": "changed"}),
    ).unwrap();
    assert_eq!(search["status"], "ok", "{search}");
    assert!(search["content"].as_str().unwrap().contains("changed"), "{search}");

    // External reserved directories stay blocked.
    fs::create_dir_all(sibling.join(".git")).unwrap();
    fs::write(sibling.join(".git/config"), "bare = false\n").unwrap();
    let git_cfg = sibling.join(".git/config");
    let blocked = edit(&ctx, &mut journal, git_cfg.to_str().unwrap(), "false", "true");
    assert_eq!(blocked["code"], "INVALID_PATH", "{blocked}");

    // Relative '..' paths resolve cleanly to the sibling file.
    let relative = read(
        &ctx, &mut journal, 1,
        &json!({"path": "../sibling/note.txt"}),
    ).unwrap();
    assert_eq!(relative["status"], "ok", "{relative}");
}

#[test]
fn read_allows_workspace_skill_files_while_edit_and_write_stay_blocked() {
    let root = tempfile::tempdir().unwrap();
    let skill = root.path().join(".sourceharness/skills/demo");
    fs::create_dir_all(&skill).unwrap();
    fs::write(skill.join("SKILL.md"), "---\nname: demo\ndescription: Demo.\n---\nBODY\n").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness/sessions/skill")).unwrap();

    let relative = read(&ctx, &mut journal, 1, &json!({"path": ".sourceharness/skills/demo/SKILL.md"})).unwrap();
    assert_eq!(relative["status"], "ok", "{relative}");
    assert!(relative["content"].as_str().unwrap().contains("BODY"), "{relative}");

    let absolute = skill.join("SKILL.md").to_string_lossy().into_owned();
    let abs = read(&ctx, &mut journal, 1, &json!({"path": absolute})).unwrap();
    assert_eq!(abs["status"], "ok", "{abs}");

    let blocked = edit(&ctx, &mut journal, ".sourceharness/skills/demo/SKILL.md", "BODY", "CHANGED");
    assert_eq!(blocked["code"], "INVALID_PATH", "{blocked}");
}

#[test]
fn edit_and_write_reject_reserved_directories_by_absolute_path() {
    let root = tempfile::tempdir().unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();
    fs::create_dir_all(ctx.root().join(".git")).unwrap();
    fs::write(ctx.root().join(".git/config"), "gitdir: .\n").unwrap();

    let config = ctx.root().join(".git/config");
    let result = edit(&ctx, &mut journal, config.to_str().unwrap(), "gitdir", "gitdir");
    assert_eq!(result["code"], "INVALID_PATH", "{result}");
    assert_eq!(fs::read_to_string(&config).unwrap(), "gitdir: .\n");

    let env = ctx.root().join(".env");
    let result = write_file(&ctx, &mut journal, env.to_str().unwrap(), "SECRET=1\n");
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(fs::read_to_string(&env).unwrap(), "SECRET=1\n");
}

#[test]
fn absolute_workspace_root_is_rejected_by_edit_and_write() {
    let root = tempfile::tempdir().unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();
    let absolute = ctx.root().to_str().unwrap();

    let result = edit(&ctx, &mut journal, absolute, "a", "b");
    assert_eq!(result["status"], "error", "{result}");
    let result = write_file(&ctx, &mut journal, absolute, "x");
    assert_eq!(result["status"], "error", "{result}");
    assert!(ctx.root().is_dir());
}

#[test]
fn read_history_accepts_absolute_paths_inside_workspace() {
    let root = tempfile::tempdir().unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();
    fs::write(ctx.root().join("note.txt"), "before\n").unwrap();
    let changed = edit(&ctx, &mut journal, "note.txt", "before", "after");
    assert_eq!(changed["status"], "ok", "{changed}");

    let absolute_file = ctx.root().join("note.txt");
    let history = compact::read(
        &ctx, &mut journal, 2,
        &json!({"history": true, "path": absolute_file.to_str().unwrap()}),
    ).unwrap();
    assert_eq!(history["status"], "ok", "{history}");
    let content = history["content"].as_str().unwrap();
    assert!(content.contains("note.txt"), "{content}");

    let absolute_root = ctx.root().to_str().unwrap();
    let history = compact::read(
        &ctx, &mut journal, 3,
        &json!({"history": true, "path": absolute_root}),
    ).unwrap();
    assert_eq!(history["status"], "ok", "{history}");
}

#[cfg(not(windows))]
#[test]
fn non_windows_exec_description_is_posix_sh() {
    let defs = compact::definitions(&crate::config::RuntimeLimits::default());
    let exec = defs.iter().find(|def| def["name"] == "exec").unwrap();
    let desc = exec["description"].as_str().unwrap();
    assert!(desc.contains("bash"), "{desc}");
    assert!(desc.contains("/bin/sh"), "{desc}");
    assert!(desc.contains("automatically stripped"), "{desc}");
    assert!(!desc.contains("allow_large_scan"), "{desc}");
    assert!(!desc.contains("allow_suite_pipe"), "{desc}");
    assert!(!desc.contains("argv="), "{desc}");
    assert!(!desc.contains("built-in cross-platform shell"), "{desc}");
    assert!(!desc.contains("pipeline_stage_failures"), "{desc}");
}

#[test]
fn miswritten_argument_names_get_targeted_errors() {
    let root = tempfile::tempdir().unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();
    fs::write(root.path().join("demo.txt"), "one\ntwo\nthree\n").unwrap();

    let read_err = read(&ctx, &mut journal, 1, &json!({"path": "demo.txt", "start_line": 1, "end_line_r": 2})).unwrap();
    assert_eq!(read_err["code"], "INVALID_ARGUMENT", "{read_err}");
    assert!(read_err["reason"].as_str().unwrap().contains("end_line"), "{read_err}");

    let limits = crate::config::RuntimeLimits::default();
    let exec_err = super::exec::run(
        &ctx, &mut journal, 1, "1.1.1", &json!({"command": "echo hi", "timeout_ms": 5000}),
        &mut crate::transport::NoopRunObserver, None, &limits,
    ).unwrap();
    assert_eq!(exec_err["code"], "INVALID_ARGUMENT", "{exec_err}");
    assert!(exec_err["reason"].as_str().unwrap().contains("timeout_seconds"), "{exec_err}");

    let input_err = super::exec::run(
        &ctx, &mut journal, 1, "1.2.1", &json!({"input": "echo hi"}),
        &mut crate::transport::NoopRunObserver, None, &limits,
    ).unwrap();
    assert_eq!(input_err["code"], "INVALID_ARGUMENT", "{input_err}");
    assert!(input_err["reason"].as_str().unwrap().contains("command"), "{input_err}");
}

#[test]
fn edit_files_accepts_json_stringified_array() {
    let root = tempfile::tempdir().unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();
    fs::write(ctx.root().join("a.txt"), "hello\n").unwrap();
    let raw_files = json!([{"path": "a.txt", "changes": [{"old_text": "hello", "new_text": "world"}]}]).to_string();
    let result = compact::modify(
        &ctx, &mut journal, 1, "1.1.1", "edit",
        &json!({"files": raw_files}),
    ).unwrap();
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(fs::read_to_string(ctx.root().join("a.txt")).unwrap(), "world\n");
}

#[test]
fn stale_revision_does_not_mask_ambiguous_or_missing_anchors() {
    let root = tempfile::tempdir().unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();
    let path = root.path().join("dup.txt");
    fs::write(&path, "alpha\nneedle\nbeta\nneedle\n").unwrap();

    let observed = read(&ctx, &mut journal, 1, &json!({"path":"dup.txt"})).unwrap();
    assert_eq!(observed["status"], "ok", "{observed}");
    journal.append(1, "tool_result", json!({
        "operation":"1.1.0","round":1,"call_id":"read-1","name":"read","status":"ok",
        "live_observation":true,
        "source": observed["source"],
        "revision": observed["revision"],
    })).unwrap();

    // A live change after the read makes the observed revision stale.
    fs::write(&path, "alpha\nneedle\nbeta\nneedle\ngamma\n").unwrap();

    let ambiguous = compact::modify(
        &ctx, &mut journal, 1, &next_operation(), "edit",
        &json!({"path":"dup.txt","changes":[{"old_text":"needle","new_text":"pin"}]}),
    ).unwrap();
    assert_eq!(ambiguous["code"], "AMBIGUOUS_MATCH", "{ambiguous}");
    assert_eq!(ambiguous["match_lines"], json!([2, 4]), "{ambiguous}");
    assert!(ambiguous["current_revision"].is_string(), "{ambiguous}");

    // A genuinely missing anchor under the same stale revision still becomes
    // REVISION_CONFLICT, not TEXT_NOT_FOUND.
    let missing = compact::modify(
        &ctx, &mut journal, 1, &next_operation(), "edit",
        &json!({"path":"dup.txt","changes":[{"old_text":"absent","new_text":"pin"}]}),
    ).unwrap();
    assert_eq!(missing["code"], "REVISION_CONFLICT", "{missing}");
}

#[test]
fn edit_fuzzy_matches_trailing_whitespace_and_unicode_dash() {
    let root = tempfile::tempdir().unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();
    let path = root.path().join("notes.txt");
    fs::write(&path, "Read lines 1\u{2013}2.   \nkeep\n").unwrap();

    let result = edit(&ctx, &mut journal, "notes.txt", "Read lines 1-2.", "Read lines 3-4.");
    assert_eq!(result["status"], "ok", "{result}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "Read lines 3-4.\nkeep\n");
}

#[test]
fn edit_fuzzy_still_rejects_ambiguous_matches() {
    let root = tempfile::tempdir().unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();
    let path = root.path().join("notes.txt");
    fs::write(&path, "alpha \u{2013} beta  \nalpha \u{2013} beta\n").unwrap();

    let result = edit(&ctx, &mut journal, "notes.txt", "alpha - beta", "gamma");
    assert_eq!(result["code"], "AMBIGUOUS_MATCH", "{result}");
    assert_eq!(result["match_lines"], json!([1, 2]), "{result}");
    assert_eq!(result["match_byte_starts"].as_array().unwrap().len(), 2, "{result}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "alpha \u{2013} beta  \nalpha \u{2013} beta\n");
}

#[test]
fn edit_fuzzy_does_not_ignore_leading_indentation() {
    let root = tempfile::tempdir().unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();
    let path = root.path().join("notes.txt");
    fs::write(&path, "  alpha \u{2013} beta\n").unwrap();

    let result = edit(&ctx, &mut journal, "notes.txt", "alpha - beta", "gamma");
    assert_eq!(result["code"], "TEXT_NOT_FOUND", "{result}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "  alpha \u{2013} beta\n");
}

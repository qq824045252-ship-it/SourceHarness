use super::compact;
use super::journal::Journal;
use super::tools::read;
use crate::workspace::{WorkspaceConfig, WorkspaceContext};
use serde_json::{json, Value};
use std::fs;

fn edit(ctx: &WorkspaceContext, journal: &mut Journal, path: &str, old: &str, new: &str) -> Value {
    compact::modify(
        ctx, journal, 1, "1.1.1", "edit",
        &json!({"path": path, "changes": [{"old_text": old, "new_text": new}]}),
    ).unwrap()
}

fn write_file(ctx: &WorkspaceContext, journal: &mut Journal, path: &str, content: &str) -> Value {
    compact::modify(
        ctx, journal, 1, "1.1.2", "write",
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
fn edit_and_write_reject_absolute_paths_outside_workspace() {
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
    assert_eq!(result["code"], "INVALID_PATH", "{result}");
    assert!(result["reason"].as_str().unwrap().contains("use exec"), "{result}");
    assert!(result["reason"].as_str().unwrap().contains(&ctx.root().display().to_string()), "{result}");
    assert_eq!(fs::read_to_string(&existing).unwrap(), "external\n");

    let missing = sibling.join("nested/new.txt");
    let result = write_file(&ctx, &mut journal, missing.to_str().unwrap(), "x");
    assert_eq!(result["code"], "INVALID_PATH", "{result}");
    assert!(result["reason"].as_str().unwrap().contains("use exec"), "{result}");
    assert!(result["reason"].as_str().unwrap().contains(&ctx.root().display().to_string()), "{result}");
    assert!(!sibling.join("nested").exists());

    let relative = read(
        &ctx, &mut journal, 1,
        &json!({"path": "../sibling/note.txt"}),
    ).unwrap();
    assert_eq!(relative["code"], "INVALID_PATH", "{relative}");
    assert!(relative["reason"].as_str().unwrap().contains("absolute path"), "{relative}");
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
    assert_eq!(result["code"], "INVALID_PATH", "{result}");
    assert!(!env.exists());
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

#[cfg(unix)]
#[test]
fn absolute_edit_rejects_a_symlink_that_leaves_the_workspace() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("secret.txt");
    fs::write(&secret, "outside\n").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();
    std::os::unix::fs::symlink(&secret, ctx.root().join("link.txt")).unwrap();

    let link = ctx.root().join("link.txt");
    let result = edit(&ctx, &mut journal, link.to_str().unwrap(), "outside", "changed");
    assert_eq!(result["code"], "INVALID_PATH", "{result}");
    assert!(result["reason"].as_str().unwrap().contains("Symlink target leaves"), "{result}");
    assert!(result["reason"].as_str().unwrap().contains(&ctx.root().display().to_string()), "{result}");
    assert_eq!(fs::read_to_string(&secret).unwrap(), "outside\n");
}

#[cfg(not(windows))]
#[test]
fn non_windows_exec_description_is_posix_sh() {
    let defs = compact::definitions(false, &crate::config::RuntimeLimits::default());
    let exec = defs.iter().find(|def| def["name"] == "exec").unwrap();
    let desc = exec["description"].as_str().unwrap();
    assert!(desc.contains("/bin/sh"), "{desc}");
    assert!(desc.contains("allow_large_scan"), "{desc}");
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
fn tmp_write_gets_workspace_local_guidance_not_exec_escape() {
    let root = tempfile::tempdir().unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let mut journal = Journal::open(&root.path().join(".sourceharness")).unwrap();
    let result = write_file(&ctx, &mut journal, "/tmp/scratch.py", "print(1)\n");
    assert_eq!(result["code"], "INVALID_PATH", "{result}");
    let reason = result["reason"].as_str().unwrap();
    assert!(reason.contains("/tmp is outside the workspace root"), "{reason}");
    assert!(reason.contains("scripts/tmp-"), "{reason}");
    assert!(reason.contains(&ctx.root().display().to_string()), "{reason}");
    assert!(!reason.contains("use exec for external paths"), "{reason}");
}

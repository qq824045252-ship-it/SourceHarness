use super::*;

fn cmd(command: &str) -> Args {
    Args {
        command: Some(command.to_owned()),
        argv: None,
        timeout_seconds: None,
        stdin: None,
        allow_large_scan: false,
        allow_suite_pipe: false,
        background: false,
    }
}

fn ctx_with_heavy_dirs() -> (tempfile::TempDir, WorkspaceContext) {
    let dir = tempfile::tempdir().unwrap();
    for name in ["artifacts", "build", "src"] {
        std::fs::create_dir_all(dir.path().join(name)).unwrap();
    }
    let ctx = WorkspaceContext::new(crate::workspace::WorkspaceConfig::with_root(dir.path())).unwrap();
    (dir, ctx)
}

fn scan_dirs(ctx: &WorkspaceContext, command: &str) -> Option<Vec<String>> {
    recursive_ignored_scan(ctx, &cmd(command)).map(|scan| scan.directories)
}

fn dirs(items: &[&str]) -> Option<Vec<String>> {
    Some(items.iter().map(|s| s.to_string()).collect())
}

#[test]
fn unignored_heavy_directories_are_reported_together() {
    let (_dir, ctx) = ctx_with_heavy_dirs();
    let scan = recursive_ignored_scan(&ctx, &cmd("grep -rn foo .")).unwrap();
    assert_eq!(scan.directories, vec!["artifacts".to_owned(), "build".to_owned()]);
    assert_eq!(scan.tool, ScanTool::Grep);

    let reply = preflight_command(&ctx, &cmd("grep -rn foo .")).unwrap();
    assert_eq!(reply["code"], "EXEC_IGNORED_DIRECTORY", "{reply}");
    assert_eq!(reply["directory"], "artifacts", "{reply}");
    assert_eq!(reply["directories"], serde_json::json!(["artifacts", "build"]), "{reply}");
    let reason = reply["reason"].as_str().unwrap();
    assert!(reason.contains("`artifacts`") && reason.contains("`build`"), "{reason}");
}

#[test]
fn ripgrep_negative_globs_are_honored_in_all_forms() {
    let (_dir, ctx) = ctx_with_heavy_dirs();
    for command in [
        "rg -g '!artifacts/**' -g '!build/**' foo .",
        "rg --glob '!artifacts/**' --glob '!build/**' foo .",
        "rg --glob=!artifacts/** --glob=!build/** foo .",
        "rg -g!artifacts/** -g!build/** foo .",
        "rg --iglob '!artifacts/**' --iglob '!build/**' foo .",
        "rg --iglob=!artifacts/** --iglob=!build/** foo .",
        "rg -g '!{artifacts,build}/**' foo .",
        "rg -u -g '!artifacts/**' -g '!build/**' foo .",
    ] {
        assert_eq!(scan_dirs(&ctx, command), None, "{command}");
    }

    // Positive globs and nested rules never authorize skipping root-level dirs.
    assert_eq!(scan_dirs(&ctx, "rg -g '*.rs' foo ."), dirs(&["artifacts", "build"]));
    assert_eq!(scan_dirs(&ctx, "rg -g '!src/artifacts/**' foo ."), dirs(&["artifacts", "build"]));
    assert_eq!(scan_dirs(&ctx, "rg -g '!artifacts/**' foo ."), dirs(&["build"]));
}

#[test]
fn ripgrep_absolute_root_path_keeps_kind_and_exclusions() {
    let (_dir, ctx) = ctx_with_heavy_dirs();
    let root = ctx.root().display().to_string();
    assert_eq!(scan_dirs(&ctx, &format!("rg foo \"{root}\"")), dirs(&["artifacts", "build"]));
    assert_eq!(
        scan_dirs(&ctx, &format!("rg -g '!artifacts/**' -g '!build/**' foo \"{root}\"")),
        None
    );
}

#[test]
fn grep_exclude_dir_forms_and_file_exclude() {
    let (_dir, ctx) = ctx_with_heavy_dirs();
    for command in [
        "grep -rn --exclude-dir artifacts --exclude-dir build foo .",
        "grep -rn --exclude-dir 'artifacts' --exclude-dir 'build' foo .",
        "grep -rn --exclude-dir={artifacts,build} foo .",
    ] {
        assert_eq!(scan_dirs(&ctx, command), None, "{command}");
    }
    assert_eq!(
        scan_dirs(&ctx, "grep -rn --exclude-dir={artifacts} foo ."),
        dirs(&["build"])
    );
    // `--exclude` filters file patterns and must not exclude directories.
    assert_eq!(
        scan_dirs(&ctx, "grep -rn --exclude=artifacts --exclude=build foo ."),
        dirs(&["artifacts", "build"])
    );
}

#[test]
fn exclusion_reply_suggests_only_the_active_command_syntax() {
    let (_dir, ctx) = ctx_with_heavy_dirs();
    let reason = |command: &str| {
        preflight_command(&ctx, &cmd(command)).unwrap()["reason"].as_str().unwrap().to_owned()
    };

    let rg = reason("rg foo .");
    assert!(rg.contains("-g '!artifacts/**' -g '!build/**'"), "{rg}");
    assert!(!rg.contains("--exclude-dir"), "{rg}");
    assert!(!rg.contains("-path ./"), "{rg}");

    let grep = reason("grep -rn foo .");
    assert!(grep.contains("--exclude-dir=artifacts --exclude-dir=build"), "{grep}");
    assert!(grep.contains("Narrow the target path"), "{grep}");
    assert!(!grep.contains("-g '!"), "{grep}");
    assert!(!grep.contains("-path ./"), "{grep}");

    let find = reason("find . -name '*.rs'");
    assert!(find.contains("-path ./artifacts -prune -o -path ./build -prune"), "{find}");
    assert!(!find.contains("-g '!"), "{find}");
    assert!(!find.contains("--exclude-dir"), "{find}");

    let du = reason("du -sh .");
    assert!(du.contains("allow_large_scan=true"), "{du}");
    assert!(!du.contains("-g '!"), "{du}");
    assert!(!du.contains("--exclude-dir"), "{du}");
}

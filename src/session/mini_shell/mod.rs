//! Pure-synchronous, zero-dependency POSIX mini-shell for `exec` on Windows.
//!
//! Parses and executes the high-frequency POSIX command subset directly via
//! `Command::new` + [`super::runner::ChildGuard`] without spawning `cmd.exe` or
//! PowerShell:
//! - single/double quotes and backslash escapes
//! - `$VAR` / `${VAR}` expansion and inline `KEY=VAL` assignments
//! - `&&`, `||`, `;` sequencing and `|` pipelines
//! - `<`, `>`, `>>`, `2>`, `2>>`, `2>&1` redirections (`/dev/null` and `nul`)
//! - builtins: `cd`, `export`, `unset`, `pwd`, `echo`, `true`, `false`
//!
//! Also handles `~` home expansion, zero-dependency path globs (`*`, `?`, `**`),
//! and MSYS `/<drive>/...` path normalization on Windows while keeping `$PWD`
//! synchronized to native OS paths.
//!
//! Commands outside this subset return a typed [`Fallback`] so `runner::run`
//! routes Windows `cmd` constructs (`%VAR%`, `start`, `dir`, ...) to `cmd.exe`
//! and complex POSIX constructs (`for`/`if`, `$(...)`, `<<`, subshells, `&`)
//! to Git Bash.

mod eval;
mod parser;

use super::runner::RunOutcome;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fallback {
    /// Native Windows `cmd.exe` construct (`%VAR%`, `start`, `dir`, ...).
    Cmd,
    /// Complex POSIX construct (`for`/`if`, `$(...)`, globs, streaming pipes, ...).
    Posix,
}

pub(super) enum ExecAttempt {
    Ran(RunOutcome),
    // The reason is matched only by the Windows dispatch in `runner::run`; on unix
    // `mini_shell` is compiled for its own unit tests, which never inspect it.
    #[cfg_attr(not(windows), allow(dead_code))]
    Fallback(Fallback),
}

pub(super) use eval::try_run;

#[cfg(test)]
mod tests {
    use super::super::runner::RunSpec;
    use super::eval::*;
    use super::parser::*;
    use super::*;
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::time::Duration;

    #[test]
    fn routes_posix_vs_cmd_fallbacks_cleanly() {
        assert!(parse_script("FOO=1 python -c 'print(\"hi\")' && echo ok").is_ok());
        assert!(parse_script("cd sub && npm run build 2>&1").is_ok());
        assert!(parse_script("echo hi | cat").is_ok());
        assert!(parse_script("PATH=~/.cargo/bin:$PATH cargo check 2>&1 | tail -n 20").is_ok());
        assert!(parse_script("ls src/*.rs").is_ok());
        assert_eq!(
            parse_script("start /B ping -n 5 127.0.0.1 & echo done").unwrap_err(),
            Fallback::Cmd
        );
        assert_eq!(
            parse_script("echo %CI%").unwrap_err(),
            Fallback::Cmd
        );
        assert_eq!(
            parse_script("for f in a b; do echo $f; done").unwrap_err(),
            Fallback::Posix
        );
        assert_eq!(
            parse_script("echo $(pwd)").unwrap_err(),
            Fallback::Posix
        );
    }

    #[test]
    fn executes_builtins_env_cd_and_redirections_without_host_shell() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("sub")).unwrap();
        let ExecAttempt::Ran(out) = try_run(
            &mut RunSpec {
                launch: super::super::runner::Launch::Shell(""),
                cwd: dir.path(),
                timeout: Duration::from_secs(5),
                poll_interval: Duration::from_millis(10),
                stdin: None,
                stream_limit: 64 * 1024,
                env_overrides: &[],
                cancel: None,
                on_progress: None,
            },
            "export GREET='hello world' && cd sub && echo \"$GREET\" > out.txt && echo done",
        )
        .unwrap() else {
            panic!("should execute inside mini_shell");
        };
        assert_eq!(out.backend, "mini_shell");
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "done\n");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("sub/out.txt")).unwrap(),
            "hello world\n"
        );
    }

    #[test]
    fn masked_pipeline_stage_failure_is_reported_without_changing_exit() {
        let dir = tempfile::tempdir().unwrap();
        let ExecAttempt::Ran(out) = try_run(
            &mut RunSpec {
                launch: super::super::runner::Launch::Shell(""),
                cwd: dir.path(),
                timeout: Duration::from_secs(5),
                poll_interval: Duration::from_millis(10),
                stdin: None,
                stream_limit: 64 * 1024,
                env_overrides: &[],
                cancel: None,
                on_progress: None,
            },
            "false | echo masked && echo DONE",
        )
        .unwrap() else {
            panic!("should execute inside mini_shell");
        };
        assert_eq!(out.backend, "mini_shell");
        // POSIX semantics stay intact: the final exit code is still 0.
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(out.stage_failures.len(), 1);
        assert_eq!(out.stage_failures[0].command, "false");
        assert_eq!(out.stage_failures[0].exit_code, Some(1));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("masked"), "{stdout}");
        assert!(stdout.contains("DONE"), "{stdout}");
    }

    #[test]
    fn clean_or_failing_final_pipelines_report_no_stage_failures() {
        let dir = tempfile::tempdir().unwrap();
        for (command, expected_exit) in [("true | echo ok", Some(0)), ("echo hi | false", Some(1))] {
            let ExecAttempt::Ran(out) = try_run(
                &mut RunSpec {
                    launch: super::super::runner::Launch::Shell(""),
                    cwd: dir.path(),
                    timeout: Duration::from_secs(5),
                    poll_interval: Duration::from_millis(10),
                    stdin: None,
                    stream_limit: 64 * 1024,
                    env_overrides: &[],
                    cancel: None,
                    on_progress: None,
                },
                command,
            )
            .unwrap() else {
                panic!("should execute inside mini_shell");
            };
            assert_eq!(out.exit_code, expected_exit, "{command}");
            assert!(out.stage_failures.is_empty(), "{command}: {:?}", out.stage_failures);
        }
    }

    #[test]
    fn respects_and_or_short_circuit_semantics() {
        let dir = tempfile::tempdir().unwrap();
        let ExecAttempt::Ran(out) = try_run(
            &mut RunSpec {
                launch: super::super::runner::Launch::Shell(""),
                cwd: dir.path(),
                timeout: Duration::from_secs(5),
                poll_interval: Duration::from_millis(10),
                stdin: None,
                stream_limit: 64 * 1024,
                env_overrides: &[],
                cancel: None,
                on_progress: None,
            },
            "false && echo skipped || echo recovered",
        )
        .unwrap() else {
            panic!("should execute inside mini_shell");
        };
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "recovered\n");
    }

    #[test]
    fn expands_tilde_globs_and_keeps_pwd_synced() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/b.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "").unwrap();
        std::fs::write(dir.path().join("src/.hidden.rs"), "").unwrap();

        let home_override = vec![("HOME".to_owned(), "/fake/home".to_owned())];
        let ExecAttempt::Ran(out) = try_run(
            &mut RunSpec {
                launch: super::super::runner::Launch::Shell(""),
                cwd: dir.path(),
                timeout: Duration::from_secs(5),
                poll_interval: Duration::from_millis(10),
                stdin: None,
                stream_limit: 64 * 1024,
                env_overrides: &home_override,
                cancel: None,
                on_progress: None,
            },
            "echo ~/.cargo/bin && echo '~' && echo src/*.rs && echo src/*.missing && cd src && echo $PWD",
        )
        .unwrap() else {
            panic!("should execute inside mini_shell");
        };
        assert_eq!(out.exit_code, Some(0));
        let lines: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
        assert_eq!(lines[0], "/fake/home/.cargo/bin");
        assert_eq!(lines[1], "~");
        assert_eq!(lines[2], "src/a.rs src/b.rs");
        assert_eq!(lines[3], "src/*.missing");
        assert!(lines[4].ends_with("src"), "PWD should track cd: {}", lines[4]);
    }

    #[test]
    fn normalizes_msys_drive_paths() {
        assert_eq!(normalize_msys_drive_path("/c/Users/dev/repo").as_deref(), Some("C:\\Users\\dev\\repo"));
        assert_eq!(normalize_msys_drive_path("/d/").as_deref(), Some("D:\\"));
        assert_eq!(normalize_msys_drive_path("/c").as_deref(), Some("C:\\"));
        assert_eq!(normalize_msys_drive_path("/usr/bin/env"), None);
        assert_eq!(normalize_msys_drive_path("relative/path"), None);
    }

    #[test]
    fn normalizes_tmp_paths_into_temp_dir() {
        let base = Path::new("C:\\Users\\dev\\AppData\\Local\\Temp");
        assert_eq!(
            normalize_tmp_path("/tmp", base).as_deref(),
            Some(base.to_string_lossy().as_ref())
        );
        assert_eq!(
            normalize_tmp_path("/tmp/", base).as_deref(),
            Some(base.to_string_lossy().as_ref())
        );
        assert_eq!(
            normalize_tmp_path("/tmp/an.py", base),
            Some(base.join("an.py").display().to_string())
        );
        assert_eq!(
            normalize_tmp_path("/tmp/sub/a.txt", base),
            Some(base.join("sub").join("a.txt").display().to_string())
        );
        assert_eq!(normalize_tmp_path("/tmpfoo", base), None);
        assert_eq!(normalize_tmp_path("/var/tmp/a.txt", base), None);
        assert_eq!(normalize_tmp_path("tmp/a.txt", base), None);
    }

    #[test]
    fn redirection_open_failure_returns_exit_1_instead_of_bubbling_err() {
        let dir = tempfile::tempdir().unwrap();
        let make_spec = || RunSpec {
            launch: super::super::runner::Launch::Shell(""),
            cwd: dir.path(),
            timeout: Duration::from_secs(5),
            poll_interval: Duration::from_millis(10),
            stdin: None,
            stream_limit: 64 * 1024,
            env_overrides: &[],
            cancel: None,
            on_progress: None,
        };

        // Builtin redirection to a missing parent directory returns exit 1 + stderr.
        let ExecAttempt::Ran(builtin_fail) =
            try_run(&mut make_spec(), "echo hi > no_such_dir/out.txt").unwrap()
        else {
            panic!("builtin redir failure should run inside mini_shell");
        };
        assert_eq!(builtin_fail.exit_code, Some(1));
        assert!(
            String::from_utf8_lossy(&builtin_fail.stderr).contains("no_such_dir/out.txt"),
            "stderr={}",
            String::from_utf8_lossy(&builtin_fail.stderr)
        );

        // Short-circuit `||` recovers after a failed builtin redirection.
        let ExecAttempt::Ran(recovered) =
            try_run(&mut make_spec(), "echo hi > no_such_dir/out.txt || echo recovered").unwrap()
        else {
            panic!("builtin redir fallback should run inside mini_shell");
        };
        assert_eq!(recovered.exit_code, Some(0));
        assert_eq!(String::from_utf8_lossy(&recovered.stdout), "recovered\n");
        assert!(!recovered.stderr.is_empty());

        // Pipeline external command redirection failure also returns exit 1 + stderr.
        let py = if cfg!(windows) { "python" } else { "python3" };
        let ExecAttempt::Ran(pipe_out_fail) = try_run(
            &mut make_spec(),
            &format!("{py} -c 'print(1)' > no_such_dir/out.txt"),
        )
        .unwrap()
        else {
            panic!("pipeline redir failure should run inside mini_shell");
        };
        assert_eq!(pipe_out_fail.exit_code, Some(1));
        assert!(
            String::from_utf8_lossy(&pipe_out_fail.stderr).contains("no_such_dir/out.txt"),
            "stderr={}",
            String::from_utf8_lossy(&pipe_out_fail.stderr)
        );

        let ExecAttempt::Ran(pipe_in_fail) = try_run(
            &mut make_spec(),
            &format!("{py} -c 'print(1)' < missing_input_file.txt"),
        )
        .unwrap()
        else {
            panic!("pipeline stdin redir failure should run inside mini_shell");
        };
        assert_eq!(pipe_in_fail.exit_code, Some(1));
        assert!(
            String::from_utf8_lossy(&pipe_in_fail.stderr).contains("missing_input_file.txt"),
            "stderr={}",
            String::from_utf8_lossy(&pipe_in_fail.stderr)
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_tmp_redirection_targets_system_temp_dir() {
        let dir = tempfile::tempdir().unwrap();
        let unique = format!(
            "sh_mini_shell_tmp_{}_{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let expected_path = crate::workspace::strip_verbatim_prefix(std::env::temp_dir()).join(&unique);
        let ExecAttempt::Ran(out) = try_run(
            &mut RunSpec {
                launch: super::super::runner::Launch::Shell(""),
                cwd: dir.path(),
                timeout: Duration::from_secs(5),
                poll_interval: Duration::from_millis(10),
                stdin: None,
                stream_limit: 64 * 1024,
                env_overrides: &[],
                cancel: None,
                on_progress: None,
            },
            &format!("echo ok > /tmp/{unique}"),
        )
        .unwrap()
        else {
            panic!("tmp redirection should execute inside mini_shell");
        };
        assert_eq!(out.exit_code, Some(0), "stderr={}", String::from_utf8_lossy(&out.stderr));
        let content = std::fs::read_to_string(&expected_path).unwrap();
        let _ = std::fs::remove_file(&expected_path);
        assert_eq!(content, "ok\n");
    }

    #[test]
    fn detects_msys_quote_fallback_before_side_effects() {
        assert!(arg_triggers_msys_quote_bug(r#"temp_dir()\|join("ws\|fixed"#));
        assert!(arg_triggers_msys_quote_bug(r#"session.lock\|\.lock""#));
        assert!(arg_triggers_msys_quote_bug(r#"Path::new("\.")"#));
        assert!(arg_triggers_msys_quote_bug(r#"trailing\"#));
        assert!(!arg_triggers_msys_quote_bug(r#"cfg(windows)\|cfg(unix)"#));
        assert!(!arg_triggers_msys_quote_bug("--include=*.rs"));

        // Simulate an MSYS2 usr/bin directory with msys-2.0.dll + grep binary.
        let dir = tempfile::tempdir().unwrap();
        let msys_bin = dir.path().join("usr").join("bin");
        std::fs::create_dir_all(&msys_bin).unwrap();
        std::fs::write(msys_bin.join("msys-2.0.dll"), b"").unwrap();
        let fake_grep = if cfg!(windows) {
            msys_bin.join("grep.exe")
        } else {
            msys_bin.join("grep")
        };
        std::fs::write(&fake_grep, b"").unwrap();

        let mut env = BTreeMap::new();
        env.insert("PATH".to_owned(), msys_bin.display().to_string());
        if cfg!(windows) {
            env.insert("PATHEXT".to_owned(), ".EXE;.CMD;.BAT".to_owned());
        }

        let grep_rel = if cfg!(windows) {
            "usr/bin/grep.exe"
        } else {
            "usr/bin/grep"
        };
        let risky = parse_script(&format!(
            "cd . && {grep_rel} -rn 'Path::new(\"\\.\")' --include=*.rs src/ | head -20"
        ))
        .unwrap();
        assert!(script_needs_msys_posix_fallback(&risky, dir.path(), &env));

        let safe = parse_script(&format!(
            "cd . && {grep_rel} -rn 'cfg(windows)' --include=*.rs src/ | head -20"
        ))
        .unwrap();
        assert!(!script_needs_msys_posix_fallback(&safe, dir.path(), &env));

        // Quoted wildcard passed to MSYS2 binary must fall back to git_bash so
        // MSYS2 runtime globify does not expand `"*.md"` against cwd.
        let fake_find = if cfg!(windows) {
            msys_bin.join("find.exe")
        } else {
            msys_bin.join("find")
        };
        std::fs::write(&fake_find, b"").unwrap();
        let find_rel = if cfg!(windows) {
            "usr/bin/find.exe"
        } else {
            "usr/bin/find"
        };
        let quoted_glob = parse_script(&format!(
            "{find_rel} . -maxdepth 2 -name \"*.md\" -not -path \"./.git/*\""
        ))
        .unwrap();
        assert!(script_needs_msys_posix_fallback(&quoted_glob, dir.path(), &env));
    }

    #[test]
    fn falls_back_to_posix_for_shell_keywords_and_builtins_like_time() {
        for cmd in [
            "time echo hi",
            "cd . ; time cargo --version",
            "printf '%s\\n' ok",
            "test -f Cargo.toml && echo yes",
            "[ -f Cargo.toml ] && echo yes",
            "[[ -f Cargo.toml ]] && echo yes",
            "command -v python",
            "builtin echo ok",
        ] {
            assert_eq!(
                parse_script(cmd).unwrap_err(),
                Fallback::Posix,
                "expected POSIX fallback for `{cmd}`"
            );
        }
    }

    #[test]
    fn streams_pipelines_concurrently_and_short_circuits_on_broken_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let py = if cfg!(windows) { "python" } else { "python3" };
        // Upstream produces 100_000 lines; downstream reads only 3 lines and exits immediately.
        let cmd = format!(
            "{py} -c 'import sys\ntry:\n for i in range(100000): print(i, flush=True)\nexcept (BrokenPipeError, OSError):\n pass' | {py} -c 'import sys\nfor _ in range(3): print(sys.stdin.readline().strip())'"
        );
        let ExecAttempt::Ran(out) = try_run(
            &mut RunSpec {
                launch: super::super::runner::Launch::Shell(""),
                cwd: dir.path(),
                timeout: Duration::from_secs(10),
                poll_interval: Duration::from_millis(10),
                stdin: None,
                stream_limit: 64 * 1024,
                env_overrides: &[],
                cancel: None,
                on_progress: None,
            },
            &cmd,
        )
        .unwrap() else {
            panic!("should execute streaming pipeline inside mini_shell");
        };
        assert_eq!(out.backend, "mini_shell");
        assert_eq!(out.exit_code, Some(0));
        assert!(!out.timed_out);
        let lines: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
        assert_eq!(lines, vec!["0", "1", "2"]);
    }

    #[test]
    fn single_builtin_honors_prefix_env_without_leaking_to_outer_env() {
        let dir = tempfile::tempdir().unwrap();
        let ExecAttempt::Ran(out) = try_run(
            &mut RunSpec {
                launch: super::super::runner::Launch::Shell(""),
                cwd: dir.path(),
                timeout: Duration::from_secs(10),
                poll_interval: Duration::from_millis(10),
                stdin: None,
                stream_limit: 64 * 1024,
                env_overrides: &[],
                cancel: None,
                on_progress: None,
            },
            "FOO=hello echo $FOO && echo after:$FOO",
        )
        .unwrap() else {
            panic!("should execute inside mini_shell");
        };
        assert_eq!(out.backend, "mini_shell");
        assert_eq!(out.exit_code, Some(0));
        let lines: Vec<&str> = std::str::from_utf8(&out.stdout).unwrap().lines().collect();
        assert_eq!(lines, vec!["hello", "after:"]);
    }
}

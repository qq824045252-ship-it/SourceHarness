use super::journal::Journal;
use super::output;
use super::tools::{changed_paths, parse, rejected, Reply};
use super::validation::save_workspace;
use crate::config::RuntimeLimits;
use crate::transport::RunObserver;
use crate::workspace::WorkspaceContext;
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

pub(super) const MAX_COMMAND_BYTES: usize = 131_072;
pub(super) const MAX_STDIN_BYTES: usize = 1_048_576;

/// Quote-aware splitter for POSIX shell command chains (`;`, `\n`, `|`, `||`, `&`, `&&`).
/// Shared by `exec` (search-command detection) and `output` (tool-family detection) so
/// both agree on quoted metacharacters and redirections like `2>&1`.
pub(super) fn split_shell_segments(command: &str) -> Vec<&str> {
    let bytes = command.as_bytes();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut start = 0usize;
    let mut segments = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
            i += 1;
            continue;
        }
        if in_single {
            if b == b'\'' {
                in_single = false;
            }
            i += 1;
            continue;
        }
        if b == b'\\' {
            escaped = true;
            i += 1;
            continue;
        }
        if in_double {
            if b == b'"' {
                in_double = false;
            }
            i += 1;
            continue;
        }
        match b {
            b'\'' => in_single = true,
            b'"' => in_double = true,
            b';' | b'\n' => {
                let seg = command[start..i].trim();
                if !seg.is_empty() {
                    segments.push(seg);
                }
                start = i + 1;
            }
            b'|' => {
                let seg = command[start..i].trim();
                if !seg.is_empty() {
                    segments.push(seg);
                }
                if bytes.get(i + 1) == Some(&b'|') {
                    i += 1;
                }
                start = i + 1;
            }
            b'&' => {
                let is_and = bytes.get(i + 1) == Some(&b'&');
                let is_redir = !is_and
                    && ((i > 0 && matches!(bytes[i - 1], b'>' | b'<'))
                        || bytes.get(i + 1) == Some(&b'>'));
                if !is_redir {
                    let seg = command[start..i].trim();
                    if !seg.is_empty() {
                        segments.push(seg);
                    }
                    if is_and {
                        i += 1;
                    }
                    start = i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    let tail = command[start..].trim();
    if !tail.is_empty() {
        segments.push(tail);
    }
    segments
}

fn last_shell_segment(command: &str) -> &str {
    split_shell_segments(command).last().copied().unwrap_or("")
}

fn normalize_prog_stem(raw: &str) -> String {
    let trimmed = raw.trim_matches(['"', '\'']);
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    let lower = base.to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat", ".com", ".ps1"] {
        if let Some(stripped) = lower.strip_suffix(ext) {
            return stripped.to_owned();
        }
    }
    lower
}

fn is_search_tokens<'a>(tokens: impl IntoIterator<Item = &'a str>) -> bool {
    let mut iter = tokens.into_iter().skip_while(|t| {
        t.contains('=')
            && !t.starts_with('=')
            && !t.starts_with('-')
            && !t.starts_with('"')
            && !t.starts_with('\'')
    });
    let Some(first) = iter.next() else {
        return false;
    };
    match normalize_prog_stem(first).as_str() {
        "grep" | "egrep" | "fgrep" | "rg" => true,
        "git" => {
            while let Some(tok) = iter.next() {
                let tok = tok.trim_matches(['"', '\'']);
                if matches!(tok, "-C" | "-c" | "--git-dir" | "--work-tree") {
                    let _ = iter.next();
                    continue;
                }
                if tok.starts_with('-') {
                    continue;
                }
                return tok == "grep";
            }
            false
        }
        _ => false,
    }
}

fn is_search_command(command: &str) -> bool {
    is_search_tokens(last_shell_segment(command).split_ascii_whitespace())
}

fn is_search_argv(program: &Path, args: &[String]) -> bool {
    if let Some(script) = super::runner::unwrap_posix_shell_launch(program, args) {
        return is_search_command(script);
    }
    let prog = program.to_string_lossy();
    is_search_tokens(std::iter::once(prog.as_ref()).chain(args.iter().map(String::as_str)))
}

#[derive(Deserialize)]
struct Args {
    command: Option<String>,
    argv: Option<Vec<String>>,
    timeout_seconds: Option<u64>,
    stdin: Option<String>,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn run(ctx: &WorkspaceContext, journal: &mut Journal, run: usize, operation: &str, args: &Value, observer: &mut dyn RunObserver, cancel: Option<&AtomicBool>, limits: &RuntimeLimits) -> Reply {
    let args: Args = match parse(args) { Ok(args) => args, Err(error) => return Ok(error) };
    let max_timeout = limits.exec_max_timeout_seconds.max(1);
    let default_timeout = limits.exec_default_timeout_seconds.clamp(1, max_timeout);
    let timeout = args.timeout_seconds.unwrap_or(default_timeout);
    let stdin_bytes = args.stdin.as_deref().map_or(0, str::len);
    if !(1..=max_timeout).contains(&timeout) || stdin_bytes > MAX_STDIN_BYTES {
        return Ok(rejected("INVALID_ARGUMENT", &format!("Supply optional stdin up to {MAX_STDIN_BYTES} bytes and a timeout of 1–{max_timeout} seconds.")));
    }
    let (launch_mode, tool_family, is_search_cmd) = match (&args.command, &args.argv) {
        (Some(cmd), None) => {
            if cmd.trim().is_empty() || cmd.len() > MAX_COMMAND_BYTES {
                return Ok(rejected("INVALID_ARGUMENT", &format!("Supply a non-empty command of at most {MAX_COMMAND_BYTES} bytes.")));
            }
            (
                super::runner::Launch::Shell(cmd.as_str()),
                output::detect_tool_from_command(cmd),
                is_search_command(cmd),
            )
        }
        (None, Some(argv)) => {
            let total_bytes: usize = argv.iter().map(String::len).sum();
            if argv.is_empty()
                || argv[0].trim().is_empty()
                || total_bytes > MAX_COMMAND_BYTES
                || argv.iter().any(|a| a.contains('\0'))
            {
                return Ok(rejected("INVALID_ARGUMENT", &format!("Supply a non-empty argv array with a valid program and total length up to {MAX_COMMAND_BYTES} bytes.")));
            }
            let program = Path::new(&argv[0]);
            let family = match super::runner::unwrap_posix_shell_launch(program, &argv[1..]) {
                Some(script) => output::detect_tool_from_command(script),
                None => output::detect_tool_from_argv(argv),
            };
            (
                super::runner::Launch::Direct { program, args: &argv[1..] },
                family,
                is_search_argv(program, &argv[1..]),
            )
        }
        _ => {
            return Ok(rejected("INVALID_ARGUMENT", "Supply either command (shell string) or argv (program and arguments array), not both."));
        }
    };
    if let Some(saved) = journal.events.iter().find(|e| e.kind == "exec_receipt" && e.data["operation"] == operation) {
        return Ok(saved.data.clone());
    }
    let before_workspace_revision = save_workspace(ctx, journal)?;
    if !journal.events.iter().any(|e| e.kind == "exec_intent" && e.data["operation"] == operation) {
        let mut intent = json!({
            "operation": operation, "timeout_seconds": timeout,
            "stdin_bytes": stdin_bytes, "before_workspace_revision": before_workspace_revision,
        });
        if let Some(cmd) = &args.command { intent["command"] = json!(cmd); }
        if let Some(argv) = &args.argv { intent["argv"] = json!(argv); }
        journal.append(run, "exec_intent", intent)?;
    }
    let target_label = match (&args.command, &args.argv) {
        (Some(cmd), _) => cmd.lines().find(|l| !l.trim().is_empty()).unwrap_or(cmd).trim().to_owned(),
        (_, Some(argv)) => argv.join(" "),
        _ => String::new(),
    };
    let mut report_progress = |elapsed_ms: u128, preview: &str| {
        observer.on_tool_progress("exec", &target_label, elapsed_ms, preview);
    };
    let outcome = super::runner::run(&mut super::runner::RunSpec {
        launch: launch_mode,
        cwd: ctx.root(),
        timeout: Duration::from_secs(timeout),
        poll_interval: Duration::from_millis(20),
        stdin: args.stdin.as_deref().map(str::as_bytes),
        stream_limit: limits.exec_stream_limit_bytes,
        env_overrides: &[],
        cancel,
        on_progress: Some(&mut report_progress),
    })?;
    if let Some(error) = outcome.launch_error {
        return Ok(rejected("EXEC_UNAVAILABLE", &format!("Command launch failed: {error}")));
    }
    let (code, timed_out) = (outcome.exit_code, outcome.timed_out);
    let (out, err) = (outcome.stdout, outcome.stderr);
    let complete = !outcome.stdout_clipped && !outcome.stderr_clipped;
    let search_no_match = is_search_cmd
        && !timed_out
        && !outcome.cancelled
        && code == Some(1)
        && err.is_empty()
        && !outcome.stderr_clipped;
    let ok = code == Some(0) || search_no_match;
    let text = output::merge_clean_streams(&out, &err, true);
    let (mut preview, clipped) =
        output::build_preview(&text, if ok { Some(0) } else { code }, timed_out, tool_family);
    if search_no_match && preview.is_empty() {
        preview = "No matches (exit 1).".to_owned();
    }
    let folded = clipped || !complete;
    let workspace_revision = save_workspace(ctx, journal)?;
    // The model must be told when a command it believed was read-only wrote to
    // the workspace, otherwise a silent overwrite looks like the file's content.
    let changed = changed_paths(journal, &before_workspace_revision, &workspace_revision);
    let artifact = journal.artifact(run, json!({"kind": "exec", "operation": operation}), text.as_bytes())?;
    let mut receipt = json!({
        "status": if ok { "ok" } else { "error" }, "operation": operation,
        "backend": outcome.backend,
        "before_workspace_revision": before_workspace_revision, "workspace_revision": workspace_revision,
        "changed": changed,
        "exit_code": code, "timed_out": timed_out,
        "streams": {"stdout": journal.put(&out)?, "stderr": journal.put(&err)?},
        "preview": preview, "output_complete": complete, "result_ref": artifact.result_ref,
        "total_bytes": text.len(), "total_lines": text.lines().count(),
        "delivery": if folded { "folded" } else { "inline" },
    });
    if !ok {
        let (err_code, reason) = if outcome.cancelled {
            ("EXEC_CANCELLED", "Command cancelled.")
        } else if timed_out {
            ("EXEC_TIMEOUT", "Command timed out.")
        } else {
            ("EXEC_FAILED", "Command failed.")
        };
        receipt["code"] = json!(err_code);
        receipt["reason"] = json!(reason);
    }
    journal.append(run, "exec_receipt", receipt.clone())?;
    Ok(receipt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_search_commands_with_quotes_and_redirections() {
        assert!(is_search_command("grep -rn foo src/"));
        assert!(is_search_command("grep -E 'foo|bar' src/ 2>&1"));
        assert!(is_search_command("cd src && LC_ALL=C rg -n \"a;b\" . 2>/dev/null"));
        assert!(is_search_command("cat a.txt | egrep needle"));
        assert!(is_search_command("/usr/bin/fgrep -c needle a.txt"));
        assert!(is_search_command("git grep needle"));
        assert!(is_search_command("git -C sub --no-pager grep needle"));

        assert!(!is_search_command("grep foo bar | head -n 10"));
        assert!(!is_search_command("python -c \"import sys; sys.exit(1)\""));
        assert!(!is_search_command("git status"));

        assert!(is_search_argv(Path::new("rg.exe"), &["needle".to_owned(), "src".to_owned()]));
        assert!(is_search_argv(
            Path::new("sh"),
            &["-c".to_owned(), "grep -E 'a|b' file.rs".to_owned()]
        ));
        assert!(!is_search_argv(Path::new("cargo"), &["test".to_owned()]));
    }

    #[test]
    fn shared_shell_splitter_keeps_exec_and_output_aligned_on_quotes() {
        assert_eq!(
            split_shell_segments(r#"echo "a; cargo test" | grep -n 'x|y' 2>&1"#),
            vec![r#"echo "a; cargo test""#, r#"grep -n 'x|y' 2>&1"#]
        );
        assert!(is_search_command(r#"echo "a; cargo test" | grep -n 'x|y' 2>&1"#));
        assert_eq!(
            output::detect_tool_from_command(r#"echo "a; cargo test" | grep -n 'x|y'"#),
            output::ToolFamily::Generic
        );
    }
}

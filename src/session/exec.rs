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

pub(super) const MAX_COMMAND_BYTES: usize = 32768;
pub(super) const MAX_STDIN_BYTES: usize = 65536;
pub(super) const DEFAULT_TIMEOUT_SECONDS: u64 = 60;
pub(super) const MAX_TIMEOUT_SECONDS: u64 = 1800;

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
    let timeout = args.timeout_seconds.unwrap_or(limits.exec_default_timeout_seconds);
    let stdin_bytes = args.stdin.as_deref().map_or(0, str::len);
    if !(1..=max_timeout).contains(&timeout) || stdin_bytes > MAX_STDIN_BYTES {
        return Ok(rejected("INVALID_ARGUMENT", &format!("Supply optional stdin up to {MAX_STDIN_BYTES} bytes and a timeout of 1–{max_timeout} seconds.")));
    }
    let (launch_mode, tool_family) = match (&args.command, &args.argv) {
        (Some(cmd), None) => {
            if cmd.trim().is_empty() || cmd.len() > MAX_COMMAND_BYTES {
                return Ok(rejected("INVALID_ARGUMENT", "Supply a non-empty command of at most 32768 bytes."));
            }
            (super::runner::Launch::Shell(cmd.as_str()), output::detect_tool_from_command(cmd))
        }
        (None, Some(argv)) => {
            let total_bytes: usize = argv.iter().map(String::len).sum();
            if argv.is_empty()
                || argv[0].trim().is_empty()
                || total_bytes > MAX_COMMAND_BYTES
                || argv.iter().any(|a| a.contains('\0'))
            {
                return Ok(rejected("INVALID_ARGUMENT", "Supply a non-empty argv array with a valid program and total length up to 32768 bytes."));
            }
            let program = Path::new(&argv[0]);
            let family = match super::runner::unwrap_posix_shell_launch(program, &argv[1..]) {
                Some(script) => output::detect_tool_from_command(script),
                None => output::detect_tool_from_argv(argv),
            };
            (
                super::runner::Launch::Direct { program, args: &argv[1..] },
                family,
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
    let text = output::merge_clean_streams(&out, &err, true);
    let (preview, clipped) = output::build_preview(&text, code, timed_out, tool_family);
    let folded = clipped || !complete;
    let workspace_revision = save_workspace(ctx, journal)?;
    // The model must be told when a command it believed was read-only wrote to
    // the workspace, otherwise a silent overwrite looks like the file's content.
    let changed = changed_paths(journal, &before_workspace_revision, &workspace_revision);
    let artifact = journal.artifact(run, json!({"kind": "exec", "operation": operation}), text.as_bytes())?;
    let mut receipt = json!({
        "status": if code == Some(0) { "ok" } else { "error" }, "operation": operation,
        "backend": outcome.backend,
        "before_workspace_revision": before_workspace_revision, "workspace_revision": workspace_revision,
        "changed": changed,
        "exit_code": code, "timed_out": timed_out,
        "streams": {"stdout": journal.put(&out)?, "stderr": journal.put(&err)?},
        "preview": preview, "output_complete": complete, "result_ref": artifact.result_ref,
        "total_bytes": text.len(), "total_lines": text.lines().count(),
        "delivery": if folded { "folded" } else { "inline" },
    });
    if code != Some(0) {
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

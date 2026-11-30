use super::journal::Journal;
use super::tools::{parse, rejected, Reply};
use super::validation::save_workspace;
use crate::budget::truncate_head_tail_utf8;
use crate::workspace::WorkspaceContext;
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;

pub(super) const MAX_COMMAND_BYTES: usize = 32768;
pub(super) const MAX_STDIN_BYTES: usize = 65536;
pub(super) const DEFAULT_TIMEOUT_SECONDS: u64 = 60;
pub(super) const MAX_TIMEOUT_SECONDS: u64 = 300;
const STREAM_LIMIT: u64 = 512 * 1024;

#[derive(Deserialize)]
struct Args { command: String, timeout_seconds: Option<u64>, stdin: Option<String> }

pub(super) fn run(ctx: &WorkspaceContext, journal: &mut Journal, run: usize, operation: &str, args: &Value) -> Reply {
    let args: Args = match parse(args) { Ok(args) => args, Err(error) => return Ok(error) };
    let timeout = args.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT_SECONDS);
    let stdin_bytes = args.stdin.as_deref().map_or(0, str::len);
    if args.command.trim().is_empty() || args.command.len() > MAX_COMMAND_BYTES
        || !(1..=MAX_TIMEOUT_SECONDS).contains(&timeout) || stdin_bytes > MAX_STDIN_BYTES
    {
        return Ok(rejected("INVALID_ARGUMENT", "Supply a command of at most 32768 bytes, optional stdin up to 65536 bytes, and a timeout of 1–300 seconds."));
    }
    if let Some(saved) = journal.events.iter().find(|e| e.kind == "exec_receipt" && e.data["operation"] == operation) {
        return Ok(saved.data.clone());
    }
    let before_workspace_revision = save_workspace(ctx, journal)?;
    if !journal.events.iter().any(|e| e.kind == "exec_intent" && e.data["operation"] == operation) {
        journal.append(run, "exec_intent", json!({
            "operation": operation, "command": args.command, "timeout_seconds": timeout,
            "stdin_bytes": stdin_bytes, "before_workspace_revision": before_workspace_revision,
        }))?;
    }
    let outcome = super::runner::run(&super::runner::RunSpec {
        launch: super::runner::Launch::Shell(&args.command),
        cwd: ctx.root(),
        timeout: Duration::from_secs(timeout),
        poll_interval: Duration::from_millis(20),
        stdin: args.stdin.as_deref().map(str::as_bytes),
        stream_limit: STREAM_LIMIT,
        env_overrides: &[],
    })?;
    if let Some(error) = outcome.launch_error {
        return Ok(rejected("EXEC_UNAVAILABLE", &format!("Command launch failed: {error}")));
    }
    let (code, timed_out) = (outcome.exit_code, outcome.timed_out);
    let (out, err) = (outcome.stdout, outcome.stderr);
    let complete = !outcome.stdout_clipped && !outcome.stderr_clipped;
    let mut text = String::from_utf8_lossy(&out).into_owned();
    if !err.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') { text.push('\n'); }
        text.push_str("stderr:\n");
        text.push_str(&String::from_utf8_lossy(&err));
    }
    let (preview, clipped) = truncate_head_tail_utf8(&text, 2048, 512);
    let folded = clipped || !complete;
    let workspace_revision = save_workspace(ctx, journal)?;
    let artifact = journal.artifact(run, json!({"kind": "exec", "operation": operation}), text.as_bytes())?;
    let mut receipt = json!({
        "status": if code == Some(0) { "ok" } else { "error" }, "operation": operation,
        "before_workspace_revision": before_workspace_revision, "workspace_revision": workspace_revision,
        "exit_code": code, "timed_out": timed_out,
        "streams": {"stdout": journal.put(&out)?, "stderr": journal.put(&err)?},
        "preview": preview, "output_complete": complete, "result_ref": artifact.result_ref,
        "total_bytes": text.len(), "total_lines": text.lines().count(),
        "delivery": if folded { "folded" } else { "inline" },
    });
    if code != Some(0) {
        let (err_code, reason) = if timed_out { ("EXEC_TIMEOUT", "Command timed out.") } else { ("EXEC_FAILED", "Command failed.") };
        receipt["code"] = json!(err_code);
        receipt["reason"] = json!(reason);
    }
    journal.append(run, "exec_receipt", receipt.clone())?;
    Ok(receipt)
}

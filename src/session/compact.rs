use super::exec;
use super::journal::Journal;
use super::tools::{self, definition, parse, rejected, ChangesetItem, Edit, Reply, ResolvePath, TextChange};
use crate::budget::{truncate_utf8_bytes, MAX_RESPONSE_BYTES};
use crate::config::RuntimeLimits;
use crate::workspace::WorkspaceContext;
use serde::Deserialize;
use serde_json::{json, Value};
use std::fmt::Write;

macro_rules! instructions_with_host {
    ($host:literal) => {
        concat!(
            "You are an autonomous agent working directly in the user's workspace (already cwd at workspace root). ",
            "Inspect relevant context before changing anything, and verify changes with builds, tests, or concrete checks when applicable. ",
            "Batch independent read-only inspections in parallel in a single turn. ",
            "Prefer read for reading live files (workspace or absolute external paths), batch-reading known files (paths=[...]), directory listing, workspace search (pattern), inspecting result_ref/history, and checking exact line numbers, line endings, and revisions before edit. ",
            "Use exec for builds, tests, git, CLI tools, and scripts, and avoid unsolicited live-desktop GUI/window/cursor manipulation or full-screen screenshots unless requested by the user. ",
            "Use edit for targeted changes to existing files and write for new files or full rewrites; clean up any temporary files you create. ",
            "Workspace files (including binary documents such as .xlsx/.docx) are checkpointed automatically—use rollback(paths=[...]) to undo bad edits instead of creating manual _bak copies. ",
            "If the user requests a strict output format, match it exactly; otherwise respond concisely with what changed and what was verified.",
            $host
        )
    };
}

#[cfg(target_os = "windows")]
pub(super) const INSTRUCTIONS: &str = instructions_with_host!(
    " Host OS: Windows (native toolchain; exec command runs a built-in POSIX shell—use native Windows tools and paths rather than WSL, /mnt/c, or /tmp temp files; native Windows commands take single-slash flags like /F rather than Git Bash //F; pass stdin instead of heredoc << EOF scripts)."
);
#[cfg(target_os = "macos")]
pub(super) const INSTRUCTIONS: &str = instructions_with_host!(" Host OS: macOS.");
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
pub(super) const INSTRUCTIONS: &str = instructions_with_host!(" Host OS: Linux.");
const MAX_READ_PATHS: usize = 32;
/// Per-file byte cap inside a batch `read(paths=[...])` so one large file cannot
/// starve sibling files while the batch as a whole uses up to `MAX_RESPONSE_BYTES`.
const BATCH_FILE_MAX_BYTES: usize = 50 * 1024;
/// Total inline image bytes attached to a single tool response (e.g. a batch
/// `read(paths=[...])`). Individual images are capped by `MAX_IMAGE_BYTES`;
/// this caps the sum so several large images cannot blow past the transport's
/// request body limit (HTTP 413).
const MAX_INLINE_IMAGE_BYTES_PER_CALL: usize = 8 * 1024 * 1024;
/// Single source of truth for the `job wait` cap: the model-visible schema
/// and the session's clamp must agree (the 12-09 archive showed a stale
/// hard-coded limit text drifting from the kernel).
pub(super) const JOB_WAIT_MAX_SECONDS: u64 = 300;

pub(super) fn definitions(has_checks: bool, limits: &RuntimeLimits) -> Vec<Value> {
    let text = json!({"type":"string"});
    let line = json!({"type":"integer","minimum":1});
    let byte = json!({"type":"integer","minimum":0});
    let max_timeout = limits.exec_max_timeout_seconds.max(1);
    let default_timeout = limits.exec_default_timeout_seconds.clamp(1, max_timeout);
    #[cfg(windows)]
    let exec_desc = "Run a command in the workspace. Supply command (preferred: POSIX shell string executed by the built-in cross-platform shell with chains, pipes, redirections, ~, and globs). Pass optional stdin (e.g. command=\"python -\", stdin=\"...\"). Set background=true for long builds/tests; it returns a job id to poll with the job tool. Recursive scans of ignored build/vendor directories are rejected unless allow_large_scan=true. Piping cargo test/nextest, pytest, or unittest through head/tail is rejected: exec distills suite summaries automatically, and the pipe would truncate the aggregate lines; other cargo subcommands piped into head stay allowed. A receipt's pipeline_stage_failures lists stages whose failure was masked by a later exit 0.";
    #[cfg(not(windows))]
    let exec_desc = "Run a command in the workspace. Supply command (preferred: POSIX shell string executed by /bin/sh with chains, pipes, redirections, ~, and globs). Pass optional stdin (e.g. command=\"python -\", stdin=\"...\"). Set background=true for long builds/tests; it returns a job id to poll with the job tool. Recursive scans of ignored build/vendor directories are rejected unless allow_large_scan=true. Piping cargo test/nextest, pytest, or unittest through head/tail is rejected: exec distills suite summaries automatically, and the pipe would truncate the aggregate lines; other cargo subcommands piped into head stay allowed.";
    let mut definitions = vec![
        // `read` leads: inspection is the first step of nearly every task, and
        // the order the tools are offered in nudges that choice.
        definition("read", "Read a live file with exact line numbers and line endings (lf/crlf) before edit (workspace path or absolute external path), batch up to 32 known files via paths (each entry may append :start-end for its own line range, e.g. paths=[\"src/a.rs:10-20\",\"src/b.rs:30-40\"]; shared start_line/end_line/force apply as defaults), inspect a local image (.png/.jpg/.webp) visually, read a saved result_ref, or pass history=true to view checkpoints, snapshots, edits, and exec/validate/rollback receipts. Unchanged live reads already in context return a compact pointer unless force=true. Also supports directory listing (path=\".\") and text search (pattern, regex, ignore_case, context_lines).",
            json!({"path":text,"paths":{"type":"array","items":text,"minItems":1,"maxItems":MAX_READ_PATHS},
                "result_ref":text,"pattern":text,"regex":{"type":"boolean"},"ignore_case":{"type":"boolean"},
                "context_lines":{"type":"integer","minimum":0,"maximum":5},"force":{"type":"boolean"},
                "history":{"type":"boolean"},"start_line":line,"end_line":line,"start_byte":byte,"end_byte":byte}), &[]),
        definition("exec", exec_desc,
            json!({"command":{"type":"string","maxLength":exec::MAX_COMMAND_BYTES},
                "stdin":{"type":"string","maxLength":exec::MAX_STDIN_BYTES},
                "allow_large_scan":{"type":"boolean"},
                "background":{"type":"boolean"},
                "timeout_seconds":{"type":"integer","minimum":1,"maximum":max_timeout,"default":default_timeout}}), &[]),
        definition("edit", "Apply exact, non-overlapping replacements to an existing workspace file (path + changes), or atomically update multiple files together via files=[{path, changes}] (all-or-nothing preflight). Prefer edit over write for modifying existing files. Each old_text must appear once. Existing line endings (CRLF or LF) are preserved, so edit is the safe tool for Windows files.",
            json!({"path":text,
                "changes":{"type":"array","items":{"type":"object","properties":{"old_text":text,"new_text":text},"required":["old_text","new_text"]}},
                "files":{"type":"array","minItems":1,"items":{"type":"object","properties":{"path":text,
                    "changes":{"type":"array","items":{"type":"object","properties":{"old_text":text,"new_text":text},"required":["old_text","new_text"]}},
                    },"required":["path","changes"]}}}), &[]),
        definition("write", "Create a new workspace UTF-8 file or replace a file completely. Prefer edit for targeted updates to existing files.",
            json!({"path":text,"content":text}), &["path","content"]),
        definition("rollback", "Undo edits and exec changes recorded in this session, including earlier runs, back to the latest passing validate or run start (or optional to_event). Optional paths restricts rollback to specific files; dry_run=true previews diffs without modifying files.",
            json!({"paths":{"type":"array","items":text,"minItems":1},"to_event":line,"dry_run":{"type":"boolean"}}), &[]),
    ];
    if has_checks {
        definitions.insert(
            4,
            definition("validate", "Run a configured external check against the current workspace snapshot. Omit check when only one is configured.",
                json!({"check":text}), &[]),
        );
    }
    definitions.push(definition("job", &format!("Manage background exec jobs started with background=true. action=poll returns a finished command's output or its current runtime; action=wait waits up to timeout_seconds (default 30, max {JOB_WAIT_MAX_SECONDS}); action=kill terminates the process tree; action=list shows running jobs. A finished job returns its full receipt once; later poll/wait calls replay an idempotent summary that points at the same result_ref, across session restarts too."),
        json!({"id":text,"action":{"type":"string","enum":["poll","wait","kill","list"]},"timeout_seconds":{"type":"integer","minimum":1,"maximum":JOB_WAIT_MAX_SECONDS}}), &["action"]));
    for tool in &mut definitions {
        tool["parameters"]["additionalProperties"] = json!(true);
    }
    definitions
}

#[derive(Deserialize)]
struct ReadPaths { paths: Vec<String> }

/// Options a batch read shares across every path. Byte offsets, search
/// patterns, and history are single-target concerns and stay rejected.
const BATCH_SHARED_OPTIONS: [&str; 3] = ["force", "start_line", "end_line"];

/// Parse an optional `:start-end` suffix on a batch `paths` entry. Returns
/// `None` when the suffix is absent or not a numeric line range so paths such
/// as Windows drive paths stay intact.
fn batch_line_suffix(raw: &str) -> Option<(&str, usize, usize)> {
    let (path, suffix) = raw.rsplit_once(':')?;
    if path.is_empty() { return None; }
    let (start, end) = suffix.split_once('-')?;
    if start.is_empty() || end.is_empty()
        || !start.bytes().all(|b| b.is_ascii_digit())
        || !end.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    Some((path, start.parse().ok()?, end.parse().ok()?))
}

pub(super) fn read(ctx: &WorkspaceContext, journal: &mut Journal, run: usize, args: &Value) -> Reply {
    if let Some(error) = tools::miswritten_read_arg(args) { return Ok(error); }
    if args["paths"].is_null() {
        if !args["history"].is_null() && args["history"].as_bool().is_none() {
            return Ok(rejected("INVALID_ARGUMENT", "history must be a boolean."));
        }
        if args["history"] == true {
            return tools::read_history(ctx, journal, run, args);
        }
        return read_one(ctx, journal, run, args);
    }
    if ["path", "result_ref", "pattern", "regex", "ignore_case", "context_lines", "history", "start_byte", "end_byte"].iter().any(|k| !args[*k].is_null()) {
        return Ok(rejected("INVALID_ARGUMENT", "Use paths with only force and start_line/end_line shared across files; other read options apply to a single path."));
    }
    let batch: ReadPaths = match parse(args) { Ok(b) => b, Err(e) => return Ok(e) };
    if !(1..=MAX_READ_PATHS).contains(&batch.paths.len()) {
        return Ok(rejected("INVALID_ARGUMENT", &format!("Use paths with 1 to {MAX_READ_PATHS} workspace-relative paths.")));
    }
    let mut files = Vec::with_capacity(batch.paths.len());
    for raw in batch.paths {
        let (path, range) = match batch_line_suffix(&raw) {
            Some((path, start, end)) => (path, Some((start, end))),
            None => (raw.as_str(), None),
        };
        let mut file_args = json!({"path": path});
        for key in BATCH_SHARED_OPTIONS {
            if !args[key].is_null() { file_args[key] = args[key].clone(); }
        }
        if let Some((start, end)) = range {
            file_args["start_line"] = json!(start);
            file_args["end_line"] = json!(end);
        }
        files.push(read_one(ctx, journal, run, &file_args)?);
    }
    let mut result = if files.iter().any(|f| f["status"] == "ok") { json!({"status":"ok"}) }
        else { rejected("READ_BATCH_FAILED", "Could not read any of the requested files.") };
    result["files"] = json!(files);
    Ok(result)
}

fn read_one(ctx: &WorkspaceContext, journal: &mut Journal, run: usize, args: &Value) -> Reply {
    let mut result = tools::read(ctx, journal, run, args)?;
    if result["status"] == "error" && args["result_ref"].is_null() {
        if let Some(path) = args["path"].as_str() {
            result["path"] = json!(path);
            if result["code"] == "FILE_NOT_FOUND" {
                if let Ok((_, path)) = tools::workspace_path(ctx, path, ResolvePath::MissingParents) {
                    result["observed_absent"] = json!(path);
                }
            }
        }
    }
    Ok(result)
}

/// Build the journal observations for a batch read. `shown_ranges` carries the
/// bytes actually rendered into the model-visible text for each file, so a
/// later read never claims more of a file than the model really saw.
pub(super) fn batch_observations(files: &[Value], shown_ranges: &[Option<(usize, usize)>]) -> Vec<Value> {
    files.iter().enumerate().filter_map(|(index, file)| {
        if file["status"] == "ok" && file["source"]["kind"] == "workspace" && file["revision"].is_string() {
            let mut obs = json!({"path":file["source"]["path"],"revision":file["revision"],"result_ref":file["result_ref"]});
            if let Some((a, b)) = shown_ranges.get(index).copied().flatten().filter(|(a, b)| b > a) {
                obs["read_range"] = json!([a, b]);
            }
            Some(obs)
        } else {
            file["observed_absent"].as_str().map(|path| json!({"path":path,"revision":null}))
        }
    }).collect()
}

pub(super) fn resolve_check_name<'a>(commands: &'a super::Commands, args: &'a Value) -> Option<&'a str> {
    if commands.0.is_empty() { return None; }
    match args.get("check") {
        None | Some(Value::Null) if commands.0.len() == 1 => commands.0.keys().next().map(String::as_str),
        Some(Value::String(s)) if commands.0.contains_key(s) => Some(s.as_str()),
        _ => None,
    }
}

pub(super) fn validate(ctx: &WorkspaceContext, journal: &mut Journal, run: usize, operation: &str, commands: &super::Commands, args: &Value) -> Reply {
    if commands.0.is_empty() {
        return Ok(rejected("NO_CHECKS", "No external checks were configured. Use exec for workspace-local tests."));
    }
    #[derive(Deserialize)]
    struct Check { check: Option<String> }
    let args: Check = match parse(args) { Ok(a) => a, Err(e) => return Ok(e) };
    let check = match args.check.as_deref() {
        None if commands.0.len() == 1 => commands.0.keys().next().map(String::as_str),
        c => c,
    };
    if let Some(check) = check.filter(|c| commands.0.contains_key(*c)) {
        super::validation::run(ctx, journal, run, operation, commands, &json!({"check":check}))
    } else {
        let checks = commands.0.iter()
            .map(|(name, cmd)| if cmd.description.is_empty() { name.clone() } else { format!("{name} ({})", cmd.description) })
            .collect::<Vec<_>>()
            .join(", ");
        Ok(rejected("UNKNOWN_CHECK", &format!("Choose a configured check from {checks}.")))
    }
}

#[derive(Deserialize)]
struct EditArgs { path: String, changes: Vec<TextChange> }
#[derive(Deserialize)]
struct FileEditArg { path: String, changes: Option<Vec<TextChange>> }
#[derive(Deserialize)]
struct MultiEditArgs { files: Vec<FileEditArg> }
#[derive(Deserialize)]
struct WriteArgs { path: String, content: String }

pub(super) fn modify(ctx: &WorkspaceContext, journal: &mut Journal, run: usize, operation: &str, tool: &str, args: &Value) -> Reply {
    if let Some(result) = tools::resume_edit(ctx, journal, run, operation) { return result; }
    if tool == "edit" && !args["files"].is_null() {
        if !args["path"].is_null() || !args["changes"].is_null() {
            return Ok(rejected("INVALID_ARGUMENT", "Use either files=[...] or path+changes, not both."));
        }
        let multi: MultiEditArgs = match parse(args) { Ok(a) => a, Err(e) => return Ok(e) };
        let mut items = Vec::with_capacity(multi.files.len());
        for entry in multi.files {
            let Some(changes) = entry.changes else {
                return Ok(rejected("INVALID_ARGUMENT", "Each files entry needs a changes array, for example: {\"path\":\"...\",\"changes\":[{\"old_text\":\"...\",\"new_text\":\"...\"}]}."));
            };
            let edit = Edit::Text(changes);
            let (target, rel) = match tools::workspace_path(ctx, &entry.path, ResolvePath::MissingParents) { Ok(v) => v, Err(e) => return Ok(e) };
            let expected = observed_revision(journal, &rel);
            items.push(ChangesetItem { target, path: rel, expected, edit });
        }
        let mut result = tools::apply_changeset(ctx, journal, run, operation, items)?;
        if result["code"] == "REVISION_CONFLICT" && result["planned_to_current"].is_null() {
            tools::add_conflict_diff(journal, run, &mut result)?;
        }
        return Ok(result);
    }
    let (path, edit) = if tool == "edit" {
        let a: EditArgs = match parse(args) { Ok(a) => a, Err(e) => return Ok(e) };
        (a.path, Edit::Text(a.changes))
    } else {
        let a: WriteArgs = match parse(args) { Ok(a) => a, Err(e) => return Ok(e) };
        (a.path, Edit::Write(a.content))
    };
    let target = match tools::workspace_path(ctx, &path, ResolvePath::MissingParents) { Ok(v) => v, Err(e) => return Ok(e) };
    let expected = observed_revision(journal, &target.1);
    let mut result = tools::apply_edit(ctx, journal, run, operation, target, expected, edit)?;
    if result["code"] == "REVISION_CONFLICT" && result["planned_to_current"].is_null() {
        tools::add_conflict_diff(journal, run, &mut result)?;
    }
    Ok(result)
}

pub(super) fn observed_revision(journal: &Journal, path: &str) -> Option<Option<String>> {
    for event in journal.events.iter().rev() {
        if event.kind == "handoff" { break; }
        if event.kind == "rollback_receipt" && event.data["paths"].as_array().is_some_and(|p| p.iter().any(|s| s == path)) {
            break;
        }
        if event.kind == "exec_receipt"
            && event.data["changed"].as_array().is_some_and(|p| p.iter().any(|s| s == path))
        {
            if let Some(ws) = event.data["workspace_revision"].as_str() {
                if let Ok(bytes) = journal.get(ws) {
                    if let Ok(map) = serde_json::from_slice::<std::collections::BTreeMap<String, String>>(&bytes) {
                        return Some(map.get(path).cloned());
                    }
                }
            }
            break;
        }
        if event.kind != "tool_result" { continue; }
        if let Some(obs) = event.data["live_observations"].as_array().and_then(|f| f.iter().rev().find(|x| x["path"] == path)) {
            return Some(obs["revision"].as_str().map(str::to_owned));
        }
        if event.data["observed_absent"] == path { return Some(None); }
        if event.data["live_observation"] == true && event.data["source"]["path"] == path {
            return event.data["revision"].as_str().map(|s| Some(s.to_owned()));
        }
    }
    None
}

/// A rendered tool result plus, for batch reads, the byte range actually
/// delivered to the model for each file in `result["files"]`.
pub(super) struct Presented {
    pub text: Value,
    pub shown_ranges: Vec<Option<(usize, usize)>>,
}

pub(super) fn present(tool: &str, result: &Value, warning: Option<&Value>) -> Value {
    present_with_ranges(tool, result, warning).text
}

pub(super) fn present_with_ranges(tool: &str, result: &Value, warning: Option<&Value>) -> Presented {
    present_with_vision(tool, result, warning, true)
}

pub(super) fn present_with_vision(tool: &str, result: &Value, warning: Option<&Value>, vision_enabled: bool) -> Presented {
    let mut footer = String::new();
    if let Some(w) = warning {
        let kind = w["kind"].as_str().unwrap_or("LOOP_WARNING");
        let rounds = &w["count"];
        match kind {
            "VALIDATION_OSCILLATION" => {
                let _ = write!(footer, "\nVALIDATION_OSCILLATION: Repeated check failure ({rounds} rounds; one more repeated failure will pause the run). Stop retrying now—if blocked or checks conflict, call rollback to restore starting files before replying.");
            }
            "EXEC_WITHOUT_PROGRESS" => {
                let _ = write!(footer, "\nEXEC_WITHOUT_PROGRESS: Shell probes made no progress ({rounds} rounds). Stop probing and edit, validate, or conclude.");
            }
            _ => {
                let _ = write!(footer, "\n{kind}: Repeated failure ({rounds} rounds). Inspect fresh evidence or use rollback.");
            }
        }
    }
    let budget = MAX_RESPONSE_BYTES.saturating_sub(footer.len());
    let mut shown_ranges = Vec::new();
    let mut image_blocks: Vec<Value> = Vec::new();
    let mut inline_image_bytes: usize = 0;
    let text = if let Some(files) = result["files"].as_array().filter(|_| tool == "read") {
        let batch_budget = budget;
        let sep_bytes = 2 * files.len().saturating_sub(1);
        let content_budget = batch_budget.saturating_sub(sep_bytes);
        let mut rendered: Vec<(String, Option<usize>)> = Vec::with_capacity(files.len());
        let mut text_indices: Vec<usize> = Vec::with_capacity(files.len());
        let mut image_text_bytes = 0usize;
        let mut text_desired_bytes = 0usize;
        for (i, file) in files.iter().enumerate() {
            if file["status"] == "ok" && file["kind"] == "image" {
                let entry = present_image_entry(file, vision_enabled, &mut image_blocks, &mut inline_image_bytes);
                image_text_bytes = image_text_bytes.saturating_add(entry.0.len());
                rendered.push(entry);
            } else {
                let entry = result_text(tool, file, BATCH_FILE_MAX_BYTES);
                text_desired_bytes = text_desired_bytes.saturating_add(entry.0.len());
                text_indices.push(i);
                rendered.push(entry);
            }
        }
        let mut remaining_budget = content_budget.saturating_sub(image_text_bytes);
        if text_desired_bytes > remaining_budget && !text_indices.is_empty() {
            text_indices.sort_by_key(|&idx| (rendered[idx].0.len(), idx));
            for (pos, &idx) in text_indices.iter().enumerate() {
                let left = text_indices.len() - pos;
                let fair_share = remaining_budget / left;
                if rendered[idx].0.len() <= fair_share {
                    remaining_budget = remaining_budget.saturating_sub(rendered[idx].0.len());
                } else {
                    let alloc = fair_share.min(BATCH_FILE_MAX_BYTES);
                    let entry = result_text(tool, &files[idx], alloc);
                    remaining_budget = remaining_budget.saturating_sub(entry.0.len());
                    rendered[idx] = entry;
                }
            }
        }
        let mut text = String::new();
        shown_ranges.reserve(files.len());
        for (i, (file, (part, delivered))) in files.iter().zip(rendered).enumerate() {
            if i > 0 { text.push_str("\n\n"); }
            let eligible = file["status"] == "ok" && file["source"]["kind"] == "workspace" && file["deduped"] != true;
            let start = file["range"]["byte_start"].as_u64().unwrap_or(0) as usize;
            shown_ranges.push(delivered.filter(|&n| n > 0).filter(|_| eligible).map(|n| (start, start + n)));
            text.push_str(&part);
        }
        text
    } else if tool == "read" && result["status"] == "ok" && result["kind"] == "image" {
        let (part, delivered) = present_image_entry(result, vision_enabled, &mut image_blocks, &mut inline_image_bytes);
        if let Some(shown) = delivered.filter(|&n| n > 0) {
            let start = result["range"]["byte_start"].as_u64().unwrap_or(0) as usize;
            if result["source"]["kind"] == "workspace" && result["deduped"] != true {
                shown_ranges.push(Some((start, start + shown)));
            }
        }
        part
    } else {
        let (text, delivered) = result_text(tool, result, budget);
        if let Some(shown) = delivered.filter(|&n| n > 0) {
            let start = result["range"]["byte_start"].as_u64().unwrap_or(0) as usize;
            if result["status"] == "ok" && result["source"]["kind"] == "workspace" && result["deduped"] != true {
                shown_ranges.push(Some((start, start + shown)));
            }
        }
        text
    };
    let full_text = format!("{text}{footer}");
    let output = if image_blocks.is_empty() {
        json!(full_text)
    } else {
        let mut parts = Vec::with_capacity(1 + image_blocks.len());
        parts.push(json!({"type": "input_text", "text": full_text}));
        parts.extend(image_blocks);
        Value::Array(parts)
    };
    Presented { text: output, shown_ranges }
}

fn present_image_entry(
    result: &Value,
    vision_enabled: bool,
    image_blocks: &mut Vec<Value>,
    inline_image_bytes: &mut usize,
) -> (String, Option<usize>) {
    let summary = result["content"].as_str().unwrap_or("").to_owned();
    if result["deduped"] == true || result["image_omitted"] == true {
        return (summary, None);
    }
    if !vision_enabled {
        return (format!("{summary} [image content omitted: vision disabled for current model]"), None);
    }
    if let Some(data_url) = result["image"]["data_url"].as_str() {
        let bytes = result["image"]["bytes"].as_u64().map(|n| n as usize);
        let next_total = inline_image_bytes.saturating_add(bytes.unwrap_or(0));
        if next_total > MAX_INLINE_IMAGE_BYTES_PER_CALL {
            return (
                format!(
                    "{summary} [image omitted: inline image bytes for this call would exceed the {MAX_INLINE_IMAGE_BYTES_PER_CALL} byte total limit — read this image on its own or resize it]"
                ),
                None,
            );
        }
        *inline_image_bytes = next_total;
        image_blocks.push(json!({"type": "input_image", "image_url": data_url}));
        return (summary, bytes);
    }
    (summary, None)
}

/// A `result_ref` (`r1023`) passed as `path` cannot exist on disk; the output
/// it names is already stored, so the hint must redirect to `result_ref`.
fn is_result_ref(path: &str) -> bool {
    path.strip_prefix('r')
        .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()))
}

/// Render one tool result. The second value is the number of content bytes
/// actually included for a live read source, so callers can record exactly
/// what the model saw instead of the range that was merely requested.
fn result_text(tool: &str, result: &Value, budget: usize) -> (String, Option<usize>) {
    let status = result["status"].as_str().unwrap_or("error");
    let path = result["source"]["path"].as_str().or_else(|| result["path"].as_str());
    let preview = result["preview"].as_str().unwrap_or("");
    let (text, delivered) = match (tool, status) {
        ("read", "ok") if result["deduped"] == true => (result["content"].as_str().unwrap_or("").to_owned(), None),
        ("read", "ok") if result["content"].is_string() => {
            let (text, consumed) = numbered_text(result, budget);
            (text, Some(consumed))
        }
        ("edit", "ok") if result["files"].is_array() => {
            let files = result["files"].as_array().unwrap();
            let tx = result["tx_id"].as_str().unwrap_or("");
            let mut parts = Vec::with_capacity(files.len());
            let mut dropped_any = false;
            for f in files {
                let p = f["source"]["path"].as_str().unwrap_or("file");
                let lines = f["lines"].as_u64().unwrap_or(0);
                let bytes = f["bytes"].as_u64().unwrap_or(0);
                let eol = f["eol"].as_str().unwrap_or("lf");
                let no_nl = if bytes > 0 && f["trailing_newline"] == false { ", no-trailing-newline" } else { "" };
                if f["dropped_trailing_newline"] == true { dropped_any = true; }
                parts.push(format!("{p} ({lines} lines, {bytes}B, {eol}{no_nl})"));
            }
            let warn = if dropped_any { " WARNING: dropped existing trailing newline." } else { "" };
            (format!("Edited {} files (tx {tx}): {}.{warn}", files.len(), parts.join(", ")), None)
        }
        ("edit" | "write", "ok") => {
            let verb = if tool == "edit" { "Edited" } else { "Wrote" };
            let target = path.unwrap_or("file");
            if let (Some(bytes), Some(eol)) = (result["bytes"].as_u64(), result["eol"].as_str()) {
                let lines = result["lines"].as_u64().unwrap_or(0);
                let no_nl = if bytes > 0 && result["trailing_newline"] == false { ", no-trailing-newline" } else { "" };
                let warn = if result["dropped_trailing_newline"] == true { " WARNING: dropped existing trailing newline." } else { "" };
                (format!("{verb} {target}. ({lines} lines, {bytes}B, {eol}{no_nl}){warn}"), None)
            } else {
                (format!("{verb} {target}."), None)
            }
        }
        ("rollback", "ok") if result["dry_run"] == true => (format!(
            "Dry-run rollback to event {} ({} files):\n{}",
            result["checkpoint_event"], result["paths"].as_array().map_or(0, Vec::len), preview
        ), None),
        ("rollback", "ok") => (format!("Restored {} files to the checkpoint.", result["paths"].as_array().map_or(0, Vec::len)), None),
        ("validate", "ok") => {
            let check = result["check"].as_str().unwrap_or("check");
            let text = if result["passed"] == true && result["workspace_changed_during_check"] == false {
                format!("PASS {check}. This revision is verified. Re-run validate after any edit.")
            } else if result["passed"] == true {
                format!("PASS {check} on the tested snapshot. Workspace changed during validation. Run the check again.")
            } else {
                let reason = result["reason"].as_str().unwrap_or(preview);
                let mut text = format!("FAIL {check} (exit {})\n{reason}", result["exit_code"]);
                if let Some(changed) = result["changed_since_checkpoint"].as_array().filter(|a| !a.is_empty()) {
                    let list: Vec<&str> = changed.iter().filter_map(Value::as_str).collect();
                    let _ = write!(text, "\nChanged since checkpoint: {}", list.join(", "));
                }
                let truncated = result["output_truncated"].as_bool().unwrap_or(result["output_complete"] == false);
                if truncated {
                    if let Some(r) = result["result_ref"].as_str() { let _ = write!(text, "\nFull output: read(result_ref={r:?})."); }
                }
                text
            };
            (text, None)
        }
        ("exec", _) | ("job", _) if result.get("exit_code").is_some() => {
            let mut text = if status == "ok" {
                let body = if preview.is_empty() { "Exit 0.".to_owned() } else { preview.to_owned() };
                match result["code"].as_str() {
                    Some(code) => format!("{code}\n{body}"),
                    None => body,
                }
            } else {
                format!("{}: {} (exit {})\n{preview}", result["code"].as_str().unwrap_or("EXEC_FAILED"),
                    result["reason"].as_str().unwrap_or("Command did not complete."), result["exit_code"])
            };
            if result["delivery"] == "folded" {
                if let Some(r) = result["result_ref"].as_str() {
                    if let (Some(b), Some(l)) = (result["total_bytes"].as_u64(), result["total_lines"].as_u64()) {
                        let _ = write!(text, "\nMore output: read(result_ref={r:?}) or read(result_ref={r:?}, pattern=\"...\") ({b}B, {l} lines).");
                    } else {
                        let _ = write!(text, "\nMore output: read(result_ref={r:?}) or read(result_ref={r:?}, pattern=\"...\").");
                    }
                }
                if result["output_complete"] == false { text.push_str("\nCapture limit reached."); }
            }
            let changed: Vec<&str> = result["changed"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect();
            if !changed.is_empty() {
                let shown: Vec<&str> = changed.iter().take(6).copied().collect();
                let hidden = changed.len() - shown.len();
                if hidden > 0 {
                    let _ = write!(text, "\nWorkspace changed: {} (+{hidden} more).", shown.join(", "));
                } else {
                    let _ = write!(text, "\nWorkspace changed: {}.", shown.join(", "));
                }
            }
            (text, None)
        }
        (_, "ok") if result["content"].is_string() => {
            let mut text = result["content"].as_str().unwrap_or("").to_owned();
            if result["delivery"] == "folded" {
                if let Some(r) = result["result_ref"].as_str() {
                    let _ = write!(text, "\nMore output: read(result_ref={r:?}).");
                }
            }
            (text, None)
        }
        _ => {
            let code = result["code"].as_str().unwrap_or("TOOL_ERROR");
            let mut reason = result["reason"].as_str().unwrap_or("Inspect the workspace.").to_owned();
            if code == "REVISION_CONFLICT" {
                reason = if result["current_revision"].is_null() {
                    "The live file is absent. Read the path to confirm before recreating it.".to_owned()
                } else { "The live file differs from the observed version. Read it before writing.".to_owned() };
            } else if code == "FILE_NOT_FOUND" && tool == "read" {
                // `r1023` is a stored-output reference, not a workspace path:
                // pointing at `write` sends the model to create a file named
                // after a receipt it already has.
                reason = match path.filter(|path| is_result_ref(path)) {
                    Some(stored) => format!(
                        "The live file is absent. If you meant a stored tool output, call read(result_ref={stored:?}) instead of path."
                    ),
                    None => "The live file is absent. Use write if the task calls for creating it.".to_owned(),
                };
            }
            let mut text = format!("{code}: {reason}");
            if let Some(path) = path { let _ = write!(text, "\nFile: {path:?}"); }
            if let Some(matches) = result["match_lines"].as_array() {
                let lines: Vec<String> = matches.iter().filter_map(|line| line.as_u64().map(|n| n.to_string())).collect();
                if !lines.is_empty() { let _ = write!(text, "\nMatches at lines {}.", lines.join(", ")); }
            }
            if let Some(context) = result["context"].as_str() {
                let _ = write!(text, "\n{context}");
            }
            if let Some(start) = result["candidate_range"]["start_line"].as_u64() {
                let end = result["candidate_range"]["end_line"].as_u64().unwrap_or(start);
                let _ = write!(text, "\nRead lines {start}–{end}.");
            }
            if let Some(diff) = result["diff"].as_str().or_else(|| result["planned_to_current"]["diff"].as_str()) {
                let _ = write!(text, "\n{diff}");
            }
            if let Some(r) = result["diff_ref"].as_str().or_else(|| result["planned_to_current"]["result_ref"].as_str()) {
                let _ = write!(text, "\nFull diff: read(result_ref={r:?}).");
            }
            (text, None)
        }
    };
    (truncate_utf8_bytes(&text, budget).0.to_owned(), delivered)
}

fn numbered_text(result: &Value, budget: usize) -> (String, usize) {
    let label = result["source"]["path"]
        .as_str()
        .or_else(|| (result["source"]["kind"] == "history_index").then_some("history"))
        .or_else(|| result["result_ref"].as_str())
        .unwrap_or("Output");
    let start = result["range"]["start_line"].as_u64().unwrap_or(1);
    let bytes = result["range"]["byte_start"].as_u64().unwrap_or(0);
    let content = result["content"].as_str().unwrap_or("");
    let mut text = match result["source"]["kind"].as_str() {
        Some("directory") if result["directory_entries"].is_u64() => format!(
            "{label:?} (directory, {} files, {})\n",
            result["directory_entries"], if result["directory_complete"] == false { "truncated" } else { "complete" }
        ),
        Some("workspace") => {
            let end_l = result["range"]["end_line"].as_u64().unwrap_or(start);
            let tot_l = result["total_lines"].as_u64().unwrap_or(end_l);
            let tot_b = result["total_bytes"].as_u64().unwrap_or(0);
            let eol = result["eol"].as_str().unwrap_or("lf");
            let no_nl = if tot_b > 0 && result["trailing_newline"] == false { ", no-trailing-newline" } else { "" };
            let ref_tag = result["result_ref"].as_str().map(|r| format!(", {r}")).unwrap_or_default();
            format!("{label:?} (lines {start}-{end_l}/{tot_l}, {tot_b}B, {eol}{no_nl}{ref_tag})\n")
        }
        _ => format!("{label:?}\n"),
    };
    let footer_reserve = if budget >= 2048 { 256 } else { 96 };
    let outline_cap = if budget >= 2048 {
        4096.min(budget.saturating_sub(footer_reserve) / 2)
    } else if budget >= 768 {
        512.min(budget.saturating_sub(footer_reserve) / 2)
    } else {
        0
    };
    let outline_block = if outline_cap > 0 {
        result["outline"]
            .as_array()
            .filter(|arr| !arr.is_empty())
            .and_then(|arr| {
                let mut block = String::from("\nOutline (remaining symbols):");
                let mut added = 0usize;
                for item in arr {
                    if let Some(s) = item.as_str() {
                        if block.len() + s.len() + 1 > outline_cap { break; }
                        block.push('\n');
                        block.push_str(s);
                        added += 1;
                    }
                }
                (added > 0).then_some(block)
            })
            .unwrap_or_default()
    } else {
        String::new()
    };
    let reserve = footer_reserve + outline_block.len();
    if text.len() + reserve >= budget { text = format!("{}\n", result["result_ref"].as_str().unwrap_or("Output")); }
    let mut consumed = 0;
    let mut last_line = None;
    for (offset, line) in content.split_inclusive('\n').enumerate() {
        let prefix = format!("{}\t", start + offset as u64);
        let available = budget.saturating_sub(reserve + text.len() + prefix.len());
        if available == 0 { break; }
        let (part, clipped) = truncate_utf8_bytes(line, available);
        text.push_str(&prefix);
        text.push_str(part);
        last_line = Some(start + offset as u64);
        consumed += part.len();
        if clipped { break; }
    }
    if let (Some(rendered_end), Some(tot_l)) = (last_line, result["total_lines"].as_u64()) {
        let requested_end = result["range"]["end_line"].as_u64().unwrap_or(rendered_end);
        if rendered_end < requested_end {
            let old = format!("lines {start}-{requested_end}/{tot_l}");
            let new = format!("lines {start}-{rendered_end}/{tot_l}");
            text = text.replacen(&old, &new, 1);
        }
    }
    let remaining = result["coverage"]["requested_bytes"].as_u64().unwrap_or(0) > consumed as u64;
    let truncated = remaining || result["coverage"]["complete"] == false || consumed < content.len();
    if remaining || result["coverage"]["complete"] == false {
        let next = bytes + consumed as u64;
        let total = result["total_bytes"].as_u64().unwrap_or(next);
        if next < total {
            let reference = result["result_ref"].as_str().unwrap_or("");
            let _ = write!(text, "\nMore: read(result_ref={reference:?}, start_byte={next}).");
        }
    }
    if truncated && !outline_block.is_empty() && text.len() + outline_block.len() <= budget {
        text.push_str(&outline_block);
    }
    (text, consumed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::WorkspaceConfig;
    use std::fs;

    fn test_ctx_and_journal() -> (tempfile::TempDir, WorkspaceContext, Journal) {
        let dir = tempfile::tempdir().unwrap();
        let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(dir.path())).unwrap();
        let journal = Journal::open(&dir.path().join(".sourceharness/sessions/t")).unwrap();
        (dir, ctx, journal)
    }

    #[test]
    fn observed_revision_tracks_exec_deletion_so_write_recreates_cleanly() {
        let (dir, ctx, mut journal) = test_ctx_and_journal();
        let write1 = modify(
            &ctx, &mut journal, 1, "1.1.1", "write",
            &json!({"path": "scratch.py", "content": "print(1)\n"}),
        ).unwrap();
        assert_eq!(write1["status"], "ok");
        journal.append(1, "tool_result", json!({
            "operation": "1.1.1", "name": "write", "status": "ok",
            "source": write1["source"], "revision": write1["revision"],
            "live_observation": true,
        })).unwrap();

        // Simulate exec deleting scratch.py and recording workspace_revision + changed.
        fs::remove_file(dir.path().join("scratch.py")).unwrap();
        let after_ws = super::super::validation::save_workspace(&ctx, &journal).unwrap();
        journal.append(1, "exec_receipt", json!({
            "status": "ok", "operation": "1.2.1",
            "workspace_revision": after_ws,
            "changed": ["scratch.py"],
        })).unwrap();

        assert_eq!(observed_revision(&journal, "scratch.py"), Some(None));
        let write2 = modify(
            &ctx, &mut journal, 1, "1.3.1", "write",
            &json!({"path": "scratch.py", "content": "print(2)\n"}),
        ).unwrap();
        assert_eq!(write2["status"], "ok", "write after exec rm must succeed: {write2}");
        assert_eq!(fs::read_to_string(dir.path().join("scratch.py")).unwrap(), "print(2)\n");
    }

    #[test]
    fn read_respects_gitignore_in_directory_search() {
        let (dir, ctx, mut journal) = test_ctx_and_journal();
        fs::write(dir.path().join(".gitignore"), "ignored_dir/\n*.log\n").unwrap();
        fs::create_dir_all(dir.path().join("ignored_dir")).unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("ignored_dir/noise.rs"), "needle here\n").unwrap();
        fs::write(dir.path().join("debug.log"), "needle here\n").unwrap();
        fs::write(dir.path().join("src/lib.rs"), "fn needle() {}\n").unwrap();
        fs::write(dir.path().join("src/notes.md"), "needle in docs\n").unwrap();

        let listed = read(&ctx, &mut journal, 1, &json!({"path": "."})).unwrap();
        let list_text = listed["content"].as_str().unwrap();
        assert!(list_text.contains("src/lib.rs"), "{list_text}");
        assert!(!list_text.contains("ignored_dir"), "{list_text}");
        assert!(!list_text.contains("debug.log"), "{list_text}");

        let searched = read(&ctx, &mut journal, 1, &json!({"path": ".", "pattern": "needle"})).unwrap();
        assert_eq!(searched["total_matches"], 2, "{searched}");
        assert!(!searched["content"].as_str().unwrap().contains("ignored_dir"));

    }

    #[test]
    fn read_schema_omits_removed_parameters() {
        let defs = definitions(false, &RuntimeLimits::default());
        let read_def = defs.iter().find(|d| d["name"] == "read").unwrap();
        let props = &read_def["parameters"]["properties"];
        assert!(props.get("line_count").is_none());
        assert!(props.get("glob").is_none());
        let exec_def = defs.iter().find(|d| d["name"] == "exec").unwrap();
        let exec_props = &exec_def["parameters"]["properties"];
        assert!(exec_props.get("argv").is_none());
        assert!(exec_props.get("allow_suite_pipe").is_none());
        let edit_def = defs.iter().find(|d| d["name"] == "edit").unwrap();
        let files_item = &edit_def["parameters"]["properties"]["files"]["items"];
        assert!(files_item["properties"].get("content").is_none());
    }

    /// `read(path="r1023")` is a receipt reference, not a file. Telling the
    /// model to `write` that path creates `r1023` on disk and loses the output
    /// it actually wanted.
    #[test]
    fn a_missing_receipt_shaped_path_points_at_result_ref() {
        let (_dir, ctx, mut journal) = test_ctx_and_journal();
        let result = read(&ctx, &mut journal, 1, &json!({"path": "r1023"})).unwrap();
        assert_eq!(result["code"], "FILE_NOT_FOUND", "{result}");
        let shown = present("read", &result, None);
        let text = shown.as_str().unwrap();
        assert!(text.contains("read(result_ref=\"r1023\")"), "{text}");
        assert!(!text.contains("Use write"), "{text}");

        let missing = read(&ctx, &mut journal, 1, &json!({"path": "src/absent.rs"})).unwrap();
        let text = present("read", &missing, None).as_str().unwrap().to_owned();
        assert!(text.contains("Use write"), "{text}");
        assert!(!text.contains("result_ref="), "{text}");
    }

    #[test]
    fn batch_read_records_only_the_bytes_it_actually_shows() {
        let (dir, ctx, mut journal) = test_ctx_and_journal();
        let mut paths = Vec::new();
        for file in 0..16 {
            let body = (0..500)
                .map(|line| format!("file{file:02} line{line:03} payload padding data\n"))
                .collect::<String>();
            let name = format!("f{file:02}.txt");
            fs::write(dir.path().join(&name), body).unwrap();
            paths.push(name);
        }
        let batch = read(&ctx, &mut journal, 1, &json!({
            "paths": paths
        })).unwrap();
        assert_eq!(batch["status"], "ok", "{batch}");
        let presentation = present_with_ranges("read", &batch, None);
        let rendered = presentation.text.as_str().unwrap();
        let first_file = rendered.split("\n\n").next().unwrap();
        let header = first_file.lines().next().unwrap();
        let header_end = header
            .split("(lines 1-")
            .nth(1)
            .and_then(|rest| rest.split('/').next())
            .and_then(|end| end.parse::<u64>().ok())
            .expect("workspace header reports a line range");
        let last_rendered = first_file
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .filter_map(|(number, _)| number.parse::<u64>().ok())
            .max()
            .expect("numbered content");
        assert_eq!(header_end, last_rendered, "header must match the last rendered line");
        let files = batch["files"].as_array().unwrap();
        let observations = batch_observations(files, &presentation.shown_ranges);
        assert_eq!(observations.len(), 16, "{observations:?}");
        for (index, observation) in observations.iter().enumerate() {
            let end = observation["read_range"][1].as_u64().unwrap();
            assert!(end < 12_000, "file {index} claimed bytes it never rendered: {observation}");
        }
        journal.append(1, "tool_result", json!({
            "name": "read", "status": "ok", "live_observations": observations,
        })).unwrap();

        // The rendered share ends well before byte 12,000; a later single read
        // of [12_000, 14_000) was never in context and must return content.
        let tail = read(&ctx, &mut journal, 1, &json!({
            "path": "f00.txt", "start_byte": 12_000, "end_byte": 14_000
        })).unwrap();
        assert_ne!(tail["deduped"], true, "unrendered bytes must not dedup: {tail}");
        assert!(!tail["content"].as_str().unwrap_or("").is_empty(), "{tail}");
    }

    #[test]
    fn batch_read_allocates_small_files_first_and_keeps_outline_below_2048() {
        let (dir, ctx, mut journal) = test_ctx_and_journal();
        let mut paths = Vec::new();
        // Mix 5 small files and 10 large folded Rust files (15 files total) in interleaved order.
        for i in 0..15 {
            if i % 3 == 0 {
                let name = format!("small_{i:02}.rs");
                let body = format!("pub fn small_fn_{i}() -> usize {{ {i} }}\n// tail marker {i}\n");
                fs::write(dir.path().join(&name), body).unwrap();
                paths.push(name);
            } else {
                let name = format!("large_{i:02}.rs");
                let mut body = format!("pub fn large_head_{i}() {{\n");
                for line in 0..320 {
                    body.push_str(&format!("    let _slot_{line} = {line}; // padding payload for batch read test\n"));
                }
                body.push_str(&format!("}}\n\npub fn large_tail_symbol_{i}() -> usize {{ {i} }}\n"));
                fs::write(dir.path().join(&name), body).unwrap();
                paths.push(name);
            }
        }
        let batch = read(&ctx, &mut journal, 1, &json!({"paths": paths})).unwrap();
        assert_eq!(batch["status"], "ok", "{batch}");
        let presented = present("read", &batch, None);
        let rendered = presented.as_str().unwrap();
        assert!(rendered.len() <= MAX_RESPONSE_BYTES, "batch exceeded 128 KiB: {}", rendered.len());

        let mut offsets = Vec::with_capacity(paths.len());
        for name in &paths {
            let marker = format!("{name:?} (lines ");
            let pos = rendered
                .find(&marker)
                .unwrap_or_else(|| panic!("missing file header {marker} in rendered output"));
            offsets.push(pos);
        }
        assert!(
            offsets.windows(2).all(|w| w[0] < w[1]),
            "batch output must preserve original file order: {offsets:?}"
        );
        for (i, &start) in offsets.iter().enumerate() {
            let end = offsets.get(i + 1).copied().unwrap_or(rendered.len());
            let section = &rendered[start..end];
            if i % 3 == 0 {
                assert!(section.contains(&format!("// tail marker {i}")), "small file {i} must render completely: {section}");
                assert!(!section.contains("More: read("), "small file {i} must not truncate: {section}");
            } else {
                assert!(section.contains("Outline (remaining symbols):"), "large file {i} must keep outline: {section}");
                assert!(section.contains(&format!("large_tail_symbol_{i}")), "large file {i} outline missing tail symbol: {section}");
            }
        }

        // Direct sub-2048 budget check on numbered_text: outline is preserved down to 768 bytes.
        let large_one = read(&ctx, &mut journal, 1, &json!({"path": "large_01.rs"})).unwrap();
        for tight_budget in [768usize, 1024, 1536] {
            let (snippet, consumed) = numbered_text(&large_one, tight_budget);
            assert!(snippet.len() <= tight_budget, "snippet {} exceeded budget {tight_budget}", snippet.len());
            assert!(consumed > 0, "tight budget {tight_budget} must still render content lines");
            assert!(
                snippet.contains("Outline (remaining symbols):"),
                "tight budget {tight_budget} dropped outline: {snippet}"
            );
            assert!(
                snippet.contains("large_tail_symbol_1"),
                "tight budget {tight_budget} missing outline symbol: {snippet}"
            );
        }
    }

    #[test]
    fn batch_read_shares_line_bounds_across_files() {
        let (dir, ctx, mut journal) = test_ctx_and_journal();
        fs::write(dir.path().join("a.txt"), "a1\na2\na3\na4\n").unwrap();
        fs::write(dir.path().join("b.txt"), "b1\nb2\nb3\nb4\n").unwrap();
        let batch = read(&ctx, &mut journal, 1, &json!({
            "paths": ["a.txt", "b.txt"], "start_line": 2, "end_line": 3
        })).unwrap();
        assert_eq!(batch["status"], "ok", "{batch}");
        let files = batch["files"].as_array().unwrap();
        assert_eq!(files[0]["range"]["start_line"], 2, "{files:?}");
        assert_eq!(files[0]["range"]["end_line"], 3, "{files:?}");
        let text = files[0]["content"].as_str().unwrap();
        assert!(text.contains("a2") && text.contains("a3"), "{text}");
        assert!(!text.contains("a1") && !text.contains("a4"), "{text}");

        let rejected = read(&ctx, &mut journal, 1, &json!({
            "paths": ["a.txt"], "pattern": "a2"
        })).unwrap();
        assert_eq!(rejected["code"], "INVALID_ARGUMENT", "{rejected}");
    }

    #[test]
    fn batch_read_supports_per_path_line_ranges() {
        let (dir, ctx, mut journal) = test_ctx_and_journal();
        fs::write(dir.path().join("a.txt"), "a1\na2\na3\na4\na5\n").unwrap();
        fs::write(dir.path().join("b.txt"), "b1\nb2\nb3\nb4\nb5\nb6\n").unwrap();
        let batch = read(&ctx, &mut journal, 1, &json!({
            "paths": ["a.txt:2-3", "b.txt:4-5"]
        })).unwrap();
        assert_eq!(batch["status"], "ok", "{batch}");
        let files = batch["files"].as_array().unwrap();
        assert_eq!(files[0]["source"]["path"], "a.txt", "{files:?}");
        assert_eq!(files[0]["range"]["start_line"], 2, "{files:?}");
        assert_eq!(files[0]["range"]["end_line"], 3, "{files:?}");
        assert!(files[0]["revision"].is_string(), "{files:?}");
        let a_text = files[0]["content"].as_str().unwrap();
        assert!(a_text.contains("a2") && a_text.contains("a3"), "{a_text}");
        assert!(!a_text.contains("a1") && !a_text.contains("a4"), "{a_text}");

        assert_eq!(files[1]["source"]["path"], "b.txt", "{files:?}");
        assert_eq!(files[1]["range"]["start_line"], 4, "{files:?}");
        assert_eq!(files[1]["range"]["end_line"], 5, "{files:?}");
        let b_text = files[1]["content"].as_str().unwrap();
        assert!(b_text.contains("b4") && b_text.contains("b5"), "{b_text}");
        assert!(!b_text.contains("b1") && !b_text.contains("b6"), "{b_text}");

        // A per-path suffix overrides shared bounds only for that entry.
        let mixed = read(&ctx, &mut journal, 1, &json!({
            "paths": ["a.txt:4-5", "b.txt"], "start_line": 1, "end_line": 2
        })).unwrap();
        let mixed_files = mixed["files"].as_array().unwrap();
        assert_eq!(mixed_files[0]["range"]["start_line"], 4, "{mixed}");
        assert_eq!(mixed_files[0]["range"]["end_line"], 5, "{mixed}");
        assert_eq!(mixed_files[1]["range"]["start_line"], 1, "{mixed}");
        assert_eq!(mixed_files[1]["range"]["end_line"], 2, "{mixed}");
        let rendered = present("read", &mixed, None);
        let rendered = rendered.as_str().unwrap();
        assert!(rendered.contains("a4") && rendered.contains("b1"), "{rendered}");
    }

    #[test]
    fn batch_path_suffix_parser_handles_drive_paths_and_invalid_ranges() {
        assert_eq!(super::batch_line_suffix("a.txt:2-5"), Some(("a.txt", 2, 5)));
        assert_eq!(super::batch_line_suffix("C:\\src\\a.rs:10-20"), Some(("C:\\src\\a.rs", 10, 20)));
        assert_eq!(super::batch_line_suffix("C:\\src\\a.rs"), None);
        assert_eq!(super::batch_line_suffix("name:part.rs"), None);
        assert_eq!(super::batch_line_suffix("a.txt:1-2-3"), None);

        let (dir, ctx, mut journal) = test_ctx_and_journal();
        fs::write(dir.path().join("a.txt"), "a1\na2\na3\n").unwrap();
        for spec in ["a.txt:0-2", "a.txt:3-2"] {
            let result = read(&ctx, &mut journal, 1, &json!({"paths": [spec]})).unwrap();
            assert_eq!(result["code"], "READ_BATCH_FAILED", "{result}");
            assert_eq!(result["files"][0]["code"], "INVALID_RANGE", "{result}");
        }
        let missing = read(&ctx, &mut journal, 1, &json!({"paths": ["missing.txt:1-2"]})).unwrap();
        assert_eq!(missing["files"][0]["code"], "FILE_NOT_FOUND", "{missing}");
        assert_eq!(missing["files"][0]["path"], "missing.txt", "{missing}");
    }

    #[test]
    fn folded_exec_and_job_output_advertise_pattern_search() {
        let receipt = json!({
            "status": "ok", "exit_code": 0, "preview": "line 1",
            "delivery": "folded", "result_ref": "r97", "total_bytes": 48_210, "total_lines": 612,
        });
        let exec_text = present("exec", &receipt, None).as_str().unwrap().to_owned();
        assert!(exec_text.contains("More output: read(result_ref="), "{exec_text}");
        assert!(exec_text.contains("pattern="), "{exec_text}");
        assert_eq!(exec_text.matches("read(result_ref=").count(), 2, "{exec_text}");

        // A finished job replayed with no size metadata uses the short form.
        let folded = json!({"status":"ok","exit_code":0,"preview":"done","delivery":"folded","result_ref":"r98"});
        let job_text = present("job", &folded, None).as_str().unwrap().to_owned();
        assert!(job_text.contains("More output: read(result_ref="), "{job_text}");
        assert!(job_text.contains("pattern="), "{job_text}");
    }

    /// `v2.7.0` made a finished job replay idempotently, so the schema must not
    /// still promise that a job is reported once and then forgotten.
    #[test]
    fn job_schema_describes_idempotent_replay_instead_of_forgetting() {
        let defs = definitions(false, &RuntimeLimits::default());
        let definition = defs.iter().find(|tool| tool["name"] == "job").expect("job tool definition");
        let description = definition["description"].as_str().unwrap();
        assert!(!description.contains("then forgotten"), "{description}");
        assert!(description.contains("result_ref"), "{description}");
    }

    /// `history=true` covers workspace state and receipts, not raw tool
    /// arguments; over-claiming it is what sent Run 198 looking for
    /// `tool_attempt` detail it could not find.
    #[test]
    fn read_history_schema_states_its_real_scope() {
        let defs = definitions(false, &RuntimeLimits::default());
        let definition = defs.iter().find(|tool| tool["name"] == "read").expect("read tool definition");
        let description = definition["description"].as_str().unwrap();
        for needle in ["checkpoints", "snapshots", "edits", "exec/validate/rollback receipts"] {
            assert!(description.contains(needle), "history contract lost `{needle}`: {description}");
        }
        assert!(!description.contains("causal timeline"), "history must not claim the causal timeline: {description}");
    }

    #[test]
    fn history_renders_a_read_only_exec_that_recorded_no_revisions() {
        let (dir, ctx, mut journal) = test_ctx_and_journal();
        fs::write(dir.path().join("notes.txt"), "hello\n").unwrap();
        let start = super::super::validation::save_workspace(&ctx, &journal).unwrap();
        journal.append(1, "user", json!({"text": "inspect", "workspace_revision_at_start": start})).unwrap();
        journal.append(1, "exec_receipt", json!({
            "status": "ok", "operation": "1.1.1", "read_only": true,
            "before_workspace_revision": "", "workspace_revision": "",
            "exit_code": 0, "result_ref": "r1", "changed": [],
        })).unwrap();

        let history = read(&ctx, &mut journal, 1, &json!({"history": true})).unwrap();
        assert_eq!(history["status"], "ok", "{history}");
        let text = history["content"].as_str().unwrap();
        assert!(text.contains("exec exit=0 result_ref=\"r1\""), "{text}");
        assert!(!text.contains("changed="), "an empty revision pair cannot have changed paths: {text}");
    }

    #[test]
    fn read_history_treats_dot_paths_as_session_wide_and_includes_exec_cmd_preview() {
        let (dir, ctx, mut journal) = test_ctx_and_journal();
        fs::write(dir.path().join("notes.txt"), "hello\n").unwrap();
        let start = super::super::validation::save_workspace(&ctx, &journal).unwrap();
        journal.append(1, "user", json!({"text": "inspect", "workspace_revision_at_start": start})).unwrap();
        journal.append(1, "exec_intent", json!({
            "operation": "1.1.1",
            "command": "echo   one\n  &&   echo   two",
        })).unwrap();
        journal.append(1, "exec_receipt", json!({
            "status": "ok", "operation": "1.1.1", "read_only": true,
            "before_workspace_revision": "", "workspace_revision": "",
            "exit_code": 0, "result_ref": "r1", "changed": [],
        })).unwrap();
        let long_cmd = format!("cargo test {}", "arg_".repeat(40));
        journal.append(1, "exec_intent", json!({
            "operation": "1.1.2",
            "command": long_cmd,
        })).unwrap();
        journal.append(1, "exec_receipt", json!({
            "status": "ok", "operation": "1.1.2", "read_only": true,
            "before_workspace_revision": "", "workspace_revision": "",
            "exit_code": 0, "result_ref": "r2", "changed": [],
        })).unwrap();
        // Parallel read-only execs and background jobs record `tool_attempt` + `exec_receipt` without `exec_intent`.
        let par_args = journal.put(br#"{"command":"echo parallel_batch_check"}"#).unwrap();
        journal.append(1, "tool_attempt", json!({
            "operation": "1.1.3", "round": 1, "call_id": "c3", "name": "exec", "arguments": par_args,
        })).unwrap();
        journal.append(1, "exec_receipt", json!({
            "status": "ok", "operation": "1.1.3", "read_only": true,
            "before_workspace_revision": "", "workspace_revision": "",
            "exit_code": 0, "result_ref": "r3", "changed": [],
        })).unwrap();

        for path_arg in [json!({"history": true, "path": "."}), json!({"history": true, "path": "./"}), json!({"history": true, "path": ""})] {
            let hist = read(&ctx, &mut journal, 1, &path_arg).unwrap();
            assert_eq!(hist["status"], "ok", "{path_arg} -> {hist}");
            let text = hist["content"].as_str().unwrap();
            assert!(text.contains("exec exit=0 result_ref=\"r1\" cmd=\"echo one && echo two\""), "{text}");
            assert!(text.contains("exec exit=0 result_ref=\"r2\" cmd=\"cargo test "), "{text}");
            assert!(text.contains("...\""), "{text}");
            assert!(text.contains("exec exit=0 result_ref=\"r3\" cmd=\"echo parallel_batch_check\""), "{text}");
        }
    }

    #[test]
    fn read_history_missing_prefix_suggests_matching_and_recorded_paths() {
        let (dir, ctx, mut journal) = test_ctx_and_journal();
        fs::create_dir_all(dir.path().join("src/components")).unwrap();
        fs::write(dir.path().join("src/App.tsx"), "export function App() {}\n").unwrap();
        fs::write(dir.path().join("src/components/Stage.tsx"), "export function Stage() {}\n").unwrap();
        let start = super::super::validation::save_workspace(&ctx, &journal).unwrap();
        journal.append(1, "user", json!({"text": "check", "workspace_revision_at_start": start})).unwrap();
        let _ = read(&ctx, &mut journal, 1, &json!({"path": "src/App.tsx"})).unwrap();

        // Missing `src/` prefix suggests the exact recorded workspace path.
        let miss_prefix = read(&ctx, &mut journal, 1, &json!({"history": true, "path": "App.tsx"})).unwrap();
        assert_eq!(miss_prefix["status"], "ok", "{miss_prefix}");
        let miss_text = miss_prefix["content"].as_str().unwrap();
        assert!(miss_text.contains("No archived workspace timeline entries for \"App.tsx\"."), "{miss_text}");
        assert!(miss_text.contains("Matching recorded paths: src/App.tsx."), "{miss_text}");

        // Unmatched name lists recorded session paths instead of claiming the whole session is empty.
        let unknown = read(&ctx, &mut journal, 1, &json!({"history": true, "path": "unknown.rs"})).unwrap();
        let unknown_text = unknown["content"].as_str().unwrap();
        assert!(unknown_text.contains("No archived workspace timeline entries for \"unknown.rs\"."), "{unknown_text}");
        assert!(unknown_text.contains("Recorded paths in this session: src/App.tsx."), "{unknown_text}");
    }

    #[test]
    fn read_multimodal_images_and_graceful_degradation() {
        let (dir, ctx, mut journal) = test_ctx_and_journal();
        let png_bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01";
        let jpg_bytes = b"\xFF\xD8\xFF\xE0\x00\x10JFIF\x00\x01";
        let webp_bytes = b"RIFF\x18\x00\x00\x00WEBPVP8 \x0c\x00\x00\x00";
        fs::write(dir.path().join("chart.png"), png_bytes).unwrap();
        fs::write(dir.path().join("photo.jpg"), jpg_bytes).unwrap();
        fs::write(dir.path().join("slide.webp"), webp_bytes).unwrap();
        fs::write(dir.path().join("corrupt.png"), b"not really a png").unwrap();
        fs::write(dir.path().join("notes.txt"), "hello text\n").unwrap();

        for (file, mime) in [
            ("chart.png", "image/png"),
            ("photo.jpg", "image/jpeg"),
            ("slide.webp", "image/webp"),
        ] {
            let res = read(&ctx, &mut journal, 1, &json!({"path": file})).unwrap();
            assert_eq!(res["status"], "ok", "{res}");
            assert_eq!(res["kind"], "image", "{res}");
            assert_eq!(res["media_type"], mime, "{res}");

            let presented = present_with_vision("read", &res, None, true);
            let parts = presented.text.as_array().expect("vision-enabled image read must return array blocks");
            assert_eq!(parts.len(), 2, "{parts:?}");
            assert_eq!(parts[0]["type"], "input_text");
            assert_eq!(parts[1]["type"], "input_image");
            let url = parts[1]["image_url"].as_str().unwrap();
            assert!(url.starts_with(&format!("data:{mime};base64,")), "{url}");

            let degraded = present_with_vision("read", &res, None, false);
            let text = degraded.text.as_str().expect("non-vision model must receive plain string");
            assert!(text.contains("vision disabled"), "{text}");
            assert!(!text.contains("data:image/"), "{text}");
        }

        let invalid = read(&ctx, &mut journal, 1, &json!({"path": "corrupt.png"})).unwrap();
        assert_eq!(invalid["status"], "error", "{invalid}");
        assert_eq!(invalid["code"], "INVALID_IMAGE", "{invalid}");

        let huge = vec![0u8; super::tools::MAX_IMAGE_BYTES + 16];
        fs::write(dir.path().join("huge.png"), &huge).unwrap();
        let over = read(&ctx, &mut journal, 1, &json!({"path": "huge.png"})).unwrap();
        assert_eq!(over["status"], "ok", "{over}");
        assert_eq!(over["image_omitted"], true, "{over}");
        assert_eq!(over["omitted_reason"], "IMAGE_TOO_LARGE", "{over}");
        let presented_over = present_with_vision("read", &over, None, true);
        assert!(presented_over.text.is_string(), "oversized image must degrade to text: {}", presented_over.text);

        let txt = read(&ctx, &mut journal, 1, &json!({"path": "notes.txt"})).unwrap();
        assert_eq!(txt["status"], "ok", "{txt}");
        let presented_txt = present_with_vision("read", &txt, None, true);
        assert!(presented_txt.text.as_str().unwrap().contains("1\thello text"));

        let mut gw = crate::transport::GatewayConfig::from_env();
        gw.vision = false;
        let client = crate::transport::ResponsesClient::new(gw);
        let img_res = read(&ctx, &mut journal, 1, &json!({"path": "chart.png", "force": true})).unwrap();
        let img_ref = img_res["result_ref"].as_str().unwrap().to_owned();
        let img_presented = present_with_vision("read", &img_res, None, true);
        let call = super::super::Call {
            operation: "1.1.1".to_owned(),
            call_id: "call_img".to_owned(),
            name: "read".to_owned(),
            raw_args: r#"{"path":"chart.png"}"#.to_owned(),
        };
        let fn_out = super::super::function_output(&call, &img_presented.text);
        assert!(fn_out["output"].is_array());
        let body = client.request_body(&[fn_out], None, &[]);
        let out_str = body["input"][0]["output"].as_str().expect("non-vision request_body must downgrade array output to string");
        assert!(out_str.contains("image content omitted"), "{out_str}");

        // Re-reading an image by result_ref returns the image cleanly instead of failing UTF-8 decoding.
        let by_ref = read(&ctx, &mut journal, 1, &json!({"result_ref": img_ref})).unwrap();
        assert_eq!(by_ref["status"], "ok", "{by_ref}");
        assert_eq!(by_ref["kind"], "image", "{by_ref}");
        assert_eq!(by_ref["media_type"], "image/png", "{by_ref}");

        // Text-slicing or searching an image (live path or stored result_ref) returns a structured error.
        for bad_args in [
            json!({"path": "chart.png", "start_line": 1}),
            json!({"path": "chart.png", "pattern": "PNG"}),
            json!({"result_ref": img_ref, "start_line": 1}),
            json!({"result_ref": img_ref, "pattern": "PNG"}),
        ] {
            let err = read(&ctx, &mut journal, 1, &bad_args).unwrap();
            assert_eq!(err["status"], "error", "{bad_args} -> {err}");
            assert_eq!(err["code"], "UNSUPPORTED_CONTENT", "{bad_args} -> {err}");
        }

        // Omitted oversized image (revision: null) must not emit a live observation pretending the file is absent.
        let obs = batch_observations(&[over.clone(), txt.clone()], &[None, Some((0, 11))]);
        assert_eq!(obs.len(), 1, "oversized omitted image must be skipped in batch_observations: {obs:?}");
        assert_eq!(obs[0]["path"], "notes.txt");
    }

    #[test]
    fn batch_read_caps_total_inline_image_bytes() {
        let image = |name: &str, bytes: usize| json!({
            "status": "ok",
            "kind": "image",
            "source": {"kind": "workspace", "path": name},
            "range": {"byte_start": 0, "byte_end": bytes},
            "content": format!("{name:?} (image image/png, {bytes}B, r1)"),
            "image": {"mime_type": "image/png", "bytes": bytes, "data_url": "data:image/png;base64,AAAA"},
        });
        let three_mib = 3 * 1024 * 1024;
        let batch = json!({
            "status": "ok",
            "files": [image("a.png", three_mib), image("b.png", three_mib), image("c.png", three_mib)],
        });
        let presented = present_with_vision("read", &batch, None, true);
        let parts = presented.text.as_array().expect("batch with images must return blocks");
        assert_eq!(parts.len(), 3, "only the two images within the per-call total stay inline: {parts:?}");
        let text = parts[0]["text"].as_str().unwrap();
        assert!(text.contains("total limit"), "{text}");
        assert_eq!(presented.shown_ranges.len(), 3);
        assert_eq!(presented.shown_ranges[0], Some((0, three_mib)));
        assert_eq!(presented.shown_ranges[1], Some((0, three_mib)));
        assert_eq!(presented.shown_ranges[2], None, "degraded image must have delivered=None");

        // Two 3 MiB images fit under the 8 MiB per-call cap and both stay inline.
        let two = json!({
            "status": "ok",
            "files": [image("a.png", three_mib), image("b.png", three_mib)],
        });
        let both = present_with_vision("read", &two, None, true);
        assert_eq!(both.text.as_array().unwrap().len(), 3, "two 3 MiB images must both stay inline");
        assert!(both.shown_ranges.iter().all(Option::is_some));
    }

    #[test]
    fn instructions_prefer_read_for_inspection_and_scope_exec() {
        assert!(INSTRUCTIONS.contains("Prefer read for reading live files"));
        assert!(INSTRUCTIONS.contains("paths=[...]"));
        assert!(INSTRUCTIONS.contains("workspace search (pattern)"));
        assert!(INSTRUCTIONS.contains("result_ref/history"));
        assert!(!INSTRUCTIONS.contains("avoid cat/sed substitutes for read"));
        assert!(!INSTRUCTIONS.contains("prefer stdin over heredocs"));
        assert!(INSTRUCTIONS.contains("GUI/window/cursor manipulation"));
    }
}

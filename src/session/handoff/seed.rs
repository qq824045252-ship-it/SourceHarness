use super::super::journal::{Event, Journal};
const MAX_RETAINED_FILE_BYTES: u64 = 256 * 1024;
use super::super::{Checkpoint, Session};
use super::gc::verification_exec_label;
use super::ledger::{
    evict_oldest_ledger_entry, ledger_entry_line, sort_ledger_entries, Ledger, LedgerEntry, LedgerKind,
};
use super::HandoffTrigger;
use crate::budget::{truncate_head_tail_utf8, truncate_utf8_bytes};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Hard ceiling for the rendered seed. Deterministic truncation keeps replays byte-identical.
pub(super) const MAX_SEED_BYTES: usize = 192 * 1024;
/// Above this many changed files only the first entries are rendered; the full list becomes an artifact.
const MAX_TOUCHED_FILES: usize = 150;
/// Generous safety ceiling for on-demand `git status` during handoff (only guards against hung mounts).
const GIT_STATUS_TIMEOUT: Duration = Duration::from_secs(5);
/// Cap on uncommitted git entries outside `edit`/`write` rendered in the seed.
const MAX_GIT_STATUS_ENTRIES: usize = 30;
/// Per-entry cap for earlier follow-up user/steer turns so a single pasted log cannot evict WorkingSet.
const MAX_FOLLOWUP_USER_BYTES: usize = 16 * 1024;
/// Larger per-entry cap for the latest follow-up user/steer turn.
const MAX_CURRENT_USER_BYTES: usize = 32 * 1024;

/// Maximum rendered UTF-8 bytes for L1 working set preloads (excluding section header).
const MAX_WORKING_SET_BYTES: usize = 64 * 1024;
/// Maximum bytes per preloaded workspace file snippet in L1.
const MAX_WORKING_FILE_BYTES: usize = 16 * 1024;
/// Maximum workspace files preloaded into L1.
const MAX_WORKING_FILES: usize = 8;
/// Maximum bytes for the latest failed non-stale validation preview in L1.
const MAX_WORKING_FAILURE_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct WorkingSet {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_check: Option<FailedCheckSnippet>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<WorkingFileSnippet>,
}

impl WorkingSet {
    pub fn is_empty(&self) -> bool {
        self.failed_check.is_none() && self.files.is_empty()
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct FailedCheckSnippet {
    pub check: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_ref: Option<String>,
    #[serde(default)]
    pub stale: bool,
    pub preview: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct WorkingFileSnippet {
    pub path: String,
    pub total_lines: usize,
    pub truncated: bool,
    pub snippet: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct HandoffPacket {
    pub epoch: usize,
    pub run: usize,
    pub from_event: usize,
    pub trigger: HandoffTrigger,
    pub pre_handoff_input_tokens: Option<u64>,
    pub kernel: KernelFacts,
    #[serde(default)]
    pub ledger: Ledger,
    #[serde(default, skip_serializing_if = "WorkingSet::is_empty")]
    pub working_set: WorkingSet,
    pub semantics: Option<SemanticNote>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct ActiveJobSummary {
    pub id: String,
    pub label: String,
    pub timeout_seconds: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct GitWorkingTree {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub branch: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changes: Vec<GitChange>,
    #[serde(default)]
    pub complete: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct GitChange {
    pub status: String,
    pub path: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct KernelFacts {
    pub original_prompt: String,
    pub steering_history: Vec<String>,
    pub workspace_revision: String,
    pub touched_files: Vec<TouchedFile>,
    pub touched_files_complete: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_status: Option<GitWorkingTree>,
    pub check_states: Vec<CheckState>,
    pub key_refs: Vec<AnchorRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_jobs: Vec<ActiveJobSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct TouchedFile {
    pub path: String,
    pub change: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eol: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct CheckState {
    pub check: String,
    pub passed: bool,
    pub stale: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_ref: Option<String>,
    pub event_seq: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct AnchorRef {
    pub label: String,
    pub kind: String,
    pub event_seq: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_ref: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(super) struct SemanticNote {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub completed: Vec<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub in_progress: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub next_steps: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decisions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dead_ends: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub supersedes: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub next_reads: Vec<String>,
}

/// Derive the session label from the journal directory without re-parsing CLI arguments.
pub(super) fn session_name(journal: &Journal) -> String {
    journal.dir().file_name().and_then(|n| n.to_str()).unwrap_or_default().to_owned()
}

pub(super) fn pre_handoff_input_tokens(journal: &Journal, run: usize) -> Option<u64> {
    journal.events.iter().rev()
        .filter(|e| e.run == run && e.kind == "model_response")
        .find_map(|e| e.data["usage"]["input_tokens"].as_u64())
}

pub(super) fn model_output_bytes(journal: &Journal, event: &Event) -> u64 {
    let hash = event.data["model_output"]
        .as_str()
        .or_else(|| event.data["output"].as_str());
    let Some(hash) = hash else { return 0; };
    journal.get(hash).map_or(0, |bytes| bytes.len() as u64)
}

pub(super) fn kernel_facts(session: &mut Session, cp: &Checkpoint, from_event: usize) -> Result<KernelFacts, String> {
    let (original_prompt, steering_history) =
        extract_prompts_and_steering(&session.journal.events, cp.run)?;
    let workspace_revision = String::new();
    let (touched_files, touched_files_complete, touched_anchor) =
        touched_files_from_journal(&mut session.journal, session.ctx.root(), cp.run, from_event)?;
    let git_status = capture_git_working_tree(session.ctx.root(), &touched_files);
    let check_states = check_states_from_journal(&session.journal, cp.run);
    let key_refs = key_refs(&session.journal, cp.run, touched_anchor);
    let mut active_jobs: Vec<ActiveJobSummary> = session.jobs.values().map(|entry| ActiveJobSummary {
        id: entry.id.clone(),
        label: entry.label.clone(),
        timeout_seconds: entry.timeout_secs,
    }).collect();
    active_jobs.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(KernelFacts {
        original_prompt,
        steering_history,
        workspace_revision,
        touched_files,
        touched_files_complete,
        git_status,
        check_states,
        key_refs,
        active_jobs,
    })
}

/// Strip Orca's one-shot agent-switch carry-over preamble (`[Conversation context carried over...]`
/// through `[End of prior conversation context. ...]`) so stale `[user unsent]` drafts and
/// `Respond to the user's message below.` directives are never replayed inside `# Original Task`
/// after a later handoff.
fn strip_carryover_wrapper(text: &str) -> &str {
    let trimmed = text.trim();
    if !trimmed.starts_with("[Conversation context carried over") {
        return trimmed;
    }
    const END_MARKER: &str = "[End of prior conversation context.";
    let Some(marker_pos) = trimmed.find(END_MARKER) else {
        return trimmed;
    };
    let after_marker = &trimmed[marker_pos + END_MARKER.len()..];
    let Some(close_bracket) = after_marker.find(']') else {
        return trimmed;
    };
    // A pure switch wrapper carries nothing the next epoch needs: returning the empty tail
    // lets callers drop the event entirely instead of resurrecting its `[user unsent]` draft.
    after_marker[close_bracket + 1..].trim()
}

/// Collect the root user prompt and every subsequent user/steer instruction across the session
/// chronologically (covering both `--continue` links and multi-turn `Start::Prompt` chats).
fn extract_prompts_and_steering(events: &[Event], active_run: usize) -> Result<(String, Vec<String>), String> {
    let active_user = events
        .iter()
        .rev()
        .find(|e| e.kind == "user" && e.run == active_run)
        .ok_or("The active run has no recorded user prompt")?;

    let mut original: Option<String> = None;
    let mut followups: Vec<String> = Vec::new();
    for event in events {
        match event.kind.as_str() {
            "user" => {
                if event.data["continuation"].is_object() {
                    if let Some(corr) = event.data["continuation"]["correction"]
                        .as_str()
                        .map(strip_carryover_wrapper)
                        .filter(|s| !s.is_empty())
                    {
                        followups.push(corr.to_owned());
                    }
                } else if let Some(text) = event.data["text"]
                    .as_str()
                    .map(strip_carryover_wrapper)
                    .filter(|s| !s.is_empty())
                {
                    if original.is_none() {
                        original = Some(text.to_owned());
                    } else {
                        followups.push(text.to_owned());
                    }
                }
            }
            "steer" => {
                if let Some(text) = event.data["text"]
                    .as_str()
                    .map(strip_carryover_wrapper)
                    .filter(|s| !s.is_empty())
                {
                    followups.push(text.to_owned());
                }
            }
            _ => {}
        }
    }
    let root_prompt = original.unwrap_or_else(|| {
        strip_carryover_wrapper(active_user.data["text"].as_str().unwrap_or_default()).to_owned()
    });
    let total = followups.len();
    let capped = followups
        .into_iter()
        .enumerate()
        .map(|(idx, text)| {
            let limit = if idx + 1 == total { MAX_CURRENT_USER_BYTES } else { MAX_FOLLOWUP_USER_BYTES };
            if text.len() > limit {
                truncate_head_tail_utf8(&text, limit, limit / 2).0
            } else {
                text
            }
        })
        .collect();
    Ok((root_prompt, capped))
}

pub(super) fn touched_files_from_journal(
    journal: &mut Journal, root: &Path, run: usize, from_event: usize,
) -> Result<(Vec<TouchedFile>, bool, Option<AnchorRef>), String> {
    let mut seen: BTreeMap<String, &'static str> = BTreeMap::new();
    for event in journal.events.iter().filter(|e| e.run == run) {
        if event.kind == "edit_receipt" && event.data["status"] == "ok" {
            if let Some(path) = event.data["source"]["path"].as_str() {
                seen.entry(path.to_owned()).or_insert_with(|| {
                    if event.data["before_revision"].is_null() { "added" } else { "modified" }
                });
            }
        } else if event.kind == "changeset_receipt" && event.data["status"] == "ok" {
            if let Some(items) = event.data["files"].as_array() {
                for item in items {
                    if let Some(path) = item["source"]["path"].as_str() {
                        seen.entry(path.to_owned()).or_insert_with(|| {
                            if item["before_revision"].is_null() { "added" } else { "modified" }
                        });
                    }
                }
            }
        }
    }
    let mut files = Vec::new();
    for (name, change) in seen {
        let full = root.join(name.as_str());
        let mut file = TouchedFile { path: name, change: change.to_owned(), lines: None, bytes: None, eol: None };
        match fs::metadata(&full) {
            Ok(meta) => {
                file.bytes = Some(meta.len());
                if meta.len() <= MAX_RETAINED_FILE_BYTES {
                    if let Ok(bytes) = fs::read(&full) {
                        file.lines = Some(line_count(&bytes));
                        file.eol = Some(eol_of(&bytes).to_owned());
                    }
                }
            }
            Err(_) => {
                file.change = "removed".to_owned();
            }
        }
        files.push(file);
    }
    let complete = files.len() <= MAX_TOUCHED_FILES;
    let anchor = if complete {
        None
    } else {
        let bytes = serde_json::to_vec(&files).map_err(|e| e.to_string())?;
        let artifact = journal.artifact(
            run,
            json!({"kind":"touched_files","from_event":from_event}),
            &bytes,
        )?;
        Some(AnchorRef {
            label: "touched_files".to_owned(),
            kind: "artifact".to_owned(),
            event_seq: journal.events.len(),
            result_ref: Some(artifact.result_ref),
        })
    };
    files.truncate(MAX_TOUCHED_FILES);
    Ok((files, complete, anchor))
}

/// Match the line count `read` reports: trailing newline terminates the final line instead of adding one.
fn line_count(bytes: &[u8]) -> usize {
    let newlines = bytes.iter().filter(|b| **b == b'\n').count();
    if bytes.is_empty() || bytes.ends_with(b"\n") { newlines } else { newlines + 1 }
}

fn eol_of(bytes: &[u8]) -> &'static str {
    let lf = bytes.iter().filter(|b| **b == b'\n').count();
    if lf == 0 {
        return "none";
    }
    let crlf = bytes.windows(2).filter(|w| w == b"\r\n").count();
    if crlf == 0 { "lf" } else if crlf == lf { "crlf" } else { "mixed" }
}

fn key_refs(journal: &Journal, run: usize, touched: Option<AnchorRef>) -> Vec<AnchorRef> {
    let mut refs = Vec::new();
    let failure = journal.events.iter().rev().find(|e| {
        e.run == run && e.kind == "exec_receipt" && e.data["status"] != "ok"
    });
    if let Some(event) = failure {
        refs.push(AnchorRef {
            label: "last_failure".to_owned(),
            kind: event.kind.clone(),
            event_seq: event.seq,
            result_ref: event.data["result_ref"].as_str().map(str::to_owned),
        });
    }
    if let Some(anchor) = touched {
        refs.push(anchor);
    }
    refs
}

fn check_states_from_journal(journal: &Journal, run: usize) -> Vec<CheckState> {
    let mut last_edit_seq = 0usize;
    let mut by_label: BTreeMap<String, CheckState> = BTreeMap::new();
    for event in journal.events.iter().filter(|e| e.run == run) {
        match event.kind.as_str() {
            "edit_receipt" | "changeset_receipt" if event.data["status"] == "ok" => {
                last_edit_seq = event.seq;
            }
            "exec_receipt" => {
                let Some(op) = event.data["operation"].as_str() else { continue; };
                let Some(label) = verification_exec_label(journal, run, op) else { continue; };
                let passed = event.data["status"] == "ok"
                    && event.data["exit_code"] == 0
                    && event.data["timed_out"] != true;
                by_label.insert(
                    label.clone(),
                    CheckState {
                        check: label,
                        passed,
                        stale: false,
                        result_ref: event.data["result_ref"].as_str().map(str::to_owned),
                        event_seq: event.seq,
                    },
                );
            }
            _ => {}
        }
    }
    let mut states: Vec<CheckState> = by_label.into_values().collect();
    for state in &mut states {
        state.stale = last_edit_seq > state.event_seq;
    }
    states.sort_by_key(|s| s.event_seq);
    states
}

fn run_git_with_timeout(root: &Path, args: &[&str], timeout: Duration) -> Option<Vec<u8>> {
    let mut child = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let bytes = reader.join().ok()?;
                return status.success().then_some(bytes);
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    }
}

fn capture_git_working_tree(root: &Path, touched: &[TouchedFile]) -> Option<GitWorkingTree> {
    let raw = run_git_with_timeout(
        root,
        &["status", "--porcelain=v1", "-z", "--branch", "--untracked-files=normal"],
        GIT_STATUS_TIMEOUT,
    )?;
    let prefix = if root.join(".git").exists() {
        String::new()
    } else {
        run_git_with_timeout(root, &["rev-parse", "--show-prefix"], GIT_STATUS_TIMEOUT)
            .and_then(|b| String::from_utf8(b).ok())
            .map(|s| s.trim().replace('\\', "/"))
            .unwrap_or_default()
    };
    let touched_set: HashSet<&str> = touched.iter().map(|f| f.path.as_str()).collect();
    let tree = parse_porcelain_z(&raw, &prefix, &touched_set);
    if tree.branch.is_empty() && tree.changes.is_empty() {
        None
    } else {
        Some(tree)
    }
}

pub(super) fn parse_porcelain_z(raw: &[u8], prefix: &str, touched: &HashSet<&str>) -> GitWorkingTree {
    let mut branch = String::new();
    let mut changes = Vec::new();
    let mut tokens = raw.split(|b| *b == 0);
    while let Some(tok) = tokens.next() {
        if tok.is_empty() {
            continue;
        }
        let Ok(entry) = std::str::from_utf8(tok) else { continue; };
        if let Some(rest) = entry.strip_prefix("## ") {
            branch = rest.trim().to_owned();
            continue;
        }
        if entry.len() < 4 || entry.as_bytes()[2] != b' ' {
            continue;
        }
        let xy = &entry[..2];
        let raw_path = &entry[3..];
        // Rename/copy records emit a second NUL-terminated original path that must be consumed.
        if xy.bytes().any(|b| b == b'R' || b == b'C') {
            let _ = tokens.next();
        }
        let norm = raw_path.replace('\\', "/");
        let rel = if prefix.is_empty() {
            norm.as_str()
        } else if let Some(stripped) = norm.strip_prefix(prefix) {
            stripped
        } else {
            continue;
        };
        let rel = rel.strip_prefix("./").unwrap_or(rel);
        if rel.is_empty() || touched.contains(rel) {
            continue;
        }
        let status = xy.trim();
        changes.push(GitChange {
            status: if status.is_empty() { "M".to_owned() } else { status.to_owned() },
            path: rel.to_owned(),
        });
    }
    let complete = changes.len() <= MAX_GIT_STATUS_ENTRIES;
    changes.truncate(MAX_GIT_STATUS_ENTRIES);
    GitWorkingTree { branch, changes, complete }
}

fn render_failed_check(failed: &FailedCheckSnippet) -> String {
    let mut out = format!("## Failed Check: {}", failed.check);
    match (failed.exit_code, failed.stale) {
        (Some(code), true) => out.push_str(&format!(" (exit {code}, stale)")),
        (Some(code), false) => out.push_str(&format!(" (exit {code})")),
        (None, true) => out.push_str(" (stale)"),
        (None, false) => {}
    }
    if let Some(reference) = &failed.result_ref {
        out.push_str(&format!(" [{reference}]"));
    }
    out.push('\n');
    out.push_str(failed.preview.trim_end());
    out.push('\n');
    out
}

fn render_working_file(file: &WorkingFileSnippet) -> String {
    let status = if file.truncated { "truncated" } else { "full" };
    let mut out = format!("## {} ({} lines, {status})\n", file.path, file.total_lines);
    out.push_str(file.snippet.trim_end());
    out.push('\n');
    out
}

fn rendered_working_set_bytes(ws: &WorkingSet) -> usize {
    let failed = ws.failed_check.as_ref().map_or(0, |f| render_failed_check(f).len());
    let files: usize = ws.files.iter().map(|f| render_working_file(f).len()).sum();
    failed + files
}

pub(super) fn build_working_set(
    journal: &Journal, root: &Path, run: usize, kernel: &KernelFacts, semantics: Option<&SemanticNote>,
) -> WorkingSet {
    let mut ws = WorkingSet::default();
    // 1. Latest unresolved failed verification exec preview (non-stale preferred;
    //    stale still kept if no newer verification exec passed afterward).
    let latest_pass_seq = kernel.check_states.iter().filter(|s| s.passed).map(|s| s.event_seq).max().unwrap_or(0);
    let chosen_failure = kernel
        .check_states
        .iter()
        .rev()
        .find(|s| !s.passed && !s.stale)
        .or_else(|| kernel.check_states.iter().rev().find(|s| !s.passed && s.event_seq > latest_pass_seq));
    if let Some(failed_state) = chosen_failure {
        if let Some(event) = journal.events.iter().rev().find(|e| e.seq == failed_state.event_seq) {
            let raw = event.data["preview"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .or_else(|| event.data["reason"].as_str())
                .unwrap_or("")
                .trim();
            if !raw.is_empty() {
                let (preview, _) = truncate_head_tail_utf8(raw, MAX_WORKING_FAILURE_BYTES, 1536);
                let candidate = FailedCheckSnippet {
                    check: failed_state.check.clone(),
                    exit_code: event.data["exit_code"].as_i64().map(|c| c as i32),
                    result_ref: failed_state.result_ref.clone(),
                    stale: failed_state.stale,
                    preview,
                };
                if render_failed_check(&candidate).len() <= MAX_WORKING_SET_BYTES {
                    ws.failed_check = Some(candidate);
                }
            }
        }
    }
    // 2. Active workspace file snippets from the live workspace files.
    let mut candidates: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_candidate = |raw: &str| {
        let norm = raw.trim().replace('\\', "/");
        let norm = strip_line_range_suffix(&norm);
        let norm = norm.strip_prefix("./").unwrap_or(norm).to_owned();
        if is_workspace_relative(&norm) && seen.insert(norm.clone()) {
            candidates.push(norm);
        }
    };
    if let Some(note) = semantics {
        for path in &note.next_reads {
            push_candidate(path);
        }
    }
    for event in journal.events.iter().rev().filter(|e| e.run == run) {
        match event.kind.as_str() {
            "edit_receipt" if event.data["status"] == "ok" => {
                if let Some(path) = event.data["source"]["path"].as_str() {
                    push_candidate(path);
                }
            }
            "changeset_receipt" if event.data["status"] == "ok" => {
                if let Some(items) = event.data["files"].as_array() {
                    for item in items {
                        if let Some(path) = item["source"]["path"].as_str() {
                            push_candidate(path);
                        }
                    }
                }
            }
            "tool_result" if event.data["live_observation"] == true => {
                if let Some(path) = event.data["source"]["path"].as_str() {
                    push_candidate(path);
                }
            }
            _ => {}
        }
    }
    for file in &kernel.touched_files {
        if file.change != "removed" {
            push_candidate(&file.path);
        }
    }
    for path in candidates {
        if ws.files.len() >= MAX_WORKING_FILES {
            break;
        }
        let full = root.join(&path);
        let Ok(meta) = fs::metadata(&full) else { continue; };
        if !meta.is_file() || meta.len() > MAX_RETAINED_FILE_BYTES {
            continue;
        }
        let Ok(bytes) = fs::read(&full) else { continue; };
        let Ok(text) = std::str::from_utf8(&bytes) else { continue; };
        if text.trim().is_empty() {
            continue;
        }
        let (snippet, truncated) = truncate_head_tail_utf8(text, MAX_WORKING_FILE_BYTES, 3584);
        let entry = WorkingFileSnippet {
            path,
            total_lines: line_count(&bytes),
            truncated,
            snippet,
        };
        let next_bytes = rendered_working_set_bytes(&ws) + render_working_file(&entry).len();
        if next_bytes > MAX_WORKING_SET_BYTES {
            continue;
        }
        ws.files.push(entry);
    }
    ws
}

/// Strip a trailing `:start` or `:start-end` line-range suffix (e.g. `src/foo.rs:10-50`).
fn strip_line_range_suffix(path: &str) -> &str {
    let Some((base, suffix)) = path.rsplit_once(':') else {
        return path;
    };
    if base.is_empty() || suffix.is_empty() {
        return path;
    }
    let valid_range = match suffix.split_once('-') {
        Some((start, end)) => {
            !start.is_empty()
                && !end.is_empty()
                && start.bytes().all(|b| b.is_ascii_digit())
                && end.bytes().all(|b| b.is_ascii_digit())
        }
        None => suffix.bytes().all(|b| b.is_ascii_digit()),
    };
    if valid_range { base } else { path }
}

fn is_workspace_relative(path: &str) -> bool {
    if path.is_empty() {
        return false;
    }
    let candidate = Path::new(path);
    !candidate.is_absolute()
        && candidate
            .components()
            .all(|component| matches!(component, std::path::Component::Normal(_) | std::path::Component::CurDir))
}

/// Render the deterministic handoff seed. Everything here is derived from the packet, never from the clock.
pub(super) fn render_seed(packet: &HandoffPacket) -> String {
    let mut prompt = packet.kernel.original_prompt.clone();
    let mut steering = packet.kernel.steering_history.clone();
    let mut ledger = packet.ledger.entries.clone();
    sort_ledger_entries(&mut ledger);
    let mut files = packet.kernel.touched_files.clone();
    let mut git_changes = packet
        .kernel
        .git_status
        .as_ref()
        .map(|g| g.changes.clone())
        .unwrap_or_default();
    let mut working_set = packet.working_set.clone();
    let mut semantics = packet.semantics.as_ref();
    loop {
        let text = compose(packet, &prompt, &steering, &ledger, &files, &git_changes, &working_set, semantics);
        if text.len() <= MAX_SEED_BYTES {
            return text;
        }
        // Retention priority: prompt -> steering -> semantics -> ledger -> touched_files -> git_changes -> working_set(L1).
        // The semantic note is the model's own "what I decided / what is left";
        // it is more valuable than another source-file snippet.
        if !working_set.files.is_empty() {
            working_set.files.pop();
            continue;
        }
        if working_set.failed_check.is_some() {
            working_set.failed_check = None;
            continue;
        }
        if !git_changes.is_empty() {
            git_changes.truncate(git_changes.len() / 2);
            continue;
        }
        if !files.is_empty() {
            files.truncate(files.len() / 2);
            continue;
        }
        if !ledger.is_empty() {
            evict_oldest_ledger_entry(&mut ledger);
            continue;
        }
        if semantics.is_some() {
            semantics = None;
            continue;
        }
        if steering.len() > 1 {
            let keep = steering.len() / 2;
            let drop_count = steering.len() - keep;
            steering.drain(..drop_count);
            continue;
        }
        if prompt.len() > 1024 {
            prompt = truncate_utf8_bytes(&prompt, prompt.len() / 2).0.to_owned();
            continue;
        }
        if !steering.is_empty() {
            steering.clear();
            continue;
        }
        return truncate_utf8_bytes(&text, MAX_SEED_BYTES).0.to_owned();
    }
}

#[allow(clippy::too_many_arguments)]
fn compose(
    packet: &HandoffPacket, prompt: &str, steering: &[String], ledger: &[LedgerEntry],
    files: &[TouchedFile], git_changes: &[GitChange], working_set: &WorkingSet, semantics: Option<&SemanticNote>,
) -> String {
    let mut out = String::new();
    out.push_str("# Original Task\n");
    out.push_str(prompt.trim_end());
    out.push_str("\n\n# User Corrections\n");
    if steering.is_empty() {
        out.push_str("(none)\n");
    }
    for text in steering {
        out.push_str("- ");
        out.push_str(text.trim());
        out.push('\n');
    }
    out.push_str("\n# Verified Workspace State\n");
    if !packet.kernel.workspace_revision.is_empty() {
        out.push_str("revision: ");
        out.push_str(&packet.kernel.workspace_revision);
        out.push('\n');
    } else if let Some(git) = &packet.kernel.git_status {
        if !git.branch.is_empty() {
            out.push_str("git: ");
            out.push_str(&git.branch);
            out.push('\n');
        }
    }
    if files.is_empty() {
        out.push_str("(no changed files)\n");
    }
    for file in files {
        out.push_str("- ");
        out.push_str(&file_line(file));
        out.push('\n');
    }
    if !packet.kernel.touched_files_complete {
        out.push_str("- (more files changed than shown)\n");
    }
    if !git_changes.is_empty() {
        out.push_str("\n# Uncommitted Git Changes (outside edit/write)\n");
        out.push_str("(may include pre-existing dirty files or exec edits)\n");
        for change in git_changes {
            out.push_str("- ");
            out.push_str(&change.status);
            out.push(' ');
            out.push_str(&change.path);
            out.push('\n');
        }
        if packet.kernel.git_status.as_ref().is_some_and(|g| !g.complete) {
            out.push_str("- (more uncommitted git changes than shown)\n");
        }
    }
    if !packet.kernel.check_states.is_empty() {
        out.push_str("\n# Check Status\n");
        for state in &packet.kernel.check_states {
            out.push_str("- ");
            out.push_str(&state.check);
            out.push_str(if state.passed { ": passed" } else { ": failed" });
            out.push_str(if state.stale { " (stale)" } else { "" });
            if let Some(reference) = &state.result_ref {
                out.push_str(" [");
                out.push_str(reference);
                out.push(']');
            }
            out.push('\n');
        }
    }
    out.push_str("\n# Decisions\n");
    let mut has_decisions = false;
    for entry in ledger.iter().filter(|e| e.kind == LedgerKind::Decision) {
        out.push_str(&ledger_entry_line(entry));
        has_decisions = true;
    }
    if !has_decisions {
        out.push_str("(none)\n");
    }
    out.push_str("\n# Dead Ends\n");
    let mut has_dead_ends = false;
    for entry in ledger.iter().filter(|e| e.kind == LedgerKind::DeadEnd) {
        out.push_str(&ledger_entry_line(entry));
        has_dead_ends = true;
    }
    if !has_dead_ends {
        out.push_str("(none)\n");
    }
    if !working_set.is_empty() {
        out.push_str("\n# Working Set\n");
        if let Some(failed) = &working_set.failed_check {
            out.push_str(&render_failed_check(failed));
        }
        for file in &working_set.files {
            out.push_str(&render_working_file(file));
        }
    }
    out.push_str("\n# Progress & Notes\n");
    let mut noted = false;
    if let Some(note) = semantics {
        noted |= render_items(&mut out, "Completed", &note.completed);
        if !note.in_progress.trim().is_empty() {
            out.push_str("In progress:\n");
            out.push_str(note.in_progress.trim());
            out.push('\n');
            noted = true;
        }
        noted |= render_items(&mut out, "Next steps", &note.next_steps);
        noted |= render_items(&mut out, "Read next", &note.next_reads);
    }
    if !noted {
        out.push_str("(none)\n");
    }
    if !packet.kernel.active_jobs.is_empty() {
        out.push_str("\n# Active Background Jobs\n");
        for job in &packet.kernel.active_jobs {
            out.push_str(&format!(
                "- {}: {} (timeout {}s) — poll with job(action=\"poll\", id=\"{}\"), wait with job(action=\"wait\", id=\"{}\"), or kill with job(action=\"kill\", id=\"{}\")\n",
                job.id, job.label, job.timeout_seconds, job.id, job.id, job.id
            ));
        }
    }
    out.push_str("\n# Anchors\n");
    if packet.kernel.key_refs.is_empty() {
        out.push_str("(none)\n");
    }
    for anchor in &packet.kernel.key_refs {
        out.push_str("- ");
        out.push_str(&anchor.label);
        out.push_str(": ");
        out.push_str(anchor.result_ref.as_deref().unwrap_or("no result_ref"));
        out.push_str(" (event ");
        out.push_str(&anchor.event_seq.to_string());
        out.push_str(")\n");
    }
    if let Some(current) = steering.last().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        out.push_str("\n# Current User Request\n");
        out.push_str("(Respond to this latest user message; earlier messages under # Original Task and # User Corrections are historical context unless still open.)\n");
        out.push_str(current);
        out.push('\n');
    }
    out
}

fn render_items(out: &mut String, label: &str, items: &[String]) -> bool {
    let items: Vec<&str> = items.iter().map(|item| item.trim()).filter(|item| !item.is_empty()).collect();
    if items.is_empty() {
        return false;
    }
    out.push_str(label);
    out.push_str(":\n");
    for item in items {
        out.push_str("- ");
        out.push_str(item);
        out.push('\n');
    }
    true
}

fn file_line(file: &TouchedFile) -> String {
    let mut line = format!("{} ({})", file.path, file.change);
    if let Some(lines) = file.lines {
        line.push_str(&format!(", {lines} lines"));
    }
    if let Some(bytes) = file.bytes {
        line.push_str(&format!(", {bytes} bytes"));
    }
    if let Some(eol) = &file.eol {
        line.push_str(&format!(", {eol}"));
    }
    line
}

/// Test-only access to the packet blob stored by a handoff event.
#[cfg(test)]
pub(super) fn stored_packet(session: &Session) -> serde_json::Value {
    let event = session.journal.events.iter().rev().find(|e| e.kind == "handoff").unwrap();
    session.journal.load_json(&event.data["packet"]).unwrap()
}

use super::journal::{Event, Journal};
use super::validation;
use super::{Checkpoint, Options, Session};
use crate::budget::{truncate_head_tail_utf8, truncate_utf8_bytes};
use crate::transport::{extract_final_text, GatewayConfig, HandoffEvent, NoopRunObserver, ResponsesClient, RunObserver};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::Path;

/// Hard ceiling for the rendered seed. Deterministic truncation keeps replays byte-identical.
const MAX_SEED_BYTES: usize = 64 * 1024;
/// Above this many changed files only the first entries are rendered; the full list becomes an artifact.
const MAX_TOUCHED_FILES: usize = 150;
/// Soft handoffs wait this many rounds after the previous handoff; hard handoffs never wait.
const MIN_ROUNDS_BETWEEN_HANDOFFS: usize = 3;
/// Minimum input token utilization (%) before timeline-based ContextRotGc can trigger.
const ROT_GC_MIN_INPUT_PCT: usize = 35;
/// Minimum epoch tool output bytes before ratio-based ContextRotGc can trigger.
const ROT_GC_MIN_TOOL_BYTES: u64 = 1024;
/// Single-rollback byte delta that can trigger ContextRotGc directly.
const ROT_GC_ROLLBACK_BYTES: u64 = 4096;
/// Maximum rendered UTF-8 bytes for active ledger entries (excluding section headers).
const MAX_LEDGER_BYTES: usize = 6 * 1024;
/// Maximum rendered UTF-8 bytes for L1 working set preloads (excluding section header).
const MAX_WORKING_SET_BYTES: usize = 16 * 1024;
/// Maximum bytes per preloaded workspace file snippet in L1.
const MAX_WORKING_FILE_BYTES: usize = 6 * 1024;
/// Maximum workspace files preloaded into L1.
const MAX_WORKING_FILES: usize = 4;
/// Maximum bytes for the latest failed non-stale validation preview in L1.
const MAX_WORKING_FAILURE_BYTES: usize = 6 * 1024;
/// The out-of-band turn asks for one compact JSON note and no tool calls.
const HANDOFF_NOTE_PROMPT: &str = "Checkpoint for the next context window. Do not call tools. Reply with a single JSON object and nothing else: \
{\"completed\":[\"...\"],\"in_progress\":\"...\",\"remaining\":[\"...\"],\"decisions\":[\"...\"],\"dead_ends\":[\"...\"],\"supersedes\":[\"D1\"],\"next_reads\":[\"...\"]}. \
Keep every string short and factual. List only NEW decisions/dead_ends from this epoch; use supersedes to retire obsolete D*/X* IDs.";
/// Bounds applied to model-written note fields so a runaway answer cannot flood the seed.
const MAX_NOTE_ITEMS: usize = 30;
const MAX_NOTE_TEXT: usize = 1200;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HandoffTrigger {
    Manual,
    SoftMilestone,
    HardBudget,
    ContextRotGc,
}

impl HandoffTrigger {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::SoftMilestone => "soft_milestone",
            Self::HardBudget => "hard_budget",
            Self::ContextRotGc => "context_rot_gc",
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HandoffInfo {
    pub session: String,
    pub run: usize,
    pub epoch: usize,
    pub event_seq: usize,
    pub trigger: HandoffTrigger,
    pub workspace_revision: String,
    pub packet_hash: String,
    pub seed_hash: String,
    pub seed_bytes: usize,
    pub touched_files: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum LedgerKind {
    Decision,
    DeadEnd,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct LedgerEntry {
    pub id: String,
    pub kind: LedgerKind,
    pub text: String,
    pub epoch: usize,
}

fn default_next_ledger_id() -> usize {
    1
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Ledger {
    #[serde(default = "default_next_ledger_id")]
    pub next_decision_id: usize,
    #[serde(default = "default_next_ledger_id")]
    pub next_dead_end_id: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<LedgerEntry>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored_supersedes: Vec<String>,
}

impl Default for Ledger {
    fn default() -> Self {
        Self {
            next_decision_id: 1,
            next_dead_end_id: 1,
            entries: Vec::new(),
            ignored_supersedes: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkingSet {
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
pub struct FailedCheckSnippet {
    pub check: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_ref: Option<String>,
    pub preview: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkingFileSnippet {
    pub path: String,
    pub total_lines: usize,
    pub truncated: bool,
    pub snippet: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HandoffPacket {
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
pub struct ActiveJobSummary {
    pub id: String,
    pub label: String,
    pub timeout_seconds: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KernelFacts {
    pub original_prompt: String,
    pub steering_history: Vec<String>,
    pub workspace_revision: String,
    pub touched_files: Vec<TouchedFile>,
    pub touched_files_complete: bool,
    pub check_states: Vec<CheckState>,
    pub key_refs: Vec<AnchorRef>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub active_jobs: Vec<ActiveJobSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TouchedFile {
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
pub struct CheckState {
    pub check: String,
    pub passed: bool,
    pub stale: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_ref: Option<String>,
    pub event_seq: usize,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AnchorRef {
    pub label: String,
    pub kind: String,
    pub event_seq: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result_ref: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SemanticNote {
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

/// Compact the session into a fresh epoch now. A finished run may still be checkpointed so the
/// next prompt starts from the handoff seed instead of the full transcript; runs with unresolved
/// tool calls are refused because the seed would be incomplete.
pub fn handoff_session(root: &Path, name: &str, note: Option<&str>) -> Result<HandoffInfo, String> {
    let mut session = Session::open(root, name, Options::default())?;
    perform(&mut session, note)
}

pub(super) fn perform_manual(session: &mut Session, note: Option<&str>) -> Result<HandoffInfo, String> {
    perform(session, note)
}

fn ledger_summary_tag(ledger: &Ledger) -> Option<String> {
    let d = ledger.entries.iter().filter(|e| e.kind == LedgerKind::Decision).count();
    let x = ledger.entries.iter().filter(|e| e.kind == LedgerKind::DeadEnd).count();
    (d > 0 || x > 0).then(|| format!("D{d}/X{x}"))
}

fn perform(session: &mut Session, note: Option<&str>) -> Result<HandoffInfo, String> {
    let cp = session.checkpoint()?;
    if cp.run == 0 {
        return Err("No active run to hand off.".to_owned());
    }
    // A finished run is checkpointed on purpose: the seed replaces the transcript for the next run.
    if !cp.pending.is_empty() {
        return Err("Cannot hand off while tool calls are pending. Resume or continue first.".to_owned());
    }
    let semantics = note.map(|text| SemanticNote { in_progress: text.to_owned(), ..SemanticNote::default() });
    record(session, &cp, HandoffTrigger::Manual, semantics, false, None, None).map(|(info, _)| info)
}

fn rot_pct(cp: &Checkpoint) -> u64 {
    if cp.epoch_tool_output_bytes == 0 {
        return 0;
    }
    let rot = cp.stale_read_bytes.saturating_add(cp.rolled_back_bytes);
    rot.saturating_mul(100) / cp.epoch_tool_output_bytes
}

fn record(
    session: &mut Session, cp: &Checkpoint, trigger: HandoffTrigger, semantics: Option<SemanticNote>, degraded: bool,
    note_usage: Option<serde_json::Value>, rot_gc_pct: Option<usize>,
) -> Result<(HandoffInfo, serde_json::Value), String> {
    let epoch = cp.epoch + 1;
    let from_event = session.journal.events.len();
    let kernel = kernel_facts(session, cp, from_event)?;
    let prev_ledger = previous_ledger(&session.journal, cp.run);
    let ledger = merge_ledger(prev_ledger, semantics.as_ref(), epoch);
    let working_set = build_working_set(&session.journal, cp.run, &kernel, semantics.as_ref());
    let touched_files = kernel.touched_files.len();
    let workspace_revision = kernel.workspace_revision.clone();
    let packet = HandoffPacket {
        epoch,
        run: cp.run,
        from_event,
        trigger: trigger.clone(),
        pre_handoff_input_tokens: pre_handoff_input_tokens(&session.journal, cp.run),
        kernel,
        ledger,
        working_set,
        semantics,
    };
    let packet_hash = session.journal.store_json(&serde_json::to_value(&packet).map_err(|e| e.to_string())?)?;
    let seed = render_seed(&packet);
    let seed_bytes = seed.len();
    let seed_input = json!([{"role":"user","content":seed}]);
    let seed_hash = session.journal.store_json(&seed_input)?;
    let mut data = json!({
        "epoch": epoch,
        "from_event": from_event,
        "trigger": trigger.as_str(),
        "workspace_revision": workspace_revision,
        "packet": packet_hash,
        "seed_input": seed_hash,
        "seed_bytes": seed_bytes,
        "pre_handoff_input_tokens": packet.pre_handoff_input_tokens,
        "degraded": degraded,
        "note_usage": note_usage,
        "ledger_entries": packet.ledger.entries.len(),
        "working_set_files": packet.working_set.files.len(),
        "working_set_failed_check": packet.working_set.failed_check.is_some(),
        "stale_read_bytes": cp.stale_read_bytes,
        "rolled_back_bytes": cp.rolled_back_bytes,
        "epoch_tool_output_bytes": cp.epoch_tool_output_bytes,
        "rot_pct": rot_pct(cp),
        "rot_gc_pct": rot_gc_pct,
    });
    if !packet.ledger.ignored_supersedes.is_empty() {
        data["ignored_supersedes"] = json!(packet.ledger.ignored_supersedes);
    }
    let event_seq = session.journal.append(cp.run, "handoff", data)?;
    Ok((HandoffInfo {
        session: session_name(&session.journal),
        run: cp.run,
        epoch,
        event_seq,
        trigger,
        workspace_revision,
        packet_hash,
        seed_hash,
        seed_bytes,
        touched_files,
    }, seed_input))
}

/// Derive the session label from the journal directory without re-parsing CLI arguments.
fn session_name(journal: &Journal) -> String {
    journal.dir().file_name().and_then(|n| n.to_str()).unwrap_or_default().to_owned()
}

fn pre_handoff_input_tokens(journal: &Journal, run: usize) -> Option<u64> {
    journal.events.iter().rev()
        .filter(|e| e.run == run && e.kind == "model_response")
        .find_map(|e| e.data["usage"]["input_tokens"].as_u64())
}

fn model_output_bytes(journal: &Journal, event: &Event) -> u64 {
    let hash = event.data["model_output"]
        .as_str()
        .or_else(|| event.data["output"].as_str());
    let Some(hash) = hash else { return 0; };
    journal.get(hash).map_or(0, |bytes| bytes.len() as u64)
}

fn invalidate_path(cp: &mut Checkpoint, path: &str) {
    if let Some(reads) = cp.epoch_reads.remove(path) {
        for (seq, bytes) in reads {
            if !cp.rolled_back_seqs.contains(&seq) && cp.stale_read_seqs.insert(seq) {
                cp.stale_read_bytes = cp.stale_read_bytes.saturating_add(bytes);
            }
        }
    }
}

/// Single-point epoch shadow accounting shared identically by live execution and journal replay.
pub(super) fn account_event(cp: &mut Checkpoint, journal: &Journal, event: &Event) {
    if cp.run == 0 || event.run != cp.run || event.seq <= cp.epoch_start_event {
        return;
    }
    match event.kind.as_str() {
        "tool_result" | "tool_skipped" | "tool_reconciled" => {
            let bytes = model_output_bytes(journal, event);
            cp.epoch_tool_output_bytes = cp.epoch_tool_output_bytes.saturating_add(bytes);
            if event.kind == "tool_result"
                && event.data["name"] == "read"
                && event.data["live_observation"] == true
            {
                if let Some(path) = event.data["source"]["path"].as_str() {
                    cp.epoch_reads
                        .entry(path.to_owned())
                        .or_default()
                        .push((event.seq, bytes));
                }
            }
        }
        "edit_receipt" if event.data["status"] == "ok" => {
            if let Some(path) = event.data["source"]["path"].as_str() {
                invalidate_path(cp, path);
            }
        }
        "changeset_receipt" if event.data["status"] == "ok" => {
            if let Some(files) = event.data["files"].as_array() {
                for file in files {
                    if let Some(path) = file["source"]["path"].as_str() {
                        invalidate_path(cp, path);
                    }
                }
            }
        }
        "rollback_receipt" if event.data["status"] == "ok" && event.data["dry_run"] != true => {
            let Some(checkpoint_event) = event.data["checkpoint_event"].as_u64() else { return; };
            let lo = (checkpoint_event as usize).max(cp.epoch_start_event);
            let hi = event.seq;
            if hi <= lo {
                return;
            }
            for reads in cp.epoch_reads.values_mut() {
                reads.retain(|(seq, _)| *seq <= lo || *seq > hi);
            }
            cp.epoch_reads.retain(|_, reads| !reads.is_empty());
            let mut delta: u64 = 0;
            for prev in &journal.events {
                if prev.run != cp.run || prev.seq <= lo || prev.seq > hi {
                    continue;
                }
                if !matches!(prev.kind.as_str(), "tool_result" | "tool_skipped" | "tool_reconciled") {
                    continue;
                }
                if !cp.rolled_back_seqs.insert(prev.seq) {
                    continue;
                }
                let bytes = model_output_bytes(journal, prev);
                if cp.stale_read_seqs.remove(&prev.seq) {
                    cp.stale_read_bytes = cp.stale_read_bytes.saturating_sub(bytes);
                }
                cp.rolled_back_bytes = cp.rolled_back_bytes.saturating_add(bytes);
                delta = delta.saturating_add(bytes);
            }
            cp.max_rollback_bytes = cp.max_rollback_bytes.max(delta);
        }
        _ => {}
    }
}

/// Decides whether the active run needs a new epoch at this turn boundary.
/// Trigger precedence: HardBudget -> SoftMilestone -> ContextRotGc.
pub(super) fn should_handoff(config: &GatewayConfig, cp: &Checkpoint, journal: &Journal) -> Option<HandoffTrigger> {
    let window = config.context_window;
    if window == 0 || cp.round == 0 || !cp.pending.is_empty() {
        return None;
    }
    let tokens = effective_input_tokens(cp);
    let hard = (window.saturating_mul(config.handoff_hard_pct) / 100) as u64;
    if tokens >= hard {
        return Some(HandoffTrigger::HardBudget);
    }
    let cooldown_met = cp.round.saturating_sub(cp.last_handoff_round) >= MIN_ROUNDS_BETWEEN_HANDOFFS;
    let soft = (window.saturating_mul(config.handoff_soft_pct) / 100) as u64;
    if tokens >= soft && cooldown_met && green_since_last_request(journal, cp.run) {
        return Some(HandoffTrigger::SoftMilestone);
    }
    let rot_min_input = (window.saturating_mul(ROT_GC_MIN_INPUT_PCT) / 100) as u64;
    if config.rot_gc_pct > 0
        && tokens >= rot_min_input
        && cooldown_met
        && cp.epoch_tool_output_bytes >= ROT_GC_MIN_TOOL_BYTES
    {
        let rot_bytes = cp.stale_read_bytes.saturating_add(cp.rolled_back_bytes);
        let ratio_hit = rot_bytes.saturating_mul(100)
            >= (config.rot_gc_pct as u64).saturating_mul(cp.epoch_tool_output_bytes);
        if ratio_hit || cp.max_rollback_bytes >= ROT_GC_ROLLBACK_BYTES {
            return Some(HandoffTrigger::ContextRotGc);
        }
    }
    None
}

fn effective_input_tokens(cp: &Checkpoint) -> u64 {
    if cp.last_input_tokens > 0 {
        return cp.last_input_tokens;
    }
    serde_json::to_string(&cp.input).map(|text| text.len() as u64 / 3).unwrap_or(0)
}

fn is_verification_exec(journal: &Journal, run: usize, operation: &str) -> bool {
    let Some(intent) = journal.events.iter().rev().find(|e| {
        e.run == run && e.kind == "exec_intent" && e.data["operation"].as_str() == Some(operation)
    }) else {
        return false;
    };
    let family = if let Some(cmd) = intent.data["command"].as_str() {
        super::output::detect_tool_from_command(cmd)
    } else if let Some(argv) = intent.data["argv"].as_array() {
        let args: Vec<String> = argv.iter().filter_map(serde_json::Value::as_str).map(str::to_owned).collect();
        super::output::detect_tool_from_argv(&args)
    } else {
        super::output::ToolFamily::Generic
    };
    matches!(
        family,
        super::output::ToolFamily::Cargo | super::output::ToolFamily::Pytest | super::output::ToolFamily::NodeJs
    ) || intent.data["command"].as_str().is_some_and(|cmd| {
        let low = cmd.to_ascii_lowercase();
        low.contains("go test") || low.contains("unittest") || low.contains("ctest") || low.contains("make test")
    })
}

fn green_since_last_request(journal: &Journal, run: usize) -> bool {
    for event in journal.events.iter().rev() {
        if event.run != run {
            continue;
        }
        if event.kind == "model_request" {
            return false;
        }
        if event.kind == "validation_receipt"
            && event.data["passed"] == true
            && event.data["workspace_changed_during_check"] == false
        {
            return true;
        }
        if event.kind == "exec_receipt"
            && event.data["status"] == "ok"
            && event.data["exit_code"] == 0
            && event.data["timed_out"] != true
            && event.data["operation"]
                .as_str()
                .is_some_and(|op| is_verification_exec(journal, run, op))
        {
            return true;
        }
    }
    false
}

#[derive(Deserialize, Default)]
struct RawNote {
    #[serde(default)]
    completed: Vec<String>,
    #[serde(default)]
    in_progress: String,
    #[serde(default)]
    remaining: Vec<String>,
    #[serde(default)]
    decisions: Vec<String>,
    #[serde(default)]
    dead_ends: Vec<String>,
    #[serde(default)]
    supersedes: Vec<String>,
    #[serde(default)]
    next_reads: Vec<String>,
}

fn parse_semantic_note(text: &str) -> Option<SemanticNote> {
    let trimmed = text.trim();
    let body = if let Some(rest) = trimmed.strip_prefix("```") {
        let rest = rest.split_once('\n').map(|(_, rest)| rest).unwrap_or(rest);
        rest.strip_suffix("```").unwrap_or(rest).trim()
    } else {
        trimmed
    };
    let (start, end) = (body.find('{')?, body.rfind('}')?);
    if end < start {
        return None;
    }
    let raw: RawNote = serde_json::from_str(&body[start..=end]).ok()?;
    Some(SemanticNote {
        completed: clean_items(raw.completed),
        in_progress: clean_text(&raw.in_progress),
        next_steps: clean_items(raw.remaining),
        decisions: clean_items(raw.decisions),
        dead_ends: clean_items(raw.dead_ends),
        supersedes: clean_items(raw.supersedes),
        next_reads: clean_items(raw.next_reads),
    })
}

fn clean_text(text: &str) -> String {
    truncate_utf8_bytes(text.trim(), MAX_NOTE_TEXT).0.to_owned()
}

fn clean_items(items: Vec<String>) -> Vec<String> {
    items.into_iter().take(MAX_NOTE_ITEMS).map(|item| clean_text(&item)).filter(|item| !item.is_empty()).collect()
}

impl Session {
    /// Runs the out-of-band handoff turn at a clean round boundary and swaps the in-memory prefix.
    pub(super) fn maybe_handoff(
        &mut self, client: &ResponsesClient, cp: &mut Checkpoint, observer: &mut dyn RunObserver,
    ) -> Result<(), String> {
        let Some(trigger) = should_handoff(client.config(), cp, &self.journal) else {
            return Ok(());
        };
        if !self.jobs.is_empty() && matches!(trigger, HandoffTrigger::SoftMilestone | HandoffTrigger::ContextRotGc) {
            return Ok(());
        }
        let max_handoffs = client.config().max_handoffs_per_run;
        if max_handoffs > 0 && cp.handoff_count >= max_handoffs {
            self.journal.append(cp.run, "paused", json!({
                "reason":"HANDOFF_LIMIT_REACHED","round":cp.round,"handoffs":cp.handoff_count,"max_handoffs":max_handoffs
            }))?;
            observer.on_paused("HANDOFF_LIMIT_REACHED", cp.round);
            return Err(format!(
                "Handoff limit reached ({max_handoffs} per run). Continue the task with a correction or start a new run."
            ));
        }
        let pre_tokens = pre_handoff_input_tokens(&self.journal, cp.run);
        let (semantics, degraded, note_usage) = self.request_semantic_note(client, cp, observer);
        if self.cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Ok(());
        }
        // A failed summarization call used to clear the whole transcript anyway.
        // For an automatic handoff that is strictly worse than keeping the
        // context: skip it and retry on the next eligible round. A manual or
        // hard-budget handoff still proceeds with deterministic facts.
        if degraded && matches!(trigger, HandoffTrigger::SoftMilestone | HandoffTrigger::ContextRotGc) {
            self.journal.append(cp.run, "handoff_skipped", json!({
                "round": cp.round, "trigger": trigger.as_str(), "reason": "SUMMARY_UNAVAILABLE",
            }))?;
            return Ok(());
        }
        self.apply_recorded_handoff(
            cp, trigger, semantics, degraded, note_usage, Some(client.config().rot_gc_pct), pre_tokens, observer,
        )
    }

    /// Triggered when the upstream rejects a turn for exceeding its context window.
    /// Skips the semantic-note model call (which would also overflow) and compacts
    /// deterministically so the run can retry immediately instead of dying in a 400 loop.
    pub(super) fn emergency_handoff(
        &mut self, client: &ResponsesClient, cp: &mut Checkpoint, observer: &mut dyn RunObserver,
    ) -> Result<bool, String> {
        if !cp.pending.is_empty() {
            return Ok(false);
        }
        let max_handoffs = client.config().max_handoffs_per_run;
        if max_handoffs > 0 && cp.handoff_count >= max_handoffs {
            return Ok(false);
        }
        let pre_tokens = pre_handoff_input_tokens(&self.journal, cp.run);
        self.apply_recorded_handoff(
            cp, HandoffTrigger::HardBudget, None, true, None, Some(client.config().rot_gc_pct), pre_tokens, observer,
        )?;
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_recorded_handoff(
        &mut self,
        cp: &mut Checkpoint,
        trigger: HandoffTrigger,
        semantics: Option<SemanticNote>,
        degraded: bool,
        note_usage: Option<serde_json::Value>,
        rot_gc_pct: Option<usize>,
        pre_tokens: Option<u64>,
        observer: &mut dyn RunObserver,
    ) -> Result<(), String> {
        let (info, seed_input) = record(
            self, cp, trigger, semantics, degraded, note_usage, rot_gc_pct,
        )?;
        let ledger_tag = ledger_summary_tag(&previous_ledger(&self.journal, cp.run));
        observer.on_handoff(&HandoffEvent {
            epoch: info.epoch,
            trigger: info.trigger.as_str().to_owned(),
            degraded,
            pre_tokens,
            seed_bytes: info.seed_bytes,
            ledger_tag,
        });
        cp.input = seed_input.as_array().cloned().unwrap_or_default();
        cp.epoch += 1;
        cp.handoff_count += 1;
        cp.last_handoff_round = cp.round;
        cp.last_input_tokens = 0;
        cp.reset_epoch_accounting(info.event_seq);
        cp.accounted_events = self.journal.events.len();
        cp.attached_steering.clear();
        cp.queued_steering.clear();
        cp.guard_pause = None;
        Ok(())
    }

    fn request_semantic_note(
        &self, client: &ResponsesClient, cp: &Checkpoint, observer: &mut dyn RunObserver,
    ) -> (Option<SemanticNote>, bool, Option<serde_json::Value>) {
        let mut input = cp.input.clone();
        input.push(json!({"role":"user","content":HANDOFF_NOTE_PROMPT}));
        // Reuse the main loop's tool definitions so the static prefix is byte-identical and the
        // whole conversation can be read from the prompt cache. `tool_choice: none` is deliberately
        // absent: this gateway strips the tools array when it is set, which defeats the cache and
        // costs more than the prompt's "do not call tools" instruction saves.
        let definitions = self.tool_definitions();
        let instructions = self.instructions();
        let body = client.request_body(&input, Some(&instructions), &definitions);
        for attempt in 1..=crate::transport::MAX_REQUEST_ATTEMPTS {
            if self.cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return (None, true, None);
            }
            let started = std::time::Instant::now();
            match client.send_turn(&body, &mut NoopRunObserver, Some(&self.cancel)) {
                Ok(response) => {
                    let usage = Some(json!({
                        "input_tokens": response.usage.input_tokens,
                        "cached_input_tokens": response.usage.cached_input_tokens,
                        "output_tokens": response.usage.output_tokens,
                        "total_tokens": response.usage.total_tokens,
                    }));
                    let text = extract_final_text(&response.output_items);
                    return match parse_semantic_note(&text) {
                        Some(note) => (Some(note), false, usage),
                        None => (None, true, usage),
                    };
                }
                Err(error) => {
                    if self.cancel.load(std::sync::atomic::Ordering::Relaxed) {
                        return (None, true, None);
                    }
                    if let Some(delay) = error.retry_delay(attempt) {
                        observer.on_tool_progress(
                            "handoff",
                            &format!("retry {attempt}/{}", crate::transport::MAX_REQUEST_ATTEMPTS - 1),
                            started.elapsed().as_millis(),
                            &error.to_string(),
                        );
                        if super::sleep_cancellable(delay, &self.cancel) {
                            return (None, true, None);
                        }
                    } else {
                        return (None, true, None);
                    }
                }
            }
        }
        (None, true, None)
    }
}

fn kernel_facts(session: &mut Session, cp: &Checkpoint, from_event: usize) -> Result<KernelFacts, String> {
    let start = session.journal.events.iter().rev()
        .find(|e| e.kind == "user" && e.run == cp.run)
        .ok_or("The active run has no recorded user prompt")?;
    let original_prompt = original_prompt(&session.journal.events, start);
    let baseline = start.data["workspace_revision_at_start"].as_str()
        .ok_or("The active run has no recorded workspace baseline")?.to_owned();
    let steering_history: Vec<String> = session.journal.events.iter()
        .filter(|e| e.run == cp.run && e.kind == "steer")
        .filter_map(|e| e.data["text"].as_str().map(str::to_owned))
        .collect();
    let workspace_revision = validation::save_workspace(&session.ctx, &session.journal)?;
    let (touched_files, touched_files_complete, touched_anchor) = touched_files(
        &mut session.journal, session.ctx.root(), &baseline, &workspace_revision, cp.run, from_event,
    )?;
    let check_states = check_states(&session.journal, cp.run, &workspace_revision);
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
        check_states,
        key_refs,
        active_jobs,
    })
}

/// Follow `continuation.run` back to the root prompt so repeated `--continue` runs keep the task.
fn original_prompt(events: &[Event], start: &Event) -> String {
    let mut event = start;
    let mut hops = 0;
    while let Some(previous_run) = event.data["continuation"]["run"].as_u64() {
        hops += 1;
        if hops > events.len() {
            break;
        }
        let Some(found) = events.iter().rev().find(|e| e.kind == "user" && e.run as u64 == previous_run) else {
            break;
        };
        event = found;
    }
    event.data["text"].as_str().unwrap_or_default().to_owned()
}

fn touched_files(
    journal: &mut Journal, root: &Path, baseline: &str, current: &str, run: usize, from_event: usize,
) -> Result<(Vec<TouchedFile>, bool, Option<AnchorRef>), String> {
    let before: BTreeMap<String, String> = serde_json::from_slice(&journal.get(baseline)?).map_err(|e| e.to_string())?;
    let after: BTreeMap<String, String> = serde_json::from_slice(&journal.get(current)?).map_err(|e| e.to_string())?;
    let names: BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    let mut files = Vec::new();
    for name in names {
        let change = match (before.get(name), after.get(name)) {
            (None, Some(_)) => "added",
            (Some(_), None) => "removed",
            (Some(old), Some(new)) if old != new => "modified",
            _ => continue,
        };
        let mut file = TouchedFile { path: name.clone(), change: change.to_owned(), lines: None, bytes: None, eol: None };
        if after.contains_key(name) {
            let full = root.join(name.as_str());
            if let Ok(meta) = fs::metadata(&full) {
                file.bytes = Some(meta.len());
                if meta.len() <= super::validation::MAX_RETAINED_SNAPSHOT_BYTES {
                    if let Ok(bytes) = fs::read(&full) {
                        file.lines = Some(line_count(&bytes));
                        file.eol = Some(eol_of(&bytes).to_owned());
                    }
                }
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
            json!({"kind":"touched_files","from_event":from_event,"workspace_revision":current}),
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

fn check_states(journal: &Journal, run: usize, current: &str) -> Vec<CheckState> {
    let mut seen = HashSet::new();
    let mut states = Vec::new();
    for event in journal.events.iter().rev().filter(|e| e.run == run && e.kind == "validation_receipt") {
        let Some(check) = event.data["check"].as_str() else { continue };
        if !seen.insert(check.to_owned()) {
            continue;
        }
        states.push(CheckState {
            check: check.to_owned(),
            passed: event.data["passed"] == true,
            stale: event.data["workspace_revision"].as_str() != Some(current),
            result_ref: event.data["result_ref"].as_str().map(str::to_owned),
            event_seq: event.seq,
        });
    }
    states.reverse();
    states
}

fn key_refs(journal: &Journal, run: usize, touched: Option<AnchorRef>) -> Vec<AnchorRef> {
    let mut refs = Vec::new();
    if let Some(event) = journal.events.iter().rev()
        .find(|e| e.run == run && e.kind == "validation_receipt" && e.data["passed"] == true)
    {
        refs.push(AnchorRef {
            label: "last_green_check".to_owned(),
            kind: "validation_receipt".to_owned(),
            event_seq: event.seq,
            result_ref: event.data["result_ref"].as_str().map(str::to_owned),
        });
    }
    let failure = journal.events.iter().rev().find(|e| {
        e.run == run && ((e.kind == "exec_receipt" && e.data["status"] != "ok")
            || (e.kind == "validation_receipt" && e.data["passed"] == false))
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

fn ledger_kind_rank(kind: &LedgerKind) -> u8 {
    match kind {
        LedgerKind::Decision => 0,
        LedgerKind::DeadEnd => 1,
    }
}

fn ledger_entry_seq(id: &str) -> usize {
    id.get(1..).and_then(|num| num.parse::<usize>().ok()).unwrap_or(usize::MAX)
}

fn ledger_entry_line(entry: &LedgerEntry) -> String {
    format!("- [{}] {}\n", entry.id, entry.text.trim())
}

fn rendered_ledger_bytes(entries: &[LedgerEntry]) -> usize {
    entries.iter().map(|entry| ledger_entry_line(entry).len()).sum()
}

fn evict_oldest_ledger_entry(entries: &mut Vec<LedgerEntry>) {
    if let Some((idx, _)) = entries
        .iter()
        .enumerate()
        .min_by_key(|(_, entry)| (entry.epoch, ledger_entry_seq(&entry.id), ledger_kind_rank(&entry.kind)))
    {
        entries.remove(idx);
    }
}

fn sort_ledger_entries(entries: &mut [LedgerEntry]) {
    entries.sort_by_key(|entry| (ledger_kind_rank(&entry.kind), ledger_entry_seq(&entry.id)));
}

fn previous_ledger(journal: &Journal, run: usize) -> Ledger {
    let Some(event) = journal.events.iter().rev().find(|e| e.run == run && e.kind == "handoff") else {
        return Ledger::default();
    };
    let Ok(packet_val) = journal.load_json(&event.data["packet"]) else {
        return Ledger::default();
    };
    let mut ledger: Ledger = serde_json::from_value(packet_val["ledger"].clone()).unwrap_or_default();
    if ledger.next_decision_id == 0 {
        ledger.next_decision_id = 1;
    }
    if ledger.next_dead_end_id == 0 {
        ledger.next_dead_end_id = 1;
    }
    ledger.ignored_supersedes.clear();
    ledger
}

/// The note turn often echoes an id it saw in the seed ("D3: ..."). The kernel
/// owns the ids, so drop a leading label before assigning a fresh one.
fn strip_ledger_label(text: &str, marker: char) -> &str {
    let trimmed = text.trim();
    let (body, bracketed) = match trimmed.strip_prefix('[') {
        Some(rest) => (rest, true),
        None => (trimmed, false),
    };
    match body.chars().next() {
        Some(c) if c.eq_ignore_ascii_case(&marker) => {}
        _ => return trimmed,
    }
    let rest = &body[marker.len_utf8()..];
    let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    if digits == 0 {
        return trimmed;
    }
    let mut tail = &rest[digits..];
    if bracketed {
        let Some(after) = tail.strip_prefix(']') else { return trimmed; };
        tail = after;
    }
    let tail = tail.trim_start();
    if bracketed {
        return tail;
    }
    if let Some(after) = tail.strip_prefix(':').or_else(|| tail.strip_prefix('.')) {
        return after.trim_start();
    }
    trimmed
}

fn merge_ledger(mut ledger: Ledger, semantics: Option<&SemanticNote>, epoch: usize) -> Ledger {
    ledger.ignored_supersedes.clear();
    if let Some(note) = semantics {
        // 1. Apply supersedes first so retired entries free budget before eviction.
        for raw in &note.supersedes {
            let target = raw.trim().to_ascii_uppercase();
            if target.is_empty() {
                continue;
            }
            if let Some(pos) = ledger.entries.iter().position(|e| e.id.eq_ignore_ascii_case(&target)) {
                ledger.entries.remove(pos);
            } else if !ledger.ignored_supersedes.contains(&target) {
                ledger.ignored_supersedes.push(target);
            }
        }
        // 2. Append new decisions and dead ends with kernel-assigned D*/X* IDs.
        for raw in &note.decisions {
            let text = strip_ledger_label(raw, 'D');
            if text.is_empty() || ledger.entries.iter().any(|e| e.kind == LedgerKind::Decision && e.text == text) {
                continue;
            }
            let id = format!("D{}", ledger.next_decision_id);
            ledger.next_decision_id += 1;
            ledger.entries.push(LedgerEntry { id, kind: LedgerKind::Decision, text: text.to_owned(), epoch });
        }
        for raw in &note.dead_ends {
            let text = strip_ledger_label(raw, 'X');
            if text.is_empty() || ledger.entries.iter().any(|e| e.kind == LedgerKind::DeadEnd && e.text == text) {
                continue;
            }
            let id = format!("X{}", ledger.next_dead_end_id);
            ledger.next_dead_end_id += 1;
            ledger.entries.push(LedgerEntry { id, kind: LedgerKind::DeadEnd, text: text.to_owned(), epoch });
        }
    }
    // 3. Enforce rendered UTF-8 byte ceiling (excluding section headers) by evicting smallest/oldest IDs.
    while rendered_ledger_bytes(&ledger.entries) > MAX_LEDGER_BYTES && !ledger.entries.is_empty() {
        evict_oldest_ledger_entry(&mut ledger.entries);
    }
    sort_ledger_entries(&mut ledger.entries);
    ledger
}

fn render_failed_check(failed: &FailedCheckSnippet) -> String {
    let mut out = format!("## Failed Check: {}", failed.check);
    if let Some(code) = failed.exit_code {
        out.push_str(&format!(" (exit {code})"));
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

fn build_working_set(
    journal: &Journal, run: usize, kernel: &KernelFacts, semantics: Option<&SemanticNote>,
) -> WorkingSet {
    let mut ws = WorkingSet::default();
    // 1. Latest failed non-stale validation check preview.
    if let Some(failed_state) = kernel.check_states.iter().rev().find(|s| !s.passed && !s.stale) {
        if let Some(event) = journal.events.iter().rev().find(|e| e.seq == failed_state.event_seq) {
            let raw = event.data["reason"]
                .as_str()
                .or_else(|| event.data["preview"].as_str())
                .unwrap_or("")
                .trim();
            if !raw.is_empty() {
                let (preview, _) = truncate_head_tail_utf8(raw, MAX_WORKING_FAILURE_BYTES, 1536);
                let candidate = FailedCheckSnippet {
                    check: failed_state.check.clone(),
                    exit_code: event.data["exit_code"].as_i64().map(|c| c as i32),
                    result_ref: failed_state.result_ref.clone(),
                    preview,
                };
                if render_failed_check(&candidate).len() <= MAX_WORKING_SET_BYTES {
                    ws.failed_check = Some(candidate);
                }
            }
        }
    }
    // 2. Active workspace file snippets from the current verified workspace_revision manifest.
    let manifest: BTreeMap<String, String> = journal
        .get(&kernel.workspace_revision)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default();
    if manifest.is_empty() {
        return ws;
    }
    let mut candidates: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push_candidate = |raw: &str| {
        let norm = raw.trim().replace('\\', "/");
        let norm = norm.strip_prefix("./").unwrap_or(&norm).to_owned();
        if !norm.is_empty() && manifest.contains_key(&norm) && seen.insert(norm.clone()) {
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
        let Some(blob_hash) = manifest.get(&path) else { continue; };
        let Ok(bytes) = journal.get(blob_hash) else { continue; };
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

/// Render the deterministic handoff seed. Everything here is derived from the packet, never from the clock.
fn render_seed(packet: &HandoffPacket) -> String {
    let mut prompt = packet.kernel.original_prompt.clone();
    let mut steering = packet.kernel.steering_history.clone();
    let mut ledger = packet.ledger.entries.clone();
    sort_ledger_entries(&mut ledger);
    let mut files = packet.kernel.touched_files.clone();
    let mut working_set = packet.working_set.clone();
    let mut semantics = packet.semantics.as_ref();
    loop {
        let text = compose(packet, &prompt, &steering, &ledger, &files, &working_set, semantics);
        if text.len() <= MAX_SEED_BYTES {
            return text;
        }
        // Retention priority: prompt -> steering -> semantics -> ledger -> touched_files -> working_set(L1).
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
            steering.truncate(steering.len() / 2);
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

fn compose(
    packet: &HandoffPacket, prompt: &str, steering: &[String], ledger: &[LedgerEntry],
    files: &[TouchedFile], working_set: &WorkingSet, semantics: Option<&SemanticNote>,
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
    out.push_str("revision: ");
    out.push_str(&packet.kernel.workspace_revision);
    out.push('\n');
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
    out.push_str("\n# Check Status\n");
    if packet.kernel.check_states.is_empty() {
        out.push_str("(no checks recorded)\n");
    }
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
fn stored_packet(session: &Session) -> serde_json::Value {
    let event = session.journal.events.iter().rev().find(|e| e.kind == "handoff").unwrap();
    session.journal.load_json(&event.data["packet"]).unwrap()
}

#[cfg(test)]
mod tests {
    use super::super::{guard, rollback};
    use super::super::{compact, validation};
    use super::*;
    use std::path::Path;

    fn open(root: &Path) -> Session {
        Session::open(root, "work", Options::default()).unwrap()
    }

    fn seed_text(session: &Session) -> String {
        let event = session.journal.events.iter().rev().find(|e| e.kind == "handoff").unwrap();
        let seed = session.journal.load_json(&event.data["seed_input"]).unwrap();
        seed[0]["content"].as_str().unwrap().to_owned()
    }

    fn handoff_count(session: &Session) -> usize {
        session.journal.events.iter().filter(|e| e.kind == "handoff").count()
    }

    #[test]
    fn handoff_builds_deterministic_seed_and_resets_cp_input() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "v1\n").unwrap();
        let mut session = open(root.path());
        let base = validation::save_workspace(&session.ctx, &session.journal).unwrap();
        session.journal.append(1, "user", json!({
            "text": "Original task: fix the parser.", "profile": {}, "workspace_revision_at_start": base,
        })).unwrap();
        let steer = session.journal.append(1, "steer", json!({"text":"Use the streaming approach."})).unwrap();
        session.journal.append(1, "model_request", json!({"round":1,"steer_events":[steer]})).unwrap();
        let call = session.journal.store_json(&json!([
            {"type":"function_call","call_id":"c1","name":"edit","arguments":"{}"}
        ])).unwrap();
        session.journal.append(1, "model_response", json!({"round":1,"output":call})).unwrap();
        fs::write(root.path().join("a.txt"), "v2\n").unwrap();
        let receipt = session.journal.store_json(&json!({"status":"ok"})).unwrap();
        session.journal.append(1, "tool_result", json!({
            "operation":"1.1.1","name":"edit","round":1,"output":receipt,"model_output":receipt,
        })).unwrap();
        let after = validation::save_workspace(&session.ctx, &session.journal).unwrap();
        session.journal.append(1, "validation_receipt", json!({
            "check":"unit","passed":true,"workspace_revision":after,
            "workspace_changed_during_check":false,"result_ref":"r7",
        })).unwrap();

        let info = perform(&mut session, Some("Halfway through the parser rewrite.")).unwrap();
        let cp = session.checkpoint().unwrap();
        assert_eq!(cp.input.len(), 1);
        assert_eq!(cp.epoch, 1);
        assert_eq!(cp.handoff_count, 1);
        assert_eq!(info.run, 1);
        assert_eq!(info.epoch, 1);
        assert_eq!(info.touched_files, 1);
        let timeline = crate::session::inspect(root.path(), "work", None, None).unwrap();
        assert!(timeline.contains("epoch=1 trigger=manual"));
        let detail = crate::session::inspect(root.path(), "work", None, Some(info.event_seq)).unwrap();
        assert!(detail.contains("Original task: fix the parser."));
        assert_eq!(info.session, "work");
        let seed = seed_text(&session);
        assert!(seed.contains("Original task: fix the parser."));
        assert!(seed.contains("Use the streaming approach."));
        assert!(seed.contains("a.txt (modified), 1 lines, 3 bytes, lf"));
        assert!(seed.contains("unit: passed"));
        assert!(seed.contains("r7"));
        assert!(seed.contains("Halfway through the parser rewrite."));
        let packet = stored_packet(&session);
        assert_eq!(packet["kernel"]["touched_files_complete"], true);
        assert_eq!(packet["kernel"]["original_prompt"], "Original task: fix the parser.");
    }

    #[test]
    fn handoff_allows_finished_runs_but_rejects_pending_tool_calls() {
        let empty = tempfile::tempdir().unwrap();
        let mut session = open(empty.path());
        assert_eq!(perform(&mut session, None).unwrap_err(), "No active run to hand off.");
        assert_eq!(handoff_count(&session), 0);

        let finished = tempfile::tempdir().unwrap();
        let mut session = open(finished.path());
        let base = validation::save_workspace(&session.ctx, &session.journal).unwrap();
        session.journal.append(1, "user", json!({"text":"Task","profile":{},"workspace_revision_at_start":base})).unwrap();
        let empty_output = session.journal.store_json(&json!([])).unwrap();
        session.journal.append(1, "model_response", json!({"round":1,"output":empty_output,"final_text":"Done."})).unwrap();
        let info = perform(&mut session, Some("checkpoint now")).unwrap();
        assert_eq!(info.epoch, 1);
        assert_eq!(handoff_count(&session), 1);
        let cp = session.checkpoint().unwrap();
        assert_eq!(cp.epoch, 1);
        assert!(cp.final_text.is_some());
        assert!(cp.input.iter().any(|item| item["content"].as_str().is_some_and(|c| c.contains("checkpoint now"))));

        let pending = tempfile::tempdir().unwrap();
        let mut session = open(pending.path());
        let base = validation::save_workspace(&session.ctx, &session.journal).unwrap();
        session.journal.append(1, "user", json!({"text":"Task","profile":{},"workspace_revision_at_start":base})).unwrap();
        let calls = session.journal.store_json(&json!([
            {"type":"function_call","call_id":"c1","name":"read","arguments":"{\"path\":\"a.txt\"}"}
        ])).unwrap();
        session.journal.append(1, "model_response", json!({"round":1,"output":calls})).unwrap();
        assert_eq!(
            perform(&mut session, None).unwrap_err(),
            "Cannot hand off while tool calls are pending. Resume or continue first."
        );
        assert_eq!(handoff_count(&session), 0);
    }

    #[test]
    fn handoff_replay_is_byte_identical_across_reopen() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "v1\n").unwrap();
        let mut session = open(root.path());
        let base = validation::save_workspace(&session.ctx, &session.journal).unwrap();
        session.journal.append(1, "user", json!({"text":"Keep the exact task.","profile":{},"workspace_revision_at_start":base})).unwrap();
        fs::write(root.path().join("a.txt"), "v2\n").unwrap();
        perform(&mut session, None).unwrap();
        let before = serde_json::to_vec(&session.checkpoint().unwrap().input).unwrap();
        let epoch_after = session.checkpoint().unwrap().epoch;
        drop(session);

        let session = open(root.path());
        let cp = session.checkpoint().unwrap();
        assert_eq!(serde_json::to_vec(&cp.input).unwrap(), before);
        assert_eq!(cp.epoch, epoch_after);
        let text = seed_text(&session);
        assert!(text.contains("Keep the exact task."));
        assert!(text.contains("a.txt (modified), 1 lines, 3 bytes, lf"));
    }

    #[test]
    fn observed_revision_stops_at_handoff_boundary() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "v1\n").unwrap();
        let mut session = open(root.path());
        let base = validation::save_workspace(&session.ctx, &session.journal).unwrap();
        session.journal.append(1, "user", json!({"text":"Read a.txt","profile":{},"workspace_revision_at_start":base})).unwrap();
        let calls = session.journal.store_json(&json!([
            {"type":"function_call","call_id":"c1","name":"read","arguments":"{\"path\":\"a.txt\"}"}
        ])).unwrap();
        session.journal.append(1, "model_response", json!({"round":1,"output":calls})).unwrap();
        let observed = compact::read(&session.ctx, &mut session.journal, 1, &json!({"path":"a.txt"})).unwrap();
        let revision = observed["revision"].clone();
        let payload = session.journal.store_json(&observed).unwrap();
        session.journal.append(1, "tool_result", json!({
            "operation":"1.1.1","name":"read","round":1,"output":payload,"model_output":payload,
            "live_observation":true,"source":{"path":"a.txt"},"revision":revision,
        })).unwrap();
        assert_eq!(compact::observed_revision(&session.journal, "a.txt"), Some(revision.as_str().map(str::to_owned)));

        perform(&mut session, None).unwrap();
        assert_eq!(compact::observed_revision(&session.journal, "a.txt"), None);
    }

    #[test]
    fn rollback_and_read_ref_cross_handoff_boundary() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "v1\n").unwrap();
        let mut session = open(root.path());
        let v1 = session.journal.put(b"v1\n").unwrap();
        let base = validation::save_workspace(&session.ctx, &session.journal).unwrap();
        session.journal.append(1, "user", json!({"text":"Edit a.txt","profile":{},"workspace_revision_at_start":base})).unwrap();
        let snapshot = compact::read(&session.ctx, &mut session.journal, 1, &json!({"path":"a.txt"})).unwrap();
        let snapshot_ref = snapshot["result_ref"].as_str().unwrap().to_owned();
        fs::write(root.path().join("a.txt"), "v2\n").unwrap();
        let v2 = session.journal.put(b"v2\n").unwrap();
        session.journal.append(1, "edit_receipt", json!({
            "operation":"1.1.1","status":"ok","source":{"path":"a.txt"},"before_revision":v1,"revision":v2,
        })).unwrap();
        let info = perform(&mut session, None).unwrap();

        fs::write(root.path().join("a.txt"), "v3\n").unwrap();
        let v3 = session.journal.put(b"v3\n").unwrap();
        session.journal.append(1, "edit_receipt", json!({
            "operation":"1.1.2","status":"ok","source":{"path":"a.txt"},"before_revision":v2,"revision":v3,
        })).unwrap();

        let historical = compact::read(&session.ctx, &mut session.journal, 1, &json!({
            "result_ref": snapshot_ref,
        })).unwrap();
        assert_eq!(historical["content"], "v1\n");

        let rollback_result = rollback::run(&session.ctx, &mut session.journal, 1, "1.2.1", &json!({
            "to_event": info.event_seq,
        })).unwrap();
        assert_eq!(rollback_result["status"], "ok");
        assert_eq!(rollback_result["paths"], json!(["a.txt"]));
        assert_eq!(fs::read_to_string(root.path().join("a.txt")).unwrap(), "v2\n");
    }

    #[test]
    fn validation_oscillation_persists_across_handoff_on_same_revision() {
        let root = tempfile::tempdir().unwrap();
        let mut session = open(root.path());
        let base = validation::save_workspace(&session.ctx, &session.journal).unwrap();
        session.journal.append(1, "user", json!({"text":"Make the check pass","profile":{},"workspace_revision_at_start":base})).unwrap();
        let failed = json!({
            "check":"test","program_revision":"runner","passed":false,"exit_code":1,
            "streams":{"stderr":session.journal.put(b"same diagnostic").unwrap()},
        });
        for (round, expected) in [(1, "observe"), (2, "observe"), (3, "observe"), (4, "warn")] {
            let signal = guard::compact_signal(&session.journal, 1, round, "validate", &json!({}), &failed, "ws-a", 5);
            assert_eq!(signal["state"], expected);
            session.journal.append(1, "tool_result", json!({
                "name":"validate","round":round,"guard":signal,
            })).unwrap();
        }
        let seed = session.journal.store_json(&json!([{"role":"user","content":"resume"}])).unwrap();
        session.journal.append(1, "handoff", json!({
            "epoch":1,"from_event":session.journal.events.len(),"trigger":"manual",
            "workspace_revision":base,"packet":"p","seed_input":seed,"seed_bytes":6,
            "pre_handoff_input_tokens":null,
        })).unwrap();
        let fifth = guard::compact_signal(&session.journal, 1, 5, "validate", &json!({}), &failed, "ws-a", 5);
        assert_eq!(fifth["kind"], "VALIDATION_OSCILLATION");
        assert_eq!(fifth["count"], 5);
        assert_eq!(fifth["state"], "pause");
    }

    fn gateway_config(context_window: usize) -> GatewayConfig {
        GatewayConfig {
            base_url: "http://127.0.0.1:1/v1".to_owned(),
            api_key: "fixture".to_owned(),
            model: "fixture".to_owned(),
            reasoning_effort: None,
            max_turns: 5,
            timeout_secs: 1,
            context_window,
            handoff_soft_pct: 65,
            handoff_hard_pct: 82,
            max_handoffs_per_run: 12,
            rot_gc_pct: 40,
        }
    }

    #[test]
    fn zero_context_window_disables_auto_handoff() {
        let root = tempfile::tempdir().unwrap();
        let session = open(root.path());
        let cp = Checkpoint { round: 9, last_input_tokens: 1_000_000, ..Checkpoint::default() };
        assert_eq!(should_handoff(&gateway_config(0), &cp, &session.journal), None);
        assert_eq!(
            should_handoff(&gateway_config(1000), &cp, &session.journal),
            Some(HandoffTrigger::HardBudget)
        );
    }

    #[test]
    fn handoff_limit_pauses_run_instead_of_looping() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "v1\n").unwrap();
        let mut session = open(root.path());
        let base = validation::save_workspace(&session.ctx, &session.journal).unwrap();
        session.journal.append(1, "user", json!({
            "text": "Do the task.", "profile": {}, "workspace_revision_at_start": base,
        })).unwrap();
        let mut cfg = gateway_config(1000);
        cfg.max_handoffs_per_run = 4;
        let mut cp = session.checkpoint().unwrap();
        cp.round = 5;
        cp.handoff_count = cfg.max_handoffs_per_run;
        cp.last_input_tokens = 10_000;
        let client = ResponsesClient::new(cfg);
        let mut observer = NoopRunObserver;
        let error = session.maybe_handoff(&client, &mut cp, &mut observer).unwrap_err();
        assert!(error.contains("Handoff limit reached (4 per run)"), "{error}");
        assert_eq!(session.journal.events.iter().filter(|e| e.kind == "handoff").count(), 0);
        let paused = session.journal.events.iter().rev().find(|e| e.kind == "paused").unwrap();
        assert_eq!(paused.data["reason"], "HANDOFF_LIMIT_REACHED");
        assert_eq!(paused.data["max_handoffs"], 4);
    }

    #[test]
    fn failed_summary_skips_a_soft_handoff_and_keeps_the_transcript() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "v1\n").unwrap();
        let mut session = open(root.path());
        let base = validation::save_workspace(&session.ctx, &session.journal).unwrap();
        session.journal.append(1, "user", json!({
            "text": "Keep working.", "profile": {}, "workspace_revision_at_start": base,
        })).unwrap();
        session.journal.append(1, "validation_receipt", json!({
            "check": "unit", "passed": true, "workspace_changed_during_check": false,
        })).unwrap();
        let mut cp = session.checkpoint().unwrap();
        cp.round = 5;
        cp.last_input_tokens = 700;
        let before = cp.input.clone();
        let client = ResponsesClient::new(gateway_config(1000));
        session.maybe_handoff(&client, &mut cp, &mut NoopRunObserver).unwrap();
        assert_eq!(cp.input, before, "a failed summary must not clear the transcript");
        assert_eq!(cp.epoch, 0);
        let skipped = session.journal.events.iter().find(|e| e.kind == "handoff_skipped").expect("skip is recorded");
        assert_eq!(skipped.data["reason"], "SUMMARY_UNAVAILABLE");
        assert!(!session.journal.events.iter().any(|e| e.kind == "handoff"));
    }

    #[test]
    fn ledger_assigns_ids_applies_supersedes_and_inherits_on_manual_handoff() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "v1\n").unwrap();
        let mut session = open(root.path());
        let base = validation::save_workspace(&session.ctx, &session.journal).unwrap();
        session.journal.append(1, "user", json!({
            "text": "Refactor parser.", "profile": {}, "workspace_revision_at_start": base,
        })).unwrap();

        let cp1 = session.checkpoint().unwrap();
        let note1 = SemanticNote {
            decisions: vec!["Use streaming lexer".to_owned(), "Keep zero-copy tokens".to_owned()],
            dead_ends: vec!["Backtracking regex failed".to_owned()],
            ..SemanticNote::default()
        };
        record(&mut session, &cp1, HandoffTrigger::HardBudget, Some(note1), false, None, Some(40)).unwrap();
        let seed1 = seed_text(&session);
        assert!(seed1.contains("- [D1] Use streaming lexer"), "{seed1}");
        assert!(seed1.contains("- [D2] Keep zero-copy tokens"), "{seed1}");
        assert!(seed1.contains("- [X1] Backtracking regex failed"), "{seed1}");

        // Epoch 2 supersedes D1 and references a non-existent D99 -> ignored, does not fail.
        let cp2 = session.checkpoint().unwrap();
        let note2 = SemanticNote {
            decisions: vec!["Switch to Pratt parser".to_owned()],
            supersedes: vec!["D1".to_owned(), "D99".to_owned()],
            ..SemanticNote::default()
        };
        record(&mut session, &cp2, HandoffTrigger::HardBudget, Some(note2), false, None, Some(40)).unwrap();
        let seed2 = seed_text(&session);
        assert!(!seed2.contains("[D1]"), "superseded D1 must not appear in seed: {seed2}");
        assert!(seed2.contains("- [D2] Keep zero-copy tokens"), "{seed2}");
        assert!(seed2.contains("- [D3] Switch to Pratt parser"), "{seed2}");
        assert!(seed2.contains("- [X1] Backtracking regex failed"), "{seed2}");
        let ev2 = session.journal.events.iter().rev().find(|e| e.kind == "handoff").unwrap();
        assert_eq!(ev2.data["ignored_supersedes"], json!(["D99"]));

        // Epoch 3 manual handoff without Note Turn inherits active ledger unchanged.
        perform(&mut session, Some("Manual checkpoint")).unwrap();
        let seed3 = seed_text(&session);
        assert!(seed3.contains("- [D2] Keep zero-copy tokens"), "{seed3}");
        assert!(seed3.contains("- [D3] Switch to Pratt parser"), "{seed3}");
        assert!(seed3.contains("- [X1] Backtracking regex failed"), "{seed3}");

        // Reopen replay stays byte-identical.
        let before = serde_json::to_vec(&session.checkpoint().unwrap().input).unwrap();
        drop(session);
        let reopened = open(root.path());
        assert_eq!(serde_json::to_vec(&reopened.checkpoint().unwrap().input).unwrap(), before);
    }

    #[test]
    fn ledger_evicts_oldest_entries_above_budget_after_applying_supersedes() {
        let mut prev = Ledger::default();
        let first_batch = SemanticNote {
            decisions: (1..=6).map(|i| format!("Decision {i}: {}", "a".repeat(1100))).collect(),
            ..SemanticNote::default()
        };
        prev = merge_ledger(prev, Some(&first_batch), 1);
        assert!(rendered_ledger_bytes(&prev.entries) <= MAX_LEDGER_BYTES);
        // 6 * ~580B > MAX_LEDGER_BYTES, so smallest ID (D1) was evicted while newest (D6) survived.
        assert!(!prev.entries.iter().any(|e| e.id == "D1"));
        assert!(prev.entries.iter().any(|e| e.id == "D6"));

        // Superseding an already-evicted ID (D1) is recorded as ignored, not fatal.
        let second_batch = SemanticNote {
            supersedes: vec!["D1".to_owned(), "D6".to_owned()],
            decisions: vec!["Final architecture".to_owned()],
            ..SemanticNote::default()
        };
        let merged = merge_ledger(prev, Some(&second_batch), 2);
        assert_eq!(merged.ignored_supersedes, vec!["D1".to_owned()]);
        assert!(!merged.entries.iter().any(|e| e.id == "D6"));
        assert!(merged.entries.iter().any(|e| e.id == "D7" && e.text == "Final architecture"));
        assert!(rendered_ledger_bytes(&merged.entries) <= MAX_LEDGER_BYTES);
    }

    #[test]
    fn legacy_handoff_packet_without_ledger_deserializes_to_empty_ledger() {
        let legacy = json!({
            "epoch": 1,
            "run": 1,
            "from_event": 3,
            "trigger": "manual",
            "pre_handoff_input_tokens": null,
            "kernel": {
                "original_prompt": "Old task",
                "steering_history": [],
                "workspace_revision": "rev1",
                "touched_files": [],
                "touched_files_complete": true,
                "check_states": [],
                "key_refs": []
            },
            "semantics": null
        });
        let packet: HandoffPacket = serde_json::from_value(legacy).unwrap();
        assert!(packet.ledger.entries.is_empty());
        assert_eq!(packet.ledger.next_decision_id, 1);
        assert_eq!(packet.ledger.next_dead_end_id, 1);
    }

    #[test]
    fn seed_truncation_keeps_semantics_and_ledger_over_touched_files() {
        let ledger = merge_ledger(
            Ledger::default(),
            Some(&SemanticNote {
                decisions: vec!["KEEP_THIS_DECISION".to_owned()],
                dead_ends: vec!["KEEP_THIS_DEAD_END".to_owned()],
                ..SemanticNote::default()
            }),
            1,
        );
        let packet = HandoffPacket {
            epoch: 1,
            run: 1,
            from_event: 10,
            trigger: HandoffTrigger::HardBudget,
            pre_handoff_input_tokens: Some(50_000),
            kernel: KernelFacts {
                original_prompt: "Core task".to_owned(),
                steering_history: vec!["Core correction".to_owned()],
                workspace_revision: "rev1".to_owned(),
                touched_files: (0..150)
                    .map(|i| TouchedFile {
                        path: format!("very/long/path/module_{i:03}/{}.rs", "segment_".repeat(55)),
                        change: "modified".to_owned(),
                        lines: Some(100),
                        bytes: Some(2000),
                        eol: Some("lf".to_owned()),
                    })
                    .collect(),
                touched_files_complete: true,
                check_states: vec![],
                key_refs: vec![],
                active_jobs: vec![],
            },
            ledger,
            working_set: WorkingSet::default(),
            semantics: Some(SemanticNote {
                in_progress: "DROP_ME_SEMANTICS ".repeat(200),
                ..SemanticNote::default()
            }),
        };
        let seed = render_seed(&packet);
        assert!(seed.len() <= MAX_SEED_BYTES);
        assert!(seed.contains("Core task"));
        assert!(seed.contains("Core correction"));
        assert!(seed.contains("KEEP_THIS_DECISION"), "{seed}");
        assert!(seed.contains("KEEP_THIS_DEAD_END"), "{seed}");
        assert!(seed.contains("DROP_ME_SEMANTICS"), "the model's own note outranks source snippets: {seed}");
    }

    #[test]
    fn ledger_strips_echoed_id_labels_from_note_items() {
        let merged = merge_ledger(
            Ledger::default(),
            Some(&SemanticNote {
                decisions: vec!["D1: Use a streaming lexer".to_owned(), "D9 keeps ids stable".to_owned()],
                dead_ends: vec!["[X4] Regex backtracking failed".to_owned()],
                ..SemanticNote::default()
            }),
            1,
        );
        let texts: Vec<&str> = merged.entries.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(texts, vec!["Use a streaming lexer", "D9 keeps ids stable", "Regex backtracking failed"]);
        let ids: Vec<&str> = merged.entries.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, vec!["D1", "D2", "X1"]);
    }

    #[test]
    fn working_set_preloads_failed_check_and_active_files_from_current_revision() {
        let root = tempfile::tempdir().unwrap();
        let names = ["f1.rs", "f2.rs", "f3.rs", "f4.rs", "f5.rs", "f6.rs", "f7.rs", "f8.rs"];
        fs::write(root.path().join("alpha.rs"), "pub fn alpha() -> i32 { 1 }\n").unwrap();
        for (i, name) in names.iter().enumerate() {
            fs::write(root.path().join(name), format!("pub fn f{}() -> i32 {{ {} }}\n", i + 1, i + 1)).unwrap();
        }
        let mut session = open(root.path());
        let base = validation::save_workspace(&session.ctx, &session.journal).unwrap();
        session.journal.append(1, "user", json!({
            "text": "Fix alpha and f1.", "profile": {}, "workspace_revision_at_start": base,
        })).unwrap();
        fs::write(root.path().join("alpha.rs"), "pub fn alpha() -> i32 { 42 }\n").unwrap();
        let rev_after = validation::save_workspace(&session.ctx, &session.journal).unwrap();
        session.journal.append(1, "edit_receipt", json!({
            "operation": "1.1.1", "status": "ok", "source": {"path": "alpha.rs"}, "revision": "r-a",
        })).unwrap();
        session.journal.append(1, "validation_receipt", json!({
            "check": "unit", "passed": false, "exit_code": 1, "workspace_revision": rev_after,
            "workspace_changed_during_check": false, "result_ref": "r9",
            "preview": "assertion failed: alpha() == 99",
        })).unwrap();

        let cp = session.checkpoint().unwrap();
        let mut next_reads: Vec<String> = names.iter().map(|s| (*s).to_owned()).collect();
        next_reads.push("missing.rs".to_owned());
        let note = SemanticNote {
            next_reads,
            ..SemanticNote::default()
        };
        record(&mut session, &cp, HandoffTrigger::HardBudget, Some(note), false, None, Some(40)).unwrap();
        let seed = seed_text(&session);
        assert!(seed.contains("# Working Set"), "{seed}");
        assert!(seed.contains("## Failed Check: unit (exit 1) [r9]"), "{seed}");
        assert!(seed.contains("assertion failed: alpha() == 99"), "{seed}");
        assert!(seed.contains("## f1.rs (1 lines, full)"), "{seed}");
        assert!(seed.contains("pub fn f1() -> i32 { 1 }"), "{seed}");
        assert!(seed.contains("## f4.rs (1 lines, full)"), "{seed}");
        assert!(!seed.contains("## f5.rs"), "cap of 4 working set files must exclude the 5th candidate: {seed}");
        assert!(!seed.contains("## alpha.rs"), "the cap excludes the later touched-file candidate alpha.rs: {seed}");
        let packet = stored_packet(&session);
        assert_eq!(packet["working_set"]["files"].as_array().unwrap().len(), 4);
        assert_eq!(packet["working_set"]["failed_check"]["check"], "unit");

        // Reopen replay stays byte-identical even if disk changes afterward.
        let before = serde_json::to_vec(&session.checkpoint().unwrap().input).unwrap();
        fs::write(root.path().join("f1.rs"), "changed after handoff\n").unwrap();
        drop(session);
        let reopened = open(root.path());
        assert_eq!(serde_json::to_vec(&reopened.checkpoint().unwrap().input).unwrap(), before);
    }

    #[test]
    fn seed_truncation_drops_working_set_before_touched_files_and_ledger() {
        let ledger = merge_ledger(
            Ledger::default(),
            Some(&SemanticNote {
                decisions: vec!["PRESERVE_LEDGER_D1".to_owned()],
                ..SemanticNote::default()
            }),
            1,
        );
        let ws = WorkingSet {
            failed_check: Some(FailedCheckSnippet {
                check: "unit".to_owned(),
                exit_code: Some(1),
                result_ref: Some("r1".to_owned()),
                preview: "DROP_WORKING_FAIL ".repeat(50),
            }),
            files: vec![WorkingFileSnippet {
                path: "big.rs".to_owned(),
                total_lines: 200,
                truncated: true,
                snippet: "DROP_WORKING_FILE ".repeat(80),
            }],
        };
        let packet = HandoffPacket {
            epoch: 1,
            run: 1,
            from_event: 10,
            trigger: HandoffTrigger::HardBudget,
            pre_handoff_input_tokens: Some(50_000),
            kernel: KernelFacts {
                original_prompt: "Core task".to_owned(),
                steering_history: vec!["Core steer".to_owned()],
                workspace_revision: "rev1".to_owned(),
                touched_files: (0..150)
                    .map(|i| TouchedFile {
                        path: format!("src/mod_{i:03}/{}.rs", "path_".repeat(90)),
                        change: "modified".to_owned(),
                        lines: Some(10),
                        bytes: Some(200),
                        eol: Some("lf".to_owned()),
                    })
                    .collect(),
                touched_files_complete: true,
                check_states: vec![],
                key_refs: vec![],
                active_jobs: vec![],
            },
            ledger,
            working_set: ws,
            semantics: None,
        };
        let seed = render_seed(&packet);
        assert!(seed.len() <= MAX_SEED_BYTES);
        assert!(seed.contains("PRESERVE_LEDGER_D1"), "{seed}");
        assert!(!seed.contains("DROP_WORKING_FILE"), "{seed}");
    }

    #[test]
    fn shadow_accounting_tracks_stale_reads_without_double_counting_rollback() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.rs"), "v1\n").unwrap();
        let mut session = open(root.path());
        let base = validation::save_workspace(&session.ctx, &session.journal).unwrap();
        session.journal.append(1, "user", json!({
            "text": "Track rot.", "profile": {}, "workspace_revision_at_start": base,
        })).unwrap();

        let call_r1 = session.journal.store_json(&json!([
            {"type":"function_call","call_id":"c1","name":"read","arguments":"{\"path\":\"a.rs\"}"}
        ])).unwrap();
        session.journal.append(1, "model_response", json!({"round":1,"output":call_r1})).unwrap();
        let blob_r1 = session.journal.store_json(&json!("a".repeat(2000))).unwrap();
        let b1 = session.journal.get(&blob_r1).unwrap().len() as u64;
        session.journal.append(1, "tool_result", json!({
            "operation":"1.1.1","name":"read","round":1,"output":blob_r1,"model_output":blob_r1,
            "live_observation":true,"source":{"kind":"workspace","path":"a.rs"},
        })).unwrap();

        // First read is live -> 0 stale.
        let cp = session.checkpoint().unwrap();
        assert_eq!(cp.stale_read_bytes, 0);
        assert_eq!(cp.epoch_tool_output_bytes, b1);

        // Edit invalidates first read -> stale == b1; second read becomes live again.
        session.journal.append(1, "edit_receipt", json!({
            "operation":"1.2.1","status":"ok","source":{"path":"a.rs"},
        })).unwrap();
        let call_r2 = session.journal.store_json(&json!([
            {"type":"function_call","call_id":"c2","name":"read","arguments":"{\"path\":\"a.rs\"}"}
        ])).unwrap();
        session.journal.append(1, "model_response", json!({"round":2,"output":call_r2})).unwrap();
        let blob_r2 = session.journal.store_json(&json!("b".repeat(1500))).unwrap();
        let b2 = session.journal.get(&blob_r2).unwrap().len() as u64;
        session.journal.append(1, "tool_result", json!({
            "operation":"1.2.1","name":"read","round":2,"output":blob_r2,"model_output":blob_r2,
            "live_observation":true,"source":{"kind":"workspace","path":"a.rs"},
        })).unwrap();

        let cp = session.checkpoint().unwrap();
        assert_eq!(cp.stale_read_bytes, b1);
        assert_eq!(cp.rolled_back_bytes, 0);
        assert_eq!(cp.epoch_tool_output_bytes, b1 + b2);

        // Rollback to event 1 transfers the already-stale read (b1) and live read (b2) into rolled_back_bytes without double-counting.
        session.journal.append(1, "rollback_receipt", json!({
            "status":"ok","dry_run":false,"checkpoint_event":1,"paths":["a.rs"],
        })).unwrap();
        let cp = session.checkpoint().unwrap();
        assert_eq!(cp.stale_read_bytes, 0, "stale read inside rollback interval must transfer to rolled_back_bytes");
        assert_eq!(cp.rolled_back_bytes, b1 + b2);
        assert_eq!(cp.max_rollback_bytes, b1 + b2);
        assert!(cp.epoch_reads.is_empty());
        assert_eq!(rot_pct(&cp), 100);

        // Handoff resets epoch accounting cleanly.
        perform(&mut session, None).unwrap();
        let cp_after = session.checkpoint().unwrap();
        assert_eq!(cp_after.stale_read_bytes, 0);
        assert_eq!(cp_after.rolled_back_bytes, 0);
        assert_eq!(cp_after.epoch_tool_output_bytes, 0);
        assert!(cp_after.epoch_reads.is_empty());
    }

    #[test]
    fn paging_reads_do_not_count_as_stale() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("big.rs"), "line\n").unwrap();
        let mut session = open(root.path());
        let base = validation::save_workspace(&session.ctx, &session.journal).unwrap();
        session
            .journal
            .append(
                1,
                "user",
                json!({"text": "Page it.", "profile": {}, "workspace_revision_at_start": base}),
            )
            .unwrap();
        for round in 1..=3 {
            let call = session
                .journal
                .store_json(&json!([{
                    "type": "function_call",
                    "call_id": format!("c{round}"),
                    "name": "read",
                    "arguments": "{\"path\":\"big.rs\"}",
                }]))
                .unwrap();
            session
                .journal
                .append(1, "model_response", json!({"round": round, "output": call}))
                .unwrap();
            let blob = session.journal.store_json(&json!("x".repeat(1200))).unwrap();
            session
                .journal
                .append(
                    1,
                    "tool_result",
                    json!({
                        "operation": format!("1.{round}.1"),
                        "call_id": format!("c{round}"),
                        "name": "read",
                        "round": round,
                        "output": blob,
                        "model_output": blob,
                        "live_observation": true,
                        "source": {"kind": "workspace", "path": "big.rs"},
                    }),
                )
                .unwrap();
        }
        let cp = session.checkpoint().unwrap();
        assert_eq!(cp.stale_read_bytes, 0, "paging the same file is not rot");
        assert_eq!(cp.epoch_reads.get("big.rs").map(Vec::len), Some(3));

        session
            .journal
            .append(
                1,
                "edit_receipt",
                json!({"operation": "4.1.1", "status": "ok", "source": {"path": "big.rs"}}),
            )
            .unwrap();
        let cp = session.checkpoint().unwrap();
        assert_eq!(cp.stale_read_bytes, cp.epoch_tool_output_bytes);
        assert!(cp.epoch_reads.is_empty());
    }

    #[test]
    fn context_rot_gc_respects_thresholds_precedence_and_zero_disable() {
        let root = tempfile::tempdir().unwrap();
        let mut session = open(root.path());
        let base = validation::save_workspace(&session.ctx, &session.journal).unwrap();
        session.journal.append(1, "user", json!({
            "text": "Check gc.", "profile": {}, "workspace_revision_at_start": base,
        })).unwrap();
        let mut cfg = gateway_config(10_000);
        let mut cp = Checkpoint {
            run: 1,
            round: 4,
            last_handoff_round: 0,
            last_input_tokens: 4_000, // 40% >= 35%
            epoch_tool_output_bytes: 5_000,
            stale_read_bytes: 2_500, // 50% >= 40%
            ..Checkpoint::default()
        };
        assert_eq!(should_handoff(&cfg, &cp, &session.journal), Some(HandoffTrigger::ContextRotGc));

        // rot_gc_pct == 0 disables GC trigger (shadow-only).
        cfg.rot_gc_pct = 0;
        assert_eq!(should_handoff(&cfg, &cp, &session.journal), None);
        cfg.rot_gc_pct = 40;

        // Small-sample denominator (< 1024B) must not trigger ratio-based GC.
        cp.epoch_tool_output_bytes = 500;
        cp.stale_read_bytes = 500;
        assert_eq!(should_handoff(&cfg, &cp, &session.journal), None);

        // Precedence: HardBudget -> SoftMilestone -> ContextRotGc.
        cp.epoch_tool_output_bytes = 5_000;
        cp.stale_read_bytes = 2_500;
        cp.last_input_tokens = 7_000; // 70% >= soft(65%)
        session.journal.append(1, "validation_receipt", json!({
            "check":"unit","passed":true,"workspace_changed_during_check":false,"workspace_revision":base,
        })).unwrap();
        assert_eq!(should_handoff(&cfg, &cp, &session.journal), Some(HandoffTrigger::SoftMilestone));

        cp.last_input_tokens = 8_500; // 85% >= hard(82%)
        assert_eq!(should_handoff(&cfg, &cp, &session.journal), Some(HandoffTrigger::HardBudget));
    }

    #[test]
    fn soft_milestone_triggers_on_passing_verification_exec_without_external_checks() {
        let root = tempfile::tempdir().unwrap();
        let mut session = open(root.path());
        let base = validation::save_workspace(&session.ctx, &session.journal).unwrap();
        session.journal.append(1, "user", json!({
            "text": "Run tests.", "profile": {}, "workspace_revision_at_start": base,
        })).unwrap();
        session.journal.append(1, "model_request", json!({"round": 4})).unwrap();
        let cfg = gateway_config(10_000);
        let cp = Checkpoint {
            run: 1,
            round: 4,
            last_handoff_round: 0,
            last_input_tokens: 7_000, // 70% >= soft(65%)
            ..Checkpoint::default()
        };

        // Generic shell command (ls) does not count as a verification milestone.
        session.journal.append(1, "exec_intent", json!({"operation": "1.4.1", "command": "ls"})).unwrap();
        session.journal.append(1, "exec_receipt", json!({"operation": "1.4.1", "status": "ok", "exit_code": 0, "timed_out": false})).unwrap();
        assert_eq!(should_handoff(&cfg, &cp, &session.journal), None);

        // Passing cargo test command DOES count as a clean SoftMilestone boundary.
        session.journal.append(1, "exec_intent", json!({"operation": "1.4.2", "command": "cargo test --workspace"})).unwrap();
        session.journal.append(1, "exec_receipt", json!({"operation": "1.4.2", "status": "ok", "exit_code": 0, "timed_out": false})).unwrap();
        assert_eq!(should_handoff(&cfg, &cp, &session.journal), Some(HandoffTrigger::SoftMilestone));
    }

    #[test]
    fn touched_files_skips_full_read_for_large_files_and_seed_includes_active_jobs() {
        let root = tempfile::tempdir().unwrap();
        let mut session = open(root.path());
        let base = validation::save_workspace(&session.ctx, &session.journal).unwrap();
        session.journal.append(1, "user", json!({
            "text": "Build artifact.", "profile": {}, "workspace_revision_at_start": base,
        })).unwrap();

        let large_size = validation::MAX_RETAINED_SNAPSHOT_BYTES + 4096;
        fs::File::create(root.path().join("huge.bin")).unwrap().set_len(large_size).unwrap();
        let after = validation::save_workspace(&session.ctx, &session.journal).unwrap();
        let (files, complete, _) = touched_files(
            &mut session.journal, session.ctx.root(), &base, &after, 1, 1,
        ).unwrap();
        assert!(complete);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "huge.bin");
        assert_eq!(files[0].bytes, Some(large_size));
        assert_eq!(files[0].lines, None);
        assert_eq!(files[0].eol, None);

        let packet = HandoffPacket {
            epoch: 1,
            run: 1,
            from_event: 1,
            trigger: HandoffTrigger::HardBudget,
            pre_handoff_input_tokens: Some(85_000),
            kernel: KernelFacts {
                original_prompt: "Build and test.".to_owned(),
                steering_history: vec![],
                workspace_revision: after,
                touched_files: files,
                touched_files_complete: true,
                check_states: vec![],
                key_refs: vec![],
                active_jobs: vec![ActiveJobSummary {
                    id: "b1".to_owned(),
                    label: "cargo test --workspace".to_owned(),
                    timeout_seconds: 600,
                }],
            },
            ledger: Ledger::default(),
            working_set: WorkingSet::default(),
            semantics: None,
        };
        let seed = render_seed(&packet);
        assert!(seed.contains("# Active Background Jobs"), "{seed}");
        assert!(seed.contains("b1: cargo test --workspace (timeout 600s)"), "{seed}");
        assert!(seed.contains("huge.bin (added), 8392704 bytes"), "{seed}");
    }
}

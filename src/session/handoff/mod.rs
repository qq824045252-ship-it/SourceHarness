mod gc;
mod ledger;
mod seed;

use self::gc::{invalidate_path, rot_pct, should_handoff};
use self::ledger::{ledger_summary_tag, merge_ledger, previous_ledger};
use self::seed::{
    build_working_set, kernel_facts, model_output_bytes, pre_handoff_input_tokens, render_seed,
    session_name, HandoffPacket, SemanticNote,
};
use super::journal::{Event, Journal};
use super::{Checkpoint, Options, Session};
use crate::budget::truncate_utf8_bytes;
use crate::transport::{
    extract_final_text, HandoffEvent, NoopRunObserver, ResponsesClient, RunObserver,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::Path;

/// The out-of-band turn asks for one compact JSON note and no tool calls.
const HANDOFF_NOTE_PROMPT: &str = "Checkpoint for the next context window. Do not call tools. Reply with a single JSON object and nothing else: \
{\"completed\":[\"...\"],\"in_progress\":\"...\",\"remaining\":[\"...\"],\"decisions\":[\"...\"],\"dead_ends\":[\"...\"],\"supersedes\":[\"D1\"],\"next_reads\":[\"...\"]}. \
Be concrete and name exact file paths, symbols, error messages, and reasons (avoid vague summaries). \
- decisions: NEW user-stated constraints, interface contracts, and design choices from this epoch (use supersedes to retire obsolete D*/X* IDs). \
- dead_ends: NEW failed approaches and why they failed so the next window will not retry them. \
- in_progress: exact file/function/blocker currently being worked on and the immediate next step. \
- next_reads: up to 4 workspace-relative file paths (plain paths, no line ranges) that will be auto-preloaded into the next window's Working Set.";
/// Bounds applied to model-written note fields so a runaway answer cannot flood the seed.
/// Maximum UTF-8 JSON bytes of verbatim recent turns preserved after compaction
/// (Pi-style sliding-window compaction so the model keeps hot working context).
const VERBATIM_TAIL_MAX_BYTES: usize = 256 * 1024;
const MAX_NOTE_ITEMS: usize = 30;
const MAX_NOTE_TEXT: usize = 8192;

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

/// Compact the session into a fresh epoch now. A finished run may still be checkpointed so the
/// next prompt starts from the handoff seed instead of the full transcript; runs with unresolved
/// tool calls are refused because the seed would be incomplete.
pub fn handoff_session(root: &Path, name: &str, note: Option<&str>) -> Result<HandoffInfo, String> {
    let mut session = Session::open(root, name, Options::default())?;
    perform(&mut session, note)
}

pub(super) fn perform_manual_with_client(
    session: &mut Session,
    client: &ResponsesClient,
    note: Option<&str>,
    observer: &mut dyn RunObserver,
) -> Result<HandoffInfo, String> {
    let cp = session.checkpoint()?;
    if cp.run == 0 {
        return Err("No active run to hand off.".to_owned());
    }
    // A finished run is checkpointed on purpose: the seed replaces the transcript for the next run.
    if !cp.pending.is_empty() {
        return Err("Cannot hand off while tool calls are pending. Resume or continue first.".to_owned());
    }
    // Clear any stale cancel left over from idle state before starting an explicit manual handoff.
    session.cancel.store(false, std::sync::atomic::Ordering::Relaxed);
    let (mut semantics, degraded, note_usage) = session.request_semantic_note(client, &cp, observer);
    if session.cancel.swap(false, std::sync::atomic::Ordering::Relaxed) {
        return Err("Handoff cancelled by user.".to_owned());
    }
    if let Some(user_note) = note.map(str::trim).filter(|s| !s.is_empty()) {
        let is_generic_tui_note = user_note == "Manual checkpoint from TUI";
        match &mut semantics {
            Some(sem) if !is_generic_tui_note => {
                if sem.in_progress.is_empty() {
                    sem.in_progress = clean_text(user_note);
                } else if !sem.in_progress.contains(user_note) {
                    sem.in_progress = clean_text(&format!("{user_note} — {}", sem.in_progress));
                }
            }
            Some(_) => {}
            None => {
                semantics = Some(SemanticNote {
                    in_progress: clean_text(user_note),
                    ..SemanticNote::default()
                });
            }
        }
    }
    record(
        session,
        &cp,
        HandoffTrigger::Manual,
        semantics,
        degraded,
        note_usage,
        Some(client.config().rot_gc_pct),
    )
    .map(|(info, _)| info)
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

/// Retain the most recent complete turn groups from `input` (excluding index 0,
/// which is the initial prompt or prior handoff seed already represented in `seed`)
/// up to `max_bytes`, preserving paired `function_call` / `function_call_output` items.
fn retain_recent_tail(input: &[serde_json::Value], max_bytes: usize) -> Vec<serde_json::Value> {
    if input.len() <= 1 || max_bytes == 0 {
        return Vec::new();
    }
    let slice = &input[1..];
    let mut groups: Vec<&[serde_json::Value]> = Vec::new();
    let mut start = 0usize;
    for i in 1..slice.len() {
        let cur = &slice[i];
        let prev = &slice[i - 1];
        let cur_type = cur["type"].as_str().unwrap_or("");
        let prev_type = prev["type"].as_str().unwrap_or("");
        let cur_role = cur["role"].as_str().unwrap_or("");
        let starts_new_group = if cur_type == "function_call_output" {
            false
        } else if cur_role == "user" || cur_type == "reasoning" {
            true
        } else if cur_type == "function_call" || cur_type == "message" || cur_role == "assistant" {
            !matches!(prev_type, "reasoning" | "function_call" | "message") && prev["role"].as_str() != Some("assistant")
        } else {
            true
        };
        if starts_new_group {
            groups.push(&slice[start..i]);
            start = i;
        }
    }
    groups.push(&slice[start..]);

    let mut kept_rev: Vec<&[serde_json::Value]> = Vec::new();
    let mut used = 0usize;
    for group in groups.into_iter().rev() {
        let group_bytes: usize = group.iter().map(crate::budget::json_byte_len).sum();
        if used + group_bytes > max_bytes {
            break;
        }
        used += group_bytes;
        kept_rev.push(group);
    }
    kept_rev.reverse();
    let mut out: Vec<serde_json::Value> = kept_rev.into_iter().flatten().cloned().collect();
    // Safety invariant: every function_call_output in the retained tail must have its matching function_call.
    let call_ids: std::collections::HashSet<&str> = out
        .iter()
        .filter(|v| v["type"].as_str() == Some("function_call"))
        .filter_map(|v| v["call_id"].as_str())
        .collect();
    let has_orphan = out
        .iter()
        .filter(|v| v["type"].as_str() == Some("function_call_output"))
        .any(|v| v["call_id"].as_str().is_none_or(|id| !call_ids.contains(id)));
    if has_orphan {
        out.clear();
    }
    out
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
    let working_set = build_working_set(&session.journal, session.ctx.root(), cp.run, &kernel, semantics.as_ref());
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
    let tail = retain_recent_tail(&cp.input, VERBATIM_TAIL_MAX_BYTES);
    let mut seed_items = Vec::with_capacity(1 + tail.len());
    seed_items.push(json!({"role":"user","content":seed}));
    seed_items.extend(tail);
    // Keep this in sync with the replay check in `mod.rs`: it sums every
    // `content` field in the recorded seed input, including retained tail turns.
    let seed_bytes: usize = seed_items
        .iter()
        .filter_map(|item| item["content"].as_str())
        .map(str::len)
        .sum();
    let seed_input = serde_json::Value::Array(seed_items);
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
        _ => {}
    }
}

fn value_to_items(value: Option<&serde_json::Value>) -> Vec<String> {
    match value {
        Some(serde_json::Value::Array(arr)) => arr
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(str::to_owned)
            .collect(),
        Some(serde_json::Value::String(s)) => vec![s.clone()],
        _ => Vec::new(),
    }
}

fn value_to_text(value: Option<&serde_json::Value>) -> String {
    match value {
        Some(serde_json::Value::String(s)) => s.clone(),
        Some(serde_json::Value::Array(arr)) => arr
            .iter()
            .filter_map(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("; "),
        _ => String::new(),
    }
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
    let obj = serde_json::from_str::<serde_json::Value>(&body[start..=end])
        .ok()?
        .as_object()?
        .clone();
    let remaining = obj.get("remaining").or_else(|| obj.get("next_steps"));
    Some(SemanticNote {
        completed: clean_items(value_to_items(obj.get("completed"))),
        in_progress: clean_text(&value_to_text(obj.get("in_progress"))),
        next_steps: clean_items(value_to_items(remaining)),
        decisions: clean_items(value_to_items(obj.get("decisions"))),
        dead_ends: clean_items(value_to_items(obj.get("dead_ends"))),
        supersedes: clean_items(value_to_items(obj.get("supersedes"))),
        next_reads: clean_items(value_to_items(obj.get("next_reads"))),
    })
}

fn clean_text(text: &str) -> String {
    truncate_utf8_bytes(text.trim(), MAX_NOTE_TEXT).0.to_owned()
}

fn fallback_semantic_note(text: &str) -> Option<SemanticNote> {
    let summary = clean_text(text);
    (!summary.is_empty()).then(|| SemanticNote {
        in_progress: summary,
        ..SemanticNote::default()
    })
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
        // The handoff JSON is a short structured summary, so it must not inherit
        // the interactive session's effort (e.g. `max`): one long reasoning burst
        // there can stall or time out the handoff while the main loop holds its tools.
        let body = client.request_body_with_effort(&input, Some(&instructions), &definitions, "low");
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
                        None => (fallback_semantic_note(&text), true, usage),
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

#[cfg(test)]
mod tests {
    use super::super::compact;
    use super::ledger::*;
    use super::seed::*;
    use super::*;
    use crate::transport::GatewayConfig;
    use std::fs;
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
        session.journal.append(1, "user", json!({
            "text": "Original task: fix the parser.", "profile": {},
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
        session.journal.append(1, "edit_receipt", json!({
            "operation":"1.1.1","status":"ok","source":{"path":"a.txt"},
            "before_revision":"old","revision":"new",
        })).unwrap();

        let info = perform(&mut session, Some("Halfway through the parser rewrite.")).unwrap();
        let cp = session.checkpoint().unwrap();
        // The seed replaces the old window but keeps a bounded verbatim tail
        // (function_call + its output, plus the intervening user steering).
        assert_eq!(cp.input.len(), 4, "seed plus retained tail: {:?}", cp.input);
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
        session.journal.append(1, "user", json!({"text":"Task","profile":{}})).unwrap();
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
        session.journal.append(1, "user", json!({"text":"Task","profile":{}})).unwrap();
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
        session.journal.append(1, "user", json!({"text":"Keep the exact task.","profile":{}})).unwrap();
        fs::write(root.path().join("a.txt"), "v2\n").unwrap();
        session.journal.append(1, "edit_receipt", json!({
            "operation": "1.1.1", "status": "ok", "source": {"path": "a.txt"},
            "before_revision": "r1", "revision": "r2",
        })).unwrap();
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
        session.journal.append(1, "user", json!({"text":"Read a.txt","profile":{}})).unwrap();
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
            vision: true,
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
        session.journal.append(1, "user", json!({
            "text": "Do the task.", "profile": {},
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
        session.journal.append(1, "user", json!({
            "text": "Keep working.", "profile": {},
        })).unwrap();
        session.journal.append(1, "exec_intent", json!({"operation": "1.1.1", "command": "cargo test"})).unwrap();
        session.journal.append(1, "exec_receipt", json!({"operation": "1.1.1", "status": "ok", "exit_code": 0, "timed_out": false})).unwrap();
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
        session.journal.append(1, "user", json!({
            "text": "Refactor parser.", "profile": {},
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
            decisions: (1..=30).map(|i| format!("Decision {i}: {}", "a".repeat(1100))).collect(),
            ..SemanticNote::default()
        };
        prev = merge_ledger(prev, Some(&first_batch), 1);
        assert!(rendered_ledger_bytes(&prev.entries) <= MAX_LEDGER_BYTES);
        // 30 * ~1.1KB > 32 KiB, so smallest ID (D1) was evicted while newest (D30) survived.
        assert!(!prev.entries.iter().any(|e| e.id == "D1"));
        assert!(prev.entries.iter().any(|e| e.id == "D30"));

        // Superseding an already-evicted ID (D1) is recorded as ignored, not fatal.
        let second_batch = SemanticNote {
            supersedes: vec!["D1".to_owned(), "D6".to_owned()],
            decisions: vec!["Final architecture".to_owned()],
            ..SemanticNote::default()
        };
        let merged = merge_ledger(prev, Some(&second_batch), 2);
        assert_eq!(merged.ignored_supersedes, vec!["D1".to_owned()]);
        assert!(!merged.entries.iter().any(|e| e.id == "D6"));
        assert!(merged.entries.iter().any(|e| e.id == "D31" && e.text == "Final architecture"));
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
                git_status: None,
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
        session.journal.append(1, "user", json!({
            "text": "Fix alpha and f1.", "profile": {},
        })).unwrap();
        fs::write(root.path().join("alpha.rs"), "pub fn alpha() -> i32 { 42 }\n").unwrap();
        session.journal.append(1, "edit_receipt", json!({
            "operation": "1.1.1", "status": "ok", "source": {"path": "alpha.rs"}, "revision": "r-a",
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
        assert!(seed.contains("## f1.rs (1 lines, full)"), "{seed}");
        assert!(seed.contains("pub fn f1() -> i32 { 1 }"), "{seed}");
        assert!(seed.contains("## f4.rs (1 lines, full)"), "{seed}");
        assert!(seed.contains("## f5.rs (1 lines, full)"), "{seed}");
        assert!(seed.contains("## f8.rs (1 lines, full)"), "{seed}");
        assert!(!seed.contains("## alpha.rs"), "the cap of 8 excludes the later touched-file candidate alpha.rs: {seed}");
        let packet = stored_packet(&session);
        assert_eq!(packet["working_set"]["files"].as_array().unwrap().len(), 8);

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
                stale: false,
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
                        path: format!("src/mod_{i:03}/{}.rs", "path_".repeat(300)),
                        change: "modified".to_owned(),
                        lines: Some(10),
                        bytes: Some(200),
                        eol: Some("lf".to_owned()),
                    })
                    .collect(),
                touched_files_complete: true,
                git_status: None,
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
    fn shadow_accounting_tracks_stale_reads_and_resets_on_handoff() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.rs"), "v1\n").unwrap();
        let mut session = open(root.path());
        session.journal.append(1, "user", json!({
            "text": "Track rot.", "profile": {},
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
        assert_eq!(cp.epoch_tool_output_bytes, b1 + b2);

        // Handoff resets epoch accounting cleanly.
        perform(&mut session, None).unwrap();
        let cp_after = session.checkpoint().unwrap();
        assert_eq!(cp_after.stale_read_bytes, 0);
        assert_eq!(cp_after.epoch_tool_output_bytes, 0);
        assert!(cp_after.epoch_reads.is_empty());
    }

    #[test]
    fn paging_reads_do_not_count_as_stale() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("big.rs"), "line\n").unwrap();
        let mut session = open(root.path());
        session
            .journal
            .append(
                1,
                "user",
                json!({"text": "Page it.", "profile": {}}),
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
        session.journal.append(1, "user", json!({
            "text": "Check gc.", "profile": {},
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
        session.journal.append(1, "exec_intent", json!({"operation": "1.1.1", "command": "cargo test"})).unwrap();
        session.journal.append(1, "exec_receipt", json!({"operation": "1.1.1", "status": "ok", "exit_code": 0, "timed_out": false})).unwrap();
        assert_eq!(should_handoff(&cfg, &cp, &session.journal), Some(HandoffTrigger::SoftMilestone));

        cp.last_input_tokens = 8_500; // 85% >= hard(82%)
        assert_eq!(should_handoff(&cfg, &cp, &session.journal), Some(HandoffTrigger::HardBudget));
    }

    #[test]
    fn soft_milestone_triggers_on_passing_verification_exec_without_external_checks() {
        let root = tempfile::tempdir().unwrap();
        let mut session = open(root.path());
        session.journal.append(1, "user", json!({
            "text": "Run tests.", "profile": {},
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
        session.journal.append(1, "user", json!({
            "text": "Build artifact.", "profile": {},
        })).unwrap();

        let large_size = (256 * 1024) + 4096;
        fs::File::create(root.path().join("huge.bin")).unwrap().set_len(large_size).unwrap();
        session.journal.append(1, "edit_receipt", json!({
            "operation": "1.1.1", "status": "ok", "source": {"path": "huge.bin"},
            "before_revision": null, "revision": "r-huge",
        })).unwrap();
        let (files, complete, _) = touched_files_from_journal(
            &mut session.journal, session.ctx.root(), 1, 1,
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
                workspace_revision: String::new(),
                touched_files: files,
                touched_files_complete: true,
                git_status: None,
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
        assert!(seed.contains(&format!("huge.bin (added), {large_size} bytes")), "{seed}");
    }

    #[test]
    fn should_handoff_handles_multi_run_round_zero_and_hard_input_byte_budget() {
        let root = tempfile::tempdir().unwrap();
        let session = open(root.path());
        let cfg = gateway_config(10_000);

        // Brand-new single-prompt run (round == 0, input.len() <= 1) never hands off before turn 1.
        let single_prompt = Checkpoint {
            run: 1,
            round: 0,
            last_input_tokens: 9_500,
            input: vec![json!({"role": "user", "content": "x".repeat(1_700_000)})],
            ..Checkpoint::default()
        };
        assert_eq!(should_handoff(&cfg, &single_prompt, &session.journal), None);

        // Multi-run carried transcript (round == 0, input.len() > 1) evaluates HardBudget via carried tokens.
        let carried_tokens = Checkpoint {
            run: 2,
            round: 0,
            last_input_tokens: 8_200,
            input: vec![
                json!({"role": "user", "content": "run 1"}),
                json!({"role": "user", "content": "run 2"}),
            ],
            ..Checkpoint::default()
        };
        assert_eq!(should_handoff(&cfg, &carried_tokens, &session.journal), Some(HandoffTrigger::HardBudget));

        // Low vision token count still triggers HardBudget once cp.input hits 1.5 MiB (1_572_864 bytes).
        let huge_payload = "A".repeat(1_572_864);
        let under_payload = "A".repeat(1_000_000);
        let mut big_round = Checkpoint {
            run: 1,
            round: 2,
            last_input_tokens: 1_000,
            input: vec![
                json!({"role": "user", "content": "inspect"}),
                json!({"role": "user", "content": under_payload}),
            ],
            ..Checkpoint::default()
        };
        assert_eq!(should_handoff(&cfg, &big_round, &session.journal), None);
        big_round.input[1]["content"] = json!(huge_payload);
        assert_eq!(should_handoff(&cfg, &big_round, &session.journal), Some(HandoffTrigger::HardBudget));

        // Same 1.5 MiB byte budget also triggers on multi-run round == 0.
        big_round.round = 0;
        assert_eq!(should_handoff(&cfg, &big_round, &session.journal), Some(HandoffTrigger::HardBudget));

        // Multi-megabyte inline `input_image` base64 (up to 10 MiB raw / 20 MiB batch) must NOT
        // trigger HARD_INPUT_BYTES or inflate effective_input_tokens when last_input_tokens == 0.
        let large_b64 = format!("data:image/png;base64,{}", "A".repeat(4_500_000));
        let fresh_image_cp = Checkpoint {
            run: 1,
            round: 1,
            last_input_tokens: 0,
            input: vec![
                json!({"role": "user", "content": "Inspect screenshot."}),
                json!({
                    "type": "function_call_output",
                    "call_id": "c_img",
                    "output": [
                        {"type": "input_text", "text": "\"screen.png\" (image image/png, 3375000B, r2)"},
                        {"type": "input_image", "image_url": large_b64}
                    ]
                }),
            ],
            ..Checkpoint::default()
        };
        assert_eq!(
            should_handoff(&gateway_config(100_000), &fresh_image_cp, &session.journal),
            None,
            "freshly read >1.5 MiB image must not be hijacked by HardBudget before the model sees it"
        );
    }

    fn content_length(headers: &[u8]) -> usize {
        let text = String::from_utf8_lossy(headers);
        for line in text.lines().skip(1) {
            let Some((name, value)) = line.split_once(':') else { continue; };
            if name.trim().eq_ignore_ascii_case("content-length") {
                return value.trim().parse().unwrap_or(0);
            }
        }
        0
    }

    /// Read the complete HTTP request, headers plus the body advertised by
    /// `Content-Length`. Closing a socket with unread POST bytes queued makes
    /// Linux send RST, which the client retries and which consumes the next
    /// scripted mock response.
    fn read_http_request(stream: &mut std::net::TcpStream) {
        use std::io::Read;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        let mut request_end = None;
        loop {
            if let Some(end) = request_end {
                if buf.len() >= end { return; }
            }
            match stream.read(&mut chunk) {
                Ok(0) | Err(_) => return,
                Ok(n) => {
                    buf.extend_from_slice(&chunk[..n]);
                    if request_end.is_none() {
                        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                            request_end = Some(pos + 4 + content_length(&buf[..pos]));
                        }
                    }
                    if buf.len() > 1024 * 1024 { return; }
                }
            }
        }
    }

    fn spawn_mock_sse_server(responses: Vec<String>) -> (String, std::thread::JoinHandle<()>) {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            for reply_text in responses {
                let Ok((mut stream, _)) = listener.accept() else { break };
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
                read_http_request(&mut stream);
                let payload = json!({
                    "type": "response.completed",
                    "response": {
                        "id": "resp_mock",
                        "status": "completed",
                        "output": [{
                            "type": "message",
                            "role": "assistant",
                            "content": [{"type": "output_text", "text": reply_text}]
                        }],
                        "usage": {"input_tokens": 120, "output_tokens": 40, "total_tokens": 160}
                    }
                });
                let sse = format!("event: response.completed\ndata: {payload}\n\n");
                let http = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sse}",
                    sse.len()
                );
                let _ = stream.write_all(http.as_bytes());
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Write);
                // The full request was consumed above; a short drain lets the
                // client close its side without delaying the next accept.
                let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(100)));
                let mut drain = [0u8; 256];
                while matches!(stream.read(&mut drain), Ok(n) if n > 0) {}
            }
        });
        (format!("http://{addr}/v1"), handle)
    }

    #[test]
    fn hard_budget_preserves_raw_summary_text_when_json_parse_fails() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "v1\n").unwrap();
        let mut session = open(root.path());
        session.journal.append(1, "user", json!({
            "text": "Refactor multi-module pipeline.", "profile": {},
        })).unwrap();

        let raw_summary = format!(
            "Plain prose summary without JSON braces: finished stages 1-3, next fix stage 4 parser. {}",
            "detail ".repeat(250)
        );
        // First response for SoftMilestone (must skip), second response for HardBudget (must preserve fallback).
        let (base_url, server) = spawn_mock_sse_server(vec![raw_summary.clone(), raw_summary]);
        let mut cfg = gateway_config(1000);
        cfg.base_url = base_url;
        cfg.timeout_secs = 5;
        let client = ResponsesClient::new(cfg);

        // SoftMilestone with non-JSON reply stays degraded and skips without forcing fallback.
        session.journal.append(1, "exec_intent", json!({"operation": "1.1.1", "command": "cargo test"})).unwrap();
        session.journal.append(1, "exec_receipt", json!({"operation": "1.1.1", "status": "ok", "exit_code": 0, "timed_out": false})).unwrap();
        let mut soft_cp = session.checkpoint().unwrap();
        soft_cp.round = 5;
        soft_cp.last_input_tokens = 700; // >= 65% soft, < 82% hard
        session.maybe_handoff(&client, &mut soft_cp, &mut NoopRunObserver).unwrap();
        assert_eq!(handoff_count(&session), 0, "soft handoff must still skip on non-JSON summary");
        assert!(session.journal.events.iter().any(|e| e.kind == "handoff_skipped"));

        // HardBudget with non-JSON reply commits handoff and preserves truncated raw summary in `in_progress`.
        let mut hard_cp = session.checkpoint().unwrap();
        hard_cp.round = 6;
        hard_cp.last_input_tokens = 900; // >= 82% hard
        session.maybe_handoff(&client, &mut hard_cp, &mut NoopRunObserver).unwrap();
        server.join().unwrap();

        assert_eq!(handoff_count(&session), 1);
        let ev = session.journal.events.iter().rev().find(|e| e.kind == "handoff").unwrap();
        assert_eq!(ev.data["trigger"], "hard_budget");
        assert_eq!(ev.data["degraded"], true);
        let packet = stored_packet(&session);
        let in_progress = packet["semantics"]["in_progress"].as_str().expect("fallback must populate in_progress");
        assert!(in_progress.starts_with("Plain prose summary without JSON braces:"), "{in_progress}");
        assert!(in_progress.len() <= MAX_NOTE_TEXT, "fallback must respect MAX_NOTE_TEXT: {}", in_progress.len());
        let seed = seed_text(&session);
        assert!(seed.contains("Plain prose summary without JSON braces:"), "{seed}");
    }

    #[test]
    fn manual_handoff_with_client_requests_structured_semantic_note() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "v1\n").unwrap();
        let mut session = open(root.path());
        session.journal.append(1, "user", json!({
            "text": "Migrate parser.", "profile": {},
        })).unwrap();

        let note_json = json!({
            "completed": ["Audited lexer"],
            "in_progress": "",
            "remaining": ["Update diagnostics", "Run cargo test"],
            "decisions": ["Keep zero-copy tokens"],
            "dead_ends": ["Regex pre-pass was too slow"],
            "supersedes": [],
            "next_reads": ["a.txt"]
        })
        .to_string();
        let (base_url, server) = spawn_mock_sse_server(vec![note_json]);
        let mut cfg = gateway_config(100_000);
        cfg.base_url = base_url;
        cfg.timeout_secs = 5;
        let client = ResponsesClient::new(cfg);

        // Stale cancel flag from idle state must not abort a fresh manual handoff.
        session.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        let info = perform_manual_with_client(
            &mut session,
            &client,
            Some("Manual checkpoint from TUI"),
            &mut NoopRunObserver,
        )
        .unwrap();
        server.join().unwrap();

        assert_eq!(info.trigger, HandoffTrigger::Manual);
        let seed = seed_text(&session);
        assert!(seed.contains("- [D1] Keep zero-copy tokens"), "{seed}");
        assert!(seed.contains("- [X1] Regex pre-pass was too slow"), "{seed}");
        assert!(seed.contains("Audited lexer"), "{seed}");
        assert!(seed.contains("Update diagnostics"), "{seed}");
        assert!(!seed.contains("Manual checkpoint from TUI"), "generic TUI note must not pollute structured summary: {seed}");
    }

    #[test]
    fn git_porcelain_z_parser_handles_renames_prefixes_and_dedup() {
        let raw = b"## main...origin/main [ahead 1]\0 M sub/a.rs\0R  sub/new.rs\0sub/old.rs\0?? sub/untracked.txt\0 M other/outside.rs\0";
        let touched: std::collections::HashSet<&str> = ["a.rs"].into_iter().collect();
        let tree = super::seed::parse_porcelain_z(raw, "sub/", &touched);
        assert_eq!(tree.branch, "main...origin/main [ahead 1]");
        assert!(tree.complete);
        assert_eq!(tree.changes.len(), 2, "{:?}", tree.changes);
        assert_eq!(tree.changes[0].status, "R");
        assert_eq!(tree.changes[0].path, "new.rs");
        assert_eq!(tree.changes[1].status, "??");
        assert_eq!(tree.changes[1].path, "untracked.txt");
    }

    #[test]
    fn handoff_captures_git_exec_edits_and_unresolved_verification_failure() {
        let root = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(root.path())
                .args(args)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@example.com")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@example.com")
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        fs::write(root.path().join("a.rs"), "pub fn a() -> i32 { 1 }\n").unwrap();
        fs::write(root.path().join("b.rs"), "pub fn b() -> i32 { 1 }\n").unwrap();
        run_git(&["add", "a.rs", "b.rs"]);
        run_git(&["commit", "-q", "-m", "init"]);

        let mut session = open(root.path());
        session.journal.append(1, "user", json!({"text": "Fix failing test", "profile": {}})).unwrap();
        // Model edits a.rs via edit tool.
        fs::write(root.path().join("a.rs"), "pub fn a() -> i32 { 2 }\n").unwrap();
        session.journal.append(1, "edit_receipt", json!({
            "operation": "1.1.1", "status": "ok", "source": {"path": "a.rs"},
            "before_revision": "r1", "revision": "r2",
        })).unwrap();
        // Model (or external tool) modifies b.rs outside edit/write.
        fs::write(root.path().join("b.rs"), "pub fn b() -> i32 { 99 }\n").unwrap();
        // Verification command fails, followed by a passing read-only search that must NOT clear it.
        session.journal.append(1, "exec_intent", json!({
            "operation": "1.2.1", "command": "cargo test --workspace",
        })).unwrap();
        session.journal.append(1, "exec_receipt", json!({
            "operation": "1.2.1", "status": "error", "exit_code": 101, "timed_out": false,
            "preview": "error[E0308]: mismatched types in b.rs", "reason": "Command failed.",
            "result_ref": "r7",
        })).unwrap();
        session.journal.append(1, "exec_intent", json!({
            "operation": "1.3.1", "command": "rg fn a.rs",
        })).unwrap();
        session.journal.append(1, "exec_receipt", json!({
            "operation": "1.3.1", "status": "ok", "exit_code": 0, "timed_out": false,
            "preview": "1:pub fn a() -> i32 { 2 }", "result_ref": "r8",
        })).unwrap();

        perform(&mut session, None).unwrap();
        let seed = seed_text(&session);
        assert!(seed.contains("git: "), "expected git branch header: {seed}");
        assert!(!seed.contains("\nrevision: \n"), "must not emit blank revision line: {seed}");
        assert!(seed.contains("- a.rs (modified)"), "{seed}");
        assert!(seed.contains("# Uncommitted Git Changes (outside edit/write)"), "{seed}");
        assert!(seed.contains("- M b.rs"), "{seed}");
        assert!(!seed.contains("- M a.rs"), "a.rs is already in touched_files: {seed}");
        assert!(seed.contains("# Check Status"), "{seed}");
        assert!(seed.contains("cargo test --workspace: failed [r7]"), "{seed}");
        assert!(seed.contains("## Failed Check: cargo test --workspace (exit 101) [r7]"), "{seed}");
        assert!(seed.contains("error[E0308]: mismatched types in b.rs"), "{seed}");
        // b.rs must NOT be auto-preloaded into Working Set files.
        let packet = stored_packet(&session);
        let ws_files = packet["working_set"]["files"].as_array().unwrap();
        assert!(!ws_files.iter().any(|f| f["path"] == "b.rs"), "git-only file must not enter WorkingSet: {packet}");
    }

    #[test]
    fn parse_semantic_note_tolerates_nulls_string_scalars_and_next_steps_alias() {
        let raw = r#"```json
        {
            "completed": "migrated auth handler",
            "in_progress": null,
            "next_steps": ["add regression test"],
            "decisions": ["keep 408 timeout status"],
            "dead_ends": "skip full-tree scan",
            "next_reads": ["src/auth.rs:10-40"]
        }
        ```"#;
        let note = parse_semantic_note(raw).expect("permissive JSON object must parse without degrading");
        assert_eq!(note.completed, vec!["migrated auth handler"]);
        assert_eq!(note.in_progress, "");
        assert_eq!(note.next_steps, vec!["add regression test"]);
        assert_eq!(note.decisions, vec!["keep 408 timeout status"]);
        assert_eq!(note.dead_ends, vec!["skip full-tree scan"]);
        assert_eq!(note.next_reads, vec!["src/auth.rs:10-40"]);

        let arr_progress = parse_semantic_note(r#"{"in_progress":["step A","step B"]}"#).unwrap();
        assert_eq!(arr_progress.in_progress, "step A; step B");
    }

    #[test]
    fn handoff_preserves_multiturn_user_prompts_and_strips_next_read_line_ranges() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("auth.rs"), "pub fn timeout_code() -> u16 { 408 }\n").unwrap();
        let mut session = open(root.path());
        session.journal.append(1, "user", json!({"text": "Refactor login module", "profile": {}})).unwrap();
        session.journal.append(2, "user", json!({"text": "Change timeout status to 408 and keep old API", "profile": {}})).unwrap();
        session.journal.append(3, "user", json!({"text": "Add unit tests for auth.rs", "profile": {}})).unwrap();
        session.journal.append(3, "steer", json!({"text": "Do not add new dependencies"})).unwrap();

        let cp = session.checkpoint().unwrap();
        let note = SemanticNote {
            next_reads: vec!["auth.rs:1-20".to_owned()],
            ..SemanticNote::default()
        };
        record(&mut session, &cp, HandoffTrigger::Manual, Some(note), false, None, None).unwrap();
        let seed = seed_text(&session);
        assert!(seed.contains("# Original Task\nRefactor login module"), "{seed}");
        assert!(seed.contains("- Change timeout status to 408 and keep old API"), "{seed}");
        assert!(seed.contains("- Add unit tests for auth.rs"), "{seed}");
        assert!(seed.contains("- Do not add new dependencies"), "{seed}");
        assert!(seed.contains("## auth.rs (1 lines, full)"), "line-range suffix must be stripped for WorkingSet preload: {seed}");
    }

    #[test]
    fn seed_overflow_keeps_newest_steering_entries() {
        let mut steering = Vec::new();
        for i in 1..=60 {
            steering.push(format!("TURN_{i:02}_MARKER {}", "x".repeat(4000)));
        }
        let packet = HandoffPacket {
            epoch: 1,
            run: 20,
            from_event: 50,
            trigger: HandoffTrigger::HardBudget,
            pre_handoff_input_tokens: Some(100_000),
            kernel: KernelFacts {
                original_prompt: "Root task".to_owned(),
                steering_history: steering,
                workspace_revision: String::new(),
                touched_files: vec![],
                touched_files_complete: true,
                git_status: None,
                check_states: vec![],
                key_refs: vec![],
                active_jobs: vec![],
            },
            ledger: Ledger::default(),
            working_set: WorkingSet::default(),
            semantics: None,
        };
        let seed = render_seed(&packet);
        assert!(seed.len() <= super::seed::MAX_SEED_BYTES);
        assert!(seed.contains("TURN_60_MARKER"), "newest user turn must survive overflow truncation: {seed}");
        assert!(!seed.contains("TURN_01_MARKER"), "oldest steering entry should be dropped first: {seed}");
    }

    #[test]
    fn handoff_strips_orca_carryover_wrapper_and_pins_latest_request() {
        let root = tempfile::tempdir().unwrap();
        let mut session = open(root.path());
        let carryover = "[Conversation context carried over from an earlier agent in this chat]\n[user] 你好\n[assistant] 你好！\n[user unsent] 合并所有gittree分支并清理，只保留主线。\n[End of prior conversation context. Respond to the user's message below.]\n\n合并所有gittree分支并清理，只保留主线。";
        session.journal.append(1, "user", json!({"text": carryover, "profile": {}})).unwrap();
        session.journal.append(2, "user", json!({"text": "linux下截图卡爆了", "profile": {}})).unwrap();
        session.journal.append(3, "user", json!({"text": "后台图标怎么没了", "profile": {}})).unwrap();

        let cp = session.checkpoint().unwrap();
        record(&mut session, &cp, HandoffTrigger::Manual, None, false, None, None).unwrap();
        let seed = seed_text(&session);
        assert!(!seed.contains("[Conversation context carried over"), "carryover preamble must be stripped: {seed}");
        assert!(!seed.contains("[user unsent]"), "unsent draft marker must be stripped: {seed}");
        assert!(!seed.contains("Respond to the user's message below."), "stale directive must be stripped: {seed}");
        assert!(seed.contains("# Original Task
合并所有gittree分支并清理，只保留主线。"), "{seed}");
        let current_idx = seed.find("# Current User Request
").expect("missing Current User Request section");
        assert!(seed[current_idx..].contains("后台图标怎么没了"), "latest user message must be pinned at end: {seed}");
    }

    #[test]
    fn carryover_wrapper_without_tail_does_not_resurrect_unsent_draft() {
        let root = tempfile::tempdir().unwrap();
        let mut session = open(root.path());
        let wrapper_only = "[Conversation context carried over from an earlier agent in this chat]\n[user] 你好\n[user unsent] 草稿DRAFT_SHOULD_NOT_SURVIVE\n[End of prior conversation context. Respond to the user's message below.]";
        session.journal.append(1, "user", json!({"text": wrapper_only, "profile": {}})).unwrap();
        session.journal.append(2, "user", json!({"text": "真正的任务", "profile": {}})).unwrap();

        let cp = session.checkpoint().unwrap();
        record(&mut session, &cp, HandoffTrigger::Manual, None, false, None, None).unwrap();
        let seed = seed_text(&session);
        assert!(!seed.contains("DRAFT_SHOULD_NOT_SURVIVE"), "tail-less wrapper must be dropped: {seed}");
        assert!(!seed.contains("[user unsent]"), "unsent draft marker must be stripped: {seed}");
        assert!(seed.contains("# Original Task\n真正的任务"), "next real user message takes over as the task: {seed}");
    }
}

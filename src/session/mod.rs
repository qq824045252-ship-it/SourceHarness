mod acp;
mod branch;
mod compact;
mod events_out;
mod exec;
mod guard;
mod handoff;
mod ignore;
mod inbox;
mod journal;
mod lock;
mod manage;
mod merge;
#[cfg(any(windows, test))]
mod mini_shell;
mod orchestrate;
mod output;
mod rollback;
mod runner;
mod serve;
#[cfg(test)]
mod lifecycle_tests;
#[cfg(test)]
mod rollback_notice_tests;
#[cfg(test)]
mod tests;
mod tools;
mod validation;

pub use branch::{branch_session, read_branch_info, BranchInfo};
pub use acp::{serve_acp, AcpOptions};
pub use events_out::{EventSink, JsonlObserver};
pub use handoff::{handoff_session, HandoffInfo};
pub use manage::{
    child_branch_summaries_by_event, child_branches_by_event, clear_last_session, create_session,
    delete_session, export_session, generate_branch_name, generate_session_name, list_sessions,
    order_session_tree, probe_session_locked, prune_sessions, read_last_session, read_meta_file,
    rename_session, resolve_session_target, show_session, storage_bytes, update_session_meta,
    validate_session_name, write_last_session, BranchSummary, CachedJournalSummary, DeleteReport,
    EpochBreakdown, ExportFormat, MetaPatch, PruneOptions, PruneReport, SessionDetail,
    SessionMetaFile, SessionStatus, SessionSummary, SessionTreeRow,
};
pub use orchestrate::{orchestrate, OrchestratePlan, OrchestrateReport, WorkerOutcome, WorkerTask};
pub use serve::{project_timeline_on_disk, serve_stdio, spawn_in_process, InProcessHandle};
pub use inbox::InputInbox;
pub use journal::{get_blob, read_events};
pub use merge::{merge_worker, rebase_worker, spawn_worker, FailedCheck, MergeReport, RebaseReport, WorkerInfo};
pub use validation::Commands;

use crate::agents_md::AgentsMdBundle;
use crate::budget::{json_byte_len, truncate_utf8_bytes};
use crate::config::RuntimeLimits;
use crate::mcp::{McpConfigFile, McpManager};
use crate::skills::{SkillFilter, SkillRegistry};
use crate::transport::sse::ParsedResponse;
use crate::transport::{extract_final_text, NoopRunObserver, ResponsesClient, RunObserver, ToolCallTrace, TurnMetrics};
use crate::workspace::{WorkspaceConfig, WorkspaceContext};
use journal::{revision, Event, Journal};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Default)]
pub struct Options { pub commands: Commands }

pub struct Session {
    ctx: WorkspaceContext,
    journal: Journal,
    inbox: InputInbox,
    options: Options,
    limits: RuntimeLimits,
    agents_md: AgentsMdBundle,
    skills: SkillRegistry,
    mcp: McpManager,
    cancel: Arc<AtomicBool>,
    jobs: HashMap<String, JobEntry>,
    next_job: usize,
    vision_enabled: bool,
    _workspace_lock: File,
}

#[derive(Debug)]
struct Call { operation: String, call_id: String, name: String, raw_args: String }

struct JobEntry {
    id: String,
    operation: String,
    label: String,
    job: runner::BackgroundJob,
    timeout_secs: u64,
    before_workspace_revision: String,
    read_only: bool,
    is_search: bool,
    family: output::ToolFamily,
    run: usize,
    /// Terminal outcome already observed by `list`, `kill`, or the job nudge
    /// but not yet delivered to the model. Collecting twice re-reads the
    /// capture streams and re-terminates the tree, so the first observation is
    /// kept here until a poll/wait/kill hands it out.
    finished: Option<runner::RunOutcome>,
}

impl JobEntry {
    /// Caches the terminal outcome so every observer (`list`, the job nudge,
    /// `kill`) agrees on it. Returns whether the process has exited; a job
    /// that is still running is left untouched.
    fn poll_if_needed(&mut self) -> Result<bool, String> {
        if self.finished.is_none() {
            if let Some(outcome) = self.job.poll()? {
                self.finished = Some(outcome);
            }
        }
        Ok(self.finished.is_some())
    }

    /// The terminal outcome, from the cache or from a fresh poll.
    fn take_outcome(&mut self) -> Result<Option<runner::RunOutcome>, String> {
        if self.finished.is_some() {
            return Ok(self.finished.take());
        }
        self.job.poll()
    }

    /// Finishes a job the model asked to kill. An already-exited process keeps
    /// its real exit code instead of being rewritten as a cancellation.
    fn finish_or_kill(&mut self) -> Result<runner::RunOutcome, String> {
        match self.take_outcome()? {
            Some(outcome) => Ok(outcome),
            None => self.job.kill_and_collect(),
        }
    }
}

/// Model-visible prompt for background jobs whose result has not been read
/// yet. A job that already exited must not be described as running: the model
/// then waits for a result that is already available and the run stalls.
fn job_nudge_text(running: &[String], finished: &[String]) -> String {
    let mut parts = Vec::new();
    if !running.is_empty() {
        parts.push(format!(
            "Background jobs are still running: {}. Poll them with job(action=\"poll\", id=\"<id>\") and include their results, or kill them with job(action=\"kill\"). Do not answer as if they finished.",
            running.join(", ")
        ));
    }
    if !finished.is_empty() {
        parts.push(format!(
            "Background jobs finished (results not yet read): {}. Read each result once with job(action=\"poll\", id=\"<id>\") before answering.",
            finished.join(", ")
        ));
    }
    parts.join(" ")
}

#[derive(Default)]
struct Checkpoint {
    run: usize,
    round: usize,
    input: Vec<Value>,
    pending: VecDeque<Call>,
    final_text: Option<String>,
    profile: Value,
    queued_steering: Vec<(usize, Value)>,
    attached_steering: Vec<(usize, usize)>,
    claimed_inputs: HashSet<usize>,
    guard_pause: Option<Value>,
    partial_continue: Option<String>,
    epoch: usize,
    handoff_count: usize,
    last_handoff_round: usize,
    last_input_tokens: u64,
    epoch_start_event: usize,
    epoch_tool_output_bytes: u64,
    stale_read_bytes: u64,
    rolled_back_bytes: u64,
    max_rollback_bytes: u64,
    epoch_reads: BTreeMap<String, Vec<(usize, u64)>>,
    stale_read_seqs: BTreeSet<usize>,
    rolled_back_seqs: BTreeSet<usize>,
    accounted_events: usize,
}

/// Maximum number of inline `input_image` tool outputs retained simultaneously in `cp.input`.
const MAX_ACTIVE_INLINE_IMAGES: usize = 2;
const HISTORICAL_IMAGE_OMITTED_NOTE: &str =
    "[historical image omitted from active context; call read(result_ref=...) if visual re-inspection is needed]";

fn downgrade_historical_image_item(item: &Value) -> Value {
    crate::transport::downgrade_image_item_with_note(item, |_| {
        HISTORICAL_IMAGE_OMITTED_NOTE.to_owned()
    })
}

impl Checkpoint {
    fn push_tool_output(&mut self, item: Value) {
        let is_image = crate::transport::is_image_tool_output(&item);
        self.input.push(item);
        if !is_image {
            return;
        }
        let mut active = 0usize;
        for existing in self.input.iter_mut().rev() {
            if crate::transport::is_image_tool_output(existing) {
                active += 1;
                if active > MAX_ACTIVE_INLINE_IMAGES {
                    *existing = downgrade_historical_image_item(existing);
                }
            }
        }
    }
    fn downgrade_historical_images(&mut self) -> bool {
        let mut stripped = false;
        for item in &mut self.input {
            if crate::transport::is_image_tool_output(item) {
                *item = downgrade_historical_image_item(item);
                stripped = true;
            }
        }
        stripped
    }
    fn reset_epoch_accounting(&mut self, event_seq: usize) {
        self.epoch_start_event = event_seq;
        self.epoch_tool_output_bytes = 0;
        self.stale_read_bytes = 0;
        self.rolled_back_bytes = 0;
        self.max_rollback_bytes = 0;
        self.epoch_reads.clear();
        self.stale_read_seqs.clear();
        self.rolled_back_seqs.clear();
    }
    fn attach_steering(&mut self) {
        for (event, text) in self.queued_steering.drain(..) {
            self.attached_steering.push((event, self.input.len()));
            self.input.push(json!({"role":"user","content":text}));
        }
    }
    fn steer_events(&self) -> Vec<usize> { self.attached_steering.iter().map(|&(e, _)| e).collect() }
    fn steer_input_indices(&self) -> Vec<usize> { self.attached_steering.iter().map(|&(_, i)| i).collect() }
    fn claim_input(&mut self, data: &Value) -> Result<(), String> {
        if let Some(id) = data["inbox_id"].as_u64() {
            if !self.claimed_inputs.insert(id as usize) {
                return Err(format!("Session inbox entry {id} was already claimed"));
            }
        }
        Ok(())
    }
}

pub struct SteeringInput { pub text: String, pub received_ms: u64 }

enum Start<'a> { Prompt(&'a str), InboxPrompt(usize), Resume, Continue(Option<&'a str>) }

fn session_path(root: &Path, name: &str) -> Result<PathBuf, String> {
    manage::validate_session_name(name)?;
    Ok(root.join(".sourceharness").join("sessions").join(name))
}

impl Session {
    pub fn open(root: &Path, name: &str, options: Options) -> Result<Self, String> {
        Self::open_with_mcp(root, name, options, McpConfigFile::default())
    }

    /// Opens a session with extra MCP servers supplied by the embedder (ACP
    /// `session/new`), merged over the workspace/global `mcp.json` entries.
    pub fn open_with_mcp(
        root: &Path, name: &str, options: Options, extra_mcp: McpConfigFile,
    ) -> Result<Self, String> {
        let limits = RuntimeLimits::load_for_workspace(root)?;
        let mut ws_cfg = WorkspaceConfig::with_root(root);
        ws_cfg.max_file_bytes = limits.max_file_bytes;
        ws_cfg.max_list_entries = limits.max_list_entries;
        let ctx = WorkspaceContext::new(ws_cfg)?;
        options.commands.check_exec_boundary(ctx.root())?;
        let dir = session_path(ctx.root(), name)?;
        for path in [ctx.root().join(".sourceharness"), ctx.root().join(".sourceharness/sessions"), dir.clone()] {
            if let Ok(on_disk) = crate::workspace::canonicalize_clean(&path) {
                if on_disk != path { return Err("Session storage cannot be redirected".to_owned()); }
            }
        }
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let canonical = crate::workspace::canonicalize_clean(&dir).map_err(|e| e.to_string())?;
        if !canonical.starts_with(ctx.root().join(".sourceharness")) {
            return Err("Session storage must stay inside the workspace's .sourceharness directory".to_owned());
        }
        let lock = lock::acquire(&ctx.root().join(".sourceharness/workspace.lock"), lock::SESSION_WAIT)
            .map_err(|e| format!("Workspace already has an open SourceHarness session: {}", e.describe()))?;
        let (journal, inbox) = (Journal::open(&canonical)?, InputInbox::open(&canonical)?);
        if validation::journal_snapshots_disabled(&journal) {
            ctx.disable_snapshots();
        }
        let agents_md = AgentsMdBundle::load_for_workspace(
            ctx.root(),
            limits.agents_md_inherit_global.unwrap_or(true),
        );
        let skill_filter = SkillFilter::from_limits(&limits);
        let skills = SkillRegistry::load_for_workspace_with_filter(ctx.root(), &skill_filter);
        let mcp = if extra_mcp.mcp_servers.is_empty() {
            McpManager::connect_for_workspace(ctx.root())?
        } else {
            let mut cfg = McpConfigFile::load_for_workspace(ctx.root())?;
            cfg.apply_extra(extra_mcp);
            McpManager::connect_from_config(&cfg, ctx.root())
        };
        let mut session = Self {
            ctx, journal, inbox, options, limits, agents_md, skills, mcp,
            cancel: Arc::new(AtomicBool::new(false)), jobs: HashMap::new(), next_job: 0,
            vision_enabled: true,
            _workspace_lock: lock,
        };
        tools::resume_changesets(&session.ctx, &mut session.journal)?;
        let cp = session.checkpoint()?;
        if cp.run > 0 && cp.final_text.is_none() { session.inbox.lock()?.active_run = Some(cp.run); }
        session.next_job = session.journal.events.iter()
            .filter(|event| event.kind == "job_started")
            .filter_map(|event| event.data["job_id"].as_str()?.strip_prefix('b')?.parse::<usize>().ok())
            .max()
            .unwrap_or(0);
        let _ = manage::sync_session_meta(session.journal.dir(), &session.journal.events);
        Ok(session)
    }

    pub fn agents_md(&self) -> &AgentsMdBundle { &self.agents_md }

    pub fn skills(&self) -> &SkillRegistry { &self.skills }

    pub fn mcp(&self) -> &McpManager { &self.mcp }

    /// Unified non-blocking startup warnings from AGENTS.md, Skill, and MCP resolution.
    /// Surfaced on CLI/TUI/ACP startup rather than injected into system instructions.
    pub fn startup_warnings(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(
            self.agents_md.warnings().len() + self.skills.warnings().len() + self.mcp.warnings().len(),
        );
        out.extend(self.agents_md.warnings().iter().cloned());
        out.extend(self.skills.warnings().iter().cloned());
        out.extend(self.mcp.warnings().iter().cloned());
        out
    }

    pub(super) fn tool_definitions(&self) -> Vec<Value> {
        let mut defs = compact::definitions(!self.options.commands.0.is_empty(), &self.limits);
        if !self.skills.is_empty() {
            defs.push(SkillRegistry::tool_definition());
        }
        defs.extend(self.mcp.tool_definitions());
        defs
    }

    pub(super) fn instructions(&self) -> String {
        let base = format!(
            "{} Workspace root (already cwd): {}.",
            compact::INSTRUCTIONS,
            self.ctx.root().display()
        );
        let with_agents = self.agents_md.format_instructions(&base);
        self.skills.format_instructions(&with_agents)
    }

    pub fn is_pending(&self) -> Result<bool, String> {
        let cp = self.checkpoint()?;
        Ok(cp.run > 0 && cp.final_text.is_none())
    }

    pub fn is_loop_paused(&self) -> Result<bool, String> { Ok(self.checkpoint()?.guard_pause.is_some()) }

    pub fn run(&mut self, client: &ResponsesClient, prompt: Option<&str>) -> Result<String, String> {
        self.run_observed(client, prompt, &mut NoopRunObserver, &mut || None)
    }

    pub fn run_observed(
        &mut self, client: &ResponsesClient, prompt: Option<&str>, observer: &mut dyn RunObserver,
        poll_steering: &mut dyn FnMut() -> Option<SteeringInput>,
    ) -> Result<String, String> {
        self.run_with_start(client, prompt.map_or(Start::Resume, Start::Prompt), observer, poll_steering)
    }

    pub fn input_inbox(&self) -> InputInbox { self.inbox.clone() }

    pub fn cancel_handle(&self) -> Arc<AtomicBool> { self.cancel.clone() }

    pub fn next_inbox_prompt(&self) -> Result<Option<usize>, String> {
        let cp = self.checkpoint()?;
        if cp.run > 0 && cp.final_text.is_none() { return Ok(None); }
        Ok(self.inbox.lock()?.entries.iter().find(|e| e.steer_run.is_none() && !cp.claimed_inputs.contains(&e.id)).map(|e| e.id))
    }

    pub fn has_inbox_steering(&self) -> Result<bool, String> {
        let cp = self.checkpoint()?;
        Ok(cp.run > 0 && cp.final_text.is_none()
            && self.inbox.lock()?.entries.iter().any(|e| e.steer_run == Some(cp.run) && !cp.claimed_inputs.contains(&e.id)))
    }

    pub fn run_inbox_prompt(&mut self, client: &ResponsesClient, id: usize, observer: &mut dyn RunObserver) -> Result<String, String> {
        self.run_with_start(client, Start::InboxPrompt(id), observer, &mut || None)
    }

    pub fn continue_pending(&mut self, client: &ResponsesClient, correction: Option<&str>) -> Result<String, String> {
        self.continue_pending_observed(client, correction, &mut NoopRunObserver)
    }

    pub fn continue_pending_observed(
        &mut self, client: &ResponsesClient, correction: Option<&str>, observer: &mut dyn RunObserver,
    ) -> Result<String, String> {
        self.run_with_start(client, Start::Continue(correction), observer, &mut || None)
    }

    fn run_with_start(
        &mut self, client: &ResponsesClient, start: Start<'_>, observer: &mut dyn RunObserver,
        poll_steering: &mut dyn FnMut() -> Option<SteeringInput>,
    ) -> Result<String, String> {
        self.cancel.store(false, Ordering::Relaxed);
        self.vision_enabled = client.config().vision;
        let definitions = self.tool_definitions();
        let instructions = self.instructions();
        let mut profile = json!({
            "model": client.config().model, "effort": client.config().reasoning_effort,
            "gateway": client.config().base_url,
            "tools_revision": revision(&serde_json::to_vec(&definitions).map_err(|e| e.to_string())?),
            "validation": self.options.commands,
            "validation_programs": self.options.commands.program_revisions(),
            "workspace": self.ctx.root(),
        });
        let validation_inputs = self.options.commands.input_revision_profile();
        if !validation_inputs.is_empty() { profile["validation_inputs"] = json!(validation_inputs); }
        if let Some(rev) = self.agents_md.revision() { profile["agents_md_revision"] = json!(rev); }
        if !self.skills.is_empty() { profile["skills_revision"] = json!(self.skills.revision()); }

        let mut cp = self.checkpoint()?;
        let continuation = match start {
            Start::Continue(correction) => Some(self.continuation(&cp, &profile, correction)?),
            _ => None,
        };

        let inbox = self.inbox.clone();
        let mut gate = inbox.lock()?;
        let entry = match start {
            Start::Prompt(_) | Start::InboxPrompt(_) => {
                if cp.run > 0 && cp.final_text.is_none() {
                    return Err("A run is pending. Use --resume or --continue before starting a new request.".to_owned());
                }
                Some(match start {
                    Start::Prompt(prompt) => json!({"text": prompt, "profile": profile}),
                    Start::InboxPrompt(id) => {
                        let e = gate.entries.iter().find(|e| e.id == id && e.steer_run.is_none() && !cp.claimed_inputs.contains(&id))
                            .ok_or("Session inbox message is unavailable")?;
                        json!({"text": e.text, "profile": profile, "inbox_id": id, "received_ms": e.received_ms})
                    }
                    _ => unreachable!(),
                })
            }
            Start::Resume => {
                if cp.run == 0 { return Err("No run to resume.".to_owned()); }
                if let Some(final_text) = cp.final_text { return Ok(final_text); }
                if cp.profile != profile {
                    return Err("Resume with the original model, tool definitions, and validation configuration. Use --continue to start a linked run with current conditions.".to_owned());
                }
                self.claim_inbox_steering(&mut cp, &gate, false)?;
                None
            }
            Start::Continue(_) => { self.claim_inbox_steering(&mut cp, &gate, true)?; continuation }
        };

        if let Some(mut data) = entry {
            data["workspace_revision_at_start"] = json!(validation::save_workspace_best_effort(&self.ctx, &self.journal)?);
            // Recorded next to the revision so reopening a degraded session
            // still explains why it has no rollback checkpoints.
            if let Some(notice) = self.ctx.checkpoint_notice() {
                data["workspace_checkpoint_notice"] = json!(notice);
            }
            let run = self.journal.events.len() + 1;
            let user_seq = self.journal.append(run, "user", data.clone())?;
            observer.on_user_checkpoint(run, user_seq, data["text"].as_str().unwrap_or(""));
            if let Some(notice) = self.ctx.take_checkpoint_notice() {
                observer.on_notice(&notice);
            }
            self.apply_user(&mut cp, run, user_seq, &data)?;
            cp.accounted_events = self.journal.events.len();
        }

        let run = cp.run;
        gate.active_run = Some(run);
        drop(gate);

        let mut turn = None::<(TurnMetrics, Instant)>;
        let mut meta_synced = self.journal.events.len();
        let mut emergency_handoff_round: Option<usize> = None;
        let mut consecutive_partials = 0usize;
        let last_pause = self.journal.events.iter().rev().take_while(|e| e.run == run)
            .find(|e| e.kind == "paused" && e.data["reason"] == "MODEL_TURN_LIMIT")
            .and_then(|e| e.data["round"].as_u64()).unwrap_or(0) as usize;
        let max_turns = client.config().max_turns;
        let turn_budget = last_pause.saturating_add(max_turns).saturating_sub(cp.round);

        for step in 0usize.. {
            let mut new_pause = None;
            while !cp.pending.is_empty() {
                self.collect_steering(&mut cp, poll_steering)?;
                let cancelled = self.cancel.load(Ordering::Relaxed);
                let guarded = cp.guard_pause.is_some() || new_pause.is_some() || cancelled;
                if cp.queued_steering.is_empty() && !guarded {
                    let batch_len = self.parallel_prefix_len(&cp.pending);
                    if batch_len >= 2 {
                        let batch: Vec<Call> = (0..batch_len).filter_map(|_| cp.pending.pop_front()).collect();
                        let pause = self.execute_parallel_batch(run, cp.round, &batch, &mut cp, observer, poll_steering)?;
                        if pause.is_some() { new_pause = pause; }
                        continue;
                    }
                }
                let call = cp.pending.pop_front().expect("non-empty pending");
                let output = if cp.queued_steering.is_empty() && !guarded {
                    let (output, pause) = self.execute(run, cp.round, &call, observer)?;
                    new_pause = pause;
                    output
                } else {
                    self.close_pending_call(run, cp.round, &call, observer, guarded)?
                };
                cp.push_tool_output(output);
            }
            // A tool can disable checkpoints mid-run (`exec`, `write`, a job
            // poll). One line, and only the first time this session reports it.
            if let Some(notice) = self.ctx.take_checkpoint_notice() {
                observer.on_notice(&notice);
            }
            if let Some((mut metrics, start)) = turn.take() {
                metrics.latency_ms = start.elapsed().as_millis();
                observer.on_turn_complete(&metrics);
            }
            if self.cancel.swap(false, Ordering::Relaxed) {
                self.kill_all_jobs();
                self.journal.append(run, "paused", json!({"reason":"USER_CANCELLED","round":cp.round}))?;
                observer.on_paused("USER_CANCELLED", cp.round);
                return Err("Run cancelled by user. Use :resume or send a new prompt to continue.".to_owned());
            }
            self.collect_steering(&mut cp, poll_steering)?;
            if let Some(details) = new_pause.filter(|_| cp.queued_steering.is_empty()) {
                self.journal.append(run, "paused", json!({"reason":"LOOP_GUARD_TRIGGERED","round":cp.round,"guard":details}))?;
                observer.on_paused("LOOP_GUARD_TRIGGERED", cp.round);
                return Err("Loop guard paused this run. Use :steer with guidance in chat or --continue --prompt with a correction.".to_owned());
            }
            if self.journal.events.len() >= meta_synced + 16 {
                let _ = manage::sync_session_meta(self.journal.dir(), &self.journal.events);
                meta_synced = self.journal.events.len();
            }
            if max_turns > 0 && step == turn_budget { break; }

            while cp.accounted_events < self.journal.events.len() {
                let idx = cp.accounted_events;
                cp.accounted_events += 1;
                handoff::account_event(&mut cp, &self.journal, &self.journal.events[idx]);
            }
            self.maybe_handoff(client, &mut cp, observer)?;
            self.progress_nudge(&mut cp, run)?;
            cp.attach_steering();
            let round = cp.round + 1;
            let turn_start = Instant::now();
            observer.on_turn_start(round);
            let mut body = client.request_body(&cp.input, Some(&instructions), &definitions);
            let mut exchange = self.request(client, &cp, &body, observer);
            if let Err(RequestFailure::ContextLengthExceeded(_)) = &exchange {
                if emergency_handoff_round != Some(cp.round) && self.emergency_handoff(client, &mut cp, observer)? {
                    emergency_handoff_round = Some(cp.round);
                    cp.attach_steering();
                    body = client.request_body(&cp.input, Some(&instructions), &definitions);
                    exchange = self.request(client, &cp, &body, observer);
                }
            }
            let (request, response, elapsed_ms) = match exchange {
                Ok(v) => v,
                Err(err) => {
                    self.collect_steering(&mut cp, poll_steering)?;
                    return Err(err.into_message());
                }
            };
            cp.guard_pause = None;
            observer.on_model_response_usage(response.usage_reported.then_some(&response.usage));
            let (output, raw_response) = (self.journal.store_json(&json!(response.output_items))?, self.journal.store_json(&response.response)?);
            cp.round = round;
            cp.last_input_tokens = if response.usage_reported { response.usage.input_tokens } else { 0 };
            let calls = match calls_from(&response.output_items, run, round) {
                Ok(calls) => calls,
                Err(error) => {
                    self.collect_steering(&mut cp, poll_steering)?;
                    self.journal.append(run, "model_rejected", json!({
                        "request":request,"round":round,"output":output,"raw_response":raw_response,"error":error,
                        "usage":response.usage_reported.then_some(response.usage),"elapsed_ms":elapsed_ms
                    }))?;
                    return Err(error);
                }
            };
            let interrupted = !response.complete;
            if interrupted {
                let continuation = "The previous response was interrupted before completion. Continue from where you left off and finish the task.";
                self.journal.append(run, "model_partial", json!({
                    "request":request,"round":round,"output":output,"raw_response":raw_response,
                    "items":response.output_items.len(),"elapsed_ms":elapsed_ms,
                    "continue_message": (if calls.is_empty() { json!(continuation) } else { Value::Null }),
                }))?;
                cp.partial_continue = calls.is_empty().then(|| continuation.to_owned());
            }
            self.collect_offered_steering(&mut cp, poll_steering)?;
            let mut gate = inbox.lock()?;
            self.claim_inbox_steering(&mut cp, &gate, false)?;
            let final_text = (!interrupted && calls.is_empty() && cp.queued_steering.is_empty() && self.jobs.is_empty())
                .then(|| extract_final_text(&response.output_items));
            let usage = response.usage_reported.then_some(response.usage);
            self.journal.append(run, "model_response", json!({
                "request":request,"round":round,"output":output,"raw_response":raw_response,
                "response_id":response.response_id,"usage":usage,"elapsed_ms":elapsed_ms,"final_text":final_text
            }))?;
            if round % 8 == 0 {
                // Bound the O(n²) full-input snapshots without touching the
                // responses, artifacts or manifests that replay needs.
                let _ = manage::prune_request_blobs_for_journal(&mut self.journal, 4);
            }
            if final_text.is_some() && self.jobs.is_empty() { gate.active_run = None; }
            drop(gate);
            let metrics = TurnMetrics {
                turn: round,
                reasoning_item_count: response.output_items.iter().filter(|i| i["type"] == "reasoning").count(),
                function_calls: calls.iter().map(|c| c.name.clone()).collect(),
                usage: response.usage,
                latency_ms: turn_start.elapsed().as_millis(),
            };
            if let Some(final_text) = final_text {
                observer.on_turn_complete(&metrics);
                let _ = manage::sync_session_meta(self.journal.dir(), &self.journal.events);
                return Ok(final_text);
            }
            turn = Some((metrics, turn_start));
            cp.input.extend(response.output_items.into_iter().filter(should_replay_output_item));
            cp.pending = calls;
            cp.attached_steering.clear();
            if !self.jobs.is_empty() && cp.pending.is_empty() {
                let (running, finished) = self.job_state_lists()?;
                let ids = running.iter().chain(finished.iter()).cloned().collect::<Vec<_>>().join(", ");
                let text = job_nudge_text(&running, &finished);
                self.journal.append(run, "job_nudge", json!({"round":cp.round,"jobs":ids,"text":text}))?;
                cp.input.push(json!({"role": "user", "content": text}));
            }
            if interrupted && cp.pending.is_empty() {
                consecutive_partials += 1;
                if consecutive_partials >= 3 {
                    self.journal.append(run, "paused", json!({
                        "reason": "REPEATED_PARTIAL_RESPONSE", "round": cp.round, "count": consecutive_partials,
                    }))?;
                    let _ = manage::sync_session_meta(self.journal.dir(), &self.journal.events);
                    observer.on_paused("REPEATED_PARTIAL_RESPONSE", cp.round);
                    return Err("Model response was interrupted 3 times in a row before completion. Use :resume to continue.".to_owned());
                }
                let backoff = Duration::from_secs((consecutive_partials as u64).saturating_mul(2));
                if sleep_cancellable(backoff, &self.cancel) {
                    self.cancel.store(false, Ordering::Relaxed);
                    return Err(self.cancel_paused(run, cp.round, observer)?);
                }
                // The stream ended before the model finished. Keep whatever it
                // already said and ask it to continue instead of silently losing
                // the turn or accepting a truncated answer as final.
                if let Some(continuation) = cp.partial_continue.take() {
                    cp.input.push(json!({"role": "user", "content": continuation}));
                }
            } else {
                consecutive_partials = 0;
            }
        }
        self.journal.append(run, "paused", json!({"reason":"MODEL_TURN_LIMIT","round":cp.round}))?;
        let _ = manage::sync_session_meta(self.journal.dir(), &self.journal.events);
        observer.on_paused("MODEL_TURN_LIMIT", cp.round);
        Err("Model turn limit reached. The run can be resumed.".to_owned())
    }

    fn cancel_paused(&mut self, run: usize, round: usize, observer: &mut dyn RunObserver) -> Result<String, String> {
        self.kill_all_jobs();
        self.journal.append(run, "paused", json!({"reason":"USER_CANCELLED","round":round}))?;
        let _ = manage::sync_session_meta(self.journal.dir(), &self.journal.events);
        observer.on_paused("USER_CANCELLED", round);
        Ok("Run cancelled by user. Use :resume or send a new prompt to continue.".to_owned())
    }

    fn request(&mut self, client: &ResponsesClient, cp: &Checkpoint, body: &Value, observer: &mut dyn RunObserver) -> Result<(usize, ParsedResponse, u128), RequestFailure> {
        let payload = self.journal.store_json(body).map_err(RequestFailure::Other)?;
        let (run, round) = (cp.run, cp.round + 1);
        for attempt in 1..=crate::transport::MAX_REQUEST_ATTEMPTS {
            if self.cancel.swap(false, Ordering::Relaxed) {
                return Err(RequestFailure::Other(self.cancel_paused(run, cp.round, observer).map_err(RequestFailure::Other)?));
            }
            let mut data = json!({
                "round": round, "attempt": attempt, "input": payload, "model": client.config().model,
                "tools_revision": cp.profile["tools_revision"], "effort": client.config().reasoning_effort,
            });
            if !cp.attached_steering.is_empty() {
                data["steer_events"] = json!(cp.steer_events());
                data["steer_input_start"] = json!(cp.attached_steering[0].1);
                data["steer_input_indices"] = json!(cp.steer_input_indices());
            }
            let request = self.journal.append(run, "model_request", data).map_err(RequestFailure::Other)?;
            let started = Instant::now();
            match client.send_turn(body, observer, Some(&self.cancel)) {
                Ok(response) => return Ok((request, response, started.elapsed().as_millis())),
                Err(crate::transport::TransportError::Cancelled) => {
                    self.cancel.store(false, Ordering::Relaxed);
                    self.journal.append(run, "model_error", json!({
                        "request":request,"round":round,"error":"Request cancelled","usage":null,"elapsed_ms":started.elapsed().as_millis()
                    })).map_err(RequestFailure::Other)?;
                    return Err(RequestFailure::Other(self.cancel_paused(run, cp.round, observer).map_err(RequestFailure::Other)?));
                }
                Err(error) => {
                    self.journal.append(run, "model_error", json!({
                        "request":request,"round":round,"error":error.to_string(),"usage":null,"elapsed_ms":started.elapsed().as_millis()
                    })).map_err(RequestFailure::Other)?;
                    if self.cancel.swap(false, Ordering::Relaxed) {
                        return Err(RequestFailure::Other(self.cancel_paused(run, cp.round, observer).map_err(RequestFailure::Other)?));
                    }
                    if error.is_context_length_exceeded() {
                        let _ = manage::sync_session_meta(self.journal.dir(), &self.journal.events);
                        return Err(RequestFailure::ContextLengthExceeded(format!("{error}. The run can be resumed.")));
                    }
                    if let Some(delay) = error.retry_delay(attempt) {
                        observer.on_tool_progress(
                            "transport",
                            &format!("retry {attempt}/{}", crate::transport::MAX_REQUEST_ATTEMPTS - 1),
                            started.elapsed().as_millis(),
                            &error.to_string(),
                        );
                        if sleep_cancellable(delay, &self.cancel) {
                            self.cancel.store(false, Ordering::Relaxed);
                            return Err(RequestFailure::Other(self.cancel_paused(run, cp.round, observer).map_err(RequestFailure::Other)?));
                        }
                    } else {
                        let _ = manage::sync_session_meta(self.journal.dir(), &self.journal.events);
                        return Err(RequestFailure::Other(format!("{error}. The run can be resumed.")));
                    }
                }
            }
        }
        unreachable!()
    }

    /// A run that reads and re-reads without ever mutating the workspace can
    /// loop indefinitely. The tool guard only sees failed calls, so add a
    /// model-visible checkpoint: after a stretch of read-only rounds, tell the
    /// model it already has enough evidence to answer or to name the blocker.
    fn progress_nudge(&mut self, cp: &mut Checkpoint, run: usize) -> Result<(), String> {
        if !self.jobs.is_empty() { return Ok(()); }
        // The configured threshold pauses a loop; `0` disables that pause. The
        // convergence nudge is not a pause, so it keeps a fixed 20-round cadence
        // even when loop_guard_threshold is 0 (the default global config here).
        let threshold = if self.limits.loop_guard_threshold == 0 {
            20
        } else {
            self.limits.loop_guard_threshold.max(2).saturating_mul(2)
        };
        let epoch_base = cp.last_handoff_round;
        let mut cur_round = epoch_base;
        let mut last_progress = epoch_base;
        let mut last_nudge = Option::<usize>::None;
        let mut calls_since_progress = 0usize;
        let mut calls_since_nudge = 0usize;
        for event in self.journal.events.iter().filter(|e| e.run == run && e.seq > cp.epoch_start_event) {
            match event.kind.as_str() {
                "model_response" => {
                    if let Some(r) = event.data["round"].as_u64() { cur_round = r as usize; }
                }
                "tool_attempt" => {
                    calls_since_progress = calls_since_progress.saturating_add(1);
                    if last_nudge.is_some() {
                        calls_since_nudge = calls_since_nudge.saturating_add(1);
                    }
                }
                "progress_nudge" => {
                    if let Some(r) = event.data["round"].as_u64() {
                        if last_nudge.is_none_or(|prev| (r as usize) >= prev) {
                            last_nudge = Some(r as usize);
                            calls_since_nudge = 0;
                        }
                    }
                }
                "edit_receipt" | "changeset_receipt" if event.data["status"] == "ok" => {
                    last_progress = last_progress.max(cur_round);
                    calls_since_progress = 0;
                    last_nudge = None;
                    calls_since_nudge = 0;
                }
                "rollback_receipt" if event.data["status"] == "ok" && event.data["dry_run"] != true => {
                    last_progress = last_progress.max(cur_round);
                    calls_since_progress = 0;
                    last_nudge = None;
                    calls_since_nudge = 0;
                }
                "validation_receipt" if event.data["passed"] == true => {
                    last_progress = last_progress.max(cur_round);
                    calls_since_progress = 0;
                    last_nudge = None;
                    calls_since_nudge = 0;
                }
                "exec_receipt" if event.data["changed"].as_array().is_some_and(|a| !a.is_empty()) => {
                    last_progress = last_progress.max(cur_round);
                    calls_since_progress = 0;
                    last_nudge = None;
                    calls_since_nudge = 0;
                }
                _ => {}
            }
        }
        let no_progress = cp.round.saturating_sub(last_progress);
        let first_call_budget = threshold.saturating_mul(3) / 2;
        let repeat_rounds = (threshold / 2).max(4);
        let repeat_calls = threshold.max(6);
        let due = match last_nudge {
            None => no_progress >= threshold || calls_since_progress >= first_call_budget,
            Some(prev) => {
                cp.round > prev
                    && (cp.round >= prev.saturating_add(repeat_rounds) || calls_since_nudge >= repeat_calls)
            }
        };
        if !due { return Ok(()); }
        let span = if calls_since_progress > no_progress {
            format!("{no_progress} rounds ({calls_since_progress} tool calls)")
        } else {
            format!("{no_progress} rounds")
        };
        let text = if last_nudge.is_some() {
            format!(
                "Progress check: {span} have passed without a workspace change. STOP calling exploratory or read-only tools immediately. Do not make another read, search, or probe call—summarize your confirmed findings, hypotheses, and the exact blocker right now, and ask the user how to proceed."
            )
        } else {
            format!(
                "Progress check: {span} have passed without a workspace change. You already have the evidence gathered above. If the task is an assessment, code review, or inspection, write the final answer now. Otherwise name the exact blocker and the next concrete action instead of gathering more of the same evidence."
            )
        };
        self.journal.append(run, "progress_nudge", json!({
            "round": cp.round,
            "no_progress_rounds": no_progress,
            "no_progress_calls": calls_since_progress,
            "text": text,
        }))?;
        cp.input.push(json!({"role":"user","content":text}));
        Ok(())
    }

    fn collect_steering(&mut self, cp: &mut Checkpoint, poll: &mut dyn FnMut() -> Option<SteeringInput>) -> Result<(), String> {
        let inbox = self.inbox.clone();
        let state = inbox.lock()?;
        self.claim_inbox_steering(cp, &state, false)?;
        drop(state);
        self.collect_offered_steering(cp, poll)
    }

    fn claim_inbox_steering(&mut self, cp: &mut Checkpoint, inbox: &inbox::State, include_unsteered: bool) -> Result<(), String> {
        for entry in &inbox.entries {
            let belongs = entry.steer_run == Some(cp.run) || (include_unsteered && entry.steer_run.is_none());
            if !belongs || cp.claimed_inputs.contains(&entry.id) { continue; }
            let data = json!({"text":entry.text,"received_ms":entry.received_ms,"after_round":cp.round,"inbox_id":entry.id});
            let event = self.journal.append(cp.run, "steer", data.clone())?;
            cp.claim_input(&data)?;
            cp.queued_steering.push((event, data["text"].clone()));
        }
        Ok(())
    }

    fn collect_offered_steering(&mut self, cp: &mut Checkpoint, poll: &mut dyn FnMut() -> Option<SteeringInput>) -> Result<(), String> {
        while let Some(input) = poll() {
            let data = json!({"text":input.text,"received_ms":input.received_ms,"after_round":cp.round});
            let event = self.journal.append(cp.run, "steer", data.clone())?;
            cp.queued_steering.push((event, data["text"].clone()));
        }
        Ok(())
    }

    fn checkpoint(&self) -> Result<Checkpoint, String> {
        let mut cp = Checkpoint::default();
        // Notices that are still waiting for a safe place in `cp.input`. Appending a user
        // message while a `function_call` awaits its `function_call_output` would interleave
        // the pair, which the Responses API rejects.
        let mut rollback_notices: Vec<String> = Vec::new();
        for event in &self.journal.events {
            match event.kind.as_str() {
                "user" => self.apply_user(&mut cp, event.run, event.seq, &event.data)?,
                "steer" => { cp.claim_input(&event.data)?; cp.queued_steering.push((event.seq, event.data["text"].clone())); }
                "model_request" => {
                    cp.guard_pause = None;
                    cp.attach_steering();
                    // Positions are diagnostics of the original send, not an invariant replay
                    // can re-derive: the projection changes (reasoning items are dropped) and
                    // shifts every index, while attach_steering still appends at the end.
                    if !cp.attached_steering.is_empty() && event.data["steer_events"] != json!(cp.steer_events()) {
                        return Err("Model request does not match the recorded corrections".to_owned());
                    }
                }
                "model_response" => {
                    let output = self.journal.load_json(&event.data["output"])?;
                    let items = output.as_array().ok_or("Stored response has no output array")?;
                    cp.round = event.data["round"].as_u64().ok_or("Response has no round")? as usize;
                    cp.pending = calls_from(items, event.run, cp.round)?;
                    cp.input.extend(items.iter().filter(|item| should_replay_output_item(item)).cloned());
                    if let Some(continuation) = cp.partial_continue.take() {
                        cp.input.push(json!({"role":"user","content":continuation}));
                    }
                    cp.final_text = event.data["final_text"].as_str().map(str::to_owned);
                    if let Some(tokens) = event.data["usage"]["input_tokens"].as_u64() { cp.last_input_tokens = tokens; }
                    cp.attached_steering.clear();
                }
                "model_partial" => {
                    cp.partial_continue = event.data["continue_message"].as_str().map(str::to_owned);
                }
                "progress_nudge" | "job_nudge" => {
                    if let Some(text) = event.data["text"].as_str() {
                        cp.input.push(json!({"role":"user","content":text}));
                    }
                }
                "handoff" => {
                    if !cp.pending.is_empty() { return Err("Handoff recorded with tool calls still pending".to_owned()); }
                    let seed = self.journal.load_json(&event.data["seed_input"])?;
                    let items = seed.as_array().ok_or("Handoff seed has no input array")?;
                    let bytes: usize = items.iter().filter_map(|i| i["content"].as_str()).map(str::len).sum();
                    if event.data["seed_bytes"].as_u64() != Some(bytes as u64) {
                        return Err("Handoff seed length does not match the recorded size".to_owned());
                    }
                    cp.input = items.clone();
                    cp.queued_steering.clear();
                    cp.attached_steering.clear();
                    cp.guard_pause = None;
                    cp.epoch = event.data["epoch"].as_u64().ok_or("Handoff has no epoch")? as usize;
                    cp.handoff_count += 1;
                    cp.last_handoff_round = cp.round;
                    cp.last_input_tokens = 0;
                    cp.reset_epoch_accounting(event.seq);
                }
                "tool_result" | "tool_skipped" | "tool_reconciled" => {
                    let idx = cp.pending.iter().position(|c| event.data["operation"] == c.operation).ok_or("Receipt has no matching pending operation")?;
                    let call = cp.pending.remove(idx).ok_or("Receipt has no pending tool")?;
                    let value = self.journal.load_json(event.data.get("model_output").unwrap_or(&event.data["output"]))?;
                    cp.push_tool_output(function_output(&call, &value));
                    if event.data["guard"]["state"] == "pause" { cp.guard_pause = Some(event.data["guard"].clone()); }
                    handoff::account_event(&mut cp, &self.journal, event);
                }
                "rollback_receipt" => {
                    // The user's `r` key restores the disk out-of-band, so nothing else in the
                    // transcript would tell the model that everything after the target event is
                    // now obsolete. The model's own `rollback` call needs no notice: its result
                    // reaches `cp.input` as the matching tool output.
                    if let Some(notice) = self.user_rollback_notice(event) {
                        rollback_notices.push(notice);
                    }
                    handoff::account_event(&mut cp, &self.journal, event);
                }
                _ => {
                    handoff::account_event(&mut cp, &self.journal, event);
                }
            }
            if cp.pending.is_empty() && !rollback_notices.is_empty() {
                for notice in rollback_notices.drain(..) {
                    cp.input.push(json!({"role":"user","content":notice}));
                }
            }
        }
        cp.accounted_events = self.journal.events.len();
        Ok(cp)
    }

    /// Recognizes a rollback the user triggered outside the tool loop.
    ///
    /// `initiated_by` is the authoritative marker written by the TUI's signal path. Logs from
    /// before that marker existed fall back to the operation label the signal path alone can
    /// produce (`<run>.0.rb<target>`), and any receipt the model's own `rollback` call produced
    /// is excluded by the tool result recorded for the same operation.
    fn is_user_rollback(&self, event: &Event) -> bool {
        if event.data["status"] != "ok" || event.data["dry_run"] == true {
            return false;
        }
        let operation = event.data["operation"].as_str().unwrap_or("");
        let answered_by_tool = self.journal.events.iter().any(|other| {
            matches!(
                other.kind.as_str(),
                "tool_result" | "tool_skipped" | "tool_reconciled"
            ) && other.data["operation"].as_str().is_some_and(|op| op == operation)
        });
        if answered_by_tool {
            return false;
        }
        match event.data["initiated_by"].as_str() {
            Some("user") => true,
            Some(_) => false,
            None => operation.contains(".0.rb"),
        }
    }

    /// Builds the checkpoint notice that tells the model about a manual rollback, or `None`
    /// when the receipt was not the user's own action.
    fn user_rollback_notice(&self, event: &Event) -> Option<String> {
        if !self.is_user_rollback(event) {
            return None;
        }
        let checkpoint_event = event.data["checkpoint_event"].as_u64()? as usize;
        let revision = event.data["target"].as_str().unwrap_or("");
        let revision_short = &revision[..revision.len().min(12)];
        let mut paths: Vec<&str> = event
            .data["paths"]
            .as_array()
            .map(|paths| paths.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let extra = paths.len().saturating_sub(8);
        paths.truncate(8);
        let paths_summary = if paths.is_empty() {
            "no tracked file differed from the checkpoint".to_owned()
        } else if extra == 0 {
            paths.join(", ")
        } else {
            format!("{}, ... (+{extra} more)", paths.join(", "))
        };
        let target = self.rollback_target_summary(checkpoint_event);
        let notice = format!(
            "[Timeline Rollback Notice] The user manually rolled back the workspace to event #{checkpoint_event} (current workspace revision: {revision_short}).\n\
             Restored/removed files: {paths_summary}.\n\
             All file changes and conclusions produced AFTER event #{checkpoint_event} are now reverted/obsolete. Treat event #{checkpoint_event} as the active baseline; re-read any affected file before editing, and answer the user's next message in the context of event #{checkpoint_event}.\n\
             Target event #{checkpoint_event}: {target}"
        );
        // The notice is one user turn inside a bounded context, so it must not grow with the
        // number of reverted paths.
        let (clipped, _) = crate::budget::truncate_utf8_bytes(&notice, 1200);
        Some(clipped.to_owned())
    }

    /// One-line description of the event a rollback landed on, so the model knows exactly which
    /// step the user is talking about when the next prompt is "why did that fail?".
    fn rollback_target_summary(&self, seq: usize) -> String {
        let Some(event) = self.journal.events.iter().find(|e| e.seq == seq) else {
            return "not recorded in this session".to_owned();
        };
        let summary = match event.kind.as_str() {
            "user" => {
                let text = event.data["text"].as_str().unwrap_or("");
                let first = text.lines().find(|line| !line.trim().is_empty()).unwrap_or("");
                format!("user prompt {:?}", first.trim())
            }
            "exec_receipt" => {
                let exit = event
                    .data["exit_code"]
                    .as_i64()
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "timeout".to_owned());
                format!(
                    "exec `{}` exit={exit}",
                    self.exec_operation_label(event.data["operation"].as_str().unwrap_or(""))
                )
            }
            "edit_receipt" => format!(
                "edit of {}",
                event.data["source"]["path"].as_str().unwrap_or("a file")
            ),
            "changeset_receipt" => format!(
                "changeset over {} file(s)",
                event.data["files"].as_array().map_or(0, |files| files.len())
            ),
            "validation_receipt" => format!(
                "validate {} {}",
                event.data["check"].as_str().unwrap_or("check"),
                if event.data["passed"] == true { "PASS" } else { "FAIL" }
            ),
            "rollback_receipt" => format!(
                "an earlier rollback to #{}",
                event.data["checkpoint_event"].as_u64().unwrap_or(0)
            ),
            "handoff" => "a handoff checkpoint".to_owned(),
            other => other.to_owned(),
        };
        let (clipped, _) = crate::budget::truncate_utf8_bytes(&summary, 160);
        clipped.to_owned()
    }

    /// Command text recorded for an `exec` operation, from the intent or the model's arguments.
    fn exec_operation_label(&self, operation: &str) -> String {
        for event in &self.journal.events {
            if operation.is_empty() || event.data["operation"].as_str() != Some(operation) {
                continue;
            }
            let raw = if event.kind == "exec_intent" {
                event.data["command"].as_str().map(str::to_owned)
            } else if event.kind == "tool_attempt" && event.data["name"] == "exec" {
                event.data["arguments"]
                    .as_str()
                    .and_then(|hash| self.journal.get(hash).ok())
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                    .and_then(|args| args["command"].as_str().map(str::to_owned))
            } else {
                None
            };
            if let Some(raw) = raw {
                let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
                let (head, _) = crate::budget::truncate_utf8_bytes(&collapsed, 60);
                return head.to_owned();
            }
        }
        "exec".to_owned()
    }

    fn apply_user(&self, cp: &mut Checkpoint, run: usize, event_seq: usize, data: &Value) -> Result<(), String> {
        cp.claim_input(data)?;
        if data["continuation"]["carry_steering"] != true { cp.attached_steering.clear(); }
        let mut stripped_images = false;
        if let Some(link) = data.get("continuation") {
            let output = self.journal.load_json(&link["outputs"])?;
            let outputs = output.as_array().ok_or("Continuation has no output array")?;
            if link["run"] != cp.run || cp.final_text.is_some() || outputs.len() != cp.pending.len()
                || outputs.iter().zip(&cp.pending).any(|(o, c)| o["type"] != "function_call_output" || o["call_id"] != c.call_id)
            {
                return Err("Continuation does not match the prior pending calls.".to_owned());
            }
            for item in outputs {
                cp.push_tool_output(item.clone());
            }
            cp.attach_steering();
        } else {
            stripped_images = cp.downgrade_historical_images();
        }
        cp.run = run;
        cp.round = 0;
        cp.epoch = 0;
        cp.handoff_count = 0;
        cp.last_handoff_round = 0;
        if cp.input.is_empty() || stripped_images {
            cp.last_input_tokens = 0;
        }
        cp.reset_epoch_accounting(event_seq);
        cp.profile = data["profile"].clone();
        cp.final_text = None;
        cp.guard_pause = None;
        cp.partial_continue = None;
        cp.pending.clear();
        cp.input.push(json!({"role":"user","content":data["text"]}));
        Ok(())
    }

    fn continuation(&self, cp: &Checkpoint, profile: &Value, correction: Option<&str>) -> Result<Value, String> {
        if cp.run == 0 || cp.final_text.is_some() { return Err("No unfinished run to continue.".to_owned()); }
        let outputs: Vec<Value> = cp.pending.iter().map(|c| function_output(c, &compact::present(&c.name, &self.observe_pending(c), None))).collect();
        let outputs = self.journal.store_json(&json!(outputs))?;
        let user_cancelled = self
            .journal
            .events
            .iter()
            .rev()
            .find(|e| e.run == cp.run && e.kind == "paused")
            .is_some_and(|e| e.data["reason"] == "USER_CANCELLED");
        let text = match (user_cancelled, correction) {
            (true, Some(correction)) => format!(
                "Run {} was cancelled by the user (pending calls from that run were reconciled above). Respond directly to the user's message below: if they are asking a question, checking status, or telling you to stop or pivot, answer concisely right now without resuming the cancelled task or running new inspections unless explicitly asked.\n\nUser message:\n{}",
                cp.run, correction
            ),
            (_, correction) => {
                let mut text = format!(
                    "Continue the unfinished task from run {} under the current configuration. Pending calls from that run were reconciled from the journal and current workspace. Use the recorded outcomes and inspect the current workspace before deciding what work remains.",
                    cp.run
                );
                if let Some(correction) = correction {
                    text.push_str("\n\nUser correction to the original task:\n");
                    text.push_str(correction);
                }
                text
            }
        };
        Ok(json!({
            "text": text, "profile": profile,
            "continuation": {"run":cp.run,"round":cp.round,"outputs":outputs,"correction":correction,"carry_steering":true}
        }))
    }

    fn observe_pending(&self, call: &Call) -> Value {
        for event in self.journal.events.iter().rev().filter(|e| e.data["operation"] == call.operation) {
            match event.kind.as_str() {
                "edit_receipt" | "changeset_receipt" | "validation_receipt" | "exec_receipt" | "rollback_receipt" => return event.data.clone(),
                "edit_intent" => {
                    let path = event.data["path"].as_str().unwrap_or("");
                    let current = tools::workspace_revision(&self.ctx, path);
                    let disposition = match current.as_ref() {
                        Some(obs) if obs == &event.data["after"] => "observed_target",
                        Some(obs) if obs == &event.data["before"] => "observed_original",
                        Some(_) => "observed_different_version",
                        None => "current_version_unavailable",
                    };
                    return json!({"status":"error","code":"CONTINUATION_OBSERVATION","outcome":disposition,
                        "intent_event":event.seq,"operation":call.operation,"path":path,
                        "expected_revision":event.data["before"],"planned_revision":event.data["after"],
                        "current_revision":current,"reason":"Inspect the live file before deciding on another edit."});
                }
                "validation_intent" => return json!({"status":"error","code":"VALIDATION_INTERRUPTED",
                    "intent_event":event.seq,"operation":call.operation,"reason":"The original check has no completed receipt."}),
                "rollback_intent" => return json!({"status":"error","code":"ROLLBACK_INTERRUPTED",
                    "intent_event":event.seq,"operation":call.operation,"reason":"Rollback has no completed receipt. Inspect the live files."}),
                _ => {}
            }
        }
        json!({"status":"error","code":"CALL_SUPERSEDED","operation":call.operation,
            "reason":"The pending call was superseded at the start of the linked continuation."})
    }

    fn close_pending_call(&mut self, run: usize, round: usize, call: &Call, observer: &mut dyn RunObserver, guarded: bool) -> Result<Value, String> {
        let attempt = self.journal.events.iter().rev().find(|e| e.kind == "tool_attempt" && e.data["operation"] == call.operation).map(|e| e.seq);
        let (kind, result) = if attempt.is_some() {
            let mut value = self.observe_pending(call);
            if value["code"] == "CALL_SUPERSEDED" {
                value["code"] = json!("STEER_UNCONFIRMED");
                value["reason"] = json!("The user redirected the run. This earlier attempt has no recorded outcome.");
            }
            ("tool_reconciled", value)
        } else if guarded {
            ("tool_skipped", json!({"status":"skipped","code":"LOOP_GUARD_PAUSED","reason":"The loop guard stopped this call before it started."}))
        } else {
            ("tool_skipped", json!({"status":"skipped","code":"SUPERSEDED_BY_STEER","reason":"The user redirected the run before this call started. Check the latest user message."}))
        };
        let (args, output) = (self.journal.put(call.raw_args.as_bytes())?, self.journal.store_json(&result)?);
        let presented = compact::present(&call.name, &result, None);
        let seq = self.journal.append(run, kind, json!({
            "operation": call.operation, "attempt": attempt, "round": round, "call_id": call.call_id,
            "name": call.name, "arguments": args, "output": output,
            "model_output": self.journal.store_json(&presented)?, "status": result["status"], "code": result["code"],
        }))?;
        observer.on_tool_call(&tool_trace(call, round, &result, 0, seq, None, false));
        Ok(function_output(call, &presented))
    }

    fn parallel_prefix_len(&self, pending: &VecDeque<Call>) -> usize {
        let mut count = 0;
        let mut has_validate = false;
        for call in pending {
            if call.name == "validate" {
                let parsed = serde_json::from_str::<Value>(&call.raw_args).ok();
                if parsed.as_ref().and_then(|v| compact::resolve_check_name(&self.options.commands, v)).is_some() {
                    has_validate = true;
                    count += 1;
                    continue;
                }
                break;
            }
            if call.name == "exec" && !has_validate {
                let parsed = serde_json::from_str::<Value>(&call.raw_args).ok();
                if parsed.as_ref().is_some_and(|args| {
                    exec::prepare_parallel(&self.ctx, args, &self.limits).ok().flatten().is_some()
                }) {
                    count += 1;
                    continue;
                }
                break;
            }
            if call.name == "read" {
                let parsed = serde_json::from_str::<Value>(&call.raw_args).ok();
                if parsed.as_ref().is_some_and(|v| v["history"] != true) {
                    count += 1;
                    continue;
                }
                break;
            }
            break;
        }
        if count >= 2 { count } else { 0 }
    }

    fn execute_parallel_batch(
        &mut self, run: usize, round: usize, batch: &[Call], cp: &mut Checkpoint,
        observer: &mut dyn RunObserver, poll_steering: &mut dyn FnMut() -> Option<SteeringInput>,
    ) -> Result<Option<Value>, String> {
        enum PreparedSlot {
            Validate(Box<Result<validation::PreparedValidation, Value>>),
            Exec(exec::ParallelExec),
            Serial,
        }
        enum ExecutedSlot {
            Validate(Box<Result<Result<validation::ExecutedValidation, Value>, String>>),
            Exec { outcome: Result<runner::RunOutcome, String>, is_search: bool, family: output::ToolFamily },
            Serial,
        }
        let mut prepared: Vec<PreparedSlot> = Vec::with_capacity(batch.len());
        for call in batch {
            if call.name == "validate" {
                let args: Value = serde_json::from_str(&call.raw_args).map_err(|e| e.to_string())?;
                let check = compact::resolve_check_name(&self.options.commands, &args).ok_or("Missing check")?.to_owned();
                prepared.push(PreparedSlot::Validate(Box::new(validation::prepare_detached(&self.ctx, &self.journal, &call.operation, &self.options.commands, &check)?)));
            } else if call.name == "exec" {
                match serde_json::from_str::<Value>(&call.raw_args).ok()
                    .and_then(|args| exec::prepare_parallel(&self.ctx, &args, &self.limits).ok().flatten())
                {
                    Some(prep) => prepared.push(PreparedSlot::Exec(prep)),
                    None => prepared.push(PreparedSlot::Serial),
                }
            } else {
                prepared.push(PreparedSlot::Serial);
            }
        }
        for (call, slot) in batch.iter().zip(prepared.iter()) {
            if !matches!(slot, PreparedSlot::Serial) {
                observer.on_tool_start(&call.operation, &call.name, &call.raw_args);
            }
        }
        let ctx = &self.ctx;
        let limits = &self.limits;
        let cancel = self.cancel.as_ref();
        for slot in &prepared {
            if let PreparedSlot::Exec(prep) = slot {
                observer.on_tool_progress("exec", &prep.label, 0, "");
            }
        }
        let executed: Vec<ExecutedSlot> = std::thread::scope(|scope| {
            enum Handle<'a> {
                Validate(std::thread::ScopedJoinHandle<'a, Result<Result<validation::ExecutedValidation, Value>, String>>),
                Exec { handle: std::thread::ScopedJoinHandle<'a, Result<runner::RunOutcome, String>>, is_search: bool, family: output::ToolFamily },
                Serial,
            }
            let handles: Vec<Handle<'_>> = prepared.into_iter().map(|slot| match slot {
                PreparedSlot::Validate(boxed) => match *boxed {
                    Ok(prep) => Handle::Validate(scope.spawn(move || validation::execute_prepared(prep).map(Ok))),
                    Err(early) => Handle::Validate(scope.spawn(move || Ok(Err(early)))),
                },
                PreparedSlot::Exec(prep) => {
                    let (is_search, family) = (prep.is_search, prep.family);
                    Handle::Exec {
                        handle: scope.spawn(move || exec::run_parallel(ctx, &prep, limits, Some(cancel))),
                        is_search, family,
                    }
                }
                PreparedSlot::Serial => Handle::Serial,
            }).collect();
            handles.into_iter().map(|h| match h {
                Handle::Validate(t) => ExecutedSlot::Validate(Box::new(t.join().unwrap_or_else(|_| Err("Validation worker panicked".to_owned())))),
                Handle::Exec { handle, is_search, family } => ExecutedSlot::Exec {
                    outcome: handle.join().unwrap_or_else(|_| Err("Parallel exec worker panicked".to_owned())),
                    is_search, family,
                },
                Handle::Serial => ExecutedSlot::Serial,
            }).collect()
        });

        let mut new_pause = None;
        for (call, slot) in batch.iter().zip(executed) {
            self.collect_steering(cp, poll_steering)?;
            let guarded = cp.guard_pause.is_some() || new_pause.is_some();
            if !cp.queued_steering.is_empty() || guarded {
                let out = self.close_pending_call(run, round, call, observer, guarded)?;
                cp.push_tool_output(out);
                continue;
            }
            let (out, pause) = match slot {
                ExecutedSlot::Serial => self.execute(run, round, call, observer)?,
                ExecutedSlot::Validate(outcome) => {
                    let args: Value = serde_json::from_str(&call.raw_args).map_err(|e| e.to_string())?;
                    let input = self.journal.put(call.raw_args.as_bytes())?;
                    let attempt = self.journal.append(run, "tool_attempt", json!({
                        "operation":call.operation,"round":round,"call_id":call.call_id,"name":call.name,"arguments":input
                    }))?;
                    let (result, elapsed) = match (*outcome)? {
                        Ok(done) => validation::finalize_executed(&self.ctx, &mut self.journal, run, done, true)?,
                        Err(early) => (early, 0),
                    };
                    self.record_tool_result(run, round, call, attempt, Some(&args), result, elapsed, observer)?
                }
                ExecutedSlot::Exec { outcome, is_search, family } => match outcome {
                    Ok(outcome) => {
                        let elapsed = outcome.elapsed_ms;
                        let args = serde_json::from_str::<Value>(&call.raw_args).ok();
                        let input = self.journal.put(call.raw_args.as_bytes())?;
                        let attempt = self.journal.append(run, "tool_attempt", json!({
                            "operation":call.operation,"round":round,"call_id":call.call_id,"name":call.name,"arguments":input
                        }))?;
                        let receipt = exec::finish(
                            &mut self.journal, run, &call.operation, outcome, "", "", true,
                            is_search, family,
                        )?;
                        self.record_tool_result(run, round, call, attempt, args.as_ref(), receipt, elapsed, observer)?
                    }
                    Err(_) => self.execute(run, round, call, observer)?,
                },
            };
            if pause.is_some() { new_pause = pause; }
            cp.push_tool_output(out);
        }
        Ok(new_pause)
    }

    fn execute(&mut self, run: usize, round: usize, call: &Call, observer: &mut dyn RunObserver) -> Result<(Value, Option<Value>), String> {
        let args: Result<Value, _> = serde_json::from_str(&call.raw_args);
        let action_args = args.as_ref().ok();
        observer.on_tool_start(&call.operation, &call.name, &call.raw_args);
        let input = self.journal.put(call.raw_args.as_bytes())?;
        let attempt = self.journal.append(run, "tool_attempt", json!({
            "operation":call.operation,"round":round,"call_id":call.call_id,"name":call.name,"arguments":input
        }))?;
        let started = Instant::now();
        let result = match (call.name.as_str(), args.as_ref()) {
            (_, Err(err)) => json!({"status":"error","code":"INVALID_ARGUMENT","reason":err.to_string()}),
            ("read", Ok(args)) => compact::read(&self.ctx, &mut self.journal, run, args)?,
            ("exec", Ok(args)) if args["background"] == true => self.start_background(run, &call.operation, args)?,
            ("exec", Ok(args)) => exec::run(&self.ctx, &mut self.journal, run, &call.operation, args, observer, Some(self.cancel.as_ref()), &self.limits)?,
            ("job", Ok(args)) => self.handle_job(run, args)?,
            ("rollback", Ok(args)) => {
                // Only the TUI's own signal path may claim a user-triggered rollback: the
                // checkpoint injects a notice for those, and the model must not be able to
                // talk itself into that branch by passing the marker in its arguments.
                let mut args = args.clone();
                if args.is_object() {
                    args["initiated_by"] = json!("model");
                }
                rollback::run(&self.ctx, &mut self.journal, run, &call.operation, &args)?
            }
            ("edit" | "write", Ok(args)) => compact::modify(&self.ctx, &mut self.journal, run, &call.operation, &call.name, args)?,
            ("validate", Ok(args)) => compact::validate(&self.ctx, &mut self.journal, run, &call.operation, &self.options.commands, args)?,
            ("skill", Ok(args)) if !self.skills.is_empty() => self.execute_skill(run, &call.operation, args)?,
            (name, Ok(args)) if self.mcp.has_tool(name) => self.execute_mcp(run, &call.operation, name, args)?,
            _ => json!({"status":"error","code":"UNKNOWN_TOOL","reason":"Use an available tool."}),
        };
        self.record_tool_result(run, round, call, attempt, action_args, result, started.elapsed().as_millis(), observer)
    }

    fn start_background(&mut self, run: usize, operation: &str, args: &Value) -> Result<Value, String> {
        let prepared = match exec::prepare_background(&self.ctx, args, &self.limits) {
            Ok(prepared) => prepared,
            Err(value) => return Ok(value),
        };
        // Snapshot before the child starts: the pre-execution revision must not
        // contain writes the process makes, and a snapshot error must not leave
        // a running process behind.
        let before_workspace_revision = if prepared.read_only { String::new() } else { validation::save_workspace_best_effort(&self.ctx, &self.journal)? };
        let job = match exec::spawn_background(&self.ctx, &prepared, &self.limits) {
            Ok(job) => job,
            Err(value) => return Ok(value),
        };
        // Only a process that is still running can contend for `target/`: a
        // cargo job that exited but was never polled must not keep the hint
        // alive for the next job.
        let mut running: Vec<(String, output::ToolFamily)> = Vec::new();
        for entry in self.jobs.values_mut() {
            if !entry.poll_if_needed()? {
                running.push((entry.label.clone(), entry.family));
            }
        }
        let hints = prepared.start_hints(&running);
        let exec::PreparedBackground { timeout, label, read_only, is_search, family, .. } = prepared;
        self.next_job += 1;
        let id = format!("b{}", self.next_job);
        self.jobs.insert(id.clone(), JobEntry {
            id: id.clone(), operation: operation.to_owned(), label: label.clone(), job,
            timeout_secs: timeout, before_workspace_revision, read_only, is_search, family, run,
            finished: None,
        });
        self.journal.append(run, "job_started", json!({
            "job_id": id, "operation": operation, "label": label,
            "timeout_seconds": timeout, "read_only": read_only,
        }))?;
        let mut content = format!(
            "Started background job {id}: {label}\nKeep working on independent steps; when this result is required, call job(action=\"wait\", id=\"{id}\", timeout_seconds={}) once instead of polling in a loop. A long job keeps running between turns.",
            timeout.min(120)
        );
        for hint in hints {
            content.push('\n');
            content.push_str(&hint);
        }
        Ok(json!({
            "status": "ok", "code": "JOB_STARTED", "job_id": id, "timeout_seconds": timeout,
            "content": content,
        }))
    }

    fn handle_job(&mut self, run: usize, args: &Value) -> Result<Value, String> {
        let action = args["action"].as_str().unwrap_or("");
        if !matches!(action, "list" | "poll" | "wait" | "kill") {
            return Ok(json!({"status":"error","code":"INVALID_ARGUMENT","reason":"Use action=\"poll\", \"wait\", \"kill\", or \"list\"."}));
        }
        if action == "list" {
            if self.jobs.is_empty() { return Ok(json!({"status":"ok","content":"No background jobs are running."})); }
            let mut lines = Vec::with_capacity(self.jobs.len());
            for entry in self.jobs.values_mut() {
                let (id, label, timeout) = (entry.id.clone(), entry.label.clone(), entry.timeout_secs);
                if entry.poll_if_needed()? {
                    lines.push(format!("- {id}: {label} (finished, uncollected — call job(action=\"poll\", id=\"{id}\") to read the receipt)"));
                } else {
                    lines.push(format!("- {id}: {label} ({} ms of {timeout}s)", entry.job.elapsed_ms()));
                }
            }
            return Ok(json!({"status":"ok","content":format!("Background jobs:\n{}", lines.join("\n"))}));
        }
        let Some(id) = args["id"].as_str().filter(|id| !id.is_empty()) else {
            return Ok(json!({"status":"error","code":"INVALID_ARGUMENT","reason":"Supply the job id from background exec."}));
        };
        if action == "kill" {
            let outcome = match self.jobs.get_mut(id) {
                Some(entry) => entry.finish_or_kill()?,
                None => return Ok(self.lost_job(run, id)),
            };
            return self.finalize_job(run, id, outcome);
        }
        let wait_secs = args["timeout_seconds"].as_u64().unwrap_or(30).clamp(1, compact::JOB_WAIT_MAX_SECONDS);
        let deadline = Instant::now() + Duration::from_secs(wait_secs);
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                let outcome = match self.jobs.get_mut(id) {
                    Some(entry) => entry.finish_or_kill()?,
                    None => return Ok(self.lost_job(run, id)),
                };
                return self.finalize_job(run, id, outcome);
            }
            let mut finished = None;
            let mut running = None;
            {
                let Some(entry) = self.jobs.get_mut(id) else { return Ok(self.lost_job(run, id)); };
                // Collect first, then judge the deadline: a job that exited on
                // its own is a normal result even if it was only polled after
                // its timeout, and terminating it would rewrite a real exit
                // code as EXEC_TIMEOUT.
                let outcome = match entry.take_outcome()? {
                    Some(outcome) => Some(outcome),
                    None if entry.job.elapsed_ms() / 1000 >= entry.timeout_secs as u128 => {
                        Some(entry.job.timeout_and_collect()?)
                    }
                    None => None,
                };
                match outcome {
                    Some(outcome) => finished = Some(outcome),
                    None => {
                        let preview = entry.job.preview();
                        running = Some(json!({
                            "status": "ok", "code": "JOB_RUNNING", "job_id": id,
                            "elapsed_ms": entry.job.elapsed_ms(), "timeout_seconds": entry.timeout_secs,
                            "content": format!(
                                "Job {id} is still running ({} ms of {}s). Latest output: {}",
                                entry.job.elapsed_ms(), entry.timeout_secs,
                                if preview.is_empty() { "(none yet)" } else { preview.as_str() }
                            ),
                        }));
                    }
                }
            }
            if let Some(outcome) = finished { return self.finalize_job(run, id, outcome); }
            if action != "wait" { return Ok(running.unwrap_or_else(|| json!({"status":"ok","code":"JOB_RUNNING","job_id":id}))); }
            if Instant::now() >= deadline {
                return Ok(running.unwrap_or_else(|| json!({"status":"ok","code":"JOB_RUNNING","job_id":id})));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Splits unread jobs into running and finished-but-uncollected, so the
    /// nudge and the `start` contention hint describe the real state.
    fn job_state_lists(&mut self) -> Result<(Vec<String>, Vec<String>), String> {
        let mut running = Vec::new();
        let mut finished = Vec::new();
        for entry in self.jobs.values_mut() {
            let id = entry.id.clone();
            if entry.poll_if_needed()? {
                finished.push(id);
            } else {
                running.push(id);
            }
        }
        Ok((running, finished))
    }

    fn finalize_job(&mut self, run: usize, id: &str, outcome: runner::RunOutcome) -> Result<Value, String> {
        let Some(entry) = self.jobs.remove(id) else { return Ok(self.lost_job(run, id)); };
        let after_workspace_revision = if entry.read_only { String::new() } else { validation::save_workspace_best_effort(&self.ctx, &self.journal)? };
        let receipt = exec::finish(
            &mut self.journal, entry.run, &entry.operation, outcome,
            &entry.before_workspace_revision, &after_workspace_revision,
            entry.read_only, entry.is_search, entry.family,
        )?;
        self.journal.append(entry.run, "job_finished", json!({
            "job_id": id, "operation": entry.operation,
            "status": receipt["status"], "exit_code": receipt["exit_code"],
            "timed_out": receipt["timed_out"],
        }))?;
        Ok(receipt)
    }

    fn lost_job(&self, run: usize, id: &str) -> Value {
        let mut started = false;
        let mut finished = None;
        for event in &self.journal.events {
            if event.data["job_id"] != id { continue; }
            match event.kind.as_str() {
                "job_started" => started = true,
                "job_finished" => finished = Some(event),
                _ => {}
            }
        }
        if let Some(done) = finished {
            let operation = done.data["operation"].as_str().unwrap_or_default();
            let receipt = self.journal.events.iter().rev()
                .find(|event| event.kind == "exec_receipt" && event.data["operation"] == operation);
            let mut result = json!({
                "status": "ok",
                "code": "JOB_ALREADY_FINISHED",
                "job_id": id,
                "job_status": done.data["status"],
                "exit_code": done.data["exit_code"],
                "timed_out": done.data["timed_out"],
                "reason": "This background job already finished; its receipt is idempotent across session restarts.",
            });
            if let Some(receipt) = receipt {
                for field in ["preview", "delivery", "result_ref", "total_bytes", "total_lines"] {
                    if !receipt.data[field].is_null() { result[field] = receipt.data[field].clone(); }
                }
                if receipt.data["status"] == "error" { result["status"] = json!("error"); }
            }
            if done.run == run {
                let exit = done.data["exit_code"].as_i64()
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "?".to_owned());
                result["preview"] = json!(format!(
                    "Already finished (exit {exit}); full output stays at the result_ref and is not repeated."
                ));
                result["delivery"] = json!("folded");
                result["total_bytes"] = Value::Null;
                result["total_lines"] = Value::Null;
            }
            return result;
        }
        json!({
            "status": "error",
            "code": (if started { "JOB_LOST" } else { "JOB_NOT_FOUND" }),
            "reason": (if started {
                "The background process did not survive the session restart. Re-run the command (background=true) if its result is still needed."
            } else {
                "No such background job. Use job(action=\"list\") to see running jobs."
            }),
            "job_id": id,
        })
    }

    fn kill_all_jobs(&mut self) {
        for (_, mut entry) in self.jobs.drain() {
            let _ = entry.finish_or_kill();
        }
    }

    fn fold_text_output(&mut self, run: usize, source: Value, text: String) -> Result<Value, String> {
        const INLINE_LIMIT: usize = 65_536;
        let total_bytes = text.len();
        let total_lines = text.lines().count();
        if total_bytes > INLINE_LIMIT {
            let artifact = self.journal.artifact(run, source.clone(), text.as_bytes())?;
            let (preview, _) = truncate_utf8_bytes(&text, INLINE_LIMIT);
            Ok(json!({
                "status": "ok",
                "source": source,
                "content": preview,
                "delivery": "folded",
                "result_ref": artifact.result_ref,
                "total_bytes": total_bytes,
                "total_lines": total_lines
            }))
        } else {
            Ok(json!({
                "status": "ok",
                "source": source,
                "content": text,
                "delivery": "inline",
                "total_bytes": total_bytes,
                "total_lines": total_lines
            }))
        }
    }

    fn execute_skill(&mut self, run: usize, operation: &str, args: &Value) -> Result<Value, String> {
        match self.skills.read_skill(args, self.limits.max_file_bytes) {
            Ok(read) => {
                let text = match read.warning {
                    Some(warn) => format!(
                        "# Skill: {} ({})\nSkill dir: {}\n\n{warn}\n\n{}",
                        read.skill, read.relative_path, read.skill_dir, read.content
                    ),
                    None => format!(
                        "# Skill: {} ({})\nSkill dir: {}\n\n{}",
                        read.skill, read.relative_path, read.skill_dir, read.content
                    ),
                };
                let source = json!({
                    "kind": "skill",
                    "skill": read.skill,
                    "path": read.relative_path,
                    "operation": operation
                });
                self.fold_text_output(run, source, text)
            }
            Err(err_val) => Ok(err_val),
        }
    }

    fn execute_mcp(&mut self, run: usize, operation: &str, name: &str, args: &Value) -> Result<Value, String> {
        match self.mcp.call_tool(name, args) {
            Ok(out) if !out.is_error => {
                let source = json!({"kind": "mcp", "tool": name, "operation": operation});
                self.fold_text_output(run, source, out.content)
            }
            Ok(out) => Ok(json!({
                "status": "error",
                "code": "MCP_TOOL_ERROR",
                "reason": out.content
            })),
            Err(err) => Ok(json!({
                "status": "error",
                "code": "MCP_ERROR",
                "reason": err
            })),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn record_tool_result(
        &mut self, run: usize, round: usize, call: &Call, attempt: usize,
        action_args: Option<&Value>, result: Value, elapsed: u128, observer: &mut dyn RunObserver,
    ) -> Result<(Value, Option<Value>), String> {
        let raw_args = action_args.unwrap_or(&Value::Null);
        let guard_threshold = self.limits.loop_guard_threshold;
        let signal = (guard_threshold > 0 && guard::compact_candidate(&call.name, raw_args, &result))
            .then(|| {
                result["workspace_revision"].as_str().filter(|s| !s.is_empty()).map(str::to_owned)
                    .or_else(|| validation::workspace_version(&self.ctx, &self.journal).ok())
                    .map(|ws| guard::compact_signal(&self.journal, run, round, &call.name, raw_args, &result, &ws, guard_threshold))
            })
            .flatten();
        let compact::Presented { text: delivered, shown_ranges } =
            compact::present_with_vision(&call.name, &result, signal.as_ref().filter(|s| s["state"] != "observe"), self.vision_enabled);
        let output = self.journal.store_json(&result)?;
        let live_read = action_args.filter(|a| call.name == "read" && a["result_ref"].is_null()).and_then(|a| a["path"].as_str());
        let observed = result["status"] == "ok" && result["source"]["kind"] == "workspace"
            && result["revision"].is_string()
            && (matches!(call.name.as_str(), "edit" | "write") || (call.name == "read" && live_read.is_some()));
        let mut data = json!({
            "operation": call.operation, "attempt": attempt, "round": round, "call_id": call.call_id,
            "name": call.name, "output": output, "model_output": self.journal.store_json(&delivered)?,
            "status": result["status"], "code": result["code"], "source": result["source"],
            "revision": result["revision"], "result_ref": result["result_ref"], "elapsed_ms": elapsed,
            "live_observation": observed, "guard": signal,
        });
        if let Some(files) = result["files"].as_array() {
            data["live_observations"] = json!(compact::batch_observations(files, &shown_ranges));
        }
        if call.name == "read" && observed && result["deduped"] != true {
            if let Some((a, b)) = shown_ranges.first().copied().flatten().filter(|(a, b)| b > a) {
                data["read_range"] = json!([a, b]);
            }
        }
        if let Some(path) = result["observed_absent"].as_str() { data["observed_absent"] = json!(path); }
        let (checkpoint_seq, workspace_changed) = self.journal.events.iter().rev()
            .find(|e| {
                matches!(
                    e.kind.as_str(),
                    "edit_receipt" | "changeset_receipt" | "exec_receipt" | "validation_receipt" | "rollback_receipt"
                ) && e.data["operation"].as_str() == Some(call.operation.as_str())
            })
            .map(|e| {
                let changed = match e.kind.as_str() {
                    "edit_receipt" | "changeset_receipt" => e.data["status"] == "ok",
                    "exec_receipt" => matches!(
                        (e.data["before_workspace_revision"].as_str(), e.data["workspace_revision"].as_str()),
                        (Some(b), Some(a)) if b != a
                    ),
                    "rollback_receipt" => e.data["paths"].as_array().is_some_and(|a| !a.is_empty()),
                    _ => false,
                };
                (Some(e.seq), changed)
            })
            .unwrap_or((None, false));
        let seq = self.journal.append(run, "tool_result", data)?;
        let mut trace = tool_trace(call, round, &result, elapsed, seq, checkpoint_seq, workspace_changed);
        trace.response_bytes = delivered.as_str().map_or_else(|| json_byte_len(&delivered), str::len);
        observer.on_tool_call(&trace);
        Ok((function_output(call, &delivered), signal.filter(|s| s["state"] == "pause")))
    }
}

enum RequestFailure {
    ContextLengthExceeded(String),
    Other(String),
}

impl RequestFailure {
    fn into_message(self) -> String {
        match self {
            Self::ContextLengthExceeded(msg) | Self::Other(msg) => msg,
        }
    }
}

pub(super) fn sleep_cancellable(delay: Duration, cancel: &AtomicBool) -> bool {
    let deadline = Instant::now() + delay;
    while !cancel.load(Ordering::Relaxed) {
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        let step = (deadline - now).min(Duration::from_millis(25));
        std::thread::sleep(step);
    }
    true
}

fn should_replay_output_item(item: &Value) -> bool {
    if item.get("type").and_then(Value::as_str) != Some("reasoning") {
        return true;
    }
    let non_empty = |value: Option<&Value>| {
        value
            .and_then(Value::as_str)
            .is_some_and(|text| !text.trim().is_empty())
    };
    if non_empty(item.get("encrypted_content")) {
        return true;
    }
    // Gateways that do not expose encrypted tokens can still return a plaintext
    // reasoning summary. Replaying it is what keeps the model's own checkpoint
    // ("I have enough to write the evaluation") across turns; dropping every
    // summary made each turn restart from the bare tool transcript.
    ["summary", "content"].iter().any(|field| {
        item.get(*field).and_then(Value::as_array).is_some_and(|parts| {
            parts.iter().any(|part| {
                part.as_str().is_some_and(|text| !text.trim().is_empty())
                    || non_empty(part.get("text"))
                    || non_empty(part.get("content"))
            })
        })
    })
}

fn calls_from(items: &[Value], run: usize, round: usize) -> Result<VecDeque<Call>, String> {
    let mut ids = HashSet::new();
    items.iter().filter(|i| i["type"] == "function_call").enumerate().map(|(idx, item)| {
        let id = item["call_id"].as_str().filter(|s| !s.is_empty()).ok_or("Tool call has no call_id")?;
        if !ids.insert(id) { return Err("Duplicate call_id inside one response".to_owned()); }
        Ok(Call {
            operation: format!("{run}.{round}.{}", idx + 1), call_id: id.to_owned(),
            name: item["name"].as_str().ok_or("Tool call has no name")?.to_owned(),
            raw_args: item["arguments"].as_str().ok_or("Tool call has no arguments")?.to_owned(),
        })
    }).collect()
}

fn function_output(call: &Call, value: &Value) -> Value {
    let output = match value {
        Value::String(s) => Value::String(s.clone()),
        Value::Array(_) => value.clone(),
        other => Value::String(other.to_string()),
    };
    json!({"type": "function_call_output", "call_id": call.call_id, "output": output})
}

fn tool_trace(
    call: &Call, turn: usize, result: &Value, duration_ms: u128,
    event_seq: usize, checkpoint_seq: Option<usize>, workspace_changed: bool,
) -> ToolCallTrace {
    ToolCallTrace {
        turn, event_seq, checkpoint_seq, workspace_changed, operation: call.operation.clone(),
        name: call.name.clone(), arguments: call.raw_args.clone(), response_bytes: json_byte_len(result),
        status: result["status"].as_str().unwrap_or("unknown").to_owned(),
        delivery: result["delivery"].as_str().map(str::to_owned),
        result_ref: result["result_ref"].as_str().map(str::to_owned),
        error_code: result["code"].as_str().map(str::to_owned), duration_ms,
    }
}

pub fn inspect(root: &Path, name: &str, reference: Option<&str>, event: Option<usize>) -> Result<String, String> {
    let dir = session_path(root, name)?;
    let (events, _) = read_events(&dir)?;
    if let Some(reference) = reference {
        let item = events.iter().find(|e| e.kind == "artifact" && e.data["result_ref"] == reference).ok_or("Unknown result_ref in this session")?;
        let artifact = serde_json::from_value(item.data.clone()).map_err(|e| e.to_string())?;
        return tools::inspect_artifact_content(&artifact, |hash| get_blob(&dir, hash));
    }
    if let Some(seq) = event {
        let entry = events.get(seq.checked_sub(1).ok_or("Event numbers start at 1")?).ok_or("Unknown event")?;
        let mut output = json!(entry);
        let payload = match entry.kind.as_str() {
            "user" => entry.data["continuation"]["outputs"].as_str(),
            "tool_attempt" => entry.data["arguments"].as_str(),
            "tool_result" | "tool_skipped" | "tool_reconciled" => entry.data["output"].as_str(),
            "model_request" => entry.data["input"].as_str(),
            "model_response" => entry.data["raw_response"].as_str(),
            "handoff" => entry.data["packet"].as_str(),
            _ => None,
        };
        if let Some(hash) = payload {
            let bytes = get_blob(&dir, hash)?;
            let mut detail: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| json!(String::from_utf8_lossy(&bytes)));
            for key in ["input", "output"] {
                if let Some(items) = detail.get_mut(key).and_then(Value::as_array_mut) {
                    for item in items.iter_mut().filter(|i| i.get("type").and_then(Value::as_str) == Some("reasoning")) {
                        *item = json!({"type":"reasoning","id":item["id"],"redacted":true});
                    }
                }
            }
            output["detail"] = detail;
        }
        if let Some(hash) = entry.data["model_output"].as_str() {
            output["model_detail"] = serde_json::from_slice(&get_blob(&dir, hash)?).map_err(|e| e.to_string())?;
        }
        return serde_json::to_string_pretty(&output).map_err(|e| e.to_string());
    }
    let mut lines: Vec<String> = Vec::new();
    if let Some(info) = branch::read_branch_info(&dir) {
        let note = info.lesson.as_deref().map(|l| format!(" lesson={l:?}")).unwrap_or_default();
        lines.push(format!("# branch from {:?} at event {} workspace={}{note}", info.parent_session, info.fork_event, &info.workspace_revision[..info.workspace_revision.len().min(12)]));
    }
    lines.extend(events.iter().map(|entry| {
        let detail = match entry.kind.as_str() {
            "user" | "steer" => entry.data["text"].as_str().unwrap_or_default().to_owned(),
            "tool_attempt" | "tool_result" | "tool_skipped" | "tool_reconciled" => format!(
                "{} {} {}", entry.data["operation"], entry.data["name"], entry.data.get("status").unwrap_or(&Value::Null)
            ),
            "model_request" | "model_response" => format!("round {}", entry.data["round"]),
            "handoff" => format!(
                "epoch={} trigger={} seed={}B rev={}",
                entry.data["epoch"], entry.data["trigger"].as_str().unwrap_or("?"), entry.data["seed_bytes"],
                entry.data["workspace_revision"].as_str().unwrap_or("").chars().take(8).collect::<String>()
            ),
            "artifact" => format!("{} {}", entry.data["result_ref"], entry.data["source"]),
            _ => entry.data.to_string(),
        };
        format!("{:>5} run {:>5} {:<20} {}", entry.seq, entry.run, entry.kind, truncate_utf8_bytes(&detail, 220).0)
    }));
    Ok(lines.join("\n"))
}

pub(super) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let parent = path.parent().ok_or("Missing parent directory")?;
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    temp.write_all(bytes).map_err(|e| e.to_string())?;
    temp.as_file().sync_all().map_err(|e| e.to_string())?;
    temp.persist(path).map_err(|e| e.error.to_string())?;
    Ok(())
}

pub fn fork_snapshot(root: &Path, name: &str, manifest: &str, destination: &Path) -> Result<(), String> {
    let dir = session_path(root, name)?;
    let (events, _) = read_events(&dir)?;
    if !events.iter().any(|e| {
        (e.kind == "validation_intent" && e.data["workspace_revision"] == manifest)
            || (e.kind == "user" && e.data["workspace_revision_at_start"] == manifest)
    }) { return Err("The supplied version was not a recorded validation or run-start snapshot in this session.".to_owned()); }
    let entries: BTreeMap<String, String> = serde_json::from_slice(&get_blob(&dir, manifest)?).map_err(|e| e.to_string())?;
    for (path, hash) in &entries {
        if path.is_empty() || !tools::permitted(Path::new(path)) { return Err(format!("Unsafe snapshot path: {path}")); }
        get_blob(&dir, hash)?;
    }
    fs::create_dir(destination).map_err(|e| format!("Create a new fork directory: {e}"))?;
    for (path, hash) in entries {
        let target = destination.join(path);
        fs::create_dir_all(target.parent().ok_or("Missing fork parent")?).map_err(|e| e.to_string())?;
        write_atomic(&target, &get_blob(&dir, &hash)?)?;
    }
    Ok(())
}

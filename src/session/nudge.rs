use super::{Checkpoint, Session};
use serde_json::{json, Value};
use std::collections::HashSet;

impl Session {
    /// A run that reads and re-reads without ever mutating the workspace can
    /// loop indefinitely. The tool guard only sees failed calls, so add a
    /// model-visible checkpoint: after a stretch of read-only rounds, tell the
    /// model it already has enough evidence to answer or to name the blocker.
    pub(super) fn progress_nudge(&mut self, cp: &mut Checkpoint, run: usize) -> Result<(), String> {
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
        let mut distinct_paths: HashSet<String> = HashSet::new();
        let mut paths_at_last_nudge = 0usize;
        let mut last_new_path_round = epoch_base;
        let mut calls_since_new_path = 0usize;
        for event in self.journal.events.iter().filter(|e| e.run == run && e.seq > cp.epoch_start_event) {
            match event.kind.as_str() {
                "model_response" => {
                    if let Some(r) = event.data["round"].as_u64() { cur_round = r as usize; }
                }
                "tool_attempt" => {
                    calls_since_progress = calls_since_progress.saturating_add(1);
                    calls_since_new_path = calls_since_new_path.saturating_add(1);
                    if last_nudge.is_some() {
                        calls_since_nudge = calls_since_nudge.saturating_add(1);
                    }
                }
                "tool_result" if event.data["name"] == "read" => {
                    let event_round = event.data["round"].as_u64().map(|r| r as usize).unwrap_or(cur_round);
                    let mut added_new = false;
                    if let Some(obs_list) = event.data["live_observations"].as_array() {
                        for obs in obs_list {
                            if obs.get("revision").is_none_or(Value::is_string) {
                                if let Some(path) = obs["path"].as_str().filter(|p| !p.is_empty()) {
                                    if distinct_paths.insert(path.to_owned()) {
                                        added_new = true;
                                    }
                                }
                            }
                        }
                    } else if event.data["live_observation"] == true
                        && event.data["source"]["kind"].as_str().is_none_or(|k| k == "workspace")
                    {
                        if let Some(path) = event.data["source"]["path"].as_str().filter(|p| !p.is_empty()) {
                            if distinct_paths.insert(path.to_owned()) {
                                added_new = true;
                            }
                        }
                    }
                    if added_new {
                        last_new_path_round = last_new_path_round.max(event_round);
                        calls_since_new_path = 0;
                    }
                }
                "progress_nudge" => {
                    if let Some(r) = event.data["round"].as_u64() {
                        if last_nudge.is_none_or(|prev| (r as usize) >= prev) {
                            last_nudge = Some(r as usize);
                            calls_since_nudge = 0;
                            paths_at_last_nudge = distinct_paths.len();
                        }
                    }
                }
                "edit_receipt" | "changeset_receipt" if event.data["status"] == "ok" => {
                    reset_progress_window(
                        cur_round,
                        &mut last_progress,
                        &mut calls_since_progress,
                        &mut last_nudge,
                        &mut calls_since_nudge,
                        &mut distinct_paths,
                        &mut paths_at_last_nudge,
                        &mut last_new_path_round,
                        &mut calls_since_new_path,
                    );
                }
                "rollback_receipt" if event.data["status"] == "ok" && event.data["dry_run"] != true => {
                    reset_progress_window(
                        cur_round,
                        &mut last_progress,
                        &mut calls_since_progress,
                        &mut last_nudge,
                        &mut calls_since_nudge,
                        &mut distinct_paths,
                        &mut paths_at_last_nudge,
                        &mut last_new_path_round,
                        &mut calls_since_new_path,
                    );
                }
                "validation_receipt" if event.data["passed"] == true => {
                    reset_progress_window(
                        cur_round,
                        &mut last_progress,
                        &mut calls_since_progress,
                        &mut last_nudge,
                        &mut calls_since_nudge,
                        &mut distinct_paths,
                        &mut paths_at_last_nudge,
                        &mut last_new_path_round,
                        &mut calls_since_new_path,
                    );
                }
                "exec_receipt" if event.data["changed"].as_array().is_some_and(|a| !a.is_empty()) => {
                    reset_progress_window(
                        cur_round,
                        &mut last_progress,
                        &mut calls_since_progress,
                        &mut last_nudge,
                        &mut calls_since_nudge,
                        &mut distinct_paths,
                        &mut paths_at_last_nudge,
                        &mut last_new_path_round,
                        &mut calls_since_new_path,
                    );
                }
                _ => {}
            }
        }
        let no_progress = cp.round.saturating_sub(last_progress);
        let repeat_rounds = (threshold / 2).max(4);
        let repeat_calls = threshold.max(6);
        let distinct_paths_read = distinct_paths.len();
        let new_paths_since_nudge = distinct_paths_read.saturating_sub(paths_at_last_nudge);
        let exploring_new_files = distinct_paths_read >= 2
            && cp.round.saturating_sub(last_new_path_round) < repeat_rounds
            && calls_since_new_path < repeat_calls;
        let first_round_budget = if exploring_new_files {
            threshold.saturating_mul(3) / 2
        } else {
            threshold
        };
        let first_call_budget = if exploring_new_files {
            threshold.saturating_mul(5) / 2
        } else {
            threshold.saturating_mul(3) / 2
        };
        let due = match last_nudge {
            None => no_progress >= first_round_budget || calls_since_progress >= first_call_budget,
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
            if new_paths_since_nudge > 0 {
                format!(
                    "Progress check: {span} have passed without a workspace change ({distinct_paths_read} distinct files read so far). You are still reading new files—finish only the remaining essential reads, synthesize your findings, and begin your first concrete batch of edits (or write the final answer if this is a review/inspection task)."
                )
            } else {
                format!(
                    "Progress check: {span} have passed without a workspace change. STOP calling exploratory or read-only tools immediately. Do not make another read, search, or probe call—summarize your confirmed findings, hypotheses, and the exact blocker right now, and ask the user how to proceed."
                )
            }
        } else {
            format!(
                "Progress check: {span} have passed without a workspace change. You already have the evidence gathered above. If the task is an assessment, code review, or inspection, write the final answer now. Otherwise name the exact blocker and the next concrete action instead of gathering more of the same evidence."
            )
        };
        self.journal.append(run, "progress_nudge", json!({
            "round": cp.round,
            "no_progress_rounds": no_progress,
            "no_progress_calls": calls_since_progress,
            "distinct_paths_read": distinct_paths_read,
            "text": text,
        }))?;
        cp.input.push(json!({"role":"user","content":text}));
        Ok(())
    }
}

#[allow(clippy::too_many_arguments)]
fn reset_progress_window(
    cur_round: usize,
    last_progress: &mut usize,
    calls_since_progress: &mut usize,
    last_nudge: &mut Option<usize>,
    calls_since_nudge: &mut usize,
    distinct_paths: &mut HashSet<String>,
    paths_at_last_nudge: &mut usize,
    last_new_path_round: &mut usize,
    calls_since_new_path: &mut usize,
) {
    *last_progress = (*last_progress).max(cur_round);
    *calls_since_progress = 0;
    *last_nudge = None;
    *calls_since_nudge = 0;
    distinct_paths.clear();
    *paths_at_last_nudge = 0;
    *last_new_path_round = cur_round;
    *calls_since_new_path = 0;
}

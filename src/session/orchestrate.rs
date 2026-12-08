use super::events_out::{EventSink, JsonlObserver};
use super::merge::{merge_worker, rebase_worker, spawn_worker, FailedCheck};
use super::{Commands, Options, Session};
use crate::transport::{GatewayConfig, NoopRunObserver, ResponsesClient, RunObserver};
use crate::workspace::{WorkspaceConfig, WorkspaceContext};
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

fn default_max_parallel() -> usize { 3 }
fn default_max_repair_rounds() -> usize { 2 }
fn default_max_stale_retries() -> usize { 2 }
fn default_cleanup_merged() -> bool { true }

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerTask {
    pub name: String,
    pub prompt: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OrchestratePlan {
    pub workers: Vec<WorkerTask>,
    #[serde(default = "default_max_parallel")]
    pub max_parallel: usize,
    #[serde(default = "default_max_repair_rounds")]
    pub max_repair_rounds: usize,
    #[serde(default = "default_max_stale_retries")]
    pub max_stale_retries: usize,
    #[serde(default = "default_cleanup_merged")]
    pub cleanup_merged: bool,
}

impl OrchestratePlan {
    pub fn from_json_str(raw: &str) -> Result<Self, String> {
        let plan: Self = serde_json::from_str(raw).map_err(|e| format!("Invalid orchestrate plan JSON: {e}"))?;
        plan.validate()?;
        Ok(plan)
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.workers.is_empty() {
            return Err("Orchestrate plan must contain at least one worker.".to_owned());
        }
        if self.max_parallel == 0 {
            return Err("max_parallel must be >= 1.".to_owned());
        }
        let mut seen = HashSet::new();
        for task in &self.workers {
            if task.name.is_empty()
                || task.name.len() > 64
                || !task.name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            {
                return Err(format!("Invalid worker name `{}`.", task.name));
            }
            if !seen.insert(task.name.as_str()) {
                return Err(format!("Duplicate worker name `{}` in plan.", task.name));
            }
            if task.prompt.trim().is_empty() {
                return Err(format!("Worker `{}` has an empty prompt.", task.name));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerOutcome {
    pub name: String,
    pub status: String,
    pub code: Option<String>,
    pub wall_ms: u128,
    pub stale_retries: usize,
    pub repair_rounds: usize,
    pub changed_paths: Vec<String>,
    pub conflicts: Vec<String>,
    pub failed_checks: Vec<FailedCheck>,
    pub final_text: Option<String>,
    pub error: Option<String>,
    pub worker_dir: Option<PathBuf>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OrchestrateReport {
    pub status: String,
    pub wall_ms: u128,
    pub sum_worker_ms: u128,
    pub wall_speedup: f64,
    pub merge_order: Vec<String>,
    pub workers: Vec<WorkerOutcome>,
}

/// Run multiple isolated workers concurrently and merge them back into mainline.
///
/// Each worker runs in its own physical directory and Session. Merges start on
/// the lock-free optimistic path; after `max_stale_retries` stale collisions a
/// worker falls back to `serial_merge_gate` so rebase livelock cannot happen.
/// Write-skew validation failures trigger automatic `rebase -> repair -> merge`
/// up to `max_repair_rounds`.
pub fn orchestrate(
    main_root: &Path,
    plan: &OrchestratePlan,
    commands: &Commands,
    main_session: Option<&str>,
    gateway_cfg: &GatewayConfig,
    events: Option<EventSink>,
) -> Result<OrchestrateReport, String> {
    plan.validate()?;
    let main_ctx = WorkspaceContext::new(WorkspaceConfig::with_root(main_root))?;
    commands.check_exec_boundary(main_ctx.root())?;

    let started = Instant::now();
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
    let batch_root = main_ctx.root().join(".sourceharness").join(format!("orch-{stamp}"));
    fs::create_dir_all(&batch_root).map_err(|e| e.to_string())?;

    // Pre-spawn every worker worktree from the same initial mainline revision
    // before launching concurrent threads so a fast worker merging first cannot
    // shift a slower sibling's base_revision.
    let prepared: VecDeque<(WorkerTask, Result<(), String>)> = plan
        .workers
        .iter()
        .map(|task| {
            let spawn_res = spawn_worker(main_ctx.root(), &task.name, &batch_root.join(&task.name))
                .map(|_| ());
            (task.clone(), spawn_res)
        })
        .collect();

    let queue = Mutex::new(prepared);
    let serial_merge_gate = Mutex::new(());
    let merge_order = Mutex::new(Vec::<String>::new());
    let outcomes = Mutex::new(Vec::<WorkerOutcome>::with_capacity(plan.workers.len()));
    let threads = plan.max_parallel.min(plan.workers.len());

    std::thread::scope(|scope| {
        for _ in 0..threads {
            let queue = &queue;
            let serial_merge_gate = &serial_merge_gate;
            let merge_order = &merge_order;
            let outcomes = &outcomes;
            let batch_root = &batch_root;
            let main_root = main_ctx.root();
            let events = events.clone();

            scope.spawn(move || loop {
                let next_item = queue.lock().ok().and_then(|mut q| q.pop_front());
                let Some((task, spawn_res)) = next_item else { break };
                let outcome = execute_worker(
                    main_root,
                    &batch_root.join(&task.name),
                    &task,
                    spawn_res,
                    plan,
                    commands,
                    main_session,
                    gateway_cfg,
                    serial_merge_gate,
                    merge_order,
                    events.clone(),
                );
                if let Ok(mut list) = outcomes.lock() {
                    list.push(outcome);
                }
            });
        }
    });

    let mut workers = outcomes.into_inner().map_err(|_| "Worker outcomes lock poisoned".to_owned())?;
    let order_index: std::collections::HashMap<&str, usize> = plan
        .workers
        .iter()
        .enumerate()
        .map(|(i, t)| (t.name.as_str(), i))
        .collect();
    workers.sort_by_key(|w| order_index.get(w.name.as_str()).copied().unwrap_or(usize::MAX));

    // Remove the batch parent directory if all workers were cleaned up.
    if plan.cleanup_merged && workers.iter().all(|w| w.worker_dir.is_none()) {
        let _ = fs::remove_dir(&batch_root);
    }

    let wall_ms = started.elapsed().as_millis();
    let sum_worker_ms: u128 = workers.iter().map(|w| w.wall_ms).sum();
    let wall_speedup = if wall_ms > 0 {
        ((sum_worker_ms as f64 / wall_ms as f64) * 100.0).round() / 100.0
    } else {
        1.0
    };
    let merged_count = workers.iter().filter(|w| w.status == "merged").count();
    let status = if merged_count == workers.len() {
        "ok"
    } else if merged_count > 0 {
        "partial"
    } else {
        "failed"
    }
    .to_owned();

    Ok(OrchestrateReport {
        status,
        wall_ms,
        sum_worker_ms,
        wall_speedup,
        merge_order: merge_order.into_inner().unwrap_or_default(),
        workers,
    })
}

#[allow(clippy::too_many_arguments)]
fn execute_worker(
    main_root: &Path,
    worker_dir: &Path,
    task: &WorkerTask,
    spawn_res: Result<(), String>,
    plan: &OrchestratePlan,
    commands: &Commands,
    main_session: Option<&str>,
    gateway_cfg: &GatewayConfig,
    serial_merge_gate: &Mutex<()>,
    merge_order: &Mutex<Vec<String>>,
    events: Option<EventSink>,
) -> WorkerOutcome {
    let started = Instant::now();
    let mut jsonl = events.map(|sink| JsonlObserver::new(sink, Some(task.name.clone())));
    if let Some(obs) = &jsonl {
        obs.emit_run_start(&task.name, &gateway_cfg.model, gateway_cfg.context_window);
    }

    let mut outcome = WorkerOutcome {
        name: task.name.clone(),
        status: "failed".to_owned(),
        code: None,
        wall_ms: 0,
        stale_retries: 0,
        repair_rounds: 0,
        changed_paths: Vec::new(),
        conflicts: Vec::new(),
        failed_checks: Vec::new(),
        final_text: None,
        error: None,
        worker_dir: Some(worker_dir.to_path_buf()),
    };

    if let Err(err) = spawn_res {
        outcome.status = "spawn_failed".to_owned();
        outcome.error = Some(err);
        return finish_outcome(outcome, started, jsonl.as_ref());
    }

    let client = ResponsesClient::new(gateway_cfg.clone());
    match run_worker_turn(worker_dir, &task.name, commands, &client, &task.prompt, jsonl.as_mut()) {
        Ok(text) => outcome.final_text = Some(text),
        Err(err) => {
            outcome.status = "agent_failed".to_owned();
            outcome.error = Some(err);
            return finish_outcome(outcome, started, jsonl.as_ref());
        }
    }

    let mut force_serial = false;
    loop {
        let serial_guard = if force_serial {
            Some(serial_merge_gate.lock().unwrap_or_else(|e| e.into_inner()))
        } else {
            None
        };

        if force_serial {
            match rebase_worker(main_root, worker_dir) {
                Ok(rb) if rb.status == "ok" => {}
                Ok(rb) => {
                    outcome.status = "conflict".to_owned();
                    outcome.code = rb.code;
                    outcome.conflicts = rb.conflicts;
                    return finish_outcome(outcome, started, jsonl.as_ref());
                }
                Err(err) => {
                    outcome.status = "rebase_failed".to_owned();
                    outcome.error = Some(err);
                    return finish_outcome(outcome, started, jsonl.as_ref());
                }
            }
        }

        let report = match merge_worker(main_root, worker_dir, commands, main_session) {
            Ok(report) => report,
            Err(err) => {
                outcome.status = "merge_failed".to_owned();
                outcome.error = Some(err);
                return finish_outcome(outcome, started, jsonl.as_ref());
            }
        };
        drop(serial_guard);

        if let Some(obs) = &jsonl {
            obs.emit_worker_merge(
                &report.status,
                report.code.as_deref(),
                outcome.stale_retries,
                outcome.repair_rounds,
                &report.changed_paths,
            );
        }

        match report.status.as_str() {
            "ok" => {
                outcome.status = "merged".to_owned();
                outcome.code = None;
                outcome.changed_paths = report.changed_paths;
                if let Ok(mut order) = merge_order.lock() {
                    order.push(task.name.clone());
                }
                if plan.cleanup_merged && fs::remove_dir_all(worker_dir).is_ok() {
                    outcome.worker_dir = None;
                }
                return finish_outcome(outcome, started, jsonl.as_ref());
            }
            "stale" => {
                outcome.stale_retries += 1;
                if outcome.stale_retries > plan.max_stale_retries {
                    force_serial = true;
                    continue;
                }
                match rebase_worker(main_root, worker_dir) {
                    Ok(rb) if rb.status == "ok" => continue,
                    Ok(rb) => {
                        outcome.status = "conflict".to_owned();
                        outcome.code = rb.code;
                        outcome.conflicts = rb.conflicts;
                        return finish_outcome(outcome, started, jsonl.as_ref());
                    }
                    Err(err) => {
                        outcome.status = "rebase_failed".to_owned();
                        outcome.error = Some(err);
                        return finish_outcome(outcome, started, jsonl.as_ref());
                    }
                }
            }
            "validation_failed" => {
                if outcome.repair_rounds >= plan.max_repair_rounds {
                    outcome.status = "validation_failed".to_owned();
                    outcome.code = report.code;
                    outcome.failed_checks = report.failed_checks;
                    return finish_outcome(outcome, started, jsonl.as_ref());
                }
                outcome.repair_rounds += 1;
                match rebase_worker(main_root, worker_dir) {
                    Ok(rb) if rb.status == "ok" => {}
                    Ok(rb) => {
                        outcome.status = "conflict".to_owned();
                        outcome.code = rb.code;
                        outcome.conflicts = rb.conflicts;
                        return finish_outcome(outcome, started, jsonl.as_ref());
                    }
                    Err(err) => {
                        outcome.status = "rebase_failed".to_owned();
                        outcome.error = Some(err);
                        return finish_outcome(outcome, started, jsonl.as_ref());
                    }
                }
                let repair_prompt = build_repair_prompt(&report.failed_checks);
                match run_worker_turn(worker_dir, &task.name, commands, &client, &repair_prompt, jsonl.as_mut()) {
                    Ok(text) => outcome.final_text = Some(text),
                    Err(err) => {
                        outcome.status = "repair_failed".to_owned();
                        outcome.error = Some(err);
                        return finish_outcome(outcome, started, jsonl.as_ref());
                    }
                }
            }
            _ => {
                outcome.status = "conflict".to_owned();
                outcome.code = report.code;
                outcome.conflicts = report.conflicts;
                outcome.failed_checks = report.failed_checks;
                return finish_outcome(outcome, started, jsonl.as_ref());
            }
        }
    }
}

fn run_worker_turn(
    worker_dir: &Path,
    session_name: &str,
    commands: &Commands,
    client: &ResponsesClient,
    prompt: &str,
    jsonl: Option<&mut JsonlObserver>,
) -> Result<String, String> {
    let mut session = Session::open(worker_dir, session_name, Options { commands: commands.clone() })?;
    let mut noop = NoopRunObserver;
    let observer: &mut dyn RunObserver = match jsonl {
        Some(obs) => obs,
        None => &mut noop,
    };
    session.run_observed(client, Some(prompt), observer, &mut || None)
}

fn build_repair_prompt(failed: &[FailedCheck]) -> String {
    let mut text = String::from(
        "Mainline changed and your merged result failed the mainline checks. \
         Your worker workspace has been rebased onto the latest mainline. \
         Inspect the updated files and fix the check failure without reverting mainline's changes.\n\nFailed checks:\n",
    );
    for check in failed {
        text.push_str(&format!(
            "- {} (exit={:?}, timed_out={}):\n{}\n",
            check.check, check.exit_code, check.timed_out, check.preview
        ));
    }
    text
}

fn finish_outcome(
    mut outcome: WorkerOutcome,
    started: Instant,
    jsonl: Option<&JsonlObserver>,
) -> WorkerOutcome {
    outcome.wall_ms = started.elapsed().as_millis();
    if let Some(obs) = jsonl {
        let reason = outcome.code.as_deref().or(outcome.error.as_deref());
        obs.emit_run_end(&outcome.status, reason, outcome.wall_ms);
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_orchestrate_plan_constraints() {
        assert!(OrchestratePlan::from_json_str(r#"{"workers":[]}"#).is_err());
        assert!(OrchestratePlan::from_json_str(
            r#"{"workers":[{"name":"w1","prompt":"a"},{"name":"w1","prompt":"b"}]}"#
        )
        .is_err());
        assert!(OrchestratePlan::from_json_str(
            r#"{"workers":[{"name":"bad/name","prompt":"a"}]}"#
        )
        .is_err());
        let ok = OrchestratePlan::from_json_str(
            r#"{"workers":[{"name":"w1","prompt":"do a"},{"name":"w2","prompt":"do b"}]}"#,
        )
        .unwrap();
        assert_eq!(ok.max_parallel, 3);
        assert_eq!(ok.max_repair_rounds, 2);
        assert_eq!(ok.max_stale_retries, 2);
        assert!(ok.cleanup_merged);
    }
}

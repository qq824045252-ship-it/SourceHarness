use super::branch::branch_session_with_held_lock;
use super::events_out::{EventSink, JsonlObserver};
use super::handoff;
use super::inbox::InputInbox;
use super::journal::{self, Event};
use super::rollback;
use super::{inspect, Commands, Options, Session};
use crate::budget::truncate_utf8_bytes;
use crate::transport::{GatewayConfig, ResponsesClient};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{self, BufRead};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Instant;

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum ServeCommand {
    Prompt { text: String },
    Steer { text: String },
    Resume,
    Handoff { note: Option<String> },
    Rollback {
        to_event: usize,
        #[serde(default)]
        dry_run: bool,
    },
    Branch {
        from_event: usize,
        name: String,
        #[serde(default)]
        lesson: Option<String>,
        #[serde(default)]
        no_restore: bool,
    },
    Inspect { result_ref: String },
    Cancel,
    Quit,
}

enum LoopSignal {
    Prompt,
    Correction,
    Resume,
    Handoff(Option<String>),
    Rollback {
        to_event: usize,
        dry_run: bool,
    },
    Branch {
        from_event: usize,
        name: String,
        lesson: Option<String>,
        restore: bool,
    },
    Exit,
}

/// Handle to an in-process session worker thread used by `source_harness-tui`.
/// Communicates directly via `mpsc::channel` and a shared `AtomicBool` cancel flag—
/// no TCP socket, daemon PID file, or system tray host required.
pub struct InProcessHandle {
    inbox: InputInbox,
    cancel: Arc<AtomicBool>,
    sender: mpsc::Sender<Result<LoopSignal, String>>,
    root: PathBuf,
    name: String,
    sink: EventSink,
}

impl InProcessHandle {
    pub fn send_prompt(&self, text: &str) -> Result<(), String> {
        if text.trim().is_empty() {
            return Ok(());
        }
        self.inbox.accept(text.to_owned(), false)?;
        self.sender
            .send(Ok(LoopSignal::Prompt))
            .map_err(|_| "Session worker is closed".to_owned())
    }

    pub fn send_steer(&self, text: &str) -> Result<(), String> {
        if text.trim().is_empty() {
            return Ok(());
        }
        self.inbox.accept(text.to_owned(), true)?;
        self.sender
            .send(Ok(LoopSignal::Correction))
            .map_err(|_| "Session worker is closed".to_owned())
    }

    pub fn send_resume(&self) -> Result<(), String> {
        self.sender
            .send(Ok(LoopSignal::Resume))
            .map_err(|_| "Session worker is closed".to_owned())
    }

    pub fn send_cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn send_handoff(&self, note: Option<&str>) -> Result<(), String> {
        self.sender
            .send(Ok(LoopSignal::Handoff(note.map(str::to_owned))))
            .map_err(|_| "Session worker is closed".to_owned())
    }

    pub fn send_rollback(&self, to_event: usize, dry_run: bool) -> Result<(), String> {
        self.sender
            .send(Ok(LoopSignal::Rollback { to_event, dry_run }))
            .map_err(|_| "Session worker is closed".to_owned())
    }

    pub fn send_branch(
        &self,
        from_event: usize,
        name: &str,
        lesson: Option<&str>,
        no_restore: bool,
    ) -> Result<(), String> {
        self.sender
            .send(Ok(LoopSignal::Branch {
                from_event,
                name: name.to_owned(),
                lesson: lesson.map(str::to_owned),
                restore: !no_restore,
            }))
            .map_err(|_| "Session worker is closed".to_owned())
    }

    pub fn send_inspect(&self, result_ref: &str) {
        let obs = JsonlObserver::new(self.sink.clone(), None);
        let res = inspect(&self.root, &self.name, Some(result_ref), None);
        obs.emit_inspect_result(result_ref, res);
    }

    pub fn shutdown(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        let _ = self.sender.send(Ok(LoopSignal::Exit));
    }
}

impl Drop for InProcessHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn emit_initial_session_state(
    session: &Session,
    name: &str,
    cfg: &GatewayConfig,
    observer: &JsonlObserver,
) {
    let cwd_display = session.ctx.root().to_string_lossy().into_owned();
    observer.emit_session_ready(
        name,
        &cwd_display,
        &cfg.model,
        cfg.context_window,
        cfg.max_turns,
        cfg.rot_gc_pct,
    );
    if !session.journal.events.is_empty() {
        observer.emit_timeline_snapshot(project_timeline_epochs(session));
        let replay = project_conversation_replay(session);
        if !replay.is_empty() {
            observer.emit_history_replay(Value::Array(replay));
        }
    }
}

/// Opens a session on the calling thread (so lock/config errors surface immediately),
/// replays durable disk history from `events.jsonl`, and spawns the session worker thread.
pub fn spawn_in_process(
    root: PathBuf,
    name: String,
    commands: Commands,
    cfg: GatewayConfig,
    sink: EventSink,
) -> Result<InProcessHandle, String> {
    let mut session = Session::open(&root, &name, Options { commands })?;
    let client = ResponsesClient::new(cfg.clone());
    let mut observer = JsonlObserver::with_streaming(sink.clone(), None);
    emit_initial_session_state(&session, &name, &cfg, &observer);

    let (sender, input) = mpsc::channel();
    let inbox = session.input_inbox();
    let cancel = session.cancel_handle();
    let worker_root = session.ctx.root().to_path_buf();
    let worker_name = name.clone();
    let handle_root = worker_root.clone();

    thread::spawn(move || {
        let _ = run_session_loop(
            &mut session,
            &client,
            &worker_root,
            &worker_name,
            &cfg,
            &input,
            &mut observer,
        );
    });

    Ok(InProcessHandle {
        inbox,
        cancel,
        sender,
        root: handle_root,
        name,
        sink,
    })
}

/// Runs a headless stdio JSONL server: reads single-line JSON commands from stdin and
/// emits `sh.event.v1` JSONL events (including streaming deltas) to stdout.
pub fn serve_stdio(
    root: &Path,
    name: &str,
    commands: Commands,
    cfg: &GatewayConfig,
) -> Result<(), String> {
    let mut session = Session::open(root, name, Options { commands })?;
    let client = ResponsesClient::new(cfg.clone());
    let sink = EventSink::stdout();
    let mut observer = JsonlObserver::with_streaming(sink.clone(), None);
    emit_initial_session_state(&session, name, cfg, &observer);

    let (sender, input) = mpsc::channel();
    let inbox = session.input_inbox();
    let cancel = session.cancel_handle();
    let inspect_root = root.to_path_buf();
    let inspect_name = name.to_owned();
    let reader_sink = sink.clone();

    thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else {
                cancel.store(true, Ordering::Relaxed);
                let _ = sender.send(Ok(LoopSignal::Exit));
                break;
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let cmd: ServeCommand = match serde_json::from_str(trimmed) {
                Ok(cmd) => cmd,
                Err(err) => {
                    let obs = JsonlObserver::new(reader_sink.clone(), None);
                    obs.emit_timeline_action(
                        "parse",
                        "error",
                        json!({"error": format!("Invalid command JSON: {err}")}),
                    );
                    continue;
                }
            };
            let signal = match cmd {
                ServeCommand::Quit => {
                    cancel.store(true, Ordering::Relaxed);
                    let _ = sender.send(Ok(LoopSignal::Exit));
                    break;
                }
                ServeCommand::Cancel => {
                    cancel.store(true, Ordering::Relaxed);
                    continue;
                }
                ServeCommand::Inspect { result_ref } => {
                    let obs = JsonlObserver::new(reader_sink.clone(), None);
                    let res = inspect(&inspect_root, &inspect_name, Some(&result_ref), None);
                    obs.emit_inspect_result(&result_ref, res);
                    continue;
                }
                ServeCommand::Prompt { text } => {
                    if text.trim().is_empty() {
                        continue;
                    }
                    if let Err(err) = inbox.accept(text, false) {
                        let _ = sender.send(Err(err));
                        break;
                    }
                    LoopSignal::Prompt
                }
                ServeCommand::Steer { text } => {
                    if text.trim().is_empty() {
                        continue;
                    }
                    if let Err(err) = inbox.accept(text, true) {
                        let _ = sender.send(Err(err));
                        break;
                    }
                    LoopSignal::Correction
                }
                ServeCommand::Resume => LoopSignal::Resume,
                ServeCommand::Handoff { note } => LoopSignal::Handoff(note),
                ServeCommand::Rollback { to_event, dry_run } => {
                    LoopSignal::Rollback { to_event, dry_run }
                }
                ServeCommand::Branch {
                    from_event,
                    name,
                    lesson,
                    no_restore,
                } => LoopSignal::Branch {
                    from_event,
                    name,
                    lesson,
                    restore: !no_restore,
                },
            };
            if sender.send(Ok(signal)).is_err() {
                break;
            }
        }
    });

    run_session_loop(&mut session, &client, root, name, cfg, &input, &mut observer)
}

fn run_session_loop(
    session: &mut Session,
    client: &ResponsesClient,
    root: &Path,
    name: &str,
    cfg: &GatewayConfig,
    input: &mpsc::Receiver<Result<LoopSignal, String>>,
    observer: &mut JsonlObserver,
) -> Result<(), String> {
    if session.is_pending()? && (!session.is_loop_paused()? || session.has_inbox_steering()?) {
        run_observed_turn(session, client, name, cfg, None, observer);
    }

    loop {
        if let Some(id) = session.next_inbox_prompt()? {
            run_observed_turn(session, client, name, cfg, Some(id), observer);
            continue;
        }
        let Ok(sig) = input.recv() else { break };
        let signal = sig?;
        match signal {
            LoopSignal::Exit => break,
            LoopSignal::Resume => {
                run_observed_turn(session, client, name, cfg, None, observer);
            }
            LoopSignal::Correction if session.has_inbox_steering()? => {
                run_observed_turn(session, client, name, cfg, None, observer);
            }
            LoopSignal::Prompt | LoopSignal::Correction => {}
            LoopSignal::Handoff(note) => match handoff::perform_manual(session, note.as_deref()) {
                Ok(info) => {
                    observer.emit_timeline_action(
                        "handoff",
                        "ok",
                        serde_json::to_value(&info).unwrap_or_else(|_| json!({})),
                    );
                }
                Err(err) => {
                    observer.emit_timeline_action("handoff", "error", json!({"error": err}));
                }
            },
            LoopSignal::Rollback { to_event, dry_run } => {
                let run = session.checkpoint().map(|cp| cp.run.max(1)).unwrap_or(1);
                let op = if dry_run {
                    format!("{run}.0.rb{to_event}.dry")
                } else {
                    format!("{run}.0.rb{to_event}")
                };
                let action = if dry_run { "rollback_preview" } else { "rollback" };
                match rollback::run(
                    &session.ctx,
                    &mut session.journal,
                    run,
                    &op,
                    &json!({"to_event": to_event, "dry_run": dry_run}),
                ) {
                    Ok(mut res) => {
                        let status = if res["status"] == "ok" { "ok" } else { "error" };
                        if !dry_run && status == "ok" {
                            if let Some(receipt) = session.journal.events.iter().rev().find(|e| {
                                e.kind == "rollback_receipt"
                                    && e.data["operation"].as_str() == Some(op.as_str())
                            }) {
                                res["receipt_seq"] = json!(receipt.seq);
                            }
                        }
                        observer.emit_timeline_action(action, status, res);
                    }
                    Err(err) => {
                        observer.emit_timeline_action(action, "error", json!({"error": err}));
                    }
                }
            }
            LoopSignal::Branch {
                from_event,
                name: branch_name,
                lesson,
                restore,
            } => {
                match branch_session_with_held_lock(
                    root,
                    name,
                    &branch_name,
                    from_event,
                    lesson.as_deref(),
                    restore,
                ) {
                    Ok(info) => {
                        observer.emit_timeline_action(
                            "branch",
                            "ok",
                            serde_json::to_value(&info).unwrap_or_else(|_| json!({})),
                        );
                    }
                    Err(err) => {
                        observer.emit_timeline_action("branch", "error", json!({"error": err}));
                    }
                }
            }
        }
    }
    Ok(())
}

fn compact_path_label(path: &str) -> String {
    let norm = path.replace('\\', "/");
    let parts: Vec<&str> = norm.split('/').filter(|p| !p.is_empty()).collect();
    if parts.len() <= 2 {
        norm
    } else {
        format!("…/{}", parts[parts.len() - 1])
    }
}

/// Projects recent user prompts, steering notes, and assistant final replies from
/// the durable on-disk journal so reopening a TUI restores conversation context.
fn project_conversation_replay(session: &Session) -> Vec<Value> {
    let mut entries = Vec::new();
    for e in &session.journal.events {
        match e.kind.as_str() {
            "user" => {
                if let Some(text) = e.data["text"].as_str().filter(|t| !t.trim().is_empty()) {
                    entries.push(json!({"role": "user", "text": text}));
                }
            }
            "steer" => {
                if let Some(text) = e.data["text"].as_str().filter(|t| !t.trim().is_empty()) {
                    entries.push(json!({"role": "steer", "text": text}));
                }
            }
            "model_response" => {
                if let Some(text) = e.data["final_text"].as_str().filter(|t| !t.trim().is_empty()) {
                    entries.push(json!({"role": "assistant", "text": text}));
                }
            }
            _ => {}
        }
    }
    let max_replay = session.limits.max_replay_turns;
    if max_replay > 0 && entries.len() > max_replay {
        entries.drain(..entries.len() - max_replay);
    }
    entries
}

/// Projects durable causal checkpoints from `session.journal.events` into a TUI-ready
/// epoch tree so cold starts hydrate the full timeline from disk.
fn project_timeline_epochs(session: &Session) -> Value {
    project_timeline_from_events(&session.journal.events)
}

/// Reads a finished session's journal straight off disk and projects the same epoch
/// tree the TUI shows, with no session worker, daemon, or socket involved.
pub fn project_timeline_on_disk(root: &Path, name: &str) -> Result<Value, String> {
    let ctx = crate::workspace::WorkspaceContext::new(crate::workspace::WorkspaceConfig::with_root(root))?;
    let dir = super::session_path(ctx.root(), name)?;
    let (events, _) = journal::read_events(&dir)?;
    Ok(project_timeline_from_events(&events))
}

fn project_timeline_from_events(events: &[Event]) -> Value {
    struct EpProj {
        epoch: usize,
        icon: &'static str,
        turns: usize,
        steps: usize,
        ledger_tag: Option<String>,
        active: bool,
        children: Vec<Value>,
    }

    let mut epochs = vec![EpProj {
        epoch: 0,
        icon: "◉",
        turns: 0,
        steps: 0,
        ledger_tag: None,
        active: true,
        children: Vec::new(),
    }];
    let mut exec_cmds: BTreeMap<String, String> = BTreeMap::new();
    let mut run_idx = 0usize;

    for e in events {
        match e.kind.as_str() {
            "model_request" => {
                if let Some(ep) = epochs.last_mut() {
                    ep.turns += 1;
                }
            }
            "tool_result" => {
                if let Some(ep) = epochs.last_mut() {
                    ep.steps += 1;
                }
            }
            "exec_intent" => {
                if let Some(op) = e.data["operation"].as_str() {
                    let cmd = e.data["command"]
                        .as_str()
                        .map(str::to_owned)
                        .or_else(|| {
                            e.data["argv"].as_array().map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join(" ")
                            })
                        })
                        .unwrap_or_else(|| "exec".to_owned());
                    let first = cmd.lines().next().unwrap_or(&cmd).trim();
                    let (short, _) = truncate_utf8_bytes(first, 24);
                    exec_cmds.insert(op.to_owned(), short.to_owned());
                }
            }
            "user" => {
                run_idx += 1;
                let text = e.data["text"].as_str().unwrap_or("");
                let first = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
                let (short, _) = truncate_utf8_bytes(first, 20);
                let label = if short.is_empty() {
                    format!("▶ Run #{run_idx}")
                } else {
                    format!("▶ R{run_idx} {short}")
                };
                if let Some(ep) = epochs.last_mut() {
                    ep.children.push(json!({
                        "kind": "run_start",
                        "label": label,
                        "seq": e.seq,
                        "target_seq": null,
                        "detail": format!("Run #{run_idx} start checkpoint (#{})", e.seq),
                    }));
                }
            }
            "edit_receipt" if e.data["status"] == "ok" && e.data["tx_id"].is_null() => {
                let path = e.data["source"]["path"].as_str().unwrap_or("file");
                if let Some(ep) = epochs.last_mut() {
                    ep.children.push(json!({
                        "kind": "edit",
                        "label": format!("✎ {}", compact_path_label(path)),
                        "seq": e.seq,
                        "target_seq": null,
                        "detail": format!("Edit {path} (#{})", e.seq),
                    }));
                }
            }
            "changeset_receipt" if e.data["status"] == "ok" => {
                let files: Vec<&str> = e.data["files"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|f| f["source"]["path"].as_str())
                    .collect();
                let label = if files.len() == 1 {
                    format!("✎ {}", compact_path_label(files[0]))
                } else {
                    format!("✎ {} files", files.len())
                };
                let detail = if files.is_empty() {
                    format!("Changeset (#{})", e.seq)
                } else {
                    format!("Changeset: {} (#{})", files.join(", "), e.seq)
                };
                if let Some(ep) = epochs.last_mut() {
                    ep.children.push(json!({
                        "kind": "edit",
                        "label": label,
                        "seq": e.seq,
                        "target_seq": null,
                        "detail": detail,
                    }));
                }
            }
            "exec_receipt" => {
                let op = e.data["operation"].as_str().unwrap_or("");
                let cmd = exec_cmds.get(op).map(String::as_str).unwrap_or("exec");
                let changed = matches!(
                    (
                        e.data["before_workspace_revision"].as_str(),
                        e.data["workspace_revision"].as_str()
                    ),
                    (Some(b), Some(a)) if b != a
                );
                let ok = e.data["exit_code"].as_i64() == Some(0);
                let (kind, glyph) = if changed {
                    ("exec_changed", "⚡")
                } else if ok {
                    ("exec_ok", "›")
                } else {
                    ("exec_fail", "✗")
                };
                let exit_str = e.data["exit_code"]
                    .as_i64()
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "timeout".to_owned());
                if let Some(ep) = epochs.last_mut() {
                    ep.children.push(json!({
                        "kind": kind,
                        "label": format!("{glyph} {cmd}"),
                        "seq": e.seq,
                        "target_seq": null,
                        "detail": format!(
                            "exec `{cmd}` exit={exit_str}{} (#{})",
                            if changed { " [changed files]" } else { "" },
                            e.seq
                        ),
                    }));
                }
            }
            "validation_receipt" => {
                let check = e.data["check"].as_str().unwrap_or("check");
                let passed = e.data["passed"] == true;
                if let Some(ep) = epochs.last_mut() {
                    ep.children.push(json!({
                        "kind": if passed { "valid_pass" } else { "valid_fail" },
                        "label": format!("{} {check}", if passed { "✓" } else { "✗" }),
                        "seq": e.seq,
                        "target_seq": null,
                        "detail": format!("validate {check} {} (#{})", if passed { "PASS" } else { "FAIL" }, e.seq),
                    }));
                }
            }
            "rollback_receipt" => {
                let target = e.data["checkpoint_event"].as_u64();
                if let Some(ep) = epochs.last_mut() {
                    ep.children.push(json!({
                        "kind": "rollback",
                        "label": "↺ rollback",
                        "seq": e.seq,
                        "target_seq": target,
                        "detail": format!("Restored workspace to #{} (#{})", target.unwrap_or(0), e.seq),
                    }));
                }
            }
            "handoff" => {
                if let Some(prev) = epochs.last_mut() {
                    prev.active = false;
                    if prev.icon == "◉" {
                        prev.icon = "●";
                    }
                }
                let epoch = e.data["epoch"].as_u64().unwrap_or(epochs.len() as u64) as usize;
                let ledger_entries = e.data["ledger_entries"].as_u64().unwrap_or(0);
                let ledger_tag = (ledger_entries > 0).then(|| format!("L{ledger_entries}"));
                epochs.push(EpProj {
                    epoch,
                    icon: "✂",
                    turns: 0,
                    steps: 0,
                    ledger_tag,
                    active: true,
                    children: Vec::new(),
                });
            }
            _ => {}
        }
    }

    Value::Array(
        epochs
            .into_iter()
            .map(|ep| {
                json!({
                    "epoch": ep.epoch,
                    "icon": ep.icon,
                    "turns": ep.turns,
                    "steps": ep.steps,
                    "ledger_tag": ep.ledger_tag,
                    "active": ep.active,
                    "children": ep.children,
                })
            })
            .collect(),
    )
}

fn run_observed_turn(
    session: &mut Session,
    client: &ResponsesClient,
    name: &str,
    cfg: &GatewayConfig,
    prompt_id: Option<usize>,
    observer: &mut JsonlObserver,
) {
    let started = Instant::now();
    observer.emit_run_start(name, &cfg.model, cfg.context_window);
    let res = match prompt_id {
        Some(id) => session.run_inbox_prompt(client, id, observer),
        None => session.run_observed(client, None, observer, &mut || None),
    };
    let wall_ms = started.elapsed().as_millis();
    match res {
        Ok(_) => observer.emit_run_end("ok", None, wall_ms),
        Err(err) => observer.emit_run_end("error", Some(&err), wall_ms),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projects_conversation_replay_from_journal_events() {
        let dir = tempfile::tempdir().unwrap();
        let mut session = Session::open(dir.path(), "replay", Options::default()).unwrap();
        session.journal.append(1, "user", json!({"text": "hello"})).unwrap();
        session.journal.append(1, "steer", json!({"text": "focus on tests"})).unwrap();
        session.journal.append(1, "model_response", json!({"final_text": "done!"})).unwrap();

        let replay = project_conversation_replay(&session);
        assert_eq!(replay.len(), 3);
        assert_eq!(replay[0], json!({"role": "user", "text": "hello"}));
        assert_eq!(replay[1], json!({"role": "steer", "text": "focus on tests"}));
        assert_eq!(replay[2], json!({"role": "assistant", "text": "done!"}));
    }

    /// A cold start with no live session must still project the timeline from disk:
    /// that is what replaces the deleted in-memory replay ring.
    #[test]
    fn projects_timeline_from_a_finished_journal_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut session = Session::open(dir.path(), "cold", Options::default()).unwrap();
            session.journal.append(1, "user", json!({"text": "do the thing"})).unwrap();
        }

        let epochs = project_timeline_on_disk(dir.path(), "cold").unwrap();
        let epochs = epochs.as_array().expect("epoch array");
        assert_eq!(epochs.len(), 1);
        let children = epochs[0]["children"].as_array().expect("children");
        assert_eq!(children[0]["kind"], json!("run_start"));
        assert_eq!(children[0]["seq"], json!(1));
    }

    #[test]
    fn timeline_on_disk_surfaces_missing_sessions_as_errors() {
        let dir = tempfile::tempdir().unwrap();
        assert!(project_timeline_on_disk(dir.path(), "never-existed").is_err());
    }
}

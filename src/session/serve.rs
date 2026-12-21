use super::branch::{branch_session, read_branch_info};
use super::events_out::{EventSink, JsonlObserver};
use super::handoff;
use super::inbox::InputInbox;
use super::journal::{self, Event};
use super::manage::{
    self, child_branch_summaries_by_event, child_branches_by_event, create_session,
    delete_session, generate_branch_name, list_sessions, read_meta_file, rename_session,
    update_session_meta, validate_session_name, write_last_session, BranchSummary, MetaPatch,
};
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
use std::sync::{mpsc, Arc, Mutex};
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
        #[serde(default)]
        switch: bool,
    },
    Inspect { result_ref: String },
    ListSessions {
        #[serde(default)]
        include_archived: bool,
    },
    SwitchSession {
        name: String,
        #[serde(default)]
        create: bool,
    },
    NewSession {
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        prefix: Option<String>,
        #[serde(default)]
        title: Option<String>,
    },
    RenameSession {
        #[serde(default)]
        old_name: Option<String>,
        new_name: String,
    },
    UpdateSession {
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        pinned: Option<bool>,
        #[serde(default)]
        archived: Option<bool>,
        #[serde(default)]
        switch_away: bool,
    },
    DeleteSession {
        name: String,
        #[serde(default)]
        force: bool,
    },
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
        switch: bool,
    },
    ListSessions {
        include_archived: bool,
    },
    SwitchSession {
        name: String,
        create: bool,
    },
    NewSession {
        name: Option<String>,
        prefix: Option<String>,
        title: Option<String>,
    },
    RenameSession {
        old_name: Option<String>,
        new_name: String,
    },
    UpdateSession {
        name: Option<String>,
        patch: MetaPatch,
        switch_away: bool,
    },
    DeleteSession {
        name: String,
        force: bool,
    },
    Exit,
}

struct ActiveSlot {
    name: String,
    inbox: Option<InputInbox>,
    cancel: Arc<AtomicBool>,
}

/// Handle to an in-process session worker thread used by `source_harness-tui`.
/// Communicates directly via `mpsc::channel` and a shared `ActiveSlot` (holding
/// the active inbox and cancel flag) — no TCP socket, daemon PID file, or system
/// tray host required.
pub struct InProcessHandle {
    slot: Arc<Mutex<ActiveSlot>>,
    sender: mpsc::Sender<Result<LoopSignal, String>>,
    root: PathBuf,
    sink: EventSink,
}

impl InProcessHandle {
    pub fn send_prompt(&self, text: &str) -> Result<(), String> {
        if text.trim().is_empty() {
            return Ok(());
        }
        let inbox = {
            let guard = self
                .slot
                .lock()
                .map_err(|_| "Active session slot lock poisoned".to_owned())?;
            guard
                .inbox
                .clone()
                .ok_or_else(|| "Session is currently switching; retry in a moment.".to_owned())?
        };
        inbox.accept(text.to_owned(), false)?;
        self.sender
            .send(Ok(LoopSignal::Prompt))
            .map_err(|_| "Session worker is closed".to_owned())
    }

    pub fn send_steer(&self, text: &str) -> Result<(), String> {
        if text.trim().is_empty() {
            return Ok(());
        }
        let inbox = {
            let guard = self
                .slot
                .lock()
                .map_err(|_| "Active session slot lock poisoned".to_owned())?;
            guard
                .inbox
                .clone()
                .ok_or_else(|| "Session is currently switching; retry in a moment.".to_owned())?
        };
        inbox.accept(text.to_owned(), true)?;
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
        if let Ok(guard) = self.slot.lock() {
            guard.cancel.store(true, Ordering::Relaxed);
        }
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
        switch: bool,
    ) -> Result<(), String> {
        self.sender
            .send(Ok(LoopSignal::Branch {
                from_event,
                name: name.to_owned(),
                lesson: lesson.map(str::to_owned),
                restore: !no_restore,
                switch,
            }))
            .map_err(|_| "Session worker is closed".to_owned())
    }

    pub fn send_list_sessions(&self, include_archived: bool) -> Result<(), String> {
        self.sender
            .send(Ok(LoopSignal::ListSessions { include_archived }))
            .map_err(|_| "Session worker is closed".to_owned())
    }

    pub fn send_switch_session(&self, name: &str, create: bool) -> Result<(), String> {
        self.sender
            .send(Ok(LoopSignal::SwitchSession {
                name: name.to_owned(),
                create,
            }))
            .map_err(|_| "Session worker is closed".to_owned())
    }

    pub fn send_new_session(
        &self,
        name: Option<&str>,
        prefix: Option<&str>,
        title: Option<&str>,
    ) -> Result<(), String> {
        self.sender
            .send(Ok(LoopSignal::NewSession {
                name: name.map(str::to_owned),
                prefix: prefix.map(str::to_owned),
                title: title.map(str::to_owned),
            }))
            .map_err(|_| "Session worker is closed".to_owned())
    }

    pub fn send_rename_session(
        &self,
        old_name: Option<&str>,
        new_name: &str,
    ) -> Result<(), String> {
        self.sender
            .send(Ok(LoopSignal::RenameSession {
                old_name: old_name.map(str::to_owned),
                new_name: new_name.to_owned(),
            }))
            .map_err(|_| "Session worker is closed".to_owned())
    }

    pub fn send_update_session(
        &self,
        name: Option<&str>,
        patch: MetaPatch,
        switch_away: bool,
    ) -> Result<(), String> {
        self.sender
            .send(Ok(LoopSignal::UpdateSession {
                name: name.map(str::to_owned),
                patch,
                switch_away,
            }))
            .map_err(|_| "Session worker is closed".to_owned())
    }

    pub fn send_delete_session(&self, name: &str, force: bool) -> Result<(), String> {
        self.sender
            .send(Ok(LoopSignal::DeleteSession {
                name: name.to_owned(),
                force,
            }))
            .map_err(|_| "Session worker is closed".to_owned())
    }

    pub fn send_inspect(&self, result_ref: &str) {
        let name = self
            .slot
            .lock()
            .map(|g| g.name.clone())
            .unwrap_or_else(|_| "default".to_owned());
        let obs = JsonlObserver::new(self.sink.clone(), None);
        let res = inspect(&self.root, &name, Some(result_ref), None);
        obs.emit_inspect_result(result_ref, res);
    }

    pub fn shutdown(&self) {
        self.send_cancel();
        let _ = self.sender.send(Ok(LoopSignal::Exit));
    }
}

impl Drop for InProcessHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn emit_session_ready_rich(
    observer: &JsonlObserver,
    session: &Session,
    name: &str,
    cfg: &GatewayConfig,
    renamed_from: Option<&str>,
) {
    let cwd_display = session.ctx.root().to_string_lossy().into_owned();
    let meta = read_meta_file(session.journal.dir());
    let branch = read_branch_info(session.journal.dir());
    observer.emit_event(
        "session_ready",
        json!({
            "session": name,
            "cwd": cwd_display,
            "model": cfg.model,
            "context_window": cfg.context_window,
            "max_turns": cfg.max_turns,
            "rot_gc_pct": cfg.rot_gc_pct,
            "title": meta.title,
            "parent_session": branch.map(|b| b.parent_session),
            "renamed_from": renamed_from,
        }),
    );
}

fn emit_session_list(
    observer: &JsonlObserver,
    root: &Path,
    active_name: &str,
    include_archived: bool,
) {
    let sessions = list_sessions(root, include_archived).unwrap_or_default();
    observer.emit_event(
        "session_list",
        json!({
            "active": active_name,
            "sessions": sessions,
        }),
    );
}

fn emit_session_action(observer: &JsonlObserver, action: &str, status: &str, detail: Value) {
    observer.emit_event(
        "session_action",
        json!({
            "action": action,
            "status": status,
            "detail": detail,
        }),
    );
}

fn emit_initial_session_state(
    root: &Path,
    session: &Session,
    name: &str,
    cfg: &GatewayConfig,
    observer: &JsonlObserver,
) {
    emit_session_ready_rich(observer, session, name, cfg, None);
    if !session.journal.events.is_empty() {
        observer.emit_timeline_snapshot(project_timeline_epochs(root, name, session));
        let replay = project_conversation_replay(session);
        if !replay.is_empty() {
            observer.emit_history_replay(Value::Array(replay));
        }
    }
    for warning in session.startup_warnings() {
        observer.emit_notice("warn", &warning);
    }
}

/// Opens a session on the calling thread (so lock/config errors surface immediately),
/// replays durable disk history from `session.db`, and spawns the session worker thread.
pub fn spawn_in_process(
    root: PathBuf,
    name: String,
    commands: Commands,
    cfg: GatewayConfig,
    sink: EventSink,
) -> Result<InProcessHandle, String> {
    let session = Session::open(&root, &name, Options { commands: commands.clone() })?;
    let worker_root = session.ctx.root().to_path_buf();
    let _ = write_last_session(&worker_root, &name);
    let client = ResponsesClient::new(cfg.clone());
    let mut observer = JsonlObserver::with_streaming(sink.clone(), None);
    emit_initial_session_state(&worker_root, &session, &name, &cfg, &observer);

    let (sender, input) = mpsc::channel();
    let slot = Arc::new(Mutex::new(ActiveSlot {
        name: name.clone(),
        inbox: Some(session.input_inbox()),
        cancel: session.cancel_handle(),
    }));
    let worker_slot = slot.clone();
    let handle_root = worker_root.clone();

    thread::spawn(move || {
        let _ = run_session_loop(
            session,
            &client,
            &worker_root,
            name,
            commands,
            &cfg,
            &worker_slot,
            &input,
            &mut observer,
        );
    });

    Ok(InProcessHandle {
        slot,
        sender,
        root: handle_root,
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
    let session = Session::open(root, name, Options { commands: commands.clone() })?;
    let worker_root = session.ctx.root().to_path_buf();
    let _ = write_last_session(&worker_root, name);
    let client = ResponsesClient::new(cfg.clone());
    let sink = EventSink::stdout();
    let mut observer = JsonlObserver::with_streaming(sink.clone(), None);
    emit_initial_session_state(&worker_root, &session, name, cfg, &observer);

    let (sender, input) = mpsc::channel();
    let slot = Arc::new(Mutex::new(ActiveSlot {
        name: name.to_owned(),
        inbox: Some(session.input_inbox()),
        cancel: session.cancel_handle(),
    }));
    let reader_slot = slot.clone();
    let inspect_root = worker_root.clone();
    let reader_sink = sink.clone();

    thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else {
                if let Ok(g) = reader_slot.lock() {
                    g.cancel.store(true, Ordering::Relaxed);
                }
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
                    if let Ok(g) = reader_slot.lock() {
                        g.cancel.store(true, Ordering::Relaxed);
                    }
                    let _ = sender.send(Ok(LoopSignal::Exit));
                    break;
                }
                ServeCommand::Cancel => {
                    if let Ok(g) = reader_slot.lock() {
                        g.cancel.store(true, Ordering::Relaxed);
                    }
                    continue;
                }
                ServeCommand::Inspect { result_ref } => {
                    let cur_name = reader_slot
                        .lock()
                        .map(|g| g.name.clone())
                        .unwrap_or_else(|_| "default".to_owned());
                    let obs = JsonlObserver::new(reader_sink.clone(), None);
                    let res = inspect(&inspect_root, &cur_name, Some(&result_ref), None);
                    obs.emit_inspect_result(&result_ref, res);
                    continue;
                }
                ServeCommand::Prompt { text } => {
                    if text.trim().is_empty() {
                        continue;
                    }
                    let inbox = reader_slot.lock().ok().and_then(|g| g.inbox.clone());
                    let Some(inbox) = inbox else {
                        let obs = JsonlObserver::new(reader_sink.clone(), None);
                        emit_session_action(
                            &obs,
                            "prompt",
                            "error",
                            json!({"error": "Session is switching; retry."}),
                        );
                        continue;
                    };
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
                    let inbox = reader_slot.lock().ok().and_then(|g| g.inbox.clone());
                    let Some(inbox) = inbox else {
                        let obs = JsonlObserver::new(reader_sink.clone(), None);
                        emit_session_action(
                            &obs,
                            "steer",
                            "error",
                            json!({"error": "Session is switching; retry."}),
                        );
                        continue;
                    };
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
                    switch,
                } => LoopSignal::Branch {
                    from_event,
                    name,
                    lesson,
                    restore: !no_restore,
                    switch,
                },
                ServeCommand::ListSessions { include_archived } => {
                    LoopSignal::ListSessions { include_archived }
                }
                ServeCommand::SwitchSession { name, create } => {
                    LoopSignal::SwitchSession { name, create }
                }
                ServeCommand::NewSession {
                    name,
                    prefix,
                    title,
                } => LoopSignal::NewSession {
                    name,
                    prefix,
                    title,
                },
                ServeCommand::RenameSession { old_name, new_name } => {
                    LoopSignal::RenameSession { old_name, new_name }
                }
                ServeCommand::UpdateSession {
                    name,
                    title,
                    pinned,
                    archived,
                    switch_away,
                } => LoopSignal::UpdateSession {
                    name,
                    patch: MetaPatch {
                        title: title.map(|t| {
                            let tr = t.trim().to_owned();
                            (!tr.is_empty()).then_some(tr)
                        }),
                        pinned,
                        archived,
                    },
                    switch_away,
                },
                ServeCommand::DeleteSession { name, force } => {
                    LoopSignal::DeleteSession { name, force }
                }
            };
            if sender.send(Ok(signal)).is_err() {
                break;
            }
        }
    });

    run_session_loop(
        session,
        &client,
        &worker_root,
        name.to_owned(),
        commands,
        cfg,
        &slot,
        &input,
        &mut observer,
    )
}

/// Drops the active session and its `ActiveSlot::inbox` clone so every OS file handle
/// (`session.db`, `inbox.jsonl`, `session.lock`, `workspace.lock`) is released
/// before opening a different session or mutating the session directory on disk.
fn release_active_session(session: &mut Option<Session>, slot: &Arc<Mutex<ActiveSlot>>) {
    if let Ok(mut guard) = slot.lock() {
        guard.inbox = None;
    }
    drop(session.take());
}

fn install_active_session(
    session_slot: &mut Option<Session>,
    slot: &Arc<Mutex<ActiveSlot>>,
    new_session: Session,
    new_name: &str,
) {
    let inbox = new_session.input_inbox();
    let cancel = new_session.cancel_handle();
    if let Ok(mut guard) = slot.lock() {
        guard.name = new_name.to_owned();
        guard.inbox = Some(inbox);
        guard.cancel = cancel;
    }
    *session_slot = Some(new_session);
}

#[allow(clippy::too_many_arguments)]
fn hot_switch_session(
    session_slot: &mut Option<Session>,
    current_name: &mut String,
    target_name: &str,
    root: &Path,
    commands: &Commands,
    cfg: &GatewayConfig,
    slot: &Arc<Mutex<ActiveSlot>>,
    observer: &JsonlObserver,
    include_archived: bool,
) -> Result<(), String> {
    validate_session_name(target_name)?;
    let prev_name = current_name.clone();
    release_active_session(session_slot, slot);
    match Session::open(root, target_name, Options { commands: commands.clone() }) {
        Ok(new_session) => {
            *current_name = target_name.to_owned();
            let _ = write_last_session(root, current_name);
            install_active_session(session_slot, slot, new_session, current_name);
            if let Some(s) = session_slot.as_ref() {
                emit_initial_session_state(root, s, current_name, cfg, observer);
            }
            emit_session_list(observer, root, current_name, include_archived);
            Ok(())
        }
        Err(err) => {
            if let Ok(restored) = Session::open(root, &prev_name, Options { commands: commands.clone() }) {
                install_active_session(session_slot, slot, restored, &prev_name);
            }
            Err(err)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_session_loop(
    initial_session: Session,
    client: &ResponsesClient,
    root: &Path,
    initial_name: String,
    commands: Commands,
    cfg: &GatewayConfig,
    slot: &Arc<Mutex<ActiveSlot>>,
    input: &mpsc::Receiver<Result<LoopSignal, String>>,
    observer: &mut JsonlObserver,
) -> Result<(), String> {
    let mut session_slot = Some(initial_session);
    let mut name = initial_name;
    let mut last_include_archived = false;
    let mut paused_on_error = false;

    if let Some(session) = session_slot.as_mut() {
        if session.is_pending()? && (!session.is_loop_paused()? || session.has_inbox_steering()?) {
            paused_on_error = !run_observed_turn(session, client, &name, cfg, None, false, observer);
        }
    }

    loop {
        if !paused_on_error {
            if let Some(session) = session_slot.as_mut() {
                if let Some(id) = session.next_inbox_prompt()? {
                    if run_observed_turn(session, client, &name, cfg, Some(id), false, observer) {
                        continue;
                    }
                    // Stop auto-retrying an unconsumed prompt after an error (e.g.
                    // workspace file-limit exceeded or unreachable gateway) and wait
                    // for the next explicit user signal.
                    paused_on_error = true;
                }
            }
        }
        let Ok(sig) = input.recv() else { break };
        let signal = sig?;
        match signal {
            LoopSignal::Exit => break,
            LoopSignal::Prompt => {
                paused_on_error = false;
                // A prompt that arrives while a run is pending used to sit in
                // the inbox forever: `next_inbox_prompt` refuses to start a new
                // run, and nothing resumed the old one. Treat it as steering
                // for the pending run so "继续" actually continues.
                if let Some(session) = session_slot.as_mut() {
                    if session.is_pending()? && !run_observed_turn(session, client, &name, cfg, None, true, observer) {
                        paused_on_error = true;
                    }
                }
            }
            LoopSignal::Resume => {
                paused_on_error = false;
                if let Some(session) = session_slot.as_mut() {
                    if !run_observed_turn(session, client, &name, cfg, None, false, observer) {
                        paused_on_error = true;
                    }
                }
            }
            LoopSignal::Correction => {
                let has_steer = session_slot
                    .as_ref()
                    .map(|s| s.has_inbox_steering())
                    .transpose()?
                    .unwrap_or(false);
                if has_steer {
                    paused_on_error = false;
                    if let Some(session) = session_slot.as_mut() {
                        if !run_observed_turn(session, client, &name, cfg, None, false, observer) {
                            paused_on_error = true;
                        }
                    }
                }
            }
            LoopSignal::Handoff(note) => {
                if let Some(session) = session_slot.as_mut() {
                    match handoff::perform_manual_with_client(session, client, note.as_deref(), observer) {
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
                    }
                }
            }
            LoopSignal::Rollback { to_event, dry_run } => {
                if let Some(session) = session_slot.as_mut() {
                    let run = session.checkpoint().map(|cp| cp.run.max(1)).unwrap_or(1);
                    let op = if dry_run {
                        format!("{run}.0.rb{to_event}.dry")
                    } else {
                        format!("{run}.0.rb{to_event}")
                    };
                    let action = if dry_run { "rollback_preview" } else { "rollback" };
                    let _workspace_guard = if dry_run {
                        None
                    } else {
                        match super::lock::acquire(
                            &session.ctx.root().join(".sourceharness/workspace.lock"),
                            super::lock::RUN_WAIT,
                        ) {
                            Ok(guard) => Some(guard),
                            Err(err) => {
                                observer.emit_timeline_action(
                                    action,
                                    "error",
                                    json!({"error": format!("Workspace already has an active SourceHarness run: {}", err.describe())}),
                                );
                                continue;
                            }
                        }
                    };
                    match rollback::run(
                        &session.ctx,
                        &mut session.journal,
                        run,
                        &op,
                        // `initiated_by` is the marker the next `checkpoint()` reads to tell
                        // this user-triggered rollback apart from the model's own tool call.
                        &json!({"to_event": to_event, "dry_run": dry_run, "initiated_by": "user"}),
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
            }
            LoopSignal::Branch {
                from_event,
                name: requested_name,
                lesson,
                restore,
                switch,
            } => {
                let actual_name = match generate_branch_name(root, &requested_name) {
                    Ok(n) => n,
                    Err(err) => {
                        observer.emit_timeline_action("branch", "error", json!({"error": err}));
                        continue;
                    }
                };
                match branch_session(
                    root,
                    &name,
                    &actual_name,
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
                        if switch {
                            paused_on_error = false;
                            match hot_switch_session(
                                &mut session_slot,
                                &mut name,
                                &actual_name,
                                root,
                                &commands,
                                cfg,
                                slot,
                                observer,
                                last_include_archived,
                            ) {
                                Ok(()) => emit_session_action(
                                    observer,
                                    "switch",
                                    "ok",
                                    json!({"session": name, "from_branch": true}),
                                ),
                                Err(err) => emit_session_action(
                                    observer,
                                    "switch",
                                    "error",
                                    json!({"error": err}),
                                ),
                            }
                        } else {
                            emit_session_list(observer, root, &name, last_include_archived);
                        }
                    }
                    Err(err) => {
                        observer.emit_timeline_action("branch", "error", json!({"error": err}));
                    }
                }
            }
            LoopSignal::ListSessions { include_archived } => {
                last_include_archived = include_archived;
                emit_session_list(observer, root, &name, include_archived);
            }
            LoopSignal::SwitchSession {
                name: target,
                create,
            } => {
                if target == name {
                    emit_session_action(
                        observer,
                        "switch",
                        "ok",
                        json!({"session": name, "unchanged": true}),
                    );
                    continue;
                }
                if let Err(err) = validate_session_name(&target) {
                    emit_session_action(observer, "switch", "error", json!({"error": err}));
                    continue;
                }
                let target_dir = root.join(".sourceharness").join("sessions").join(&target);
                if !target_dir.is_dir() && !create {
                    emit_session_action(
                        observer,
                        "switch",
                        "error",
                        json!({"error": format!("Session `{target}` does not exist.")}),
                    );
                    continue;
                }
                paused_on_error = false;
                match hot_switch_session(
                    &mut session_slot,
                    &mut name,
                    &target,
                    root,
                    &commands,
                    cfg,
                    slot,
                    observer,
                    last_include_archived,
                ) {
                    Ok(()) => emit_session_action(
                        observer,
                        "switch",
                        "ok",
                        json!({"session": name}),
                    ),
                    Err(err) => emit_session_action(
                        observer,
                        "switch",
                        "error",
                        json!({"error": err}),
                    ),
                }
            }
            LoopSignal::NewSession {
                name: req_name,
                prefix,
                title,
            } => {
                match create_session(
                    root,
                    req_name.as_deref(),
                    prefix.as_deref(),
                    title.as_deref(),
                    false,
                ) {
                    Ok(summary) => {
                        paused_on_error = false;
                        match hot_switch_session(
                            &mut session_slot,
                            &mut name,
                            &summary.name,
                            root,
                            &commands,
                            cfg,
                            slot,
                            observer,
                            last_include_archived,
                        ) {
                            Ok(()) => emit_session_action(
                                observer,
                                "new",
                                "ok",
                                json!({"session": name, "title": summary.title}),
                            ),
                            Err(err) => emit_session_action(
                                observer,
                                "new",
                                "error",
                                json!({"error": err}),
                            ),
                        }
                    }
                    Err(err) => {
                        emit_session_action(observer, "new", "error", json!({"error": err}));
                    }
                }
            }
            LoopSignal::RenameSession { old_name, new_name } => {
                let target_old = old_name.unwrap_or_else(|| name.clone());
                if target_old == name {
                    release_active_session(&mut session_slot, slot);
                    match rename_session(root, &target_old, &new_name) {
                        Ok(summary) => {
                            match Session::open(root, &summary.name, Options { commands: commands.clone() }) {
                                Ok(reopened) => {
                                    name = summary.name.clone();
                                    let _ = write_last_session(root, &name);
                                    install_active_session(&mut session_slot, slot, reopened, &name);
                                    if let Some(s) = session_slot.as_ref() {
                                        emit_session_ready_rich(observer, s, &name, cfg, Some(&target_old));
                                    }
                                    emit_session_list(observer, root, &name, last_include_archived);
                                    emit_session_action(
                                        observer,
                                        "rename",
                                        "ok",
                                        json!({"old_name": target_old, "new_name": name}),
                                    );
                                }
                                Err(err) => {
                                    emit_session_action(
                                        observer,
                                        "rename",
                                        "error",
                                        json!({"error": err}),
                                    );
                                }
                            }
                        }
                        Err(err) => {
                            if let Ok(restored) =
                                Session::open(root, &target_old, Options { commands: commands.clone() })
                            {
                                install_active_session(&mut session_slot, slot, restored, &target_old);
                            }
                            emit_session_action(observer, "rename", "error", json!({"error": err}));
                        }
                    }
                } else {
                    match rename_session(root, &target_old, &new_name) {
                        Ok(summary) => {
                            emit_session_list(observer, root, &name, last_include_archived);
                            emit_session_action(
                                observer,
                                "rename",
                                "ok",
                                json!({"old_name": target_old, "new_name": summary.name}),
                            );
                        }
                        Err(err) => {
                            emit_session_action(observer, "rename", "error", json!({"error": err}));
                        }
                    }
                }
            }
            LoopSignal::UpdateSession {
                name: target_opt,
                patch,
                switch_away,
            } => {
                let target = target_opt.unwrap_or_else(|| name.clone());
                let archiving_active = switch_away && target == name && patch.archived == Some(true);
                match update_session_meta(root, &target, patch) {
                    Ok(summary) => {
                        if archiving_active {
                            let next = list_sessions(root, false)
                                .ok()
                                .and_then(|v| v.into_iter().find(|s| s.name != target))
                                .map(|s| s.name)
                                .unwrap_or_else(|| "default".to_owned());
                            let next = if next == target {
                                manage::generate_session_name(root, None).unwrap_or_else(|_| "default".to_owned())
                            } else {
                                next
                            };
                            paused_on_error = false;
                            let _ = hot_switch_session(
                                &mut session_slot,
                                &mut name,
                                &next,
                                root,
                                &commands,
                                cfg,
                                slot,
                                observer,
                                last_include_archived,
                            );
                        } else {
                            if target == name {
                                if let Some(s) = session_slot.as_ref() {
                                    emit_session_ready_rich(observer, s, &name, cfg, None);
                                }
                            }
                            emit_session_list(observer, root, &name, last_include_archived);
                        }
                        emit_session_action(
                            observer,
                            "update",
                            "ok",
                            serde_json::to_value(&summary).unwrap_or_else(|_| json!({})),
                        );
                    }
                    Err(err) => {
                        emit_session_action(observer, "update", "error", json!({"error": err}));
                    }
                }
            }
            LoopSignal::DeleteSession {
                name: target,
                force,
            } => {
                if target == name {
                    release_active_session(&mut session_slot, slot);
                    match delete_session(root, &target, force) {
                        Ok(report) => {
                            let fallback = report
                                .next_session
                                .clone()
                                .unwrap_or_else(|| "default".to_owned());
                            paused_on_error = false;
                            match Session::open(root, &fallback, Options { commands: commands.clone() }) {
                                Ok(new_session) => {
                                    name = fallback;
                                    let _ = write_last_session(root, &name);
                                    install_active_session(&mut session_slot, slot, new_session, &name);
                                    if let Some(s) = session_slot.as_ref() {
                                        emit_initial_session_state(root, s, &name, cfg, observer);
                                    }
                                    emit_session_list(observer, root, &name, last_include_archived);
                                    emit_session_action(
                                        observer,
                                        "delete",
                                        "ok",
                                        serde_json::to_value(&report).unwrap_or_else(|_| json!({})),
                                    );
                                }
                                Err(err) => {
                                    emit_session_action(
                                        observer,
                                        "delete",
                                        "error",
                                        json!({"error": err}),
                                    );
                                }
                            }
                        }
                        Err(err) => {
                            if let Ok(restored) =
                                Session::open(root, &target, Options { commands: commands.clone() })
                            {
                                install_active_session(&mut session_slot, slot, restored, &target);
                            }
                            emit_session_action(observer, "delete", "error", json!({"error": err}));
                        }
                    }
                } else {
                    match delete_session(root, &target, force) {
                        Ok(report) => {
                            emit_session_list(observer, root, &name, last_include_archived);
                            emit_session_action(
                                observer,
                                "delete",
                                "ok",
                                serde_json::to_value(&report).unwrap_or_else(|_| json!({})),
                            );
                        }
                        Err(err) => {
                            emit_session_action(observer, "delete", "error", json!({"error": err}));
                        }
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
/// epoch tree so cold starts hydrate the full timeline from disk (including sibling
/// child branch badges).
fn project_timeline_epochs(root: &Path, name: &str, session: &Session) -> Value {
    let branches = child_branches_by_event(root, name);
    let branch_meta = child_branch_summaries_by_event(root, name);
    project_timeline_from_events(&session.journal.events, &branches, &branch_meta)
}

/// Reads a finished session's journal straight off disk and projects the same epoch
/// tree the TUI shows, with no session worker, daemon, or socket involved.
pub fn project_timeline_on_disk(root: &Path, name: &str) -> Result<Value, String> {
    let ctx = crate::workspace::WorkspaceContext::new(crate::workspace::WorkspaceConfig::with_root(root))?;
    let dir = super::session_path(ctx.root(), name)?;
    let (events, _) = journal::read_events(&dir)?;
    let branches = child_branches_by_event(ctx.root(), name);
    let branch_meta = child_branch_summaries_by_event(ctx.root(), name);
    Ok(project_timeline_from_events(
        &events,
        &branches,
        &branch_meta,
    ))
}

fn project_timeline_from_events(
    events: &[Event],
    child_branches: &BTreeMap<usize, Vec<String>>,
    child_branch_meta: &BTreeMap<usize, Vec<BranchSummary>>,
) -> Value {
    struct EpProj {
        epoch: usize,
        icon: &'static str,
        turns: usize,
        steps: usize,
        ledger_tag: Option<String>,
        active: bool,
        children: Vec<Value>,
    }

    let branches_for = |seq: usize| -> Vec<String> {
        child_branches.get(&seq).cloned().unwrap_or_default()
    };
    let branch_meta_for = |seq: usize| -> Vec<BranchSummary> {
        child_branch_meta.get(&seq).cloned().unwrap_or_default()
    };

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
                        "branches": branches_for(e.seq),
                        "branch_meta": branch_meta_for(e.seq),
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
                        "branches": branches_for(e.seq),
                        "branch_meta": branch_meta_for(e.seq),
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
                        "branches": branches_for(e.seq),
                        "branch_meta": branch_meta_for(e.seq),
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
                        "branches": branches_for(e.seq),
                        "branch_meta": branch_meta_for(e.seq),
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
                        "branches": branches_for(e.seq),
                        "branch_meta": branch_meta_for(e.seq),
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
                        "branches": branches_for(e.seq),
                        "branch_meta": branch_meta_for(e.seq),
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
    continue_pending: bool,
    observer: &mut JsonlObserver,
) -> bool {
    let started = Instant::now();
    observer.emit_run_start(name, &cfg.model, cfg.context_window);
    let res = match (prompt_id, continue_pending) {
        (Some(id), _) => session.run_inbox_prompt(client, id, observer),
        (None, true) => session.continue_pending_observed(client, None, observer),
        (None, false) => session.run_observed(client, None, observer, &mut || None),
    };
    let wall_ms = started.elapsed().as_millis();
    match res {
        Ok(_) => {
            observer.emit_run_end("ok", None, wall_ms);
            true
        }
        Err(err) => {
            observer.emit_run_end("error", Some(&err), wall_ms);
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::time::Duration;

    struct VecSink(Arc<Mutex<Vec<u8>>>);
    impl Write for VecSink {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn parse_events(raw: &Arc<Mutex<Vec<u8>>>) -> Vec<Value> {
        let text = String::from_utf8(raw.lock().unwrap().clone()).unwrap();
        text.lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .collect()
    }

    fn wait_for_event(raw: &Arc<Mutex<Vec<u8>>>, pred: impl Fn(&Value) -> bool) -> Vec<Value> {
        for _ in 0..100 {
            let evs = parse_events(raw);
            if evs.iter().any(&pred) {
                return evs;
            }
            thread::sleep(Duration::from_millis(20));
        }
        parse_events(raw)
    }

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

    /// A cold start with no live session must still project the timeline from disk
    /// including sibling child branch badges.
    #[test]
    fn projects_timeline_from_a_finished_journal_on_disk_with_branches() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("x.txt"), "hello\n").unwrap();
        {
            let mut session = Session::open(dir.path(), "cold", Options::default()).unwrap();
            let ws_rev = super::super::validation::save_workspace(&session.ctx, &session.journal).unwrap();
            session
                .journal
                .append(1, "user", json!({"text": "do the thing", "workspace_revision_at_start": ws_rev}))
                .unwrap();
        }
        super::super::branch_session(
            dir.path(),
            "cold",
            "cold-branch",
            1,
            Some("keep the narrow path"),
            false,
        )
        .unwrap();
        // Reading the list populates the child's read-only meta cache, which is the source
        // for branch_meta steps; the projection itself must never need to open the child DB.
        manage::list_sessions(dir.path(), false).unwrap();

        let epochs = project_timeline_on_disk(dir.path(), "cold").unwrap();
        let epochs = epochs.as_array().expect("epoch array");
        assert_eq!(epochs.len(), 1);
        let children = epochs[0]["children"].as_array().expect("children");
        assert_eq!(children[0]["kind"], json!("run_start"));
        assert_eq!(children[0]["seq"], json!(1));
        assert_eq!(children[0]["branches"], json!(["cold-branch"]));
        assert_eq!(
            children[0]["branch_meta"][0]["name"],
            json!("cold-branch")
        );
        assert_eq!(
            children[0]["branch_meta"][0]["lesson"],
            json!("keep the narrow path")
        );
        assert!(
            children[0]["branch_meta"][0]["steps"]
                .as_u64()
                .unwrap_or(0)
                >= 1,
            "cached child event count must be projected as steps: {}",
            children[0]["branch_meta"]
        );
    }

    #[test]
    fn timeline_on_disk_surfaces_missing_sessions_as_errors() {
        let dir = tempfile::tempdir().unwrap();
        assert!(project_timeline_on_disk(dir.path(), "never-existed").is_err());
    }

    #[test]
    fn in_process_hot_switch_rename_and_delete_active_session_releases_handles() {
        let dir = tempfile::tempdir().unwrap();
        let raw = Arc::new(Mutex::new(Vec::new()));
        let sink = EventSink::writer(VecSink(raw.clone()));
        let cfg = GatewayConfig::default();

        let handle = spawn_in_process(
            dir.path().to_path_buf(),
            "alpha".to_owned(),
            Commands::default(),
            cfg,
            sink,
        )
        .unwrap();

        // Create and hot-switch into beta
        handle.send_new_session(Some("beta"), None, Some("Beta work")).unwrap();
        let evs = wait_for_event(&raw, |e| {
            e["event"] == "session_action" && e["action"] == "new" && e["status"] == "ok"
        });
        assert!(evs.iter().any(|e| e["event"] == "session_ready" && e["session"] == "beta"));
        assert_eq!(manage::read_last_session(dir.path()).as_deref(), Some("beta"));

        // Rename active session beta -> gamma (requires Windows handle drop!)
        handle.send_rename_session(None, "gamma").unwrap();
        let evs = wait_for_event(&raw, |e| {
            e["event"] == "session_action" && e["action"] == "rename" && e["status"] == "ok"
        });
        assert!(evs.iter().any(|e| e["event"] == "session_ready" && e["session"] == "gamma"));
        assert!(!dir.path().join(".sourceharness/sessions/beta").exists());
        assert!(dir.path().join(".sourceharness/sessions/gamma").is_dir());

        // Delete active session gamma -> automatically switches back to alpha
        handle.send_delete_session("gamma", true).unwrap();
        let evs = wait_for_event(&raw, |e| {
            e["event"] == "session_action" && e["action"] == "delete" && e["status"] == "ok"
        });
        assert!(!dir.path().join(".sourceharness/sessions/gamma").exists());
        assert!(evs.iter().rev().any(|e| e["event"] == "session_ready" && e["session"] == "alpha"));

        handle.shutdown();
    }

    #[test]
    fn projects_timeline_with_edit_and_exec_receipts() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("app.txt"), "v1\n").unwrap();
        {
            let mut session = Session::open(dir.path(), "steps", Options::default()).unwrap();
            let start_ws = super::super::validation::save_workspace(&session.ctx, &session.journal).unwrap();
            session
                .journal
                .append(1, "user", json!({"text": "check steps", "workspace_revision_at_start": start_ws}))
                .unwrap();
            let edit = super::super::compact::modify(
                &session.ctx,
                &mut session.journal,
                1,
                "1.1.1",
                "write",
                &json!({"path": "app.txt", "content": "v2\n"}),
            )
            .unwrap();
            assert_eq!(edit["status"], "ok");
            let after_ws = super::super::validation::save_workspace(&session.ctx, &session.journal).unwrap();
            session
                .journal
                .append(
                    1,
                    "exec_receipt",
                    json!({
                        "status": "ok",
                        "operation": "1.2.1",
                        "exit_code": 0,
                        "before_workspace_revision": start_ws,
                        "workspace_revision": after_ws,
                        "changed": ["app.txt"],
                    }),
                )
                .unwrap();
        }
        let epochs = project_timeline_on_disk(dir.path(), "steps").unwrap();
        let children = epochs[0]["children"].as_array().expect("timeline children");
        assert!(children.iter().any(|c| c["kind"] == "run_start"), "{children:?}");
        assert!(children.iter().any(|c| c["kind"] == "edit"), "{children:?}");
        assert!(children.iter().any(|c| c["kind"] == "exec_changed"), "{children:?}");
    }
}

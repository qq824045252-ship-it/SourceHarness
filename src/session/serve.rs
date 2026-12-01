use super::branch::branch_session_with_held_lock;
use super::events_out::{EventSink, JsonlObserver};
use super::handoff;
use super::journal::atomic_write_durable;
use super::rollback;
use super::{inspect, Commands, Options, Session};
use crate::budget::truncate_utf8_bytes;
use crate::transport::{GatewayConfig, ResponsesClient};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const MAX_REPLAY_EVENTS: usize = 512;
pub const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 1800;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServerRecord {
    pub pid: u32,
    pub port: u16,
    pub token: String,
    pub session: String,
    pub model: String,
    pub cwd: String,
    pub started_ms: u64,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
enum ServeCommand {
    Auth { token: String },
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
    Status,
    Detach,
    Shutdown,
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

fn server_record_path(root: &Path) -> PathBuf {
    root.join(".sourceharness").join("server.json")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn generate_token(pid: u32, port: u16) -> String {
    let mut hasher = Sha256::new();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    hasher.update(pid.to_le_bytes());
    hasher.update(port.to_le_bytes());
    hasher.update(nanos.to_le_bytes());
    hasher.update((&hasher as *const _ as usize).to_le_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

fn read_server_record(root: &Path) -> Option<ServerRecord> {
    let raw = fs::read_to_string(server_record_path(root)).ok()?;
    serde_json::from_str(&raw).ok()
}

fn remove_server_record_if_pid(root: &Path, pid: u32) {
    if let Some(rec) = read_server_record(root) {
        if rec.pid == pid {
            let _ = fs::remove_file(server_record_path(root));
        }
    }
}

/// Upper bound on one coalesced delta line. A pathological stream still has to
/// stay replayable without letting a single turn hold unbounded memory.
const MAX_COALESCED_BYTES: usize = 128 * 1024;

/// Appends `next_line` onto `prev_line` when both are streaming deltas of the
/// same turn and the same kind. Returns whether it merged.
fn try_coalesce_delta(prev_line: &mut String, next_line: &str) -> bool {
    let (Ok(mut prev), Ok(next)) = (
        serde_json::from_str::<Value>(prev_line),
        serde_json::from_str::<Value>(next_line),
    ) else {
        return false;
    };
    let ev = next["event"].as_str();
    if !matches!(ev, Some("text_delta" | "reasoning_delta")) {
        return false;
    }
    if prev["event"].as_str() != ev || prev["turn"] != next["turn"] {
        return false;
    }
    let (Some(p_delta), Some(n_delta)) = (prev["delta"].as_str(), next["delta"].as_str()) else {
        return false;
    };
    if p_delta.len() + n_delta.len() > MAX_COALESCED_BYTES {
        return false;
    }
    let mut merged = String::with_capacity(p_delta.len() + n_delta.len());
    merged.push_str(p_delta);
    merged.push_str(n_delta);
    prev["delta"] = json!(merged);
    let Ok(serialized) = serde_json::to_string(&prev) else {
        return false;
    };
    *prev_line = serialized;
    true
}

struct EventHub {
    session_ready: Option<String>,
    timeline_snapshot: Option<String>,
    history: VecDeque<String>,
    clients: Vec<(u64, mpsc::Sender<String>)>,
    next_client_id: u64,
}

impl EventHub {
    fn new() -> Self {
        Self {
            session_ready: None,
            timeline_snapshot: None,
            history: VecDeque::with_capacity(MAX_REPLAY_EVENTS),
            clients: Vec::new(),
            next_client_id: 1,
        }
    }

    fn push_line(&mut self, line: String) {
        if line.contains(r#""event":"session_ready""#) {
            self.session_ready = Some(line.clone());
        } else if line.contains(r#""event":"timeline_snapshot""#) {
            self.timeline_snapshot = Some(line.clone());
        } else {
            // Coalesce adjacent streaming deltas of the same turn into one history
            // slot instead of dropping them. A whole streamed turn then costs a
            // single replay slot, so it neither evicts structured timeline events
            // nor loses the text a re-attaching client has not read yet.
            let coalesced = self
                .history
                .back_mut()
                .is_some_and(|prev| try_coalesce_delta(prev, &line));
            if !coalesced {
                if self.history.len() >= MAX_REPLAY_EVENTS {
                    self.history.pop_front();
                }
                self.history.push_back(line.clone());
            }
        }
        self.clients.retain(|(_, tx)| tx.send(line.clone()).is_ok());
    }

    fn subscribe(&mut self) -> (Vec<String>, mpsc::Receiver<String>, u64) {
        let mut replay = Vec::with_capacity(self.history.len() + 2);
        if let Some(ready) = &self.session_ready {
            replay.push(ready.clone());
        }
        if let Some(snapshot) = &self.timeline_snapshot {
            replay.push(snapshot.clone());
        }
        replay.extend(self.history.iter().cloned());
        let (tx, rx) = mpsc::channel();
        let id = self.next_client_id;
        self.next_client_id += 1;
        self.clients.push((id, tx));
        (replay, rx, id)
    }

    /// Drops a subscriber by id. Without this a client that only ever read a
    /// status reply leaves a live channel behind, so `client_count` stays above
    /// zero and the idle timeout never fires.
    fn detach(&mut self, id: u64) {
        self.clients.retain(|(cid, _)| *cid != id);
    }

    fn client_count(&mut self) -> usize {
        self.clients.retain(|(_, tx)| tx.send(String::new()).is_ok());
        self.clients.len()
    }
}

/// Removes this connection from the hub on every return path, including the
/// early ones taken when the peer has already gone away.
struct ClientGuard {
    hub: Arc<Mutex<EventHub>>,
    id: u64,
}

impl Drop for ClientGuard {
    fn drop(&mut self) {
        if let Ok(mut hub) = self.hub.lock() {
            hub.detach(self.id);
        }
    }
}

struct HubWriter {
    hub: Arc<Mutex<EventHub>>,
    buf: String,
}

impl HubWriter {
    fn new(hub: Arc<Mutex<EventHub>>) -> Self {
        Self {
            hub,
            buf: String::new(),
        }
    }
}

impl Write for HubWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let s = String::from_utf8_lossy(data);
        self.buf.push_str(&s);
        while let Some(pos) = self.buf.find('\n') {
            let line = self.buf[..pos].trim_end_matches('\r').to_owned();
            self.buf.drain(..=pos);
            if !line.is_empty() {
                if let Ok(mut hub) = self.hub.lock() {
                    hub.push_line(line);
                }
            }
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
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
        observer.emit_timeline_snapshot(project_timeline_epochs(&session));
    }

    let (sender, input) = mpsc::channel();
    let inbox = session.input_inbox();
    let inspect_root = root.to_path_buf();
    let inspect_name = name.to_owned();
    let reader_sink = sink.clone();

    thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            let Ok(line) = line else {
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
                ServeCommand::Quit | ServeCommand::Shutdown | ServeCommand::Detach => {
                    let _ = sender.send(Ok(LoopSignal::Exit));
                    break;
                }
                ServeCommand::Auth { .. } | ServeCommand::Status => continue,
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

    run_session_loop(
        &mut session,
        &client,
        root,
        name,
        cfg,
        &input,
        &mut observer,
        None,
        0,
    )
}

/// Runs a per-workspace loopback TCP daemon (`127.0.0.1:0`) with token auth, multi-client
/// attach/detach replay, and optional idle timeout.
pub fn serve_daemon(
    root: &Path,
    name: &str,
    commands: Commands,
    cfg: &GatewayConfig,
    idle_timeout_secs: u64,
) -> Result<(), String> {
    // If an existing live daemon is already bound to this workspace, refuse duplicate start.
    if let Some(existing) = read_server_record(root) {
        if query_daemon_status(&existing).is_ok() {
            return Err(format!(
                "SourceHarness daemon is already running for this workspace (pid {}, port {}).",
                existing.pid, existing.port
            ));
        }
        let _ = fs::remove_file(server_record_path(root));
    }

    let mut session = Session::open(root, name, Options { commands })?;
    let client = ResponsesClient::new(cfg.clone());
    let hub = Arc::new(Mutex::new(EventHub::new()));
    let sink = EventSink::writer(HubWriter::new(hub.clone()));
    let mut observer = JsonlObserver::with_streaming(sink.clone(), None);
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
        observer.emit_timeline_snapshot(project_timeline_epochs(&session));
    }

    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| format!("Failed to bind loopback daemon socket: {e}"))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("Failed to read bound port: {e}"))?
        .port();
    let pid = std::process::id();
    let token = generate_token(pid, port);
    let record = ServerRecord {
        pid,
        port,
        token: token.clone(),
        session: name.to_owned(),
        model: cfg.model.clone(),
        cwd: cwd_display.clone(),
        started_ms: now_ms(),
    };
    let record_bytes = serde_json::to_vec_pretty(&record).map_err(|e| e.to_string())?;
    atomic_write_durable(&server_record_path(session.ctx.root()), &record_bytes)?;

    let (sender, input) = mpsc::channel();
    let inbox = session.input_inbox();
    let busy = Arc::new(AtomicBool::new(false));
    let accept_hub = hub.clone();
    let accept_root = session.ctx.root().to_path_buf();
    let accept_name = name.to_owned();
    let accept_sink = sink.clone();
    let accept_busy = busy.clone();
    let accept_record = record.clone();

    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            let hub_c = accept_hub.clone();
            let tx_c = sender.clone();
            let inbox_c = inbox.clone();
            let root_c = accept_root.clone();
            let name_c = accept_name.clone();
            let sink_c = accept_sink.clone();
            let busy_c = accept_busy.clone();
            let rec_c = accept_record.clone();
            thread::spawn(move || {
                handle_tcp_client(stream, hub_c, tx_c, inbox_c, root_c, name_c, sink_c, busy_c, rec_c);
            });
        }
    });

    let result = run_session_loop(
        &mut session,
        &client,
        root,
        name,
        cfg,
        &input,
        &mut observer,
        Some((&hub, &busy)),
        idle_timeout_secs,
    );
    remove_server_record_if_pid(session.ctx.root(), pid);
    result
}

#[allow(clippy::too_many_arguments)]
fn handle_tcp_client(
    stream: TcpStream,
    hub: Arc<Mutex<EventHub>>,
    sender: mpsc::Sender<Result<LoopSignal, String>>,
    inbox: super::inbox::InputInbox,
    root: PathBuf,
    name: String,
    sink: EventSink,
    busy: Arc<AtomicBool>,
    record: ServerRecord,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok(mut writer_stream) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut auth_line = String::new();
    if reader.read_line(&mut auth_line).unwrap_or(0) == 0 {
        return;
    }
    let authed = matches!(
        serde_json::from_str::<ServeCommand>(auth_line.trim()),
        Ok(ServeCommand::Auth { ref token }) if token == &record.token
    );
    if !authed {
        let _ = writeln!(writer_stream, r#"{{"status":"error","error":"unauthorized"}}"#);
        let _ = writer_stream.flush();
        return;
    }
    let _ = reader.get_ref().set_read_timeout(None);

    // Subscribe & replay buffered events before streaming live lines.
    let (replay, rx, client_id) = {
        let Ok(mut guard) = hub.lock() else { return };
        guard.subscribe()
    };
    let _client_guard = ClientGuard {
        hub: hub.clone(),
        id: client_id,
    };
    for line in replay {
        if writeln!(writer_stream, "{line}").is_err() {
            return;
        }
    }
    let _ = writer_stream.flush();

    let Ok(mut direct_reply) = writer_stream.try_clone() else {
        return;
    };
    thread::spawn(move || {
        while let Ok(line) = rx.recv() {
            if line.is_empty() {
                continue;
            }
            if writeln!(writer_stream, "{line}").is_err() {
                break;
            }
            let _ = writer_stream.flush();
        }
    });

    for line in reader.lines() {
        let Ok(line) = line else { break };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let cmd: ServeCommand = match serde_json::from_str(trimmed) {
            Ok(cmd) => cmd,
            Err(err) => {
                let obs = JsonlObserver::new(sink.clone(), None);
                obs.emit_timeline_action(
                    "parse",
                    "error",
                    json!({"error": format!("Invalid command JSON: {err}")}),
                );
                continue;
            }
        };
        let signal = match cmd {
            ServeCommand::Auth { .. } => continue,
            ServeCommand::Detach | ServeCommand::Quit => break,
            ServeCommand::Shutdown => {
                let _ = writeln!(direct_reply, r#"{{"status":"stopping"}}"#);
                let _ = direct_reply.flush();
                let _ = sender.send(Ok(LoopSignal::Exit));
                break;
            }
            ServeCommand::Status => {
                let clients = hub.lock().map(|mut h| h.client_count()).unwrap_or(0);
                let status_json = json!({
                    "status": "running",
                    "pid": record.pid,
                    "port": record.port,
                    "session": record.session,
                    "model": record.model,
                    "cwd": record.cwd,
                    "busy": busy.load(Ordering::Relaxed),
                    "clients": clients,
                    "started_ms": record.started_ms,
                });
                let _ = writeln!(direct_reply, "{status_json}");
                let _ = direct_reply.flush();
                continue;
            }
            ServeCommand::Inspect { result_ref } => {
                let obs = JsonlObserver::new(sink.clone(), None);
                let res = inspect(&root, &name, Some(&result_ref), None);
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
                name: bname,
                lesson,
                no_restore,
            } => LoopSignal::Branch {
                from_event,
                name: bname,
                lesson,
                restore: !no_restore,
            },
        };
        if sender.send(Ok(signal)).is_err() {
            break;
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_session_loop(
    session: &mut Session,
    client: &ResponsesClient,
    root: &Path,
    name: &str,
    cfg: &GatewayConfig,
    input: &mpsc::Receiver<Result<LoopSignal, String>>,
    observer: &mut JsonlObserver,
    daemon_state: Option<(&Arc<Mutex<EventHub>>, &Arc<AtomicBool>)>,
    idle_timeout_secs: u64,
) -> Result<(), String> {
    if session.is_pending()? && (!session.is_loop_paused()? || session.has_inbox_steering()?) {
        if let Some((_, busy)) = daemon_state {
            busy.store(true, Ordering::Relaxed);
        }
        run_observed_turn(session, client, name, cfg, None, observer);
        if let Some((_, busy)) = daemon_state {
            busy.store(false, Ordering::Relaxed);
        }
    }

    let mut last_active = Instant::now();
    loop {
        if let Some(id) = session.next_inbox_prompt()? {
            if let Some((_, busy)) = daemon_state {
                busy.store(true, Ordering::Relaxed);
            }
            run_observed_turn(session, client, name, cfg, Some(id), observer);
            if let Some((_, busy)) = daemon_state {
                busy.store(false, Ordering::Relaxed);
            }
            last_active = Instant::now();
            continue;
        }
        let signal = if idle_timeout_secs > 0 {
            match input.recv_timeout(Duration::from_secs(1)) {
                Ok(sig) => sig?,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let has_clients = daemon_state
                        .and_then(|(hub, _)| hub.lock().ok().map(|mut h| h.client_count() > 0))
                        .unwrap_or(false);
                    if has_clients {
                        last_active = Instant::now();
                    } else if last_active.elapsed() >= Duration::from_secs(idle_timeout_secs) {
                        break;
                    }
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            let Ok(sig) = input.recv() else { break };
            sig?
        };
        last_active = Instant::now();
        match signal {
            LoopSignal::Exit => break,
            LoopSignal::Resume => {
                if let Some((_, busy)) = daemon_state {
                    busy.store(true, Ordering::Relaxed);
                }
                run_observed_turn(session, client, name, cfg, None, observer);
                if let Some((_, busy)) = daemon_state {
                    busy.store(false, Ordering::Relaxed);
                }
            }
            LoopSignal::Correction if session.has_inbox_steering()? => {
                if let Some((_, busy)) = daemon_state {
                    busy.store(true, Ordering::Relaxed);
                }
                run_observed_turn(session, client, name, cfg, None, observer);
                if let Some((_, busy)) = daemon_state {
                    busy.store(false, Ordering::Relaxed);
                }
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
                match branch_session_with_held_lock(root, name, &branch_name, from_event, lesson.as_deref(), restore) {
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

/// Projects durable causal checkpoints from `session.journal.events` into a TUI-ready
/// epoch tree so cold starts and daemon re-attaches hydrate the full timeline.
fn project_timeline_epochs(session: &Session) -> Value {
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

    for e in &session.journal.events {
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
                    (e.data["before_workspace_revision"].as_str(), e.data["workspace_revision"].as_str()),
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
                        "detail": format!("exec `{cmd}` exit={exit_str}{} (#{})", if changed { " [changed files]" } else { "" }, e.seq),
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

fn connect_and_auth(record: &ServerRecord) -> Result<(BufReader<TcpStream>, TcpStream), String> {
    let addr = format!("127.0.0.1:{}", record.port);
    let stream = TcpStream::connect_timeout(
        &addr.parse().map_err(|e| format!("Invalid address {addr}: {e}"))?,
        Duration::from_secs(2),
    )
    .map_err(|e| format!("Cannot connect to daemon on {addr}: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let mut writer = stream.try_clone().map_err(|e| e.to_string())?;
    let auth = json!({"cmd": "auth", "token": record.token});
    writeln!(writer, "{auth}").map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())?;
    Ok((BufReader::new(stream), writer))
}

fn query_daemon_status(record: &ServerRecord) -> Result<Value, String> {
    let (mut reader, mut writer) = connect_and_auth(record)?;
    writeln!(writer, r#"{{"cmd":"status"}}"#).map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())?;
    let mut line = String::new();
    for _ in 0..(MAX_REPLAY_EVENTS + 16) {
        line.clear();
        if reader.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            break;
        }
        if let Ok(val) = serde_json::from_str::<Value>(line.trim()) {
            if val.get("status").and_then(Value::as_str) == Some("running") {
                return Ok(val);
            }
        }
    }
    Err("Daemon did not respond to status query.".to_owned())
}

/// Checks whether a process is still running, by pid.
#[cfg(windows)]
fn process_is_alive(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let mut code: u32 = 0;
        let queried = GetExitCodeProcess(handle, &mut code) != 0;
        CloseHandle(handle);
        queried && code == STILL_ACTIVE as u32
    }
}

/// Checks whether a process is still running, by pid.
#[cfg(unix)]
fn process_is_alive(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

/// Last-resort termination for a daemon that ignored the graceful shutdown.
#[cfg(windows)]
fn force_kill(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if handle.is_null() {
            return false;
        }
        let killed = TerminateProcess(handle, 1) != 0;
        CloseHandle(handle);
        killed
    }
}

/// Last-resort termination for a daemon that ignored the graceful shutdown.
#[cfg(unix)]
fn force_kill(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, libc::SIGKILL) == 0 }
}

/// Asks the daemon to exit and waits for its `stopping` acknowledgement.
///
/// Waiting for the ack is the whole point: the daemon replays its event buffer
/// as soon as the client authenticates, so a client that writes `shutdown` and
/// immediately drops the socket leaves that replay unread. Windows then resets
/// the connection, and the reset can discard the `shutdown` line before the
/// server thread reads it, producing a daemon that never learns it was told to
/// stop. Reading the ack keeps the socket alive until the command is consumed.
fn request_shutdown(record: &ServerRecord) -> Result<(), String> {
    let addr = format!("127.0.0.1:{}", record.port);
    let stream = TcpStream::connect_timeout(
        &addr.parse().map_err(|e| format!("Invalid address {addr}: {e}"))?,
        Duration::from_secs(2),
    )
    .map_err(|e| format!("Cannot connect to daemon on {addr}: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let mut writer = stream.try_clone().map_err(|e| e.to_string())?;
    let auth = json!({"cmd": "auth", "token": record.token});
    writeln!(writer, "{auth}").map_err(|e| e.to_string())?;
    writeln!(writer, r#"{{"cmd":"shutdown"}}"#).map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => {
                return Err("Daemon closed the connection before acknowledging shutdown.".to_owned())
            }
            Ok(_) => {}
            Err(err) => return Err(format!("Daemon did not acknowledge shutdown: {err}")),
        }
        let Ok(val) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if val.get("status").and_then(Value::as_str) == Some("stopping") {
            return Ok(());
        }
    }
}

pub fn serve_status(root: &Path) -> Result<Value, String> {
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let Some(record) = read_server_record(&canonical) else {
        return Ok(json!({"status": "stopped", "root": canonical}));
    };
    if let Ok(val) = query_daemon_status(&record) {
        return Ok(val);
    }
    // A silent daemon is not a dead daemon. Only claim `stopped` once the pid is
    // gone, otherwise the record file is the only thing that can still find it.
    if process_is_alive(record.pid) {
        return Ok(json!({
            "status": "unresponsive",
            "pid": record.pid,
            "port": record.port,
            "root": canonical,
            "hint": "Process is alive but did not answer a status query; try `serve stop`.",
        }));
    }
    let _ = fs::remove_file(server_record_path(&canonical));
    Ok(json!({"status": "stopped", "cleaned_stale_pid": record.pid, "root": canonical}))
}

const STOP_GRACE: Duration = Duration::from_secs(5);
const STOP_KILL_GRACE: Duration = Duration::from_secs(3);
const DAEMON_READY_TIMEOUT: Duration = Duration::from_secs(10);

pub fn serve_stop(root: &Path) -> Result<Value, String> {
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let Some(record) = read_server_record(&canonical) else {
        return Ok(json!({"status": "stopped", "was_running": false}));
    };
    let record_path = server_record_path(&canonical);

    if !process_is_alive(record.pid) {
        let _ = fs::remove_file(&record_path);
        return Ok(json!({
            "status": "stopped",
            "was_running": false,
            "cleaned_stale_pid": record.pid,
            "root": canonical,
        }));
    }

    let ack_error = request_shutdown(&record).err();
    let deadline = Instant::now() + STOP_GRACE;
    while Instant::now() < deadline {
        if !process_is_alive(record.pid) {
            let _ = fs::remove_file(&record_path);
            return Ok(json!({
                "status": "stopped",
                "was_running": true,
                "pid": record.pid,
                "root": canonical,
            }));
        }
        thread::sleep(Duration::from_millis(50));
    }

    // The process outlived the grace period, usually because its loop is inside a
    // turn. Escalate, but only after confirming the pid is still our daemon so a
    // recycled pid cannot get killed by mistake.
    let still_ours = query_daemon_status(&record)
        .map(|val| val.get("pid").and_then(Value::as_u64) == Some(u64::from(record.pid)))
        .unwrap_or(false);
    if !still_ours {
        return Err(format!(
            "Daemon pid {} is still running but no longer answers on port {}; kept {} for inspection.{}",
            record.pid,
            record.port,
            record_path.display(),
            ack_error.map(|e| format!(" Shutdown request failed: {e}.")).unwrap_or_default()
        ));
    }
    if !force_kill(record.pid) {
        return Err(format!(
            "Daemon pid {} ignored shutdown and could not be terminated; kept {}.",
            record.pid,
            record_path.display()
        ));
    }
    let deadline = Instant::now() + STOP_KILL_GRACE;
    while Instant::now() < deadline {
        if !process_is_alive(record.pid) {
            let _ = fs::remove_file(&record_path);
            return Ok(json!({
                "status": "stopped",
                "was_running": true,
                "pid": record.pid,
                "forced": true,
                "root": canonical,
            }));
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(format!(
        "Daemon pid {} was terminated but is still alive after {}s; kept {}.",
        record.pid,
        STOP_KILL_GRACE.as_secs(),
        record_path.display()
    ))
}

/// Clears the inherit flag on this process's standard handles so a spawned
/// daemon cannot keep the caller's stdout/stderr pipe open. Without it,
/// `serve start` returns its JSON but `cmd | cat` never sees EOF and the calling
/// shell hangs on a pipe that a detached grandchild still holds.
#[cfg(windows)]
fn detach_std_handles_from_children() {
    use windows_sys::Win32::Foundation::{
        SetHandleInformation, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::System::Console::{
        GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE,
    };
    for std_handle in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        unsafe {
            let handle = GetStdHandle(std_handle);
            if handle.is_null() || handle == INVALID_HANDLE_VALUE {
                continue;
            }
            SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0);
        }
    }
}

#[cfg(not(windows))]
fn detach_std_handles_from_children() {}

pub fn serve_start(root: &Path, forwarded_args: &[String]) -> Result<Value, String> {
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    if let Some(existing) = read_server_record(&canonical) {
        if !process_is_alive(existing.pid) {
            // A record left behind by a daemon that is already gone. Clearing it
            // up front avoids a pointless multi-second connect attempt and, before
            // this, let the stale record be mistaken for a wedged daemon.
            let _ = fs::remove_file(server_record_path(&canonical));
        } else if let Ok(status) = query_daemon_status(&existing) {
            return Ok(status);
        } else {
            return Err(format!(
                "A daemon record for pid {} exists but the process does not answer on port {}; \
                 run `serve stop` first. If that pid is not a SourceHarness daemon, end it or \
                 delete the record file, then retry.",
                existing.pid, existing.port
            ));
        }
    }

    let exe = std::env::current_exe().map_err(|e| format!("Cannot resolve current exe: {e}"))?;
    // Do this before spawning: the child inherits handles at creation time.
    detach_std_handles_from_children();
    let mut cmd = Command::new(&exe);
    cmd.arg("serve")
        .arg("--daemon")
        .args(forwarded_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // DETACHED_PROCESS alone is enough: it creates no console window and
        // inherits none. CREATE_NO_WINDOW is mutually exclusive with it.
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(DETACHED_PROCESS);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn background daemon `{}`: {e}", exe.display()))?;

    let deadline = Instant::now() + DAEMON_READY_TIMEOUT;
    loop {
        // A daemon that dies during startup must be reported as such instead of
        // burning the whole timeout and looking like "start needs a second try".
        if let Ok(Some(status)) = child.try_wait() {
            let code = status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "unknown".to_owned());
            let _ = fs::remove_file(server_record_path(&canonical));
            return Err(format!(
                "Background daemon exited during startup (exit code {code}). \
                 Run `{} serve --daemon --root {}` in the foreground to see why.",
                exe.display(),
                canonical.display()
            ));
        }
        if let Some(record) = read_server_record(&canonical) {
            if let Ok(status) = query_daemon_status(&record) {
                return Ok(status);
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(format!(
        "Background daemon did not become ready within {}s; it may still be starting. \
         Check `serve status`, or run `serve --daemon` in the foreground to see why.",
        DAEMON_READY_TIMEOUT.as_secs()
    ))
}

pub fn serve_restart(root: &Path, forwarded_args: &[String]) -> Result<Value, String> {
    let _ = serve_stop(root)?;
    serve_start(root, forwarded_args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stdio_and_daemon_commands() {
        let a: ServeCommand = serde_json::from_str(r#"{"cmd":"auth","token":"abc"}"#).unwrap();
        assert!(matches!(a, ServeCommand::Auth { ref token } if token == "abc"));
        let p: ServeCommand = serde_json::from_str(r#"{"cmd":"prompt","text":"hello"}"#).unwrap();
        assert!(matches!(p, ServeCommand::Prompt { ref text } if text == "hello"));
        let s: ServeCommand = serde_json::from_str(r#"{"cmd":"steer","text":"adjust"}"#).unwrap();
        assert!(matches!(s, ServeCommand::Steer { ref text } if text == "adjust"));
        let i: ServeCommand = serde_json::from_str(r#"{"cmd":"inspect","result_ref":"r9"}"#).unwrap();
        assert!(matches!(i, ServeCommand::Inspect { ref result_ref } if result_ref == "r9"));
        let d: ServeCommand = serde_json::from_str(r#"{"cmd":"detach"}"#).unwrap();
        assert!(matches!(d, ServeCommand::Detach));
        let sd: ServeCommand = serde_json::from_str(r#"{"cmd":"shutdown"}"#).unwrap();
        assert!(matches!(sd, ServeCommand::Shutdown));
        let st: ServeCommand = serde_json::from_str(r#"{"cmd":"status"}"#).unwrap();
        assert!(matches!(st, ServeCommand::Status));
    }

    #[test]
    fn process_helpers_detect_and_kill_a_live_child() {
        #[cfg(windows)]
        let mut child = {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            let mut cmd = Command::new("cmd");
            cmd.args(["/C", "ping -n 30 127.0.0.1 > NUL"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .creation_flags(CREATE_NO_WINDOW);
            cmd.spawn().expect("spawn sleeper")
        };
        #[cfg(unix)]
        let mut child = Command::new("sleep").arg("30").spawn().expect("spawn sleeper");

        let pid = child.id();
        assert!(process_is_alive(pid), "freshly spawned child should be alive");
        assert!(force_kill(pid), "force_kill should report success");
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && process_is_alive(pid) {
            thread::sleep(Duration::from_millis(25));
        }
        assert!(!process_is_alive(pid), "child should be gone after force_kill");
        let _ = child.wait();
    }

    #[test]
    fn event_hub_detaches_a_client_by_id() {
        let mut hub = EventHub::new();
        let (_replay, _rx, id) = hub.subscribe();
        assert_eq!(hub.client_count(), 1);
        hub.detach(id);
        assert_eq!(hub.client_count(), 0, "detached client must not be counted");
    }

    #[test]
    fn event_hub_replays_session_ready_and_recent_history() {
        let mut hub = EventHub::new();
        hub.push_line(r#"{"event":"session_ready","session":"work"}"#.to_owned());
        hub.push_line(r#"{"event":"turn_start","turn":1}"#.to_owned());
        hub.push_line(r#"{"event":"text_delta","turn":1,"delta":"hi"}"#.to_owned());
        hub.push_line(r#"{"event":"reasoning_delta","turn":1,"delta":"thinking"}"#.to_owned());
        hub.push_line(r#"{"event":"tool_call","name":"edit"}"#.to_owned());
        let (replay, _rx, _id) = hub.subscribe();
        // Streamed text survives a re-attach, so a client that detached mid-turn
        // still receives every byte it had not read yet.
        assert_eq!(replay.len(), 5);
        assert!(replay[0].contains("session_ready"));
        assert!(replay[1].contains("turn_start"));
        assert!(replay[2].contains(r#""delta":"hi""#));
        assert!(replay[3].contains(r#""delta":"thinking""#));
        assert!(replay[4].contains("tool_call"));
    }

    #[test]
    fn event_hub_coalesces_adjacent_deltas_into_one_replay_slot() {
        let mut hub = EventHub::new();
        for chunk in ["CHUNK0 ", "CHUNK1 ", "CHUNK2 "] {
            hub.push_line(format!(r#"{{"event":"text_delta","turn":1,"delta":"{chunk}"}}"#));
        }
        hub.push_line(r#"{"event":"turn_start","turn":2}"#.to_owned());
        for chunk in ["more ", "text"] {
            hub.push_line(format!(r#"{{"event":"text_delta","turn":2,"delta":"{chunk}"}}"#));
        }
        let (replay, _rx, _id) = hub.subscribe();
        // One slot per streamed turn, and the turn boundary is not crossed.
        assert_eq!(replay.len(), 3);
        let first: Value = serde_json::from_str(&replay[0]).unwrap();
        assert_eq!(first["event"], "text_delta");
        assert_eq!(first["turn"], 1);
        assert_eq!(first["delta"], "CHUNK0 CHUNK1 CHUNK2 ");
        assert!(replay[1].contains("turn_start"));
        let second: Value = serde_json::from_str(&replay[2]).unwrap();
        assert_eq!(second["turn"], 2);
        assert_eq!(second["delta"], "more text");
    }

    #[test]
    fn event_hub_keeps_delta_kinds_apart_and_stops_at_the_byte_cap() {
        let mut hub = EventHub::new();
        hub.push_line(r#"{"event":"text_delta","turn":1,"delta":"a"}"#.to_owned());
        hub.push_line(r#"{"event":"reasoning_delta","turn":1,"delta":"b"}"#.to_owned());
        let big = "x".repeat(MAX_COALESCED_BYTES);
        hub.push_line(format!(r#"{{"event":"reasoning_delta","turn":1,"delta":"{big}"}}"#));
        hub.push_line(r#"{"event":"reasoning_delta","turn":1,"delta":"tail"}"#.to_owned());
        let (replay, _rx, _id) = hub.subscribe();
        // text vs reasoning never merge; an over-cap line starts a fresh slot.
        assert_eq!(replay.len(), 4);
        assert!(replay[0].contains(r#""event":"text_delta""#));
        assert!(replay[1].contains(r#""delta":"b""#));
        assert!(replay[2].contains(&big));
        assert!(replay[3].contains(r#""delta":"tail""#));
    }

    #[test]
    fn event_hub_replays_the_latest_timeline_snapshot_once() {
        let mut hub = EventHub::new();
        hub.push_line(r#"{"event":"session_ready","session":"work"}"#.to_owned());
        hub.push_line(r#"{"event":"timeline_snapshot","epochs":[]}"#.to_owned());
        hub.push_line(r#"{"event":"turn_start","turn":1}"#.to_owned());
        hub.push_line(r#"{"event":"timeline_snapshot","epochs":[{"id":2}]}"#.to_owned());
        let (replay, _rx, _id) = hub.subscribe();
        let snapshots = replay
            .iter()
            .filter(|l| l.contains("timeline_snapshot"))
            .count();
        assert_eq!(snapshots, 1, "only the newest snapshot is replayed");
        assert_eq!(replay.len(), 3);
        assert!(replay[0].contains("session_ready"));
        assert!(replay[1].contains(r#""id":2"#), "replay carries the newest snapshot");
        assert!(replay[2].contains("turn_start"));
    }
}

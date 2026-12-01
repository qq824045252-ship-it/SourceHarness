use super::branch::branch_session_with_held_lock;
use super::events_out::{EventSink, JsonlObserver};
use super::handoff;
use super::journal::atomic_write_durable;
use super::rollback;
use super::{inspect, Commands, Options, Session};
use crate::transport::{GatewayConfig, ResponsesClient};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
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
    Rollback { to_event: usize },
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
    Rollback(usize),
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

struct EventHub {
    session_ready: Option<String>,
    history: VecDeque<String>,
    clients: Vec<mpsc::Sender<String>>,
}

impl EventHub {
    fn new() -> Self {
        Self {
            session_ready: None,
            history: VecDeque::with_capacity(MAX_REPLAY_EVENTS),
            clients: Vec::new(),
        }
    }

    fn push_line(&mut self, line: String) {
        if line.contains(r#""event":"session_ready""#) {
            self.session_ready = Some(line.clone());
        } else {
            if self.history.len() >= MAX_REPLAY_EVENTS {
                self.history.pop_front();
            }
            self.history.push_back(line.clone());
        }
        self.clients.retain(|tx| tx.send(line.clone()).is_ok());
    }

    fn subscribe(&mut self) -> (Vec<String>, mpsc::Receiver<String>) {
        let mut replay = Vec::with_capacity(self.history.len() + 1);
        if let Some(ready) = &self.session_ready {
            replay.push(ready.clone());
        }
        replay.extend(self.history.iter().cloned());
        let (tx, rx) = mpsc::channel();
        self.clients.push(tx);
        (replay, rx)
    }

    fn client_count(&mut self) -> usize {
        self.clients.retain(|tx| tx.send(String::new()).is_ok());
        self.clients.len()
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
                ServeCommand::Rollback { to_event } => LoopSignal::Rollback(to_event),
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
    let (replay, rx) = {
        let Ok(mut guard) = hub.lock() else { return };
        guard.subscribe()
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
            ServeCommand::Rollback { to_event } => LoopSignal::Rollback(to_event),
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
            LoopSignal::Rollback(to_event) => {
                let run = session.checkpoint().map(|cp| cp.run.max(1)).unwrap_or(1);
                let op = format!("{run}.0.rb{to_event}");
                match rollback::run(
                    &session.ctx,
                    &mut session.journal,
                    run,
                    &op,
                    &json!({"to_event": to_event}),
                ) {
                    Ok(res) => {
                        let status = if res["status"] == "ok" { "ok" } else { "error" };
                        observer.emit_timeline_action("rollback", status, res);
                    }
                    Err(err) => {
                        observer.emit_timeline_action("rollback", "error", json!({"error": err}));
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

pub fn serve_status(root: &Path) -> Result<Value, String> {
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let Some(record) = read_server_record(&canonical) else {
        return Ok(json!({"status": "stopped", "root": canonical}));
    };
    match query_daemon_status(&record) {
        Ok(val) => Ok(val),
        Err(_) => {
            let _ = fs::remove_file(server_record_path(&canonical));
            Ok(json!({"status": "stopped", "cleaned_stale_pid": record.pid, "root": canonical}))
        }
    }
}

pub fn serve_stop(root: &Path) -> Result<Value, String> {
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let Some(record) = read_server_record(&canonical) else {
        return Ok(json!({"status": "stopped", "was_running": false}));
    };
    if let Ok((_, mut writer)) = connect_and_auth(&record) {
        let _ = writeln!(writer, r#"{{"cmd":"shutdown"}}"#);
        let _ = writer.flush();
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if read_server_record(&canonical).is_none() || query_daemon_status(&record).is_err() {
            let _ = fs::remove_file(server_record_path(&canonical));
            return Ok(json!({"status": "stopped", "was_running": true, "pid": record.pid}));
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = fs::remove_file(server_record_path(&canonical));
    Ok(json!({"status": "stopped", "was_running": true, "pid": record.pid}))
}

pub fn serve_start(root: &Path, forwarded_args: &[String]) -> Result<Value, String> {
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    if let Some(existing) = read_server_record(&canonical) {
        if let Ok(status) = query_daemon_status(&existing) {
            return Ok(status);
        }
        let _ = fs::remove_file(server_record_path(&canonical));
    }

    let exe = std::env::current_exe().map_err(|e| format!("Cannot resolve current exe: {e}"))?;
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
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NO_WINDOW);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    cmd.spawn()
        .map_err(|e| format!("Failed to spawn background daemon `{}`: {e}", exe.display()))?;

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Some(record) = read_server_record(&canonical) {
            if let Ok(status) = query_daemon_status(&record) {
                return Ok(status);
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err("Background daemon did not become ready within 5 seconds.".to_owned())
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
    fn event_hub_replays_session_ready_and_recent_history() {
        let mut hub = EventHub::new();
        hub.push_line(r#"{"event":"session_ready","session":"work"}"#.to_owned());
        hub.push_line(r#"{"event":"turn_start","turn":1}"#.to_owned());
        hub.push_line(r#"{"event":"text_delta","delta":"hi"}"#.to_owned());
        let (replay, _rx) = hub.subscribe();
        assert_eq!(replay.len(), 3);
        assert!(replay[0].contains("session_ready"));
        assert!(replay[2].contains("text_delta"));
    }
}

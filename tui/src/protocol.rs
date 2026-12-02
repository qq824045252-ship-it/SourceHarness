use crossterm::event::{KeyEvent, MouseEvent};
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::Sender;
use std::thread;
use std::time::Duration;

#[derive(Debug)]
pub enum AppEvent {
    Wire(WireEvent),
    BackendClosed,
    Key(KeyEvent),
    Mouse(MouseEvent),
    Resize(u16),
    Tick,
}

#[derive(Debug, Clone)]
pub enum WireEvent {
    SessionReady {
        session: String,
        cwd: String,
        model: String,
        context_window: usize,
        max_turns: usize,
        rot_gc_pct: usize,
    },
    RunStart {
        session: String,
        model: String,
        context_window: usize,
    },
    TurnStart {
        turn: usize,
    },
    ReasoningDelta {
        delta: String,
    },
    TextDelta {
        delta: String,
    },
    UserCheckpoint {
        run: usize,
        checkpoint_seq: usize,
        summary: String,
    },
    TimelineSnapshot {
        epochs: Value,
    },
    ToolProgress {
        name: String,
        target: String,
        elapsed_ms: u64,
        preview: String,
    },
    ToolCall {
        turn: usize,
        event_seq: usize,
        checkpoint_seq: Option<usize>,
        workspace_changed: bool,
        name: String,
        arguments: String,
        status: String,
        delivery: Option<String>,
        result_ref: Option<String>,
        error_code: Option<String>,
        response_bytes: usize,
        duration_ms: u64,
    },
    Handoff {
        epoch: usize,
        trigger: String,
        degraded: bool,
        seed_bytes: usize,
        ledger_tag: Option<String>,
    },
    TurnComplete {
        input_tokens: u64,
        cached_input_tokens: u64,
        output_tokens: u64,
        latency_ms: u64,
    },
    Paused {
        reason: String,
        round: usize,
    },
    WorkerMerge {
        worker: String,
        status: String,
        code: Option<String>,
    },
    RunEnd {
        status: String,
        reason: Option<String>,
        wall_ms: u64,
    },
    InspectResult {
        result_ref: String,
        status: String,
        content: Option<String>,
        error: Option<String>,
        truncated: bool,
    },
    TimelineAction {
        action: String,
        status: String,
        detail: Value,
    },
}

pub fn parse_wire_event(line: &str) -> Option<WireEvent> {
    let val: Value = serde_json::from_str(line).ok()?;
    let event = val.get("event")?.as_str()?;
    match event {
        "session_ready" => Some(WireEvent::SessionReady {
            session: val["session"].as_str().unwrap_or("default").to_owned(),
            cwd: val["cwd"].as_str().unwrap_or(".").to_owned(),
            model: val["model"].as_str().unwrap_or("unknown").to_owned(),
            context_window: val["context_window"].as_u64().unwrap_or(128_000) as usize,
            max_turns: val["max_turns"].as_u64().unwrap_or(50) as usize,
            rot_gc_pct: val["rot_gc_pct"].as_u64().unwrap_or(0) as usize,
        }),
        "run_start" => Some(WireEvent::RunStart {
            session: val["session"].as_str().unwrap_or("default").to_owned(),
            model: val["model"].as_str().unwrap_or("unknown").to_owned(),
            context_window: val["context_window"].as_u64().unwrap_or(128_000) as usize,
        }),
        "turn_start" => Some(WireEvent::TurnStart {
            turn: val["turn"].as_u64().unwrap_or(0) as usize,
        }),
        "reasoning_delta" => Some(WireEvent::ReasoningDelta {
            delta: val["delta"].as_str().unwrap_or("").to_owned(),
        }),
        "text_delta" => Some(WireEvent::TextDelta {
            delta: val["delta"].as_str().unwrap_or("").to_owned(),
        }),
        "user_checkpoint" => Some(WireEvent::UserCheckpoint {
            run: val["run"].as_u64().unwrap_or(0) as usize,
            checkpoint_seq: val["checkpoint_seq"].as_u64().unwrap_or(0) as usize,
            summary: val["summary"].as_str().unwrap_or("").to_owned(),
        }),
        "timeline_snapshot" => Some(WireEvent::TimelineSnapshot {
            epochs: val["epochs"].clone(),
        }),
        "tool_progress" => Some(WireEvent::ToolProgress {
            name: val["name"].as_str().unwrap_or("exec").to_owned(),
            target: val["target"].as_str().unwrap_or("").to_owned(),
            elapsed_ms: val["elapsed_ms"].as_u64().unwrap_or(0),
            preview: val["preview"].as_str().unwrap_or("").to_owned(),
        }),
        "tool_call" => Some(WireEvent::ToolCall {
            turn: val["turn"].as_u64().unwrap_or(0) as usize,
            event_seq: val["event_seq"].as_u64().unwrap_or(0) as usize,
            checkpoint_seq: val["checkpoint_seq"].as_u64().map(|n| n as usize),
            workspace_changed: val["workspace_changed"].as_bool().unwrap_or(false),
            name: val["name"].as_str().unwrap_or("tool").to_owned(),
            arguments: val["arguments"].as_str().unwrap_or("").to_owned(),
            status: val["status"].as_str().unwrap_or("ok").to_owned(),
            delivery: val["delivery"].as_str().map(str::to_owned),
            result_ref: val["result_ref"].as_str().map(str::to_owned),
            error_code: val["error_code"].as_str().map(str::to_owned),
            response_bytes: val["response_bytes"].as_u64().unwrap_or(0) as usize,
            duration_ms: val["duration_ms"].as_u64().unwrap_or(0),
        }),
        "handoff" => Some(WireEvent::Handoff {
            epoch: val["epoch"].as_u64().unwrap_or(0) as usize,
            trigger: val["trigger"].as_str().unwrap_or("manual").to_owned(),
            degraded: val["degraded"].as_bool().unwrap_or(false),
            seed_bytes: val["seed_bytes"].as_u64().unwrap_or(0) as usize,
            ledger_tag: val["ledger_tag"].as_str().map(str::to_owned),
        }),
        "turn_complete" => Some(WireEvent::TurnComplete {
            input_tokens: val["input_tokens"].as_u64().unwrap_or(0),
            cached_input_tokens: val["cached_input_tokens"].as_u64().unwrap_or(0),
            output_tokens: val["output_tokens"].as_u64().unwrap_or(0),
            latency_ms: val["latency_ms"].as_u64().unwrap_or(0),
        }),
        "paused" => Some(WireEvent::Paused {
            reason: val["reason"].as_str().unwrap_or("PAUSED").to_owned(),
            round: val["round"].as_u64().unwrap_or(0) as usize,
        }),
        "worker_merge" => Some(WireEvent::WorkerMerge {
            worker: val["worker"].as_str().unwrap_or("worker").to_owned(),
            status: val["status"].as_str().unwrap_or("ok").to_owned(),
            code: val["code"].as_str().map(str::to_owned),
        }),
        "run_end" => Some(WireEvent::RunEnd {
            status: val["status"].as_str().unwrap_or("ok").to_owned(),
            reason: val["reason"].as_str().map(str::to_owned),
            wall_ms: val["wall_ms"].as_u64().unwrap_or(0),
        }),
        "inspect_result" => Some(WireEvent::InspectResult {
            result_ref: val["result_ref"].as_str().unwrap_or("").to_owned(),
            status: val["status"].as_str().unwrap_or("error").to_owned(),
            content: val["content"].as_str().map(str::to_owned),
            error: val["error"].as_str().map(str::to_owned),
            truncated: val["truncated"].as_bool().unwrap_or(false),
        }),
        "timeline_action" => Some(WireEvent::TimelineAction {
            action: val["action"].as_str().unwrap_or("").to_owned(),
            status: val["status"].as_str().unwrap_or("error").to_owned(),
            detail: val["detail"].clone(),
        }),
        _ => None,
    }
}

#[derive(Debug)]
struct ServerRecord {
    port: u16,
    token: String,
}

enum Transport {
    Stdio {
        child: Child,
        stdin: Option<ChildStdin>,
    },
    Tcp {
        writer: Option<TcpStream>,
    },
}

pub struct BackendClient {
    transport: Transport,
}

fn read_server_record(root: &Path) -> Option<ServerRecord> {
    let canonical = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let raw = fs::read_to_string(canonical.join(".sourceharness").join("server.json")).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let port = val["port"].as_u64()? as u16;
    let token = val["token"].as_str()?.to_owned();
    Some(ServerRecord { port, token })
}

fn try_attach_tcp(record: &ServerRecord, tx: Sender<AppEvent>) -> Result<BackendClient, String> {
    let addr = format!("127.0.0.1:{}", record.port);
    let stream = TcpStream::connect_timeout(
        &addr.parse().map_err(|e| format!("Invalid daemon addr {addr}: {e}"))?,
        Duration::from_secs(2),
    )
    .map_err(|e| format!("Cannot connect to daemon on {addr}: {e}"))?;
    let mut writer = stream.try_clone().map_err(|e| e.to_string())?;
    let auth = json!({"cmd": "auth", "token": record.token});
    writeln!(writer, "{auth}").map_err(|e| e.to_string())?;
    writer.flush().map_err(|e| e.to_string())?;

    thread::spawn(move || {
        let reader = BufReader::new(stream);
        for line in reader.lines() {
            let Ok(line) = line else { break };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(ev) = parse_wire_event(trimmed) {
                if tx.send(AppEvent::Wire(ev)).is_err() {
                    break;
                }
            }
        }
        let _ = tx.send(AppEvent::BackendClosed);
    });

    Ok(BackendClient {
        transport: Transport::Tcp {
            writer: Some(writer),
        },
    })
}

fn default_tray_exe(backend_exe: &Path) -> PathBuf {
    let bin_name = if cfg!(windows) {
        "source_harness-tray.exe"
    } else {
        "source_harness-tray"
    };
    if let Some(dir) = backend_exe.parent() {
        let sibling = dir.join(bin_name);
        if sibling.is_file() {
            return sibling;
        }
    }
    if let Ok(cur) = std::env::current_exe() {
        if let Some(dir) = cur.parent() {
            let sibling = dir.join(bin_name);
            if sibling.is_file() {
                return sibling;
            }
        }
    }
    PathBuf::from(bin_name)
}

impl BackendClient {
    pub fn connect_or_start(
        exe: &Path,
        root: &Path,
        extra_args: &[String],
        tx: Sender<AppEvent>,
    ) -> Result<Self, String> {
        if let Some(record) = read_server_record(root) {
            if let Ok(client) = try_attach_tcp(&record, tx.clone()) {
                return Ok(client);
            }
        }
        let tray_exe = default_tray_exe(exe);
        let mut child = Command::new(&tray_exe)
            .args(extra_args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| {
                format!(
                    "Failed to launch tray host `{}`: {e} (build with `cargo build --workspace`)",
                    tray_exe.display()
                )
            })?;

        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            if let Ok(Some(status)) = child.try_wait() {
                return Err(format!(
                    "Tray host `{}` exited during startup ({status}).",
                    tray_exe.display()
                ));
            }
            if let Some(record) = read_server_record(root) {
                if let Ok(client) = try_attach_tcp(&record, tx.clone()) {
                    return Ok(client);
                }
            }
            thread::sleep(Duration::from_millis(50));
        }
        Err("Tray host did not become ready within 10s.".to_owned())
    }

    pub fn spawn_stdio(exe: &PathBuf, extra_args: &[String], tx: Sender<AppEvent>) -> Result<Self, String> {
        let mut cmd = Command::new(exe);
        cmd.arg("serve")
            .arg("--stdio")
            .args(extra_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn backend `{}`: {e}", exe.display()))?;
        let stdin = child.stdin.take();
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Backend stdout pipe unavailable".to_owned())?;

        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some(ev) = parse_wire_event(trimmed) {
                    if tx.send(AppEvent::Wire(ev)).is_err() {
                        break;
                    }
                }
            }
            let _ = tx.send(AppEvent::BackendClosed);
        });

        Ok(Self {
            transport: Transport::Stdio { child, stdin },
        })
    }

    fn send(&mut self, payload: Value) -> Result<(), String> {
        let line = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
        match &mut self.transport {
            Transport::Stdio { stdin, .. } => {
                let Some(s) = stdin.as_mut() else {
                    return Err("Backend stdin is closed".to_owned());
                };
                writeln!(s, "{line}").map_err(|e| e.to_string())?;
                s.flush().map_err(|e| e.to_string())
            }
            Transport::Tcp { writer } => {
                let Some(w) = writer.as_mut() else {
                    return Err("Daemon connection is closed".to_owned());
                };
                writeln!(w, "{line}").map_err(|e| e.to_string())?;
                w.flush().map_err(|e| e.to_string())
            }
        }
    }

    pub fn send_prompt(&mut self, text: &str) -> Result<(), String> {
        self.send(json!({"cmd": "prompt", "text": text}))
    }

    pub fn send_steer(&mut self, text: &str) -> Result<(), String> {
        self.send(json!({"cmd": "steer", "text": text}))
    }

    pub fn send_resume(&mut self) -> Result<(), String> {
        self.send(json!({"cmd": "resume"}))
    }

    pub fn send_cancel(&mut self) -> Result<(), String> {
        self.send(json!({"cmd": "cancel"}))
    }

    pub fn send_handoff(&mut self, note: Option<&str>) -> Result<(), String> {
        self.send(json!({"cmd": "handoff", "note": note}))
    }

    pub fn send_rollback_preview(&mut self, to_event: usize) -> Result<(), String> {
        self.send(json!({"cmd": "rollback", "to_event": to_event, "dry_run": true}))
    }

    pub fn send_rollback(&mut self, to_event: usize) -> Result<(), String> {
        self.send(json!({"cmd": "rollback", "to_event": to_event, "dry_run": false}))
    }

    /// Forks the timeline at `from_event` into a new session. The source session stays live and keeps
    /// its workspace, so the fork must not rewind files underneath it: restore is left to `branch` CLI.
    pub fn send_branch(&mut self, from_event: usize, name: &str) -> Result<(), String> {
        self.send(json!({"cmd": "branch", "from_event": from_event, "name": name, "no_restore": true}))
    }

    pub fn send_inspect(&mut self, result_ref: &str) -> Result<(), String> {
        self.send(json!({"cmd": "inspect", "result_ref": result_ref}))
    }

    pub fn send_detach(&mut self) {
        let is_tcp = matches!(self.transport, Transport::Tcp { .. });
        let _ = self.send(if is_tcp {
            json!({"cmd": "detach"})
        } else {
            json!({"cmd": "quit"})
        });
        match &mut self.transport {
            Transport::Tcp { writer } => {
                writer.take();
            }
            Transport::Stdio { stdin, .. } => {
                stdin.take();
            }
        }
    }

    pub fn send_shutdown(&mut self) {
        let _ = self.send(json!({"cmd": "shutdown"}));
        match &mut self.transport {
            Transport::Tcp { writer } => {
                writer.take();
            }
            Transport::Stdio { stdin, .. } => {
                stdin.take();
            }
        }
    }
}

impl Drop for BackendClient {
    fn drop(&mut self) {
        self.send_detach();
        if let Transport::Stdio { child, .. } = &mut self.transport {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_key_wire_events() {
        let ev = parse_wire_event(
            r#"{"schema":"sh.event.v1","ms":12,"event":"session_ready","session":"work","cwd":"/repo","model":"m1","context_window":128000,"max_turns":50,"rot_gc_pct":0}"#,
        )
        .unwrap();
        assert!(matches!(ev, WireEvent::SessionReady { max_turns: 50, context_window: 128_000, .. }));

        let td = parse_wire_event(
            r#"{"schema":"sh.event.v1","ms":99,"event":"text_delta","turn":3,"delta":"hello"}"#,
        )
        .unwrap();
        assert!(matches!(td, WireEvent::TextDelta { ref delta } if delta == "hello"));
    }
}

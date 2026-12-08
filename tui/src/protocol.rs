use crossterm::event::{KeyEvent, MouseEvent};
use serde_json::Value;
use source_harness::session::{
    spawn_in_process, Commands, EventSink, InProcessHandle, MetaPatch, SessionSummary,
};
use source_harness::transport::GatewayConfig;
use std::io::{self, Write};
use std::path::PathBuf;
use std::sync::mpsc::Sender;

#[derive(Debug)]
pub enum AppEvent {
    Wire(WireEvent),
    BackendClosed,
    Key(KeyEvent),
    Paste(String),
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
        title: Option<String>,
        parent_session: Option<String>,
        renamed_from: Option<String>,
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
    HistoryReplay {
        entries: Vec<(String, String)>,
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
    SessionList {
        active: String,
        sessions: Vec<SessionSummary>,
    },
    SessionAction {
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
            title: val["title"].as_str().map(str::to_owned),
            parent_session: val["parent_session"].as_str().map(str::to_owned),
            renamed_from: val["renamed_from"].as_str().map(str::to_owned),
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
        "history_replay" => {
            let entries = val["entries"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    let role = item["role"].as_str()?.to_owned();
                    let text = item["text"].as_str()?.to_owned();
                    Some((role, text))
                })
                .collect();
            Some(WireEvent::HistoryReplay { entries })
        }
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
        "session_list" => {
            let active = val["active"].as_str().unwrap_or("default").to_owned();
            let sessions: Vec<SessionSummary> =
                serde_json::from_value(val["sessions"].clone()).unwrap_or_default();
            Some(WireEvent::SessionList { active, sessions })
        }
        "session_action" => Some(WireEvent::SessionAction {
            action: val["action"].as_str().unwrap_or("").to_owned(),
            status: val["status"].as_str().unwrap_or("error").to_owned(),
            detail: val["detail"].clone(),
        }),
        _ => None,
    }
}

struct ChannelWriter {
    tx: Sender<AppEvent>,
    buf: String,
}

impl Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let s = String::from_utf8_lossy(data);
        self.buf.push_str(&s);
        while let Some(pos) = self.buf.find('\n') {
            let line = self.buf[..pos].trim();
            if !line.is_empty() {
                if let Some(ev) = parse_wire_event(line) {
                    let _ = self.tx.send(AppEvent::Wire(ev));
                }
            }
            self.buf.drain(..=pos);
        }
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for ChannelWriter {
    fn drop(&mut self) {
        let _ = self.tx.send(AppEvent::BackendClosed);
    }
}

pub struct BackendClient {
    handle: InProcessHandle,
}

impl BackendClient {
    pub fn start(
        root: PathBuf,
        session: String,
        commands: Commands,
        cfg: GatewayConfig,
        tx: Sender<AppEvent>,
    ) -> Result<Self, String> {
        let sink = EventSink::writer(ChannelWriter {
            tx,
            buf: String::new(),
        });
        let handle = spawn_in_process(root, session, commands, cfg, sink)?;
        Ok(Self { handle })
    }

    pub fn send_prompt(&mut self, text: &str) -> Result<(), String> {
        self.handle.send_prompt(text)
    }

    pub fn send_steer(&mut self, text: &str) -> Result<(), String> {
        self.handle.send_steer(text)
    }

    pub fn send_resume(&mut self) -> Result<(), String> {
        self.handle.send_resume()
    }

    pub fn send_cancel(&mut self) -> Result<(), String> {
        self.handle.send_cancel();
        Ok(())
    }

    pub fn send_handoff(&mut self, note: Option<&str>) -> Result<(), String> {
        self.handle.send_handoff(note)
    }

    pub fn send_rollback_preview(&mut self, to_event: usize) -> Result<(), String> {
        self.handle.send_rollback(to_event, true)
    }

    pub fn send_rollback(&mut self, to_event: usize) -> Result<(), String> {
        self.handle.send_rollback(to_event, false)
    }

    pub fn send_branch(
        &mut self,
        from_event: usize,
        name: &str,
        restore: bool,
        switch: bool,
    ) -> Result<(), String> {
        self.handle
            .send_branch(from_event, name, None, !restore, switch)
    }

    pub fn send_list_sessions(&mut self, include_archived: bool) -> Result<(), String> {
        self.handle.send_list_sessions(include_archived)
    }

    pub fn send_switch_session(&mut self, name: &str, create: bool) -> Result<(), String> {
        self.handle.send_switch_session(name, create)
    }

    pub fn send_new_session(
        &mut self,
        name: Option<&str>,
        prefix: Option<&str>,
        title: Option<&str>,
    ) -> Result<(), String> {
        self.handle.send_new_session(name, prefix, title)
    }

    pub fn send_rename_session(
        &mut self,
        old_name: Option<&str>,
        new_name: &str,
    ) -> Result<(), String> {
        self.handle.send_rename_session(old_name, new_name)
    }

    pub fn send_update_session(
        &mut self,
        name: Option<&str>,
        patch: MetaPatch,
        switch_away: bool,
    ) -> Result<(), String> {
        self.handle.send_update_session(name, patch, switch_away)
    }

    pub fn send_delete_session(&mut self, name: &str, force: bool) -> Result<(), String> {
        self.handle.send_delete_session(name, force)
    }

    pub fn send_inspect(&mut self, result_ref: &str) -> Result<(), String> {
        self.handle.send_inspect(result_ref);
        Ok(())
    }

    pub fn shutdown(&mut self) {
        self.handle.shutdown();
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

        let hr = parse_wire_event(
            r#"{"schema":"sh.event.v1","ms":100,"event":"history_replay","entries":[{"role":"user","text":"hi"},{"role":"assistant","text":"hey"}]}"#,
        )
        .unwrap();
        assert!(matches!(hr, WireEvent::HistoryReplay { ref entries } if entries.len() == 2));
    }
}

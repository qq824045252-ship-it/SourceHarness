use crate::budget::truncate_utf8_bytes;
use crate::transport::{HandoffEvent, RunObserver, ToolCallTrace, TurnMetrics};
use serde_json::{json, Value};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const EVENT_SCHEMA: &str = "sh.event.v1";

#[derive(Clone)]
pub struct EventSink(Arc<Mutex<Box<dyn Write + Send>>>);

impl EventSink {
    pub fn stderr() -> Self {
        Self(Arc::new(Mutex::new(Box::new(io::stderr()))))
    }

    pub fn stdout() -> Self {
        Self(Arc::new(Mutex::new(Box::new(io::stdout()))))
    }

    pub fn file(path: &Path) -> Result<Self, String> {
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|e| format!("Failed to open event log `{}`: {e}", path.display()))?;
        Ok(Self(Arc::new(Mutex::new(Box::new(file)))))
    }

    pub fn writer<W: Write + Send + 'static>(writer: W) -> Self {
        Self(Arc::new(Mutex::new(Box::new(writer))))
    }

    pub fn emit(&self, payload: &Value) {
        if let Ok(mut guard) = self.0.lock() {
            if let Ok(line) = serde_json::to_string(payload) {
                let _ = writeln!(guard, "{line}");
                let _ = guard.flush();
            }
        }
    }
}

pub struct JsonlObserver {
    sink: EventSink,
    worker: Option<String>,
    emit_deltas: bool,
    current_turn: usize,
}

impl JsonlObserver {
    pub fn new(sink: EventSink, worker: Option<String>) -> Self {
        Self { sink, worker, emit_deltas: false, current_turn: 0 }
    }

    pub fn with_streaming(sink: EventSink, worker: Option<String>) -> Self {
        Self { sink, worker, emit_deltas: true, current_turn: 0 }
    }

    pub(super) fn emit_event(&self, event: &str, mut body: Value) {
        if let Some(obj) = body.as_object_mut() {
            obj.insert("schema".to_owned(), json!(EVENT_SCHEMA));
            obj.insert("ms".to_owned(), json!(now_ms()));
            obj.insert("event".to_owned(), json!(event));
            if let Some(worker) = &self.worker {
                obj.insert("worker".to_owned(), json!(worker));
            }
        }
        self.sink.emit(&body);
    }

    pub fn emit_run_start(&self, session: &str, model: &str, context_window: usize) {
        self.emit_event(
            "run_start",
            json!({
                "session": session,
                "model": model,
                "context_window": context_window,
            }),
        );
    }

    pub fn emit_session_ready(
        &self,
        session: &str,
        cwd: &str,
        model: &str,
        context_window: usize,
        max_turns: usize,
        rot_gc_pct: usize,
    ) {
        self.emit_event(
            "session_ready",
            json!({
                "session": session,
                "cwd": cwd,
                "model": model,
                "context_window": context_window,
                "max_turns": max_turns,
                "rot_gc_pct": rot_gc_pct,
            }),
        );
    }

    pub fn emit_inspect_result(&self, result_ref: &str, content: Result<String, String>) {
        match content {
            Ok(text) => {
                let (preview, truncated) = truncate_utf8_bytes(&text, 4096);
                self.emit_event(
                    "inspect_result",
                    json!({
                        "result_ref": result_ref,
                        "status": "ok",
                        "content": preview,
                        "truncated": truncated,
                    }),
                );
            }
            Err(error) => {
                self.emit_event(
                    "inspect_result",
                    json!({
                        "result_ref": result_ref,
                        "status": "error",
                        "error": error,
                    }),
                );
            }
        }
    }

    pub fn emit_timeline_snapshot(&self, epochs: Value) {
        self.emit_event("timeline_snapshot", json!({ "epochs": epochs }));
    }

    pub fn emit_history_replay(&self, entries: Value) {
        self.emit_event("history_replay", json!({ "entries": entries }));
    }

    pub fn emit_timeline_action(&self, action: &str, status: &str, detail: Value) {
        self.emit_event(
            "timeline_action",
            json!({
                "action": action,
                "status": status,
                "detail": detail,
            }),
        );
    }

    pub fn emit_run_end(&self, status: &str, reason: Option<&str>, wall_ms: u128) {
        self.emit_event(
            "run_end",
            json!({
                "status": status,
                "reason": reason,
                "wall_ms": wall_ms,
            }),
        );
    }

    pub fn emit_worker_merge(
        &self,
        status: &str,
        code: Option<&str>,
        stale_retries: usize,
        repair_round: usize,
        changed_paths: &[String],
    ) {
        self.emit_event(
            "worker_merge",
            json!({
                "status": status,
                "code": code,
                "stale_retries": stale_retries,
                "repair_round": repair_round,
                "changed_paths": changed_paths,
            }),
        );
    }

    pub fn emit_notice(&self, level: &str, text: &str) {
        self.emit_event("notice", json!({ "level": level, "text": text }));
    }
}

impl RunObserver for JsonlObserver {
    fn on_user_checkpoint(&mut self, run: usize, event_seq: usize, text: &str) {
        let first_line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
        let (summary, _) = truncate_utf8_bytes(first_line, 48);
        self.emit_event(
            "user_checkpoint",
            json!({
                "run": run,
                "checkpoint_seq": event_seq,
                "summary": summary,
            }),
        );
    }

    fn on_turn_start(&mut self, turn: usize) {
        self.current_turn = turn;
        self.emit_event("turn_start", json!({ "turn": turn }));
    }

    fn on_notice(&mut self, text: &str) {
        self.emit_event("notice", json!({ "level": "warn", "text": text }));
    }

    fn on_text_delta(&mut self, delta: &str) {
        if self.emit_deltas && !delta.is_empty() {
            self.emit_event("text_delta", json!({ "turn": self.current_turn, "delta": delta }));
        }
    }

    fn on_reasoning_delta(&mut self, delta: &str) {
        if self.emit_deltas && !delta.is_empty() {
            self.emit_event("reasoning_delta", json!({ "turn": self.current_turn, "delta": delta }));
        }
    }

    fn on_tool_progress(&mut self, name: &str, target: &str, elapsed_ms: u128, preview: &str) {
        let (target_preview, _) = truncate_utf8_bytes(target, 120);
        let (line_preview, _) = truncate_utf8_bytes(preview, 160);
        self.emit_event(
            "tool_progress",
            json!({
                "turn": self.current_turn,
                "name": name,
                "target": target_preview,
                "elapsed_ms": elapsed_ms,
                "preview": line_preview,
            }),
        );
    }

    fn on_tool_call(&mut self, trace: &ToolCallTrace) {
        let (args_preview, _) = truncate_utf8_bytes(&trace.arguments, 240);
        self.emit_event(
            "tool_call",
            json!({
                "turn": trace.turn,
                "event_seq": trace.event_seq,
                "checkpoint_seq": trace.checkpoint_seq,
                "workspace_changed": trace.workspace_changed,
                "name": trace.name,
                "arguments": args_preview,
                "status": trace.status,
                "delivery": trace.delivery,
                "result_ref": trace.result_ref,
                "error_code": trace.error_code,
                "response_bytes": trace.response_bytes,
                "duration_ms": trace.duration_ms,
            }),
        );
    }

    fn on_handoff(&mut self, event: &HandoffEvent) {
        self.emit_event(
            "handoff",
            json!({
                "epoch": event.epoch,
                "trigger": event.trigger,
                "degraded": event.degraded,
                "pre_tokens": event.pre_tokens,
                "seed_bytes": event.seed_bytes,
                "ledger_tag": event.ledger_tag,
            }),
        );
    }

    fn on_turn_complete(&mut self, metrics: &TurnMetrics) {
        self.emit_event(
            "turn_complete",
            json!({
                "turn": metrics.turn,
                "function_calls": metrics.function_calls,
                "input_tokens": metrics.usage.input_tokens,
                "cached_input_tokens": metrics.usage.cached_input_tokens,
                "output_tokens": metrics.usage.output_tokens,
                "reasoning_tokens": metrics.usage.reasoning_tokens,
                "total_tokens": metrics.usage.total_tokens,
                "latency_ms": metrics.latency_ms,
            }),
        );
    }

    fn on_paused(&mut self, reason: &str, round: usize) {
        self.emit_event("paused", json!({ "reason": reason, "round": round }));
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::sse::UsageMetrics;

    struct SharedBuf(Arc<Mutex<Vec<u8>>>);
    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn emits_valid_single_line_jsonl_events() {
        let raw = Arc::new(Mutex::new(Vec::new()));
        let sink = EventSink::writer(SharedBuf(raw.clone()));
        let mut obs = JsonlObserver::new(sink, Some("w1".to_owned()));
        obs.emit_run_start("w1", "test-model", 64_000);
        obs.on_turn_start(1);
        obs.on_handoff(&HandoffEvent {
            epoch: 1,
            trigger: "soft_milestone".to_owned(),
            degraded: false,
            pre_tokens: Some(42_000),
            seed_bytes: 1200,
            ledger_tag: Some("D2/X1".to_owned()),
        });
        obs.on_turn_complete(&TurnMetrics {
            turn: 1,
            reasoning_item_count: 0,
            function_calls: vec!["read".to_owned()],
            usage: UsageMetrics {
                input_tokens: 1000,
                cached_input_tokens: 800,
                output_tokens: 50,
                reasoning_tokens: 0,
                total_tokens: 1050,
            },
            latency_ms: 123,
        });
        obs.on_paused("LOOP_GUARD_TRIGGERED", 3);
        obs.emit_run_end("paused", Some("LOOP_GUARD_TRIGGERED"), 999);

        let text = String::from_utf8(raw.lock().unwrap().clone()).unwrap();
        let lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 6);
        assert!(lines.iter().all(|v| v["schema"] == "sh.event.v1" && v["worker"] == "w1"));
        let names: Vec<&str> = lines.iter().map(|v| v["event"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["run_start", "turn_start", "handoff", "turn_complete", "paused", "run_end"]);
    }
}

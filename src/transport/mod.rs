pub mod sse;

use crate::transport::sse::{parse_sse_stream_with_observer, ParsedResponse, SseObserver, UsageMetrics};
use serde::Serialize;
use serde_json::{json, Value};
use std::fmt;
use std::io::BufReader;
use std::time::Duration;

#[derive(Debug)]
pub enum TransportError {
    Io(std::io::Error),
    Http(String),
    Upstream(String),
    Protocol(String),
    MaxTurnsExceeded(usize),
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "IO error: {err}"),
            Self::Http(msg) => write!(f, "HTTP error: {msg}"),
            Self::Upstream(msg) => write!(f, "Upstream response error: {msg}"),
            Self::Protocol(msg) => write!(f, "SSE protocol error: {msg}"),
            Self::MaxTurnsExceeded(n) => write!(f, "Exceeded max turns ({n})"),
        }
    }
}
impl std::error::Error for TransportError {}

#[derive(Debug, Clone)]
pub struct GatewayConfig {
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    pub reasoning_effort: Option<String>,
    pub max_turns: usize,
    pub timeout_secs: u64,
    pub context_window: usize,
    pub handoff_soft_pct: usize,
    pub handoff_hard_pct: usize,
    pub max_handoffs_per_run: usize,
    pub rot_gc_pct: usize,
}

impl Default for GatewayConfig {
    fn default() -> Self { Self::from_env() }
}

impl GatewayConfig {
    pub fn from_env() -> Self {
        let env_or = |name, default: &str| {
            std::env::var(name).ok().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| default.to_owned())
        };
        Self {
            base_url: env_or("OPENAI_BASE_URL", "http://127.0.0.1:3425/v1"),
            api_key: env_or("OPENAI_API_KEY", "magpie"),
            model: env_or("OPENAI_MODEL", "openkodo/deepseek-v4.1-flash-1017"),
            reasoning_effort: Some(env_or("OPENAI_REASONING_EFFORT", "low")),
            max_turns: std::env::var("SOURCE_HARNESS_MAX_TURNS").ok()
                .and_then(|value| value.trim().parse().ok()).unwrap_or(50),
            timeout_secs: std::env::var("OPENAI_TIMEOUT_SECS").ok()
                .and_then(|value| value.trim().parse::<u64>().ok()).filter(|&v| v > 0).unwrap_or(120),
            context_window: std::env::var("OPENAI_CONTEXT_WINDOW").ok()
                .and_then(|value| value.trim().parse().ok()).unwrap_or(128_000),
            handoff_soft_pct: 65,
            handoff_hard_pct: 82,
            max_handoffs_per_run: std::env::var("SOURCE_HARNESS_MAX_HANDOFFS").ok()
                .and_then(|value| value.trim().parse::<usize>().ok()).unwrap_or(12),
            // Shadow accounting is always on; switching epochs on rot is opt-in
            // because each switch re-pays the cached prefix. Measured at 5-6K
            // windows, a 40% trigger fired at 3-5 KB of stale reads and cost more
            // than it saved; break-even starts around 10-12 KB per switch.
            rot_gc_pct: std::env::var("SOURCE_HARNESS_ROT_GC_PCT").ok()
                .and_then(|value| value.trim().parse::<usize>().ok())
                .filter(|&v| v <= 100)
                .unwrap_or(0),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolCallTrace {
    pub turn: usize,
    pub event_seq: usize,
    pub checkpoint_seq: Option<usize>,
    pub workspace_changed: bool,
    pub name: String,
    pub arguments: String,
    pub response_bytes: usize,
    pub status: String,
    pub delivery: Option<String>,
    pub result_ref: Option<String>,
    pub error_code: Option<String>,
    pub duration_ms: u128,
}

#[derive(Debug, Clone, Serialize)]
pub struct TurnMetrics {
    pub turn: usize,
    pub reasoning_item_count: usize,
    pub function_calls: Vec<String>,
    pub usage: UsageMetrics,
    pub latency_ms: u128,
}

#[derive(Debug, Clone, Serialize)]
pub struct HandoffEvent {
    pub epoch: usize,
    pub trigger: String,
    pub degraded: bool,
    pub pre_tokens: Option<u64>,
    pub seed_bytes: usize,
    pub ledger_tag: Option<String>,
}

pub trait RunObserver {
    fn on_user_checkpoint(&mut self, _run: usize, _event_seq: usize, _text: &str) {}
    fn on_turn_start(&mut self, _turn: usize) {}
    fn on_text_delta(&mut self, _delta: &str) {}
    fn on_reasoning_delta(&mut self, _delta: &str) {}
    fn on_model_response_usage(&mut self, _usage: Option<&UsageMetrics>) {}
    fn on_tool_progress(&mut self, _name: &str, _target: &str, _elapsed_ms: u128, _preview: &str) {}
    fn on_tool_call(&mut self, _trace: &ToolCallTrace) {}
    fn on_handoff(&mut self, _event: &HandoffEvent) {}
    fn on_turn_complete(&mut self, _metrics: &TurnMetrics) {}
    fn on_paused(&mut self, _reason: &str, _round: usize) {}
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NoopRunObserver;
impl RunObserver for NoopRunObserver {}

struct ObserverSseAdapter<'a> {
    inner: &'a mut dyn RunObserver,
}
impl SseObserver for ObserverSseAdapter<'_> {
    fn on_text_delta(&mut self, delta: &str) { self.inner.on_text_delta(delta); }
    fn on_reasoning_delta(&mut self, delta: &str) { self.inner.on_reasoning_delta(delta); }
}

pub struct ResponsesClient {
    config: GatewayConfig,
    agent: ureq::Agent,
}

impl ResponsesClient {
    pub fn new(config: GatewayConfig) -> Self {
        let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(config.timeout_secs)).build();
        Self { config, agent }
    }
    pub fn config(&self) -> &GatewayConfig { &self.config }

    pub(crate) fn request_body(&self, input: &[Value], instructions: Option<&str>, tools: &[Value]) -> Value {
        let mut body = json!({"model": self.config.model, "input": input, "tools": tools, "stream": true});
        if let Some(instructions) = instructions { body["instructions"] = json!(instructions); }
        if let Some(effort) = &self.config.reasoning_effort { body["reasoning"] = json!({"effort": effort}); }
        body
    }

    pub(crate) fn send_turn(&self, body: &Value, observer: &mut dyn RunObserver) -> Result<ParsedResponse, TransportError> {
        let url = format!("{}/responses", self.config.base_url.trim_end_matches('/'));
        let resp = self.agent.post(&url)
            .set("Authorization", &format!("Bearer {}", self.config.api_key))
            .set("Content-Type", "application/json")
            .send_string(&body.to_string())
            .map_err(|err| match err {
                ureq::Error::Status(code, r) => TransportError::Http(format!("HTTP {code}: {}", r.into_string().unwrap_or_default())),
                ureq::Error::Transport(t) => TransportError::Http(t.to_string()),
            })?;
        parse_sse_stream_with_observer(BufReader::new(resp.into_reader()), &mut ObserverSseAdapter { inner: observer })
    }
}

pub(crate) fn extract_final_text(items: &[Value]) -> String {
    items.iter()
        .filter(|item| item.get("type").and_then(Value::as_str) == Some("message"))
        .filter_map(|item| item.get("content").and_then(Value::as_array))
        .flatten()
        .filter(|part| part.get("type").and_then(Value::as_str) == Some("output_text"))
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n")
}

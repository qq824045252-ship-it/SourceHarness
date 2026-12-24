pub mod sse;

use crate::transport::sse::{parse_sse_stream_with_observer, ParsedResponse, SseObserver, UsageMetrics};
use serde::Serialize;
use serde_json::{json, Value};
use std::fmt;
use std::io::BufReader;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;

pub const MAX_REQUEST_ATTEMPTS: usize = 6;
const RETRY_BACKOFF_MS: [u64; 5] = [1000, 2000, 4000, 8000, 15000];
const RETRYABLE_HTTP_CODES: [u16; 8] = [429, 500, 502, 503, 504, 520, 522, 524];
const MAX_CONNECT_TIMEOUT_SECS: u64 = 30;
const MAX_WRITE_TIMEOUT_SECS: u64 = 60;
const MAX_IDLE_READ_TIMEOUT_SECS: u64 = 180;

#[derive(Debug)]
pub enum TransportError {
    Io(std::io::Error),
    Http(String),
    Upstream(String),
    Protocol(String),
    Cancelled,
    MaxTurnsExceeded(usize),
}

impl TransportError {
    /// Returns true for transient upstream or transport errors safe to retry
    /// with the exact same idempotent request payload.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Http(detail) => detail
                .strip_prefix("HTTP ")
                .and_then(|rest| rest.split(':').next())
                .and_then(|code| code.parse::<u16>().ok())
                .is_some_and(|code| RETRYABLE_HTTP_CODES.contains(&code)),
            Self::Io(err) => matches!(
                err.kind(),
                std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
                    | std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::TimedOut
                    | std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::Interrupted
                    | std::io::ErrorKind::WouldBlock
            ),
            // `response.failed` can carry a proxy timeout that an HTTP status would have reported.
            Self::Upstream(detail) => {
                let lower = detail.to_ascii_lowercase();
                ["http 520", "http 522", "http 524", "server_error", "overloaded", "proxy read timeout", "rate_limit_exceeded"]
                    .iter()
                    .any(|needle| lower.contains(needle))
            }
            // A clean EOF before the first substantive item is a safe-to-replay dropped connection.
            Self::Protocol(detail) => detail.contains("ended before response.completed"),
            Self::Cancelled | Self::MaxTurnsExceeded(_) => false,
        }
    }

    /// True when the upstream rejected the request because the prompt exceeded
    /// the model's context window (eligible for an automatic emergency handoff).
    pub fn is_context_length_exceeded(&self) -> bool {
        let detail = match self {
            Self::Http(detail) if detail.starts_with("HTTP 400:") || detail.starts_with("HTTP 413:") => detail,
            Self::Upstream(detail) => detail,
            _ => return false,
        };
        let lower = detail.to_ascii_lowercase();
        lower.contains("context_length_exceeded")
            || lower.contains("maximum context length")
            || lower.contains("too many tokens")
            || lower.contains("input tokens exceed")
            || lower.contains("prompt is too long")
            || lower.contains("request too large")
            || (lower.contains("context window") && (lower.contains("exceed") || lower.contains("limit")))
    }

    /// Backoff delay after a failed 1-based `attempt`, or `None` if retries are
    /// exhausted or the error is permanent.
    pub fn retry_delay(&self, attempt: usize) -> Option<Duration> {
        if !self.is_transient() || attempt == 0 {
            return None;
        }
        RETRY_BACKOFF_MS
            .get(attempt - 1)
            .copied()
            .map(Duration::from_millis)
    }
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "IO error: {err}"),
            Self::Http(msg) => write!(f, "HTTP error: {msg}"),
            Self::Upstream(msg) => write!(f, "Upstream response error: {msg}"),
            Self::Protocol(msg) => write!(f, "SSE protocol error: {msg}"),
            Self::Cancelled => write!(f, "Request cancelled"),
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
    pub vision: bool,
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
            base_url: env_or("OPENAI_BASE_URL", "https://api.openai.com/v1"),
            api_key: env_or("OPENAI_API_KEY", ""),
            model: env_or("OPENAI_MODEL", "gpt-4.1"),
            reasoning_effort: std::env::var("OPENAI_REASONING_EFFORT").ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty() && !v.eq_ignore_ascii_case("none") && !v.eq_ignore_ascii_case("off")),
            max_turns: std::env::var("SOURCE_HARNESS_MAX_TURNS").ok()
                .and_then(|value| value.trim().parse().ok()).unwrap_or(0),
            timeout_secs: std::env::var("OPENAI_TIMEOUT_SECS").ok()
                .and_then(|value| value.trim().parse::<u64>().ok()).filter(|&v| v > 0).unwrap_or(600),
            context_window: std::env::var("OPENAI_CONTEXT_WINDOW").ok()
                .and_then(|value| value.trim().parse().ok()).unwrap_or(160_000),
            handoff_soft_pct: 70,
            handoff_hard_pct: 85,
            max_handoffs_per_run: std::env::var("SOURCE_HARNESS_MAX_HANDOFFS").ok()
                .and_then(|value| value.trim().parse::<usize>().ok()).unwrap_or(0),
            // Shadow accounting is always on; switching epochs on rot is opt-in
            // because each switch re-pays the cached prefix. Measured at 5-6K
            // windows, a 40% trigger fired at 3-5 KB of stale reads and cost more
            // than it saved; break-even starts around 10-12 KB per switch.
            rot_gc_pct: std::env::var("SOURCE_HARNESS_ROT_GC_PCT").ok()
                .and_then(|value| value.trim().parse::<usize>().ok())
                .filter(|&v| v <= 100)
                .unwrap_or(0),
            vision: std::env::var("OPENAI_VISION").ok()
                .map(|v| v.trim().to_ascii_lowercase())
                .filter(|v| !v.is_empty())
                .is_none_or(|v| !matches!(v.as_str(), "0" | "false" | "off" | "no")),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct ToolCallTrace {
    pub turn: usize,
    pub event_seq: usize,
    pub checkpoint_seq: Option<usize>,
    pub workspace_changed: bool,
    /// Stable per-call operation id; `on_tool_start` reports the same value.
    pub operation: String,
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
    fn on_tool_start(&mut self, _call_id: &str, _name: &str, _args: &str) {}
    fn on_tool_progress(&mut self, _name: &str, _target: &str, _elapsed_ms: u128, _preview: &str) {}
    fn on_tool_call(&mut self, _trace: &ToolCallTrace) {}
    fn on_handoff(&mut self, _event: &HandoffEvent) {}
    fn on_turn_complete(&mut self, _metrics: &TurnMetrics) {}
    fn on_paused(&mut self, _reason: &str, _round: usize) {}
    /// One session-level line the user should read (for example "this session
    /// runs without rollback checkpoints"). Surfaces render it as a system
    /// message; transports without such a channel ignore it.
    fn on_notice(&mut self, _text: &str) {}
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NoopRunObserver;
impl RunObserver for NoopRunObserver {}

enum StreamMsg {
    Text(String),
    Reasoning(String),
    Done(Result<ParsedResponse, TransportError>),
}

struct ChannelSseObserver {
    tx: mpsc::Sender<StreamMsg>,
}

impl SseObserver for ChannelSseObserver {
    fn on_text_delta(&mut self, delta: &str) {
        let _ = self.tx.send(StreamMsg::Text(delta.to_owned()));
    }
    fn on_reasoning_delta(&mut self, delta: &str) {
        let _ = self.tx.send(StreamMsg::Reasoning(delta.to_owned()));
    }
}

fn is_plaintext_reasoning_item(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("reasoning")
        && !item
            .get("encrypted_content")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty())
}

fn strip_plaintext_reasoning(body: &mut Value) -> bool {
    let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return false;
    };
    let before = items.len();
    items.retain(|item| !is_plaintext_reasoning_item(item));
    items.len() != before
}

pub(crate) fn is_image_tool_output(item: &Value) -> bool {
    item.get("type").and_then(Value::as_str) == Some("function_call_output")
        && item.get("output").and_then(Value::as_array).is_some_and(|parts| {
            parts.iter().any(|p| p.get("type").and_then(Value::as_str) == Some("input_image"))
        })
}

fn has_image_tool_output(items: &[Value]) -> bool {
    items.iter().any(is_image_tool_output)
}

pub(crate) fn downgrade_image_item_with_note(
    item: &Value,
    suffix_for_count: impl FnOnce(usize) -> String,
) -> Value {
    if !is_image_tool_output(item) {
        return item.clone();
    }
    let parts = item["output"].as_array().expect("checked by is_image_tool_output");
    let mut lines = Vec::new();
    let mut omitted = 0usize;
    for part in parts {
        match part.get("type").and_then(Value::as_str) {
            Some("input_text") => {
                if let Some(t) = part.get("text").and_then(Value::as_str) {
                    lines.push(t.to_owned());
                }
            }
            Some("input_image") => {
                omitted += 1;
            }
            _ => {}
        }
    }
    if omitted > 0 {
        lines.push(suffix_for_count(omitted));
    }
    let mut downgraded = item.clone();
    downgraded["output"] = json!(lines.join("\n"));
    downgraded
}

fn downgrade_image_item(item: &Value) -> Value {
    downgrade_image_item_with_note(item, |omitted| {
        if omitted == 1 {
            "[image content omitted: current model does not support vision input]".to_owned()
        } else {
            format!("[{omitted} images omitted: current model does not support vision input]")
        }
    })
}

fn downgrade_image_outputs(body: &mut Value) -> bool {
    let Some(items) = body.get_mut("input").and_then(Value::as_array_mut) else {
        return false;
    };
    if !has_image_tool_output(items) {
        return false;
    }
    for item in items.iter_mut() {
        *item = downgrade_image_item(item);
    }
    true
}

pub struct ResponsesClient {
    config: GatewayConfig,
    agent: ureq::Agent,
    include_rejected: AtomicBool,
    plaintext_reasoning_rejected: AtomicBool,
    vision_rejected: AtomicBool,
}

impl ResponsesClient {
    pub fn new(config: GatewayConfig) -> Self {
        let connect_secs = config.timeout_secs.clamp(1, MAX_CONNECT_TIMEOUT_SECS);
        let write_secs = config.timeout_secs.clamp(1, MAX_WRITE_TIMEOUT_SECS);
        let read_secs = config.timeout_secs.clamp(1, MAX_IDLE_READ_TIMEOUT_SECS);
        let agent = ureq::AgentBuilder::new()
            .timeout_connect(Duration::from_secs(connect_secs))
            .timeout_write(Duration::from_secs(write_secs))
            .timeout_read(Duration::from_secs(read_secs))
            .build();
        Self {
            config,
            agent,
            include_rejected: AtomicBool::new(false),
            plaintext_reasoning_rejected: AtomicBool::new(false),
            vision_rejected: AtomicBool::new(false),
        }
    }
    pub fn config(&self) -> &GatewayConfig { &self.config }

    pub(crate) fn request_body(&self, input: &[Value], instructions: Option<&str>, tools: &[Value]) -> Value {
        let strip_reasoning = self.plaintext_reasoning_rejected.load(Ordering::Relaxed);
        let strip_vision = !self.config.vision || self.vision_rejected.load(Ordering::Relaxed);
        let filtered_input: Vec<Value>;
        let input_slice = if strip_reasoning || (strip_vision && has_image_tool_output(input)) {
            filtered_input = input
                .iter()
                .filter(|item| !(strip_reasoning && is_plaintext_reasoning_item(item)))
                .map(|item| if strip_vision { downgrade_image_item(item) } else { item.clone() })
                .collect();
            filtered_input.as_slice()
        } else {
            input
        };
        let mut body = json!({"model": self.config.model, "input": input_slice, "tools": tools, "stream": true});
        if let Some(instructions) = instructions { body["instructions"] = json!(instructions); }
        if let Some(effort) = &self.config.reasoning_effort {
            body["reasoning"] = json!({"effort": effort});
            // Stateless replay needs the opaque token, not just the summary. Without
            // this include the gateway returns summary-only reasoning, which cannot
            // be replayed and used to be dropped entirely on the next turn.
            if !self.include_rejected.load(Ordering::Relaxed) {
                body["include"] = json!(["reasoning.encrypted_content"]);
            }
        }
        body
    }

    /// Build a request with an explicit effort for out-of-band calls (for example
    /// handoff summaries) without inheriting the interactive session's effort.
    pub(crate) fn request_body_with_effort(
        &self, input: &[Value], instructions: Option<&str>, tools: &[Value], effort: &str,
    ) -> Value {
        let mut body = self.request_body(input, instructions, tools);
        body["reasoning"] = json!({"effort": effort});
        if body.get("include").is_none() {
            body["include"] = json!(["reasoning.encrypted_content"]);
        }
        body
    }

    pub(crate) fn send_turn(
        &self, body: &Value, observer: &mut dyn RunObserver, cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<ParsedResponse, TransportError> {
        let mut current = body.clone();
        for _ in 0..3 {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(TransportError::Cancelled);
            }
            match self.send_once(&current, observer, cancel) {
                Err(TransportError::Http(detail)) if detail.starts_with("HTTP 400:") => {
                    let lower = detail.to_ascii_lowercase();
                    let has_plaintext = current
                        .get("input")
                        .and_then(Value::as_array)
                        .is_some_and(|items| items.iter().any(is_plaintext_reasoning_item));
                    let is_reasoning_item_error = has_plaintext
                        && (lower.contains("without its required")
                            || lower.contains("item of type 'reasoning'")
                            || lower.contains("item of type \"reasoning\"")
                            || (!lower.contains("include")
                                && (lower.contains("encrypted_content") || lower.contains("reasoning"))));
                    if is_reasoning_item_error && strip_plaintext_reasoning(&mut current) {
                        self.plaintext_reasoning_rejected.store(true, Ordering::Relaxed);
                        continue;
                    }
                    if current.get("include").is_some() && lower.contains("include") {
                        self.include_rejected.store(true, Ordering::Relaxed);
                        if let Some(object) = current.as_object_mut() {
                            object.remove("include");
                        }
                        continue;
                    }
                    let has_images = current
                        .get("input")
                        .and_then(Value::as_array)
                        .is_some_and(|items| has_image_tool_output(items));
                    let is_vision_error = has_images
                        && (lower.contains("image")
                            || lower.contains("vision")
                            || lower.contains("multimodal")
                            || lower.contains("expected a string"));
                    if is_vision_error && downgrade_image_outputs(&mut current) {
                        self.vision_rejected.store(true, Ordering::Relaxed);
                        continue;
                    }
                    return Err(TransportError::Http(detail));
                }
                other => return other,
            }
        }
        self.send_once(&current, observer, cancel)
    }

    fn send_once(
        &self, body: &Value, observer: &mut dyn RunObserver, cancel: Option<&Arc<AtomicBool>>,
    ) -> Result<ParsedResponse, TransportError> {
        let url = format!("{}/responses", self.config.base_url.trim_end_matches('/'));
        let auth = format!("Bearer {}", self.config.api_key);
        let payload = body.to_string();
        let agent = self.agent.clone();
        let (tx, rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let result = agent
                .post(&url)
                .set("Authorization", &auth)
                .set("Content-Type", "application/json")
                .send_string(&payload)
                .map_err(|err| match err {
                    ureq::Error::Status(code, r) => TransportError::Http(format!("HTTP {code}: {}", r.into_string().unwrap_or_default())),
                    ureq::Error::Transport(t) => classify_ureq_transport(t),
                })
                .and_then(|resp| {
                    let mut sse_obs = ChannelSseObserver { tx: tx.clone() };
                    parse_sse_stream_with_observer(BufReader::new(resp.into_reader()), &mut sse_obs)
                });
            let _ = tx.send(StreamMsg::Done(result));
        });

        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(TransportError::Cancelled);
            }
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(StreamMsg::Text(delta)) => observer.on_text_delta(&delta),
                Ok(StreamMsg::Reasoning(delta)) => observer.on_reasoning_delta(&delta),
                Ok(StreamMsg::Done(result)) => {
                    let _ = worker.join();
                    return result;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let _ = worker.join();
                    return Err(TransportError::Protocol("Transport worker terminated unexpectedly".to_owned()));
                }
            }
        }
    }
}

fn classify_ureq_transport(err: ureq::Transport) -> TransportError {
    let msg = err.to_string();
    if let Some(io_err) = std::error::Error::source(&err).and_then(|s| s.downcast_ref::<std::io::Error>()) {
        return TransportError::Io(std::io::Error::new(io_err.kind(), msg));
    }
    if err.kind() == ureq::ErrorKind::Io && !msg.to_ascii_lowercase().contains("refused") {
        return TransportError::Io(std::io::Error::new(std::io::ErrorKind::ConnectionReset, msg));
    }
    TransportError::Http(msg)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_policy_retries_transient_http_and_io_with_exponential_backoff() {
        for status in [
            "HTTP 429: rate", "HTTP 500: err", "HTTP 502: gw", "HTTP 503: unavail", "HTTP 504: timeout",
            "HTTP 520: origin", "HTTP 522: timed out", "HTTP 524: proxy read timeout",
        ] {
            let err = TransportError::Http(status.to_owned());
            assert_eq!(err.retry_delay(1), Some(Duration::from_millis(1000)));
            assert_eq!(err.retry_delay(2), Some(Duration::from_millis(2000)));
            assert_eq!(err.retry_delay(3), Some(Duration::from_millis(4000)));
            assert_eq!(err.retry_delay(4), Some(Duration::from_millis(8000)));
            assert_eq!(err.retry_delay(5), Some(Duration::from_millis(15000)));
            assert_eq!(err.retry_delay(6), None);
        }
        let reset = TransportError::Io(std::io::Error::new(std::io::ErrorKind::ConnectionReset, "reset"));
        assert_eq!(reset.retry_delay(1), Some(Duration::from_millis(1000)));
        assert_eq!(reset.retry_delay(5), Some(Duration::from_millis(15000)));
        assert_eq!(reset.retry_delay(6), None);

        // Permanent errors must fail immediately without wasting retry budget.
        let refused = TransportError::Io(std::io::Error::new(std::io::ErrorKind::ConnectionRefused, "refused"));
        assert_eq!(refused.retry_delay(1), None);
        let bad_req = TransportError::Http("HTTP 400: bad request".to_owned());
        assert_eq!(bad_req.retry_delay(1), None);
        let proto = TransportError::Protocol("malformed sse".to_owned());
        assert_eq!(proto.retry_delay(1), None);
        let truncated = TransportError::Protocol("SSE stream ended before response.completed".to_owned());
        assert_eq!(truncated.retry_delay(1), Some(Duration::from_millis(1000)));
    }

    #[test]
    fn upstream_proxy_timeout_is_transient_but_permanent_failures_are_not() {
        let proxy = TransportError::Upstream(
            r#"{"type":"response.failed","response":{"error":{"code":"server_error","message":"HTTP 524 Proxy Read Timeout"}}}"#
                .to_owned(),
        );
        assert_eq!(proxy.retry_delay(1), Some(Duration::from_millis(1000)));
        let bad_request = TransportError::Upstream(r#"{"error":{"code":"invalid_request_error"}}"#.to_owned());
        assert_eq!(bad_request.retry_delay(1), None);
    }

    #[test]
    fn reasoning_requests_include_encrypted_content_for_stateless_replay() {
        let config = GatewayConfig { reasoning_effort: Some("low".to_owned()), ..GatewayConfig::from_env() };
        let client = ResponsesClient::new(config);
        let body = client.request_body(&[], None, &[]);
        assert_eq!(body["reasoning"]["effort"], "low");
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    }

    #[test]
    fn request_body_with_effort_overrides_config_and_enables_replay_include() {
        for configured in [Some("max".to_owned()), None] {
            let config = GatewayConfig { reasoning_effort: configured, ..GatewayConfig::from_env() };
            let client = ResponsesClient::new(config);
            let body = client.request_body_with_effort(&[], None, &[], "low");
            assert_eq!(body["reasoning"]["effort"], "low");
            assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        }
    }

    #[test]
    fn downgrade_image_item_with_note_preserves_headers_and_skips_plain_outputs() {
        let img = json!({
            "type": "function_call_output",
            "call_id": "c1",
            "output": [
                {"type": "input_text", "text": "\"screen.png\" (image image/png, 100B, r1)"},
                {"type": "input_image", "image_url": "data:image/png;base64,AAAA"}
            ]
        });
        let downgraded = downgrade_image_item_with_note(&img, |_| "[custom note]".to_owned());
        assert_eq!(
            downgraded["output"],
            json!("\"screen.png\" (image image/png, 100B, r1)\n[custom note]")
        );
        let plain = json!({"type": "function_call_output", "call_id": "c2", "output": "plain text"});
        assert_eq!(downgrade_image_item_with_note(&plain, |_| "[custom note]".to_owned()), plain);
    }
}

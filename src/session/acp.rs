//! Agent Client Protocol (ACP) v1 agent over stdio.
//!
//! `source_harness acp` speaks newline-delimited JSON-RPC 2.0 on stdin/stdout.
//! stdout carries protocol frames only; every diagnostic goes to stderr. The
//! prompt turn runs on a worker thread so `session/cancel` and `session/close`
//! keep being served while a model or tool call is in flight. Agent-initiated
//! requests (`session/request_permission`) use the same bidirectional pipe.

use super::manage::{self, MetaPatch};
use super::{Options, Session};
use crate::budget::truncate_utf8_bytes;
use crate::config::{
    apply_model_choice, load_gateway_config_with_profile, model_choices, GatewayOverrides,
};
use crate::mcp::{McpConfigFile, McpServerConfig};
use crate::transport::sse::UsageMetrics;
use crate::transport::{GatewayConfig, ResponsesClient, RunObserver, ToolCallTrace, TurnMetrics};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const PROTOCOL_VERSION: u64 = 1;

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const INTERNAL_ERROR: i64 = -32603;
const RESOURCE_NOT_FOUND: i64 = -32002;

/// Raw tool arguments above this size are replaced by a preview so a large
/// `write` payload never becomes an ACP frame.
const MAX_RAW_INPUT_BYTES: usize = 4096;
const PERMISSION_TIMEOUT_SECS: u64 = 300;
const SESSION_LIST_PAGE: usize = 100;

type PendingClientRequests = Arc<Mutex<BTreeMap<String, Sender<Value>>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PermissionMode {
    Ask,
    SmartApprove,
    FullAccess,
}

impl PermissionMode {
    fn as_value(self) -> &'static str {
        match self {
            Self::Ask => "approve",
            Self::SmartApprove => "smart_approve",
            Self::FullAccess => "auto",
        }
    }

    fn from_value(value: &str) -> Option<Self> {
        match value {
            "approve" | "ask" | "ask-once" => Some(Self::Ask),
            "smart_approve" | "smart" | "accept-edits" => Some(Self::SmartApprove),
            "auto" | "full-access" | "full_access" | "full-access-auto" => Some(Self::FullAccess),
            _ => None,
        }
    }

    fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Ask,
            1 => Self::SmartApprove,
            _ => Self::FullAccess,
        }
    }

    fn to_u8(self) -> u8 {
        match self {
            Self::Ask => 0,
            Self::SmartApprove => 1,
            Self::FullAccess => 2,
        }
    }
}

#[derive(Default)]
struct PermissionPolicy {
    allow_tools: BTreeSet<String>,
    deny_tools: BTreeSet<String>,
}

fn rpc_id_key(id: &Value) -> Option<String> {
    match id {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    }
}

fn session_not_found(session_id: &str) -> RpcError {
    RpcError::not_found("Unknown sessionId", Some(json!({ "sessionId": session_id })))
}

fn path_required_dir(params: &Map<String, Value>, key: &str, method: &str) -> Result<PathBuf, RpcError> {
    let cwd = params
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|cwd| !cwd.is_empty())
        .ok_or_else(|| RpcError::invalid_params(format!("{method} requires a non-empty `{key}`")))?;
    let root = Path::new(cwd);
    if !root.is_absolute() {
        return Err(RpcError::invalid_params(format!("{method} `{key}` must be an absolute path")));
    }
    if !root.is_dir() {
        return Err(RpcError::invalid_params(format!(
            "{method} `{key}` is not an existing directory: {cwd}"
        )));
    }
    Ok(root.to_path_buf())
}

/// CLI-provided gateway settings for the whole process. Per-workspace model
/// configuration is loaded per `session/new` from that session's `cwd`.
#[derive(Debug, Clone, Default)]
pub struct AcpOptions {
    pub profile: Option<String>,
    pub overrides: GatewayOverrides,
}

/// Serves ACP v1 until stdin closes. Returns `Ok` for a clean client-driven
/// shutdown; protocol-level failures are reported as JSON-RPC errors instead.
pub fn serve_acp(options: AcpOptions) -> Result<(), String> {
    let frames = Frames::stdout();
    let (tx, rx) = mpsc::channel::<Event>();
    spawn_stdin_reader(tx.clone());
    let mut agent = Agent::new(frames, options, tx);

    for event in rx {
        match event {
            Event::Line(line) => {
                if !agent.handle_line(&line) {
                    break;
                }
            }
            Event::Done(done) => agent.finish_prompt(*done),
            Event::Eof => {
                agent.cancel_all();
                break;
            }
        }
    }
    Ok(())
}

fn spawn_stdin_reader(tx: Sender<Event>) {
    thread::spawn(move || {
        for line in io::stdin().lock().lines() {
            match line {
                Ok(line) => {
                    if tx.send(Event::Line(line)).is_err() {
                        return;
                    }
                }
                Err(err) => {
                    eprintln!("source_harness acp: failed reading stdin: {err}");
                    break;
                }
            }
        }
        let _ = tx.send(Event::Eof);
    });
}

enum Event {
    Line(String),
    Done(Box<PromptDone>),
    Eof,
}

struct PromptDone {
    id: Value,
    id_key: String,
    session_id: String,
    session: Session,
    result: Result<String, String>,
    cancelled: bool,
    usage: Option<Value>,
}

/// Serialized single-line writer shared by the request loop and prompt worker.
#[derive(Clone)]
struct Frames {
    out: Arc<Mutex<Box<dyn Write + Send>>>,
}

impl Frames {
    fn stdout() -> Self {
        Self { out: Arc::new(Mutex::new(Box::new(io::stdout()))) }
    }

    #[cfg(test)]
    fn with_writer(writer: Box<dyn Write + Send>) -> Self {
        Self { out: Arc::new(Mutex::new(writer)) }
    }

    fn send(&self, frame: &Value) -> bool {
        let Ok(mut out) = self.out.lock() else {
            eprintln!("source_harness acp: stdout writer is poisoned");
            return false;
        };
        if serde_json::to_writer(&mut *out, frame).is_err() {
            return false;
        }
        if out.write_all(b"\n").is_err() || out.flush().is_err() {
            return false;
        }
        true
    }

    fn result(&self, id: &Value, result: Value) -> bool {
        self.send(&json!({ "jsonrpc": "2.0", "id": id, "result": result }))
    }

    fn error(&self, id: &Value, code: i64, message: impl Into<String>) -> bool {
        self.error_data(id, code, message, None)
    }

    fn error_data(&self, id: &Value, code: i64, message: impl Into<String>, data: Option<Value>) -> bool {
        let mut error = Map::new();
        error.insert("code".to_owned(), json!(code));
        error.insert("message".to_owned(), json!(message.into()));
        if let Some(data) = data {
            error.insert("data".to_owned(), data);
        }
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": Value::Object(error),
        }))
    }

    fn request(&self, id: &Value, method: &str, params: Value) -> bool {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))
    }

    fn notify(&self, method: &str, params: Value) -> bool {
        self.send(&json!({ "jsonrpc": "2.0", "method": method, "params": params }))
    }
}

struct RpcError {
    code: i64,
    message: String,
    data: Option<Value>,
}

impl RpcError {
    fn new(code: i64, message: impl Into<String>) -> Self {
        Self { code, message: message.into(), data: None }
    }

    fn with_data(code: i64, message: impl Into<String>, data: Value) -> Self {
        Self { code, message: message.into(), data: Some(data) }
    }

    fn invalid_params(message: impl Into<String>) -> Self {
        Self::new(INVALID_PARAMS, message)
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::new(INTERNAL_ERROR, message)
    }

    fn not_found(message: impl Into<String>, data: Option<Value>) -> Self {
        match data {
            Some(data) => Self::with_data(RESOURCE_NOT_FOUND, message, data),
            None => Self::new(RESOURCE_NOT_FOUND, message),
        }
    }

    fn busy(session_id: &str) -> Self {
        // `-32000` is reserved for Authentication required in ACP. Orca treats
        // `-32603` with `session_busy` (or `SessionBusy`) as a temporary refusal.
        Self::with_data(
            INTERNAL_ERROR,
            "session_busy",
            json!({ "errorName": "SessionBusy", "sessionId": session_id }),
        )
    }

    fn method_not_found(method: &str) -> Self {
        Self::new(METHOD_NOT_FOUND, format!("Method not found: {method}"))
    }
}

enum Reply {
    Immediate(Result<Value, RpcError>),
    Deferred,
}

struct AcpSession {
    root: PathBuf,
    config: GatewayConfig,
    cancel: Arc<AtomicBool>,
    cancel_requested: Arc<AtomicBool>,
    mode: Arc<AtomicU8>,
    permissions: Arc<Mutex<PermissionPolicy>>,
    session: Option<Session>,
    busy: bool,
    closing: bool,
}

struct Agent {
    frames: Frames,
    options: AcpOptions,
    sessions: BTreeMap<String, AcpSession>,
    known_roots: BTreeSet<PathBuf>,
    pending_client_requests: PendingClientRequests,
    next_client_request_id: Arc<AtomicU64>,
    in_flight_prompts: BTreeMap<String, String>,
    tx: Sender<Event>,
    next_fallback_id: u64,
    initialized: bool,
}

impl Agent {
    fn new(frames: Frames, options: AcpOptions, tx: Sender<Event>) -> Self {
        Self {
            frames,
            options,
            sessions: BTreeMap::new(),
            known_roots: BTreeSet::new(),
            pending_client_requests: Arc::new(Mutex::new(BTreeMap::new())),
            next_client_request_id: Arc::new(AtomicU64::new(1)),
            in_flight_prompts: BTreeMap::new(),
            tx,
            next_fallback_id: 0,
            initialized: false,
        }
    }

    fn handle_line(&mut self, line: &str) -> bool {
        let line = line.trim();
        if line.is_empty() {
            return true;
        }
        let frame: Value = match serde_json::from_str(line) {
            Ok(frame) => frame,
            Err(err) => {
                return self.frames.error(&Value::Null, PARSE_ERROR, format!("Invalid JSON: {err}"));
            }
        };
        self.handle_frame(frame)
    }

    fn handle_frame(&mut self, frame: Value) -> bool {
        let Some(object) = frame.as_object() else {
            return self.frames.error(&Value::Null, INVALID_REQUEST, "JSON-RPC frame must be an object");
        };
        let id = object.get("id").cloned();
        if object.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return self.reject(id.as_ref(), "jsonrpc must be \"2.0\"");
        }
        // A frame without `method` is the client's response to an
        // agent-initiated request (`session/request_permission`).
        if !object.contains_key("method") {
            let Some(id) = id else {
                return self.frames.error(
                    &Value::Null,
                    INVALID_REQUEST,
                    "response frames require an id",
                );
            };
            let Some(key) = rpc_id_key(&id) else {
                return self.frames.error(
                    &Value::Null,
                    INVALID_REQUEST,
                    "response id must be a string or number",
                );
            };
            if object.get("result").is_none() && object.get("error").is_none() {
                return self.frames.error(
                    &id,
                    INVALID_REQUEST,
                    "response frame requires result or error",
                );
            }
            if let Some(tx) = self
                .pending_client_requests
                .lock()
                .ok()
                .and_then(|mut pending| pending.remove(&key))
            {
                let _ = tx.send(frame);
            }
            return true;
        }
        let Some(method) = object.get("method").and_then(Value::as_str) else {
            return self.reject(id.as_ref(), "method must be a string");
        };
        let params = object.get("params").cloned();
        match id {
            None => {
                self.handle_notification(method, params.as_ref());
                true
            }
            Some(Value::Null) => {
                self.frames.error(&Value::Null, INVALID_REQUEST, "id must not be null; notifications omit id")
            }
            Some(id) => match self.handle_request(&id, method, params.as_ref()) {
                Reply::Immediate(Ok(result)) => self.frames.result(&id, result),
                Reply::Immediate(Err(err)) => self.frames.error_data(&id, err.code, err.message, err.data),
                Reply::Deferred => true,
            },
        }
    }

    fn reject(&self, id: Option<&Value>, message: &str) -> bool {
        let id = id
            .filter(|value| value.is_string() || value.is_number())
            .cloned()
            .unwrap_or(Value::Null);
        self.frames.error(&id, INVALID_REQUEST, message)
    }

    fn handle_notification(&mut self, method: &str, params: Option<&Value>) {
        match method {
            "session/cancel" => {
                if let Ok(params) = params_object(params) {
                    self.cancel_session(&params);
                }
            }
            "$/cancel_request" => {
                if let Ok(params) = params_object(params) {
                    self.cancel_request(&params);
                }
            }
            // Unknown/extension notifications are optional to handle and must
            // not pollute the client's stderr diagnostics tail.
            _ => {}
        }
    }

    fn handle_request(&mut self, id: &Value, method: &str, params: Option<&Value>) -> Reply {
        let params = match params_object(params) {
            Ok(params) => params,
            Err(err) => return Reply::Immediate(Err(RpcError::invalid_params(err))),
        };
        if method != "initialize" && !self.initialized {
            return Reply::Immediate(Err(RpcError::new(
                INVALID_REQUEST,
                "initialize must complete before other requests",
            )));
        }
        match method {
            "initialize" => {
                self.initialized = true;
                Reply::Immediate(Ok(initialize_response()))
            }
            "session/new" => Reply::Immediate(self.session_new(&params)),
            "session/resume" => Reply::Immediate(self.session_resume(&params)),
            "session/options" => Reply::Immediate(self.session_options(&params)),
            "session/prompt" => self.session_prompt(id, &params),
            "session/close" => Reply::Immediate(self.session_close(&params)),
            "session/delete" => Reply::Immediate(self.session_delete(&params)),
            "session/list" => Reply::Immediate(self.session_list(&params)),
            "session/set_title" => Reply::Immediate(self.session_set_title(&params)),
            "session/set_config_option" => Reply::Immediate(self.session_set_config_option(&params)),
            "session/set_mode" => Reply::Immediate(self.session_set_mode(&params)),
            "session/cancel" => {
                self.cancel_session(&params);
                Reply::Immediate(Ok(json!({})))
            }
            _ => Reply::Immediate(Err(RpcError::method_not_found(method))),
        }
    }

    fn cancel_request(&mut self, params: &Map<String, Value>) {
        let Some(request_id) = params.get("requestId") else {
            return;
        };
        let Some(key) = rpc_id_key(request_id) else {
            return;
        };
        if let Some(tx) = self
            .pending_client_requests
            .lock()
            .ok()
            .and_then(|mut pending| pending.remove(&key))
        {
            let _ = tx.send(json!({
                "result": { "outcome": { "outcome": "cancelled" } }
            }));
        }
        if let Some(session_id) = self.in_flight_prompts.get(&key).cloned() {
            if let Some(entry) = self.sessions.get_mut(&session_id) {
                entry.cancel_requested.store(true, Ordering::Relaxed);
                entry.cancel.store(true, Ordering::Relaxed);
            }
        }
    }

    fn session_new(&mut self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        if params.get("systemPrompt").is_some_and(|value| !value.is_null()) {
            return Err(RpcError::invalid_params("session/new `systemPrompt` is not supported"));
        }
        let root = path_required_dir(params, "cwd", "session/new")?;
        self.known_roots.insert(root.clone());

        let mcp = parse_mcp_config(params).map_err(RpcError::invalid_params)?;
        let mut config = load_gateway_config_with_profile(&root, self.options.profile.as_deref())
            .map_err(RpcError::internal)?;
        self.options.overrides.apply(&mut config);
        let mut mode = PermissionMode::FullAccess;
        apply_config_entries(&root, &mut config, &mut mode, params.get("configOptions"))?;

        let created = manage::create_session(&root, None, Some("acp"), None, false)
            .map_err(RpcError::internal)?;
        let session = match Session::open_with_mcp(&root, &created.name, Options::default(), mcp) {
            Ok(session) => session,
            Err(err) => {
                let _ = manage::delete_session(&root, &created.name, true);
                return Err(RpcError::internal(err));
            }
        };
        for warning in session.startup_warnings() {
            eprintln!("[warn] {warning}");
        }

        let mut session_id = created.name.clone();
        while self.sessions.contains_key(&session_id) {
            self.next_fallback_id += 1;
            session_id = format!("{}-{}", created.name, self.next_fallback_id);
        }
        let cancel = session.cancel_handle();
        let config_options = build_config_options(&root, &config, mode);
        self.sessions.insert(
            session_id.clone(),
            AcpSession {
                root,
                config,
                cancel,
                cancel_requested: Arc::new(AtomicBool::new(false)),
                mode: Arc::new(AtomicU8::new(mode.to_u8())),
                permissions: Arc::new(Mutex::new(PermissionPolicy::default())),
                session: Some(session),
                busy: false,
                closing: false,
            },
        );
        Ok(json!({ "sessionId": session_id, "configOptions": config_options }))
    }

    fn session_resume(&mut self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session_id = required_session_id(params)?;
        if let Some(entry) = self.sessions.get(&session_id) {
            let mode = PermissionMode::from_u8(entry.mode.load(Ordering::Relaxed));
            return Ok(json!({
                "configOptions": build_config_options(&entry.root, &entry.config, mode)
            }));
        }
        let root = path_required_dir(params, "cwd", "session/resume")?;
        self.known_roots.insert(root.clone());
        if !manage::session_exists(&root, &session_id) {
            return Err(session_not_found(&session_id));
        }

        let mcp = parse_mcp_config(params).map_err(RpcError::invalid_params)?;
        let mut config = load_gateway_config_with_profile(&root, self.options.profile.as_deref())
            .map_err(RpcError::internal)?;
        self.options.overrides.apply(&mut config);
        let mut mode = PermissionMode::FullAccess;
        apply_config_entries(&root, &mut config, &mut mode, params.get("configOptions"))?;
        let session = Session::open_with_mcp(&root, &session_id, Options::default(), mcp)
            .map_err(RpcError::internal)?;
        for warning in session.startup_warnings() {
            eprintln!("[warn] {warning}");
        }
        let cancel = session.cancel_handle();
        let config_options = build_config_options(&root, &config, mode);
        self.sessions.insert(
            session_id.clone(),
            AcpSession {
                root,
                config,
                cancel,
                cancel_requested: Arc::new(AtomicBool::new(false)),
                mode: Arc::new(AtomicU8::new(mode.to_u8())),
                permissions: Arc::new(Mutex::new(PermissionPolicy::default())),
                session: Some(session),
                busy: false,
                closing: false,
            },
        );
        Ok(json!({ "configOptions": config_options }))
    }

    fn session_options(&mut self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let root = path_required_dir(params, "cwd", "session/options")?;
        self.known_roots.insert(root.clone());
        if let Some(session_id) = params.get("sessionId").and_then(Value::as_str) {
            if session_id.is_empty() {
                return Err(RpcError::invalid_params("`sessionId` must not be empty"));
            }
            if let Some(entry) = self.sessions.get(session_id) {
                let mode = PermissionMode::from_u8(entry.mode.load(Ordering::Relaxed));
                return Ok(json!({
                    "configOptions": build_config_options(&entry.root, &entry.config, mode)
                }));
            }
            if !manage::session_exists(&root, session_id) {
                return Err(session_not_found(session_id));
            }
        }
        let mut config = load_gateway_config_with_profile(&root, self.options.profile.as_deref())
            .map_err(RpcError::internal)?;
        self.options.overrides.apply(&mut config);
        Ok(json!({
            "configOptions": build_config_options(&root, &config, PermissionMode::FullAccess)
        }))
    }

    fn session_set_config_option(&mut self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session_id = required_session_id(params)?;
        let config_id = params
            .get("configId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| RpcError::invalid_params("`configId` is required"))?;
        let value = params
            .get("value")
            .ok_or_else(|| RpcError::invalid_params("`value` is required"))?;
        let Some(entry) = self.sessions.get_mut(&session_id) else {
            return Err(session_not_found(&session_id));
        };
        if entry.closing {
            return Err(session_not_found(&session_id));
        }
        let mut mode = PermissionMode::from_u8(entry.mode.load(Ordering::Relaxed));
        if !apply_config_value(&entry.root, &mut entry.config, &mut mode, config_id, value, true)? {
            return Err(RpcError::invalid_params(format!(
                "Unknown `configId` `{config_id}` or unsupported value"
            )));
        }
        entry.mode.store(mode.to_u8(), Ordering::Relaxed);
        let options = build_config_options(&entry.root, &entry.config, mode);
        Ok(json!({ "configOptions": options }))
    }

    fn session_set_mode(&mut self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session_id = required_session_id(params)?;
        let mode_id = params
            .get("modeId")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params("`modeId` is required"))?;
        let mode = PermissionMode::from_value(mode_id).ok_or_else(|| {
            RpcError::invalid_params(format!("Unknown modeId `{mode_id}`"))
        })?;
        let Some(entry) = self.sessions.get_mut(&session_id) else {
            return Err(session_not_found(&session_id));
        };
        entry.mode.store(mode.to_u8(), Ordering::Relaxed);
        Ok(json!({}))
    }

    fn session_delete(&mut self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session_id = required_session_id(params)?;
        let mut root = None;
        if let Some(entry) = self.sessions.get(&session_id) {
            if entry.busy {
                return Err(RpcError::busy(&session_id));
            }
            root = Some(entry.root.clone());
        }
        if root.is_some() {
            self.sessions.remove(&session_id);
        }
        if root.is_none() {
            root = self
                .known_roots
                .iter()
                .find(|root| manage::session_exists(root, &session_id))
                .cloned();
        }
        let Some(root) = root else {
            return Ok(json!({}));
        };
        if !manage::session_exists(&root, &session_id) {
            return Ok(json!({}));
        }
        manage::delete_session(&root, &session_id, true).map_err(RpcError::internal)?;
        Ok(json!({}))
    }

    fn session_list(&mut self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let root = match params.get("cwd").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            Some(_) => path_required_dir(params, "cwd", "session/list")?,
            None => match self.known_roots.iter().next().cloned() {
                Some(root) => root,
                None => return Ok(json!({ "sessions": [] })),
            },
        };
        self.known_roots.insert(root.clone());
        let offset = match params.get("cursor").and_then(Value::as_str) {
            None => 0usize,
            Some(cursor) => cursor
                .parse::<usize>()
                .map_err(|_| RpcError::invalid_params("Invalid `cursor`"))?,
        };
        let sessions = manage::list_sessions(&root, false).map_err(RpcError::internal)?;
        let total = sessions.len();
        let mut rows = Vec::new();
        for summary in sessions.into_iter().skip(offset).take(SESSION_LIST_PAGE) {
            rows.push(json!({
                "sessionId": summary.name,
                "cwd": root.to_string_lossy(),
                "title": summary.display_title,
                "updatedAt": iso8601_utc_ms(summary.updated_ms),
            }));
        }
        let mut result = Map::new();
        result.insert("sessions".to_owned(), Value::Array(rows));
        let next = offset.saturating_add(SESSION_LIST_PAGE);
        if next < total {
            result.insert("nextCursor".to_owned(), json!(next.to_string()));
        }
        Ok(Value::Object(result))
    }

    fn session_set_title(&mut self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session_id = required_session_id(params)?;
        let raw = params
            .get("title")
            .and_then(Value::as_str)
            .ok_or_else(|| RpcError::invalid_params("`title` is required"))?;
        let title: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        if title.is_empty() {
            return Err(RpcError::invalid_params("`title` must not be empty"));
        }
        let root = if let Some(entry) = self.sessions.get(&session_id) {
            entry.root.clone()
        } else {
            self.known_roots
                .iter()
                .find(|root| manage::session_exists(root, &session_id))
                .cloned()
                .ok_or_else(|| session_not_found(&session_id))?
        };
        let summary = manage::update_session_meta(
            &root,
            &session_id,
            MetaPatch { title: Some(Some(title.clone())), ..Default::default() },
        )
        .map_err(RpcError::internal)?;
        let stored = summary.title.unwrap_or(title);
        if self.sessions.contains_key(&session_id) {
            let _ = self.frames.notify(
                "session/update",
                json!({
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "session_info_update",
                        "title": stored,
                    }
                }),
            );
        }
        Ok(json!({ "title": stored }))
    }

    fn session_prompt(&mut self, id: &Value, params: &Map<String, Value>) -> Reply {
        let session_id = match params.get("sessionId").and_then(Value::as_str) {
            Some(session_id) if !session_id.is_empty() => session_id.to_owned(),
            _ => {
                return Reply::Immediate(Err(RpcError::invalid_params(
                    "session/prompt requires `sessionId`",
                )));
            }
        };
        let text = match prompt_text(params) {
            Ok(text) => text,
            Err(err) => return Reply::Immediate(Err(RpcError::invalid_params(err))),
        };
        let Some(entry) = self.sessions.get_mut(&session_id) else {
            return Reply::Immediate(Err(session_not_found(&session_id)));
        };
        if entry.closing {
            return Reply::Immediate(Err(session_not_found(&session_id)));
        }
        if entry.busy || entry.session.is_none() {
            return Reply::Immediate(Err(RpcError::busy(&session_id)));
        }
        let Some(mut session) = entry.session.take() else {
            return Reply::Immediate(Err(RpcError::busy(&session_id)));
        };
        entry.busy = true;
        // A cancelled previous turn leaves both flags set; a new prompt starts
        // a fresh turn and must not inherit that cancellation.
        entry.cancel_requested.store(false, Ordering::Relaxed);
        entry.cancel.store(false, Ordering::Relaxed);
        let root = entry.root.clone();
        let config = entry.config.clone();
        let cancel_requested = entry.cancel_requested.clone();
        let cancel = entry.cancel.clone();
        let mode = entry.mode.clone();
        let permissions = entry.permissions.clone();
        let frames = self.frames.clone();
        let tx = self.tx.clone();
        let request_id = id.clone();
        let id_key = rpc_id_key(id).unwrap_or_else(|| id.to_string());
        let worker_session_id = session_id.clone();
        let pending_requests = self.pending_client_requests.clone();
        let next_client_request_id = self.next_client_request_id.clone();
        self.in_flight_prompts.insert(id_key.clone(), session_id);

        thread::spawn(move || {
            let client = ResponsesClient::new(config.clone());
            let root_for_info = root.clone();
            let mut observer = AcpObserver::new(
                frames,
                worker_session_id.clone(),
                config.context_window,
                root,
                mode,
                permissions,
                cancel,
                pending_requests,
                next_client_request_id,
            );
            // A resumed session may have a pending run from a cancelled turn;
            // continue it with this prompt instead of rejecting the new turn.
            let result = if session.is_pending().unwrap_or(false) {
                session.continue_pending_observed(&client, Some(&text), &mut observer)
            } else {
                session.run_observed(&client, Some(&text), &mut observer, &mut || None)
            };
            if let Ok(final_text) = &result {
                observer.finish_text(final_text);
            }
            if result.is_ok() {
                if let Ok(detail) = manage::show_session(&root_for_info, &worker_session_id) {
                    observer.notify(json!({
                        "sessionUpdate": "session_info_update",
                        "title": detail.summary.display_title,
                    }));
                }
            }
            let cancelled = cancel_requested.load(Ordering::Relaxed)
                || result
                    .as_ref()
                    .err()
                    .is_some_and(|err| err.contains("cancelled by user"));
            let _ = tx.send(Event::Done(Box::new(PromptDone {
                id: request_id,
                id_key,
                session_id: worker_session_id,
                session,
                result,
                cancelled,
                usage: observer.prompt_usage(),
            })));
        });
        Reply::Deferred
    }

    fn finish_prompt(&mut self, done: PromptDone) {
        self.in_flight_prompts.remove(&done.id_key);
        let closing = match self.sessions.get_mut(&done.session_id) {
            Some(entry) => {
                entry.busy = false;
                if entry.closing {
                    true
                } else {
                    entry.session = Some(done.session);
                    false
                }
            }
            None => true,
        };
        if closing {
            self.sessions.remove(&done.session_id);
        }
        match stop_reason(&done.result, done.cancelled, done.usage) {
            Ok(result) => {
                self.frames.result(&done.id, result);
            }
            Err(err) => {
                self.frames.error_data(&done.id, err.code, err.message, err.data);
            }
        }
    }

    fn session_close(&mut self, params: &Map<String, Value>) -> Result<Value, RpcError> {
        let session_id = required_session_id(params)?;
        let busy = match self.sessions.get_mut(&session_id) {
            Some(entry) => {
                entry.cancel_requested.store(true, Ordering::Relaxed);
                entry.cancel.store(true, Ordering::Relaxed);
                entry.busy
            }
            None => return Ok(json!({})),
        };
        if busy {
            if let Some(entry) = self.sessions.get_mut(&session_id) {
                entry.closing = true;
            }
        } else {
            self.sessions.remove(&session_id);
        }
        Ok(json!({}))
    }

    fn cancel_session(&mut self, params: &Map<String, Value>) {
        let Some(session_id) = params.get("sessionId").and_then(Value::as_str) else {
            return;
        };
        if let Some(entry) = self.sessions.get_mut(session_id) {
            entry.cancel_requested.store(true, Ordering::Relaxed);
            entry.cancel.store(true, Ordering::Relaxed);
        }
    }

    fn cancel_all(&mut self) {
        for entry in self.sessions.values_mut() {
            entry.cancel_requested.store(true, Ordering::Relaxed);
            entry.cancel.store(true, Ordering::Relaxed);
        }
    }
}

fn initialize_response() -> Value {
    json!({
        "protocolVersion": PROTOCOL_VERSION,
        "agentCapabilities": {
            "loadSession": false,
            "promptCapabilities": { "image": false, "audio": false, "embeddedContext": true },
            "mcpCapabilities": { "http": true, "sse": false, "acp": false },
            "sessionCapabilities": {
                "list": {},
                "delete": {},
                "title": {},
                "options": {},
                "resume": {},
                "close": {}
            }
        },
        "agentInfo": {
            "name": "source_harness",
            "title": "SourceHarness",
            "version": env!("CARGO_PKG_VERSION")
        },
        "authMethods": []
    })
}

fn model_option_values(root: &Path, config: &GatewayConfig) -> Vec<(String, String)> {
    let mut choices = model_choices(root);
    if !choices.iter().any(|(value, _)| value == &config.model) {
        choices.insert(0, (config.model.clone(), config.model.clone()));
    }
    choices
}

fn effort_option_values(config: &GatewayConfig) -> Vec<(String, String)> {
    let mut values = vec!["none", "low", "medium", "high", "max"];
    let current = config.reasoning_effort.as_deref().unwrap_or("none");
    if !values.contains(&current) {
        values.push(current);
    }
    values
        .into_iter()
        .map(|value| {
            let label = match value {
                "none" => "None".to_owned(),
                other => {
                    let mut chars = other.chars();
                    match chars.next() {
                        Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str()),
                        None => other.to_owned(),
                    }
                }
            };
            (value.to_owned(), label)
        })
        .collect()
}

fn build_config_options(root: &Path, config: &GatewayConfig, mode: PermissionMode) -> Vec<Value> {
    let current_effort = config.reasoning_effort.as_deref().unwrap_or("none");
    let model_options: Vec<Value> = model_option_values(root, config)
        .into_iter()
        .map(|(value, name)| json!({ "value": value, "name": name }))
        .collect();
    let effort_options: Vec<Value> = effort_option_values(config)
        .into_iter()
        .map(|(value, name)| json!({ "value": value, "name": name }))
        .collect();
    vec![
        json!({
            "id": "model",
            "name": "Model",
            "description": "Model used for this session",
            "category": "model",
            "type": "select",
            "currentValue": config.model,
            "options": model_options,
        }),
        json!({
            "id": "effort",
            "name": "Reasoning effort",
            "description": "Reasoning effort used for model requests",
            "category": "thought_level",
            "type": "select",
            "currentValue": current_effort,
            "options": effort_options,
        }),
        json!({
            "id": "mode",
            "name": "Permission mode",
            "description": "Controls whether tools request approval before running",
            "category": "mode",
            "type": "select",
            "currentValue": mode.as_value(),
            "options": [
                { "value": "approve", "name": "Ask", "description": "Ask before running commands or changing files" },
                { "value": "smart_approve", "name": "Auto", "description": "Ask before changing files or running commands" },
                { "value": "auto", "name": "Full access", "description": "Run tools without asking for approval" }
            ],
        }),
    ]
}

fn apply_config_entries(
    root: &Path,
    config: &mut GatewayConfig,
    mode: &mut PermissionMode,
    entries: Option<&Value>,
) -> Result<(), RpcError> {
    let Some(entries) = entries else { return Ok(()) };
    let Value::Array(items) = entries else {
        return Err(RpcError::invalid_params("`configOptions` must be an array"));
    };
    let mut seen = BTreeSet::new();
    for item in items {
        let Some(object) = item.as_object() else {
            return Err(RpcError::invalid_params("each `configOptions` entry must be an object"));
        };
        let config_id = object
            .get("configId")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| RpcError::invalid_params("`configOptions` entry requires `configId`"))?;
        if !seen.insert(config_id.to_owned()) {
            return Err(RpcError::invalid_params(format!(
                "Duplicate `configId` in `configOptions`: {config_id}"
            )));
        }
        let value = object
            .get("value")
            .ok_or_else(|| RpcError::invalid_params("`configOptions` entry requires `value`"))?;
        // Spec: unknown ids or unappliable values are ignored on setup requests.
        let _ = apply_config_value(root, config, mode, config_id, value, false)?;
    }
    Ok(())
}

fn apply_config_value(
    root: &Path,
    config: &mut GatewayConfig,
    mode: &mut PermissionMode,
    config_id: &str,
    value: &Value,
    strict: bool,
) -> Result<bool, RpcError> {
    let invalid = |message: String| {
        if strict {
            Err(RpcError::invalid_params(message))
        } else {
            Ok(false)
        }
    };
    match config_id {
        "model" => {
            let Some(value) = value.as_str() else {
                return invalid("`model` requires a string value".to_owned());
            };
            let allowed = model_option_values(root, config)
                .iter()
                .any(|(candidate, _)| candidate == value);
            if !allowed {
                return invalid(format!("Unsupported model `{value}`"));
            }
            if !apply_model_choice(root, config, value) {
                return invalid(format!("Model `{value}` could not be applied"));
            }
            Ok(true)
        }
        "effort" => {
            let Some(value) = value.as_str() else {
                return invalid("`effort` requires a string value".to_owned());
            };
            if !effort_option_values(config).iter().any(|(candidate, _)| candidate == value) {
                return invalid(format!("Unsupported reasoning effort `{value}`"));
            }
            let normalized = value.trim();
            config.reasoning_effort = if normalized.is_empty()
                || normalized.eq_ignore_ascii_case("none")
                || normalized.eq_ignore_ascii_case("off")
            {
                None
            } else {
                Some(normalized.to_owned())
            };
            Ok(true)
        }
        "mode" => {
            let Some(value) = value.as_str() else {
                return invalid("`mode` requires a string value".to_owned());
            };
            let Some(parsed) = PermissionMode::from_value(value) else {
                return invalid(format!("Unsupported permission mode `{value}`"));
            };
            *mode = parsed;
            Ok(true)
        }
        other => invalid(format!("Unknown `configId` `{other}`")),
    }
}

fn iso8601_utc_ms(ms: u64) -> String {
    let secs = ms / 1000;
    let days = (secs / 86_400) as i64;
    let secs_of_day = secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}-{m:02}-{d:02}T{hour:02}:{minute:02}:{second:02}Z")
}

fn stop_reason(result: &Result<String, String>, cancelled: bool, usage: Option<Value>) -> Result<Value, RpcError> {
    let mut response = if cancelled {
        json!({ "stopReason": "cancelled" })
    } else {
        match result {
            Ok(_) => json!({ "stopReason": "end_turn" }),
            Err(err) if err.contains("cancelled by user") => json!({ "stopReason": "cancelled" }),
            Err(err) if err.contains("turn limit") || err.contains("Loop guard") => {
                json!({ "stopReason": "max_turn_requests" })
            }
            Err(err) => return Err(RpcError::internal(err.clone())),
        }
    };
    if let Some(usage) = usage {
        response["usage"] = usage;
    }
    Ok(response)
}

fn params_object(params: Option<&Value>) -> Result<Map<String, Value>, String> {
    match params {
        None | Some(Value::Null) => Ok(Map::new()),
        Some(Value::Object(map)) => Ok(map.clone()),
        Some(_) => Err("params must be an object".to_owned()),
    }
}

fn required_session_id(params: &Map<String, Value>) -> Result<String, RpcError> {
    params
        .get("sessionId")
        .and_then(Value::as_str)
        .filter(|session_id| !session_id.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| RpcError::invalid_params("`sessionId` is required"))
}

fn prompt_text(params: &Map<String, Value>) -> Result<String, String> {
    let Some(Value::Array(blocks)) = params.get("prompt") else {
        return Err("`prompt` must be an array of content blocks".to_owned());
    };
    let mut text = String::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(chunk) = block.get("text").and_then(Value::as_str) {
                    text.push_str(chunk);
                }
            }
            Some("resource") => {
                if let Some(chunk) = block.get("resource").and_then(|resource| resource.get("text")).and_then(Value::as_str) {
                    text.push_str(chunk);
                }
            }
            Some("resource_link") => {
                if let Some(uri) = block.get("uri").and_then(Value::as_str) {
                    text.push_str("\n[resource] ");
                    text.push_str(uri);
                    text.push('\n');
                }
            }
            _ => {}
        }
    }
    if text.trim().is_empty() {
        return Err("`prompt` contains no text content".to_owned());
    }
    Ok(text)
}

fn parse_mcp_config(params: &Map<String, Value>) -> Result<McpConfigFile, String> {
    let mut config = McpConfigFile::default();
    let Some(value) = params.get("mcpServers") else {
        return Ok(config);
    };
    let Value::Array(items) = value else {
        return Err("`mcpServers` must be an array".to_owned());
    };
    for item in items {
        let Some(server) = item.as_object() else {
            return Err("each MCP server must be an object".to_owned());
        };
        let name = server
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| "MCP server `name` is required".to_owned())?;
        let env = parse_pairs(server.get("env"), "env")?;
        let headers = parse_pairs(server.get("headers"), "headers")?;
        let command = server
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|command| !command.is_empty());
        let url = server
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|url| !url.is_empty());
        let entry = if let Some(command) = command {
            McpServerConfig {
                command: Some(command.to_owned()),
                args: string_array(server.get("args"))?,
                env,
                cwd: server.get("cwd").and_then(Value::as_str).map(str::to_owned),
                url: None,
                headers: BTreeMap::new(),
                timeout_secs: server.get("timeout_secs").and_then(Value::as_u64),
                disabled: false,
            }
        } else if let Some(url) = url {
            McpServerConfig {
                url: Some(url.to_owned()),
                headers,
                ..McpServerConfig::default()
            }
        } else {
            eprintln!("source_harness acp: ignoring MCP server `{name}` without `command` or `url`");
            continue;
        };
        config.mcp_servers.insert(name.to_owned(), entry);
    }
    Ok(config)
}

fn parse_pairs(value: Option<&Value>, label: &str) -> Result<BTreeMap<String, String>, String> {
    let mut pairs = BTreeMap::new();
    match value {
        None | Some(Value::Null) => {}
        Some(Value::Array(items)) => {
            for item in items {
                let name = item
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| format!("MCP `{label}` entries need a `name`"))?;
                let value = item
                    .get("value")
                    .and_then(Value::as_str)
                    .ok_or_else(|| format!("MCP `{label}` entries need a string `value`"))?;
                pairs.insert(name.to_owned(), value.to_owned());
            }
        }
        Some(Value::Object(map)) => {
            for (name, value) in map {
                if let Some(value) = value.as_str() {
                    pairs.insert(name.clone(), value.to_owned());
                }
            }
        }
        Some(_) => return Err(format!("MCP `{label}` must be an array or object")),
    }
    Ok(pairs)
}

fn string_array(value: Option<&Value>) -> Result<Vec<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "MCP `args` must contain only strings".to_owned())
            })
            .collect(),
        Some(_) => Err("MCP `args` must be an array".to_owned()),
    }
}

struct AcpObserver {
    frames: Frames,
    session_id: String,
    context_window: usize,
    root: PathBuf,
    mode: Arc<AtomicU8>,
    permissions: Arc<Mutex<PermissionPolicy>>,
    cancel: Arc<AtomicBool>,
    pending_requests: PendingClientRequests,
    next_client_request_id: Arc<AtomicU64>,
    active: BTreeMap<String, VecDeque<String>>,
    streamed_text: String,
    assistant_message_id: Option<String>,
    thought_message_id: Option<String>,
    total_usage: UsageMetrics,
    usage_reported: bool,
}

impl AcpObserver {
    #[allow(clippy::too_many_arguments)]
    fn new(
        frames: Frames,
        session_id: String,
        context_window: usize,
        root: PathBuf,
        mode: Arc<AtomicU8>,
        permissions: Arc<Mutex<PermissionPolicy>>,
        cancel: Arc<AtomicBool>,
        pending_requests: PendingClientRequests,
        next_client_request_id: Arc<AtomicU64>,
    ) -> Self {
        Self {
            frames,
            session_id,
            context_window,
            root,
            mode,
            permissions,
            cancel,
            pending_requests,
            next_client_request_id,
            active: BTreeMap::new(),
            streamed_text: String::new(),
            assistant_message_id: None,
            thought_message_id: None,
            total_usage: UsageMetrics::default(),
            usage_reported: false,
        }
    }

    fn notify(&self, update: Value) {
        self.frames.notify(
            "session/update",
            json!({ "sessionId": self.session_id, "update": update }),
        );
    }

    fn mode(&self) -> PermissionMode {
        PermissionMode::from_u8(self.mode.load(Ordering::Relaxed))
    }

    fn needs_approval(&self, name: &str, args: &str) -> bool {
        let mode = self.mode();
        if mode == PermissionMode::FullAccess || !tool_requires_approval(name, args) {
            return false;
        }
        // Orca's "auto" mode maps to `smart_approve`: file edits are applied
        // without asking, only commands/MCP calls still need confirmation.
        if mode == PermissionMode::SmartApprove && matches!(name, "edit" | "write") {
            return false;
        }
        self.permissions
            .lock()
            .map(|policy| {
                !policy.allow_tools.contains(name) && !policy.deny_tools.contains(name)
            })
            .unwrap_or(true)
    }

    fn next_message_id(&mut self, prefix: &str) -> String {
        // Orca maps `messageId` to a named message stream and drops chunks
        // whose id was already settled in an earlier turn. A per-observer
        // counter restarts at 1 on every prompt (and on agent restart), so
        // ids must include a process-wide unique component.
        static GLOBAL: std::sync::OnceLock<AtomicU64> = std::sync::OnceLock::new();
        let seq = GLOBAL
            .get_or_init(|| {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(0);
                AtomicU64::new((now_ms << 16) | u64::from(std::process::id()))
            })
            .fetch_add(1, Ordering::Relaxed);
        format!("{}-{prefix}-{seq}", self.session_id)
    }

    fn send_tool_status(&self, call_id: &str, status: &str) {
        self.notify(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": call_id,
            "status": status,
        }));
    }

    fn request_permission(&mut self, call_id: &str, name: &str, args: &str) -> Result<bool, String> {
        let parsed = if args.len() <= MAX_RAW_INPUT_BYTES {
            serde_json::from_str::<Value>(args).ok()
        } else {
            None
        };
        let request_id = self.next_client_request_id.fetch_add(1, Ordering::Relaxed);
        let id_value = json!(format!("source_harness-{request_id}"));
        let key = rpc_id_key(&id_value).ok_or_else(|| "Invalid permission request id".to_owned())?;
        let (tx, rx) = mpsc::channel();
        {
            let mut pending = self
                .pending_requests
                .lock()
                .map_err(|_| "Permission request map is poisoned".to_owned())?;
            pending.insert(key.clone(), tx);
        }
        let mut tool_call = Map::new();
        tool_call.insert("toolCallId".to_owned(), json!(call_id));
        tool_call.insert("title".to_owned(), json!(tool_title(name, parsed.as_ref())));
        tool_call.insert("kind".to_owned(), json!(tool_kind(name, parsed.as_ref())));
        tool_call.insert("status".to_owned(), json!("pending"));
        if let Some(raw) = &parsed {
            tool_call.insert("rawInput".to_owned(), raw.clone());
        } else if !args.is_empty() {
            tool_call.insert(
                "rawInput".to_owned(),
                json!({ "preview": truncate_utf8_bytes(args, MAX_RAW_INPUT_BYTES).0 }),
            );
        }
        if let Some(location) = tool_location(&self.root, parsed.as_ref()) {
            tool_call.insert("locations".to_owned(), json!([location]));
        }
        let params = json!({
            "sessionId": self.session_id,
            "toolCall": Value::Object(tool_call),
            "options": [
                { "optionId": "allow_once", "name": "Allow once", "kind": "allow_once" },
                { "optionId": "allow_always", "name": "Always allow", "kind": "allow_always" },
                { "optionId": "reject_once", "name": "Deny", "kind": "reject_once" },
                { "optionId": "reject_always", "name": "Always deny", "kind": "reject_always" }
            ]
        });
        let sent = self.frames.request(&id_value, "session/request_permission", params);
        if !sent {
            if let Ok(mut pending) = self.pending_requests.lock() {
                pending.remove(&key);
            }
            return Err("Client connection closed during permission request".to_owned());
        }
        let deadline = Instant::now() + Duration::from_secs(PERMISSION_TIMEOUT_SECS);
        let frame = loop {
            if self.cancel.load(Ordering::Relaxed) {
                if let Ok(mut pending) = self.pending_requests.lock() {
                    pending.remove(&key);
                }
                return Err("Permission request cancelled by user".to_owned());
            }
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(frame) => break frame,
                Err(RecvTimeoutError::Timeout) if Instant::now() >= deadline => {
                    if let Ok(mut pending) = self.pending_requests.lock() {
                        pending.remove(&key);
                    }
                    return Err("Permission request timed out".to_owned());
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("Permission request cancelled".to_owned());
                }
            }
        };
        if let Ok(mut pending) = self.pending_requests.lock() {
            pending.remove(&key);
        }
        let result = frame.get("result").unwrap_or(&frame);
        let outcome = result.get("outcome").and_then(Value::as_object);
        let outcome_kind = outcome
            .and_then(|outcome| outcome.get("outcome"))
            .and_then(Value::as_str)
            .unwrap_or("cancelled");
        if outcome_kind != "selected" {
            return Ok(false);
        }
        let option = outcome
            .and_then(|outcome| outcome.get("optionId"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let decision = match option {
            "allow_once" => true,
            "allow_always" => {
                if let Ok(mut policy) = self.permissions.lock() {
                    policy.allow_tools.insert(name.to_owned());
                }
                true
            }
            "reject_once" => false,
            "reject_always" => {
                if let Ok(mut policy) = self.permissions.lock() {
                    policy.deny_tools.insert(name.to_owned());
                }
                false
            }
            _ => false,
        };
        Ok(decision)
    }

    /// Non-streaming gateways report the assistant message only in the final
    /// response. Emit it once when no delta covered it; when deltas did stream,
    /// emit only the suffix the deltas did not reach.
    fn finish_text(&mut self, final_text: &str) {
        if final_text.is_empty() {
            return;
        }
        if self.streamed_text.is_empty() {
            self.on_text_delta(final_text);
            return;
        }
        if final_text == self.streamed_text {
            return;
        }
        if let Some(rest) = final_text.strip_prefix(&self.streamed_text) {
            if !rest.is_empty() {
                self.on_text_delta(rest);
            }
        }
    }

    fn prompt_usage(&self) -> Option<Value> {
        if !self.usage_reported {
            return None;
        }
        let usage = self.total_usage;
        let total = if usage.total_tokens == 0 {
            usage.input_tokens.saturating_add(usage.output_tokens)
        } else {
            usage.total_tokens
        };
        Some(json!({
            "totalTokens": total,
            "inputTokens": usage.input_tokens,
            "outputTokens": usage.output_tokens,
            "thoughtTokens": usage.reasoning_tokens,
            "cachedReadTokens": usage.cached_input_tokens,
            "cachedWriteTokens": 0,
        }))
    }
}

impl RunObserver for AcpObserver {
    fn on_turn_start(&mut self, _turn: usize) {
        self.assistant_message_id = None;
        self.thought_message_id = None;
    }

    fn on_model_response_usage(&mut self, usage: Option<&UsageMetrics>) {
        if usage.is_some() {
            self.usage_reported = true;
        }
    }

    fn on_text_delta(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        self.streamed_text.push_str(delta);
        let message_id = match &self.assistant_message_id {
            Some(message_id) => message_id.clone(),
            None => {
                let message_id = self.next_message_id("assistant");
                self.assistant_message_id = Some(message_id.clone());
                message_id
            }
        };
        self.notify(json!({
            "sessionUpdate": "agent_message_chunk",
            "messageId": message_id,
            "content": { "type": "text", "text": delta },
        }));
    }

    fn on_reasoning_delta(&mut self, delta: &str) {
        if delta.is_empty() {
            return;
        }
        let message_id = match &self.thought_message_id {
            Some(message_id) => message_id.clone(),
            None => {
                let message_id = self.next_message_id("thought");
                self.thought_message_id = Some(message_id.clone());
                message_id
            }
        };
        self.notify(json!({
            "sessionUpdate": "agent_thought_chunk",
            "messageId": message_id,
            "content": { "type": "text", "text": delta },
        }));
    }

    fn requires_tool_approval(&self, name: &str, args: &str) -> bool {
        self.needs_approval(name, args)
    }

    fn approve_tool(&mut self, call_id: &str, name: &str, args: &str) -> Result<(), String> {
        if self.mode() == PermissionMode::FullAccess || !tool_requires_approval(name, args) {
            return Ok(());
        }
        if self.mode() == PermissionMode::SmartApprove && matches!(name, "edit" | "write") {
            return Ok(());
        }
        let remembered = self.permissions.lock().ok().and_then(|policy| {
            if policy.deny_tools.contains(name) {
                Some(false)
            } else if policy.allow_tools.contains(name) {
                Some(true)
            } else {
                None
            }
        });
        let allowed = match remembered {
            Some(allowed) => allowed,
            None => self.request_permission(call_id, name, args)?,
        };
        if allowed {
            self.send_tool_status(call_id, "in_progress");
            Ok(())
        } else {
            Err("Permission denied by client".to_owned())
        }
    }

    fn on_tool_start(&mut self, call_id: &str, name: &str, args: &str) {
        let parsed = if args.len() <= MAX_RAW_INPUT_BYTES {
            serde_json::from_str::<Value>(args).ok()
        } else {
            None
        };
        let mut update = Map::new();
        update.insert("sessionUpdate".to_owned(), json!("tool_call"));
        update.insert("toolCallId".to_owned(), json!(call_id));
        update.insert("title".to_owned(), json!(tool_title(name, parsed.as_ref())));
        update.insert("name".to_owned(), json!(name));
        update.insert("kind".to_owned(), json!(tool_kind(name, parsed.as_ref())));
        let status = if self.needs_approval(name, args) { "pending" } else { "in_progress" };
        update.insert("status".to_owned(), json!(status));
        if let Some(raw) = &parsed {
            update.insert("rawInput".to_owned(), raw.clone());
        } else if !args.is_empty() {
            update.insert(
                "rawInput".to_owned(),
                json!({ "preview": truncate_utf8_bytes(args, MAX_RAW_INPUT_BYTES).0 }),
            );
        }
        if let Some(location) = tool_location(&self.root, parsed.as_ref()) {
            update.insert("locations".to_owned(), json!([location]));
        }
        self.active
            .entry(name.to_owned())
            .or_default()
            .push_back(call_id.to_owned());
        self.notify(Value::Object(update));
    }

    fn on_tool_progress(&mut self, name: &str, target: &str, elapsed_ms: u128, preview: &str) {
        if preview.is_empty() && target.is_empty() {
            return;
        }
        let Some(call_id) = self.active.get(name).and_then(|queue| queue.back()).cloned() else {
            return;
        };
        let mut output = Map::new();
        if !preview.is_empty() {
            output.insert("preview".to_owned(), json!(truncate_utf8_bytes(preview, 200).0));
        }
        if !target.is_empty() {
            output.insert("target".to_owned(), json!(truncate_utf8_bytes(target, 120).0));
        }
        output.insert("elapsed_ms".to_owned(), json!(elapsed_ms));
        let mut update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": call_id,
            "status": "in_progress",
            "rawOutput": Value::Object(output),
        });
        if !preview.is_empty() {
            let text = if target.is_empty() {
                preview.to_owned()
            } else {
                format!("{target}: {preview}")
            };
            update["content"] = json!([{
                "type": "content",
                "content": {
                    "type": "text",
                    "text": truncate_utf8_bytes(&text, 1000).0
                }
            }]);
        }
        self.notify(update);
    }

    fn on_tool_call(&mut self, trace: &ToolCallTrace) {
        let call_id = trace.operation.clone();
        let now_empty = if let Some(queue) = self.active.get_mut(&trace.name) {
            if let Some(position) = queue.iter().position(|id| id == &call_id) {
                queue.remove(position);
            }
            queue.is_empty()
        } else {
            false
        };
        if now_empty {
            self.active.remove(&trace.name);
        }
        let status = if trace.status == "ok" { "completed" } else { "failed" };
        let mut output = Map::new();
        output.insert("status".to_owned(), json!(trace.status));
        output.insert("bytes".to_owned(), json!(trace.response_bytes));
        output.insert("duration_ms".to_owned(), json!(trace.duration_ms));
        if let Some(result_ref) = &trace.result_ref {
            output.insert("result_ref".to_owned(), json!(result_ref));
        }
        if let Some(error_code) = &trace.error_code {
            output.insert("error_code".to_owned(), json!(error_code));
        }
        let mut update = json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": call_id,
            "name": trace.name,
            "status": status,
            "rawOutput": Value::Object(output),
        });
        if !trace.content_preview.is_empty() {
            update["content"] = json!([{
                "type": "content",
                "content": {
                    "type": "text",
                    "text": trace.content_preview
                }
            }]);
        }
        self.notify(update);
    }

    fn on_turn_complete(&mut self, metrics: &TurnMetrics) {
        let usage = &metrics.usage;
        self.total_usage.input_tokens = self.total_usage.input_tokens.saturating_add(usage.input_tokens);
        self.total_usage.cached_input_tokens = self.total_usage.cached_input_tokens.saturating_add(usage.cached_input_tokens);
        self.total_usage.output_tokens = self.total_usage.output_tokens.saturating_add(usage.output_tokens);
        self.total_usage.reasoning_tokens = self.total_usage.reasoning_tokens.saturating_add(usage.reasoning_tokens);
        self.total_usage.total_tokens = self.total_usage.total_tokens.saturating_add(usage.total_tokens);
        let used = metrics.usage.input_tokens;
        let size = if self.context_window == 0 {
            used
        } else {
            self.context_window as u64
        };
        self.notify(json!({
            "sessionUpdate": "usage_update",
            "used": used,
            "size": size,
        }));
    }
}

fn skip_leading_shell_assignment(s: &str) -> Option<&str> {
    let eq_pos = s.find('=')?;
    let name = &s[..eq_pos];
    let mut chars = name.chars();
    let first = chars.next()?;
    if !(first.is_ascii_alphabetic() || first == '_') || !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return None;
    }
    let val = &s[eq_pos + 1..];
    let (mut in_single, mut in_double, mut in_backtick, mut escaped) = (false, false, false, false);
    let mut paren_depth = 0usize;
    for (idx, ch) in val.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_single {
            if ch == '\'' { in_single = false; }
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if in_double {
            if ch == '"' { in_double = false; }
            continue;
        }
        if in_backtick {
            if ch == '`' { in_backtick = false; }
            continue;
        }
        match ch {
            '\'' => in_single = true,
            '"' => in_double = true,
            '`' => in_backtick = true,
            '(' => paren_depth += 1,
            ')' => {
                if paren_depth == 0 { return None; }
                paren_depth -= 1;
            }
            c if paren_depth == 0 && matches!(c, ' ' | '\t' | '\n' | '\r' | ';' | '&' | '|') => {
                return Some(&val[idx..]);
            }
            _ => {}
        }
    }
    if escaped || in_single || in_double || in_backtick || paren_depth > 0 {
        None
    } else {
        Some("")
    }
}

fn skip_assignment_separators(mut s: &str) -> &str {
    loop {
        let trimmed = s.trim_start_matches([' ', '\t', '\n', '\r', ';']);
        if let Some(rest) = trimmed.strip_prefix("&&").or_else(|| trimmed.strip_prefix("||")) {
            s = rest;
        } else {
            return trimmed;
        }
    }
}

fn summarize_exec_command(command: &str) -> &str {
    let mut rest = command.trim_start();
    let mut stripped_any = false;
    loop {
        let candidate = match rest.strip_prefix("export") {
            Some(after) if after.starts_with([' ', '\t']) => after.trim_start_matches([' ', '\t']),
            _ => rest,
        };
        let Some(after_assignment) = skip_leading_shell_assignment(candidate) else {
            break;
        };
        let valid_sep = after_assignment.is_empty()
            || after_assignment.starts_with([' ', '\t', '\n', '\r', ';'])
            || after_assignment.starts_with("&&")
            || after_assignment.starts_with("||");
        if !valid_sep {
            break;
        }
        stripped_any = true;
        rest = skip_assignment_separators(after_assignment);
    }
    if stripped_any && !rest.is_empty() {
        rest
    } else {
        command
    }
}

fn tool_title(name: &str, args: Option<&Value>) -> String {
    let detail = args.and_then(|args| {
        args.get("path")
            .and_then(Value::as_str)
            .or_else(|| args.get("command").and_then(Value::as_str))
            .or_else(|| args.get("pattern").and_then(Value::as_str))
    });
    match (name, detail) {
        ("read", Some(path)) => format!("Read {path}"),
        ("edit" | "write", Some(path)) => format!("Edit {path}"),
        ("exec", Some(command)) => {
            let summary = summarize_exec_command(command);
            format!("Run: {}", truncate_utf8_bytes(summary, 80).0)
        }
        (_, Some(detail)) => format!("{name}: {}", truncate_utf8_bytes(detail, 80).0),
        (_, None) => name.to_owned(),
    }
}

fn tool_kind(name: &str, args: Option<&Value>) -> &'static str {
    match name {
        "read" if args.is_some_and(|args| args.get("pattern").is_some()) => "search",
        "read" => "read",
        "edit" | "write" => "edit",
        "exec" | "job" => "execute",
        _ if name.starts_with("mcp__") => "fetch",
        _ => "other",
    }
}

fn tool_requires_approval(name: &str, args: &str) -> bool {
    match name {
        "read" | "skill" => false,
        "job" => serde_json::from_str::<Value>(args)
            .ok()
            .and_then(|args| args.get("action").and_then(Value::as_str).map(str::to_owned))
            .is_some_and(|action| action == "kill"),
        _ => true,
    }
}

fn tool_location(root: &Path, args: Option<&Value>) -> Option<Value> {
    let path = args?.get("path")?.as_str()?.trim();
    if path.is_empty() {
        return None;
    }
    let path = Path::new(path);
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    Some(json!({ "path": absolute.to_string_lossy() }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::sse::UsageMetrics;
    use std::io;

    #[derive(Clone, Default)]
    struct SharedLog(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedLog {
        fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .map_err(|_| io::Error::other("poisoned"))?
                .extend_from_slice(buffer);
            Ok(buffer.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn test_agent() -> (Agent, SharedLog, mpsc::Receiver<Event>) {
        let log = SharedLog::default();
        let frames = Frames::with_writer(Box::new(log.clone()));
        let (tx, rx) = mpsc::channel();
        (Agent::new(frames, AcpOptions::default(), tx), log, rx)
    }

    fn emitted(log: &SharedLog) -> Vec<Value> {
        let bytes = log.0.lock().unwrap().clone();
        String::from_utf8(bytes)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn initialize_agent(agent: &mut Agent, log: &SharedLog) {
        assert!(agent.handle_line(
            r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":1}}"#
        ));
        log.0.lock().unwrap().clear();
    }

    fn test_observer(log: &SharedLog, mode: PermissionMode) -> AcpObserver {
        let frames = Frames::with_writer(Box::new(log.clone()));
        AcpObserver::new(
            frames,
            "s-1".to_owned(),
            4096,
            PathBuf::from("C:/workspace"),
            Arc::new(AtomicU8::new(mode.to_u8())),
            Arc::new(Mutex::new(PermissionPolicy::default())),
            Arc::new(AtomicBool::new(false)),
            Arc::new(Mutex::new(BTreeMap::new())),
            Arc::new(AtomicU64::new(1)),
        )
    }

    #[test]
    fn initialize_advertises_acp_v1_and_close_support() {
        let (mut agent, log, _rx) = test_agent();
        assert!(agent.handle_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1}}"#
        ));
        let frames = emitted(&log);
        assert_eq!(frames.len(), 1);
        let result = &frames[0]["result"];
        assert_eq!(frames[0]["id"], 1);
        assert_eq!(result["protocolVersion"], 1);
        assert_eq!(result["agentCapabilities"]["loadSession"], false);
        assert_eq!(result["agentCapabilities"]["sessionCapabilities"]["list"], json!({}));
        assert_eq!(result["agentCapabilities"]["sessionCapabilities"]["delete"], json!({}));
        assert_eq!(result["agentCapabilities"]["sessionCapabilities"]["title"], json!({}));
        assert_eq!(result["agentCapabilities"]["sessionCapabilities"]["options"], json!({}));
        assert_eq!(result["agentCapabilities"]["sessionCapabilities"]["close"], json!({}));
        assert_eq!(result["agentCapabilities"]["sessionCapabilities"]["resume"], json!({}));
        assert_eq!(result["agentInfo"]["name"], "source_harness");
    }

    #[test]
    fn initialize_negotiates_v1_for_a_newer_requested_version() {
        let (mut agent, log, _rx) = test_agent();
        assert!(agent.handle_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":2}}"#
        ));
        let frames = emitted(&log);
        assert_eq!(frames[0]["result"]["protocolVersion"], 1);
    }

    #[test]
    fn requests_before_initialize_are_rejected() {
        let (mut agent, log, _rx) = test_agent();
        assert!(agent.handle_line(
            r#"{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/tmp","mcpServers":[]}}"#
        ));
        let frames = emitted(&log);
        assert_eq!(frames[0]["error"]["code"], INVALID_REQUEST);
    }

    #[test]
    fn jsonrpc_error_codes_cover_unknown_method_and_null_id() {
        let (mut agent, log, _rx) = test_agent();
        initialize_agent(&mut agent, &log);
        agent.handle_line(r#"{"jsonrpc":"2.0","id":7,"method":"session/unknown"}"#);
        agent.handle_line(r#"{"jsonrpc":"2.0","id":null,"method":"initialize"}"#);
        let frames = emitted(&log);
        assert_eq!(frames[0]["error"]["code"], METHOD_NOT_FOUND);
        assert_eq!(frames[1]["error"]["code"], INVALID_REQUEST);
    }

    #[test]
    fn invalid_json_reports_parse_error_with_null_id() {
        let (mut agent, log, _rx) = test_agent();
        agent.handle_line("{not json");
        let frames = emitted(&log);
        assert_eq!(frames[0]["id"], Value::Null);
        assert_eq!(frames[0]["error"]["code"], PARSE_ERROR);
    }

    #[test]
    fn session_new_rejects_relative_or_missing_cwd() {
        let (mut agent, log, _rx) = test_agent();
        initialize_agent(&mut agent, &log);
        agent.handle_line(
            r#"{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"cwd":"relative/path","mcpServers":[]}}"#,
        );
        agent.handle_line(r#"{"jsonrpc":"2.0","id":3,"method":"session/new","params":{}}"#);
        let frames = emitted(&log);
        assert_eq!(frames[0]["error"]["code"], INVALID_PARAMS);
        assert_eq!(frames[1]["error"]["code"], INVALID_PARAMS);
    }

    #[test]
    fn resume_reopens_a_persisted_session_and_rejects_unknown_ids() {
        let workspace = tempfile::tempdir().unwrap();
        let created = manage::create_session(
            workspace.path(), None, Some("acp"), Some("ACP session"), false,
        ).unwrap();
        drop(Session::open(workspace.path(), &created.name, Options::default()).unwrap());

        let (mut agent, log, _rx) = test_agent();
        initialize_agent(&mut agent, &log);
        let cwd = workspace.path().to_str().unwrap();
        let request = json!({
            "jsonrpc": "2.0", "id": 11, "method": "session/resume",
            "params": { "sessionId": created.name, "cwd": cwd, "mcpServers": [] }
        });
        assert!(agent.handle_line(&request.to_string()));
        let frames = emitted(&log);
        assert!(frames[0]["result"].is_object(), "{frames:?}");
        assert!(agent.sessions.contains_key(&created.name));

        let missing = json!({
            "jsonrpc": "2.0", "id": 12, "method": "session/resume",
            "params": { "sessionId": "missing", "cwd": cwd, "mcpServers": [] }
        });
        assert!(agent.handle_line(&missing.to_string()));
        let frames = emitted(&log);
        assert_eq!(frames[1]["error"]["code"], RESOURCE_NOT_FOUND, "{frames:?}");
        assert_eq!(frames[1]["error"]["data"]["sessionId"], "missing");
    }

    #[test]
    fn session_busy_uses_internal_error_not_auth_required() {
        let workspace = tempfile::tempdir().unwrap();
        let (mut agent, log, _rx) = test_agent();
        initialize_agent(&mut agent, &log);
        let request = json!({
            "jsonrpc": "2.0", "id": 1, "method": "session/new",
            "params": { "cwd": workspace.path(), "mcpServers": [] }
        });
        assert!(agent.handle_line(&request.to_string()));
        let frames = emitted(&log);
        let session_id = frames[0]["result"]["sessionId"].as_str().unwrap().to_owned();
        assert!(frames[0]["result"]["configOptions"].is_array(), "{frames:?}");
        log.0.lock().unwrap().clear();
        agent.sessions.get_mut(&session_id).unwrap().busy = true;
        let prompt = json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/prompt",
            "params": { "sessionId": session_id, "prompt": [{"type": "text", "text": "hi"}] }
        });
        assert!(agent.handle_line(&prompt.to_string()));
        let frames = emitted(&log);
        assert_eq!(frames[0]["error"]["code"], -32603, "{frames:?}");
        assert_eq!(frames[0]["error"]["message"], "session_busy");
        assert_eq!(frames[0]["error"]["data"]["errorName"], "SessionBusy");
    }

    #[test]
    fn config_options_support_model_effort_and_mode_writes() {
        let workspace = tempfile::tempdir().unwrap();
        let (mut agent, log, _rx) = test_agent();
        initialize_agent(&mut agent, &log);
        let request = json!({
            "jsonrpc": "2.0", "id": 1, "method": "session/new",
            "params": { "cwd": workspace.path(), "mcpServers": [] }
        });
        assert!(agent.handle_line(&request.to_string()));
        let frames = emitted(&log);
        let session_id = frames[0]["result"]["sessionId"].as_str().unwrap().to_owned();
        let options = frames[0]["result"]["configOptions"].as_array().unwrap();
        assert!(options.iter().any(|option| option["id"] == "model" && option["category"] == "model"));
        assert!(options.iter().any(|option| option["id"] == "effort" && option["category"] == "thought_level"));
        assert!(options.iter().any(|option| option["id"] == "mode" && option["category"] == "mode"));
        log.0.lock().unwrap().clear();

        let effort = json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/set_config_option",
            "params": { "sessionId": session_id, "configId": "effort", "value": "high" }
        });
        assert!(agent.handle_line(&effort.to_string()));
        let frames = emitted(&log);
        let effort_option = frames[0]["result"]["configOptions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|option| option["id"] == "effort")
            .unwrap();
        assert_eq!(effort_option["currentValue"], "high");

        let mode = json!({
            "jsonrpc": "2.0", "id": 3, "method": "session/set_config_option",
            "params": { "sessionId": session_id, "configId": "mode", "value": "approve" }
        });
        assert!(agent.handle_line(&mode.to_string()));
        let frames = emitted(&log);
        assert_eq!(frames[1]["result"]["configOptions"][2]["currentValue"], "approve");

        let invalid = json!({
            "jsonrpc": "2.0", "id": 4, "method": "session/set_config_option",
            "params": { "sessionId": session_id, "configId": "missing", "value": "x" }
        });
        assert!(agent.handle_line(&invalid.to_string()));
        let frames = emitted(&log);
        assert_eq!(frames[2]["error"]["code"], INVALID_PARAMS);
    }

    #[test]
    fn session_list_title_and_delete_round_trip() {
        let workspace = tempfile::tempdir().unwrap();
        let (mut agent, log, _rx) = test_agent();
        initialize_agent(&mut agent, &log);
        let new_session = json!({
            "jsonrpc": "2.0", "id": 1, "method": "session/new",
            "params": { "cwd": workspace.path(), "mcpServers": [] }
        });
        assert!(agent.handle_line(&new_session.to_string()));
        let frames = emitted(&log);
        let session_id = frames[0]["result"]["sessionId"].as_str().unwrap().to_owned();
        log.0.lock().unwrap().clear();

        let list = json!({
            "jsonrpc": "2.0", "id": 2, "method": "session/list",
            "params": { "cwd": workspace.path() }
        });
        assert!(agent.handle_line(&list.to_string()));
        let frames = emitted(&log);
        let sessions = frames[0]["result"]["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["sessionId"], session_id);
        assert!(sessions[0]["updatedAt"].as_str().unwrap().ends_with('Z'));
        log.0.lock().unwrap().clear();

        let rename = json!({
            "jsonrpc": "2.0", "id": 3, "method": "session/set_title",
            "params": { "sessionId": session_id, "title": "  My   session  " }
        });
        assert!(agent.handle_line(&rename.to_string()));
        let frames = emitted(&log);
        assert_eq!(frames[0]["params"]["update"]["sessionUpdate"], "session_info_update");
        assert_eq!(frames[1]["result"]["title"], "My session");
        log.0.lock().unwrap().clear();

        let delete = json!({
            "jsonrpc": "2.0", "id": 4, "method": "session/delete",
            "params": { "sessionId": session_id }
        });
        assert!(agent.handle_line(&delete.to_string()));
        let frames = emitted(&log);
        assert!(frames[0]["result"].is_object());
        assert!(!agent.sessions.contains_key(&session_id));
        log.0.lock().unwrap().clear();
        let list_after = json!({
            "jsonrpc": "2.0", "id": 5, "method": "session/list",
            "params": { "cwd": workspace.path() }
        });
        assert!(agent.handle_line(&list_after.to_string()));
        let frames = emitted(&log);
        assert_eq!(frames[0]["result"]["sessions"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn prompt_text_joins_text_blocks_and_embedded_resources() {
        let params = json!({
            "prompt": [
                {"type": "text", "text": "first "},
                {"type": "resource", "resource": {"uri": "file:///a.txt", "text": "second"}},
                {"type": "image", "data": "ignored", "mimeType": "image/png"}
            ]
        });
        let parsed = params.as_object().unwrap().clone();
        assert_eq!(prompt_text(&parsed).unwrap(), "first second");
    }

    #[test]
    fn mcp_servers_accept_acp_env_and_header_arrays() {
        let params = json!({
            "mcpServers": [
                {"name": "stdio", "command": "node", "args": ["server.js"],
                 "env": [{"name": "TOKEN", "value": "abc"}]},
                {"name": "http", "url": "https://mcp.example/sse",
                 "headers": [{"name": "Authorization", "value": "Bearer x"}]}
            ]
        });
        let parsed = params.as_object().unwrap().clone();
        let config = parse_mcp_config(&parsed).unwrap();
        let stdio = &config.mcp_servers["stdio"];
        assert_eq!(stdio.command.as_deref(), Some("node"));
        assert_eq!(stdio.env["TOKEN"], "abc");
        let http = &config.mcp_servers["http"];
        assert_eq!(http.url.as_deref(), Some("https://mcp.example/sse"));
        assert_eq!(http.headers["Authorization"], "Bearer x");
    }

    #[test]
    fn observer_emits_mybuddy_compatible_session_updates() {
        let log = SharedLog::default();
        let mut observer = test_observer(&log, PermissionMode::FullAccess);

        observer.on_text_delta("hello");
        observer.on_reasoning_delta("thinking");
        observer.on_tool_start("op-1", "read", r#"{"path":"README.md"}"#);
        observer.on_tool_progress("read", "README.md", 12, "1: hello");
        observer.on_tool_call(&ToolCallTrace {
            turn: 1,
            event_seq: 2,
            checkpoint_seq: None,
            workspace_changed: false,
            operation: "op-1".to_owned(),
            name: "read".to_owned(),
            arguments: r#"{"path":"README.md"}"#.to_owned(),
            response_bytes: 42,
            content_preview: "1: hello".to_owned(),
            status: "ok".to_owned(),
            delivery: None,
            result_ref: None,
            error_code: None,
            duration_ms: 5,
        });
        observer.on_model_response_usage(Some(&UsageMetrics {
            input_tokens: 100,
            cached_input_tokens: 0,
            output_tokens: 10,
            reasoning_tokens: 0,
            total_tokens: 110,
        }));
        observer.on_turn_complete(&TurnMetrics {
            turn: 1,
            reasoning_item_count: 0,
            function_calls: Vec::new(),
            usage: UsageMetrics {
                input_tokens: 100,
                cached_input_tokens: 0,
                output_tokens: 10,
                reasoning_tokens: 0,
                total_tokens: 110,
            },
            latency_ms: 7,
        });

        let frames = emitted(&log);
        let updates: Vec<&Value> = frames
            .iter()
            .map(|frame| &frame["params"]["update"])
            .collect();
        assert_eq!(updates.len(), 6);
        assert_eq!(updates[0]["sessionUpdate"], "agent_message_chunk");
        assert_eq!(updates[1]["sessionUpdate"], "agent_thought_chunk");
        assert_eq!(updates[2]["sessionUpdate"], "tool_call");
        assert_eq!(updates[2]["toolCallId"], "op-1");
        assert_eq!(updates[2]["kind"], "read");
        assert_eq!(updates[2]["status"], "in_progress");
        let location = updates[2]["locations"][0]["path"].as_str().unwrap();
        assert!(location.starts_with("C:/workspace"));
        assert!(location.ends_with("README.md"));
        assert_eq!(updates[3]["sessionUpdate"], "tool_call_update");
        assert_eq!(updates[3]["status"], "in_progress");
        assert_eq!(updates[4]["status"], "completed");
        assert_eq!(updates[4]["rawOutput"]["status"], "ok");
        assert_eq!(updates[4]["content"][0]["content"]["text"], "1: hello");
        assert_eq!(updates[5]["sessionUpdate"], "usage_update");
        assert_eq!(updates[5]["used"], 100);
        assert_eq!(updates[5]["size"], 4096);
        let usage = observer.prompt_usage().expect("reported usage");
        assert_eq!(usage["inputTokens"], 100);
        assert_eq!(usage["outputTokens"], 10);
        assert_eq!(usage["totalTokens"], 110);
    }

    #[test]
    fn prompt_response_carries_usage_and_accumulates_turns() {
        let log = SharedLog::default();
        let mut observer = test_observer(&log, PermissionMode::FullAccess);
        observer.on_model_response_usage(Some(&UsageMetrics {
            input_tokens: 100, cached_input_tokens: 80, output_tokens: 10, reasoning_tokens: 3, total_tokens: 110,
        }));
        observer.on_turn_complete(&TurnMetrics {
            turn: 1, reasoning_item_count: 0, function_calls: Vec::new(),
            usage: UsageMetrics { input_tokens: 100, cached_input_tokens: 80, output_tokens: 10, reasoning_tokens: 3, total_tokens: 110 },
            latency_ms: 1,
        });
        observer.on_turn_complete(&TurnMetrics {
            turn: 2, reasoning_item_count: 0, function_calls: Vec::new(),
            usage: UsageMetrics { input_tokens: 20, cached_input_tokens: 10, output_tokens: 5, reasoning_tokens: 1, total_tokens: 25 },
            latency_ms: 1,
        });
        let usage = observer.prompt_usage().unwrap();
        assert_eq!(usage["inputTokens"], 120);
        assert_eq!(usage["cachedReadTokens"], 90);
        assert_eq!(usage["outputTokens"], 15);
        assert_eq!(usage["thoughtTokens"], 4);
        assert_eq!(usage["totalTokens"], 135);

        let response = stop_reason(&Ok("done".to_owned()), false, Some(usage.clone())).ok().expect("prompt response");
        assert_eq!(response["stopReason"], "end_turn");
        assert_eq!(response["usage"], usage);
    }

    #[test]
    fn final_text_fills_only_the_unstreamed_suffix() {
        let log = SharedLog::default();
        let mut observer = test_observer(&log, PermissionMode::FullAccess);

        observer.finish_text("hello");
        observer.finish_text("hello");
        assert_eq!(emitted(&log).len(), 1, "a repeated final text must not duplicate");

        let log = SharedLog::default();
        let mut observer = test_observer(&log, PermissionMode::FullAccess);
        observer.on_text_delta("hel");
        observer.finish_text("hello");
        let frames = emitted(&log);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0]["params"]["update"]["content"]["text"], "hel");
        assert_eq!(frames[1]["params"]["update"]["content"]["text"], "lo");
        assert_eq!(
            frames[0]["params"]["update"]["messageId"],
            frames[1]["params"]["update"]["messageId"]
        );
    }

    #[test]
    fn message_ids_are_unique_across_prompts_and_observers() {
        let log = SharedLog::default();
        let mut first = test_observer(&log, PermissionMode::FullAccess);
        first.on_reasoning_delta("thinking 1");
        first.on_text_delta("answer 1");
        let mut second = test_observer(&log, PermissionMode::FullAccess);
        second.on_reasoning_delta("thinking 2");
        second.on_text_delta("answer 2");

        let frames = emitted(&log);
        let ids: Vec<&str> = frames
            .iter()
            .map(|frame| frame["params"]["update"]["messageId"].as_str().unwrap())
            .collect();
        assert_eq!(ids.len(), 4);
        let unique: BTreeSet<&str> = ids.iter().copied().collect();
        assert_eq!(unique.len(), 4, "messageIds must never be reused: {ids:?}");
    }

    #[test]
    fn approval_policy_only_gates_mutating_tools() {
        assert!(!tool_requires_approval("read", r#"{"path":"README.md"}"#));
        assert!(tool_requires_approval("exec", r#"{"command":"ls"}"#));
        assert!(tool_requires_approval("edit", r#"{"path":"a.txt"}"#));
        assert!(!tool_requires_approval("job", r#"{"action":"list"}"#));
        assert!(tool_requires_approval("job", r#"{"action":"kill","id":"b1"}"#));
    }

    #[test]
    fn smart_approve_skips_edits_and_remembers_allow_always() {
        let log = SharedLog::default();
        let observer = test_observer(&log, PermissionMode::SmartApprove);
        assert!(!observer.requires_tool_approval("edit", r#"{"path":"a.txt"}"#));
        assert!(!observer.requires_tool_approval("write", r#"{"path":"a.txt"}"#));
        assert!(observer.requires_tool_approval("exec", r#"{"command":"ls"}"#));
        observer
            .permissions
            .lock()
            .unwrap()
            .allow_tools
            .insert("exec".to_owned());
        assert!(!observer.requires_tool_approval("exec", r#"{"command":"ls"}"#));
        assert!(!observer.requires_tool_approval("exec", r#"{"command":"ls"}"#));
    }

    #[test]
    fn tool_title_strips_leading_shell_assignments_and_falls_back_when_empty() {
        let title = |cmd: &str| tool_title("exec", Some(&json!({"command": cmd})));
        assert_eq!(
            title("R=/very/long/path/inside/cargo/registry/src/crate-0.1.0; grep -rn foo $R"),
            "Run: grep -rn foo $R"
        );
        assert_eq!(
            title("A=$(hyprctl clients -j | jq -r '.[0].address'); hyprctl dispatch focuswindow $A"),
            "Run: hyprctl dispatch focuswindow $A"
        );
        assert_eq!(
            title("LIBCLANG_PATH=/opt/clang BINDGEN_EXTRA_CLANG_ARGS=\"-I/a -I/b\" nsh package --target linux"),
            "Run: nsh package --target linux"
        );
        assert_eq!(
            title("export FOO=/tmp/one; export_logs=/tmp/two && cargo test"),
            "Run: cargo test"
        );
        assert_eq!(title("R=/only/assignment"), "Run: R=/only/assignment");
        assert_eq!(title("A=1; B=2; "), "Run: A=1; B=2; ");
        assert_eq!(title("python3 -c \"x=1; y=2\""), "Run: python3 -c \"x=1; y=2\"");
    }
}

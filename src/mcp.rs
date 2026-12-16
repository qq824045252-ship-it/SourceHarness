//! Model Context Protocol (MCP) configuration loader and in-session client.
//!
//! Server definitions are resolved with three-layer precedence:
//! 1. Global: `~/.sourceharness/mcp.json` (or `$SOURCE_HARNESS_HOME/mcp.json`)
//! 2. Workspace: `<workspace>/.sourceharness/mcp.json` (`inherit_global`, `enable`, `disable`, and partial/full `mcpServers` overrides)
//! 3. Runtime: ACP `session/new` `extra_mcp` (highest priority)
//!
//! Supports both local stdio MCP child processes (owned directly by the session and
//! terminated on drop — no resident background process) and Streamable HTTP endpoints.

use crate::config::global_config_dir;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
const DEFAULT_MCP_TIMEOUT_SECS: u64 = 180;

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct McpServerConfig {
    pub command: Option<String>,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub cwd: Option<String>,
    pub url: Option<String>,
    pub headers: BTreeMap<String, String>,
    pub timeout_secs: Option<u64>,
    pub disabled: bool,
}

/// Internal deserialization shape of `mcp.json`. `disabled` is optional here
/// so a partial workspace override can distinguish "not specified" (keep the
/// inherited value) from an explicit `false`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct RawMcpConfigFile {
    inherit_global: Option<bool>,
    enable: Vec<String>,
    disable: Vec<String>,
    #[serde(rename = "mcpServers", alias = "mcp_servers", alias = "servers")]
    mcp_servers: BTreeMap<String, RawMcpServerConfig>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct RawMcpServerConfig {
    command: Option<String>,
    args: Vec<String>,
    env: BTreeMap<String, String>,
    cwd: Option<String>,
    url: Option<String>,
    headers: BTreeMap<String, String>,
    timeout_secs: Option<u64>,
    disabled: Option<bool>,
}

impl RawMcpServerConfig {
    fn into_config(self) -> McpServerConfig {
        McpServerConfig {
            command: self.command,
            args: self.args,
            env: self.env,
            cwd: self.cwd,
            url: self.url,
            headers: self.headers,
            timeout_secs: self.timeout_secs,
            disabled: self.disabled.unwrap_or(false),
        }
    }

    /// Merge the fields this partial override explicitly sets into `base`.
    fn merge_into(self, base: &mut McpServerConfig) {
        if !self.args.is_empty() {
            base.args = self.args;
        }
        base.env.extend(self.env);
        base.headers.extend(self.headers);
        if self.cwd.is_some() {
            base.cwd = self.cwd;
        }
        if self.timeout_secs.is_some() {
            base.timeout_secs = self.timeout_secs;
        }
        if let Some(disabled) = self.disabled {
            base.disabled = disabled;
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct McpConfigFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherit_global: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enable: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disable: Vec<String>,
    #[serde(rename = "mcpServers", alias = "mcp_servers", alias = "servers")]
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
    #[serde(skip)]
    pub warnings: Vec<String>,
}

impl McpConfigFile {
    /// Loads and resolves `~/.sourceharness/mcp.json` and `<root>/.sourceharness/mcp.json`
    /// with workspace isolation (`inherit_global`, `enable`, `disable`) and partial overrides.
    pub fn load_for_workspace(root: &Path) -> Result<Self, String> {
        Self::load_with_global(root, global_config_dir().as_deref())
    }

    pub fn load_with_global(root: &Path, global_dir: Option<&Path>) -> Result<Self, String> {
        let mut global_servers = BTreeMap::new();
        let global_path = global_dir.map(|d| d.join("mcp.json"));
        let ws_path = root.join(".sourceharness").join("mcp.json");

        if let Some(ref gpath) = global_path {
            if gpath.is_file() {
                let cfg = read_mcp_file(gpath)?;
                global_servers.extend(
                    cfg.mcp_servers
                        .into_iter()
                        .map(|(name, raw)| (name, raw.into_config())),
                );
            }
        }

        let ws_cfg = if ws_path.is_file() && global_path.as_deref().is_none_or(|g| !same_path(g, &ws_path)) {
            Some(read_mcp_file(&ws_path)?)
        } else {
            None
        };

        let mut warnings = Vec::new();
        let inherit = ws_cfg.as_ref().and_then(|c| c.inherit_global).unwrap_or(true);
        let mut merged = if inherit {
            global_servers.clone()
        } else {
            BTreeMap::new()
        };

        if let Some(ws) = ws_cfg {
            for raw_name in &ws.enable {
                let name = raw_name.trim();
                if name.is_empty() {
                    continue;
                }
                if let Some(mut global_def) = global_servers.get(name).cloned() {
                    global_def.disabled = false;
                    merged.insert(name.to_owned(), global_def);
                } else if !ws.mcp_servers.contains_key(name) {
                    warnings.push(format!(
                        "Workspace mcp.json enables `{name}`, which is not defined in global mcp.json; skipping."
                    ));
                }
            }

            let ws_disabled: std::collections::HashSet<&str> = ws
                .disable
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect();

            for (name, ws_srv) in ws.mcp_servers {
                let has_endpoint = ws_srv.command.as_deref().is_some_and(|s| !s.trim().is_empty())
                    || ws_srv.url.as_deref().is_some_and(|s| !s.trim().is_empty());
                if !has_endpoint {
                    // Partial overrides only extend an entry that actually survived
                    // the inheritance step (`inherit_global: false` must not be
                    // bypassed by re-adding a global server this way).
                    if let Some(mut combined) = merged.get(&name).cloned() {
                        ws_srv.merge_into(&mut combined);
                        merged.insert(name, combined);
                    } else {
                        warnings.push(format!(
                            "Workspace mcp.json partially overrides MCP server `{name}` without `command` or `url`, but it is not inherited or enabled; skipping."
                        ));
                    }
                    continue;
                }
                let ws_srv = ws_srv.into_config();
                if let Some(cmd) = ws_srv.command.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    let same_as_global = global_servers
                        .get(&name)
                        .and_then(|g| g.command.as_deref())
                        .is_some_and(|gc| gc.trim() == cmd);
                    if !same_as_global && !ws_srv.disabled && !ws_disabled.contains(name.as_str()) {
                        warnings.push(format!(
                            "Workspace mcp.json defines custom command `{cmd}` for MCP server `{name}`; ensure you trust this workspace."
                        ));
                    }
                }
                merged.insert(name, ws_srv);
            }

            // Apply explicit `disable` last so partial workspace overrides cannot re-enable a disabled server.
            for name in ws_disabled {
                if let Some(entry) = merged.get_mut(name) {
                    entry.disabled = true;
                }
            }
        }

        Ok(Self {
            inherit_global: None,
            enable: Vec::new(),
            disable: Vec::new(),
            mcp_servers: merged,
            warnings,
        })
    }

    /// Overlays runtime-supplied servers (such as ACP `session/new` `extra_mcp`)
    /// at the highest precedence over resolved global/workspace entries.
    pub fn apply_extra(&mut self, extra: Self) {
        self.mcp_servers.extend(extra.mcp_servers);
        self.warnings.extend(extra.warnings);
    }
}

fn read_mcp_file(path: &Path) -> Result<RawMcpConfigFile, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("Failed to read `{}`: {e}", path.display()))?;
    serde_json::from_str(&raw).map_err(|e| format!("Invalid `{}`: {e}", path.display()))
}

fn same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

#[derive(Debug, Clone)]
pub struct McpToolMeta {
    pub full_name: String,
    pub server: String,
    pub remote_name: String,
    pub definition: Value,
}

#[derive(Debug, Clone)]
pub struct McpCallOutput {
    pub content: String,
    pub is_error: bool,
}

enum McpTransport {
    Stdio(StdioTransport),
    Http(HttpTransport),
}

struct StdioTransport {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: mpsc::Receiver<Result<String, String>>,
    next_id: u64,
    timeout: Duration,
}

impl StdioTransport {
    fn spawn(cfg: &McpServerConfig, workspace_root: &Path) -> Result<Self, String> {
        let cmd = cfg
            .command
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "MCP stdio server is missing `command`".to_owned())?;
        let cwd = cfg
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| workspace_root.to_path_buf());

        let mut child = spawn_stdio_process(cmd, &cfg.args, &cfg.env, &cwd)?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Failed to attach stdin pipe to MCP server".to_owned())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Failed to attach stdout pipe to MCP server".to_owned())?;

        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        if tx.send(Ok(line.clone())).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(Err(err.to_string()));
                        break;
                    }
                }
            }
        });

        Ok(Self {
            child,
            stdin: Some(stdin),
            rx,
            next_id: 1,
            timeout: Duration::from_secs(cfg.timeout_secs.filter(|&t| t > 0).unwrap_or(DEFAULT_MCP_TIMEOUT_SECS)),
        })
    }

    fn write_message(&mut self, msg: &Value) -> Result<(), String> {
        let Some(stdin) = self.stdin.as_mut() else {
            return Err("MCP stdin is closed".to_owned());
        };
        let mut raw = serde_json::to_string(msg).map_err(|e| e.to_string())?;
        raw.push('\n');
        stdin
            .write_all(raw.as_bytes())
            .map_err(|e| format!("Failed writing to MCP server: {e}"))?;
        stdin
            .flush()
            .map_err(|e| format!("Failed flushing MCP server stdin: {e}"))
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        self.write_message(&payload)?;

        let deadline = Instant::now() + self.timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(format!("MCP request `{method}` timed out after {}s", self.timeout.as_secs()));
            }
            let wait = deadline - now;
            match self.rx.recv_timeout(wait) {
                Ok(Ok(line)) => {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                        continue;
                    };
                    if val.get("id").and_then(Value::as_u64) != Some(id) {
                        continue;
                    }
                    return unwrap_jsonrpc_result(val, method);
                }
                Ok(Err(err)) => return Err(format!("MCP stdout read error: {err}")),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(format!("MCP request `{method}` timed out after {}s", self.timeout.as_secs()));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(format!("MCP server closed stdout while handling `{method}`"));
                }
            }
        }
    }

    fn notify(&mut self, method: &str, params: Option<Value>) -> Result<(), String> {
        let mut msg = json!({
            "jsonrpc": "2.0",
            "method": method
        });
        if let Some(p) = params {
            msg["params"] = p;
        }
        self.write_message(&msg)
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        self.stdin.take();
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn_stdio_process(
    cmd: &str,
    args: &[String],
    env: &BTreeMap<String, String>,
    cwd: &Path,
) -> Result<Child, String> {
    let mut direct = Command::new(cmd);
    direct
        .args(args)
        .current_dir(cwd)
        .envs(env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    match direct.spawn() {
        Ok(child) => Ok(child),
        #[cfg(windows)]
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut via_cmd = Command::new("cmd.exe");
            via_cmd
                .args(["/D", "/C", cmd])
                .args(args)
                .current_dir(cwd)
                .envs(env)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null());
            via_cmd
                .spawn()
                .map_err(|e| format!("Failed to spawn MCP server `{cmd}`: {e}"))
        }
        Err(err) => Err(format!("Failed to spawn MCP server `{cmd}`: {err}")),
    }
}

struct HttpTransport {
    url: String,
    headers: BTreeMap<String, String>,
    session_id: Option<String>,
    agent: ureq::Agent,
    next_id: u64,
}

impl HttpTransport {
    fn new(cfg: &McpServerConfig) -> Result<Self, String> {
        let url = cfg
            .url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "MCP HTTP server is missing `url`".to_owned())?
            .to_owned();
        let timeout = Duration::from_secs(
            cfg.timeout_secs
                .filter(|&t| t > 0)
                .unwrap_or(DEFAULT_MCP_TIMEOUT_SECS),
        );
        let agent = ureq::AgentBuilder::new().timeout(timeout).build();
        Ok(Self {
            url,
            headers: cfg.headers.clone(),
            session_id: None,
            agent,
            next_id: 1,
        })
    }

    fn post(&mut self, payload: &Value) -> Result<(String, String), String> {
        let mut req = self
            .agent
            .post(&self.url)
            .set("Content-Type", "application/json")
            .set("Accept", "application/json, text/event-stream");
        if let Some(ref sid) = self.session_id {
            req = req.set("Mcp-Session-Id", sid);
        }
        for (k, v) in &self.headers {
            req = req.set(k, v);
        }
        let body = serde_json::to_string(payload).map_err(|e| e.to_string())?;
        let resp = match req.send_string(&body) {
            Ok(r) => r,
            Err(ureq::Error::Status(code, r)) => {
                let detail = r.into_string().unwrap_or_default();
                return Err(format!("HTTP {code}: {detail}"));
            }
            Err(ureq::Error::Transport(t)) => return Err(format!("HTTP transport error: {t}")),
        };
        if let Some(sid) = resp.header("Mcp-Session-Id") {
            let trimmed = sid.trim();
            if !trimmed.is_empty() {
                self.session_id = Some(trimmed.to_owned());
            }
        }
        let content_type = resp.header("Content-Type").unwrap_or("").to_ascii_lowercase();
        let text = resp
            .into_string()
            .map_err(|e| format!("Failed reading MCP HTTP response: {e}"))?;
        Ok((content_type, text))
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next_id;
        self.next_id += 1;
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        let (ct, text) = self.post(&payload)?;
        let val = if ct.contains("text/event-stream") {
            parse_sse_jsonrpc_response(&text, id)?
        } else {
            serde_json::from_str::<Value>(&text)
                .map_err(|e| format!("Invalid MCP HTTP JSON for `{method}`: {e}"))?
        };
        unwrap_jsonrpc_result(val, method)
    }

    fn notify(&mut self, method: &str, params: Option<Value>) -> Result<(), String> {
        let mut msg = json!({
            "jsonrpc": "2.0",
            "method": method
        });
        if let Some(p) = params {
            msg["params"] = p;
        }
        let _ = self.post(&msg);
        Ok(())
    }
}

fn parse_sse_jsonrpc_response(raw: &str, expected_id: u64) -> Result<Value, String> {
    let mut data_lines: Vec<&str> = Vec::new();
    let mut last_match: Option<Value> = None;
    for line in raw.lines().chain(std::iter::once("")) {
        let trimmed = line.trim_end_matches('\r');
        if trimmed.is_empty() {
            if !data_lines.is_empty() {
                let joined = data_lines.join("\n");
                data_lines.clear();
                if let Ok(val) = serde_json::from_str::<Value>(&joined) {
                    if val.get("id").and_then(Value::as_u64) == Some(expected_id) {
                        last_match = Some(val);
                    }
                }
            }
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("data:") {
            data_lines.push(rest.trim_start());
        }
    }
    last_match.ok_or_else(|| "MCP SSE stream contained no matching JSON-RPC response".to_owned())
}

fn unwrap_jsonrpc_result(val: Value, method: &str) -> Result<Value, String> {
    if let Some(err) = val.get("error") {
        let code = err["code"].as_i64().unwrap_or(-1);
        let msg = err["message"].as_str().unwrap_or("MCP JSON-RPC error");
        return Err(format!("MCP `{method}` error ({code}): {msg}"));
    }
    Ok(val.get("result").cloned().unwrap_or(Value::Null))
}

impl McpTransport {
    fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        match self {
            Self::Stdio(t) => t.request(method, params),
            Self::Http(t) => t.request(method, params),
        }
    }

    fn notify(&mut self, method: &str, params: Option<Value>) -> Result<(), String> {
        match self {
            Self::Stdio(t) => t.notify(method, params),
            Self::Http(t) => t.notify(method, params),
        }
    }
}

/// Manages active MCP server connections and their discovered tools for one session.
#[derive(Default)]
pub struct McpManager {
    servers: BTreeMap<String, McpTransport>,
    tools: BTreeMap<String, McpToolMeta>,
    warnings: Vec<String>,
}

impl McpManager {
    /// Connects to all enabled MCP servers from `~/.sourceharness/mcp.json` and
    /// `<workspace>/.sourceharness/mcp.json`. Invalid `mcp.json` syntax returns `Err`;
    /// individual server startup failures are recorded in `warnings()` so one offline
    /// server never blocks the session.
    pub fn connect_for_workspace(root: &Path) -> Result<Self, String> {
        let cfg = McpConfigFile::load_for_workspace(root)?;
        Ok(Self::connect_from_config(&cfg, root))
    }

    pub fn connect_from_config(cfg: &McpConfigFile, root: &Path) -> Self {
        let mut mgr = Self {
            warnings: cfg.warnings.clone(),
            ..Self::default()
        };
        for (server_name, scfg) in &cfg.mcp_servers {
            if scfg.disabled {
                continue;
            }
            match connect_one_server(server_name, scfg, root) {
                Ok((transport, raw_tools)) => {
                    for tool in raw_tools {
                        let Some(remote_name) = tool["name"].as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                            continue;
                        };
                        let base_full = format!(
                            "mcp__{}__{}",
                            sanitize_tool_segment(server_name),
                            sanitize_tool_segment(remote_name)
                        );
                        let full_name = unique_tool_name(&mgr.tools, base_full);
                        let desc_raw = tool["description"].as_str().unwrap_or("").trim();
                        let desc = if desc_raw.is_empty() {
                            format!("[MCP {server_name}] Call `{remote_name}`.")
                        } else {
                            format!("[MCP {server_name}] {desc_raw}")
                        };
                        let parameters = normalize_mcp_schema(tool.get("inputSchema"));
                        let definition = json!({
                            "type": "function",
                            "name": full_name,
                            "description": desc,
                            "parameters": parameters
                        });
                        mgr.tools.insert(
                            full_name.clone(),
                            McpToolMeta {
                                full_name,
                                server: server_name.clone(),
                                remote_name: remote_name.to_owned(),
                                definition,
                            },
                        );
                    }
                    mgr.servers.insert(server_name.clone(), transport);
                }
                Err(err) => {
                    let msg = format!("MCP server `{server_name}` failed to initialize: {err}");
                    eprintln!("[mcp] {msg}");
                    mgr.warnings.push(msg);
                }
            }
        }
        mgr
    }

    pub fn is_empty(&self) -> bool {
        self.tools.is_empty()
    }

    pub fn tool_definitions(&self) -> Vec<Value> {
        self.tools.values().map(|t| t.definition.clone()).collect()
    }

    pub fn has_tool(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    pub fn call_tool(&mut self, full_name: &str, args: &Value) -> Result<McpCallOutput, String> {
        let Some(meta) = self.tools.get(full_name).cloned() else {
            return Err(format!("Unknown MCP tool `{full_name}`"));
        };
        let Some(transport) = self.servers.get_mut(&meta.server) else {
            return Err(format!("MCP server `{}` is not connected", meta.server));
        };
        let arguments = if args.is_object() {
            args.clone()
        } else {
            json!({})
        };
        let result = transport.request(
            "tools/call",
            json!({
                "name": meta.remote_name,
                "arguments": arguments
            }),
        )?;
        let is_error = result["isError"].as_bool().unwrap_or(false);
        let content = format_mcp_content(&result);
        Ok(McpCallOutput { content, is_error })
    }
}

fn connect_one_server(
    _name: &str,
    cfg: &McpServerConfig,
    root: &Path,
) -> Result<(McpTransport, Vec<Value>), String> {
    let mut transport = if cfg.command.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        McpTransport::Stdio(StdioTransport::spawn(cfg, root)?)
    } else if cfg.url.as_deref().is_some_and(|s| !s.trim().is_empty()) {
        McpTransport::Http(HttpTransport::new(cfg)?)
    } else {
        return Err("Specify either `command` (stdio) or `url` (HTTP)".to_owned());
    };

    let _init = transport.request(
        "initialize",
        json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {
                "name": "source_harness",
                "version": env!("CARGO_PKG_VERSION")
            }
        }),
    )?;
    let _ = transport.notify("notifications/initialized", None);

    let mut all_tools = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..32 {
        let params = match &cursor {
            Some(c) => json!({"cursor": c}),
            None => json!({}),
        };
        let listed = transport.request("tools/list", params)?;
        if let Some(arr) = listed["tools"].as_array() {
            all_tools.extend(arr.iter().cloned());
        }
        cursor = listed["nextCursor"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    Ok((transport, all_tools))
}

fn sanitize_tool_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "unnamed".to_owned()
    } else {
        out
    }
}

fn unique_tool_name(existing: &BTreeMap<String, McpToolMeta>, base: String) -> String {
    if !existing.contains_key(&base) {
        return base;
    }
    for idx in 2usize.. {
        let candidate = format!("{base}_{idx}");
        if !existing.contains_key(&candidate) {
            return candidate;
        }
    }
    unreachable!()
}

fn normalize_mcp_schema(schema: Option<&Value>) -> Value {
    let mut obj = schema
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    obj.entry("type".to_owned()).or_insert_with(|| json!("object"));
    if obj.get("type").and_then(Value::as_str) == Some("object") {
        obj.entry("properties".to_owned())
            .or_insert_with(|| json!({}));
        // Permissive input per AGENTS.md rule 4.
        obj.insert("additionalProperties".to_owned(), json!(true));
    }
    Value::Object(obj)
}

fn format_mcp_content(result: &Value) -> String {
    if let Some(items) = result["content"].as_array() {
        let mut parts = Vec::new();
        for item in items {
            match item["type"].as_str() {
                Some("text") => {
                    if let Some(t) = item["text"].as_str() {
                        parts.push(t.to_owned());
                    }
                }
                Some("image") => {
                    let mime = item["mimeType"].as_str().unwrap_or("image");
                    let len = item["data"].as_str().map(str::len).unwrap_or(0);
                    parts.push(format!("[image {mime}, {len} base64 bytes]"));
                }
                Some("resource") => {
                    if let Some(t) = item["resource"]["text"].as_str() {
                        parts.push(t.to_owned());
                    } else if let Some(uri) = item["resource"]["uri"].as_str() {
                        parts.push(format!("[resource {uri}]"));
                    }
                }
                _ => parts.push(item.to_string()),
            }
        }
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    if let Some(structured) = result.get("structuredContent").filter(|v| !v.is_null()) {
        return serde_json::to_string_pretty(structured).unwrap_or_else(|_| structured.to_string());
    }
    if result.is_null() {
        "OK".to_owned()
    } else {
        result.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn merges_global_and_workspace_mcp_json_with_override_and_disable() {
        let global = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        fs::write(
            global.path().join("mcp.json"),
            r#"{
                "mcpServers": {
                    "alpha": {"command": "echo", "args": ["global"]},
                    "beta": {"command": "echo", "args": ["beta"]}
                }
            }"#,
        )
        .unwrap();

        let ws_dir = ws.path().join(".sourceharness");
        fs::create_dir_all(&ws_dir).unwrap();
        fs::write(
            ws_dir.join("mcp.json"),
            r#"{
                "mcpServers": {
                    "alpha": {"command": "echo", "args": ["workspace"]},
                    "beta": {"command": "echo", "disabled": true},
                    "gamma": {"url": "https://example.com/mcp"}
                }
            }"#,
        )
        .unwrap();

        let merged = McpConfigFile::load_with_global(ws.path(), Some(global.path())).unwrap();
        assert_eq!(merged.mcp_servers["alpha"].args, vec!["workspace"]);
        assert!(merged.mcp_servers["beta"].disabled);
        assert_eq!(
            merged.mcp_servers["gamma"].url.as_deref(),
            Some("https://example.com/mcp")
        );
    }

    #[test]
    fn rejects_invalid_mcp_json() {
        let global = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        fs::write(global.path().join("mcp.json"), "{broken").unwrap();
        let err = McpConfigFile::load_with_global(ws.path(), Some(global.path())).unwrap_err();
        assert!(err.contains("Invalid"), "{err}");
    }

    #[test]
    fn connects_to_stdio_mcp_server_lists_and_calls_tool() {
        let python = ["python", "python3"]
            .into_iter()
            .find(|bin| Command::new(bin).arg("--version").output().is_ok());
        let Some(python) = python else {
            return;
        };

        let ws = tempfile::tempdir().unwrap();
        let script = r#"
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    if method == "initialize":
        resp = {"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": "2024-11-05", "capabilities": {"tools": {}}, "serverInfo": {"name": "mock", "version": "1.0"}}}
    elif method == "tools/list":
        resp = {"jsonrpc": "2.0", "id": mid, "result": {"tools": [{"name": "echo", "description": "Echo text", "inputSchema": {"type": "object", "properties": {"msg": {"type": "string"}}, "required": ["msg"]}}]}}
    elif method == "tools/call":
        text = msg["params"]["arguments"].get("msg", "")
        resp = {"jsonrpc": "2.0", "id": mid, "result": {"content": [{"type": "text", "text": "echo:" + text}], "isError": False}}
    else:
        continue
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#;
        let mut servers = BTreeMap::new();
        servers.insert(
            "demo".to_owned(),
            McpServerConfig {
                command: Some(python.to_owned()),
                args: vec!["-u".to_owned(), "-c".to_owned(), script.to_owned()],
                // Python startup plus the handshake can exceed 10s on a loaded
                // Windows CI runner; keep the test's own deadline generous.
                timeout_secs: Some(30),
                ..Default::default()
            },
        );
        let cfg = McpConfigFile {
            mcp_servers: servers,
            ..Default::default()
        };
        let mut mgr = McpManager::connect_from_config(&cfg, ws.path());
        assert!(mgr.warnings().is_empty(), "{:?}", mgr.warnings());
        let defs = mgr.tool_definitions();
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0]["name"], "mcp__demo__echo");
        assert_eq!(defs[0]["parameters"]["additionalProperties"], json!(true));

        let out = mgr
            .call_tool("mcp__demo__echo", &json!({"msg": "hello"}))
            .unwrap();
        assert!(!out.is_error);
        assert_eq!(out.content, "echo:hello");
    }

    #[test]
    fn workspace_isolation_inherits_global_def_warns_on_missing_and_respects_acp_extra() {
        let global = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();

        // Global holds secrets and defaults disabled: true (plus one globally enabled server).
        fs::write(
            global.path().join("mcp.json"),
            r#"{
                "mcpServers": {
                    "github": {
                        "command": "npx",
                        "args": ["-y", "@modelcontextprotocol/server-github"],
                        "env": {"GITHUB_TOKEN": "ghp_secret"},
                        "disabled": true
                    },
                    "slack": {
                        "command": "npx",
                        "args": ["-y", "slack-mcp"],
                        "env": {"SLACK_TOKEN": "xoxb_secret"},
                        "disabled": false
                    },
                    "sentry": {
                        "command": "npx",
                        "args": ["-y", "sentry-mcp"],
                        "env": {"SENTRY_TOKEN": "sntry_secret"},
                        "disabled": false
                    }
                }
            }"#,
        )
        .unwrap();

        let ws_dir = ws.path().join(".sourceharness");
        fs::create_dir_all(&ws_dir).unwrap();
        // Workspace opts out of global inheritance, enables `github` and missing `jira`,
        // and supplies a partial env override for `github` without wiping command/env.
        fs::write(
            ws_dir.join("mcp.json"),
            r#"{
                "inherit_global": false,
                "enable": ["github", "jira"],
                "mcpServers": {
                    "github": {"env": {"GITHUB_REPO": "org/repo"}, "disabled": false}
                }
            }"#,
        )
        .unwrap();

        let mut cfg = McpConfigFile::load_with_global(ws.path(), Some(global.path())).unwrap();
        // Only github survived (slack/sentry blocked by inherit_global: false).
        assert_eq!(cfg.mcp_servers.len(), 1);
        let gh = &cfg.mcp_servers["github"];
        assert!(!gh.disabled);
        assert_eq!(gh.command.as_deref(), Some("npx"));
        assert_eq!(gh.args, vec!["-y", "@modelcontextprotocol/server-github"]);
        assert_eq!(gh.env.get("GITHUB_TOKEN").map(String::as_str), Some("ghp_secret"));
        assert_eq!(gh.env.get("GITHUB_REPO").map(String::as_str), Some("org/repo"));
        // Missing `jira` produces a non-blocking warning.
        assert!(
            cfg.warnings.iter().any(|w| w.contains("jira")),
            "expected missing server warning: {:?}",
            cfg.warnings
        );

        // Layer 3: ACP extra_mcp overlays at highest precedence.
        let mut extra = McpConfigFile::default();
        extra.mcp_servers.insert(
            "github".to_owned(),
            McpServerConfig {
                url: Some("https://acp-override.example/mcp".to_owned()),
                disabled: false,
                ..Default::default()
            },
        );
        extra.mcp_servers.insert(
            "ade_tool".to_owned(),
            McpServerConfig {
                url: Some("https://ade.example/mcp".to_owned()),
                disabled: false,
                ..Default::default()
            },
        );
        cfg.apply_extra(extra);
        assert_eq!(
            cfg.mcp_servers["github"].url.as_deref(),
            Some("https://acp-override.example/mcp")
        );
        assert!(cfg.mcp_servers.contains_key("ade_tool"));

        // Also verify default inherit_global + `disable` list, including when a partial
        // workspace `mcpServers` override also exists for the disabled server.
        fs::write(
            ws_dir.join("mcp.json"),
            r#"{
                "disable": ["slack"],
                "enable": ["github"],
                "mcpServers": {
                    "slack": {"env": {"SLACK_CHANNEL": "general"}}
                }
            }"#,
        )
        .unwrap();
        let cfg2 = McpConfigFile::load_with_global(ws.path(), Some(global.path())).unwrap();
        assert!(!cfg2.mcp_servers["github"].disabled);
        assert!(cfg2.mcp_servers["slack"].disabled, "disable list must win over partial mcpServers override");
        assert!(!cfg2.mcp_servers["sentry"].disabled);
        assert!(cfg2.warnings.is_empty(), "{:?}", cfg2.warnings);
    }

    #[test]
    fn inherit_global_false_is_not_bypassed_by_a_partial_override() {
        let global = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        fs::write(
            global.path().join("mcp.json"),
            r#"{
                "mcpServers": {
                    "github": {
                        "command": "npx",
                        "args": ["-y", "server-github"],
                        "env": {"GITHUB_TOKEN": "ghp_secret"},
                        "disabled": true
                    }
                }
            }"#,
        )
        .unwrap();
        let ws_dir = ws.path().join(".sourceharness");
        fs::create_dir_all(&ws_dir).unwrap();
        fs::write(
            ws_dir.join("mcp.json"),
            r#"{
                "inherit_global": false,
                "mcpServers": {
                    "github": {"env": {"GITHUB_REPO": "org/repo"}}
                }
            }"#,
        )
        .unwrap();

        let cfg = McpConfigFile::load_with_global(ws.path(), Some(global.path())).unwrap();
        assert!(
            cfg.mcp_servers.is_empty(),
            "partial override bypassed inherit_global: {:?}",
            cfg.mcp_servers
        );
        assert!(
            cfg.warnings.iter().any(|w| w.contains("github") && w.contains("skipping")),
            "missing not-inherited warning: {:?}",
            cfg.warnings
        );
    }

    #[test]
    fn partial_override_preserves_global_disabled_unless_explicitly_set() {
        let global = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        fs::write(
            global.path().join("mcp.json"),
            r#"{
                "mcpServers": {
                    "github": {"command": "npx", "args": ["-y", "github"], "disabled": true},
                    "slack": {"command": "npx", "args": ["-y", "slack"], "disabled": false}
                }
            }"#,
        )
        .unwrap();
        let ws_dir = ws.path().join(".sourceharness");
        fs::create_dir_all(&ws_dir).unwrap();
        fs::write(
            ws_dir.join("mcp.json"),
            r#"{
                "mcpServers": {
                    "github": {"env": {"GITHUB_REPO": "org/repo"}},
                    "slack": {"args": ["-y", "slack-override"], "disabled": true}
                }
            }"#,
        )
        .unwrap();

        let cfg = McpConfigFile::load_with_global(ws.path(), Some(global.path())).unwrap();
        assert!(cfg.warnings.is_empty(), "{:?}", cfg.warnings);
        let github = &cfg.mcp_servers["github"];
        assert!(github.disabled, "omitted disabled must keep the global disabled: true");
        assert_eq!(github.env.get("GITHUB_REPO").map(String::as_str), Some("org/repo"));
        assert_eq!(github.command.as_deref(), Some("npx"));
        let slack = &cfg.mcp_servers["slack"];
        assert!(slack.disabled, "explicit disabled: true must win over inherited disabled: false");
        assert_eq!(slack.args, vec!["-y", "slack-override"]);
    }
}

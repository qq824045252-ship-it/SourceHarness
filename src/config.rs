//! Unified runtime limits and model configuration loaded with strict precedence:
//! - Limits (`config.json`): CLI flags > env vars > `model.json` (window/timeout) > `<workspace>/.sourceharness/config.json` > `~/.sourceharness/config.json` > built-in defaults.
//! - Model (`model.json`): CLI flags > env vars > `<workspace>/.sourceharness/model.json` > `~/.sourceharness/model.json` > built-in defaults.
//! - Global config root defaults to `~/.sourceharness` (overridable via `SOURCE_HARNESS_HOME`), also hosting `skills/` and `mcp.json`.
//!
//! Setting `0` for `max_turns`, `max_handoffs_per_run`, `context_window` (auto-handoff),
//! or `max_replay_turns` disables that ceiling.

use crate::transport::GatewayConfig;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Gateway fields a caller explicitly overrides (CLI flags). `None` means
/// "keep whatever the workspace/global model configuration resolved".
#[derive(Debug, Clone, Default)]
pub struct GatewayOverrides {
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub max_turns: Option<usize>,
    pub timeout_secs: Option<u64>,
    pub context_window: Option<usize>,
    pub max_handoffs_per_run: Option<usize>,
    pub rot_gc_pct: Option<usize>,
}

impl GatewayOverrides {
    pub fn apply(&self, cfg: &mut GatewayConfig) {
        if let Some(value) = &self.api_key {
            cfg.api_key = value.clone();
        }
        if let Some(value) = &self.base_url {
            cfg.base_url = value.clone();
        }
        if let Some(value) = &self.model {
            cfg.model = value.clone();
        }
        if let Some(value) = &self.reasoning_effort {
            cfg.reasoning_effort = Some(value.clone());
        }
        if let Some(value) = self.max_turns {
            cfg.max_turns = value;
        }
        if let Some(value) = self.timeout_secs {
            cfg.timeout_secs = value;
        }
        if let Some(value) = self.context_window {
            cfg.context_window = value;
        }
        if let Some(value) = self.max_handoffs_per_run {
            cfg.max_handoffs_per_run = value;
        }
        if let Some(value) = self.rot_gc_pct {
            cfg.rot_gc_pct = value;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct RuntimeLimits {
    /// Maximum model turns per run (`0` = unlimited).
    pub max_turns: usize,
    /// Per-request HTTP timeout in seconds.
    pub timeout_secs: u64,
    /// Model context window used for auto-handoff thresholds (`0` = disable auto-handoff).
    pub context_window: usize,
    /// Soft milestone handoff threshold (% of `context_window`).
    pub handoff_soft_pct: usize,
    /// Hard budget handoff threshold (% of `context_window`).
    pub handoff_hard_pct: usize,
    /// Maximum auto-handoffs per run (`0` = unlimited).
    pub max_handoffs_per_run: usize,
    /// Optional context-rot GC threshold (`0` = disabled, `1..=100`).
    pub rot_gc_pct: usize,
    /// Default `exec` command timeout when the model omits `timeout_seconds`.
    pub exec_default_timeout_seconds: u64,
    /// Upper bound accepted for `exec` `timeout_seconds`.
    pub exec_max_timeout_seconds: u64,
    /// Per-stream (`stdout` / `stderr`) byte capture cap for `exec`.
    pub exec_stream_limit_bytes: u64,
    /// Maximum single file size read or edited in workspace tools.
    pub max_file_bytes: usize,
    /// Maximum entries returned when walking the workspace.
    pub max_list_entries: usize,
    /// Maximum conversation entries replayed from `session.db` on TUI cold start (`0` = all).
    pub max_replay_turns: usize,
    /// Consecutive repeated-failure pause threshold for loop guard (`0` = disabled; `exec` stall uses `2x`).
    pub loop_guard_threshold: usize,
    /// Whether workspace inherits globally discovered skills (`None` / `Some(true)` = inherit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills_inherit_global: Option<bool>,
    /// Global skill whitelist (enabled even when `skills_inherit_global` is `false`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills_enable: Vec<String>,
    /// Global skill blacklist (excluded from global skill inheritance).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills_disable: Vec<String>,
    /// Whether workspace inherits global `AGENTS.md` instructions (`None` / `Some(true)` = inherit).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agents_md_inherit_global: Option<bool>,
}

impl Default for RuntimeLimits {
    fn default() -> Self {
        Self {
            max_turns: 0,
            timeout_secs: 600,
            context_window: 160_000,
            handoff_soft_pct: 70,
            handoff_hard_pct: 85,
            max_handoffs_per_run: 0,
            rot_gc_pct: 0,
            exec_default_timeout_seconds: 300,
            exec_max_timeout_seconds: 1800,
            exec_stream_limit_bytes: 4 * 1024 * 1024,
            max_file_bytes: 32 * 1024 * 1024,
            max_list_entries: 100_000,
            max_replay_turns: 0,
            loop_guard_threshold: 10,
            skills_inherit_global: None,
            skills_enable: Vec::new(),
            skills_disable: Vec::new(),
            agents_md_inherit_global: None,
        }
    }
}

/// Connection and per-model parameters stored in `model.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ModelEntry {
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub api_key_env: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub context_window: Option<usize>,
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision: Option<bool>,
}

/// Schema for `.sourceharness/model.json` and `~/.sourceharness/model.json`.
/// Supports either a flat single-model object or named `models` presets with `default`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ModelFile {
    pub default: Option<String>,
    pub models: BTreeMap<String, ModelEntry>,
    #[serde(flatten)]
    pub single: ModelEntry,
}

impl ModelFile {
    /// Resolves the active `ModelEntry` given an optional profile name.
    pub fn resolve(&self, profile: Option<&str>, source_label: &str) -> Result<ModelEntry, String> {
        let requested = profile.map(str::trim).filter(|s| !s.is_empty());
        if !self.models.is_empty() {
            let key = match requested {
                Some(name) => name,
                None => match self.default.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(name) => name,
                    None if self.models.len() == 1 => self.models.keys().next().map(String::as_str).unwrap_or(""),
                    None => {
                        let available = self.models.keys().cloned().collect::<Vec<_>>().join(", ");
                        return Err(format!(
                            "Multiple models defined in `{source_label}` without `default`; set `default` or pass `--profile <name>` (available: {available})"
                        ));
                    }
                },
            };
            return self.models.get(key).cloned().ok_or_else(|| {
                let available = self.models.keys().cloned().collect::<Vec<_>>().join(", ");
                format!("Model profile `{key}` not found in `{source_label}` (available: {available})")
            });
        }
        if let Some(name) = requested {
            return Err(format!(
                "Model profile `{name}` requested, but `{source_label}` defines no `models` map"
            ));
        }
        Ok(self.single.clone())
    }
}

fn read_json_object(path: &Path) -> Result<Map<String, Value>, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("Failed to read `{}`: {e}", path.display()))?;
    let val: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("Invalid `{}`: {e}", path.display()))?;
    match val {
        Value::Object(map) => Ok(map),
        _ => Err(format!("Invalid `{}`: expected a JSON object", path.display())),
    }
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

impl RuntimeLimits {
    /// Loads limits from `~/.sourceharness/config.json` and `<root>/.sourceharness/config.json`
    /// (workspace fields override global fields) without applying env vars yet.
    fn load_file_only_with_global(root: &Path, global_dir: Option<&Path>) -> Result<Self, String> {
        let mut merged = Map::new();
        let global_cfg = global_dir.map(|d| d.join("config.json"));
        let ws_cfg = root.join(".sourceharness").join("config.json");

        if let Some(ref gpath) = global_cfg {
            if gpath.is_file() {
                let obj = read_json_object(gpath)?;
                let _: Self = serde_json::from_value(Value::Object(obj.clone()))
                    .map_err(|e| format!("Invalid `{}`: {e}", gpath.display()))?;
                merged.extend(obj);
            }
        }
        if ws_cfg.is_file() && global_cfg.as_deref().is_none_or(|g| !same_path(g, &ws_cfg)) {
            let obj = read_json_object(&ws_cfg)?;
            let _: Self = serde_json::from_value(Value::Object(obj.clone()))
                .map_err(|e| format!("Invalid `{}`: {e}", ws_cfg.display()))?;
            merged.extend(obj);
        }
        if merged.is_empty() {
            return Ok(Self::default());
        }
        serde_json::from_value(Value::Object(merged))
            .map_err(|e| format!("Invalid merged `config.json`: {e}"))
    }

    /// Loads limits from `~/.sourceharness/config.json` and `<root>/.sourceharness/config.json`
    /// and overlays environment variables so env vars always override config files.
    pub fn load_for_workspace(root: &Path) -> Result<Self, String> {
        Self::load_for_workspace_with_global(root, global_config_dir().as_deref())
    }

    fn load_for_workspace_with_global(
        root: &Path,
        global_dir: Option<&Path>,
    ) -> Result<Self, String> {
        let mut limits = Self::load_file_only_with_global(root, global_dir)?;
        limits.apply_env();
        limits.normalize();
        Ok(limits)
    }

    pub fn apply_env(&mut self) {
        if let Some(v) = parse_env::<usize>("SOURCE_HARNESS_MAX_TURNS") {
            self.max_turns = v;
        }
        if let Some(v) = parse_env::<u64>("OPENAI_TIMEOUT_SECS").filter(|&v| v > 0) {
            self.timeout_secs = v;
        }
        if let Some(v) = parse_env::<usize>("OPENAI_CONTEXT_WINDOW") {
            self.context_window = v;
        }
        if let Some(v) = parse_env::<usize>("SOURCE_HARNESS_HANDOFF_SOFT_PCT").filter(|&v| v <= 100) {
            self.handoff_soft_pct = v;
        }
        if let Some(v) = parse_env::<usize>("SOURCE_HARNESS_HANDOFF_HARD_PCT").filter(|&v| v <= 100) {
            self.handoff_hard_pct = v;
        }
        if let Some(v) = parse_env::<usize>("SOURCE_HARNESS_MAX_HANDOFFS") {
            self.max_handoffs_per_run = v;
        }
        if let Some(v) = parse_env::<usize>("SOURCE_HARNESS_ROT_GC_PCT").filter(|&v| v <= 100) {
            self.rot_gc_pct = v;
        }
        if let Some(v) = parse_env::<u64>("SOURCE_HARNESS_EXEC_DEFAULT_TIMEOUT").filter(|&v| v > 0) {
            self.exec_default_timeout_seconds = v;
        }
        if let Some(v) = parse_env::<u64>("SOURCE_HARNESS_EXEC_MAX_TIMEOUT").filter(|&v| v > 0) {
            self.exec_max_timeout_seconds = v;
        }
        if let Some(v) = parse_env::<u64>("SOURCE_HARNESS_EXEC_STREAM_LIMIT").filter(|&v| v > 0) {
            self.exec_stream_limit_bytes = v;
        }
        if let Some(v) = parse_env::<usize>("SOURCE_HARNESS_MAX_FILE_BYTES").filter(|&v| v > 0) {
            self.max_file_bytes = v;
        }
        if let Some(v) = parse_env::<usize>("SOURCE_HARNESS_MAX_LIST_ENTRIES").filter(|&v| v > 0) {
            self.max_list_entries = v;
        }
        if let Some(v) = parse_env::<usize>("SOURCE_HARNESS_MAX_REPLAY_TURNS") {
            self.max_replay_turns = v;
        }
        if let Some(v) = parse_env::<usize>("SOURCE_HARNESS_LOOP_GUARD_THRESHOLD") {
            self.loop_guard_threshold = v;
        }
    }

    fn normalize(&mut self) {
        self.timeout_secs = self.timeout_secs.max(1);
        self.handoff_soft_pct = self.handoff_soft_pct.min(100);
        self.handoff_hard_pct = self.handoff_hard_pct.min(100);
        self.rot_gc_pct = self.rot_gc_pct.min(100);
        self.exec_default_timeout_seconds = self.exec_default_timeout_seconds.max(1);
        self.exec_max_timeout_seconds = self
            .exec_max_timeout_seconds
            .max(self.exec_default_timeout_seconds);
        self.exec_stream_limit_bytes = self.exec_stream_limit_bytes.max(1024);
        self.max_file_bytes = self.max_file_bytes.max(1024);
        self.max_list_entries = self.max_list_entries.max(1);
    }

    pub fn apply_to_gateway(&self, cfg: &mut GatewayConfig) {
        cfg.max_turns = self.max_turns;
        cfg.timeout_secs = self.timeout_secs;
        cfg.context_window = self.context_window;
        cfg.handoff_soft_pct = self.handoff_soft_pct;
        cfg.handoff_hard_pct = self.handoff_hard_pct;
        cfg.max_handoffs_per_run = self.max_handoffs_per_run;
        cfg.rot_gc_pct = self.rot_gc_pct;
    }
}

/// Loads `GatewayConfig` with precedence:
/// env vars > `<root>/.sourceharness/model.json` > `~/.sourceharness/model.json` > `config.json` > defaults.
pub fn load_gateway_config(root: &Path) -> Result<GatewayConfig, String> {
    load_gateway_config_with_profile(root, None)
}

/// Loads `GatewayConfig`, optionally selecting a named profile from `model.json`
/// (`profile_override` takes precedence over `SOURCE_HARNESS_MODEL_PROFILE`).
pub fn load_gateway_config_with_profile(
    root: &Path,
    profile_override: Option<&str>,
) -> Result<GatewayConfig, String> {
    let global_dir = global_config_dir();
    let env_profile = non_empty_env("SOURCE_HARNESS_MODEL_PROFILE");
    let effective_profile = profile_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(env_profile.as_deref());
    load_gateway_config_inner(root, global_dir.as_deref(), effective_profile, true)
}

fn load_gateway_config_inner(
    root: &Path,
    global_dir: Option<&Path>,
    profile: Option<&str>,
    apply_env_overrides: bool,
) -> Result<GatewayConfig, String> {
    let mut limits = RuntimeLimits::load_file_only_with_global(root, global_dir)?;
    let mut cfg = GatewayConfig {
        base_url: "https://api.openai.com/v1".to_owned(),
        api_key: String::new(),
        model: "gpt-4.1".to_owned(),
        reasoning_effort: None,
        max_turns: limits.max_turns,
        timeout_secs: limits.timeout_secs,
        context_window: limits.context_window,
        handoff_soft_pct: limits.handoff_soft_pct,
        handoff_hard_pct: limits.handoff_hard_pct,
        max_handoffs_per_run: limits.max_handoffs_per_run,
        rot_gc_pct: limits.rot_gc_pct,
        vision: true,
    };

    let ws_model_path = root.join(".sourceharness").join("model.json");
    let global_model_path = global_dir.map(|d| d.join("model.json"));
    let chosen_model_path = if ws_model_path.is_file() {
        Some(ws_model_path.clone())
    } else {
        global_model_path.filter(|p| p.is_file())
    };

    let has_env_api_key = apply_env_overrides && non_empty_env("OPENAI_API_KEY").is_some();

    if let Some(model_path) = chosen_model_path {
        let raw = fs::read_to_string(&model_path)
            .map_err(|e| format!("Failed to read `{}`: {e}", model_path.display()))?;
        let parsed: ModelFile = serde_json::from_str(&raw)
            .map_err(|e| format!("Invalid `{}`: {e}", model_path.display()))?;
        let label = model_path.display().to_string();
        let entry = parsed.resolve(profile, &label)?;
        apply_model_entry(&entry, &label, has_env_api_key, &mut cfg, &mut limits)?;
    } else if let Some(name) = profile {
        return Err(format!(
            "Model profile `{name}` requested, but neither `{}` nor global `~/.sourceharness/model.json` exists",
            ws_model_path.display()
        ));
    }

    if apply_env_overrides {
        limits.apply_env();
        if let Some(v) = non_empty_env("OPENAI_BASE_URL") {
            cfg.base_url = v;
        }
        if let Some(v) = non_empty_env("OPENAI_API_KEY") {
            cfg.api_key = v;
        }
        if let Some(v) = non_empty_env("OPENAI_MODEL") {
            cfg.model = v;
        }
        if let Some(v) = non_empty_env("OPENAI_REASONING_EFFORT") {
            cfg.reasoning_effort = normalize_reasoning_effort(&v);
        }
        if let Some(v) = non_empty_env("OPENAI_VISION") {
            let low = v.to_ascii_lowercase();
            cfg.vision = !matches!(low.as_str(), "0" | "false" | "off" | "no");
        }
    }

    limits.normalize();
    limits.apply_to_gateway(&mut cfg);
    Ok(cfg)
}

fn apply_model_entry(
    entry: &ModelEntry,
    source_label: &str,
    has_env_api_key: bool,
    cfg: &mut GatewayConfig,
    limits: &mut RuntimeLimits,
) -> Result<(), String> {
    if let Some(url) = entry.base_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        cfg.base_url = url.to_owned();
    }
    if let Some(key) = entry.api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        cfg.api_key = key.to_owned();
    } else if let Some(var) = entry.api_key_env.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(val) = non_empty_env(var) {
            cfg.api_key = val;
        } else if !has_env_api_key {
            return Err(format!(
                "Environment variable `{var}` referenced by `api_key_env` in `{source_label}` is not set"
            ));
        }
    }
    if let Some(model) = entry.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        cfg.model = model.to_owned();
    }
    if let Some(effort) = entry.reasoning_effort.as_deref() {
        cfg.reasoning_effort = normalize_reasoning_effort(effort);
    }
    if let Some(cw) = entry.context_window {
        limits.context_window = cw;
    }
    if let Some(t) = entry.timeout_secs.filter(|&v| v > 0) {
        limits.timeout_secs = t;
    }
    if let Some(vision) = entry.vision {
        cfg.vision = vision;
    }
    Ok(())
}

fn normalize_reasoning_effort(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("none")
        || trimmed.eq_ignore_ascii_case("off")
    {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Model/profile values offered to ACP clients as the `model` config option.
/// Values are the concrete model ids sent to the gateway; labels carry the
/// profile name when it differs from the model id.
pub fn model_choices(root: &Path) -> Vec<(String, String)> {
    let ws_model = root.join(".sourceharness").join("model.json");
    let path = if ws_model.is_file() {
        ws_model
    } else {
        match global_config_dir().map(|d| d.join("model.json")).filter(|p| p.is_file()) {
            Some(path) => path,
            None => return Vec::new(),
        }
    };
    let Ok(raw) = fs::read_to_string(&path) else { return Vec::new() };
    let Ok(parsed) = serde_json::from_str::<ModelFile>(&raw) else { return Vec::new() };
    let mut out: Vec<(String, String)> = Vec::new();
    if !parsed.models.is_empty() {
        for (profile, entry) in &parsed.models {
            let value = entry
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(profile.as_str())
                .to_owned();
            let name = if value == *profile {
                profile.clone()
            } else {
                format!("{value} ({profile})")
            };
            if !out.iter().any(|(existing, _)| existing == &value) {
                out.push((value, name));
            }
        }
    } else if let Some(model) = parsed
        .single
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push((model.to_owned(), model.to_owned()));
    }
    out
}

/// Applies an ACP `model` config option value by matching a `model.json`
/// profile (or flat model) and copying its gateway settings onto `cfg`.
pub fn apply_model_choice(root: &Path, cfg: &mut GatewayConfig, value: &str) -> bool {
    let value = value.trim();
    if value.is_empty() {
        return false;
    }
    if cfg.model == value {
        return true;
    }
    let ws_model = root.join(".sourceharness").join("model.json");
    let path = if ws_model.is_file() {
        ws_model
    } else {
        match global_config_dir().map(|d| d.join("model.json")).filter(|p| p.is_file()) {
            Some(path) => path,
            None => return false,
        }
    };
    let Ok(raw) = fs::read_to_string(&path) else { return false };
    let Ok(parsed) = serde_json::from_str::<ModelFile>(&raw) else { return false };
    let entry = if !parsed.models.is_empty() {
        parsed.models.iter().find_map(|(profile, entry)| {
            let model = entry
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(profile.as_str());
            (model == value || profile.as_str() == value).then_some(entry)
        })
    } else {
        let model = parsed
            .single
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        (model == Some(value)).then_some(&parsed.single)
    };
    let Some(entry) = entry else { return false };
    if let Some(url) = entry.base_url.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        cfg.base_url = url.to_owned();
    }
    if let Some(key) = entry.api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        cfg.api_key = key.to_owned();
    } else if let Some(var) = entry.api_key_env.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(val) = std::env::var(var) {
            let val = val.trim();
            if !val.is_empty() {
                cfg.api_key = val.to_owned();
            }
        }
    }
    cfg.model = value.to_owned();
    if let Some(effort) = entry.reasoning_effort.as_deref() {
        cfg.reasoning_effort = normalize_reasoning_effort(effort);
    }
    if let Some(cw) = entry.context_window {
        cfg.context_window = cw;
    }
    if let Some(t) = entry.timeout_secs.filter(|&v| v > 0) {
        cfg.timeout_secs = t;
    }
    if let Some(vision) = entry.vision {
        cfg.vision = vision;
    }
    true
}

/// Returns the global SourceHarness configuration directory:
/// `$SOURCE_HARNESS_HOME` when set, otherwise `~/.sourceharness`.
pub fn global_config_dir() -> Option<PathBuf> {
    if let Some(custom) = std::env::var_os("SOURCE_HARNESS_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(custom));
    }
    user_home_dir().map(|h| h.join(".sourceharness"))
}

/// Result of initializing a `.sourceharness` configuration directory.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct InitReport {
    pub root: PathBuf,
    pub created: Vec<PathBuf>,
    pub existing: Vec<PathBuf>,
}

/// Non-destructively initializes `~/.sourceharness` (or `$SOURCE_HARNESS_HOME`)
/// with `config.json`, `model.json`, `mcp.json`, and `skills/`.
pub fn init_global_config() -> Result<InitReport, String> {
    let dir = global_config_dir()
        .ok_or_else(|| "Unable to resolve user home directory (`HOME` / `USERPROFILE`).".to_owned())?;
    init_config_dir(&dir)
}

/// Non-destructively initializes a `.sourceharness` directory with default
/// `config.json`, `model.json`, `mcp.json`, and `skills/` without overwriting existing files.
pub fn init_config_dir(dir: &Path) -> Result<InitReport, String> {
    fs::create_dir_all(dir)
        .map_err(|e| format!("Failed to create `{}`: {e}", dir.display()))?;
    let mut created = Vec::new();
    let mut existing = Vec::new();

    let skills_dir = dir.join("skills");
    if skills_dir.exists() {
        existing.push(skills_dir);
    } else {
        fs::create_dir_all(&skills_dir)
            .map_err(|e| format!("Failed to create `{}`: {e}", skills_dir.display()))?;
        created.push(skills_dir);
    }

    let config_path = dir.join("config.json");
    let default_config = format!(
        "{}\n",
        serde_json::to_string_pretty(&RuntimeLimits::default()).map_err(|e| e.to_string())?
    );
    write_if_missing(&config_path, &default_config, &mut created, &mut existing)?;

    let model_path = dir.join("model.json");
    let mut models = BTreeMap::new();
    models.insert(
        "default".to_owned(),
        ModelEntry {
            base_url: Some(
                non_empty_env("OPENAI_BASE_URL")
                    .unwrap_or_else(|| "https://api.openai.com/v1".to_owned()),
            ),
            api_key: None,
            api_key_env: Some("OPENAI_API_KEY".to_owned()),
            model: Some(
                non_empty_env("OPENAI_MODEL").unwrap_or_else(|| "gpt-4.1".to_owned()),
            ),
            reasoning_effort: None,
            context_window: Some(160_000),
            timeout_secs: Some(600),
            vision: None,
        },
    );
    let default_model = ModelFile {
        default: Some("default".to_owned()),
        models,
        single: ModelEntry::default(),
    };
    let model_json = format!(
        "{}\n",
        serde_json::to_string_pretty(&default_model).map_err(|e| e.to_string())?
    );
    write_if_missing(&model_path, &model_json, &mut created, &mut existing)?;

    let mcp_path = dir.join("mcp.json");
    let default_mcp = "{\n  \"mcpServers\": {}\n}\n";
    write_if_missing(&mcp_path, default_mcp, &mut created, &mut existing)?;

    Ok(InitReport {
        root: dir.to_path_buf(),
        created,
        existing,
    })
}

fn write_if_missing(
    path: &Path,
    content: &str,
    created: &mut Vec<PathBuf>,
    existing: &mut Vec<PathBuf>,
) -> Result<(), String> {
    if path.exists() {
        existing.push(path.to_path_buf());
        return Ok(());
    }
    fs::write(path, content)
        .map_err(|e| format!("Failed to write `{}`: {e}", path.display()))?;
    created.push(path.to_path_buf());
    Ok(())
}

pub fn user_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn non_empty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn parse_env<T: std::str::FromStr>(name: &str) -> Option<T> {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse::<T>().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_partial_workspace_config_json_and_normalizes_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_dir = dir.path().join(".sourceharness");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::write(
            cfg_dir.join("config.json"),
            r#"{
                "max_turns": 0,
                "max_handoffs_per_run": 0,
                "context_window": 256000,
                "timeout_secs": 300,
                "exec_default_timeout_seconds": 120,
                "exec_max_timeout_seconds": 1800,
                "max_replay_turns": 200
            }"#,
        )
        .unwrap();

        let limits = RuntimeLimits::load_for_workspace_with_global(dir.path(), None).unwrap();
        assert_eq!(limits.max_turns, 0);
        assert_eq!(limits.max_handoffs_per_run, 0);
        assert_eq!(limits.context_window, 256_000);
        assert_eq!(limits.timeout_secs, 300);
        assert_eq!(limits.exec_default_timeout_seconds, 120);
        assert_eq!(limits.exec_max_timeout_seconds, 1800);
        assert_eq!(limits.max_replay_turns, 200);
        // Unspecified fields keep built-in defaults.
        assert_eq!(limits.handoff_soft_pct, 70);
        assert_eq!(limits.handoff_hard_pct, 85);
        assert_eq!(limits.max_file_bytes, 32 * 1024 * 1024);
        assert_eq!(limits.loop_guard_threshold, 10);
    }

    #[test]
    fn merges_global_and_workspace_config_json_field_by_field() {
        let global_dir = tempfile::tempdir().unwrap();
        fs::write(
            global_dir.path().join("config.json"),
            r#"{"max_turns": 0, "timeout_secs": 300, "context_window": 512000, "max_replay_turns": 150}"#,
        )
        .unwrap();

        let ws = tempfile::tempdir().unwrap();
        let ws_cfg = ws.path().join(".sourceharness");
        fs::create_dir_all(&ws_cfg).unwrap();
        fs::write(
            ws_cfg.join("config.json"),
            r#"{"context_window": 200000}"#,
        )
        .unwrap();

        let limits =
            RuntimeLimits::load_for_workspace_with_global(ws.path(), Some(global_dir.path()))
                .unwrap();
        // Workspace overrides context_window, while global settings survive for other fields.
        assert_eq!(limits.context_window, 200_000);
        assert_eq!(limits.max_turns, 0);
        assert_eq!(limits.timeout_secs, 300);
        assert_eq!(limits.max_replay_turns, 150);
        // Unspecified in both keeps built-in default.
        assert_eq!(limits.handoff_soft_pct, 70);
    }

    #[test]
    fn init_config_dir_creates_layout_without_overwriting_existing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join(".sourceharness");
        let first = init_config_dir(&root).unwrap();
        assert_eq!(first.created.len(), 4);
        assert!(first.existing.is_empty());
        assert!(root.join("skills").is_dir());
        assert!(root.join("config.json").is_file());
        assert!(root.join("model.json").is_file());
        assert!(root.join("mcp.json").is_file());

        // Customize config.json and ensure a second init preserves it.
        fs::write(root.join("config.json"), r#"{"max_turns": 77}"#).unwrap();
        let second = init_config_dir(&root).unwrap();
        assert!(second.created.is_empty());
        assert_eq!(second.existing.len(), 4);
        assert_eq!(
            fs::read_to_string(root.join("config.json")).unwrap(),
            r#"{"max_turns": 77}"#
        );
    }

    #[test]
    fn rejects_invalid_config_json_with_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_dir = dir.path().join(".sourceharness");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::write(cfg_dir.join("config.json"), "{not-valid-json").unwrap();
        let err = RuntimeLimits::load_for_workspace_with_global(dir.path(), None).unwrap_err();
        assert!(err.contains("Invalid"), "{err}");
    }

    #[test]
    fn loads_flat_model_json_and_overrides_config_window() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_dir = dir.path().join(".sourceharness");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::write(
            cfg_dir.join("config.json"),
            r#"{"context_window": 128000, "timeout_secs": 120}"#,
        )
        .unwrap();
        fs::write(
            cfg_dir.join("model.json"),
            r#"{
                "base_url": "https://api.example.com/v1",
                "api_key": "sk-test-123",
                "model": "custom/coder-v2",
                "reasoning_effort": "high",
                "context_window": 200000,
                "timeout_secs": 240
            }"#,
        )
        .unwrap();

        let cfg = load_gateway_config_inner(dir.path(), None, None, false).unwrap();
        assert_eq!(cfg.base_url, "https://api.example.com/v1");
        assert_eq!(cfg.api_key, "sk-test-123");
        assert_eq!(cfg.model, "custom/coder-v2");
        assert_eq!(cfg.reasoning_effort.as_deref(), Some("high"));
        assert_eq!(cfg.context_window, 200_000);
        assert_eq!(cfg.timeout_secs, 240);
    }

    #[test]
    fn loads_multi_profile_model_json_and_workspace_beats_global() {
        let ws = tempfile::tempdir().unwrap();
        let global_dir = tempfile::tempdir().unwrap();
        let global_model = global_dir.path().join("model.json");
        fs::write(
            &global_model,
            r#"{
                "default": "deepseek",
                "models": {
                    "deepseek": {
                        "base_url": "http://127.0.0.1:3425/v1",
                        "api_key": "global-key",
                        "model": "openkodo/deepseek-v4.1-flash-1017",
                        "reasoning_effort": "low",
                        "context_window": 128000
                    },
                    "local": {
                        "base_url": "http://127.0.0.1:11434/v1",
                        "api_key": "ollama",
                        "model": "qwen2.5-coder:32b",
                        "reasoning_effort": "none",
                        "context_window": 65536,
                        "timeout_secs": 300
                    }
                }
            }"#,
        )
        .unwrap();

        // Falls back to global model.json default profile.
        let cfg =
            load_gateway_config_inner(ws.path(), Some(global_dir.path()), None, false).unwrap();
        assert_eq!(cfg.api_key, "global-key");
        assert_eq!(cfg.model, "openkodo/deepseek-v4.1-flash-1017");

        // Selects named profile "local" and maps reasoning_effort "none" -> None.
        let local = load_gateway_config_inner(
            ws.path(),
            Some(global_dir.path()),
            Some("local"),
            false,
        )
        .unwrap();
        assert_eq!(local.base_url, "http://127.0.0.1:11434/v1");
        assert_eq!(local.model, "qwen2.5-coder:32b");
        assert_eq!(local.reasoning_effort, None);
        assert_eq!(local.context_window, 65_536);
        assert_eq!(local.timeout_secs, 300);

        // Unknown profile produces a clear error listing available profiles.
        let err = load_gateway_config_inner(
            ws.path(),
            Some(global_dir.path()),
            Some("missing"),
            false,
        )
        .unwrap_err();
        assert!(err.contains("missing") && err.contains("deepseek") && err.contains("local"), "{err}");

        // Workspace model.json takes precedence over global model.json.
        let ws_cfg = ws.path().join(".sourceharness");
        fs::create_dir_all(&ws_cfg).unwrap();
        fs::write(
            ws_cfg.join("model.json"),
            r#"{"model": "ws-override-model", "api_key": "ws-key"}"#,
        )
        .unwrap();
        let overridden =
            load_gateway_config_inner(ws.path(), Some(global_dir.path()), None, false).unwrap();
        assert_eq!(overridden.model, "ws-override-model");
        assert_eq!(overridden.api_key, "ws-key");
    }
}

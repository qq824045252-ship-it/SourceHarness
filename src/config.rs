//! Unified runtime limits and model configuration loaded with strict precedence:
//! - Limits (`config.json`): CLI flags > env vars > `model.json` (window/timeout) > `<workspace>/.sourceharness/config.json` > built-in defaults.
//! - Model (`model.json`): CLI flags > env vars > `<workspace>/.sourceharness/model.json` > `~/.sourceharness/model.json` > built-in defaults.
//!
//! Setting `0` for `max_turns`, `max_handoffs_per_run`, `context_window` (auto-handoff),
//! or `max_replay_turns` disables that ceiling.

use crate::transport::GatewayConfig;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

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
    /// Maximum conversation entries replayed from `events.jsonl` on TUI cold start (`0` = all).
    pub max_replay_turns: usize,
}

impl Default for RuntimeLimits {
    fn default() -> Self {
        Self {
            max_turns: 50,
            timeout_secs: 120,
            context_window: 128_000,
            handoff_soft_pct: 65,
            handoff_hard_pct: 82,
            max_handoffs_per_run: 12,
            rot_gc_pct: 0,
            exec_default_timeout_seconds: 60,
            exec_max_timeout_seconds: 300,
            exec_stream_limit_bytes: 512 * 1024,
            max_file_bytes: 8 * 1024 * 1024,
            max_list_entries: 20_000,
            max_replay_turns: 40,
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

impl RuntimeLimits {
    /// Loads limits from `<root>/.sourceharness/config.json` (if present) without applying env vars yet.
    fn load_file_only(root: &Path) -> Result<Self, String> {
        let mut limits = Self::default();
        let cfg_path = root.join(".sourceharness").join("config.json");
        if cfg_path.is_file() {
            let raw = fs::read_to_string(&cfg_path)
                .map_err(|e| format!("Failed to read `{}`: {e}", cfg_path.display()))?;
            limits = serde_json::from_str(&raw)
                .map_err(|e| format!("Invalid `{}`: {e}", cfg_path.display()))?;
        }
        Ok(limits)
    }

    /// Loads limits from `<root>/.sourceharness/config.json` (if present) and overlays
    /// environment variables so env vars always override the workspace file.
    pub fn load_for_workspace(root: &Path) -> Result<Self, String> {
        let mut limits = Self::load_file_only(root)?;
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
    let global_model = user_home_dir().map(|h| h.join(".sourceharness").join("model.json"));
    let env_profile = non_empty_env("SOURCE_HARNESS_MODEL_PROFILE");
    let effective_profile = profile_override
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or(env_profile.as_deref());
    load_gateway_config_inner(root, global_model.as_deref(), effective_profile, true)
}

fn load_gateway_config_inner(
    root: &Path,
    global_model_path: Option<&Path>,
    profile: Option<&str>,
    apply_env_overrides: bool,
) -> Result<GatewayConfig, String> {
    let mut limits = RuntimeLimits::load_file_only(root)?;
    let mut cfg = GatewayConfig {
        base_url: "http://127.0.0.1:3425/v1".to_owned(),
        api_key: "magpie".to_owned(),
        model: "openkodo/deepseek-v4.1-flash-1017".to_owned(),
        reasoning_effort: Some("low".to_owned()),
        max_turns: limits.max_turns,
        timeout_secs: limits.timeout_secs,
        context_window: limits.context_window,
        handoff_soft_pct: limits.handoff_soft_pct,
        handoff_hard_pct: limits.handoff_hard_pct,
        max_handoffs_per_run: limits.max_handoffs_per_run,
        rot_gc_pct: limits.rot_gc_pct,
    };

    let ws_model_path = root.join(".sourceharness").join("model.json");
    let chosen_model_path = if ws_model_path.is_file() {
        Some(ws_model_path.clone())
    } else {
        global_model_path.filter(|p| p.is_file()).map(Path::to_path_buf)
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

fn user_home_dir() -> Option<PathBuf> {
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

        let limits = RuntimeLimits::load_for_workspace(dir.path()).unwrap();
        assert_eq!(limits.max_turns, 0);
        assert_eq!(limits.max_handoffs_per_run, 0);
        assert_eq!(limits.context_window, 256_000);
        assert_eq!(limits.timeout_secs, 300);
        assert_eq!(limits.exec_default_timeout_seconds, 120);
        assert_eq!(limits.exec_max_timeout_seconds, 1800);
        assert_eq!(limits.max_replay_turns, 200);
        // Unspecified fields keep built-in defaults.
        assert_eq!(limits.handoff_soft_pct, 65);
        assert_eq!(limits.handoff_hard_pct, 82);
        assert_eq!(limits.max_file_bytes, 8 * 1024 * 1024);
    }

    #[test]
    fn rejects_invalid_config_json_with_clear_error() {
        let dir = tempfile::tempdir().unwrap();
        let cfg_dir = dir.path().join(".sourceharness");
        fs::create_dir_all(&cfg_dir).unwrap();
        fs::write(cfg_dir.join("config.json"), "{not-valid-json").unwrap();
        let err = RuntimeLimits::load_for_workspace(dir.path()).unwrap_err();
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
        let cfg = load_gateway_config_inner(ws.path(), Some(&global_model), None, false).unwrap();
        assert_eq!(cfg.api_key, "global-key");
        assert_eq!(cfg.model, "openkodo/deepseek-v4.1-flash-1017");

        // Selects named profile "local" and maps reasoning_effort "none" -> None.
        let local =
            load_gateway_config_inner(ws.path(), Some(&global_model), Some("local"), false)
                .unwrap();
        assert_eq!(local.base_url, "http://127.0.0.1:11434/v1");
        assert_eq!(local.model, "qwen2.5-coder:32b");
        assert_eq!(local.reasoning_effort, None);
        assert_eq!(local.context_window, 65_536);
        assert_eq!(local.timeout_secs, 300);

        // Unknown profile produces a clear error listing available profiles.
        let err = load_gateway_config_inner(ws.path(), Some(&global_model), Some("missing"), false)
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
            load_gateway_config_inner(ws.path(), Some(&global_model), None, false).unwrap();
        assert_eq!(overridden.model, "ws-override-model");
        assert_eq!(overridden.api_key, "ws-key");
    }
}

//! Automatic discovery and loading of Agent Skills (`SKILL.md`).
//!
//! Skills are discovered in ascending precedence (later entries override earlier
//! ones on name collision):
//! 1. Global SourceHarness: `~/.sourceharness/skills/<skill-name>/SKILL.md` (or `$SOURCE_HARNESS_HOME/skills/`)
//! 2. Global Agents interop: `~/.agents/skills/<skill-name>/SKILL.md`
//! 3. Workspace SourceHarness: `<workspace>/.sourceharness/skills/<skill-name>/SKILL.md`
//! 4. Workspace Agents interop: `<workspace>/.agents/skills/<skill-name>/SKILL.md`
//!
//! To preserve the append-only static prompt prefix for KV-cache hits,
//! the skill catalog is sorted deterministically by name and appended once to the static
//! instructions; full `SKILL.md` bodies and bundled files are loaded on demand via the
//! `skill` tool. Non-compliant skills are still loaded leniently, with diagnostics
//! surfaced through `warnings()` rather than injected into system instructions.

use crate::budget::truncate_utf8_bytes;
use crate::config::{global_config_dir, user_home_dir, RuntimeLimits};
use crate::workspace::canonicalize_clean;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Component, Path, PathBuf};

const MAX_CATALOG_DESC_BYTES: usize = 600;
const MAX_SKILL_NAME_LEN: usize = 64;
const MAX_SKILL_DESC_CHARS: usize = 1024;
const MAX_SKILL_BODY_LINES: usize = 500;
const MAX_SKILL_BODY_BYTES: usize = 24 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillSource {
    Global,
    Workspace,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillFilter {
    pub inherit_global: Option<bool>,
    pub enable: Vec<String>,
    pub disable: Vec<String>,
}

impl SkillFilter {
    pub fn from_limits(limits: &RuntimeLimits) -> Self {
        Self {
            inherit_global: limits.skills_inherit_global,
            enable: limits.skills_enable.clone(),
            disable: limits.skills_disable.clone(),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedSkillMeta {
    pub name: Option<String>,
    pub description: Option<String>,
    pub license: Option<String>,
    pub compatibility: Option<String>,
    pub allowed_tools: Option<String>,
    pub metadata: BTreeMap<String, String>,
    pub body_offset: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    pub license: Option<String>,
    pub compatibility: Option<String>,
    pub allowed_tools: Option<String>,
    pub metadata: BTreeMap<String, String>,
    pub cli_bin: Option<String>,
    pub dir: PathBuf,
    pub skill_file: PathBuf,
    pub source: SkillSource,
}

#[derive(Debug, Clone, Default)]
pub struct SkillRegistry {
    entries: BTreeMap<String, SkillEntry>,
    warnings: Vec<String>,
}

impl SkillRegistry {
    /// Discovers skills from global and workspace skill directories using the
    /// workspace's `config.json` isolation settings (`skills_inherit_global`,
    /// `skills_enable`, `skills_disable`).
    pub fn load_for_workspace(root: &Path) -> Self {
        let filter = RuntimeLimits::load_for_workspace(root)
            .map(|l| SkillFilter::from_limits(&l))
            .unwrap_or_default();
        Self::load_for_workspace_with_filter(root, &filter)
    }

    pub fn load_for_workspace_with_filter(root: &Path, filter: &SkillFilter) -> Self {
        let custom_home = std::env::var_os("SOURCE_HARNESS_HOME")
            .filter(|v| !v.is_empty())
            .is_some();
        let global_sh = global_config_dir().map(|d| d.join("skills"));
        let global_agents = if custom_home {
            None
        } else {
            user_home_dir().map(|h| h.join(".agents").join("skills"))
        };
        Self::load_with_dirs(root, global_sh.as_deref(), global_agents.as_deref(), filter)
    }

    /// Backwards-compatible loader taking a single global config root (whose
    /// `skills/` subdirectory is scanned) with default inheritance.
    pub fn load_with_global(root: &Path, global_dir: Option<&Path>) -> Self {
        let global_sh = global_dir.map(|d| d.join("skills"));
        Self::load_with_dirs(root, global_sh.as_deref(), None, &SkillFilter::default())
    }

    /// Full discovery loader with explicit global skill directories and filter.
    ///
    /// Precedence (lowest to highest):
    /// 1. `global_sh_skills` (`~/.sourceharness/skills`)
    /// 2. `global_agents_skills` (`~/.agents/skills`)
    /// 3. `<root>/.sourceharness/skills`
    /// 4. `<root>/.agents/skills`
    pub fn load_with_dirs(
        root: &Path,
        global_sh_skills: Option<&Path>,
        global_agents_skills: Option<&Path>,
        filter: &SkillFilter,
    ) -> Self {
        let ws_sh_skills = root.join(".sourceharness").join("skills");
        let ws_agents_skills = root.join(".agents").join("skills");

        // 1. Collect global skills (lowest -> highest: ~/.sourceharness/skills < ~/.agents/skills).
        let mut global_entries: BTreeMap<String, (SkillEntry, Vec<String>)> = BTreeMap::new();
        let mut scanned_global_dirs: Vec<&Path> = Vec::new();
        for dir in [global_sh_skills, global_agents_skills].into_iter().flatten() {
            if same_dir(dir, &ws_sh_skills) || same_dir(dir, &ws_agents_skills) {
                continue;
            }
            if scanned_global_dirs.iter().any(|prev| same_dir(prev, dir)) {
                continue;
            }
            scanned_global_dirs.push(dir);
            scan_dir_into(dir, SkillSource::Global, &mut global_entries);
        }

        // 2. Collect workspace skills (lowest -> highest: .sourceharness/skills < .agents/skills).
        let mut ws_entries: BTreeMap<String, (SkillEntry, Vec<String>)> = BTreeMap::new();
        scan_dir_into(&ws_sh_skills, SkillSource::Workspace, &mut ws_entries);
        if !same_dir(&ws_sh_skills, &ws_agents_skills) {
            scan_dir_into(&ws_agents_skills, SkillSource::Workspace, &mut ws_entries);
        }

        // 3. Apply workspace global-skill isolation filter.
        let inherit = filter.inherit_global.unwrap_or(true);
        let enable_set: HashSet<&str> = filter
            .enable
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();
        let disable_set: HashSet<&str> = filter
            .disable
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();

        let mut selected: BTreeMap<String, (SkillEntry, Vec<String>)> = BTreeMap::new();
        for (name, pair) in global_entries {
            if disable_set.contains(name.as_str()) {
                continue;
            }
            if inherit || enable_set.contains(name.as_str()) {
                selected.insert(name, pair);
            }
        }

        let mut warnings = Vec::new();
        for wanted in &filter.enable {
            let trimmed = wanted.trim();
            if trimmed.is_empty() || disable_set.contains(trimmed) {
                continue;
            }
            if !selected.contains_key(trimmed) && !ws_entries.contains_key(trimmed) {
                warnings.push(format!(
                    "Workspace config enables global skill `{trimmed}`, which was not found; skipping."
                ));
            }
        }

        // Workspace skills always take precedence over global skills.
        for (name, pair) in ws_entries {
            selected.insert(name, pair);
        }

        let mut entries = BTreeMap::new();
        for (name, (entry, entry_warnings)) in selected {
            warnings.extend(entry_warnings);
            entries.insert(name, entry);
        }

        Self { entries, warnings }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn get(&self, name: &str) -> Option<&SkillEntry> {
        self.entries.get(name)
    }

    pub fn iter(&self) -> impl Iterator<Item = &SkillEntry> {
        self.entries.values()
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Stable SHA-256 digest of the discovered skill catalog for session profile checks.
    /// Deliberately independent of `PATH` so `--resume` and KV-cache prefixes stay deterministic.
    pub fn revision(&self) -> String {
        let mut hasher = Sha256::new();
        for entry in self.entries.values() {
            hasher.update(entry.name.as_bytes());
            hasher.update(b"\0");
            hasher.update(entry.description.as_bytes());
            hasher.update(b"\0");
            hasher.update(entry.skill_file.to_string_lossy().as_bytes());
            hasher.update(b"\n");
        }
        format!("{:x}", hasher.finalize())
    }

    /// Appends a deterministic skill catalog to the base system instructions.
    /// Returns `base` verbatim when no skills are installed.
    pub fn format_instructions(&self, base: &str) -> String {
        if self.entries.is_empty() {
            return base.to_owned();
        }
        let mut out = String::from(base);
        out.push_str("\n\nAvailable skills (if a skill matches the user's request, call `skill(name=\"...\")` to load its full SKILL.md instructions before proceeding):");
        for entry in self.entries.values() {
            let (desc, clipped) = truncate_utf8_bytes(&entry.description, MAX_CATALOG_DESC_BYTES);
            out.push_str("\n- ");
            out.push_str(&entry.name);
            if !desc.is_empty() {
                out.push_str(": ");
                out.push_str(desc);
                if clipped {
                    out.push_str("...");
                }
            }
        }
        out
    }

    /// Tool definition for loading skills on demand.
    pub fn tool_definition() -> Value {
        json!({
            "type": "function",
            "name": "skill",
            "description": "Load the full SKILL.md instructions for an available skill, or read a relative supporting file inside that skill's directory.",
            "parameters": {
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Skill name from the available skills list."},
                    "path": {"type": "string", "description": "Optional relative path inside the skill directory (defaults to SKILL.md)."}
                },
                "required": ["name"],
                "additionalProperties": true
            }
        })
    }

    /// Reads either `SKILL.md` or a contained relative file inside a skill directory.
    pub fn read_skill(&self, args: &Value, max_file_bytes: usize) -> Result<SkillReadOutput, Value> {
        let path_env = std::env::var_os("PATH");
        self.read_skill_with_path_env(args, max_file_bytes, path_env.as_deref())
    }

    pub fn read_skill_with_path_env(
        &self,
        args: &Value,
        max_file_bytes: usize,
        path_env: Option<&OsStr>,
    ) -> Result<SkillReadOutput, Value> {
        #[derive(Deserialize)]
        struct SkillArgs {
            name: String,
            path: Option<String>,
        }
        let parsed: SkillArgs = serde_json::from_value(args.clone()).map_err(|err| {
            json!({"status": "error", "code": "INVALID_ARGUMENT", "reason": err.to_string()})
        })?;
        let name = parsed.name.trim();
        let Some(entry) = self.entries.get(name) else {
            let available = self.entries.keys().cloned().collect::<Vec<_>>().join(", ");
            return Err(json!({
                "status": "error",
                "code": "UNKNOWN_SKILL",
                "reason": format!("Unknown skill `{name}`. Available skills: {available}")
            }));
        };
        let requested_subpath = parsed.path.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let is_skill_activation = requested_subpath.is_none()
            || requested_subpath.is_some_and(|p| p.eq_ignore_ascii_case("SKILL.md"));
        let target = match requested_subpath {
            None => entry.skill_file.clone(),
            Some(rel) => resolve_contained_skill_path(&entry.dir, rel)?,
        };
        let meta = fs::metadata(&target).map_err(|err| {
            json!({
                "status": "error",
                "code": "FILE_NOT_FOUND",
                "reason": format!("Skill file unavailable: {err}")
            })
        })?;
        if !meta.is_file() {
            return Err(json!({
                "status": "error",
                "code": "INVALID_PATH",
                "reason": "Requested skill path is not a regular file."
            }));
        }
        if meta.len() as usize > max_file_bytes {
            return Err(json!({
                "status": "error",
                "code": "FILE_TOO_LARGE",
                "reason": format!("Skill file exceeds max_file_bytes ({max_file_bytes} bytes).")
            }));
        }
        let content = fs::read_to_string(&target).map_err(|err| {
            json!({
                "status": "error",
                "code": "READ_ERROR",
                "reason": format!("Failed to read skill file as UTF-8: {err}")
            })
        })?;
        let warning = if is_skill_activation {
            entry.cli_bin.as_deref().and_then(|bin| {
                if binary_on_path(bin, path_env) {
                    None
                } else {
                    Some(format!(
                        "WARNING: CLI binary `{bin}` declared by skill `{}` (`x-cli-bin`) was not found in PATH.",
                        entry.name
                    ))
                }
            })
        } else {
            None
        };
        let display_rel = target
            .strip_prefix(&entry.dir)
            .unwrap_or(&target)
            .to_string_lossy()
            .replace('\\', "/");
        Ok(SkillReadOutput {
            skill: entry.name.clone(),
            skill_dir: entry.dir.to_string_lossy().into_owned(),
            relative_path: display_rel,
            content,
            warning,
        })
    }
}

#[derive(Debug, Clone)]
pub struct SkillReadOutput {
    pub skill: String,
    pub skill_dir: String,
    pub relative_path: String,
    pub content: String,
    pub warning: Option<String>,
}

fn scan_dir_into(
    dir: &Path,
    source: SkillSource,
    out: &mut BTreeMap<String, (SkillEntry, Vec<String>)>,
) {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = read_dir
        .filter_map(|e| e.ok().map(|entry| entry.path()))
        .collect();
    children.sort();
    for child in children {
        let Some(folder_name) = child.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if folder_name.starts_with('.') || !child.is_dir() {
            continue;
        }
        let Some(skill_file) = find_skill_file(&child) else {
            continue;
        };
        let Ok(raw) = fs::read_to_string(&skill_file) else {
            continue;
        };
        let text = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
        let parsed = parse_skill_metadata(text);
        let body = text.get(parsed.body_offset..).unwrap_or("");
        let name = parsed
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(folder_name)
            .to_owned();
        if name.is_empty() {
            continue;
        }
        let raw_desc = parsed.description.clone().unwrap_or_else(|| {
            body.lines()
                .map(str::trim)
                .find(|l| !l.is_empty() && !l.starts_with('#'))
                .unwrap_or("")
                .to_owned()
        });
        let description = collapse_whitespace(&raw_desc);
        let cli_bin = parsed
            .metadata
            .get("x-cli-bin")
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(str::to_owned);

        let entry_warnings = validate_skill_compliance(&name, folder_name, &description, body, &skill_file);
        let dir_canon = canonicalize_clean(&child).unwrap_or(child);
        let file_canon = canonicalize_clean(&skill_file).unwrap_or(skill_file);
        let entry = SkillEntry {
            name: name.clone(),
            description,
            license: parsed.license,
            compatibility: parsed.compatibility,
            allowed_tools: parsed.allowed_tools,
            metadata: parsed.metadata,
            cli_bin,
            dir: dir_canon,
            skill_file: file_canon,
            source,
        };
        out.insert(name, (entry, entry_warnings));
    }
}

fn is_valid_skill_name(name: &str) -> bool {
    let len = name.len();
    (1..=MAX_SKILL_NAME_LEN).contains(&len)
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn validate_skill_compliance(
    name: &str,
    folder_name: &str,
    description: &str,
    body: &str,
    skill_file: &Path,
) -> Vec<String> {
    let mut warnings = Vec::new();
    let loc = skill_file.display();
    if !is_valid_skill_name(name) {
        warnings.push(format!(
            "Skill `{name}` ({loc}): name does not match Agent Skills spec (1-64 chars of [a-z0-9-], no leading/trailing/consecutive hyphens)."
        ));
    }
    if name != folder_name {
        warnings.push(format!(
            "Skill `{name}` ({loc}): frontmatter name does not match parent directory `{folder_name}`."
        ));
    }
    let desc_chars = description.chars().count();
    if desc_chars > MAX_SKILL_DESC_CHARS {
        warnings.push(format!(
            "Skill `{name}` ({loc}): description is {desc_chars} chars (exceeds {MAX_SKILL_DESC_CHARS}-char spec limit)."
        ));
    }
    let body_lines = body.lines().count();
    if body_lines > MAX_SKILL_BODY_LINES {
        warnings.push(format!(
            "Skill `{name}` ({loc}): body has {body_lines} lines (exceeds {MAX_SKILL_BODY_LINES}-line guideline)."
        ));
    }
    if body.len() > MAX_SKILL_BODY_BYTES {
        warnings.push(format!(
            "Skill `{name}` ({loc}): body is {} bytes (exceeds {MAX_SKILL_BODY_BYTES}-byte preload limit).",
            body.len()
        ));
    }
    warnings
}

fn binary_on_path(bin: &str, path_env: Option<&OsStr>) -> bool {
    let candidate = Path::new(bin);
    if candidate.is_absolute() || candidate.components().count() > 1 {
        return is_executable_file(candidate);
    }
    let Some(path_var) = path_env else {
        return false;
    };
    #[cfg(windows)]
    let exts: Vec<String> = {
        let raw = std::env::var("PATHEXT").unwrap_or_else(|_| ".EXE;.CMD;.BAT;.COM".to_owned());
        raw.split(';')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    };
    for dir in std::env::split_paths(path_var) {
        let direct = dir.join(bin);
        if is_executable_file(&direct) {
            return true;
        }
        #[cfg(windows)]
        if candidate.extension().is_none() {
            for ext in &exts {
                if is_executable_file(&dir.join(format!("{bin}{ext}"))) {
                    return true;
                }
            }
        }
    }
    false
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn find_skill_file(dir: &Path) -> Option<PathBuf> {
    let upper = dir.join("SKILL.md");
    if upper.is_file() {
        return Some(upper);
    }
    let lower = dir.join("skill.md");
    if lower.is_file() {
        return Some(lower);
    }
    None
}

fn same_dir(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (canonicalize_clean(a), canonicalize_clean(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn resolve_contained_skill_path(skill_dir: &Path, rel: &str) -> Result<PathBuf, Value> {
    let rel_path = Path::new(rel);
    let safe = rel_path.components().all(|c| match c {
        Component::CurDir => true,
        Component::Normal(n) => {
            let s = n.to_string_lossy();
            !s.contains([':', '\\']) && !s.ends_with(['.', ' '])
        }
        _ => false,
    });
    if rel.is_empty() || !safe {
        return Err(json!({
            "status": "error",
            "code": "INVALID_PATH",
            "reason": "Use a relative path inside the skill directory."
        }));
    }
    let candidate = skill_dir.join(rel_path);
    let canonical = canonicalize_clean(&candidate).map_err(|err| {
        json!({
            "status": "error",
            "code": "FILE_NOT_FOUND",
            "reason": format!("Skill path not found: {err}")
        })
    })?;
    if !canonical.starts_with(skill_dir) {
        return Err(json!({
            "status": "error",
            "code": "INVALID_PATH",
            "reason": "Resolved path leaves the skill directory."
        }));
    }
    Ok(canonical)
}

struct LineSlice<'a> {
    trimmed_nl: &'a str,
    end_offset: usize,
}

/// Zero-dependency Agent Skills YAML frontmatter parser.
///
/// Tracks exact byte offsets via `split_inclusive('\n')` (CRLF & UTF-8 safe),
/// tolerates unquoted colons in scalar values, supports all 5 Agent Skills scalar
/// fields (`name`, `description`, `license`, `compatibility`, `allowed-tools`),
/// single-level `metadata:` nested maps (indented block or `{ k: v }` flow map),
/// block scalars (`>`/`|`), implicit indented continuations, quoted escapes, and
/// trailing `#` comment stripping.
pub fn parse_skill_metadata(raw: &str) -> ParsedSkillMeta {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut lines = Vec::new();
    let mut offset = 0usize;
    for chunk in text.split_inclusive('\n') {
        offset += chunk.len();
        lines.push(LineSlice {
            trimmed_nl: chunk.trim_end_matches(['\r', '\n']),
            end_offset: offset,
        });
    }

    let mut meta = ParsedSkillMeta::default();
    if !lines.first().is_some_and(|l| l.trimmed_nl.trim() == "---") {
        return meta;
    }
    let Some(end_rel) = lines.iter().skip(1).position(|l| l.trimmed_nl.trim() == "---") else {
        return meta;
    };
    let end_idx = end_rel + 1;
    meta.body_offset = lines[end_idx].end_offset;

    let fm = &lines[1..end_idx];
    let mut i = 0;
    while i < fm.len() {
        let line = fm[i].trimmed_nl;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || line.starts_with([' ', '\t']) {
            i += 1;
            continue;
        }
        let Some((raw_key, rest)) = line.split_once(':') else {
            i += 1;
            continue;
        };
        let key = raw_key.trim();
        let val_raw = rest.trim();

        if key == "metadata" {
            if val_raw.starts_with('{') {
                for (mk, mv) in parse_flow_map(val_raw) {
                    if !mk.is_empty() {
                        meta.metadata.insert(mk, mv);
                    }
                }
                i += 1;
            } else if val_raw.is_empty() || val_raw.starts_with('#') {
                let mut j = i + 1;
                while j < fm.len() {
                    let next = fm[j].trimmed_nl;
                    let next_trim = next.trim();
                    if next_trim.is_empty() {
                        j += 1;
                        continue;
                    }
                    if !next.starts_with([' ', '\t']) {
                        break;
                    }
                    if next_trim.starts_with('#') {
                        j += 1;
                        continue;
                    }
                    if let Some((mk_raw, mv_raw)) = next_trim.split_once(':') {
                        let mk = parse_yaml_scalar(mk_raw.trim());
                        let mv = parse_yaml_scalar(mv_raw.trim());
                        if !mk.is_empty() {
                            meta.metadata.insert(mk, mv);
                        }
                    }
                    j += 1;
                }
                i = j;
            } else {
                i += 1;
            }
            continue;
        }

        let val_no_comment = strip_unquoted_comment(val_raw);
        let value = if matches!(val_no_comment, ">" | "|" | ">-" | "|-" | ">+" | "|+") {
            let literal = val_no_comment.starts_with('|');
            let mut block = Vec::new();
            let mut j = i + 1;
            while j < fm.len() {
                let next = fm[j].trimmed_nl;
                if next.trim().is_empty() {
                    block.push("");
                    j += 1;
                } else if next.starts_with([' ', '\t']) {
                    block.push(next.trim());
                    j += 1;
                } else {
                    break;
                }
            }
            i = j;
            while block.last().is_some_and(|s| s.is_empty()) {
                block.pop();
            }
            if literal {
                block.join("\n")
            } else {
                block
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(" ")
            }
        } else if val_raw.is_empty() || val_raw.starts_with('#') {
            // Implicit indented scalar starting on the next line.
            let mut cont = Vec::new();
            let mut j = i + 1;
            while j < fm.len() {
                let next = fm[j].trimmed_nl;
                let next_trim = next.trim();
                if next_trim.is_empty() {
                    j += 1;
                    continue;
                }
                if !next.starts_with([' ', '\t']) {
                    break;
                }
                if next_trim.starts_with('#') {
                    j += 1;
                    continue;
                }
                cont.push(parse_yaml_scalar(next_trim));
                j += 1;
            }
            i = j;
            cont.join(" ")
        } else {
            let is_quoted = val_raw.starts_with('"') || val_raw.starts_with('\'');
            let mut parts = vec![parse_yaml_scalar(val_raw)];
            let mut j = i + 1;
            if !is_quoted {
                while j < fm.len() {
                    let next = fm[j].trimmed_nl;
                    let next_trim = next.trim();
                    if next_trim.is_empty() {
                        // Look ahead: blank line ends continuation unless followed by indented non-empty text.
                        let mut k = j + 1;
                        while k < fm.len() && fm[k].trimmed_nl.trim().is_empty() {
                            k += 1;
                        }
                        if k < fm.len() && fm[k].trimmed_nl.starts_with([' ', '\t']) {
                            j = k;
                            continue;
                        }
                        break;
                    }
                    if !next.starts_with([' ', '\t']) {
                        break;
                    }
                    if next_trim.starts_with('#') {
                        j += 1;
                        continue;
                    }
                    let stripped = strip_unquoted_comment(next_trim);
                    if !stripped.is_empty() {
                        parts.push(stripped.to_owned());
                    }
                    j += 1;
                }
            }
            i = j;
            parts.join(" ")
        };

        if !value.is_empty() {
            match key {
                "name" => meta.name = Some(value),
                "description" => meta.description = Some(value),
                "license" => meta.license = Some(value),
                "compatibility" => meta.compatibility = Some(value),
                "allowed-tools" => meta.allowed_tools = Some(value),
                _ => {}
            }
        }
    }

    meta
}

fn parse_yaml_scalar(raw: &str) -> String {
    let s = raw.trim();
    if let Some(rest) = s.strip_prefix('"') {
        let mut out = String::with_capacity(rest.len());
        let mut chars = rest.chars();
        while let Some(ch) = chars.next() {
            match ch {
                '\\' => match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('r') => out.push('\r'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                },
                '"' => break,
                other => out.push(other),
            }
        }
        return out;
    }
    if let Some(rest) = s.strip_prefix('\'') {
        let mut out = String::with_capacity(rest.len());
        let mut chars = rest.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    out.push('\'');
                } else {
                    break;
                }
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    strip_unquoted_comment(s).to_owned()
}

/// Strips a trailing `# ...` comment from an unquoted YAML scalar only when `#`
/// starts the string or is immediately preceded by whitespace.
fn strip_unquoted_comment(s: &str) -> &str {
    let trimmed = s.trim();
    let mut prev_ws = true;
    for (idx, ch) in trimmed.char_indices() {
        if ch == '#' && prev_ws {
            return trimmed[..idx].trim_end();
        }
        prev_ws = ch == ' ' || ch == '\t';
    }
    trimmed
}

fn parse_flow_map(raw: &str) -> Vec<(String, String)> {
    let trimmed = raw.trim();
    let Some(after_open) = trimmed.strip_prefix('{') else {
        return Vec::new();
    };
    // Find matching closing `}` outside single/double quotes, skipping nested
    // `{ ... }` maps so an inner brace cannot terminate the outer map early.
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut brace_depth = 0usize;
    let mut close_idx = None;
    let mut chars = after_open.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                if chars.peek().is_some_and(|&(_, next)| next == '\'') {
                    chars.next();
                } else {
                    in_single = false;
                }
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '{' => brace_depth += 1,
            '}' => {
                if brace_depth == 0 {
                    close_idx = Some(idx);
                    break;
                }
                brace_depth -= 1;
            }
            _ => {}
        }
    }
    let inner = match close_idx {
        Some(idx) => &after_open[..idx],
        None => after_open,
    };

    // Split top-level `,` separators outside quotes; commas inside nested
    // `{ ... }` maps belong to the value, not to the outer map.
    let mut entries = Vec::new();
    let mut start = 0usize;
    in_single = false;
    in_double = false;
    escaped = false;
    brace_depth = 0;
    let mut iter = inner.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                if iter.peek().is_some_and(|&(_, next)| next == '\'') {
                    iter.next();
                } else {
                    in_single = false;
                }
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            '{' => brace_depth += 1,
            '}' => brace_depth = brace_depth.saturating_sub(1),
            ',' if brace_depth == 0 => {
                if let Some(kv) = parse_flow_entry(&inner[start..idx]) {
                    entries.push(kv);
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    if let Some(kv) = parse_flow_entry(&inner[start..]) {
        entries.push(kv);
    }
    entries
}

fn parse_flow_entry(entry: &str) -> Option<(String, String)> {
    let trimmed = entry.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut iter = trimmed.char_indices().peekable();
    while let Some((idx, ch)) = iter.next() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
            continue;
        }
        if in_single {
            if ch == '\'' {
                if iter.peek().is_some_and(|&(_, next)| next == '\'') {
                    iter.next();
                } else {
                    in_single = false;
                }
            }
            continue;
        }
        match ch {
            '"' => in_double = true,
            '\'' => in_single = true,
            ':' => {
                let k = parse_yaml_scalar(trimmed[..idx].trim());
                let v = parse_yaml_scalar(trimmed[idx + 1..].trim());
                return (!k.is_empty()).then_some((k, v));
            }
            _ => {}
        }
    }
    None
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_global_and_workspace_skills_with_workspace_override() {
        let global = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();

        let g_alpha = global.path().join("skills/alpha");
        fs::create_dir_all(&g_alpha).unwrap();
        fs::write(
            g_alpha.join("SKILL.md"),
            "---\nname: alpha\ndescription: \"Global alpha skill\"\n---\n# Alpha\nGlobal body\n",
        )
        .unwrap();

        let g_beta = global.path().join("skills/beta");
        fs::create_dir_all(&g_beta).unwrap();
        fs::write(
            g_beta.join("SKILL.md"),
            "---\nname: beta\ndescription: >\n  Multi-line\n  beta description\n---\nBeta body\n",
        )
        .unwrap();

        let w_alpha = ws.path().join(".sourceharness/skills/alpha");
        fs::create_dir_all(&w_alpha).unwrap();
        fs::write(
            w_alpha.join("SKILL.md"),
            "---\nname: alpha\ndescription: Workspace override alpha\n---\nWorkspace body\n",
        )
        .unwrap();

        let reg = SkillRegistry::load_with_global(ws.path(), Some(global.path()));
        assert_eq!(reg.len(), 2);
        let alpha = reg.get("alpha").unwrap();
        assert_eq!(alpha.source, SkillSource::Workspace);
        assert_eq!(alpha.description, "Workspace override alpha");

        let beta = reg.get("beta").unwrap();
        assert_eq!(beta.source, SkillSource::Global);
        assert_eq!(beta.description, "Multi-line beta description");

        let prompt = reg.format_instructions("Base.");
        assert!(prompt.contains("- alpha: Workspace override alpha"));
        assert!(prompt.contains("- beta: Multi-line beta description"));
    }

    #[test]
    fn reads_skill_body_and_blocks_path_traversal() {
        let global = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let dir = global.path().join("skills/demo");
        fs::create_dir_all(dir.join("refs")).unwrap();
        fs::write(dir.join("SKILL.md"), "# Demo\nFollow these steps.").unwrap();
        fs::write(dir.join("refs/guide.md"), "Extra reference").unwrap();
        fs::write(global.path().join("secret.txt"), "top secret").unwrap();

        let reg = SkillRegistry::load_with_global(ws.path(), Some(global.path()));
        let main = reg.read_skill(&json!({"name": "demo"}), 1024 * 1024).unwrap();
        assert!(main.content.contains("Follow these steps."));
        assert_eq!(main.relative_path, "SKILL.md");

        let sub = reg
            .read_skill(&json!({"name": "demo", "path": "refs/guide.md"}), 1024 * 1024)
            .unwrap();
        assert_eq!(sub.content, "Extra reference");

        let escaped = reg
            .read_skill(&json!({"name": "demo", "path": "../../secret.txt"}), 1024 * 1024)
            .unwrap_err();
        assert_eq!(escaped["code"], "INVALID_PATH");
    }

    #[test]
    fn empty_registry_keeps_base_instructions_byte_identical() {
        let reg = SkillRegistry::default();
        assert_eq!(reg.format_instructions("Exact base."), "Exact base.");
    }

    #[test]
    fn parses_crlf_cjk_unquoted_colons_escapes_comments_continuations_and_metadata() {
        // 1. CRLF + CJK body fallback + unquoted colon + implicit indented continuation + indented metadata block.
        let crlf_doc = "---\r\nname: office-docs # trailing comment\r\ndescription: Use when: editing .xlsx/.docx files\r\n  with C# or Python # inline comment\r\nlicense: \"MIT \\\"strict\\\" \\\\ v1\"\r\ncompatibility: 'Linux''s native shell'\r\nallowed-tools: exec read\r\nmetadata:\r\n  x-cli-bin: \"officecli\"\r\n  author: team:core # owner\r\n---\r\n# 中文标题\r\n正文第一行\r\n";
        let meta = parse_skill_metadata(crlf_doc);
        assert_eq!(meta.name.as_deref(), Some("office-docs"));
        assert_eq!(
            meta.description.as_deref(),
            Some("Use when: editing .xlsx/.docx files with C# or Python")
        );
        assert_eq!(meta.license.as_deref(), Some("MIT \"strict\" \\ v1"));
        assert_eq!(meta.compatibility.as_deref(), Some("Linux's native shell"));
        assert_eq!(meta.allowed_tools.as_deref(), Some("exec read"));
        assert_eq!(meta.metadata.get("x-cli-bin").map(String::as_str), Some("officecli"));
        assert_eq!(meta.metadata.get("author").map(String::as_str), Some("team:core"));
        let body = &crlf_doc[meta.body_offset..];
        assert!(body.starts_with("# 中文标题\r\n正文第一行"), "body was: {body:?}");

        // 2. Single-line flow map metadata + CRLF body fallback when description is omitted.
        let flow_doc = "---\r\nname: nsh-tool\r\nmetadata: { x-cli-bin: \"nsh\", note: 'a, b: ''c''' } # comment\r\n---\r\n# 标题\r\n中文说明段落\r\n";
        let meta2 = parse_skill_metadata(flow_doc);
        assert_eq!(meta2.name.as_deref(), Some("nsh-tool"));
        assert_eq!(meta2.metadata.get("x-cli-bin").map(String::as_str), Some("nsh"));
        assert_eq!(meta2.metadata.get("note").map(String::as_str), Some("a, b: 'c'"));
        assert_eq!(&flow_doc[meta2.body_offset..], "# 标题\r\n中文说明段落\r\n");
    }

    #[test]
    fn flow_map_metadata_survives_nested_braces() {
        let nested_doc = "---\nname: nested-flow\ndescription: Nested flow map\nmetadata: { outer: { inner: \"x\", deep: { k: v, n: 1 } }, tail: last } # trailing\n---\nBody\n";
        let meta = parse_skill_metadata(nested_doc);
        assert_eq!(meta.name.as_deref(), Some("nested-flow"));
        assert_eq!(
            meta.metadata.get("outer").map(String::as_str),
            Some("{ inner: \"x\", deep: { k: v, n: 1 } }")
        );
        assert_eq!(meta.metadata.get("tail").map(String::as_str), Some("last"));
    }

    #[test]
    fn agents_skills_precedence_and_workspace_filter_isolation() {
        let g_sh = tempfile::tempdir().unwrap();
        let g_agents = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();

        let write_skill = |base: &Path, name: &str, desc: &str| {
            let dir = base.join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: {desc}\n---\nBody {desc}\n"),
            )
            .unwrap();
        };

        // Precedence test: ~/.sourceharness/skills < ~/.agents/skills < ws/.sourceharness/skills < ws/.agents/skills
        write_skill(g_sh.path(), "shared", "from global sh");
        write_skill(g_sh.path(), "global-only", "from global sh only");
        write_skill(g_sh.path(), "blocked", "blocked global");
        write_skill(g_agents.path(), "shared", "from global agents");
        write_skill(g_agents.path(), "agents-global", "from global agents only");

        let ws_sh = ws.path().join(".sourceharness/skills");
        let ws_agents = ws.path().join(".agents/skills");
        write_skill(&ws_sh, "shared", "from ws sh");
        write_skill(&ws_sh, "ws-only", "from ws sh only");
        write_skill(&ws_agents, "shared", "from ws agents");

        // Default inheritance: highest precedence wins.
        let reg = SkillRegistry::load_with_dirs(
            ws.path(),
            Some(g_sh.path()),
            Some(g_agents.path()),
            &SkillFilter::default(),
        );
        assert_eq!(reg.get("shared").unwrap().description, "from ws agents");
        assert_eq!(reg.get("shared").unwrap().source, SkillSource::Workspace);
        assert_eq!(reg.get("agents-global").unwrap().source, SkillSource::Global);
        assert_eq!(reg.get("global-only").unwrap().source, SkillSource::Global);
        assert_eq!(reg.get("ws-only").unwrap().source, SkillSource::Workspace);

        // Global agents overrides global sh when workspace does not define the skill.
        write_skill(g_sh.path(), "global-prio", "from g_sh");
        write_skill(g_agents.path(), "global-prio", "from g_agents");
        let reg2 = SkillRegistry::load_with_dirs(
            ws.path(),
            Some(g_sh.path()),
            Some(g_agents.path()),
            &SkillFilter::default(),
        );
        assert_eq!(reg2.get("global-prio").unwrap().description, "from g_agents");

        // Workspace isolation: inherit_global = false, enable whitelist + disable blacklist + missing enable warning.
        let filter = SkillFilter {
            inherit_global: Some(false),
            enable: vec!["global-only".to_owned(), "nonexistent-skill".to_owned()],
            disable: vec!["blocked".to_owned()],
        };
        let isolated = SkillRegistry::load_with_dirs(
            ws.path(),
            Some(g_sh.path()),
            Some(g_agents.path()),
            &filter,
        );
        assert!(isolated.get("global-only").is_some());
        assert!(isolated.get("ws-only").is_some());
        assert!(isolated.get("shared").is_some());
        assert!(isolated.get("agents-global").is_none());
        assert!(isolated.get("blocked").is_none());
        assert!(
            isolated.warnings().iter().any(|w| w.contains("nonexistent-skill")),
            "expected missing enable warning: {:?}",
            isolated.warnings()
        );

        // Default inherit with disable blacklist.
        let blacklist = SkillFilter {
            inherit_global: None,
            enable: Vec::new(),
            disable: vec!["blocked".to_owned()],
        };
        let filtered = SkillRegistry::load_with_dirs(
            ws.path(),
            Some(g_sh.path()),
            Some(g_agents.path()),
            &blacklist,
        );
        assert!(filtered.get("blocked").is_none());
        assert!(filtered.get("global-only").is_some());
    }

    #[test]
    fn x_cli_bin_warns_only_at_activation_and_never_drifts_revision() {
        let ws = tempfile::tempdir().unwrap();
        let bin_dir = tempfile::tempdir().unwrap();
        let skill_dir = ws.path().join(".sourceharness/skills/office-cli");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: office-cli\ndescription: Run officecli for docx/xlsx.\nmetadata:\n  x-cli-bin: \"my-niche-cli\"\n---\nUse my-niche-cli.\n",
        )
        .unwrap();

        let reg = SkillRegistry::load_with_dirs(ws.path(), None, None, &SkillFilter::default());
        assert_eq!(reg.len(), 1);
        assert!(reg.warnings().is_empty(), "{:?}", reg.warnings());
        let rev_before = reg.revision();

        // Missing on empty PATH -> warning on activation, still loads body cleanly.
        let empty_path = OsStr::new("");
        let out_missing = reg
            .read_skill_with_path_env(&json!({"name": "office-cli"}), 1024 * 1024, Some(empty_path))
            .unwrap();
        assert!(
            out_missing
                .warning
                .as_deref()
                .is_some_and(|w| w.contains("my-niche-cli") && w.contains("PATH")),
            "expected PATH warning, got: {:?}",
            out_missing.warning
        );
        assert!(out_missing.content.contains("Use my-niche-cli."));

        // Present on PATH -> no warning, and revision stays identical.
        let fake_bin = bin_dir.path().join("my-niche-cli");
        fs::write(&fake_bin, "#!/bin/sh\necho ok\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let out_present = reg
            .read_skill_with_path_env(
                &json!({"name": "office-cli"}),
                1024 * 1024,
                Some(bin_dir.path().as_os_str()),
            )
            .unwrap();
        assert!(out_present.warning.is_none(), "{:?}", out_present.warning);
        assert_eq!(reg.revision(), rev_before, "revision must not depend on PATH");
    }

    #[test]
    fn lenient_loading_records_spec_warnings_without_dropping_or_polluting_prompt() {
        let ws = tempfile::tempdir().unwrap();
        let bad_dir = ws.path().join(".sourceharness/skills/actual-folder");
        fs::create_dir_all(&bad_dir).unwrap();
        let long_desc = "x".repeat(MAX_SKILL_DESC_CHARS + 5);
        let long_body = (0..510).map(|i| format!("line {i} padding payload 0123456789abcdefghijklmnopqrstuvwxyz\n")).collect::<String>();
        fs::write(
            bad_dir.join("SKILL.md"),
            format!("---\nname: Bad_Name\ndescription: {long_desc}\n---\n{long_body}"),
        )
        .unwrap();

        let reg = SkillRegistry::load_with_dirs(ws.path(), None, None, &SkillFilter::default());
        // Still loaded leniently.
        assert_eq!(reg.len(), 1);
        assert!(reg.get("Bad_Name").is_some());

        // Warnings cover bad name, parent dir mismatch, description length, line count, and byte size.
        let joined = reg.warnings().join("\n");
        assert!(joined.contains("Agent Skills spec"), "{joined}");
        assert!(joined.contains("parent directory `actual-folder`"), "{joined}");
        assert!(joined.contains("exceeds 1024-char"), "{joined}");
        assert!(joined.contains("exceeds 500-line"), "{joined}");
        assert!(joined.contains("exceeds 24576-byte"), "{joined}");

        // System instructions do not include diagnostic warnings.
        let instructions = reg.format_instructions("Base.");
        assert!(!instructions.contains("exceeds 500-line"), "{instructions}");
        assert!(!instructions.contains("Agent Skills spec"), "{instructions}");
    }

    #[test]
    fn disabled_skill_in_enable_list_is_excluded_without_not_found_warning() {
        let global_dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let skill_dir = global_dir.path().join("alpha");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: alpha\ndescription: Global alpha skill.\n---\nBody.\n",
        )
        .unwrap();

        let filter = SkillFilter {
            inherit_global: Some(false),
            enable: vec!["alpha".to_owned()],
            disable: vec!["alpha".to_owned()],
        };
        let reg = SkillRegistry::load_with_dirs(ws.path(), Some(global_dir.path()), None, &filter);
        assert!(reg.is_empty(), "disable must win over enable");
        assert!(
            reg.warnings().is_empty(),
            "explicitly disabled skill must not emit a missing-skill warning: {:?}",
            reg.warnings()
        );
    }
}

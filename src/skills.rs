//! Automatic discovery and loading of Agent Skills (`SKILL.md`).
//!
//! Skills are discovered from:
//! 1. Global: `~/.sourceharness/skills/<skill-name>/SKILL.md` (or `$SOURCE_HARNESS_HOME/skills/`)
//! 2. Workspace: `<workspace>/.sourceharness/skills/<skill-name>/SKILL.md` (overrides global on name collision)
//!
//! To preserve the append-only static prompt prefix for KV-cache hits (AGENTS.md rule 3),
//! the skill catalog is sorted deterministically by name and appended once to the static
//! instructions; full `SKILL.md` bodies and bundled files are loaded on demand via the
//! `skill` tool.

use crate::budget::truncate_utf8_bytes;
use crate::config::global_config_dir;
use crate::workspace::canonicalize_clean;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

const MAX_CATALOG_DESC_BYTES: usize = 600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillSource {
    Global,
    Workspace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillEntry {
    pub name: String,
    pub description: String,
    pub dir: PathBuf,
    pub skill_file: PathBuf,
    pub source: SkillSource,
}

#[derive(Debug, Clone, Default)]
pub struct SkillRegistry {
    entries: BTreeMap<String, SkillEntry>,
}

impl SkillRegistry {
    /// Discovers skills from `~/.sourceharness/skills` and `<workspace>/.sourceharness/skills`.
    /// Workspace skills override global skills with the same name.
    pub fn load_for_workspace(root: &Path) -> Self {
        Self::load_with_global(root, global_config_dir().as_deref())
    }

    pub fn load_with_global(root: &Path, global_dir: Option<&Path>) -> Self {
        let mut reg = Self::default();
        if let Some(gdir) = global_dir {
            reg.scan_dir(&gdir.join("skills"), SkillSource::Global);
        }
        let ws_skills = root.join(".sourceharness").join("skills");
        let skip_dup = global_dir.is_some_and(|g| same_dir(&g.join("skills"), &ws_skills));
        if !skip_dup {
            reg.scan_dir(&ws_skills, SkillSource::Workspace);
        }
        reg
    }

    fn scan_dir(&mut self, dir: &Path, source: SkillSource) {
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
            let (meta_name, meta_desc) = parse_skill_metadata(&raw, folder_name);
            let name = meta_name.trim().to_owned();
            if name.is_empty() {
                continue;
            }
            let dir_canon = canonicalize_clean(&child).unwrap_or(child);
            let file_canon = canonicalize_clean(&skill_file).unwrap_or(skill_file);
            self.entries.insert(
                name.clone(),
                SkillEntry {
                    name,
                    description: meta_desc,
                    dir: dir_canon,
                    skill_file: file_canon,
                    source,
                },
            );
        }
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

    /// Stable SHA-256 digest of the discovered skill catalog for session profile checks.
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
        let target = match parsed.path.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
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
        })
    }
}

#[derive(Debug, Clone)]
pub struct SkillReadOutput {
    pub skill: String,
    pub skill_dir: String,
    pub relative_path: String,
    pub content: String,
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

/// Extracts `(name, description)` from optional YAML frontmatter (`--- ... ---`),
/// falling back to the directory name and first non-heading body line.
fn parse_skill_metadata(raw: &str, fallback_name: &str) -> (String, String) {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut body = text;

    let lines: Vec<&str> = text.lines().collect();
    if lines.first().is_some_and(|l| l.trim() == "---") {
        if let Some(end_idx) = lines.iter().skip(1).position(|l| l.trim() == "---") {
            let fm_lines = &lines[1..=end_idx];
            let mut i = 0;
            while i < fm_lines.len() {
                let line = fm_lines[i];
                let trimmed = line.trim();
                if trimmed.is_empty() || trimmed.starts_with('#') || line.starts_with([' ', '\t']) {
                    i += 1;
                    continue;
                }
                if let Some((key, rest)) = trimmed.split_once(':') {
                    let key = key.trim();
                    let val_raw = rest.trim();
                    let value = if matches!(val_raw, ">" | "|" | ">-" | "|-") {
                        let mut block = Vec::new();
                        let mut j = i + 1;
                        while j < fm_lines.len() {
                            let next = fm_lines[j];
                            if next.trim().is_empty() || next.starts_with([' ', '\t']) {
                                block.push(next.trim());
                                j += 1;
                            } else {
                                break;
                            }
                        }
                        i = j;
                        block
                            .into_iter()
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join(" ")
                    } else {
                        i += 1;
                        unquote_yaml_scalar(val_raw)
                    };
                    match key {
                        "name" if !value.is_empty() => name = Some(value),
                        "description" if !value.is_empty() => description = Some(value),
                        _ => {}
                    }
                } else {
                    i += 1;
                }
            }
            let body_start = end_idx + 2;
            if body_start < lines.len() {
                let offset = lines[..body_start]
                    .iter()
                    .map(|l| l.len() + 1)
                    .sum::<usize>();
                body = text.get(offset.min(text.len())..).unwrap_or("");
            } else {
                body = "";
            }
        }
    }

    let final_name = name.unwrap_or_else(|| fallback_name.to_owned());
    let final_desc = description.unwrap_or_else(|| {
        body.lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))
            .unwrap_or("")
            .to_owned()
    });
    (final_name, collapse_whitespace(&final_desc))
}

fn unquote_yaml_scalar(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].to_owned()
    } else {
        trimmed.to_owned()
    }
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
}

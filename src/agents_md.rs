//! Global and workspace `AGENTS.md` instruction loader.
//!
//! Precedence (additive, lowest to highest):
//! 1. Global `~/.agents/AGENTS.md` (skipped when `SOURCE_HARNESS_HOME` is explicitly set)
//! 2. Global `~/.sourceharness/AGENTS.md` (or `$SOURCE_HARNESS_HOME/AGENTS.md`)
//! 3. Workspace `<root>/AGENTS.md`
//! 4. Workspace `<root>/.sourceharness/AGENTS.md`
//!
//! Files pointing to the same canonical path (e.g. symlinks) are deduplicated
//! so the same file is never injected twice. Each file is capped at
//! [`MAX_AGENTS_MD_BYTES`] with UTF-8 safe truncation and non-blocking startup
//! warnings.

use crate::budget::truncate_utf8_bytes;
use crate::config::{global_config_dir, user_home_dir};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

/// Maximum UTF-8 bytes kept per `AGENTS.md` file before truncating with a warning.
pub const MAX_AGENTS_MD_BYTES: usize = 32 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentsMdScope {
    Global,
    Workspace,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentsMdEntry {
    pub scope: AgentsMdScope,
    pub label: String,
    pub path: PathBuf,
    pub content: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, Default)]
pub struct AgentsMdBundle {
    entries: Vec<AgentsMdEntry>,
    warnings: Vec<String>,
    rendered_block: String,
    revision: Option<String>,
}

impl AgentsMdBundle {
    /// Discovers and loads global and workspace `AGENTS.md` files for `root`.
    /// When `inherit_global` is `false`, only workspace files are loaded.
    pub fn load_for_workspace(root: &Path, inherit_global: bool) -> Self {
        let custom_home = std::env::var_os("SOURCE_HARNESS_HOME")
            .filter(|v| !v.is_empty())
            .is_some();
        let global_agents = if inherit_global && !custom_home {
            user_home_dir().map(|h| h.join(".agents").join("AGENTS.md"))
        } else {
            None
        };
        let global_sh = if inherit_global {
            global_config_dir().map(|d| d.join("AGENTS.md"))
        } else {
            None
        };
        Self::load_with_paths(
            root,
            global_agents.as_deref(),
            global_sh.as_deref(),
            inherit_global,
        )
    }

    /// Explicit-path loader used by both production discovery and deterministic tests.
    pub fn load_with_paths(
        root: &Path,
        global_agents_md: Option<&Path>,
        global_sh_md: Option<&Path>,
        inherit_global: bool,
    ) -> Self {
        let mut candidates: Vec<(AgentsMdScope, &'static str, PathBuf)> = Vec::new();
        if inherit_global {
            if let Some(p) = global_agents_md {
                candidates.push((
                    AgentsMdScope::Global,
                    "Global Instructions (~/.agents/AGENTS.md)",
                    p.to_path_buf(),
                ));
            }
            if let Some(p) = global_sh_md {
                candidates.push((
                    AgentsMdScope::Global,
                    "Global Instructions (~/.sourceharness/AGENTS.md)",
                    p.to_path_buf(),
                ));
            }
        }
        candidates.push((
            AgentsMdScope::Workspace,
            "Workspace Instructions (AGENTS.md)",
            root.join("AGENTS.md"),
        ));
        candidates.push((
            AgentsMdScope::Workspace,
            "Workspace Instructions (.sourceharness/AGENTS.md)",
            root.join(".sourceharness").join("AGENTS.md"),
        ));

        let mut seen_paths: Vec<PathBuf> = Vec::new();
        let mut entries = Vec::new();
        let mut warnings = Vec::new();

        for (scope, label, path) in candidates {
            let Some(canonical) = existing_file_or_warn(&path, &mut warnings) else {
                continue;
            };
            if seen_paths.iter().any(|prev| prev == &canonical) {
                continue;
            }
            seen_paths.push(canonical);

            let raw = match fs::read_to_string(&path) {
                Ok(text) => text,
                Err(err) => {
                    warnings.push(format!(
                        "Failed to read `{}` ({err}); skipping.",
                        path.display()
                    ));
                    continue;
                }
            };

            let normalized = raw.replace("\r\n", "\n");
            let trimmed = normalized.trim();
            if trimmed.is_empty() {
                continue;
            }

            let (content, truncated) = if trimmed.len() > MAX_AGENTS_MD_BYTES {
                let (prefix, _) = truncate_utf8_bytes(trimmed, MAX_AGENTS_MD_BYTES);
                warnings.push(format!(
                    "`{}` is {} bytes (exceeds {} byte cap); truncated for system instructions.",
                    path.display(),
                    trimmed.len(),
                    MAX_AGENTS_MD_BYTES
                ));
                (
                    format!("{}\n\n[truncated at {} KiB]", prefix.trim_end(), MAX_AGENTS_MD_BYTES / 1024),
                    true,
                )
            } else {
                (trimmed.to_owned(), false)
            };

            entries.push(AgentsMdEntry {
                scope,
                label: label.to_owned(),
                path,
                content,
                truncated,
            });
        }

        let rendered_block = render_entries(&entries);
        let revision = (!rendered_block.is_empty()).then(|| sha256_hex(rendered_block.as_bytes()));

        Self {
            entries,
            warnings,
            rendered_block,
            revision,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> &[AgentsMdEntry] {
        &self.entries
    }

    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// SHA-256 hex digest of the rendered `AGENTS.md` instruction block when non-empty.
    pub fn revision(&self) -> Option<&str> {
        self.revision.as_deref()
    }

    /// Appends loaded `AGENTS.md` sections to `base`, returning `base` unchanged
    /// when no `AGENTS.md` instructions are loaded.
    pub fn format_instructions(&self, base: &str) -> String {
        if self.rendered_block.is_empty() {
            return base.to_owned();
        }
        format!("{base}{}", self.rendered_block)
    }
}

fn existing_file_or_warn(path: &Path, warnings: &mut Vec<String>) -> Option<PathBuf> {
    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(err) => {
            if err.kind() == std::io::ErrorKind::NotFound {
                // Distinguish a broken symlink from a genuinely absent path.
                if fs::symlink_metadata(path).is_ok() {
                    warnings.push(format!(
                        "`{}` is a broken symlink; skipping.",
                        path.display()
                    ));
                }
            } else {
                warnings.push(format!(
                    "Unable to inspect `{}` ({err}); skipping.",
                    path.display()
                ));
            }
            return None;
        }
    };
    if !meta.is_file() {
        return None;
    }
    Some(fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()))
}

fn render_entries(entries: &[AgentsMdEntry]) -> String {
    if entries.is_empty() {
        return String::new();
    }
    let has_global = entries.iter().any(|e| e.scope == AgentsMdScope::Global);
    let has_workspace = entries.iter().any(|e| e.scope == AgentsMdScope::Workspace);
    let mut out = String::new();
    if has_global && has_workspace {
        out.push_str(
            "\n\nFollow the project and global AGENTS.md instructions below (workspace instructions take precedence over global instructions when they conflict).",
        );
    }
    for entry in entries {
        out.push_str("\n\n## ");
        out.push_str(&entry.label);
        out.push('\n');
        out.push_str(&entry.content);
    }
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loads_global_and_workspace_agents_md_in_precedence_order() {
        let global_agents = tempfile::tempdir().unwrap();
        let global_sh = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();

        let ga_file = global_agents.path().join("AGENTS.md");
        let gs_file = global_sh.path().join("AGENTS.md");
        let ws_file = ws.path().join("AGENTS.md");
        let ws_local = ws.path().join(".sourceharness/AGENTS.md");
        fs::create_dir_all(ws_local.parent().unwrap()).unwrap();

        fs::write(&ga_file, "Global agents rule.\r\n").unwrap();
        fs::write(&gs_file, "Global sourceharness rule.\n").unwrap();
        fs::write(&ws_file, "Workspace root rule.\n").unwrap();
        fs::write(&ws_local, "Workspace local rule.\n").unwrap();

        let bundle = AgentsMdBundle::load_with_paths(
            ws.path(),
            Some(&ga_file),
            Some(&gs_file),
            true,
        );
        assert!(bundle.warnings().is_empty(), "{:?}", bundle.warnings());
        assert_eq!(bundle.entries().len(), 4);
        assert!(bundle.revision().is_some());

        let formatted = bundle.format_instructions("Base.");
        let pos_ga = formatted.find("Global agents rule.").unwrap();
        let pos_gs = formatted.find("Global sourceharness rule.").unwrap();
        let pos_ws = formatted.find("Workspace root rule.").unwrap();
        let pos_wl = formatted.find("Workspace local rule.").unwrap();
        assert!(pos_ga < pos_gs && pos_gs < pos_ws && pos_ws < pos_wl, "{formatted}");
        assert!(
            formatted.contains("workspace instructions take precedence over global instructions"),
            "{formatted}"
        );
        assert!(!formatted.contains("\r\n"), "CRLF should be normalized");
    }

    #[test]
    fn respects_inherit_global_false_and_skips_empty_files() {
        let global_sh = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();

        let gs_file = global_sh.path().join("AGENTS.md");
        let ws_file = ws.path().join("AGENTS.md");
        fs::write(&gs_file, "Global rule.\n").unwrap();
        fs::write(&ws_file, "   \n\t\n").unwrap();

        let isolated = AgentsMdBundle::load_with_paths(ws.path(), None, Some(&gs_file), false);
        assert!(isolated.is_empty());
        assert_eq!(isolated.revision(), None);
        assert_eq!(isolated.format_instructions("Base."), "Base.");

        fs::write(&ws_file, "Workspace only.\n").unwrap();
        let ws_only = AgentsMdBundle::load_with_paths(ws.path(), None, Some(&gs_file), false);
        assert_eq!(ws_only.entries().len(), 1);
        let rendered = ws_only.format_instructions("Base.");
        assert!(rendered.contains("Workspace only."));
        assert!(!rendered.contains("Global rule."));
    }

    #[test]
    fn deduplicates_identical_or_symlinked_paths() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("AGENTS.md");
        fs::write(&file, "Shared rule.\n").unwrap();

        #[cfg(unix)]
        let linked = {
            let link_dir = tempfile::tempdir().unwrap();
            let link_path = link_dir.path().join("AGENTS.md");
            std::os::unix::fs::symlink(&file, &link_path).unwrap();
            (link_dir, link_path)
        };
        #[cfg(unix)]
        let global_ref = linked.1.as_path();
        #[cfg(not(unix))]
        let global_ref = file.as_path();

        let bundle = AgentsMdBundle::load_with_paths(dir.path(), Some(global_ref), Some(&file), true);
        assert_eq!(bundle.entries().len(), 1, "{:?}", bundle.entries());
        let formatted = bundle.format_instructions("Base.");
        assert_eq!(formatted.matches("Shared rule.").count(), 1, "{formatted}");
    }

    #[test]
    fn truncates_oversized_agents_md_on_utf8_boundary_with_warning() {
        let ws = tempfile::tempdir().unwrap();
        let ws_file = ws.path().join("AGENTS.md");
        let big = "中".repeat(MAX_AGENTS_MD_BYTES / 3 + 50);
        fs::write(&ws_file, &big).unwrap();

        let bundle = AgentsMdBundle::load_with_paths(ws.path(), None, None, false);
        assert_eq!(bundle.entries().len(), 1);
        assert!(bundle.entries()[0].truncated);
        assert!(bundle.entries()[0].content.contains("[truncated at 32 KiB]"));
        assert_eq!(bundle.warnings().len(), 1);
        assert!(bundle.warnings()[0].contains("exceeds"), "{:?}", bundle.warnings());
    }

    #[test]
    fn warns_and_skips_invalid_utf8_agents_md() {
        let ws = tempfile::tempdir().unwrap();
        let ws_file = ws.path().join("AGENTS.md");
        fs::write(&ws_file, [0xFF, 0xFE, 0x00, 0x01]).unwrap();

        let bundle = AgentsMdBundle::load_with_paths(ws.path(), None, None, false);
        assert!(bundle.is_empty());
        assert_eq!(bundle.warnings().len(), 1);
        assert!(bundle.warnings()[0].contains("Failed to read"), "{:?}", bundle.warnings());
    }
}

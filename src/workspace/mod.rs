use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Strips Windows' `\\?\` extended-length verbatim prefix from normal drive
/// paths shorter than `MAX_PATH` so canonical paths stay human-readable and
/// compatible with native tools, while preserving UNC and long paths intact.
pub fn strip_verbatim_prefix(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(s) = path.to_str() {
            if let Some(rest) = s.strip_prefix(r"\\?\") {
                let b = rest.as_bytes();
                if b.len() >= 3
                    && b[0].is_ascii_alphabetic()
                    && b[1] == b':'
                    && b[2] == b'\\'
                    && rest.len() < 260
                {
                    return PathBuf::from(rest);
                }
            }
        }
    }
    path
}

/// Canonicalizes a path and strips the Windows `\\?\` verbatim prefix when safe.
/// All workspace containment and path equality checks share this helper so
/// canonical paths compare identically across the codebase.
pub fn canonicalize_clean(path: &Path) -> io::Result<PathBuf> {
    fs::canonicalize(path).map(strip_verbatim_prefix)
}

#[derive(Debug, Clone)]
pub struct WorkspaceConfig {
    pub root: PathBuf,
    pub max_file_bytes: usize,
    pub max_list_entries: usize,
}

impl WorkspaceConfig {
    pub fn with_root(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into(), max_file_bytes: 32 * 1024 * 1024, max_list_entries: 100_000 }
    }
}

#[derive(Debug, Clone)]
pub struct WorkspaceContext {
    root: PathBuf,
    config: WorkspaceConfig,
    snapshots_disabled: Arc<AtomicBool>,
    checkpoint_notice: Arc<Mutex<Option<String>>>,
    notice_reported: Arc<AtomicBool>,
}

impl WorkspaceContext {
    pub fn new(config: WorkspaceConfig) -> Result<Self, String> {
        let canon = canonicalize_clean(&config.root)
            .map_err(|e| format!("Failed to canonicalize workspace root `{}`: {e}", config.root.display()))?;
        if !canon.is_dir() {
            return Err(format!("Workspace root `{}` is not a directory", canon.display()));
        }
        Ok(Self {
            root: canon,
            config,
            snapshots_disabled: Arc::new(AtomicBool::new(false)),
            checkpoint_notice: Arc::new(Mutex::new(None)),
            notice_reported: Arc::new(AtomicBool::new(false)),
        })
    }
    pub fn root(&self) -> &Path { &self.root }
    pub fn config(&self) -> &WorkspaceConfig { &self.config }
    /// True once a best-effort snapshot hit `max_list_entries`; every later
    /// snapshot is skipped instead of re-walking the tree.
    pub fn snapshots_disabled(&self) -> bool { self.snapshots_disabled.load(Ordering::Relaxed) }
    pub fn disable_snapshots(&self) { self.snapshots_disabled.store(true, Ordering::Relaxed); }
    /// Why this workspace runs without rollback checkpoints. Sticky, so every
    /// later run can record the same reason in its `user` event.
    pub fn checkpoint_notice(&self) -> Option<String> {
        self.checkpoint_notice.lock().ok().and_then(|notice| notice.clone())
    }
    pub fn set_checkpoint_notice(&self, notice: impl Into<String>) {
        if let Ok(mut slot) = self.checkpoint_notice.lock() {
            if slot.is_none() { *slot = Some(notice.into()); }
        }
    }
    /// The notice for the session's first report only: the user reads one line
    /// per session instead of one per turn.
    pub fn take_checkpoint_notice(&self) -> Option<String> {
        if self.notice_reported.swap(true, Ordering::Relaxed) { return None; }
        self.checkpoint_notice()
    }
    pub fn relative_display(&self, canon: &Path) -> String {
        match canon.strip_prefix(&self.root) {
            Ok(rel) if rel.as_os_str().is_empty() => ".".to_owned(),
            Ok(rel) => normalize_slashes(rel),
            Err(_) => normalize_slashes(canon),
        }
    }
}

fn normalize_slashes(path: &Path) -> String {
    let parts: Vec<String> = path.components().filter_map(|c| match c {
        Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
        _ => None,
    }).collect();
    if parts.is_empty() { ".".to_owned() } else { parts.join("/") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canonicalize_clean_omits_windows_verbatim_prefix() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(dir.path())).unwrap();
        // Asserted on every platform, not just `#[cfg(windows)]`: on unix the prefix
        // never appears, so keeping it unconditional costs nothing and stops the
        // binding from being dead code there.
        let root_str = ctx.root().to_string_lossy();
        assert!(
            !root_str.starts_with(r"\\?\"),
            "unexpected verbatim prefix: {root_str}"
        );
        assert_eq!(ctx.root(), canonicalize_clean(dir.path()).unwrap().as_path());
    }
}

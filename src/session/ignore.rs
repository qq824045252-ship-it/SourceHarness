//! Root `.gitignore` support for workspace capture (snapshots, workers, merges).
//!
//! Model-facing tools keep reading every path that is not reserved; only capture
//! skips what the repository's own ignore file excludes, so a build tree that is
//! not in the built-in reserved list does not enter every snapshot. Only the
//! workspace-root `.gitignore` is read: nested ignore files are not consulted.

use regex::Regex;

pub(super) struct Ignore {
    rules: Vec<Rule>,
}

struct Rule {
    regex: Regex,
    negated: bool,
    directory_only: bool,
}

/// Directories that edit/write must never modify (`.git` and `.sourceharness` session store).
pub(super) const RESERVED_DIRS: &[&str] = &[
    ".git", ".sourceharness",
];

/// Heavy build/dependency/output directories used by the exec recursive-scan
/// guard and snapshot/traversal ignore lists.
pub(super) const HEAVY_BUILD_DIRS: &[&str] = &[
    "out", "release", "vendor", "artifacts", "target", "node_modules",
    "dist", "build", ".venv", "venv", ".next", ".cache", ".turbo",
];

/// Cache/IDE directories ignored during capture traversal but never treated as
/// heavy build directories by the exec scan guard.
pub(super) const CAPTURE_EXTRA_IGNORED: &[&str] = &[
    "__pycache__", ".pytest_cache", ".mypy_cache", "coverage", ".idea",
];

pub(super) fn is_reserved_name(part: &str) -> bool {
    RESERVED_DIRS.iter().any(|reserved| part.eq_ignore_ascii_case(reserved))
        || part.starts_with(".sourceharness-write-")
}

pub(super) fn is_heavy_build_dir(part: &str) -> bool {
    HEAVY_BUILD_DIRS.iter().any(|heavy| part.eq_ignore_ascii_case(heavy))
}

pub(super) fn is_builtin_ignored(part: &str) -> bool {
    is_reserved_name(part)
        || is_heavy_build_dir(part)
        || CAPTURE_EXTRA_IGNORED.iter().any(|extra| part.eq_ignore_ascii_case(extra))
}

/// Office applications drop transient lock files beside a document they hold
/// open: Excel/WPS use `~$<name>`, LibreOffice uses `.~lock.<name>#`. They carry
/// a live process handle instead of user content, so they must never enter a
/// capture (change tracking, checkpoints, merges).
fn is_transient_office_lock(relative: &str) -> bool {
    let name = relative.rsplit('/').next().unwrap_or(relative);
    name.starts_with("~$")
        || (name.starts_with(".~lock.") && name.ends_with('#'))
}

impl Ignore {
    pub(super) fn read(root: &std::path::Path) -> Self {
        let mut rules = Vec::new();
        let text = std::fs::read_to_string(root.join(".gitignore")).unwrap_or_default();
        for line in text.lines() {
            if let Some(rule) = Rule::parse(line) { rules.push(rule); }
        }
        Self { rules }
    }

    /// True when the relative path is excluded from capture.
    pub(super) fn ignored(&self, relative: &str, directory: bool) -> bool {
        if relative.split('/').any(is_builtin_ignored) {
            return true;
        }
        if !directory && is_transient_office_lock(relative) {
            return true;
        }
        self.ignored_by_gitignore(relative, directory)
    }

    /// True when `.gitignore` rules alone exclude this path (excluding built-ins).
    pub(super) fn ignored_by_gitignore(&self, relative: &str, directory: bool) -> bool {
        let mut ignored = false;
        for rule in &self.rules {
            if rule.matches(relative, directory) { ignored = !rule.negated; }
        }
        ignored
    }
}

impl Rule {
    fn parse(line: &str) -> Option<Self> {
        let line = line.trim_end();
        if line.is_empty() || line.starts_with('#') { return None; }
        let (negated, line) = match line.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, line),
        };
        let (anchored, line) = match line.strip_prefix('/') {
            Some(rest) => (true, rest),
            None => (false, line),
        };
        let (directory_only, line) = match line.strip_suffix('/') {
            Some(rest) => (true, rest),
            None => (false, line),
        };
        if line.is_empty() { return None; }
        let slashed = line.contains('/');
        let body = translate(line);
        let pattern = if anchored || slashed { format!("^{body}$") } else { format!("^(?:.*/)?{body}$") };
        let regex = Regex::new(&pattern).ok()?;
        Some(Self { regex, negated, directory_only })
    }

    fn matches(&self, relative: &str, directory: bool) -> bool {
        let parts: Vec<&str> = relative.split('/').collect();
        let mut end = 0;
        for (index, part) in parts.iter().enumerate() {
            end += part.len() + 1;
            let prefix = &relative[..end - 1];
            let directory_here = index + 1 < parts.len() || directory;
            if self.directory_only && !directory_here { continue; }
            // A rule that matches a directory also covers everything below it.
            if self.regex.is_match(prefix) { return true; }
        }
        false
    }
}

fn translate(pattern: &str) -> String {
    let bytes: Vec<char> = pattern.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        match c {
            '*' if bytes.get(i + 1) == Some(&'*') => {
                let slash = bytes.get(i + 2) == Some(&'/');
                if slash { out.push_str("(?:.*/)?"); i += 3; } else { out.push_str(".*"); i += 2; }
            }
            '*' => { out.push_str("[^/]*"); i += 1; }
            '?' => { out.push_str("[^/]"); i += 1; }
            other => { push_escaped(&mut out, other); i += 1; }
        }
    }
    out
}

fn push_escaped(out: &mut String, c: char) {
    if "\\.+()[]{}|^$".contains(c) { out.push('\\'); }
    out.push(c);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ignore(text: &str) -> Ignore {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join(".gitignore"), text).unwrap();
        Ignore::read(temp.path())
    }

    #[test]
    fn patterns_follow_the_common_gitignore_shapes() {
        let rules = ignore("# comment\n\n*.log\n/tmp\ndocs/build/\n!keep.log\n**/generated/*.rs\n");
        assert!(rules.ignored("a.log", false));
        assert!(rules.ignored("nested/dir/b.log", false));
        assert!(!rules.ignored("keep.log", false));
        assert!(rules.ignored("tmp", true));
        assert!(rules.ignored("tmp/x", false));
        assert!(!rules.ignored("src/tmp", true));
        assert!(rules.ignored("docs/build", true));
        assert!(rules.ignored("docs/build/out.js", false));
        assert!(rules.ignored("crates/a/generated/model.rs", false));
        assert!(!rules.ignored("crates/a/generated/readme.md", false));
        assert!(rules.ignored("target", true));
        assert!(rules.ignored("TARGET", true));
    }

    #[test]
    fn builtin_dir_groups_keep_their_semantic_layers() {
        assert!(is_reserved_name(".git"));
        assert!(is_reserved_name(".sourceharness-write-probe"));
        assert!(!is_reserved_name("build"));
        assert!(!is_reserved_name(".env.local"));
        assert!(!is_reserved_name(".env"));
        assert!(!is_reserved_name("target"));
        assert!(is_reserved_name(".sourceharness"));
        assert!(!is_reserved_name("dist"));
        assert!(is_heavy_build_dir("build"));
        assert!(is_heavy_build_dir("ARTIFACTS"));
        assert!(!is_heavy_build_dir(".git"));
        assert!(!is_heavy_build_dir("__pycache__"));
        assert!(is_builtin_ignored("__pycache__"));
        assert!(is_builtin_ignored(".git"));
        assert!(is_builtin_ignored("out"));
        assert!(!is_builtin_ignored("src"));
    }

    #[test]
    fn missing_ignore_file_keeps_built_in_reserved_directories_only() {
        let temp = tempfile::tempdir().unwrap();
        let rules = Ignore::read(temp.path());
        assert!(rules.ignored("target/debug/x", false));
        assert!(rules.ignored("node_modules/pkg/index.js", false));
        assert!(!rules.ignored("src/main.rs", false));
    }

    #[test]
    fn ignores_office_lock_files_without_blocking_normal_office_docs() {
        let rules = ignore("");
        assert!(rules.ignored("~$CA-14302采样分析汇总表.xlsx", false));
        assert!(rules.ignored("sub/~$report.docx", false));
        assert!(rules.ignored(".~lock.sheet.xlsx#", false));
        assert!(!rules.ignored("CA-14302采样分析汇总表.xlsx", false));
        assert!(!rules.ignored("sub/report.docx", false));
        // A directory that happens to be named like a lock file is still a
        // directory the walker must descend into (its contents are filtered).
        assert!(!rules.ignored("~$dir", true));
    }
}

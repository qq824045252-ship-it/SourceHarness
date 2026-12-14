use super::journal::{atomic_write_durable, persist_temp_file, remove_file_retry, revision, Journal};
use super::output;
use crate::budget::{json_byte_len, MAX_RESPONSE_BYTES};
use crate::workspace::WorkspaceContext;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

type InputRevisions = BTreeMap<PathBuf, String>;

/// Content-addressed snapshot blobs are for diff/rollback of source files.
/// Retaining a multi-hundred-MB executable buys nothing: it cannot be shown to
/// the model and rollback rarely needs it. Larger files still get a stable
/// metadata hash so change detection works, but their bytes stay on disk once.
pub(super) const MAX_RETAINED_SNAPSHOT_BYTES: u64 = 8 * 1024 * 1024;

pub(super) fn metadata_revision(name: &str, meta: &fs::Metadata) -> String {
    let mtime_ns = meta.modified().ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    revision(format!("{name}\0{}\0{mtime_ns}", meta.len()).as_bytes())
}

pub(super) fn current_manifest_hash(name: &str, path: &Path, meta: &fs::Metadata) -> Result<String, String> {
    if meta.len() > MAX_RETAINED_SNAPSHOT_BYTES {
        Ok(metadata_revision(name, meta))
    } else {
        Ok(revision(&fs::read(path).map_err(|e| e.to_string())?))
    }
}

fn copy_large_file_durable(src: &Path, dest: &Path, perms: fs::Permissions) -> Result<(), String> {
    let parent = dest.parent().ok_or("Missing snapshot parent")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    let mut reader = fs::File::open(src).map_err(|e| e.to_string())?;
    std::io::copy(&mut reader, temp.as_file_mut()).map_err(|e| e.to_string())?;
    temp.as_file().set_permissions(perms).map_err(|e| e.to_string())?;
    temp.as_file().sync_all().map_err(|e| e.to_string())?;
    persist_temp_file(temp, dest, false).map_err(|e| e.error.to_string())?;
    Ok(())
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Commands(pub BTreeMap<String, Validation>);

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Validation {
    pub program: PathBuf,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub artifacts: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    pub timeout_seconds: Option<u64>,
}

impl Validation {
    fn input_revisions(&self) -> Result<Option<InputRevisions>, String> {
        if self.inputs.is_empty() { return Ok(None); }
        self.inputs.iter().map(|path| {
            if !path.is_absolute() || !path.is_file() {
                return Err(format!("Validation input must be a readable absolute file: {}", path.display()));
            }
            let bytes = fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
            Ok((path.clone(), revision(&bytes)))
        }).collect::<Result<InputRevisions, String>>().map(Some)
    }
}

impl Commands {
    pub fn from_compact_file(path: &Path, workspace: &Path) -> Result<Self, String> {
        let path = crate::workspace::canonicalize_clean(path).map_err(|e| e.to_string())?;
        let workspace = crate::workspace::canonicalize_clean(workspace).map_err(|e| e.to_string())?;
        if path.starts_with(workspace) { return Err("Place the checks file outside the workspace.".to_owned()); }
        Self::from_file(&path)
    }

    pub fn from_file(path: &Path) -> Result<Self, String> {
        let commands: Self = serde_json::from_str(&fs::read_to_string(path).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
        for (name, cmd) in &commands.0 {
            if !cmd.program.is_absolute() || !cmd.program.is_file() {
                return Err(format!("{name} requires an absolute path to a validation executable"));
            }
            if cmd.artifacts.iter().any(|p| p.as_os_str().is_empty() || p.components().any(|c| !matches!(c, Component::Normal(_) | Component::CurDir))) {
                return Err(format!("{name} artifact paths must stay inside the workspace"));
            }
            if cmd.inputs.iter().any(|p| !p.is_absolute()) { return Err(format!("{name} inputs must be absolute file paths")); }
            for (key, value) in &cmd.env {
                if key.is_empty() || key.contains(['=', '\0']) || key.eq_ignore_ascii_case("OPENAI_API_KEY") {
                    return Err(format!("{name} env keys must be non-empty names, not OPENAI_API_KEY"));
                }
                if value.contains('\0') { return Err(format!("{name} env values must not contain NUL bytes")); }
            }
            if !matches!(cmd.timeout_seconds.unwrap_or(180), 1..=1800) { return Err(format!("{name} timeout_seconds must be in 1..=1800")); }
        }
        Ok(commands)
    }

    pub(super) fn check_exec_boundary(&self, workspace: &Path) -> Result<(), String> {
        for (check, cmd) in &self.0 {
            if crate::workspace::canonicalize_clean(&cmd.program).map_err(|e| e.to_string())?.starts_with(workspace) {
                return Err(format!("Validation program for {check} must be outside the workspace."));
            }
            let arg_files = cmd.args.iter().map(Path::new).filter(|p| p.is_absolute() && p.is_file());
            for input in cmd.inputs.iter().map(PathBuf::as_path).chain(arg_files) {
                if crate::workspace::canonicalize_clean(input).map_err(|e| e.to_string())?.starts_with(workspace) {
                    return Err(format!("Validation input for {check} must be outside the workspace."));
                }
            }
        }
        Ok(())
    }

    pub(crate) fn program_revision(&self, check: &str) -> Option<String> {
        fs::read(&self.0.get(check)?.program).ok().map(|b| revision(&b))
    }

    pub(crate) fn program_revisions(&self) -> BTreeMap<&str, Option<String>> {
        self.0.keys().map(|k| (k.as_str(), self.program_revision(k))).collect()
    }

    pub(crate) fn input_revision_profile(&self) -> BTreeMap<&str, Option<InputRevisions>> {
        self.0.iter().filter(|(_, c)| !c.inputs.is_empty()).map(|(k, c)| (k.as_str(), c.input_revisions().ok().flatten())).collect()
    }
}

enum ManifestError {
    /// The workspace has more files than `max_list_entries`. Callers that only
    /// need a best-effort checkpoint can degrade instead of failing the turn.
    ExceedsFileLimit { limit: usize, root: PathBuf },
    /// A best-effort checkpoint ran out of its time budget: the tree is too
    /// large to walk and hash before a run starts. Degrades like an oversized
    /// workspace instead of stalling the first model call for minutes.
    BudgetExceeded { entries: usize, root: PathBuf, seconds: u64 },
    Other(String),
}

impl ManifestError {
    fn into_message(self) -> String {
        match self {
            Self::ExceedsFileLimit { limit, root } => format!(
                "Workspace exceeds validation manifest file limit ({limit} files in `{}`; open a project directory or raise `max_list_entries` in `.sourceharness/config.json`)",
                root.display()
            ),
            Self::BudgetExceeded { entries, root, seconds } => format!(
                "Workspace checkpoint did not finish within {seconds}s ({entries} entries so far in `{}`); it is too large to snapshot before each run",
                root.display(),
            ),
            Self::Other(error) => error,
        }
    }
}

impl From<String> for ManifestError {
    fn from(error: String) -> Self {
        Self::Other(error)
    }
}

impl From<&str> for ManifestError {
    fn from(error: &str) -> Self {
        Self::Other(error.to_owned())
    }
}

/// One path's last checkpointed stat: enough to trust `hash` without reading
/// the file again.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct CachedStat {
    len: u64,
    modified_ns: u64,
    hash: String,
    /// The bytes were stored, so rollback can serve this hash.
    retained: bool,
}

/// Persisted `len + mtime → hash` from the last checkpoint, so a checkpoint
/// re-reads only files that changed since. This is git's index rule: a stat
/// match is trusted only while the recorded mtime is older than
/// `RACY_WINDOW_NS`, because a rewrite inside the same filesystem timestamp
/// tick keeps both stamps identical and must still be read.
///
/// Nothing here is authoritative: a miss just costs a read, a wrong hit would
/// report stale content, so the rules above are deliberately conservative.
pub(super) struct StatCache {
    path: PathBuf,
    previous: BTreeMap<String, CachedStat>,
    current: BTreeMap<String, CachedStat>,
    persist: bool,
}

impl StatCache {
    fn load(root: &Path, persist: bool) -> Self {
        let path = root.join(".sourceharness/stat-cache.json");
        let previous = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_default(),
            Err(_) => BTreeMap::new(),
        };
        Self { path, previous, current: BTreeMap::new(), persist }
    }

    /// A hit is carried into `current` too: the commit that follows replaces
    /// the map, so an entry left behind would be dropped and re-read next time.
    fn lookup(&mut self, name: &str, meta: &fs::Metadata, retain: bool, journal: &Journal) -> Option<String> {
        let entry = self.previous.get(name)?.clone();
        let (len, modified_ns) = stat_stamp(meta)?;
        if entry.len != len || entry.modified_ns != modified_ns { return None; }
        // Too fresh to judge by stat alone.
        if now_ns().saturating_sub(modified_ns) < RACY_WINDOW_NS { return None; }
        // A retained checkpoint may only reuse a hash whose bytes are still here.
        if retain && (!entry.retained || !journal.retains(&entry.hash)) { return None; }
        let hash = entry.hash.clone();
        self.current.insert(name.to_owned(), entry);
        Some(hash)
    }

    fn record(&mut self, name: &str, meta: &fs::Metadata, hash: &str, retained: bool) {
        let Some((len, modified_ns)) = stat_stamp(meta) else { return };
        self.current.insert(name.to_owned(), CachedStat { len, modified_ns, hash: hash.to_owned(), retained });
    }

    /// Replace the persisted map with this manifest's entries (dropping files
    /// that no longer exist) when anything actually changed.
    fn commit(&mut self) {
        if !self.persist || self.current == self.previous { return; }
        let Ok(bytes) = serde_json::to_vec(&self.current) else { return };
        if let Some(parent) = self.path.parent() {
            // Best effort: a cache that cannot be written only costs re-reads.
            let _ = fs::create_dir_all(parent);
        }
        if atomic_write_durable(&self.path, &bytes).is_ok() {
            self.previous = std::mem::take(&mut self.current);
        }
    }
}

fn stat_stamp(meta: &fs::Metadata) -> Option<(u64, u64)> {
    let modified_ns = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?.as_nanos() as u64;
    Some((meta.len(), modified_ns))
}

/// A checkpoint records what it can: one entry whose bytes cannot be read (an
/// AV-locked or permission-denied file) must never abort a run. Its metadata
/// still pins the revision, so change detection keeps working, and the
/// rollback path already reports entries whose bytes were not retained.
fn checkpoint_file_revision(
    name: &str, path: &Path, meta: &fs::Metadata, journal: &Journal, retain: bool,
    cache: &mut StatCache, skipped: &mut Vec<String>,
) -> Result<String, String> {
    if meta.len() > MAX_RETAINED_SNAPSHOT_BYTES { return Ok(metadata_revision(name, meta)); }
    if let Some(hash) = cache.lookup(name, meta, retain, journal) { return Ok(hash); }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) => {
            skipped.push(format!("{name} ({err})"));
            return Ok(metadata_revision(name, meta));
        }
    };
    let hash = if retain { journal.put(&bytes).map_err(|e| format!("{name}: {e}"))? } else { revision(&bytes) };
    cache.record(name, meta, &hash, retain);
    Ok(hash)
}

/// One line, never fatal: skipped entries are named so a workspace that hides
/// files from its own checkpoints says so instead of failing the run.
fn report_skipped(skipped: &[String]) {
    if skipped.is_empty() { return; }
    let shown: Vec<&str> = skipped.iter().take(3).map(String::as_str).collect();
    eprintln!(
        "source_harness: workspace checkpoint skipped {} entr{} it cannot include ({}); they stay outside this checkpoint",
        skipped.len(),
        if skipped.len() == 1 { "y" } else { "ies" },
        shown.join(", ")
    );
}

/// One walked path, classified for a checkpoint. Entries the checkpoint cannot
/// include come back with the reason instead of aborting the whole manifest.
enum CheckpointEntry {
    Include { name: String, meta: fs::Metadata },
    Skip(String),
}

fn classify_entry(
    ctx: &WorkspaceContext, path: &Path, verified_dirs: &mut std::collections::HashSet<PathBuf>,
) -> Result<CheckpointEntry, ManifestError> {
    // Entries the checkpoint cannot include are skipped with their name and
    // reason. Skipping must never be silent, and it must never abort a run: a
    // checkout of a repository containing a file named `NUL` used to end every
    // run in that workspace with a bare `os error 1`.
    let Ok(rel) = path.strip_prefix(ctx.root()) else {
        return Ok(CheckpointEntry::Skip(format!("{} (outside the workspace root)", path.display())));
    };
    // A parent that resolves somewhere else means the tree changed while it was
    // walked (a symlink swap). That is structural, so it still fails.
    if let Some(parent) = path.parent() {
        if !verified_dirs.contains(parent) {
            if crate::workspace::canonicalize_clean(parent).map_err(|e| format!("{}: {e}", parent.display()))? != parent {
                return Err("Workspace snapshot path changed or is unavailable".to_owned().into());
            }
            verified_dirs.insert(parent.to_path_buf());
        }
    }
    let Some(name) = rel.to_str().map(|name| name.replace(std::path::MAIN_SEPARATOR, "/")) else {
        return Ok(CheckpointEntry::Skip(format!("{} (path is not valid Unicode)", path.display())));
    };
    if !super::tools::permitted(rel) {
        return Ok(CheckpointEntry::Skip(format!("{name} (not a permitted workspace path)")));
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => Ok(CheckpointEntry::Include { name, meta }),
        Ok(_) => Ok(CheckpointEntry::Skip(format!("{name} (not a regular file)"))),
        Err(err) => Ok(CheckpointEntry::Skip(format!("{name} ({err})"))),
    }
}

/// Both phases of a best-effort checkpoint are bounded, for two different
/// reasons: a tree that cannot even be *listed* in `walk` is not a source
/// workspace, while the first checkpoint of a large repository has to read
/// every file before the stat cache can make the next one cheap.
#[derive(Clone, Copy)]
struct CheckpointBudget {
    walk: Duration,
    hash: Duration,
}

/// A tree this slow to list is a user data folder, not a project.
const CHECKPOINT_WALK_BUDGET: Duration = Duration::from_secs(10);
/// Generous on purpose: one cold pass over a large repository (paid once, then
/// cached) must fit, so this only catches a workspace too big to checkpoint.
const CHECKPOINT_HASH_BUDGET: Duration = Duration::from_secs(120);

fn manifest_strict(
    ctx: &WorkspaceContext, journal: &Journal, copy: Option<&Path>, retain: bool, budget: Option<CheckpointBudget>,
) -> Result<String, ManifestError> {
    let ignore = super::ignore::Ignore::read(ctx.root());
    let walk_until = budget.map(|budget| Instant::now() + budget.walk);
    let (files, stop) = super::tools::walk_capture_until(ctx.root(), ctx.config().max_list_entries, &ignore, walk_until)?;
    match stop {
        super::tools::WalkStop::Complete => {}
        super::tools::WalkStop::Limit => return Err(ManifestError::ExceedsFileLimit {
            limit: ctx.config().max_list_entries,
            root: ctx.root().to_path_buf(),
        }),
        super::tools::WalkStop::Deadline => return Err(ManifestError::BudgetExceeded {
            entries: files.len(),
            root: ctx.root().to_path_buf(),
            seconds: budget.map_or(0, |budget| budget.walk.as_secs()),
        }),
    }
    let hash_until = budget.map(|budget| Instant::now() + budget.hash);
    let mut entries = BTreeMap::new();
    let mut skipped = Vec::new();
    // A staging copy does not visit every file here, so it must not replace the
    // map (that would blank the cache and lose the next run's head start).
    let mut cache = StatCache::load(ctx.root(), retain && copy.is_none());
    let mut verified_dirs = std::collections::HashSet::new();
    verified_dirs.insert(ctx.root().to_path_buf());
    for path in files {
        if hash_until.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(ManifestError::BudgetExceeded {
                entries: entries.len(),
                root: ctx.root().to_path_buf(),
                seconds: budget.map_or(0, |budget| budget.hash.as_secs()),
            });
        }
        let (name, meta) = match classify_entry(ctx, &path, &mut verified_dirs)? {
            CheckpointEntry::Include { name, meta } => (name, meta),
            CheckpointEntry::Skip(reason) => {
                skipped.push(reason);
                continue;
            }
        };
        let hash = if let Some(copy) = copy {
            let dest = copy.join(&name);
            if meta.len() > MAX_RETAINED_SNAPSHOT_BYTES {
                copy_large_file_durable(&path, &dest, meta.permissions()).map_err(|e| format!("{name}: {e}"))?;
                metadata_revision(&name, &meta)
            } else {
                let bytes = fs::read(&path).map_err(|e| format!("{name}: {e}"))?;
                fs::create_dir_all(dest.parent().ok_or("Missing snapshot parent")?).map_err(|e| format!("{name}: {e}"))?;
                atomic_write_durable(&dest, &bytes).map_err(|e| format!("{name}: {e}"))?;
                fs::set_permissions(dest, meta.permissions()).map_err(|e| format!("{name}: {e}"))?;
                if retain { journal.put(&bytes).map_err(|e| format!("{name}: {e}"))? } else { revision(&bytes) }
            }
        } else {
            checkpoint_file_revision(&name, &path, &meta, journal, retain, &mut cache, &mut skipped)?
        };
        entries.insert(name, hash);
    }
    report_skipped(&skipped);
    let revision = journal.store_json(&json!(entries)).map_err(ManifestError::from)?;
    cache.commit();
    Ok(revision)
}

fn manifest(ctx: &WorkspaceContext, journal: &Journal, copy: Option<&Path>, retain: bool) -> Result<String, String> {
    // Strict manifests (validate, rollback, worker merge) stay unbounded: the
    // user asked for that checkpoint, so it either completes or names the file
    // that stopped it.
    manifest_strict(ctx, journal, copy, retain, None).map_err(ManifestError::into_message)
}

pub fn workspace_version(ctx: &WorkspaceContext, journal: &Journal) -> Result<String, String> { manifest(ctx, journal, None, false) }
#[allow(dead_code)] // Strict snapshots remain available to validate/tests; ordinary turns degrade.
pub(super) fn save_workspace(ctx: &WorkspaceContext, journal: &Journal) -> Result<String, String> { manifest(ctx, journal, None, true) }
/// A durable session records "snapshots disabled" as an empty run-start
/// revision on its latest `user` event.
pub(super) fn journal_snapshots_disabled(journal: &Journal) -> bool {
    journal.events.iter().rev()
        .find(|event| event.kind == "user")
        .and_then(|event| event.data["workspace_revision_at_start"].as_str())
        .is_some_and(str::is_empty)
}

/// The reason recorded when the session first degraded, so reopening it still
/// explains itself instead of silently running without checkpoints.
fn journal_checkpoint_notice(journal: &Journal) -> Option<String> {
    journal.events.iter().rev()
        .find(|event| event.kind == "user")
        .and_then(|event| event.data["workspace_checkpoint_notice"].as_str())
        .map(str::to_owned)
}

/// Best-effort checkpoint for ordinary turns: an oversized or too-slow
/// workspace disables snapshots once instead of failing every later
/// `edit`/`write`/`exec`.
pub(super) fn save_workspace_best_effort(ctx: &WorkspaceContext, journal: &Journal) -> Result<String, String> {
    checkpoint_within(ctx, journal, CheckpointBudget { walk: CHECKPOINT_WALK_BUDGET, hash: CHECKPOINT_HASH_BUDGET })
}

/// Every phase gets the same budget: callers that need to prove the degradation
/// path use a short one.
#[cfg(test)]
pub(super) fn save_workspace_best_effort_within(
    ctx: &WorkspaceContext, journal: &Journal, budget: Duration,
) -> Result<String, String> {
    checkpoint_within(ctx, journal, CheckpointBudget { walk: budget, hash: budget })
}

fn checkpoint_within(
    ctx: &WorkspaceContext, journal: &Journal, budget: CheckpointBudget,
) -> Result<String, String> {
    // `Session::open` disables snapshots as soon as the journal says so, which
    // skips the branch below — restore the recorded reason here or the reopened
    // session would never explain itself.
    if ctx.checkpoint_notice().is_none() {
        if let Some(notice) = journal_checkpoint_notice(journal) {
            ctx.set_checkpoint_notice(notice);
        }
    }
    if ctx.snapshots_disabled() { return Ok(String::new()); }
    if journal_snapshots_disabled(journal) {
        ctx.disable_snapshots();
        return Ok(String::new());
    }
    match manifest_strict(ctx, journal, None, true, Some(budget)) {
        Ok(revision) => Ok(revision),
        Err(ManifestError::ExceedsFileLimit { limit, root }) => {
            ctx.disable_snapshots();
            let notice = format!(
                "workspace snapshots disabled: `{}` exceeds max_list_entries ({limit}); this session runs without rollback checkpoints",
                root.display()
            );
            eprintln!("source_harness: {notice}");
            ctx.set_checkpoint_notice(notice);
            Ok(String::new())
        }
        Err(ManifestError::BudgetExceeded { entries, root, seconds }) => {
            ctx.disable_snapshots();
            let notice = format!(
                "workspace snapshots disabled: `{}` did not finish checkpointing within {}s ({entries} entries); this session runs without rollback checkpoints",
                root.display(),
                seconds
            );
            eprintln!("source_harness: {notice}");
            ctx.set_checkpoint_notice(notice);
            Ok(String::new())
        }
        Err(ManifestError::Other(error)) => Err(error),
    }
}
pub(super) fn copy_workspace(ctx: &WorkspaceContext, journal: &Journal, path: &Path) -> Result<String, String> { manifest(ctx, journal, Some(path), true) }

fn changed_since_checkpoint(journal: &Journal, run: usize, tested_revision: &str) -> Option<Vec<String>> {
    let baseline = journal.events.iter().rev().filter(|e| e.run == run).find_map(|e| match e.kind.as_str() {
        "validation_receipt" if e.data["passed"] == true && e.data["workspace_changed_during_check"] == false => {
            e.data["workspace_revision"].as_str()
        }
        "user" => e.data["workspace_revision_at_start"].as_str(),
        _ => None,
    })?;
    if baseline == tested_revision { return Some(Vec::new()); }
    let before: BTreeMap<String, String> = serde_json::from_slice(&journal.get(baseline).ok()?).ok()?;
    let tested: BTreeMap<String, String> = serde_json::from_slice(&journal.get(tested_revision).ok()?).ok()?;
    let mut changed: Vec<String> = before.keys().chain(tested.keys()).filter(|p| before.get(*p) != tested.get(*p)).cloned().collect();
    changed.sort();
    changed.dedup();
    if changed.len() > 12 { changed.truncate(12); changed.push("...".to_owned()); }
    Some(changed)
}

fn changes_since_start(journal: &Journal, run: usize, tested_revision: &str) -> Option<Value> {
    let baseline = journal.events.iter().find(|e| e.run == run && e.kind == "user")?.data["workspace_revision_at_start"].as_str()?;
    let (mut files, mut total, mut bytes) = (Vec::new(), 0, 0);
    if baseline != tested_revision {
        let before: BTreeMap<String, String> = serde_json::from_slice(&journal.get(baseline).ok()?).ok()?;
        let tested: BTreeMap<String, String> = serde_json::from_slice(&journal.get(tested_revision).ok()?).ok()?;
        for path in before.keys().chain(tested.keys().filter(|p| !before.contains_key(*p))) {
            let change = match (before.get(path), tested.get(path)) {
                (None, Some(_)) => "added",
                (Some(_), None) => "removed",
                (Some(old), Some(new)) if old != new => "modified",
                _ => continue,
            };
            total += 1;
            let file = json!({"path": path, "change": change});
            let size = json_byte_len(&file) + 1;
            if bytes + size <= 1024 { bytes += size; files.push(file); }
        }
    }
    Some(json!({"from_revision": baseline, "files": files, "total": total, "complete": files.len() == total}))
}

pub(super) struct PreparedValidation {
    check: String,
    operation: String,
    config: Validation,
    snapshot: PathBuf,
    _lock: Option<fs::File>,
    _temporary: Option<tempfile::TempDir>,
    before: String,
    program_revision: String,
    input_revisions: Option<InputRevisions>,
}

pub(super) struct ExecutedValidation {
    prep: PreparedValidation,
    status: Option<i32>,
    timed_out: bool,
    launch_error: Option<String>,
    input_revisions_after: Result<Option<InputRevisions>, String>,
    stdout_bytes: Vec<u8>,
    stderr_bytes: Vec<u8>,
    output_complete: bool,
    artifact_files: BTreeMap<PathBuf, Vec<u8>>,
    elapsed_ms: u128,
}

pub(super) fn run_check_in_dir(dir: &Path, config: &Validation) -> Result<(bool, Option<i32>, bool, String), String> {
    let env = env_pairs(&config.env);
    let outcome = super::runner::run(&mut super::runner::RunSpec {
        launch: super::runner::Launch::Direct { program: &config.program, args: &config.args },
        cwd: dir,
        timeout: Duration::from_secs(config.timeout_seconds.unwrap_or(180)),
        poll_interval: Duration::from_millis(40),
        stdin: None,
        stream_limit: 512 * 1024,
        env_overrides: &env,
        cancel: None,
        on_progress: None,
    })?;
    let mut text = output::merge_clean_streams(&outcome.stdout, &outcome.stderr, false);
    if let Some(error) = outcome.launch_error {
        if !text.is_empty() { text.push('\n'); }
        text.push_str(&error);
    }
    let family = output::detect_tool_from_program(&config.program, &config.args);
    let (preview, _) = output::build_preview(&text, outcome.exit_code, outcome.timed_out, family);
    Ok((outcome.exit_code == Some(0), outcome.exit_code, outcome.timed_out, preview))
}

fn env_pairs(env: &BTreeMap<String, String>) -> Vec<(String, String)> {
    env.iter().map(|(key, value)| (key.clone(), value.clone())).collect()
}

fn snapshot_dir_name(check: &str) -> String {
    check.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '_' }).collect()
}

fn snapshot_manifest(ctx: &WorkspaceContext, journal: &Journal) -> Result<BTreeMap<String, String>, String> {
    let ignore = super::ignore::Ignore::read(ctx.root());
    let (files, all) = super::tools::walk_capture(ctx.root(), ctx.config().max_list_entries, &ignore)?;
    if !all { return Err(format!("Workspace exceeds validation manifest file limit ({} files in `{}`; open a project directory or raise `max_list_entries` in `.sourceharness/config.json`)", ctx.config().max_list_entries, ctx.root().display())); }
    let mut entries = BTreeMap::new();
    let mut skipped = Vec::new();
    let mut cache = StatCache::load(ctx.root(), true);
    let mut verified_dirs = std::collections::HashSet::new();
    verified_dirs.insert(ctx.root().to_path_buf());
    for path in files {
        let (name, meta) = match classify_entry(ctx, &path, &mut verified_dirs).map_err(ManifestError::into_message)? {
            CheckpointEntry::Include { name, meta } => (name, meta),
            CheckpointEntry::Skip(reason) => {
                skipped.push(reason);
                continue;
            }
        };
        entries.insert(name.clone(), checkpoint_file_revision(&name, &path, &meta, journal, true, &mut cache, &mut skipped)?);
    }
    report_skipped(&skipped);
    cache.commit();
    Ok(entries)
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct SnapshotFile {
    hash: String,
    len: u64,
    modified: Option<u64>,
}

fn modified_ns(path: &Path) -> Option<u64> {
    fs::metadata(path).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok().map(|d| d.as_nanos() as u64)
}

/// A rewrite can land inside the same filesystem timestamp tick as the recorded one and keep the
/// same length, leaving both stamps equal. Records still that fresh are confirmed by content.
const RACY_WINDOW_NS: u64 = 2_000_000_000;

fn snapshot_file_is_intact(dest: &Path, prev: &SnapshotFile) -> bool {
    let Ok(meta) = fs::metadata(dest) else { return false };
    if !meta.is_file() || meta.len() != prev.len || modified_ns(dest) != prev.modified {
        return false;
    }
    let recent = match prev.modified {
        None => true,
        Some(stamp) => now_ns().saturating_sub(stamp) < RACY_WINDOW_NS,
    };
    if !recent || meta.len() > MAX_RETAINED_SNAPSHOT_BYTES {
        return true;
    }
    fs::read(dest).map(|bytes| revision(&bytes) == prev.hash).unwrap_or(false)
}

fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0)
}

fn write_snapshot_record(record: &Path, entries: &BTreeMap<String, SnapshotFile>) -> Result<(), String> {
    let parent = record.parent().ok_or("Missing snapshot record parent")?;
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    use std::io::Write;
    temp.write_all(&serde_json::to_vec(entries).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    temp.as_file().sync_all().map_err(|e| e.to_string())?;
    persist_temp_file(temp, record, false).map_err(|e| e.error.to_string())?;
    Ok(())
}

fn sync_snapshot(ctx: &WorkspaceContext, journal: &Journal, dir: &Path, record: &Path) -> Result<String, String> {
    let entries = snapshot_manifest(ctx, journal)?;
    let previous: BTreeMap<String, SnapshotFile> = match fs::read(record) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            // Older records stored only hashes; a shape mismatch forces one full resync.
            BTreeMap::new()
        }),
        Err(_) => { if dir.exists() { fs::remove_dir_all(dir).map_err(|e| e.to_string())?; } BTreeMap::new() }
    };
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    for name in previous.keys().filter(|name| !entries.contains_key(*name)) {
        let path = dir.join(name);
        if path.is_file() { remove_file_retry(&path).map_err(|e| e.to_string())?; }
    }
    // A previous check may have left files behind: build caches are allowed only
    // under ignored paths, anything else must not leak into the next run.
    let ignore = super::ignore::Ignore::read(ctx.root());
    let (existing, complete) = super::tools::walk_capture(dir, ctx.config().max_list_entries, &ignore)?;
    if !complete { return Err("Validation snapshot exceeds manifest file limit".to_owned()); }
    for path in existing {
        let rel = path.strip_prefix(dir).map_err(|e| e.to_string())?.to_string_lossy().replace('\\', "/");
        if entries.contains_key(&rel) { continue; }
        remove_file_retry(&path).map_err(|e| e.to_string())?;
    }
    let mut written = BTreeMap::new();
    for (name, hash) in &entries {
        let dest = dir.join(name);
        let intact = match previous.get(name) {
            Some(prev) if &prev.hash == hash => snapshot_file_is_intact(&dest, prev),
            _ => false,
        };
        if !intact {
            let src = ctx.root().join(name);
            let src_meta = fs::symlink_metadata(&src).map_err(|e| e.to_string())?;
            if src_meta.len() > MAX_RETAINED_SNAPSHOT_BYTES {
                copy_large_file_durable(&src, &dest, src_meta.permissions())?;
            } else {
                let bytes = journal.get(hash)?;
                if let Some(parent) = dest.parent() { fs::create_dir_all(parent).map_err(|e| e.to_string())?; }
                atomic_write_durable(&dest, &bytes)?;
            }
        }
        let meta = fs::metadata(&dest).map_err(|e| e.to_string())?;
        written.insert(name.clone(), SnapshotFile { hash: hash.clone(), len: meta.len(), modified: modified_ns(&dest) });
    }
    write_snapshot_record(record, &written)?;
    journal.store_json(&json!(entries))
}

pub(super) fn prepare_detached(
    ctx: &WorkspaceContext, journal: &Journal, operation: &str, commands: &Commands, check: &str,
) -> Result<Result<PreparedValidation, Value>, String> {
    let Some(config) = commands.0.get(check).cloned() else {
        return Ok(Err(json!({"status": "error", "code": "UNKNOWN_CHECK", "reason": "Use a configured validation check."})));
    };
    if let Some(receipt) = journal.events.iter().find(|e| e.kind == "validation_receipt" && e.data["operation"] == operation) {
        return Ok(Err(receipt.data.clone()));
    }
    if journal.events.iter().any(|e| e.kind == "validation_intent" && e.data["operation"] == operation) {
        return Ok(Err(json!({
            "status": "error", "code": "VALIDATION_INTERRUPTED", "operation": operation,
            "reason": "No completed receipt exists. Start a new validation if a fresh result is needed."
        })));
    }
    let state = ctx.root().join(".sourceharness");
    fs::create_dir_all(&state).map_err(|e| e.to_string())?;
    let folder = state.join(format!("check-{}", snapshot_dir_name(check)));
    let record = state.join(format!("check-{}.json", snapshot_dir_name(check)));
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true)
        .open(state.join(format!("check-{}.lock", snapshot_dir_name(check)))).map_err(|e| e.to_string())?;
    // Deliberately a bare `try_lock`, unlike every other lock in this layer:
    // "busy" is not an error here but a routing decision. A second concurrent
    // run of the same check falls back to a private temp copy of the workspace
    // instead of queuing, so the two checks do not serialize.
    let (snapshot, _temporary, before) = match lock.try_lock() {
        Ok(()) => { let before = sync_snapshot(ctx, journal, &folder, &record)?; (folder, None, before) }
        Err(_) => {
            let temp = tempfile::Builder::new().prefix("check-run-").tempdir_in(&state).map_err(|e| e.to_string())?;
            let before = copy_workspace(ctx, journal, temp.path())?;
            (temp.path().to_path_buf(), Some(temp), before)
        }
    };
    let program_revision = revision(&fs::read(&config.program).map_err(|e| e.to_string())?);
    let input_revisions = match config.input_revisions() {
        Ok(rev) => rev,
        Err(reason) => return Ok(Err(json!({"status": "error", "code": "VALIDATION_INPUT_UNAVAILABLE", "check": check, "reason": reason}))),
    };
    let held = if _temporary.is_some() { None } else { Some(lock) };
    Ok(Ok(PreparedValidation {
        check: check.to_owned(), operation: operation.to_owned(), config, snapshot, _lock: held, _temporary, before, program_revision, input_revisions,
    }))
}

pub(super) fn execute_prepared(prep: PreparedValidation) -> Result<ExecutedValidation, String> {
    // The snapshot survives between runs, so a declared artifact must be gone
    // before the check starts; otherwise a passing check that writes nothing
    // would be reported with a previous run's bytes.
    for rel in &prep.config.artifacts {
        let path = prep.snapshot.join(rel);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_dir_all(&path);
    }
    let env = env_pairs(&prep.config.env);
    let outcome = super::runner::run(&mut super::runner::RunSpec {
        launch: super::runner::Launch::Direct { program: &prep.config.program, args: &prep.config.args },
        cwd: &prep.snapshot,
        timeout: Duration::from_secs(prep.config.timeout_seconds.unwrap_or(180)),
        poll_interval: Duration::from_millis(40),
        stdin: None,
        stream_limit: 8 * 1024 * 1024,
        env_overrides: &env,
        cancel: None,
        on_progress: None,
    })?;
    let input_revisions_after = prep.config.input_revisions();
    let mut artifact_files = BTreeMap::new();
    for rel in &prep.config.artifacts {
        if let Ok(path) = crate::workspace::canonicalize_clean(&prep.snapshot.join(rel)) {
            if path.starts_with(&prep.snapshot) && path.is_file() {
                artifact_files.insert(rel.clone(), fs::read(path).map_err(|e| e.to_string())?);
            }
        }
    }
    Ok(ExecutedValidation {
        prep, status: outcome.exit_code, timed_out: outcome.timed_out, launch_error: outcome.launch_error,
        input_revisions_after, stdout_bytes: outcome.stdout, stderr_bytes: outcome.stderr,
        output_complete: !outcome.stdout_clipped && !outcome.stderr_clipped, artifact_files,
        elapsed_ms: outcome.elapsed_ms,
    })
}

pub(super) fn finalize_executed(ctx: &WorkspaceContext, journal: &mut Journal, run: usize, exec: ExecutedValidation, record_intent: bool) -> Result<(Value, u128), String> {
    let ExecutedValidation { prep, status, timed_out, launch_error, input_revisions_after, stdout_bytes, stderr_bytes, output_complete, artifact_files, elapsed_ms } = exec;
    let PreparedValidation { check, operation, config, snapshot: _, _lock: _, _temporary: _, before, program_revision, input_revisions } = prep;
    if record_intent {
        let mut intent = json!({"check": check, "workspace_revision": before, "program_revision": program_revision, "config": config, "operation": operation});
        if let Some(rev) = &input_revisions { intent["input_revisions"] = json!(rev); }
        journal.append(run, "validation_intent", intent)?;
    }
    let input_revisions_stable = matches!(&input_revisions_after, Ok(after) if *after == input_revisions);
    let mut streams = BTreeMap::new();
    streams.insert("stdout", journal.put(&stdout_bytes)?);
    streams.insert("stderr", journal.put(&stderr_bytes)?);

    let cleaned = output::merge_clean_streams(&stdout_bytes, &stderr_bytes, false);
    let report = journal.artifact(run, json!({"kind": "validation", "check": check, "workspace_revision": before, "operation": operation}), cleaned.as_bytes())?;
    let after = workspace_version(ctx, journal)?;
    let mut artifacts = BTreeMap::new();
    for (rel, data) in artifact_files {
        artifacts.insert(rel, journal.put(&data)?);
    }

    let family = output::detect_tool_from_program(&config.program, &config.args);
    let (preview, preview_clipped) = output::build_preview(&cleaned, status, timed_out, family);
    let mut result = json!({
        "status": "ok", "check": check, "operation": operation, "passed": status == Some(0) && input_revisions_stable,
        "exit_code": status, "timed_out": timed_out, "launch_error": launch_error,
        "workspace_revision": before, "workspace_changed_during_check": before != after, "program_revision": program_revision,
        "artifacts": artifacts, "result_ref": report.result_ref, "output_complete": output_complete,
        "output_truncated": preview_clipped || !output_complete,
        "streams": streams, "preview": preview
    });
    if let Some(revisions) = input_revisions {
        result["input_revisions"] = json!(revisions);
        result["input_revisions_stable"] = json!(input_revisions_stable);
        if !input_revisions_stable {
            result["reason"] = json!("A declared validation input changed or was unavailable after execution. Run the check again against the current inputs.");
            match input_revisions_after {
                Ok(after) => result["input_revisions_after"] = json!(after),
                Err(error) => result["input_revisions_after_error"] = json!(error),
            }
        }
    }
    if result["passed"] == true {
        if before == after {
            if let Some(changes) = changes_since_start(journal, run, &before) {
                let field = "workspace_changes_since_start";
                if json_byte_len(&result) + json_byte_len(&changes) + field.len() + 4 <= MAX_RESPONSE_BYTES { result[field] = changes; }
            }
        }
    } else if let Some(changed) = changed_since_checkpoint(journal, run, &before).filter(|c| !c.is_empty()) {
        result["changed_since_checkpoint"] = json!(changed);
    }
    journal.append(run, "validation_receipt", result.clone())?;
    Ok((result, elapsed_ms))
}

pub fn run(ctx: &WorkspaceContext, journal: &mut Journal, run: usize, operation: &str, commands: &Commands, args: &Value) -> Result<Value, String> {
    let Some(check) = args.get("check").and_then(Value::as_str).filter(|_| args.as_object().is_some_and(|o| o.len() == 1)) else {
        return Ok(json!({"status": "error", "code": "INVALID_ARGUMENT", "reason": "Supply one configured check name."}));
    };
    let prep = match prepare_detached(ctx, journal, operation, commands, check)? {
        Ok(p) => p,
        Err(early) => return Ok(early),
    };
    let mut intent = json!({"check": prep.check, "workspace_revision": prep.before, "program_revision": prep.program_revision, "config": prep.config, "operation": prep.operation});
    if let Some(rev) = &prep.input_revisions { intent["input_revisions"] = json!(rev); }
    journal.append(run, "validation_intent", intent)?;
    let executed = execute_prepared(prep)?;
    Ok(finalize_executed(ctx, journal, run, executed, false)?.0)
}

#[cfg(test)]
#[path = "validation_input_tests.rs"]
mod input_tests;

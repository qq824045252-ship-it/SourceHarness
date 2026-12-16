use super::journal::{revision, Journal};
use super::rollback::Manifest;
use super::validation::{run_check_in_dir, Commands};
use super::{session_path, tools, write_atomic};
use crate::workspace::{WorkspaceConfig, WorkspaceContext};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LOCK_WAIT: Duration = super::lock::MERGE_WAIT;

/// Take the workspace lock, waiting briefly for an in-flight merge or session.
/// Merges finish in tens of milliseconds, so a short bounded wait turns a
/// concurrent fan-in into a transparent queue instead of a caller-visible error.
pub(super) fn lock_workspace(path: &Path, wait: Duration) -> Result<File, String> {
    super::lock::acquire(path, wait).map_err(|error| {
        // Two very different situations share this helper: a merge queuing
        // behind another merge (recoverable, `MERGE_BUSY`), and a lock that can
        // never be taken because the path is unusable.
        match error {
            super::lock::LockError::Busy(_) => format!(
                "workspace stayed locked for {}s while another merge or session held it (MERGE_BUSY)",
                wait.as_secs()
            ),
            super::lock::LockError::Io(error) => format!("workspace cannot be locked: {error}"),
        }
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WorkerInfo {
    pub worker_name: String,
    pub main_root: PathBuf,
    pub worker_dir: PathBuf,
    pub base_revision: String,
    pub created_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FailedCheck {
    pub check: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub preview: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MergeReport {
    pub status: String,
    pub code: Option<String>,
    pub base_revision: String,
    pub head_revision: String,
    pub merged_revision: Option<String>,
    pub head_changed_paths: Vec<String>,
    pub worker_changed_paths: Vec<String>,
    pub changed_paths: Vec<String>,
    pub conflicts: Vec<String>,
    pub validated_checks: Vec<String>,
    pub failed_checks: Vec<FailedCheck>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RebaseReport {
    pub status: String,
    pub code: Option<String>,
    pub base_revision: String,
    pub head_revision: String,
    pub new_base_revision: Option<String>,
    pub head_changed_paths: Vec<String>,
    pub worker_changed_paths: Vec<String>,
    pub updated_paths: Vec<String>,
    pub conflicts: Vec<String>,
}

struct ThreeWayOutcome {
    all_paths: BTreeSet<String>,
    head_changed_paths: Vec<String>,
    worker_changed_paths: Vec<String>,
    merged_manifest: Manifest,
    conflicts: Vec<String>,
}

fn put_blob(folder: &Path, bytes: &[u8]) -> Result<String, String> {
    let hash = revision(bytes);
    fs::create_dir_all(folder).map_err(|e| e.to_string())?;
    let path = folder.join(&hash);
    if !path.exists() {
        let mut temp = tempfile::NamedTempFile::new_in(folder).map_err(|e| e.to_string())?;
        temp.write_all(bytes).map_err(|e| e.to_string())?;
        match temp.persist_noclobber(&path) {
            Ok(_) => {}
            Err(err) if err.error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err.error.to_string()),
        }
    }
    Ok(hash)
}

fn capture_manifest(ctx: &WorkspaceContext, blobs_dir: &Path) -> Result<(Manifest, String), String> {
    let ignore = super::ignore::Ignore::read(ctx.root());
    let (files, all) = tools::walk_capture(ctx.root(), ctx.config().max_list_entries, &ignore)?;
    if !all { return Err("Workspace exceeds manifest file limit".to_owned()); }
    let mut manifest = BTreeMap::new();
    for path in files {
        let rel = path.strip_prefix(ctx.root()).map_err(|e| e.to_string())?;
        if !tools::permitted(rel) { continue; }
        let meta = fs::metadata(&path).map_err(|e| e.to_string())?;
        if !meta.is_file() { continue; }
        let name = rel.to_str().ok_or("Workspace snapshot requires UTF-8 paths")?.replace(std::path::MAIN_SEPARATOR, "/");
        let bytes = fs::read(&path).map_err(|e| format!("{name}: {e}"))?;
        let hash = put_blob(blobs_dir, &bytes)?;
        manifest.insert(name, hash);
    }
    let rev = put_blob(blobs_dir, &serde_json::to_vec(&manifest).map_err(|e| e.to_string())?)?;
    Ok((manifest, rev))
}

fn read_blob_from(primary: &Path, fallback: Option<&Path>, hash: &str) -> Result<Vec<u8>, String> {
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid content hash".to_owned());
    }
    let bytes = match fs::read(primary.join(hash)) {
        Ok(b) => b,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            if let Some(fb) = fallback { fs::read(fb.join(hash)).map_err(|e| e.to_string())? }
            else { return Err(err.to_string()); }
        }
        Err(err) => return Err(err.to_string()),
    };
    if revision(&bytes) != hash {
        return Err(format!("Content hash mismatch: {hash}"));
    }
    Ok(bytes)
}

fn materialize_manifest(dest: &Path, manifest: &Manifest, blobs_dir: &Path, fallback: Option<&Path>) -> Result<(), String> {
    for (rel, hash) in manifest {
        if !tools::permitted(Path::new(rel)) {
            return Err(format!("Unsafe manifest path: {rel}"));
        }
        let target = dest.join(rel);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let bytes = read_blob_from(blobs_dir, fallback, hash)?;
        fs::write(&target, bytes).map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub fn spawn_worker(main_root: &Path, worker_name: &str, worker_dir: &Path) -> Result<WorkerInfo, String> {
    if worker_name.is_empty() || worker_name.len() > 64
        || !worker_name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err("Worker name must contain 1–64 letters, digits, underscores, or hyphens.".to_owned());
    }
    if worker_dir.exists() {
        return Err(format!("Worker directory already exists: {}", worker_dir.display()));
    }
    let main_ctx = WorkspaceContext::new(WorkspaceConfig::with_root(main_root))?;
    let main_blobs = main_ctx.root().join(".sourceharness/blobs");
    let (base_manifest, base_revision) = {
        let guard = lock_workspace(&main_ctx.root().join(".sourceharness/workspace.lock"), LOCK_WAIT)
            .map_err(|e| format!("Mainline {e}."))?;
        let captured = capture_manifest(&main_ctx, &main_blobs)?;
        drop(guard);
        captured
    };

    fs::create_dir_all(worker_dir).map_err(|e| e.to_string())?;
    let worker_canonical = crate::workspace::canonicalize_clean(worker_dir).map_err(|e| e.to_string())?;
    materialize_manifest(&worker_canonical, &base_manifest, &main_blobs, None)?;

    let worker_blobs = worker_canonical.join(".sourceharness/blobs");
    put_blob(&worker_blobs, &serde_json::to_vec(&base_manifest).map_err(|e| e.to_string())?)?;
    fs::create_dir_all(&worker_blobs).map_err(|e| e.to_string())?;
    for hash in base_manifest.values() {
        // Blobs are immutable (content addressed), so a hard link shares the bytes
        // without letting either side observe a change through the other.
        let target = worker_blobs.join(hash);
        if target.exists() { continue; }
        if fs::hard_link(main_blobs.join(hash), &target).is_err() {
            let bytes = read_blob_from(&main_blobs, None, hash)?;
            put_blob(&worker_blobs, &bytes)?;
        }
    }

    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    let info = WorkerInfo {
        worker_name: worker_name.to_owned(),
        main_root: main_ctx.root().to_path_buf(),
        worker_dir: worker_canonical.clone(),
        base_revision,
        created_ms: now_ms,
    };
    write_atomic(
        &worker_canonical.join(".sourceharness/worker.json"),
        &serde_json::to_vec_pretty(&info).map_err(|e| e.to_string())?,
    )?;
    Ok(info)
}

/// Keep only the failures the candidate introduces. A check that already fails
/// on the mainline is the mainline's problem, not this merge's.
fn only_new_failures(failed: Vec<FailedCheck>, head_failed: &[FailedCheck]) -> Vec<FailedCheck> {
    let existing: BTreeSet<&str> = head_failed.iter().map(|f| f.check.as_str()).collect();
    failed.into_iter().filter(|f| !existing.contains(f.check.as_str())).collect()
}

/// Run every configured check against a materialized manifest. Staging lives
/// under `.sourceharness` so checks never observe a half-written mainline.
fn run_checks_in_manifest(
    main_root: &Path,
    blobs: &Path,
    fallback: Option<&Path>,
    manifest: &Manifest,
    commands: &Commands,
) -> Result<(Vec<String>, Vec<FailedCheck>), String> {
    let staging = tempfile::Builder::new()
        .prefix("merge-")
        .tempdir_in(main_root.join(".sourceharness"))
        .map_err(|e| e.to_string())?;
    materialize_manifest(staging.path(), manifest, blobs, fallback)?;
    let results: Vec<_> = std::thread::scope(|scope| {
        let handles: Vec<_> = commands.0.iter().map(|(name, cfg)| {
            let name = name.clone();
            let staging_path = staging.path();
            (name, scope.spawn(move || run_check_in_dir(staging_path, cfg)))
        }).collect();
        handles.into_iter().map(|(name, h)| {
            let res = h.join().unwrap_or_else(|_| Err("Merge validation thread panicked".to_owned()));
            (name, res)
        }).collect()
    });
    let mut validated = Vec::new();
    let mut failed = Vec::new();
    for (name, outcome) in results {
        let (passed, exit_code, timed_out, preview) = outcome?;
        if passed {
            validated.push(name);
        } else {
            failed.push(FailedCheck { check: name, exit_code, timed_out, preview });
        }
    }
    Ok((validated, failed))
}

pub fn merge_worker(
    main_root: &Path,
    worker_dir: &Path,
    commands: &Commands,
    main_session: Option<&str>,
) -> Result<MergeReport, String> {
    let main_ctx = WorkspaceContext::new(WorkspaceConfig::with_root(main_root))?;
    let worker_ctx = WorkspaceContext::new(WorkspaceConfig::with_root(worker_dir))?;
    commands.check_exec_boundary(main_ctx.root())?;
    let worker_meta: WorkerInfo = serde_json::from_slice(
        &fs::read(worker_ctx.root().join(".sourceharness/worker.json")).map_err(|e| format!("Missing worker metadata: {e}"))?
    ).map_err(|e| e.to_string())?;

    let main_blobs = main_ctx.root().join(".sourceharness/blobs");
    let worker_blobs = worker_ctx.root().join(".sourceharness/blobs");
    let base_manifest: Manifest = serde_json::from_slice(
        &read_blob_from(&main_blobs, Some(&worker_blobs), &worker_meta.base_revision)?
    ).map_err(|e| e.to_string())?;

    let main_lock = main_ctx.root().join(".sourceharness/workspace.lock");

    // A worker is only merged once its own session has let go of the workspace,
    // so this snapshot cannot straddle a half-written edit.
    let (worker_manifest, _worker_rev) = {
        let guard = lock_workspace(&worker_ctx.root().join(".sourceharness/workspace.lock"), LOCK_WAIT)
            .map_err(|e| format!("Worker {e}."))?;
        let captured = capture_manifest(&worker_ctx, &main_blobs)?;
        drop(guard);
        captured
    };

    // Phase A: hold the mainline lock only long enough to capture the head
    // snapshot. Validation runs without it, so a slow check does not queue
    // every other merge behind it.
    let (head_manifest, head_revision) = {
        let guard = lock_workspace(&main_lock, LOCK_WAIT).map_err(|e| format!("Mainline {e}."))?;
        let captured = capture_manifest(&main_ctx, &main_blobs)?;
        drop(guard);
        captured
    };

    let ThreeWayOutcome {
        all_paths,
        head_changed_paths,
        worker_changed_paths,
        merged_manifest,
        conflicts,
    } = three_way_merge(&base_manifest, &head_manifest, &worker_manifest, &main_blobs, Some(&worker_blobs))?;

    if !conflicts.is_empty() {
        return Ok(MergeReport {
            status: "conflict".to_owned(),
            code: Some("MERGE_CONFLICT".to_owned()),
            base_revision: worker_meta.base_revision,
            head_revision,
            merged_revision: None,
            head_changed_paths,
            worker_changed_paths,
            changed_paths: Vec::new(),
            conflicts,
            validated_checks: Vec::new(),
            failed_checks: Vec::new(),
        });
    }

    let (validated_checks, _) = if commands.0.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        let (validated, mut failed) = run_checks_in_manifest(
            main_ctx.root(),
            &main_blobs,
            Some(&worker_blobs),
            &merged_manifest,
            commands,
        )?;
        if !failed.is_empty() {
            // A merge may only be rejected for failures it introduces. The
            // mainline can already be red because a peer worker has not merged
            // yet (fan-in checks); charging that to this worker would spend its
            // repair rounds on work it cannot do from its own workspace.
            let (_, head_failed) = run_checks_in_manifest(
                main_ctx.root(),
                &main_blobs,
                None,
                &head_manifest,
                commands,
            )?;
            failed = only_new_failures(failed, &head_failed);
        }
        if !failed.is_empty() {
            return Ok(MergeReport {
                status: "validation_failed".to_owned(),
                code: Some("MERGE_VALIDATION_FAILED".to_owned()),
                base_revision: worker_meta.base_revision,
                head_revision,
                merged_revision: None,
                head_changed_paths,
                worker_changed_paths,
                changed_paths: Vec::new(),
                conflicts: Vec::new(),
                validated_checks: validated,
                failed_checks: failed,
            });
        }
        (validated, failed)
    };

    // Phase C: take the lock again and apply only if the head is still the one
    // this merge was computed against; otherwise the caller rebases and retries.
    let _ws_lock = lock_workspace(&main_lock, LOCK_WAIT).map_err(|e| format!("Mainline {e}."))?;
    let (_head_now, head_revision_now) = capture_manifest(&main_ctx, &main_blobs)?;
    if head_revision_now != head_revision {
        return Ok(MergeReport {
            status: "stale".to_owned(),
            code: Some("MERGE_STALE".to_owned()),
            base_revision: worker_meta.base_revision,
            head_revision: head_revision_now,
            merged_revision: None,
            head_changed_paths,
            worker_changed_paths,
            changed_paths: Vec::new(),
            conflicts: Vec::new(),
            validated_checks: Vec::new(),
            failed_checks: Vec::new(),
        });
    }

    let changed_paths = apply_manifest_diff(
        main_ctx.root(),
        &all_paths,
        &head_manifest,
        &merged_manifest,
        &main_blobs,
        Some(&worker_blobs),
    )?;

    let merged_manifest_bytes = serde_json::to_vec(&merged_manifest).map_err(|e| e.to_string())?;
    let merged_revision = put_blob(&main_blobs, &merged_manifest_bytes)?;
    if let Some(sess_name) = main_session {
        let sdir = session_path(main_ctx.root(), sess_name)?;
        if sdir.exists() {
            let mut journal = Journal::open(&sdir)?;
            // Persist merged manifest and referenced file blobs into session.db so the
            // session stays self-contained for rollback and branching.
            for hash in merged_manifest.values() {
                if !journal.retains(hash) {
                    if let Ok(bytes) = read_blob_from(&main_blobs, Some(&worker_blobs), hash) {
                        journal.put(&bytes)?;
                    }
                }
            }
            journal.put(&merged_manifest_bytes)?;
            let run = journal.events.last().map(|e| e.run).unwrap_or(0);
            journal.append(run, "merge_receipt", json!({
                "status": "ok",
                "worker": worker_meta.worker_name,
                "base_revision": worker_meta.base_revision,
                "head_revision": head_revision,
                "workspace_revision": merged_revision,
                "changed_paths": changed_paths,
                "validated_checks": validated_checks,
            }))?;
        }
    }

    Ok(MergeReport {
        status: "ok".to_owned(),
        code: None,
        base_revision: worker_meta.base_revision,
        head_revision,
        merged_revision: Some(merged_revision),
        head_changed_paths,
        worker_changed_paths,
        changed_paths,
        conflicts: Vec::new(),
        validated_checks,
        failed_checks: Vec::new(),
    })
}

fn three_way_merge(
    base_manifest: &Manifest,
    head_manifest: &Manifest,
    worker_manifest: &Manifest,
    primary_blobs: &Path,
    fallback_blobs: Option<&Path>,
) -> Result<ThreeWayOutcome, String> {
    let all_paths: BTreeSet<String> = base_manifest.keys()
        .chain(head_manifest.keys())
        .chain(worker_manifest.keys())
        .cloned()
        .collect();

    let mut head_changed_paths = Vec::new();
    let mut worker_changed_paths = Vec::new();
    let mut merged_manifest: Manifest = BTreeMap::new();
    let mut conflicts = Vec::new();

    for path in &all_paths {
        let (b, h, w) = (base_manifest.get(path), head_manifest.get(path), worker_manifest.get(path));
        if h != b { head_changed_paths.push(path.clone()); }
        if w != b { worker_changed_paths.push(path.clone()); }

        if w == b {
            if let Some(hh) = h { merged_manifest.insert(path.clone(), hh.clone()); }
        } else if h == b {
            if let Some(wh) = w { merged_manifest.insert(path.clone(), wh.clone()); }
        } else if h == w {
            if let Some(hh) = h { merged_manifest.insert(path.clone(), hh.clone()); }
        } else {
            match (h, w) {
                (Some(hh), Some(wh)) => {
                    let b_bytes = match b {
                        Some(bh) => read_blob_from(primary_blobs, fallback_blobs, bh)?,
                        None => Vec::new(),
                    };
                    let h_bytes = read_blob_from(primary_blobs, fallback_blobs, hh)?;
                    let w_bytes = read_blob_from(primary_blobs, fallback_blobs, wh)?;
                    match (std::str::from_utf8(&b_bytes), std::str::from_utf8(&h_bytes), std::str::from_utf8(&w_bytes)) {
                        (Ok(bs), Ok(hs), Ok(ws)) => match diffy::merge(bs, hs, ws) {
                            Ok(merged) => {
                                let mh = put_blob(primary_blobs, merged.as_bytes())?;
                                merged_manifest.insert(path.clone(), mh);
                            }
                            Err(_) => conflicts.push(path.clone()),
                        },
                        _ => conflicts.push(path.clone()),
                    }
                }
                _ => conflicts.push(path.clone()),
            }
        }
    }

    Ok(ThreeWayOutcome {
        all_paths,
        head_changed_paths,
        worker_changed_paths,
        merged_manifest,
        conflicts,
    })
}

fn apply_manifest_diff(
    dest_root: &Path,
    all_paths: &BTreeSet<String>,
    current_manifest: &Manifest,
    target_manifest: &Manifest,
    primary_blobs: &Path,
    fallback_blobs: Option<&Path>,
) -> Result<Vec<String>, String> {
    let mut changed_paths = Vec::new();
    let mut applied: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
    for path in all_paths {
        let (cur, next) = (current_manifest.get(path), target_manifest.get(path));
        if cur == next { continue; }
        if !tools::permitted(Path::new(path)) {
            restore_applied(&applied);
            return Err(format!("Unsafe merge path: {path}"));
        }
        let target = dest_root.join(path);
        let before = match fs::read(&target) {
            Ok(bytes) => Some(bytes),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                restore_applied(&applied);
                return Err(err.to_string());
            }
        };
        let write = match next {
            Some(hash) => read_blob_from(primary_blobs, fallback_blobs, hash)
                .and_then(|bytes| replace_file(&target, &bytes)),
            None => remove_file(&target),
        };
        if let Err(err) = write {
            restore_applied(&applied);
            return Err(err);
        }
        applied.push((target, before));
        changed_paths.push(path.clone());
    }
    Ok(changed_paths)
}

/// Replace one merge target with a single rename so a crash never exposes a half-written file.
fn replace_file(target: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = target.parent().ok_or("Missing merge target parent")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    let mut temp = tempfile::Builder::new()
        .prefix(".sourceharness-write-")
        .tempfile_in(parent)
        .map_err(|e| e.to_string())?;
    temp.write_all(bytes).map_err(|e| e.to_string())?;
    temp.as_file().sync_all().map_err(|e| e.to_string())?;
    temp.persist(target).map_err(|e| e.error.to_string())?;
    Ok(())
}

fn remove_file(target: &Path) -> Result<(), String> {
    if !target.is_file() { return Ok(()); }
    fs::remove_file(target).map_err(|e| e.to_string())?;
    Ok(())
}

/// Put every file this merge already changed back, newest first, so a failed fan-in leaves the
/// mainline exactly as it was instead of half merged.
fn restore_applied(applied: &[(PathBuf, Option<Vec<u8>>)]) {
    for (target, before) in applied.iter().rev() {
        let _ = match before {
            Some(bytes) => replace_file(target, bytes),
            None => remove_file(target),
        };
    }
}

pub fn rebase_worker(main_root: &Path, worker_dir: &Path) -> Result<RebaseReport, String> {
    let main_ctx = WorkspaceContext::new(WorkspaceConfig::with_root(main_root))?;
    let worker_ctx = WorkspaceContext::new(WorkspaceConfig::with_root(worker_dir))?;
    let worker_meta_path = worker_ctx.root().join(".sourceharness/worker.json");
    let mut worker_meta: WorkerInfo = serde_json::from_slice(
        &fs::read(&worker_meta_path).map_err(|e| format!("Missing worker metadata: {e}"))?
    ).map_err(|e| e.to_string())?;

    fs::create_dir_all(worker_ctx.root().join(".sourceharness")).map_err(|e| e.to_string())?;
    // Held for the whole rebase so a concurrent session cannot run tools against
    // a half-updated worker tree. Named `_`-prefixed because the guard is the
    // point: the binding only has to stay alive.
    let _ws_lock = super::lock::acquire(&worker_ctx.root().join(".sourceharness/workspace.lock"), super::lock::SESSION_WAIT)
        .map_err(|e| format!("Worker workspace is locked by an active session: {}", e.describe()))?;

    let main_blobs = main_ctx.root().join(".sourceharness/blobs");
    let worker_blobs = worker_ctx.root().join(".sourceharness/blobs");
    let base_manifest: Manifest = serde_json::from_slice(
        &read_blob_from(&worker_blobs, Some(&main_blobs), &worker_meta.base_revision)?
    ).map_err(|e| e.to_string())?;
    let (head_manifest, head_revision) = {
        let guard = lock_workspace(&main_ctx.root().join(".sourceharness/workspace.lock"), LOCK_WAIT)
            .map_err(|e| format!("Mainline {e}."))?;
        let captured = capture_manifest(&main_ctx, &worker_blobs)?;
        drop(guard);
        captured
    };
    let (worker_manifest, _worker_rev) = capture_manifest(&worker_ctx, &worker_blobs)?;

    let outcome = three_way_merge(
        &base_manifest,
        &head_manifest,
        &worker_manifest,
        &worker_blobs,
        Some(&main_blobs),
    )?;

    if !outcome.conflicts.is_empty() {
        return Ok(RebaseReport {
            status: "conflict".to_owned(),
            code: Some("REBASE_CONFLICT".to_owned()),
            base_revision: worker_meta.base_revision,
            head_revision,
            new_base_revision: None,
            head_changed_paths: outcome.head_changed_paths,
            worker_changed_paths: outcome.worker_changed_paths,
            updated_paths: Vec::new(),
            conflicts: outcome.conflicts,
        });
    }

    let updated_paths = apply_manifest_diff(
        worker_ctx.root(),
        &outcome.all_paths,
        &worker_manifest,
        &outcome.merged_manifest,
        &worker_blobs,
        Some(&main_blobs),
    )?;

    let old_base = worker_meta.base_revision.clone();
    worker_meta.base_revision = head_revision.clone();
    let meta_parent = worker_meta_path.parent().ok_or("Missing worker metadata parent")?;
    let mut temp = tempfile::Builder::new().prefix(".sourceharness-worker-").tempfile_in(meta_parent).map_err(|e| e.to_string())?;
    temp.write_all(&serde_json::to_vec_pretty(&worker_meta).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    temp.as_file().sync_all().map_err(|e| e.to_string())?;
    temp.persist(&worker_meta_path).map_err(|e| e.error.to_string())?;

    Ok(RebaseReport {
        status: "ok".to_owned(),
        code: None,
        base_revision: old_base,
        head_revision: head_revision.clone(),
        new_base_revision: Some(head_revision),
        head_changed_paths: outcome.head_changed_paths,
        worker_changed_paths: outcome.worker_changed_paths,
        updated_paths,
        conflicts: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_merge_is_only_rejected_for_failures_it_introduces() {
        let failure = |check: &str| FailedCheck {
            check: check.to_owned(),
            exit_code: Some(1),
            timed_out: false,
            preview: String::new(),
        };
        // Peer fan-in check already red on the mainline: not this worker's fault.
        let kept = only_new_failures(vec![failure("fan_in"), failure("quota")], &[failure("fan_in")]);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].check, "quota");
        // Nothing new: the merge is accepted even though the check is red.
        assert!(only_new_failures(vec![failure("fan_in")], &[failure("fan_in")]).is_empty());
        // A green mainline blames every new failure.
        assert_eq!(only_new_failures(vec![failure("quota")], &[]).len(), 1);
    }

    #[test]
    fn a_failed_manifest_diff_restores_every_file_it_already_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let blobs = root.join("blobs");
        fs::create_dir_all(&blobs).unwrap();
        let old = revision(b"old-a");
        let next_a = revision(b"new-a");
        fs::write(blobs.join(&next_a), b"new-a").unwrap();
        fs::write(blobs.join(revision(b"new-b")), b"new-b").unwrap();
        fs::write(root.join("a.txt"), b"old-a").unwrap();
        // A directory where the second file should be makes the replace fail after a.txt moved.
        fs::create_dir_all(root.join("b.txt")).unwrap();
        let current: Manifest = [
            ("a.txt".to_owned(), old),
            ("b.txt".to_owned(), "0".repeat(64)),
        ]
        .into_iter()
        .collect();
        let target: Manifest = [
            ("a.txt".to_owned(), next_a),
            ("b.txt".to_owned(), revision(b"new-b")),
        ]
        .into_iter()
        .collect();
        let paths: BTreeSet<String> = ["a.txt".to_owned(), "b.txt".to_owned()].into_iter().collect();
        let error = apply_manifest_diff(root, &paths, &current, &target, &blobs, None).unwrap_err();
        assert!(!error.is_empty());
        assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"old-a");
        assert!(root.join("b.txt").is_dir());
    }
}

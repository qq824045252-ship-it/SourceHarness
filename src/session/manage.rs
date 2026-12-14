use super::branch::{read_branch_info, BranchInfo};
use super::journal::{atomic_write_durable, read_events, sync_dir, Event};
use crate::budget::truncate_utf8_bytes;
use crate::workspace::canonicalize_clean;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Debug, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Empty,
    Running,
    Paused,
    Interrupted,
    Done,
}

impl SessionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Interrupted => "interrupted",
            Self::Done => "done",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SessionMetaFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default)]
    pub created_ms: u64,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache: Option<CachedJournalSummary>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CachedJournalSummary {
    pub events_bytes: u64,
    pub updated_ms: u64,
    pub auto_title: Option<String>,
    pub event_count: usize,
    pub run_count: usize,
    pub epoch_count: usize,
    pub last_model: Option<String>,
    pub disk_status: SessionStatus,
    pub pause_reason: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionSummary {
    pub name: String,
    pub title: Option<String>,
    pub auto_title: Option<String>,
    pub display_title: String,
    pub status: SessionStatus,
    pub pause_reason: Option<String>,
    pub pinned: bool,
    pub archived: bool,
    pub is_current: bool,
    pub is_locked: bool,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub event_count: usize,
    pub run_count: usize,
    pub epoch_count: usize,
    pub last_model: Option<String>,
    pub disk_bytes: u64,
    pub branch: Option<BranchInfo>,
    pub children: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct EpochBreakdown {
    pub epoch: usize,
    pub turns: usize,
    pub steps: usize,
    pub trigger: Option<String>,
    pub seed_bytes: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionDetail {
    #[serde(flatten)]
    pub summary: SessionSummary,
    pub blob_count: usize,
    pub blob_bytes: u64,
    pub last_profile: Option<Value>,
    pub epochs: Vec<EpochBreakdown>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MetaPatch {
    /// `Some(Some(t))` sets title, `Some(None)` clears custom title, `None` leaves unchanged.
    pub title: Option<Option<String>>,
    pub pinned: Option<bool>,
    pub archived: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeleteReport {
    pub deleted: String,
    pub freed_bytes: u64,
    pub next_session: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct PruneOptions {
    pub older_than_days: Option<u64>,
    pub keep_recent: Option<usize>,
    pub empty_only: bool,
    pub archived_only: bool,
    pub gc_shared_blobs: bool,
    pub prune_request_blobs: bool,
    pub dry_run: bool,
}

impl PruneOptions {
    /// Safe default retention policy: keep pinned sessions and the 10 most recent
    /// sessions, remove older sessions past 14 days, reclaim redundant full-prefix
    /// `model_request` input blobs, and GC unreferenced blobs.
    pub fn default_policy(dry_run: bool) -> Self {
        Self {
            older_than_days: Some(14),
            keep_recent: Some(10),
            empty_only: false,
            archived_only: false,
            gc_shared_blobs: true,
            prune_request_blobs: true,
            dry_run,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PruneReport {
    pub dry_run: bool,
    pub deleted_sessions: Vec<String>,
    pub freed_session_bytes: u64,
    pub pruned_shared_blobs: usize,
    pub freed_shared_blob_bytes: u64,
    #[serde(default)]
    pub pruned_local_blobs: usize,
    #[serde(default)]
    pub freed_local_blob_bytes: u64,
    #[serde(default)]
    pub pruned_request_blobs: usize,
    #[serde(default)]
    pub freed_request_blob_bytes: u64,
}

#[derive(Clone, Debug, Copy, PartialEq, Eq)]
pub enum ExportFormat {
    Markdown,
    Json,
}

#[derive(Clone, Debug)]
pub struct SessionTreeRow {
    pub summary: SessionSummary,
    pub depth: usize,
    pub is_last_sibling: bool,
}

pub fn validate_session_name(name: &str) -> Result<(), String> {
    if name.is_empty()
        || name.len() > 64
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(
            "Session name must contain 1–64 letters, digits, underscores, or hyphens.".to_owned(),
        );
    }
    Ok(())
}

fn resolved_root(root: &Path) -> PathBuf {
    canonicalize_clean(root).unwrap_or_else(|_| root.to_path_buf())
}

fn sessions_root(root: &Path) -> PathBuf {
    resolved_root(root).join(".sourceharness").join("sessions")
}

fn session_dir_checked(root: &Path, name: &str) -> Result<PathBuf, String> {
    validate_session_name(name)?;
    Ok(sessions_root(root).join(name))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn format_utc_stamp(epoch_secs: u64) -> String {
    let days = (epoch_secs / 86_400) as i64;
    let secs_of_day = epoch_secs % 86_400;
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;

    // Howard Hinnant's civil-from-days algorithm (UTC).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}{m:02}{d:02}-{hour:02}{minute:02}{second:02}")
}

pub fn read_last_session(root: &Path) -> Option<String> {
    let sh_dir = resolved_root(root).join(".sourceharness");
    let path = sh_dir.join("last_session");
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let raw = fs::read_to_string(&path).ok()?;
    let trimmed = raw.trim();
    validate_session_name(trimmed).ok()?;
    Some(trimmed.to_owned())
}

pub fn write_last_session(root: &Path, name: &str) -> Result<(), String> {
    validate_session_name(name)?;
    let sh_dir = resolved_root(root).join(".sourceharness");
    fs::create_dir_all(&sh_dir).map_err(|e| e.to_string())?;
    let path = sh_dir.join("last_session");
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err("Refusing to write non-regular last_session pointer".to_owned());
        }
    }
    atomic_write_durable(&path, format!("{name}\n").as_bytes())
}

pub fn clear_last_session(root: &Path) {
    let path = resolved_root(root).join(".sourceharness").join("last_session");
    let _ = fs::remove_file(path);
}

pub fn generate_session_name(root: &Path, prefix: Option<&str>) -> Result<String, String> {
    let base_dir = sessions_root(root);
    if let Some(raw_prefix) = prefix.map(str::trim).filter(|s| !s.is_empty()) {
        let mut clean: String = raw_prefix
            .bytes()
            .map(|b| {
                if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-') {
                    b as char
                } else {
                    '-'
                }
            })
            .collect();
        while clean.starts_with('-') {
            clean.remove(0);
        }
        while clean.ends_with('-') {
            clean.pop();
        }
        if clean.is_empty() {
            return Err("Session prefix must contain at least one letter or digit.".to_owned());
        }
        if clean.len() > 56 {
            clean.truncate(56);
        }
        for n in 1usize..10_000 {
            let candidate = format!("{clean}-{n:02}");
            validate_session_name(&candidate)?;
            if !base_dir.join(&candidate).exists() {
                return Ok(candidate);
            }
        }
        return Err(format!("Could not allocate a free session name with prefix `{clean}`."));
    }

    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let stamp = format!("s-{}", format_utc_stamp(secs));
    if !base_dir.join(&stamp).exists() {
        return Ok(stamp);
    }
    for n in 2usize..10_000 {
        let candidate = format!("{stamp}-{n:02}");
        if !base_dir.join(&candidate).exists() {
            return Ok(candidate);
        }
    }
    Err("Could not allocate a unique session name.".to_owned())
}

pub fn generate_branch_name(root: &Path, base: &str) -> Result<String, String> {
    validate_session_name(base)?;
    let base_dir = sessions_root(root);
    if !base_dir.join(base).exists() {
        return Ok(base.to_owned());
    }
    let stem = if base.len() > 58 { &base[..58] } else { base };
    for n in 2usize..10_000 {
        let candidate = format!("{stem}-{n}");
        if !base_dir.join(&candidate).exists() {
            return Ok(candidate);
        }
    }
    Err(format!("Could not allocate a free branch name from `{base}`."))
}

pub fn resolve_session_target(
    root: &Path,
    explicit: Option<&str>,
    create_new: Option<Option<&str>>,
    must_exist: bool,
) -> Result<String, String> {
    if explicit.is_some() && create_new.is_some() {
        return Err("Cannot specify both --session and --new.".to_owned());
    }
    if let Some(prefix) = create_new {
        if must_exist {
            return Err("--new cannot be used with this command.".to_owned());
        }
        return generate_session_name(root, prefix);
    }
    if let Some(name) = explicit {
        validate_session_name(name)?;
        if must_exist && !sessions_root(root).join(name).is_dir() {
            return Err(format!("Session `{name}` does not exist."));
        }
        return Ok(name.to_owned());
    }
    if let Some(last) = read_last_session(root) {
        if sessions_root(root).join(&last).is_dir() {
            return Ok(last);
        }
    }
    if must_exist && !sessions_root(root).join("default").is_dir() {
        return Err("No active session found (default session does not exist).".to_owned());
    }
    Ok("default".to_owned())
}

pub fn probe_session_locked(dir: &Path) -> bool {
    let lock_path = dir.join("session.lock");
    if !lock_path.is_file() {
        return false;
    }
    let Ok(file) = OpenOptions::new().read(true).write(true).open(&lock_path) else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            drop(file);
            false
        }
        Err(fs::TryLockError::WouldBlock) => true,
        Err(fs::TryLockError::Error(_)) => false,
    }
}

pub fn read_meta_file(dir: &Path) -> SessionMetaFile {
    let path = dir.join("meta.json");
    fs::read(&path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn write_meta_file(dir: &Path, meta: &SessionMetaFile) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(meta).map_err(|e| e.to_string())?;
    atomic_write_durable(&dir.join("meta.json"), &bytes)
}

fn file_mtime_ms(path: &Path) -> u64 {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn dir_size_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(meta) = fs::symlink_metadata(&p) {
            if meta.is_file() {
                total = total.saturating_add(meta.len());
            } else if meta.is_dir() {
                total = total.saturating_add(dir_size_bytes(&p));
            }
        }
    }
    total
}

fn compute_journal_summary(dir: &Path, events_bytes: u64, fallback_ms: u64) -> CachedJournalSummary {
    let events_path = dir.join("events.jsonl");
    if events_bytes == 0 || !events_path.is_file() {
        let updated = file_mtime_ms(&events_path).max(fallback_ms);
        return CachedJournalSummary {
            events_bytes: 0,
            updated_ms: updated,
            auto_title: None,
            event_count: 0,
            run_count: 0,
            epoch_count: 0,
            last_model: None,
            disk_status: SessionStatus::Empty,
            pause_reason: None,
        };
    }
    let events = match read_events(dir) {
        Ok((events, _)) => events,
        Err(_) => {
            return CachedJournalSummary {
                events_bytes,
                updated_ms: file_mtime_ms(&events_path).max(fallback_ms),
                auto_title: None,
                event_count: 0,
                run_count: 0,
                epoch_count: 0,
                last_model: None,
                disk_status: SessionStatus::Interrupted,
                pause_reason: Some("CORRUPT_JOURNAL".to_owned()),
            };
        }
    };
    summarize_events(&events, events_bytes, file_mtime_ms(&events_path).max(fallback_ms))
}

fn summarize_events(events: &[Event], events_bytes: u64, fallback_ms: u64) -> CachedJournalSummary {
    if events.is_empty() {
        return CachedJournalSummary {
            events_bytes,
            updated_ms: fallback_ms,
            auto_title: None,
            event_count: 0,
            run_count: 0,
            epoch_count: 0,
            last_model: None,
            disk_status: SessionStatus::Empty,
            pause_reason: None,
        };
    }
    let mut run_count = 0usize;
    let mut handoffs = 0usize;
    let mut auto_title: Option<String> = None;
    let mut last_model: Option<String> = None;
    let mut last_user_run: Option<usize> = None;

    for e in events {
        match e.kind.as_str() {
            "user" => {
                run_count += 1;
                last_user_run = Some(e.run);
                if auto_title.is_none() {
                    if let Some(text) = e.data["text"].as_str() {
                        let first = text
                            .lines()
                            .find(|l| !l.trim().is_empty())
                            .unwrap_or("")
                            .trim();
                        if !first.is_empty() {
                            let (short, truncated) = truncate_utf8_bytes(first, 80);
                            auto_title = Some(if truncated {
                                format!("{short}…")
                            } else {
                                short.to_owned()
                            });
                        }
                    }
                }
                if let Some(m) = e.data["profile"]["model"].as_str() {
                    if !m.is_empty() {
                        last_model = Some(m.to_owned());
                    }
                }
            }
            "model_request" => {
                if let Some(m) = e.data["model"].as_str() {
                    if !m.is_empty() {
                        last_model = Some(m.to_owned());
                    }
                }
            }
            "handoff" => {
                handoffs += 1;
            }
            _ => {}
        }
    }

    let updated_ms = events.last().map(|e| e.ms).unwrap_or(fallback_ms);
    let epoch_count = if run_count == 0 && handoffs == 0 {
        0
    } else {
        1 + handoffs
    };

    let (disk_status, pause_reason) = if let Some(last_run) = last_user_run {
        let mut finished = false;
        let mut paused: Option<Option<String>> = None;
        for e in events.iter().filter(|e| e.run == last_run) {
            match e.kind.as_str() {
                "model_response" if e.data["final_text"].as_str().is_some() => {
                    finished = true;
                    paused = None;
                }
                "paused" => {
                    paused = Some(e.data["reason"].as_str().map(str::to_owned));
                }
                "model_request" | "steer" => {
                    paused = None;
                }
                _ => {}
            }
        }
        if finished {
            (SessionStatus::Done, None)
        } else if let Some(reason) = paused {
            (SessionStatus::Paused, reason)
        } else {
            (SessionStatus::Interrupted, None)
        }
    } else {
        (SessionStatus::Empty, None)
    };

    CachedJournalSummary {
        events_bytes,
        updated_ms,
        auto_title,
        event_count: events.len(),
        run_count,
        epoch_count,
        last_model,
        disk_status,
        pause_reason,
    }
}

fn load_session_summary(
    dir: &Path,
    name: &str,
    current_name: Option<&str>,
    children: Vec<String>,
) -> SessionSummary {
    let mut meta = read_meta_file(dir);
    let is_locked = probe_session_locked(dir);
    let events_bytes = fs::metadata(dir.join("events.jsonl"))
        .map(|m| m.len())
        .unwrap_or(0);
    let created_ms = if meta.created_ms > 0 {
        meta.created_ms
    } else {
        file_mtime_ms(dir)
    };
    let branch = read_branch_info(dir);

    let cache = match meta.cache.as_ref() {
        Some(c) if c.events_bytes == events_bytes => c.clone(),
        _ => {
            let computed = compute_journal_summary(dir, events_bytes, created_ms);
            if !is_locked {
                meta.created_ms = created_ms;
                meta.cache = Some(computed.clone());
                let _ = write_meta_file(dir, &meta);
            }
            computed
        }
    };

    let status = if is_locked
        && matches!(
            cache.disk_status,
            SessionStatus::Interrupted | SessionStatus::Paused
        ) {
        SessionStatus::Running
    } else {
        cache.disk_status
    };

    let display_title = meta
        .title
        .clone()
        .or_else(|| cache.auto_title.clone())
        .unwrap_or_else(|| name.to_owned());

    SessionSummary {
        name: name.to_owned(),
        title: meta.title,
        auto_title: cache.auto_title,
        display_title,
        status,
        pause_reason: cache.pause_reason,
        pinned: meta.pinned,
        archived: meta.archived,
        is_current: current_name == Some(name),
        is_locked,
        created_ms,
        updated_ms: cache.updated_ms.max(created_ms),
        event_count: cache.event_count,
        run_count: cache.run_count,
        epoch_count: cache.epoch_count,
        last_model: cache.last_model,
        disk_bytes: dir_size_bytes(dir),
        branch,
        children,
    }
}

pub fn child_branches_by_event(root: &Path, parent: &str) -> BTreeMap<usize, Vec<String>> {
    let mut map: BTreeMap<usize, Vec<String>> = BTreeMap::new();
    let base = sessions_root(root);
    let Ok(entries) = fs::read_dir(&base) else {
        return map;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let Some(info) = read_branch_info(&dir) else {
            continue;
        };
        if info.parent_session == parent {
            map.entry(info.fork_event).or_default().push(info.session);
        }
    }
    for names in map.values_mut() {
        names.sort();
        names.dedup();
    }
    map
}

pub fn list_sessions(root: &Path, include_archived: bool) -> Result<Vec<SessionSummary>, String> {
    let base = sessions_root(root);
    if !base.is_dir() {
        return Ok(Vec::new());
    }
    let current = read_last_session(root);
    let mut names = Vec::new();
    let mut children_map: BTreeMap<String, Vec<String>> = BTreeMap::new();

    for entry in fs::read_dir(&base).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if validate_session_name(&name).is_err() {
            continue;
        }
        if let Some(info) = read_branch_info(&path) {
            children_map
                .entry(info.parent_session)
                .or_default()
                .push(name.clone());
        }
        names.push((name, path));
    }
    for kids in children_map.values_mut() {
        kids.sort();
    }

    let mut out = Vec::new();
    for (name, path) in names {
        let kids = children_map.remove(&name).unwrap_or_default();
        let summary = load_session_summary(&path, &name, current.as_deref(), kids);
        if include_archived || !summary.archived {
            out.push(summary);
        }
    }

    out.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| b.updated_ms.cmp(&a.updated_ms))
            .then_with(|| a.name.cmp(&b.name))
    });
    Ok(out)
}

pub fn order_session_tree(sessions: Vec<SessionSummary>) -> Vec<SessionTreeRow> {
    let present: HashSet<String> = sessions.iter().map(|s| s.name.clone()).collect();
    let mut by_name: BTreeMap<String, SessionSummary> = BTreeMap::new();
    let mut order: Vec<String> = Vec::with_capacity(sessions.len());
    for s in sessions {
        order.push(s.name.clone());
        by_name.insert(s.name.clone(), s);
    }

    let mut children_of: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut roots: Vec<String> = Vec::new();
    for name in &order {
        let parent = by_name
            .get(name)
            .and_then(|s| s.branch.as_ref())
            .map(|b| b.parent_session.as_str())
            .filter(|p| *p != name.as_str() && present.contains(*p));
        if let Some(p) = parent {
            children_of.entry(p.to_owned()).or_default().push(name.clone());
        } else {
            roots.push(name.clone());
        }
    }

    let mut out = Vec::with_capacity(order.len());
    let mut visited = HashSet::new();

    fn visit(
        name: &str,
        depth: usize,
        is_last: bool,
        by_name: &mut BTreeMap<String, SessionSummary>,
        children_of: &BTreeMap<String, Vec<String>>,
        visited: &mut HashSet<String>,
        out: &mut Vec<SessionTreeRow>,
    ) {
        if !visited.insert(name.to_owned()) {
            return;
        }
        let Some(summary) = by_name.remove(name) else {
            return;
        };
        out.push(SessionTreeRow {
            summary,
            depth,
            is_last_sibling: is_last,
        });
        if let Some(kids) = children_of.get(name) {
            let count = kids.len();
            for (idx, kid) in kids.iter().enumerate() {
                visit(
                    kid,
                    depth + 1,
                    idx + 1 == count,
                    by_name,
                    children_of,
                    visited,
                    out,
                );
            }
        }
    }

    let root_count = roots.len();
    for (idx, root_name) in roots.iter().enumerate() {
        visit(
            root_name,
            0,
            idx + 1 == root_count,
            &mut by_name,
            &children_of,
            &mut visited,
            &mut out,
        );
    }
    // Any remaining nodes (in case of a cycle in hand-edited branch.json) are appended at root.
    for name in order {
        if by_name.contains_key(&name) {
            visit(&name, 0, true, &mut by_name, &children_of, &mut visited, &mut out);
        }
    }
    out
}

pub fn show_session(root: &Path, name: &str) -> Result<SessionDetail, String> {
    let dir = session_dir_checked(root, name)?;
    if !dir.is_dir() {
        return Err(format!("Session `{name}` does not exist."));
    }
    let current = read_last_session(root);
    let children: Vec<String> = child_branches_by_event(root, name)
        .into_values()
        .flatten()
        .collect();
    let summary = load_session_summary(&dir, name, current.as_deref(), children);

    let blobs_dir = dir.join("blobs");
    let mut blob_count = 0usize;
    let mut blob_bytes = 0u64;
    if let Ok(entries) = fs::read_dir(&blobs_dir) {
        for entry in entries.flatten() {
            if let Ok(meta) = entry.metadata() {
                if meta.is_file() {
                    blob_count += 1;
                    blob_bytes = blob_bytes.saturating_add(meta.len());
                }
            }
        }
    }

    let events = if dir.join("events.jsonl").is_file() {
        read_events(&dir).map(|(ev, _)| ev).unwrap_or_default()
    } else {
        Vec::new()
    };

    let mut last_profile: Option<Value> = None;
    let mut epochs: Vec<EpochBreakdown> = if events.is_empty() {
        Vec::new()
    } else {
        vec![EpochBreakdown {
            epoch: 0,
            turns: 0,
            steps: 0,
            trigger: None,
            seed_bytes: None,
        }]
    };
    for e in &events {
        match e.kind.as_str() {
            "user" => {
                if e.data.get("profile").is_some_and(|v| !v.is_null()) {
                    last_profile = Some(e.data["profile"].clone());
                }
            }
            "model_request" => {
                if let Some(ep) = epochs.last_mut() {
                    ep.turns += 1;
                }
            }
            "tool_result" => {
                if let Some(ep) = epochs.last_mut() {
                    ep.steps += 1;
                }
            }
            "handoff" => {
                let epoch = e.data["epoch"].as_u64().unwrap_or(epochs.len() as u64) as usize;
                epochs.push(EpochBreakdown {
                    epoch,
                    turns: 0,
                    steps: 0,
                    trigger: e.data["trigger"].as_str().map(str::to_owned),
                    seed_bytes: e.data["seed_bytes"].as_u64(),
                });
            }
            _ => {}
        }
    }

    Ok(SessionDetail {
        summary,
        blob_count,
        blob_bytes,
        last_profile,
        epochs,
    })
}

/// Lightweight existence probe for callers that only need to know whether a
/// durable session can be reopened (ACP `session/resume`).
pub fn session_exists(root: &Path, name: &str) -> bool {
    session_dir_checked(root, name).map(|dir| dir.is_dir()).unwrap_or(false)
}

pub fn create_session(
    root: &Path,
    name: Option<&str>,
    prefix: Option<&str>,
    title: Option<&str>,
    set_last: bool,
) -> Result<SessionSummary, String> {
    let target_name = match name {
        Some(n) => {
            validate_session_name(n)?;
            let dir = sessions_root(root).join(n);
            if dir.exists() {
                return Err(format!("Session `{n}` already exists."));
            }
            n.to_owned()
        }
        None => generate_session_name(root, prefix)?,
    };
    let dir = session_dir_checked(root, &target_name)?;
    fs::create_dir_all(dir.join("blobs")).map_err(|e| e.to_string())?;
    let events_path = dir.join("events.jsonl");
    if !events_path.exists() {
        fs::File::create(&events_path).map_err(|e| e.to_string())?;
    }
    let clean_title = title
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let created = now_ms();
    let meta = SessionMetaFile {
        title: clean_title,
        created_ms: created,
        pinned: false,
        archived: false,
        cache: Some(CachedJournalSummary {
            events_bytes: 0,
            updated_ms: created,
            auto_title: None,
            event_count: 0,
            run_count: 0,
            epoch_count: 0,
            last_model: None,
            disk_status: SessionStatus::Empty,
            pause_reason: None,
        }),
    };
    write_meta_file(&dir, &meta)?;
    if set_last {
        write_last_session(root, &target_name)?;
    }
    let current = read_last_session(root);
    Ok(load_session_summary(&dir, &target_name, current.as_deref(), Vec::new()))
}

pub fn update_session_meta(
    root: &Path,
    name: &str,
    patch: MetaPatch,
) -> Result<SessionSummary, String> {
    let dir = session_dir_checked(root, name)?;
    if !dir.is_dir() {
        return Err(format!("Session `{name}` does not exist."));
    }
    let mut meta = read_meta_file(&dir);
    if meta.created_ms == 0 {
        meta.created_ms = file_mtime_ms(&dir).max(now_ms());
    }
    if let Some(title_opt) = patch.title {
        meta.title = title_opt
            .map(|t| t.trim().to_owned())
            .filter(|t| !t.is_empty());
    }
    if let Some(pinned) = patch.pinned {
        meta.pinned = pinned;
    }
    if let Some(archived) = patch.archived {
        meta.archived = archived;
    }
    write_meta_file(&dir, &meta)?;
    let current = read_last_session(root);
    let children: Vec<String> = child_branches_by_event(root, name)
        .into_values()
        .flatten()
        .collect();
    Ok(load_session_summary(&dir, name, current.as_deref(), children))
}

pub fn rename_session(root: &Path, old: &str, new: &str) -> Result<SessionSummary, String> {
    validate_session_name(old)?;
    validate_session_name(new)?;
    if old == new {
        return Err("New session name must differ from the current name.".to_owned());
    }
    let old_dir = session_dir_checked(root, old)?;
    let new_dir = session_dir_checked(root, new)?;
    if !old_dir.is_dir() {
        return Err(format!("Session `{old}` does not exist."));
    }
    if new_dir.exists() {
        return Err(format!("Session `{new}` already exists."));
    }
    if probe_session_locked(&old_dir) {
        return Err(format!("Session `{old}` is currently locked by an active process."));
    }
    fs::rename(&old_dir, &new_dir)
        .map_err(|e| format!("Failed to rename session `{old}` to `{new}`: {e}"))?;
    if let Some(parent) = new_dir.parent() {
        let _ = sync_dir(parent);
    }

    // Update this session's own branch.json if it is a branch.
    if let Some(mut info) = read_branch_info(&new_dir) {
        info.session = new.to_owned();
        if let Ok(bytes) = serde_json::to_vec_pretty(&info) {
            let _ = atomic_write_durable(&new_dir.join("branch.json"), &bytes);
        }
    }

    // Update parent_session in direct child branches.
    let base = sessions_root(root);
    if let Ok(entries) = fs::read_dir(&base) {
        for entry in entries.flatten() {
            let child_dir = entry.path();
            if !child_dir.is_dir() {
                continue;
            }
            if let Some(mut info) = read_branch_info(&child_dir) {
                if info.parent_session == old {
                    info.parent_session = new.to_owned();
                    if let Ok(bytes) = serde_json::to_vec_pretty(&info) {
                        let _ = atomic_write_durable(&child_dir.join("branch.json"), &bytes);
                    }
                }
            }
        }
    }

    if read_last_session(root).as_deref() == Some(old) {
        write_last_session(root, new)?;
    }

    let current = read_last_session(root);
    let children: Vec<String> = child_branches_by_event(root, new)
        .into_values()
        .flatten()
        .collect();
    Ok(load_session_summary(&new_dir, new, current.as_deref(), children))
}

pub fn delete_session(root: &Path, name: &str, force: bool) -> Result<DeleteReport, String> {
    let dir = session_dir_checked(root, name)?;
    if !dir.is_dir() {
        return Err(format!("Session `{name}` does not exist."));
    }
    if probe_session_locked(&dir) {
        return Err(format!("Session `{name}` is currently locked by an active process."));
    }
    let current = read_last_session(root);
    let summary = load_session_summary(&dir, name, current.as_deref(), Vec::new());
    if !force {
        if summary.pinned {
            return Err(format!(
                "Session `{name}` is pinned. Unpin it or pass --force to delete."
            ));
        }
        if matches!(
            summary.status,
            SessionStatus::Interrupted | SessionStatus::Paused
        ) {
            return Err(format!(
                "Session `{name}` has unfinished work ({}). Pass --force to delete.",
                summary.status.as_str()
            ));
        }
    }

    let freed_bytes = dir_size_bytes(&dir);
    fs::remove_dir_all(&dir)
        .map_err(|e| format!("Failed to delete session `{name}`: {e}"))?;

    let mut next_session = None;
    if current.as_deref() == Some(name) {
        let remaining = list_sessions(root, false)?;
        if let Some(first) = remaining.first() {
            write_last_session(root, &first.name)?;
            next_session = Some(first.name.clone());
        } else {
            clear_last_session(root);
        }
    }

    Ok(DeleteReport {
        deleted: name.to_owned(),
        freed_bytes,
        next_session,
    })
}

pub fn storage_bytes(root: &Path) -> u64 {
    let sh_dir = resolved_root(root).join(".sourceharness");
    if sh_dir.is_dir() {
        dir_size_bytes(&sh_dir)
    } else {
        0
    }
}

pub fn prune_sessions(root: &Path, opts: PruneOptions) -> Result<PruneReport, String> {
    let has_session_filter = opts.older_than_days.is_some()
        || opts.keep_recent.is_some()
        || opts.empty_only
        || opts.archived_only;
    if !has_session_filter && !opts.gc_shared_blobs && !opts.prune_request_blobs {
        return Err(
            "Specify at least one prune criterion (--days, --keep, --empty, --archived-only, --gc-blobs, or --prune-requests)."
                .to_owned(),
        );
    }

    let mut deleted_sessions = Vec::new();
    let mut freed_session_bytes = 0u64;

    if has_session_filter {
        let all = list_sessions(root, true)?;
        let mut by_recent = all.clone();
        by_recent.sort_by(|a, b| b.updated_ms.cmp(&a.updated_ms).then_with(|| a.name.cmp(&b.name)));
        let protected: HashSet<String> = opts
            .keep_recent
            .map(|n| by_recent.iter().take(n).map(|s| s.name.clone()).collect())
            .unwrap_or_default();
        let now = now_ms();
        let cutoff_ms = opts.older_than_days.map(|d| d.saturating_mul(86_400_000));

        for s in &all {
            if s.pinned || s.is_locked || protected.contains(&s.name) {
                continue;
            }
            if opts.archived_only && !s.archived {
                continue;
            }
            if opts.empty_only && s.status != SessionStatus::Empty {
                continue;
            }
            if let Some(min_age) = cutoff_ms {
                if now.saturating_sub(s.updated_ms) < min_age {
                    continue;
                }
            }
            deleted_sessions.push(s.name.clone());
            freed_session_bytes = freed_session_bytes.saturating_add(s.disk_bytes);
            if !opts.dry_run {
                delete_session(root, &s.name, true)?;
            }
        }
    }

    let excluded: HashSet<&str> = if opts.dry_run {
        deleted_sessions.iter().map(String::as_str).collect()
    } else {
        HashSet::new()
    };

    let mut pruned_request_blobs = 0usize;
    let mut freed_request_blob_bytes = 0u64;
    if opts.prune_request_blobs {
        let (count, bytes) = prune_model_request_blobs(root, &excluded, opts.dry_run)?;
        pruned_request_blobs = count;
        freed_request_blob_bytes = bytes;
    }

    let mut pruned_shared_blobs = 0usize;
    let mut freed_shared_blob_bytes = 0u64;
    let mut pruned_local_blobs = 0usize;
    let mut freed_local_blob_bytes = 0u64;
    if opts.gc_shared_blobs {
        let gc = gc_orphan_blobs(root, &excluded, opts.dry_run)?;
        pruned_shared_blobs = gc.shared_blobs;
        freed_shared_blob_bytes = gc.shared_bytes;
        pruned_local_blobs = gc.local_blobs;
        freed_local_blob_bytes = gc.local_bytes;
    }

    Ok(PruneReport {
        dry_run: opts.dry_run,
        deleted_sessions,
        freed_session_bytes,
        pruned_shared_blobs,
        freed_shared_blob_bytes,
        pruned_local_blobs,
        freed_local_blob_bytes,
        pruned_request_blobs,
        freed_request_blob_bytes,
    })
}

/// Removes archived full-prefix `model_request.input` blobs from unlocked sessions
/// while preserving every blob referenced by checkpoints, artifacts, manifests, or
/// tool results so replay, resume, branching, and rollback remain intact.
fn prune_model_request_blobs(
    root: &Path,
    excluded_sessions: &HashSet<&str>,
    dry_run: bool,
) -> Result<(usize, u64), String> {
    let base = sessions_root(root);
    if !base.is_dir() {
        return Ok((0, 0));
    }
    let mut pruned = 0usize;
    let mut freed = 0u64;
    for entry in fs::read_dir(&base).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str() {
            if excluded_sessions.contains(name) {
                continue;
            }
        }
        if probe_session_locked(&dir) {
            continue;
        }
        let Ok((events, _)) = read_events(&dir) else {
            continue;
        };
        let mut protected = HashSet::new();
        let mut req_hashes = HashSet::new();
        for ev in &events {
            if ev.kind == "model_request" {
                if let Some(h) = ev.data.get("input").and_then(Value::as_str) {
                    if is_sha256_hex(h) {
                        req_hashes.insert(h.to_owned());
                    }
                }
            } else {
                collect_hashes_in_value(&ev.data, &mut protected);
            }
        }
        let blobs_dir = dir.join("blobs");
        for hash in req_hashes {
            if protected.contains(&hash) {
                continue;
            }
            let path = blobs_dir.join(&hash);
            if !path.is_file() {
                continue;
            }
            let len = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if !dry_run {
                fs::remove_file(&path).map_err(|e| e.to_string())?;
            }
            pruned += 1;
            freed = freed.saturating_add(len);
        }
    }
    Ok((pruned, freed))
}

/// Keep only the newest `keep` full-input snapshots for the live session. Every
/// request stores a copy of the growing `cp.input`; on a 120-round run those
/// copies dominated disk use even after old tool output was folded. Replay does
/// not depend on old request bodies (responses and tool results carry what the
/// checkpoint rebuilds), so the tail is enough for debugging the latest turns.
#[cfg(test)]
pub(super) fn prune_request_blobs_for_session(dir: &Path, keep: usize) -> Result<usize, String> {
    let (events, _) = read_events(dir)?;
    prune_request_blobs_for_events(dir, &events, keep)
}

pub(super) fn prune_request_blobs_for_events(dir: &Path, events: &[Event], keep: usize) -> Result<usize, String> {
    let mut requests: Vec<String> = Vec::new();
    for event in events {
        if event.kind == "model_request" {
            if let Some(hash) = event.data.get("input").and_then(Value::as_str) {
                if is_sha256_hex(hash) { requests.push(hash.to_owned()); }
            }
        }
    }
    if requests.len() <= keep { return Ok(0); }
    let mut protected = HashSet::new();
    for event in events {
        if event.kind != "model_request" {
            collect_hashes_in_value(&event.data, &mut protected);
        }
    }
    let blobs = dir.join("blobs");
    let mut pruned = 0usize;
    for hash in &requests[..requests.len() - keep] {
        if protected.contains(hash) { continue; }
        let path = blobs.join(hash);
        if fs::remove_file(&path).is_ok() { pruned += 1; }
    }
    Ok(pruned)
}

/// Refresh the on-disk summary while the session lock is held. `list_sessions`
/// already recomputes for the UI, but `meta.json` stayed at `event_count: 0`
/// for a 1222-event run because the write-back was skipped for locked sessions
/// and the run never refreshed it. This is called from the session loop.
pub(super) fn sync_session_meta(dir: &Path, events: &[Event]) -> Result<(), String> {
    let events_bytes = fs::metadata(dir.join("events.jsonl")).map(|m| m.len()).unwrap_or(0);
    let mut meta = read_meta_file(dir);
    let created = if meta.created_ms > 0 { meta.created_ms } else { file_mtime_ms(dir).max(now_ms()) };
    meta.created_ms = created;
    meta.cache = Some(summarize_events(events, events_bytes, now_ms()));
    write_meta_file(dir, &meta)
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn collect_hashes_in_value(val: &Value, out: &mut HashSet<String>) {
    match val {
        Value::String(s) if is_sha256_hex(s) => {
            out.insert(s.clone());
        }
        Value::Array(arr) => {
            for item in arr {
                collect_hashes_in_value(item, out);
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                collect_hashes_in_value(v, out);
            }
        }
        _ => {}
    }
}

/// Fields whose value is a stored manifest (`path -> content hash`).
const MANIFEST_KEYS: [&str; 6] = [
    "workspace_revision",
    "workspace_revision_at_start",
    "before_workspace_revision",
    "base_revision",
    "head_revision",
    "merged_revision",
];

/// Every hash a surviving session, branch, worker or manifest can still ask for.
///
/// Building this set is fail-closed: an unreadable journal, branch file, worker
/// record or reachable manifest aborts the whole pass. A silently skipped source
/// would shrink the set and let the sweep delete content rollback still needs.
struct Reachability {
    hashes: HashSet<String>,
    /// Manifest hash -> blob stores that may hold it. Blobs are per session
    /// (`get_blob` never searches another session's store), so keeping only the
    /// hash would lose the one place the manifest can be read from.
    manifests: HashMap<String, Vec<PathBuf>>,
}

impl Reachability {
    fn new() -> Self {
        Self { hashes: HashSet::new(), manifests: HashMap::new() }
    }

    fn note_manifest(&mut self, hash: &str, stores: &[PathBuf]) {
        if !is_sha256_hex(hash) {
            return;
        }
        self.hashes.insert(hash.to_owned());
        let slot = self.manifests.entry(hash.to_owned()).or_default();
        for store in stores {
            if !slot.contains(store) {
                slot.push(store.clone());
            }
        }
    }
}

/// Blob stores a journal may read from: its own, then the workspace store.
fn journal_stores(dir: &Path) -> Vec<PathBuf> {
    let mut stores = vec![dir.join("blobs")];
    let shared = super::journal::shared_blobs_dir(dir);
    if !stores.contains(&shared) {
        stores.push(shared);
    }
    stores
}

/// Read a blob reachability depends on. Missing or corrupt is fatal: the sweep
/// would not know what the manifest referenced.
fn read_stored_blob(stores: &[PathBuf], hash: &str) -> Result<Vec<u8>, String> {
    for store in stores {
        let path = store.join(hash);
        match fs::read(&path) {
            Ok(bytes) => {
                if crate::session::journal::revision(&bytes) != hash {
                    return Err(format!("blob `{}` does not match its hash {hash}", path.display()));
                }
                return Ok(bytes);
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(format!("{}: {err}", path.display())),
        }
    }
    let tried: Vec<String> = stores.iter().map(|store| store.display().to_string()).collect();
    Err(format!("reachable manifest {hash} is missing from {}", tried.join(", ")))
}

/// Sessions that still exist. A missing `sessions` directory is an empty
/// workspace, not an error.
fn session_names(sh_dir: &Path) -> Result<Vec<String>, String> {
    let base = sh_dir.join("sessions");
    let entries = match fs::read_dir(&base) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(format!("{}: {err}", base.display())),
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|err| format!("{}: {err}", base.display()))?;
        if !entry.path().is_dir() {
            continue;
        }
        if let Some(name) = entry.file_name().to_str() {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

fn read_events_strict(dir: &Path) -> Result<Vec<Event>, String> {
    let path = dir.join("events.jsonl");
    match fs::metadata(&path) {
        Ok(_) => read_events(dir).map(|(events, _)| events).map_err(|err| format!("{}: {err}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(format!("{}: {err}", path.display())),
    }
}

fn read_branch_strict(dir: &Path) -> Result<Option<BranchInfo>, String> {
    let path = dir.join("branch.json");
    match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map(Some).map_err(|err| format!("{}: {err}", path.display())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("{}: {err}", path.display())),
    }
}

fn read_worker_base_revision(sh_dir: &Path) -> Result<Option<String>, String> {
    let path = sh_dir.join("worker.json");
    match fs::read(&path) {
        Ok(bytes) => {
            let info: super::merge::WorkerInfo =
                serde_json::from_slice(&bytes).map_err(|err| format!("{}: {err}", path.display()))?;
            Ok(Some(info.base_revision))
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(format!("{}: {err}", path.display())),
    }
}

fn mark_journal(reachable: &mut Reachability, dir: &Path) -> Result<(), String> {
    let stores = journal_stores(dir);
    if let Some(info) = read_branch_strict(dir)? {
        reachable.note_manifest(&info.workspace_revision, &stores);
    }
    for event in read_events_strict(dir)? {
        collect_hashes_in_value(&event.data, &mut reachable.hashes);
        for key in MANIFEST_KEYS {
            if let Some(hash) = event.data.get(key).and_then(Value::as_str) {
                reachable.note_manifest(hash, &stores);
            }
        }
    }
    Ok(())
}

fn mark_reachability(root: &Path, excluded_sessions: &HashSet<&str>) -> Result<Reachability, String> {
    let sh_dir = resolved_root(root).join(".sourceharness");
    let mut reachable = Reachability::new();
    for name in session_names(&sh_dir)? {
        if excluded_sessions.contains(name.as_str()) {
            continue;
        }
        mark_journal(&mut reachable, &sh_dir.join("sessions").join(&name))?;
    }

    // `orch-*` worker roots are read-only here. A worker can hold its own
    // workspace lock without holding this one, so the main pass must never
    // delete inside a worker workspace; it only keeps alive the base manifest
    // `spawn_worker` wrote into the workspace store.
    let batches = match fs::read_dir(&sh_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            expand_manifests(&mut reachable)?;
            return Ok(reachable);
        }
        Err(err) => return Err(format!("{}: {err}", sh_dir.display())),
    };
    for batch in batches {
        let batch = batch.map_err(|err| format!("{}: {err}", sh_dir.display()))?;
        let name = batch.file_name().to_string_lossy().into_owned();
        if !name.starts_with("orch-") || !batch.path().is_dir() {
            continue;
        }
        for worker in fs::read_dir(batch.path()).map_err(|err| format!("{}: {err}", batch.path().display()))? {
            let worker = worker.map_err(|err| format!("{}: {err}", batch.path().display()))?;
            let worker_sh = worker.path().join(".sourceharness");
            if !worker_sh.is_dir() {
                continue;
            }
            if let Some(base) = read_worker_base_revision(&worker_sh)? {
                let mut stores = vec![sh_dir.join("blobs")];
                let own = worker_sh.join("blobs");
                if !stores.contains(&own) {
                    stores.push(own);
                }
                reachable.note_manifest(&base, &stores);
            }
            let worker_sessions = worker_sh.join("sessions");
            let entries = match fs::read_dir(&worker_sessions) {
                Ok(entries) => entries,
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(err) => return Err(format!("{}: {err}", worker_sessions.display())),
            };
            for entry in entries {
                let entry = entry.map_err(|err| format!("{}: {err}", worker_sessions.display()))?;
                if entry.path().is_dir() {
                    mark_journal(&mut reachable, &entry.path())?;
                }
            }
        }
    }
    expand_manifests(&mut reachable)?;
    Ok(reachable)
}

/// Expand manifest blobs so the file content hashes they name stay live.
fn expand_manifests(reachable: &mut Reachability) -> Result<(), String> {
    let manifests = std::mem::take(&mut reachable.manifests);
    for (hash, stores) in manifests {
        let bytes = read_stored_blob(&stores, &hash)?;
        let entries: BTreeMap<String, String> = serde_json::from_slice(&bytes)
            .map_err(|err| format!("manifest {hash} is not a path -> revision map: {err}"))?;
        if let Some((path, value)) = entries.iter().find(|(_, value)| !is_sha256_hex(value)) {
            return Err(format!("manifest {hash} points `{path}` at `{value}`, which is not a revision"));
        }
        reachable.hashes.extend(entries.into_values());
    }
    Ok(())
}

#[derive(Default)]
struct GcReport {
    shared_blobs: usize,
    shared_bytes: u64,
    local_blobs: usize,
    local_bytes: u64,
}

/// Delete everything in one blob store the reachable set does not name.
fn sweep_store(store: &Path, reachable: &HashSet<String>, dry_run: bool) -> Result<(usize, u64), String> {
    let entries = match fs::read_dir(store) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok((0, 0)),
        Err(err) => return Err(format!("{}: {err}", store.display())),
    };
    let (mut count, mut freed) = (0usize, 0u64);
    for entry in entries {
        let entry = entry.map_err(|err| format!("{}: {err}", store.display()))?;
        let path = entry.path();
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(format!("{}: {err}", path.display())),
        };
        if !meta.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if reachable.contains(&name) {
            continue;
        }
        // Temp files a crash left behind are orphans too: they are not named
        // after a hash, so nothing can ever reference them.
        if !dry_run {
            super::journal::remove_file_retry(&path).map_err(|err| format!("{}: {err}", path.display()))?;
        }
        count += 1;
        freed = freed.saturating_add(meta.len());
    }
    Ok((count, freed))
}

/// Reclaim every blob no surviving record names: the workspace store plus each
/// unlocked session store. `--gc-blobs` covers both.
fn gc_orphan_blobs(root: &Path, excluded_sessions: &HashSet<&str>, dry_run: bool) -> Result<GcReport, String> {
    let sh_dir = resolved_root(root).join(".sourceharness");
    if !sh_dir.is_dir() {
        return Ok(GcReport::default());
    }
    // Sweeping deletes content other records still point at, so it runs against
    // a set computed while nothing can write. `Session::open` holds the
    // workspace lock for its whole lifetime and the merge paths take it too; a
    // dry run deletes nothing and may report advisably when the lock is busy.
    let _guard = match super::lock::acquire(&sh_dir.join("workspace.lock"), super::lock::GC_WAIT) {
        Ok(guard) => Some(guard),
        Err(err) if dry_run => {
            eprintln!(
                "source_harness: GC ran without the workspace lock ({}); the report is advisory",
                err.describe()
            );
            None
        }
        Err(err) => {
            return Err(format!(
                "Reclaiming blobs needs exclusive access to the workspace: {}. Close the running session first.",
                err.describe()
            ))
        }
    };
    let names = session_names(&sh_dir)?;
    // The lock is what proves no session can be writing; this probe is a second
    // opinion for the case where a journal lock outlives it. Only a pass that
    // actually holds the lock may refuse over it: a dry run deletes nothing and
    // reports advisably, which is exactly when a user wants to look inside a
    // workspace that is in use.
    if _guard.is_some() {
        for name in &names {
            if excluded_sessions.contains(name.as_str()) {
                continue;
            }
            if probe_session_locked(&sh_dir.join("sessions").join(name)) {
                return Err(format!("Session `{name}` is open; close it before reclaiming blobs."));
            }
        }
    }

    let reachable = mark_reachability(root, excluded_sessions)?;
    let mut report = GcReport::default();
    let (shared_blobs, shared_bytes) = sweep_store(&sh_dir.join("blobs"), &reachable.hashes, dry_run)?;
    report.shared_blobs = shared_blobs;
    report.shared_bytes = shared_bytes;
    for name in &names {
        if excluded_sessions.contains(name.as_str()) {
            continue;
        }
        let store = sh_dir.join("sessions").join(name).join("blobs");
        let (blobs, bytes) = sweep_store(&store, &reachable.hashes, dry_run)?;
        report.local_blobs += blobs;
        report.local_bytes = report.local_bytes.saturating_add(bytes);
    }
    Ok(report)
}

pub fn export_session(root: &Path, name: &str, format: ExportFormat) -> Result<String, String> {
    let dir = session_dir_checked(root, name)?;
    if !dir.is_dir() {
        return Err(format!("Session `{name}` does not exist."));
    }
    let detail = show_session(root, name)?;
    let events = if dir.join("events.jsonl").is_file() {
        read_events(&dir)?.0
    } else {
        Vec::new()
    };

    let mut transcript: Vec<Value> = Vec::new();
    let mut run_idx = 0usize;
    for e in &events {
        match e.kind.as_str() {
            "user" => {
                run_idx += 1;
                transcript.push(json!({
                    "kind": "user",
                    "seq": e.seq,
                    "ms": e.ms,
                    "run": run_idx,
                    "text": e.data["text"].as_str().unwrap_or(""),
                }));
            }
            "steer" => {
                transcript.push(json!({
                    "kind": "steer",
                    "seq": e.seq,
                    "ms": e.ms,
                    "text": e.data["text"].as_str().unwrap_or(""),
                }));
            }
            "tool_result" | "tool_skipped" | "tool_reconciled" => {
                transcript.push(json!({
                    "kind": "tool",
                    "seq": e.seq,
                    "ms": e.ms,
                    "name": e.data["name"].as_str().unwrap_or("tool"),
                    "status": e.data["status"].as_str().unwrap_or("unknown"),
                    "code": e.data["code"],
                    "elapsed_ms": e.data["elapsed_ms"].as_u64().unwrap_or(0),
                    "result_ref": e.data["result_ref"],
                }));
            }
            "handoff" => {
                transcript.push(json!({
                    "kind": "handoff",
                    "seq": e.seq,
                    "ms": e.ms,
                    "epoch": e.data["epoch"].as_u64().unwrap_or(0),
                    "trigger": e.data["trigger"].as_str().unwrap_or("handoff"),
                    "seed_bytes": e.data["seed_bytes"].as_u64().unwrap_or(0),
                }));
            }
            "paused" => {
                transcript.push(json!({
                    "kind": "paused",
                    "seq": e.seq,
                    "ms": e.ms,
                    "reason": e.data["reason"].as_str().unwrap_or("PAUSED"),
                    "round": e.data["round"].as_u64().unwrap_or(0),
                }));
            }
            "model_response" => {
                if let Some(text) = e.data["final_text"].as_str() {
                    transcript.push(json!({
                        "kind": "assistant",
                        "seq": e.seq,
                        "ms": e.ms,
                        "round": e.data["round"].as_u64().unwrap_or(0),
                        "text": text,
                    }));
                }
            }
            _ => {}
        }
    }

    match format {
        ExportFormat::Json => serde_json::to_string_pretty(&json!({
            "session": detail.summary,
            "epochs": detail.epochs,
            "transcript": transcript,
        }))
        .map_err(|e| e.to_string()),
        ExportFormat::Markdown => {
            let s = &detail.summary;
            let mut md = String::new();
            md.push_str(&format!("# Session: {} (`{}`)\n\n", s.display_title, s.name));
            md.push_str(&format!(
                "- **Status**: `{}` · **Runs**: {} · **Epochs**: {} · **Events**: {}\n",
                s.status.as_str(),
                s.run_count,
                s.epoch_count,
                s.event_count
            ));
            if let Some(model) = &s.last_model {
                md.push_str(&format!("- **Model**: `{model}`\n"));
            }
            if let Some(branch) = &s.branch {
                md.push_str(&format!(
                    "- **Branched from**: `{}` at event `#{}`\n",
                    branch.parent_session, branch.fork_event
                ));
            }
            md.push('\n');

            for item in &transcript {
                match item["kind"].as_str().unwrap_or("") {
                    "user" => {
                        let r = item["run"].as_u64().unwrap_or(0);
                        let text = item["text"].as_str().unwrap_or("");
                        md.push_str(&format!("## User (Run #{r})\n\n{text}\n\n"));
                    }
                    "steer" => {
                        let text = item["text"].as_str().unwrap_or("");
                        md.push_str(&format!("> **Steer:** {text}\n\n"));
                    }
                    "tool" => {
                        let tool = item["name"].as_str().unwrap_or("tool");
                        let status = item["status"].as_str().unwrap_or("unknown");
                        let ms = item["elapsed_ms"].as_u64().unwrap_or(0);
                        let ref_tag = item["result_ref"]
                            .as_str()
                            .map(|r| format!(" ({r})"))
                            .unwrap_or_default();
                        md.push_str(&format!("- Tool `{tool}` → `{status}` ({ms}ms){ref_tag}\n"));
                    }
                    "handoff" => {
                        let ep = item["epoch"].as_u64().unwrap_or(0);
                        let trig = item["trigger"].as_str().unwrap_or("handoff");
                        let bytes = item["seed_bytes"].as_u64().unwrap_or(0);
                        md.push_str(&format!(
                            "\n---\n### Handoff → Epoch E{ep} (`{trig}`, seed {bytes}B)\n\n"
                        ));
                    }
                    "paused" => {
                        let reason = item["reason"].as_str().unwrap_or("PAUSED");
                        let round = item["round"].as_u64().unwrap_or(0);
                        md.push_str(&format!("\n> **Paused** at round {round}: `{reason}`\n\n"));
                    }
                    "assistant" => {
                        let text = item["text"].as_str().unwrap_or("");
                        md.push_str(&format!("\n## Assistant\n\n{text}\n\n"));
                    }
                    _ => {}
                }
            }
            Ok(md)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::journal::Journal;
    use crate::session::{branch_session, Options, Session};
    use crate::workspace::{WorkspaceConfig, WorkspaceContext};

    #[test]
    fn meta_cache_hits_when_events_bytes_match_and_invalidates_on_append() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut s = Session::open(dir.path(), "alpha", Options::default()).unwrap();
            s.journal
                .append(
                    1,
                    "user",
                    json!({"text": "First prompt line\nsecond line", "profile": {"model": "m-test"}}),
                )
                .unwrap();
            let out_hash = s.journal.store_json(&json!([])).unwrap();
            s.journal
                .append(1, "model_response", json!({"round": 1, "output": out_hash, "final_text": "All done"}))
                .unwrap();
        }

        let listed = list_sessions(dir.path(), false).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].name, "alpha");
        assert_eq!(listed[0].status, SessionStatus::Done);
        assert_eq!(listed[0].auto_title.as_deref(), Some("First prompt line"));
        assert_eq!(listed[0].last_model.as_deref(), Some("m-test"));
        assert_eq!(listed[0].run_count, 1);

        // Cache is persisted in meta.json.
        let sdir = dir.path().join(".sourceharness/sessions/alpha");
        let meta = read_meta_file(&sdir);
        assert!(meta.cache.is_some());
        let first_len = meta.cache.unwrap().events_bytes;
        assert!(first_len > 0);

        // Append an unfinished run -> cache invalidates and status becomes Interrupted.
        {
            let mut s = Session::open(dir.path(), "alpha", Options::default()).unwrap();
            s.journal
                .append(2, "user", json!({"text": "Second prompt"}))
                .unwrap();
        }
        let listed2 = list_sessions(dir.path(), false).unwrap();
        assert_eq!(listed2[0].status, SessionStatus::Interrupted);
        assert_eq!(listed2[0].run_count, 2);
        let meta2 = read_meta_file(&sdir);
        assert!(meta2.cache.unwrap().events_bytes > first_len);
    }

    #[test]
    fn probe_session_locked_detects_live_open_session() {
        let dir = tempfile::tempdir().unwrap();
        let session = Session::open(dir.path(), "live", Options::default()).unwrap();
        let sdir = dir.path().join(".sourceharness/sessions/live");
        assert!(probe_session_locked(&sdir));
        drop(session);
        assert!(!probe_session_locked(&sdir));
    }

    #[test]
    fn rename_updates_child_branches_and_last_session() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "v1\n").unwrap();
        {
            let mut s = Session::open(dir.path(), "main", Options::default()).unwrap();
            let ws_rev = crate::session::validation::save_workspace(&s.ctx, &s.journal).unwrap();
            s.journal
                .append(1, "user", json!({"text": "start", "workspace_revision_at_start": ws_rev}))
                .unwrap();
            s.journal
                .append(1, "model_response", json!({"round": 1, "final_text": "ok"}))
                .unwrap();
        }
        write_last_session(dir.path(), "main").unwrap();
        branch_session(dir.path(), "main", "child-exp", 1, None, false).unwrap();

        let renamed = rename_session(dir.path(), "main", "primary").unwrap();
        assert_eq!(renamed.name, "primary");
        assert_eq!(read_last_session(dir.path()).as_deref(), Some("primary"));
        let child_info = read_branch_info(&dir.path().join(".sourceharness/sessions/child-exp")).unwrap();
        assert_eq!(child_info.parent_session, "primary");
        let map = child_branches_by_event(dir.path(), "primary");
        assert_eq!(map.get(&1), Some(&vec!["child-exp".to_owned()]));
    }

    #[test]
    fn delete_respects_pin_and_force_and_advances_last_session() {
        let dir = tempfile::tempdir().unwrap();
        create_session(dir.path(), Some("s1"), None, Some("First"), true).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        create_session(dir.path(), Some("s2"), None, Some("Second"), true).unwrap();
        update_session_meta(dir.path(), "s2", MetaPatch { pinned: Some(true), ..Default::default() }).unwrap();

        assert!(delete_session(dir.path(), "s2", false).is_err());
        let report = delete_session(dir.path(), "s2", true).unwrap();
        assert_eq!(report.deleted, "s2");
        assert_eq!(report.next_session.as_deref(), Some("s1"));
        assert_eq!(read_last_session(dir.path()).as_deref(), Some("s1"));
    }

    #[test]
    fn prune_empty_and_gc_shared_blobs() {
        let dir = tempfile::tempdir().unwrap();
        create_session(dir.path(), Some("empty-one"), None, None, false).unwrap();
        create_session(dir.path(), Some("pinned-empty"), None, None, false).unwrap();
        update_session_meta(
            dir.path(),
            "pinned-empty",
            MetaPatch { pinned: Some(true), ..Default::default() },
        )
        .unwrap();

        // Seed an unreferenced blob in .sourceharness/blobs/
        let shared = dir.path().join(".sourceharness/blobs");
        let orphan_hash = crate::session::journal::put_blob(&shared, b"orphan data").unwrap();
        assert!(shared.join(&orphan_hash).is_file());

        let dry = prune_sessions(
            dir.path(),
            PruneOptions {
                empty_only: true,
                gc_shared_blobs: true,
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(dry.deleted_sessions, vec!["empty-one".to_owned()]);
        assert_eq!(dry.pruned_shared_blobs, 1);
        assert!(shared.join(&orphan_hash).is_file());

        let live = prune_sessions(
            dir.path(),
            PruneOptions {
                empty_only: true,
                gc_shared_blobs: true,
                dry_run: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(live.deleted_sessions, vec!["empty-one".to_owned()]);
        assert_eq!(live.pruned_shared_blobs, 1);
        assert!(!shared.join(&orphan_hash).is_file());
        assert!(dir.path().join(".sourceharness/sessions/pinned-empty").is_dir());
    }
    /// Session dir with a journal that nothing has written to yet.
    fn empty_session_dirs(root: &Path) -> PathBuf {
        let dir = root.join(".sourceharness/sessions/quiet");
        fs::create_dir_all(dir.join("blobs")).unwrap();
        dir
    }

    fn seed_blob(store: &Path, bytes: &[u8]) -> String {
        crate::session::journal::put_blob(store, bytes).unwrap()
    }

    #[test]
    fn gc_reclaims_orphans_in_unlocked_session_stores() {
        let root = tempfile::tempdir().unwrap();
        let dir = empty_session_dirs(root.path());
        let orphan = seed_blob(&dir.join("blobs"), b"orphan from an aborted checkpoint");
        let report = prune_sessions(
            root.path(),
            PruneOptions { gc_shared_blobs: true, dry_run: false, ..Default::default() },
        )
        .unwrap();
        assert_eq!(report.pruned_local_blobs, 1);
        assert!(report.freed_local_blob_bytes > 0);
        assert!(!dir.join("blobs").join(&orphan).is_file());
    }

    #[test]
    fn gc_keeps_file_content_a_reachable_manifest_names() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "kept\n").unwrap();
        let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
        let dir = root.path().join(".sourceharness/sessions/quiet");
        let mut journal = Journal::open(&dir).unwrap();
        let revision = crate::session::validation::save_workspace(&ctx, &journal).unwrap();
        journal
            .append(1, "user", json!({"text": "go", "workspace_revision_at_start": revision}))
            .unwrap();
        let content_hash = crate::session::journal::revision(b"kept\n");
        let blob = dir.join("blobs").join(&content_hash);
        assert!(blob.is_file());
        drop(journal);

        let report = prune_sessions(
            root.path(),
            PruneOptions { gc_shared_blobs: true, dry_run: false, ..Default::default() },
        )
        .unwrap();
        assert_eq!(report.pruned_local_blobs, 0, "a checkpointed file must stay reclaimable");
        assert!(blob.is_file());
        assert!(dir.join("blobs").join(&revision).is_file(), "the manifest itself must stay");
    }

    #[test]
    fn gc_aborts_without_deleting_when_a_journal_is_corrupt() {
        let root = tempfile::tempdir().unwrap();
        let dir = empty_session_dirs(root.path());
        let orphan = seed_blob(&dir.join("blobs"), b"orphan");
        fs::write(dir.join("events.jsonl"), b"{ this is not a journal event }\n").unwrap();

        let err = prune_sessions(
            root.path(),
            PruneOptions { gc_shared_blobs: true, dry_run: false, ..Default::default() },
        )
        .unwrap_err();
        assert!(err.contains("events.jsonl"), "{err}");
        assert!(dir.join("blobs").join(&orphan).is_file(), "fail-closed must not delete anything");
    }

    #[test]
    fn gc_aborts_without_deleting_when_a_reachable_manifest_is_missing() {
        let root = tempfile::tempdir().unwrap();
        let dir = empty_session_dirs(root.path());
        let orphan = seed_blob(&dir.join("blobs"), b"orphan");
        let missing = "0".repeat(64);
        let mut journal = Journal::open(&dir).unwrap();
        journal
            .append(1, "user", json!({"text": "go", "workspace_revision_at_start": missing}))
            .unwrap();
        drop(journal);

        let err = prune_sessions(
            root.path(),
            PruneOptions { gc_shared_blobs: true, dry_run: false, ..Default::default() },
        )
        .unwrap_err();
        assert!(err.contains(&missing), "{err}");
        assert!(dir.join("blobs").join(&orphan).is_file(), "fail-closed must not delete anything");
    }

    #[test]
    fn gc_refuses_while_a_session_is_open() {
        let root = tempfile::tempdir().unwrap();
        let dir = empty_session_dirs(root.path());
        let orphan = seed_blob(&dir.join("blobs"), b"orphan");
        let open = Session::open(root.path(), "quiet", Options::default()).unwrap();
        let err = prune_sessions(
            root.path(),
            PruneOptions { gc_shared_blobs: true, dry_run: false, ..Default::default() },
        )
        .unwrap_err();
        assert!(err.contains("exclusive access"), "{err}");
        drop(open);
        assert!(dir.join("blobs").join(&orphan).is_file());

        // Belt and braces: a journal lock without the workspace lock still refuses.
        let _held = crate::session::lock::acquire(&dir.join("session.lock"), std::time::Duration::from_millis(50)).unwrap();
        let err = prune_sessions(
            root.path(),
            PruneOptions { gc_shared_blobs: true, dry_run: false, ..Default::default() },
        )
        .unwrap_err();
        assert!(err.contains("is open; close it"), "{err}");
        assert!(dir.join("blobs").join(&orphan).is_file());
    }

    #[test]
    fn gc_marks_orch_worker_manifests_without_sweeping_worker_stores() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("a.txt"), "worker base\n").unwrap();
        let worker = root.path().join(".sourceharness/orch-1/w1");
        crate::session::spawn_worker(root.path(), "w1", &worker).unwrap();
        let worker_sh = worker.join(".sourceharness");
        let base: super::super::merge::WorkerInfo =
            serde_json::from_slice(&fs::read(worker_sh.join("worker.json")).unwrap()).unwrap();
        let main_store = root.path().join(".sourceharness/blobs");
        assert!(main_store.join(&base.base_revision).is_file());
        let content = crate::session::journal::revision(b"worker base\n");
        assert!(main_store.join(&content).is_file());
        // Mark-only: a worker-local orphan must survive the main pass.
        let worker_orphan = seed_blob(&worker_sh.join("blobs"), b"worker local orphan");
        assert!(worker_sh.join("blobs").join(&worker_orphan).is_file());

        let report = prune_sessions(
            root.path(),
            PruneOptions { gc_shared_blobs: true, dry_run: false, ..Default::default() },
        )
        .unwrap();
        assert_eq!(report.pruned_shared_blobs, 0, "a worker's base manifest is reachable");
        assert!(main_store.join(&base.base_revision).is_file());
        assert!(main_store.join(&content).is_file());
        assert!(
            worker_sh.join("blobs").join(&worker_orphan).is_file(),
            "the main pass must never delete inside a worker workspace"
        );
    }

    /// A dry run deletes nothing, so a workspace that is in use can still be
    /// inspected: only the deleting pass has to refuse.
    #[test]
    fn gc_dry_run_still_reports_while_a_session_is_open() {
        let root = tempfile::tempdir().unwrap();
        let dir = empty_session_dirs(root.path());
        let orphan = seed_blob(&dir.join("blobs"), b"orphan");
        let open = Session::open(root.path(), "quiet", Options::default()).unwrap();

        let dry = prune_sessions(
            root.path(),
            PruneOptions { gc_shared_blobs: true, dry_run: true, ..Default::default() },
        )
        .expect("a dry run must report while a session is open");
        assert_eq!(dry.pruned_local_blobs, 1);
        assert!(dir.join("blobs").join(&orphan).is_file());
        drop(open);
    }

    #[test]
    fn gc_dry_run_reports_the_same_count_without_deleting() {
        let root = tempfile::tempdir().unwrap();
        let dir = empty_session_dirs(root.path());
        let orphan = seed_blob(&dir.join("blobs"), b"orphan");
        let dry = prune_sessions(
            root.path(),
            PruneOptions { gc_shared_blobs: true, dry_run: true, ..Default::default() },
        )
        .unwrap();
        assert_eq!(dry.pruned_local_blobs, 1);
        assert!(dir.join("blobs").join(&orphan).is_file());

        let live = prune_sessions(
            root.path(),
            PruneOptions { gc_shared_blobs: true, dry_run: false, ..Default::default() },
        )
        .unwrap();
        assert_eq!(live.pruned_local_blobs, dry.pruned_local_blobs);
        assert_eq!(live.freed_local_blob_bytes, dry.freed_local_blob_bytes);
        assert!(!dir.join("blobs").join(&orphan).is_file());
    }

    #[test]
    fn gc_reclaims_the_workspace_store_and_session_stores_together() {
        let root = tempfile::tempdir().unwrap();
        let shared = root.path().join(".sourceharness/blobs");
        let shared_orphan = seed_blob(&shared, b"shared orphan");
        let dir = empty_session_dirs(root.path());
        let local_orphan = seed_blob(&dir.join("blobs"), b"session orphan");
        let report = prune_sessions(
            root.path(),
            PruneOptions { gc_shared_blobs: true, dry_run: false, ..Default::default() },
        )
        .unwrap();
        assert_eq!(report.pruned_shared_blobs, 1);
        assert_eq!(report.pruned_local_blobs, 1);
        assert_eq!(
            report.freed_shared_blob_bytes + report.freed_local_blob_bytes,
            (b"shared orphan".len() + b"session orphan".len()) as u64
        );
        assert!(!shared.join(&shared_orphan).is_file());
        assert!(!dir.join("blobs").join(&local_orphan).is_file());
    }

    #[test]
    fn sync_session_meta_updates_event_count_while_the_session_is_locked() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path()).unwrap();
        journal.append(1, "user", json!({"text": "hello", "profile": {"model": "m"}})).unwrap();
        journal.append(1, "model_request", json!({"model": "m"})).unwrap();
        sync_session_meta(dir.path(), &journal.events).unwrap();
        let meta = read_meta_file(dir.path());
        let cache = meta.cache.expect("sync must write a cache");
        assert_eq!(cache.event_count, 2);
        assert_eq!(cache.run_count, 1);
        assert_eq!(cache.last_model.as_deref(), Some("m"));
    }

    #[test]
    fn request_blob_pruning_keeps_only_the_newest_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(dir.path()).unwrap();
        journal.append(1, "user", json!({"text": "hi", "profile": {}})).unwrap();
        for round in 1..=6 {
            let hash = journal.put(format!("request-{round}").as_bytes()).unwrap();
            journal.append(1, "model_request", json!({"round": round, "input": hash})).unwrap();
        }
        assert_eq!(prune_request_blobs_for_session(dir.path(), 2).unwrap(), 4);
        assert_eq!(journal.events.iter().filter(|event| event.kind == "model_request").count(), 6, "events are never rewritten");
        let blobs = dir.path().join("blobs");
        assert!(!blobs.join(journal.events[1].data["input"].as_str().unwrap()).exists());
        assert!(blobs.join(journal.events[6].data["input"].as_str().unwrap()).exists());
    }

    #[test]
    fn generate_session_name_avoids_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let n1 = generate_session_name(dir.path(), Some("feat")).unwrap();
        assert_eq!(n1, "feat-01");
        create_session(dir.path(), Some(&n1), None, None, false).unwrap();
        let n2 = generate_session_name(dir.path(), Some("feat")).unwrap();
        assert_eq!(n2, "feat-02");

        let ts = generate_session_name(dir.path(), None).unwrap();
        assert!(ts.starts_with("s-"));
        assert!(validate_session_name(&ts).is_ok());
    }

    #[test]
    fn prune_request_blobs_reclaims_prefix_snapshots_without_breaking_replay() {
        let dir = tempfile::tempdir().unwrap();
        let sess_dir = dir.path().join(".sourceharness/sessions/heavy");
        fs::create_dir_all(sess_dir.join("blobs")).unwrap();
        let mut journal = crate::session::journal::Journal::open(&sess_dir).unwrap();
        let req_blob = journal.store_json(&json!({"model": "m", "input": vec!["x"; 500]})).unwrap();
        let art = journal.artifact(1, json!({"kind": "workspace", "path": "a.txt"}), b"hello").unwrap();
        journal.append(1, "user", json!({"text": "hi", "profile": {}})).unwrap();
        journal.append(1, "model_request", json!({"round": 1, "attempt": 1, "input": req_blob})).unwrap();
        let out_blob = journal.store_json(&json!([{"type": "message", "content": [{"type": "output_text", "text": "done"}]}])).unwrap();
        let raw_blob = journal.store_json(&json!({"id": "resp-1"})).unwrap();
        journal.append(1, "model_response", json!({"request": 2, "round": 1, "output": out_blob, "raw_response": raw_blob, "final_text": "done"})).unwrap();
        drop(journal);

        assert!(sess_dir.join("blobs").join(&req_blob).is_file());
        let dry = prune_sessions(
            dir.path(),
            PruneOptions {
                prune_request_blobs: true,
                dry_run: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(dry.pruned_request_blobs, 1);
        assert!(dry.freed_request_blob_bytes > 0);
        assert!(sess_dir.join("blobs").join(&req_blob).is_file());

        let live = prune_sessions(dir.path(), PruneOptions::default_policy(false)).unwrap();
        assert_eq!(live.pruned_request_blobs, 1);
        assert!(!sess_dir.join("blobs").join(&req_blob).is_file());
        // Artifact & response blobs must remain intact and Session must still open/replay cleanly.
        assert!(sess_dir.join("blobs").join(&art.revision).is_file());
        assert!(sess_dir.join("blobs").join(&out_blob).is_file());
        let reopened = crate::session::Session::open(dir.path(), "heavy", crate::session::Options::default()).unwrap();
        assert!(!reopened.is_pending().unwrap());
    }
}

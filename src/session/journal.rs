use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn revision(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Flush a directory entry so a rename or a new file survives a power loss.
/// Unix needs the explicit open+fsync; Windows flushes metadata with the file.
pub(super) fn sync_dir(dir: &Path) -> Result<(), String> {
    #[cfg(unix)]
    { File::open(dir).map_err(io_error)?.sync_all().map_err(io_error)?; }
    #[cfg(not(unix))]
    { let _ = dir; }
    Ok(())
}

#[cfg(windows)]
fn is_transient_fs_lock(err: &io::Error) -> bool {
    // Windows Defender / indexer / recently-exited child processes can briefly hold
    // handles causing ERROR_ACCESS_DENIED (5), ERROR_SHARING_VIOLATION (32), or
    // ERROR_LOCK_VIOLATION (33) during atomic replace/unlink.
    err.kind() == io::ErrorKind::PermissionDenied || matches!(err.raw_os_error(), Some(5 | 32 | 33))
}

#[cfg(not(windows))]
fn is_transient_fs_lock(_err: &io::Error) -> bool {
    false
}

/// Retry transient Windows sharing/AV lock errors on `NamedTempFile::persist`.
pub(super) fn persist_temp_file(
    mut temp: tempfile::NamedTempFile,
    dest: &Path,
    noclobber: bool,
) -> Result<(), tempfile::PersistError> {
    const DELAYS_MS: [u64; 5] = [10, 25, 50, 100, 200];
    let mut attempt = 0;
    loop {
        let res = if noclobber {
            temp.persist_noclobber(dest)
        } else {
            temp.persist(dest)
        };
        match res {
            Ok(_) => return Ok(()),
            Err(err) if attempt < DELAYS_MS.len() && is_transient_fs_lock(&err.error) => {
                std::thread::sleep(std::time::Duration::from_millis(DELAYS_MS[attempt]));
                temp = err.file;
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Retry transient Windows sharing/AV lock errors on `fs::remove_file`.
pub(super) fn remove_file_retry(path: &Path) -> io::Result<()> {
    const DELAYS_MS: [u64; 5] = [10, 25, 50, 100, 200];
    let mut attempt = 0;
    loop {
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(err) if attempt < DELAYS_MS.len() && is_transient_fs_lock(&err) => {
                std::thread::sleep(std::time::Duration::from_millis(DELAYS_MS[attempt]));
                attempt += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

/// Replace a file atomically and durably: write beside it, fsync, rename, flush
/// the directory. A reader either sees the old bytes or the new ones.
pub(super) fn atomic_write_durable(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path.parent().ok_or("Missing parent directory")?;
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(io_error)?;
    temp.write_all(bytes).map_err(io_error)?;
    temp.as_file().sync_all().map_err(io_error)?;
    persist_temp_file(temp, path, false).map_err(|e| io_error(e.error))?;
    sync_dir(parent)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Event {
    pub seq: usize,
    pub ms: u64,
    pub run: usize,
    pub kind: String,
    pub data: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Artifact {
    pub result_ref: String,
    pub source: Value,
    pub revision: String,
    pub bytes: usize,
}

type StatEntry = (u64, u128, String, bool);

pub struct Journal {
    dir: PathBuf,
    file: File,
    _lock: File,
    pub events: Vec<Event>,
    stat_cache: RefCell<HashMap<PathBuf, StatEntry>>,
}

impl Journal {
    pub fn open(dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(dir.join("blobs")).map_err(io_error)?;
        let lock = super::lock::acquire(&dir.join("session.lock"), super::lock::JOURNAL_WAIT)
            .map_err(|err| format!("Session is already open or cannot be locked: {}", err.describe()))?;
        let mut file = OpenOptions::new().create(true).truncate(false).read(true).write(true).open(dir.join("events.jsonl")).map_err(io_error)?;
        let (events, length) = read_events(dir)?;
        if file.metadata().map_err(io_error)?.len() != length {
            file.set_len(length).map_err(io_error)?;
        }
        file.seek(SeekFrom::End(0)).map_err(io_error)?;
        Ok(Self { dir: dir.to_path_buf(), file, events, _lock: lock, stat_cache: RefCell::new(HashMap::new()) })
    }

    pub fn dir(&self) -> &Path { &self.dir }

    pub fn append(&mut self, run: usize, kind: &str, data: Value) -> Result<usize, String> {
        let seq = self.events.len() + 1;
        let ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
        let event = Event { seq, ms, run, kind: kind.to_owned(), data };
        let mut line = serde_json::to_vec(&event).map_err(|e| e.to_string())?;
        line.push(b'\n');
        let start = self.file.stream_position().map_err(io_error)?;
        let written = self.file.write_all(&line).and_then(|()| {
            if simulated_append_failure(&self.dir.join("events.jsonl")) { return Err(io::Error::other("simulated append failure")); }
            self.file.sync_data()
        });
        if let Err(err) = written {
            // A half-written line would make every later event unreadable, so
            // the tail is cut back to the last complete record before failing.
            let _ = self.file.set_len(start);
            let _ = self.file.seek(SeekFrom::Start(start));
            return Err(io_error(err));
        }
        self.events.push(event);
        Ok(seq)
    }

    pub fn put(&self, bytes: &[u8]) -> Result<String, String> {
        put_blob(&self.dir.join("blobs"), bytes)
    }

    pub fn get(&self, hash: &str) -> Result<Vec<u8>, String> {
        get_blob(&self.dir, hash)
    }

    pub fn store_json(&self, value: &Value) -> Result<String, String> {
        self.put(&serde_json::to_vec(value).map_err(|e| e.to_string())?)
    }

    pub fn load_json(&self, hash: &Value) -> Result<Value, String> {
        serde_json::from_slice(&self.get(hash.as_str().ok_or("Missing payload hash")?)?).map_err(|e| e.to_string())
    }

    pub fn artifact(&mut self, run: usize, source: Value, bytes: &[u8]) -> Result<Artifact, String> {
        let hash = self.put(bytes)?;
        for event in self.events.iter().rev().filter(|e| e.kind == "artifact") {
            if event.data["revision"] == hash && event.data["source"] == source {
                return serde_json::from_value(event.data.clone()).map_err(|e| e.to_string());
            }
        }
        let result = Artifact { result_ref: format!("r{}", self.events.len() + 1), source, revision: hash, bytes: bytes.len() };
        self.append(run, "artifact", json!(result))?;
        Ok(result)
    }

    pub fn resolve(&self, reference: &str) -> Option<Artifact> {
        let seq = reference.strip_prefix('r')?.parse::<usize>().ok()?;
        let event = self.events.get(seq.checked_sub(1)?)?;
        if event.kind != "artifact" || event.data["result_ref"] != reference {
            return None;
        }
        serde_json::from_value(event.data.clone()).ok()
    }

    pub fn hash_cached_file(&self, path: &Path, meta: &fs::Metadata, retain: bool) -> Result<String, String> {
        let len = meta.len();
        let mtime_ns = meta.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
        let now_ns = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_nanos();
        // Racy-clean guard: skip re-reading only when mtime is at least 2s older than now.
        let racy_clean = mtime_ns > 0 && now_ns.saturating_sub(mtime_ns) >= 2_000_000_000;
        let prev_retained = {
            let cache = self.stat_cache.borrow();
            if let Some((c_len, c_mtime, c_hash, c_ret)) = cache.get(path) {
                if racy_clean && *c_len == len && *c_mtime == mtime_ns && (!retain || *c_ret) {
                    return Ok(c_hash.clone());
                }
                (*c_ret, Some(c_hash.clone()))
            } else { (false, None) }
        };
        let bytes = fs::read(path).map_err(io_error)?;
        let hash = if retain { self.put(&bytes)? } else { revision(&bytes) };
        let kept = retain || (prev_retained.0 && prev_retained.1.as_deref() == Some(hash.as_str()));
        self.stat_cache.borrow_mut().insert(path.to_path_buf(), (len, mtime_ns, hash.clone(), kept));
        Ok(hash)
    }
}

pub fn read_events(dir: &Path) -> Result<(Vec<Event>, u64), String> {
    let raw = fs::read(dir.join("events.jsonl")).map_err(io_error)?;
    let len = raw.iter().rposition(|&b| b == b'\n').map_or(0, |last| last + 1);
    let mut events = Vec::new();
    for line in raw[..len].split_inclusive(|&b| b == b'\n') {
        let event: Event = serde_json::from_slice(line).map_err(|e| format!("Journal entry {}: {e}", events.len() + 1))?;
        if event.seq != events.len() + 1 {
            return Err(format!("Missing or out-of-order journal entry {}", events.len() + 1));
        }
        events.push(event);
    }
    Ok((events, len as u64))
}

pub fn shared_blobs_dir(dir: &Path) -> PathBuf {
    if let Some(parent) = dir.parent() {
        if parent.file_name().and_then(|s| s.to_str()) == Some("sessions") {
            if let Some(sh) = parent.parent() {
                if sh.file_name().and_then(|s| s.to_str()) == Some(".sourceharness") {
                    return sh.join("blobs");
                }
            }
        }
    }
    dir.join("blobs")
}

pub fn put_blob(folder: &Path, bytes: &[u8]) -> Result<String, String> {
    let hash = revision(bytes);
    fs::create_dir_all(folder).map_err(io_error)?;
    let path = folder.join(&hash);
    if !path.exists() {
        let mut temp = tempfile::NamedTempFile::new_in(folder).map_err(io_error)?;
        temp.write_all(bytes).map_err(io_error)?;
        temp.as_file().sync_all().map_err(io_error)?;
        match persist_temp_file(temp, &path, true) {
            Ok(_) => sync_dir(folder)?,
            Err(err) if err.error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(io_error(err.error)),
        }
    }
    Ok(hash)
}

pub fn get_blob(dir: &Path, hash: &str) -> Result<Vec<u8>, String> {
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid content hash".to_owned());
    }
    let primary = dir.join("blobs").join(hash);
    let bytes = match fs::read(&primary) {
        Ok(b) => b,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let shared = shared_blobs_dir(dir).join(hash);
            if shared != primary { fs::read(shared).map_err(io_error)? } else { return Err(io_error(err)); }
        }
        Err(err) => return Err(io_error(err)),
    };
    if revision(&bytes) != hash {
        return Err(format!("Content hash mismatch: {hash}"));
    }
    Ok(bytes)
}

fn io_error(err: io::Error) -> String {
    err.to_string()
}

/// Test hook: the next append to this exact journal fails once. Scoping it to a
/// path keeps parallel tests from stealing another journal's simulated failure.
#[cfg(test)]
pub(super) static FAIL_NEXT_APPEND: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

#[cfg(test)]
fn simulated_append_failure(path: &Path) -> bool {
    let mut expected = FAIL_NEXT_APPEND.lock().unwrap_or_else(|err| err.into_inner());
    if expected.as_deref() == Some(path) {
        *expected = None;
        true
    } else {
        false
    }
}

#[cfg(not(test))]
fn simulated_append_failure(_path: &Path) -> bool {
    false
}

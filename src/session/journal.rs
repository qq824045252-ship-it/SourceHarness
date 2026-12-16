use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS events (
    seq   INTEGER PRIMARY KEY,
    run   INTEGER NOT NULL,
    kind  TEXT    NOT NULL,
    ts_ms INTEGER NOT NULL,
    data  TEXT    NOT NULL
);
CREATE TABLE IF NOT EXISTS blobs (
    hash  TEXT PRIMARY KEY,
    bytes BLOB NOT NULL
);
";

pub fn revision(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

pub fn db_path(dir: &Path) -> PathBuf {
    dir.join("session.db")
}

pub fn has_db(dir: &Path) -> bool {
    db_path(dir).is_file()
}

fn open_rw_conn(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open(path).map_err(|e| format!("Failed to open `{}`: {e}", path.display()))?;
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA synchronous = NORMAL;
         PRAGMA busy_timeout = 5000;",
    )
    .map_err(|e| format!("Failed to configure SQLite PRAGMAs for `{}`: {e}", path.display()))?;
    conn.execute_batch(SCHEMA_SQL)
        .map_err(|e| format!("Failed to initialize schema for `{}`: {e}", path.display()))?;
    Ok(conn)
}

fn open_ro_conn(path: &Path) -> Result<Connection, String> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("Failed to open `{}` read-only: {e}", path.display()))?;
    conn.execute_batch("PRAGMA busy_timeout = 5000;")
        .map_err(|e| format!("Failed to configure read-only PRAGMA for `{}`: {e}", path.display()))?;
    Ok(conn)
}

/// Initializes an empty `session.db` with WAL mode and the two-table schema.
pub fn init_empty_db(dir: &Path) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let _conn = open_rw_conn(&db_path(dir))?;
    Ok(())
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

pub struct Journal {
    dir: PathBuf,
    conn: Connection,
    _lock: File,
    pub events: Vec<Event>,
}

impl Journal {
    pub fn open(dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let lock = super::lock::acquire(&dir.join("session.lock"), super::lock::JOURNAL_WAIT)
            .map_err(|err| format!("Session is already open or cannot be locked: {}", err.describe()))?;
        let conn = open_rw_conn(&db_path(dir))?;
        let events = load_events_from_conn(&conn)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            conn,
            _lock: lock,
            events,
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn append(&mut self, run: usize, kind: &str, data: Value) -> Result<usize, String> {
        self.append_with_blobs(run, kind, data, &[])
    }

    /// Atomically persists zero or more content-addressed blobs together with a
    /// single journal event inside one `BEGIN IMMEDIATE ... COMMIT` transaction.
    /// On any error, SQLite rolls back the entire transaction so no orphan blobs
    /// can remain.
    pub fn append_with_blobs(
        &mut self,
        run: usize,
        kind: &str,
        data: Value,
        blobs: &[(&str, &[u8])],
    ) -> Result<usize, String> {
        let seq = self.events.len() + 1;
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let data_json = serde_json::to_string(&data).map_err(|e| e.to_string())?;

        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| e.to_string())?;
        for (hash, bytes) in blobs {
            tx.execute(
                "INSERT OR IGNORE INTO blobs (hash, bytes) VALUES (?1, ?2)",
                params![hash, bytes],
            )
            .map_err(|e| e.to_string())?;
        }
        if simulated_append_failure(&db_path(&self.dir)) {
            drop(tx);
            return Err("simulated append failure".to_owned());
        }
        tx.execute(
            "INSERT INTO events (seq, run, kind, ts_ms, data) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![seq as i64, run as i64, kind, ms as i64, data_json],
        )
        .map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;

        self.events.push(Event {
            seq,
            ms,
            run,
            kind: kind.to_owned(),
            data,
        });
        Ok(seq)
    }

    pub fn put(&self, bytes: &[u8]) -> Result<String, String> {
        let hash = revision(bytes);
        self.conn
            .execute(
                "INSERT OR IGNORE INTO blobs (hash, bytes) VALUES (?1, ?2)",
                params![&hash, bytes],
            )
            .map_err(|e| e.to_string())?;
        Ok(hash)
    }

    pub fn get(&self, hash: &str) -> Result<Vec<u8>, String> {
        get_blob_from_conn(&self.conn, hash)
    }

    pub fn store_json(&self, value: &Value) -> Result<String, String> {
        self.put(&serde_json::to_vec(value).map_err(|e| e.to_string())?)
    }

    pub fn load_json(&self, hash: &Value) -> Result<Value, String> {
        serde_json::from_slice(&self.get(hash.as_str().ok_or("Missing payload hash")?)?)
            .map_err(|e| e.to_string())
    }

    pub fn artifact(&mut self, run: usize, source: Value, bytes: &[u8]) -> Result<Artifact, String> {
        let hash = revision(bytes);
        if self.retains(&hash) {
            for event in self.events.iter().rev().filter(|e| e.kind == "artifact") {
                if event.data["revision"] == hash && event.data["source"] == source {
                    return serde_json::from_value(event.data.clone()).map_err(|e| e.to_string());
                }
            }
        }
        let result = Artifact {
            result_ref: format!("r{}", self.events.len() + 1),
            source,
            revision: hash.clone(),
            bytes: bytes.len(),
        };
        self.append_with_blobs(run, "artifact", json!(result), &[(&hash, bytes)])?;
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

    /// True when these bytes are still stored in `blobs`: a checkpoint may only
    /// reuse a cached hash when rollback can still serve the content it names.
    pub fn retains(&self, hash: &str) -> bool {
        if !is_valid_hash(hash) {
            return false;
        }
        self.conn
            .query_row("SELECT 1 FROM blobs WHERE hash = ?1 LIMIT 1", params![hash], |_| Ok(()))
            .optional()
            .ok()
            .flatten()
            .is_some()
    }

    /// Deletes the named blob hashes using this journal's already-open SQLite
    /// connection inside a single immediate transaction.
    pub fn delete_blobs(&mut self, hashes: &[String]) -> Result<(usize, u64), String> {
        if hashes.is_empty() {
            return Ok((0, 0));
        }
        delete_blobs_in_conn(&mut self.conn, hashes)
    }

    #[cfg(test)]
    pub(super) fn delete_blob_for_test(&self, hash: &str) {
        let _ = self.conn.execute("DELETE FROM blobs WHERE hash = ?1", params![hash]);
    }

    #[cfg(test)]
    pub(super) fn put_raw_blob_for_test(&self, hash: &str, bytes: &[u8]) {
        self.conn
            .execute(
                "INSERT OR REPLACE INTO blobs (hash, bytes) VALUES (?1, ?2)",
                params![hash, bytes],
            )
            .unwrap();
    }
}

fn is_valid_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

fn load_events_from_conn(conn: &Connection) -> Result<Vec<Event>, String> {
    let mut stmt = conn
        .prepare("SELECT seq, run, kind, ts_ms, data FROM events ORDER BY seq ASC")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([], |row| {
            let seq: i64 = row.get(0)?;
            let run: i64 = row.get(1)?;
            let kind: String = row.get(2)?;
            let ts_ms: i64 = row.get(3)?;
            let data_str: String = row.get(4)?;
            Ok((seq, run, kind, ts_ms, data_str))
        })
        .map_err(|e| e.to_string())?;

    let mut events = Vec::new();
    for row in rows {
        let (seq, run, kind, ts_ms, data_str) = row.map_err(|e| e.to_string())?;
        let expected = events.len() + 1;
        if seq != expected as i64 || run < 0 || ts_ms < 0 {
            return Err(format!("Missing or out-of-order journal entry {expected}"));
        }
        let data: Value = serde_json::from_str(&data_str)
            .map_err(|e| format!("Journal entry {expected}: {e}"))?;
        events.push(Event {
            seq: expected,
            ms: ts_ms as u64,
            run: run as usize,
            kind,
            data,
        });
    }
    Ok(events)
}

fn get_blob_from_conn(conn: &Connection, hash: &str) -> Result<Vec<u8>, String> {
    if !is_valid_hash(hash) {
        return Err("Invalid content hash".to_owned());
    }
    let bytes: Vec<u8> = conn
        .query_row("SELECT bytes FROM blobs WHERE hash = ?1", params![hash], |row| row.get(0))
        .optional()
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("Blob not found: {hash}"))?;
    if revision(&bytes) != hash {
        return Err(format!("Content hash mismatch: {hash}"));
    }
    Ok(bytes)
}

/// Reads all events from `dir/session.db` using a concurrent read-only WAL connection.
/// Returns `(events, last_seq as u64)`.
pub fn read_events(dir: &Path) -> Result<(Vec<Event>, u64), String> {
    let path = db_path(dir);
    if !path.is_file() {
        return Err(format!("Session database `{}` does not exist", path.display()));
    }
    let conn = open_ro_conn(&path)?;
    let events = load_events_from_conn(&conn)?;
    let count = events.len() as u64;
    Ok((events, count))
}

/// Fast read-only event count probe used for `meta.json` summary cache validation.
pub fn event_count_quick(dir: &Path) -> Option<usize> {
    let path = db_path(dir);
    if !path.is_file() {
        return Some(0);
    }
    let conn = open_ro_conn(&path).ok()?;
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
        .ok()?;
    usize::try_from(count).ok()
}

pub fn get_blob(dir: &Path, hash: &str) -> Result<Vec<u8>, String> {
    let path = db_path(dir);
    let conn = open_ro_conn(&path)?;
    get_blob_from_conn(&conn, hash)
}

pub fn blob_stats(dir: &Path) -> (usize, u64) {
    let path = db_path(dir);
    if !path.is_file() {
        return (0, 0);
    }
    let Ok(conn) = open_ro_conn(&path) else {
        return (0, 0);
    };
    conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(LENGTH(bytes)), 0) FROM blobs",
        [],
        |row| {
            let cnt: i64 = row.get(0)?;
            let bytes: i64 = row.get(1)?;
            Ok((cnt.max(0) as usize, bytes.max(0) as u64))
        },
    )
    .unwrap_or((0, 0))
}

fn delete_blobs_in_conn(conn: &mut Connection, hashes: &[String]) -> Result<(usize, u64), String> {
    let mut count = 0usize;
    let mut freed = 0u64;
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    {
        let mut sel = tx
            .prepare("SELECT LENGTH(bytes) FROM blobs WHERE hash = ?1")
            .map_err(|e| e.to_string())?;
        let mut del = tx
            .prepare("DELETE FROM blobs WHERE hash = ?1")
            .map_err(|e| e.to_string())?;
        for hash in hashes {
            if let Some(len) = sel
                .query_row(params![hash], |row| row.get::<_, i64>(0))
                .optional()
                .map_err(|e| e.to_string())?
            {
                del.execute(params![hash]).map_err(|e| e.to_string())?;
                count += 1;
                freed = freed.saturating_add(len.max(0) as u64);
            }
        }
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok((count, freed))
}

/// Deletes the named hashes from `dir/session.db`'s `blobs` table inside one
/// transaction (or counts/measures them when `dry_run` is true).
pub fn delete_blobs_in_db(dir: &Path, hashes: &[String], dry_run: bool) -> Result<(usize, u64), String> {
    if hashes.is_empty() {
        return Ok((0, 0));
    }
    let path = db_path(dir);
    if !path.is_file() {
        return Ok((0, 0));
    }
    let mut conn = if dry_run {
        open_ro_conn(&path)?
    } else {
        open_rw_conn(&path)?
    };
    if dry_run {
        let mut count = 0usize;
        let mut freed = 0u64;
        let mut stmt = conn
            .prepare("SELECT LENGTH(bytes) FROM blobs WHERE hash = ?1")
            .map_err(|e| e.to_string())?;
        for hash in hashes {
            if let Some(len) = stmt
                .query_row(params![hash], |row| row.get::<_, i64>(0))
                .optional()
                .map_err(|e| e.to_string())?
            {
                count += 1;
                freed = freed.saturating_add(len.max(0) as u64);
            }
        }
        return Ok((count, freed));
    }
    delete_blobs_in_conn(&mut conn, hashes)
}

/// Copies events `1..=to_event` and all blobs from `from_dir/session.db` into a
/// new `to_dir/session.db` together with any `extra_blobs` in a single atomic transaction.
pub fn clone_prefix(
    from_dir: &Path,
    to_dir: &Path,
    to_event: usize,
    extra_blobs: &[(&str, &[u8])],
) -> Result<(), String> {
    fs::create_dir_all(to_dir).map_err(|e| e.to_string())?;
    let src = open_ro_conn(&db_path(from_dir))?;
    let mut dst = open_rw_conn(&db_path(to_dir))?;
    let tx = dst
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;

    {
        let mut src_blobs = src
            .prepare("SELECT hash, bytes FROM blobs")
            .map_err(|e| e.to_string())?;
        let mut dst_blobs = tx
            .prepare("INSERT OR IGNORE INTO blobs (hash, bytes) VALUES (?1, ?2)")
            .map_err(|e| e.to_string())?;
        let rows = src_blobs
            .query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?)))
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (hash, bytes) = row.map_err(|e| e.to_string())?;
            dst_blobs
                .execute(params![hash, bytes])
                .map_err(|e| e.to_string())?;
        }
        for (hash, bytes) in extra_blobs {
            dst_blobs
                .execute(params![hash, bytes])
                .map_err(|e| e.to_string())?;
        }
    }

    {
        let mut src_events = src
            .prepare("SELECT seq, run, kind, ts_ms, data FROM events WHERE seq <= ?1 ORDER BY seq ASC")
            .map_err(|e| e.to_string())?;
        let mut dst_events = tx
            .prepare("INSERT INTO events (seq, run, kind, ts_ms, data) VALUES (?1, ?2, ?3, ?4, ?5)")
            .map_err(|e| e.to_string())?;
        let rows = src_events
            .query_map(params![to_event as i64], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                ))
            })
            .map_err(|e| e.to_string())?;
        for row in rows {
            let (seq, run, kind, ts_ms, data) = row.map_err(|e| e.to_string())?;
            dst_events
                .execute(params![seq, run, kind, ts_ms, data])
                .map_err(|e| e.to_string())?;
        }
    }

    tx.commit().map_err(|e| e.to_string())?;
    Ok(())
}

/// Test hook: the next append to this exact journal DB fails once. Scoping it to
/// a path keeps parallel tests from stealing another journal's simulated failure.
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    #[test]
    fn atomic_rollback_leaves_zero_orphan_blobs_and_put_dedups_idempotently() {
        let dir = tempfile::tempdir().unwrap();
        let sdir = dir.path().join("sess");
        let mut journal = Journal::open(&sdir).unwrap();

        // Idempotent INSERT OR IGNORE deduplication.
        let h1 = journal.put(b"same payload").unwrap();
        let h2 = journal.put(b"same payload").unwrap();
        assert_eq!(h1, h2);
        assert_eq!(blob_stats(&sdir).0, 1);

        // Simulated transaction failure during artifact write must roll back both event and blob.
        let orphan_bytes = b"must not survive rollback";
        let orphan_hash = revision(orphan_bytes);
        FAIL_NEXT_APPEND.lock().unwrap().replace(db_path(&sdir));
        let err = journal
            .artifact(1, json!({"kind": "workspace", "path": "a.txt"}), orphan_bytes)
            .unwrap_err();
        assert!(err.contains("simulated"), "{err}");
        assert!(journal.events.is_empty());
        assert!(!journal.retains(&orphan_hash), "rolled-back blob must not remain as an orphan");
        assert_eq!(blob_stats(&sdir).0, 1);

        // Subsequent commit succeeds cleanly with seq=1.
        let art = journal
            .artifact(1, json!({"kind": "workspace", "path": "a.txt"}), orphan_bytes)
            .unwrap();
        assert_eq!(art.result_ref, "r1");
        assert!(journal.retains(&orphan_hash));
        assert_eq!(journal.get(&orphan_hash).unwrap(), orphan_bytes);
    }

    #[test]
    fn wal_allows_concurrent_readonly_reads_while_kernel_writes() {
        let dir = tempfile::tempdir().unwrap();
        let sdir = dir.path().join("wal-sess");
        let mut journal = Journal::open(&sdir).unwrap();
        journal.append(1, "user", json!({"text": "seed"})).unwrap();

        // Verify WAL mode is active.
        let mode: String = journal
            .conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");

        let reader_dir = sdir.clone();
        let barrier = Arc::new(Barrier::new(2));
        let b2 = barrier.clone();
        let reader = std::thread::spawn(move || {
            b2.wait();
            let mut max_seen = 0usize;
            for _ in 0..80 {
                let (events, count) = read_events(&reader_dir).unwrap();
                assert_eq!(events.len() as u64, count);
                for (idx, ev) in events.iter().enumerate() {
                    assert_eq!(ev.seq, idx + 1);
                }
                assert!(events.len() >= max_seen, "monotonic snapshots under WAL");
                max_seen = events.len();
            }
            max_seen
        });

        barrier.wait();
        for i in 0..60 {
            let payload = format!("event-payload-{i}");
            journal
                .artifact(1, json!({"kind": "exec", "i": i}), payload.as_bytes())
                .unwrap();
        }
        let _ = reader.join().unwrap();
        let (final_events, _) = read_events(&sdir).unwrap();
        assert_eq!(final_events.len(), 61);
    }
}

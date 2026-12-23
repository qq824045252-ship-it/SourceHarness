use super::journal::{revision, Artifact, Journal};
use crate::budget::{json_byte_len, truncate_utf8_bytes, MAX_HIT_TEXT_BYTES, MAX_RESPONSE_BYTES};
use crate::workspace::WorkspaceContext;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

#[cfg(test)]
#[path = "write_tests.rs"]
mod write_tests;

pub fn definition(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({
        "type": "function", "name": name, "description": description,
        "parameters": {"type": "object", "properties": properties, "required": required, "additionalProperties": false}
    })
}

#[derive(Deserialize)]
struct ReadArgs {
    path: Option<String>,
    result_ref: Option<String>,
    pattern: Option<String>,
    regex: Option<bool>,
    ignore_case: Option<bool>,
    context_lines: Option<usize>,
    force: Option<bool>,
    start_line: Option<usize>,
    end_line: Option<usize>,
    start_byte: Option<usize>,
    end_byte: Option<usize>,
}

#[derive(Deserialize)]
pub(super) struct TextChange { old_text: String, new_text: String }

#[derive(Serialize, Deserialize)]
struct Intent {
    operation: String,
    path: String,
    before: Option<String>,
    after: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tx_id: Option<String>,
}

pub(super) enum Edit { Write(String), Text(Vec<TextChange>) }
pub(super) struct ChangesetItem {
    pub target: PathBuf,
    pub path: String,
    pub expected: Option<Option<String>>,
    pub edit: Edit,
}
pub(super) type Reply = Result<Value, String>;

pub(super) fn rejected(code: &str, message: &str) -> Value {
    json!({"status": "error", "code": code, "reason": message})
}

pub(super) fn parse<T: DeserializeOwned>(args: &Value) -> Result<T, Value> {
    serde_json::from_value(args.clone()).map_err(|err| rejected("INVALID_ARGUMENT", &err.to_string()))
}

/// Catch the few field names models actually type instead of the schema's
/// `end_line`; permissive unknown fields stay ignored otherwise.
pub(super) fn miswritten_read_arg(args: &Value) -> Option<Value> {
    if !args["end_line_r"].is_null() {
        return Some(rejected(
            "INVALID_ARGUMENT",
            "Use `end_line` (not `end_line_r`) for a line range; `end_line_r` was ignored and the whole file would be read.",
        ));
    }
    None
}

fn reserved(part: &str) -> bool {
    super::ignore::is_reserved_name(part)
}

fn walk_ignored(part: &str) -> bool {
    super::ignore::is_builtin_ignored(part)
}

pub(crate) fn permitted(path: &Path) -> bool {
    path.components().all(|c| match c {
        Component::CurDir => true,
        Component::Normal(n) => {
            let p = n.to_string_lossy();
            !p.contains([':', '\\']) && !p.ends_with(['.', ' ']) && !reserved(&p)
        }
        _ => false,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ResolvePath { Existing, MissingFile, MissingParents }

fn is_tmp_path(ctx: &WorkspaceContext, path: &Path) -> bool {
    // Only a direct scratch entry `/tmp/<name>` outside the workspace qualifies;
    // nested paths such as `/tmp/<other-workspace>/...` are ordinary external paths.
    if path.starts_with(ctx.root()) { return false; }
    match path.strip_prefix("/tmp") {
        Ok(rel) => {
            let mut components = rel.components();
            matches!((components.next(), components.next()), (Some(Component::Normal(_)), None))
        }
        Err(_) => false,
    }
}

fn tmp_path_rejected(ctx: &WorkspaceContext) -> Value {
    rejected(
        "INVALID_PATH",
        &format!(
            "/tmp is outside the workspace root (`{}`). Write temporary scripts or files inside the workspace instead (for example `scripts/tmp-*`) and clean them up when done.",
            ctx.root().display()
        ),
    )
}

fn outside_workspace_rejected(ctx: &WorkspaceContext, requested: &Path) -> Value {
    let root = ctx.root().display();
    if is_tmp_path(ctx, requested) {
        return tmp_path_rejected(ctx);
    }
    let message = if !requested.is_absolute() || requested.starts_with(ctx.root()) {
        format!(
            "Symlink target leaves the workspace root (`{root}`); edit/write only modify files inside the workspace root; use exec for external paths."
        )
    } else {
        format!(
            "edit/write only modify files inside the workspace root (`{root}`); use exec for external paths."
        )
    };
    rejected("INVALID_PATH", &message)
}

pub(super) fn workspace_path(ctx: &WorkspaceContext, path: &str, mode: ResolvePath) -> Result<(PathBuf, String), Value> {
    let requested = Path::new(path);
    if is_tmp_path(ctx, requested) { return Err(tmp_path_rejected(ctx)); }
    if requested.components().any(|component| matches!(component, Component::ParentDir)) {
        return Err(rejected(
            "INVALID_PATH",
            &format!(
                "edit/write only modify files inside the workspace root (`{}`); use exec for external paths.",
                ctx.root().display()
            ),
        ));
    }
    if path.is_empty() || (!requested.is_absolute() && !permitted(requested)) {
        return Err(rejected("INVALID_PATH", "Use a relative workspace path outside reserved directories."));
    }
    let candidate = if requested.is_absolute() { requested.to_path_buf() } else { ctx.root().join(requested) };
    let canonical = match fs::symlink_metadata(&candidate) {
        Ok(_) => crate::workspace::canonicalize_clean(&candidate)
            .map_err(|err| rejected("PATH_UNAVAILABLE", &err.to_string()))?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let parent = candidate.parent().ok_or_else(|| rejected("INVALID_PATH", "Missing parent"))?;
            if mode == ResolvePath::Existing {
                if requested.is_absolute() {
                    let probe = crate::workspace::canonicalize_clean(parent)
                        .or_else(|_| resolve_missing_parent(parent));
                    if let Ok(probe) = probe {
                        if !probe.starts_with(ctx.root()) {
                            return Err(outside_workspace_rejected(ctx, requested));
                        }
                    }
                }
                return Err(rejected("FILE_NOT_FOUND", "This workspace path is absent. Use write if the task calls for a new file."));
            }
            let resolved = if mode == ResolvePath::MissingParents {
                resolve_missing_parent(parent)
            } else {
                crate::workspace::canonicalize_clean(parent)
            }
            .map_err(|err| rejected("PATH_UNAVAILABLE", &err.to_string()))?;
            if !resolved.starts_with(ctx.root()) {
                return Err(outside_workspace_rejected(ctx, requested));
            }
            resolved.join(candidate.file_name().unwrap_or_default())
        }
        Err(err) => return Err(rejected("PATH_UNAVAILABLE", &err.to_string())),
    };
    let relative = canonical.strip_prefix(ctx.root())
        .map_err(|_| outside_workspace_rejected(ctx, requested))?;
    if !permitted(relative) {
        return Err(rejected("INVALID_PATH", "Resolved target is in a reserved directory."));
    }
    Ok((canonical.clone(), ctx.relative_display(&canonical)))
}

fn resolve_missing_parent(mut parent: &Path) -> io::Result<PathBuf> {
    let mut missing = Vec::new();
    loop {
        match fs::symlink_metadata(parent) {
            Ok(_) => {
                let mut dir = crate::workspace::canonicalize_clean(parent)?;
                if !fs::metadata(&dir)?.is_dir() { return Err(io::ErrorKind::NotADirectory.into()); }
                dir.extend(missing.into_iter().rev());
                return Ok(dir);
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                missing.push(parent.file_name().ok_or(io::ErrorKind::NotFound)?);
                parent = parent.parent().ok_or(io::ErrorKind::NotFound)?;
            }
            Err(err) => return Err(err),
        }
    }
}

fn verify_parent(path: &Path) -> Result<(), Value> {
    let canonical = crate::workspace::canonicalize_clean(path).map_err(|e| rejected("PATH_UNAVAILABLE", &e.to_string()))?;
    if canonical != path { return Err(rejected("PATH_CHANGED", "A parent directory resolved to a different location.")); }
    if !canonical.is_dir() { return Err(rejected("PATH_UNAVAILABLE", "Expected a parent directory.")); }
    Ok(())
}

fn create_parents(ctx: &WorkspaceContext, parent: &Path) -> Result<(), Value> {
    let relative = parent.strip_prefix(ctx.root()).map_err(|_| rejected("INVALID_PATH", "Resolved parent leaves the workspace."))?;
    let mut current = ctx.root().to_path_buf();
    verify_parent(&current)?;
    for component in relative.components() {
        current.push(component);
        match fs::create_dir(&current) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(rejected("WRITE_ERROR", &err.to_string())),
        }
        verify_parent(&current)?;
    }
    Ok(())
}

/// Why a walk stopped short of the whole tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WalkStop {
    Complete,
    /// The tree holds more entries than the configured `max_list_entries`.
    Limit,
    /// A best-effort checkpoint ran out of time before the tree was walked.
    Deadline,
}

pub(crate) fn walk_capture(root: &Path, limit: usize, ignore: &super::ignore::Ignore) -> Result<(Vec<PathBuf>, bool), String> {
    let (files, stop) = walk_capture_until(root, limit, ignore, None)?;
    Ok((files, stop == WalkStop::Complete))
}

/// `deadline` bounds a best-effort checkpoint: a user data folder with
/// hundreds of thousands of entries stops early instead of walking all of it
/// before every run.
pub(crate) fn walk_capture_until(
    root: &Path, limit: usize, ignore: &super::ignore::Ignore, deadline: Option<Instant>,
) -> Result<(Vec<PathBuf>, WalkStop), String> {
    walk_in(root, root, limit, ignore, deadline)
}

fn walk_in(
    base: &Path, start: &Path, limit: usize, ignore: &super::ignore::Ignore, deadline: Option<Instant>,
) -> Result<(Vec<PathBuf>, WalkStop), String> {
    if start.is_file() { return Ok((vec![start.to_path_buf()], WalkStop::Complete)); }
    let (mut files, mut pending) = (Vec::new(), vec![start.to_path_buf()]);
    while let Some(dir) = pending.pop() {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Ok((files, WalkStop::Deadline));
        }
        let mut children = fs::read_dir(dir).map_err(|e| e.to_string())?.collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
        children.sort_by_key(|e| e.file_name());
        for entry in children {
            let name = entry.file_name().to_string_lossy().into_owned();
            if walk_ignored(&name) { continue; }
            let path = entry.path();
            let rel = path.strip_prefix(base).map_err(|e| e.to_string())?.to_string_lossy().replace('\\', "/");
            let kind = entry.file_type().map_err(|e| e.to_string())?;
            if kind.is_dir() {
                if ignore.ignored(&rel, true) { continue; }
                pending.push(path);
            } else if kind.is_file() {
                if ignore.ignored(&rel, false) { continue; }
                if files.len() >= limit { return Ok((files, WalkStop::Limit)); }
                files.push(path);
            }
        }
    }
    files.sort();
    Ok((files, WalkStop::Complete))
}

fn file_bytes_raw(path: &Path, limit: usize) -> Result<Option<Vec<u8>>, Value> {
    let meta = match fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(rejected("PATH_UNAVAILABLE", &err.to_string())),
    };
    if !meta.is_file() || meta.len() > limit as u64 {
        return Err(rejected("FILE_LIMIT", "Expected a regular file within the workspace file size limit."));
    }
    let bytes = fs::read(path).map_err(|err| rejected("READ_ERROR", &err.to_string()))?;
    Ok(Some(bytes))
}

pub(super) fn file_bytes(path: &Path, limit: usize) -> Result<Option<Vec<u8>>, Value> {
    let bytes = match file_bytes_raw(path, limit)? { Some(bytes) => bytes, None => return Ok(None) };
    if bytes.len() > limit || std::str::from_utf8(&bytes).is_err() {
        return Err(rejected("UNSUPPORTED_CONTENT", "Expected a UTF-8 file within the workspace file size limit."));
    }
    Ok(Some(bytes))
}

/// Read text even when it is not valid UTF-8; invalid sequences become U+FFFD.
pub(super) fn file_text_lossy(path: &Path, limit: usize) -> Result<Option<(Vec<u8>, usize)>, Value> {
    let Some(bytes) = file_bytes_raw(path, limit)? else { return Ok(None) };
    let (text, replacements) = match String::from_utf8(bytes) {
        Ok(text) => (text, 0),
        Err(err) => {
            let text = String::from_utf8_lossy(err.as_bytes()).into_owned();
            let replacements = text.matches('\u{FFFD}').count();
            (text, replacements)
        }
    };
    Ok(Some((text.into_bytes(), replacements)))
}

/// Relative paths and absolute paths inside the workspace stay workspace-scoped;
/// absolute paths outside the workspace are read-only external documents.
pub(super) fn read_target(ctx: &WorkspaceContext, path: &str) -> Result<(PathBuf, String, bool), Value> {
    if !Path::new(path).is_absolute() {
        if Path::new(path).components().any(|component| matches!(component, Component::ParentDir)) {
            return Err(rejected(
                "INVALID_PATH",
                "External files must be read with an absolute path (not a relative '..' path).",
            ));
        }
        let (file, label) = workspace_path(ctx, path, ResolvePath::Existing)?;
        return Ok((file, label, false));
    }
    let canonical = crate::workspace::canonicalize_clean(Path::new(path))
        .map_err(|err| rejected("PATH_UNAVAILABLE", &err.to_string()))?;
    if let Ok(rel) = canonical.strip_prefix(ctx.root()) {
        let rel_str = if rel.as_os_str().is_empty() { ".".to_owned() } else { rel.to_string_lossy().replace('\\', "/") };
        let (file, label) = workspace_path(ctx, &rel_str, ResolvePath::Existing)?;
        return Ok((file, label, false));
    }
    if !canonical.is_file() { return Err(rejected("INVALID_PATH", "External reads require a regular file.")); }
    Ok((canonical, path.to_owned(), true))
}

/// Absolute directory outside the workspace: list only its direct children.
/// Returning the top level keeps a huge shared folder useful without walking it.
fn external_directory(ctx: &WorkspaceContext, path: &str) -> Option<PathBuf> {
    if !Path::new(path).is_absolute() {
        return None;
    }
    let canonical = crate::workspace::canonicalize_clean(Path::new(path)).ok()?;
    if canonical.starts_with(ctx.root()) || !canonical.is_dir() {
        return None;
    }
    Some(canonical)
}

const SHALLOW_DIR_LIMIT: usize = 500;
pub(super) const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;

fn image_extension_mime(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

pub(super) fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((triple >> 6) & 0x3F) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(triple & 0x3F) as usize] as char } else { '=' });
    }
    out
}

fn image_result(artifact: &Artifact, display_path: &str, mime: &'static str, bytes: &[u8]) -> Value {
    let data_url = format!("data:{mime};base64,{}", base64_encode(bytes));
    json!({
        "status": "ok",
        "delivery": "inline",
        "kind": "image",
        "source": artifact.source,
        "result_ref": artifact.result_ref,
        "revision": artifact.revision,
        "total_bytes": bytes.len(),
        "media_type": mime,
        "range": {"byte_start": 0, "byte_end": bytes.len()},
        "image": {
            "mime_type": mime,
            "bytes": bytes.len(),
            "data_url": data_url,
        },
        "content": format!("{display_path:?} (image {mime}, {}B, {})", bytes.len(), artifact.result_ref),
    })
}

fn read_image_file(
    file: &Path,
    display_path: &str,
    external: bool,
    args: &ReadArgs,
    journal: &mut Journal,
    run: usize,
    ext_mime: &'static str,
) -> Reply {
    let meta = match fs::metadata(file) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(rejected("FILE_NOT_FOUND", "File is missing."));
        }
        Err(err) => return Ok(rejected("PATH_UNAVAILABLE", &err.to_string())),
    };
    if !meta.is_file() {
        return Ok(rejected("INVALID_PATH", "Expected a regular image file."));
    }
    let src = if external { json!({"kind": "external", "path": display_path}) } else { source(display_path) };
    let size = meta.len() as usize;
    if meta.len() > MAX_IMAGE_BYTES as u64 {
        return Ok(json!({
            "status": "ok",
            "delivery": "inline",
            "kind": "image",
            "image_omitted": true,
            "omitted_reason": "IMAGE_TOO_LARGE",
            "source": src,
            "total_bytes": size,
            "media_type": ext_mime,
            "content": format!(
                "{display_path:?} (image {ext_mime}, {size}B; exceeds {MAX_IMAGE_BYTES}B inline image limit — resize or crop before visual inspection)"
            ),
        }));
    }
    let bytes = match fs::read(file) {
        Ok(b) => b,
        Err(err) => return Ok(rejected("READ_ERROR", &err.to_string())),
    };
    let Some(mime) = detect_image_mime(&bytes) else {
        return Ok(rejected(
            "INVALID_IMAGE",
            &format!("File {display_path:?} has an image extension but is not a valid PNG, JPEG, or WebP image."),
        ));
    };
    let artifact = journal.artifact(run, src, &bytes)?;
    if !external && args.force != Some(true) {
        if let Some(prev_ref) = prior_identical_read(journal, display_path, &artifact.revision, 0, bytes.len()) {
            let short_rev = &artifact.revision[..artifact.revision.len().min(12)];
            return Ok(json!({
                "status": "ok",
                "delivery": "inline",
                "deduped": true,
                "kind": "image",
                "source": artifact.source,
                "result_ref": prev_ref,
                "revision": artifact.revision,
                "total_bytes": bytes.len(),
                "media_type": mime,
                "range": {"byte_start": 0, "byte_end": bytes.len()},
                "content": format!("Unchanged image since {prev_ref} ({display_path:?}, {mime}, {}B, rev {short_rev}; already in context above). Pass force=true to re-read.", bytes.len()),
            }));
        }
    }
    Ok(image_result(&artifact, display_path, mime, &bytes))
}

fn shallow_directory_listing(dir: &Path) -> Result<(String, usize, bool), String> {
    let mut entries: Vec<(String, bool)> = fs::read_dir(dir)
        .map_err(|error| error.to_string())?
        .filter_map(Result::ok)
        .map(|entry| {
            let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
            (entry.file_name().to_string_lossy().into_owned(), is_dir)
        })
        .filter(|(name, _)| !name.is_empty())
        .collect();
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    let total = entries.len();
    let complete = total <= SHALLOW_DIR_LIMIT;
    let shown = total.min(SHALLOW_DIR_LIMIT);
    let mut text = format!("{} (shallow listing, 1 level; truncated if more)\n", dir.display());
    for (name, is_dir) in entries.iter().take(shown) {
        text.push_str(name);
        if *is_dir {
            text.push('/');
        }
        text.push('\n');
    }
    if !complete {
        text.push_str(&format!("... (truncated: {total} entries, showing first {shown})\n"));
    }
    Ok((text, shown, complete))
}

fn source(path: &str) -> Value { json!({"kind": "workspace", "path": path}) }

fn file_snapshot(journal: &mut Journal, run: usize, path: &str, bytes: &[u8]) -> Result<Artifact, String> {
    journal.artifact(run, source(path), bytes)
}

pub(super) fn workspace_revision(ctx: &WorkspaceContext, path: &str) -> Option<Value> {
    let (file, _) = match workspace_path(ctx, path, ResolvePath::Existing) {
        Ok(target) => target,
        Err(err) if err["code"] == "FILE_NOT_FOUND" => return Some(Value::Null),
        Err(_) => return None,
    };
    file_bytes(&file, ctx.config().max_file_bytes).ok().map(|b| json!(b.as_deref().map(revision)))
}

/// Paths whose content differs between two stored workspace manifests.
///
/// Returns every path; callers decide how much to show so an overflow can be
/// reported rather than silently cut.
pub(super) fn changed_paths(journal: &Journal, before: &str, after: &str) -> Vec<String> {
    if before == after {
        return Vec::new();
    }
    let load = |hash: &str| {
        journal
            .get(hash)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<BTreeMap<String, String>>(&bytes).ok())
    };
    let (Some(before_map), Some(after_map)) = (load(before), load(after)) else {
        return Vec::new();
    };
    let mut paths: Vec<String> = before_map
        .keys()
        .chain(after_map.keys())
        .filter(|path| before_map.get(*path) != after_map.get(*path))
        .cloned()
        .collect();
    paths.sort_unstable();
    paths.dedup();
    paths
}

fn detect_eol(text: &str) -> &'static str {
    let lf = text.bytes().filter(|&b| b == b'\n').count();
    if lf == 0 { return "none"; }
    let crlf = text.match_indices("\r\n").count();
    if crlf == 0 { "lf" } else if crlf == lf { "crlf" } else { "mixed" }
}

fn line_offsets(text: &str) -> Vec<usize> {
    let mut offsets = vec![0];
    offsets.extend(text.match_indices('\n').map(|(i, _)| i + 1));
    if !text.is_empty() && !text.ends_with('\n') { offsets.push(text.len()); }
    offsets
}

fn line_location(lines: &[usize], byte: usize) -> usize {
    lines.partition_point(|&start| start <= byte).min(lines.len().saturating_sub(1)).max(1)
}

fn strip_rust_vis(s: &str) -> &str {
    let Some(after) = s.strip_prefix("pub") else { return s; };
    if let Some(rest) = after.strip_prefix(' ') {
        return rest;
    }
    if let Some(after_paren) = after.strip_prefix('(') {
        if let Some(close) = after_paren.find(')') {
            return after_paren[close + 1..].trim_start();
        }
    }
    s
}

fn is_outline_line(ext: &str, line: &str) -> bool {
    let indent = line.len() - line.trim_start_matches([' ', '\t']).len();
    let trimmed = line.trim_start();
    if trimmed.is_empty() { return false; }
    match ext {
        "rs" => {
            if indent > 4 { return false; }
            if indent == 0 && trimmed.starts_with("#[cfg(test)]") { return true; }
            let rest = strip_rust_vis(trimmed);
            let is_fn = rest.starts_with("fn ")
                || rest.starts_with("async fn ")
                || rest.starts_with("const fn ")
                || rest.starts_with("unsafe fn ")
                || rest.starts_with("extern \"");
            if indent > 0 { return is_fn; }
            is_fn
                || rest.starts_with("struct ")
                || rest.starts_with("enum ")
                || rest.starts_with("trait ")
                || rest.starts_with("impl ")
                || rest.starts_with("impl<")
                || rest.starts_with("mod ")
                || rest.starts_with("type ")
                || rest.starts_with("macro_rules! ")
        }
        "py" => {
            if indent > 4 { return false; }
            trimmed.starts_with("def ")
                || trimmed.starts_with("async def ")
                || (indent == 0 && trimmed.starts_with("class "))
        }
        "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" => {
            if indent > 0 { return false; }
            let rest = trimmed.strip_prefix("export ").unwrap_or(trimmed);
            let rest = rest.strip_prefix("default ").unwrap_or(rest);
            let rest = rest.strip_prefix("declare ").unwrap_or(rest);
            let rest = rest.strip_prefix("async ").unwrap_or(rest);
            rest.starts_with("function ")
                || rest.starts_with("class ")
                || rest.starts_with("interface ")
                || rest.starts_with("type ")
                || rest.starts_with("enum ")
        }
        "go" => indent == 0 && (trimmed.starts_with("func ") || trimmed.starts_with("type ")),
        "c" | "h" | "cpp" | "cc" | "cxx" | "hpp" | "java" | "cs" => {
            if indent > 0 { return false; }
            trimmed.starts_with("class ")
                || trimmed.starts_with("struct ")
                || trimmed.starts_with("enum ")
                || trimmed.starts_with("interface ")
                || trimmed.starts_with("namespace ")
                || trimmed.starts_with("public class ")
                || trimmed.starts_with("public interface ")
        }
        "md" => indent == 0 && (trimmed.starts_with("# ") || trimmed.starts_with("## ")),
        _ => false,
    }
}

fn extract_outline(path: &str, text: &str, after_line: usize, max_entries: usize, max_bytes: usize) -> Vec<String> {
    let Some(ext) = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut bytes = 0usize;
    for (idx, line) in text.lines().enumerate() {
        let line_no = idx + 1;
        if line_no <= after_line || !is_outline_line(ext.as_str(), line) {
            continue;
        }
        let trimmed = line.trim().trim_end_matches(['{', ':']).trim_end();
        if trimmed.is_empty() { continue; }
        let (sig, clipped) = truncate_utf8_bytes(trimmed, 80);
        let entry = if clipped {
            format!("L{line_no}: {sig}...")
        } else {
            format!("L{line_no}: {sig}")
        };
        let cost = entry.len() + 4;
        if out.len() >= max_entries || bytes + cost > max_bytes {
            break;
        }
        bytes += cost;
        out.push(entry);
    }
    out
}

fn prior_identical_read(journal: &Journal, path: &str, rev: &str, start: usize, stop: usize) -> Option<String> {
    let covers = |r: &Value| {
        matches!(r.as_array().map(|a| a.as_slice()), Some([a, b]) if a.as_u64().is_some_and(|s| s <= start as u64) && b.as_u64().is_some_and(|e| e >= stop as u64))
    };
    for event in journal.events.iter().rev() {
        if event.kind == "handoff" { break; }
        if event.kind != "tool_result" || event.data["name"] != "read" || event.data["status"] != "ok" { continue; }
        if event.data["live_observation"] == true
            && event.data["source"]["path"] == path
            && event.data["revision"] == rev
            && covers(&event.data["read_range"])
        {
            return event.data["result_ref"].as_str().map(str::to_owned);
        }
        if let Some(obs) = event.data["live_observations"].as_array() {
            if let Some(hit) = obs.iter().find(|x| x["path"] == path && x["revision"] == rev && covers(&x["read_range"])) {
                return hit["result_ref"].as_str().map(str::to_owned);
            }
        }
    }
    None
}

fn read_page(raw: &[u8], artifact: &Artifact, args: &ReadArgs, journal: &Journal) -> Reply {
    let Ok(text) = std::str::from_utf8(raw) else {
        return Ok(rejected("UNSUPPORTED_CONTENT", "Stored artifact is binary and cannot be read as UTF-8 text."));
    };
    let lines = line_offsets(text);
    let count = lines.len() - 1;
    let user = match (args.start_line, args.end_line, args.start_byte, args.end_byte) {
        (None, None, start, end) => Some((start.unwrap_or(0), end.unwrap_or(text.len()))),
        (start, end, None, None) => {
            let start = start.unwrap_or(1);
            let end = end.unwrap_or(count).min(count);
            (start > 0 && end >= start).then(|| lines.get(start - 1).zip(lines.get(end)).map(|(&a, &b)| (a, b))).flatten()
        }
        _ => None,
    };
    let Some((start, end)) = user.filter(|&(a, b)| a <= b && text.is_char_boundary(a) && text.is_char_boundary(b)) else {
        let mut error = rejected("INVALID_RANGE", if args.end_byte.is_some_and(|byte| byte > text.len()) {
            "end_byte is beyond the file. Use total_bytes or omit end_byte to read to the end."
        } else {
            "Use valid source bounds. Choose end_line for line reads, or use byte offsets."
        });
        error["result_ref"] = json!(artifact.result_ref);
        error["revision"] = json!(artifact.revision);
        error["total_bytes"] = json!(text.len());
        error["total_lines"] = json!(count);
        return Ok(error);
    };
    let (eol, trailing_newline) = (detect_eol(text), text.ends_with('\n'));
    let has_explicit_range = args.start_line.is_some()
        || args.end_line.is_some()
        || args.start_byte.is_some()
        || args.end_byte.is_some();
    let is_full_workspace_read = artifact.source["kind"] == "workspace"
        && start == 0
        && !has_explicit_range;
    let outline_path = is_full_workspace_read
        .then(|| artifact.source["path"].as_str())
        .flatten();
    let page_limit = if is_full_workspace_read { 16_384 } else { 49_152 };
    let mut content = truncate_utf8_bytes(&text[start..end], page_limit).0;
    if start + content.len() < end && outline_path.is_some() {
        content = truncate_utf8_bytes(&text[start..end], 14_336).0;
    }
    let stop_preview = start + content.len();
    if artifact.source["kind"] == "workspace"
        && args.result_ref.is_none()
        && args.force != Some(true)
        && content.len() >= 1024
    {
        if let Some(path) = artifact.source["path"].as_str() {
            if let Some(prev_ref) = prior_identical_read(journal, path, &artifact.revision, start, stop_preview) {
                let start_l = line_location(&lines, start);
                let end_l = line_location(&lines, stop_preview.saturating_sub(1).max(start));
                let short_rev = &artifact.revision[..artifact.revision.len().min(12)];
                return Ok(json!({
                    "status": "ok", "delivery": "inline", "deduped": true,
                    "source": artifact.source, "result_ref": prev_ref, "revision": artifact.revision,
                    "total_bytes": text.len(), "total_lines": count, "eol": eol, "trailing_newline": trailing_newline,
                    "range": {"byte_start": start, "byte_end": stop_preview, "start_line": start_l, "end_line": end_l},
                    "coverage": {"requested_bytes": end - start, "returned_bytes": 0, "complete": stop_preview == end},
                    "content": format!("Unchanged since {prev_ref} ({path:?}, lines {start_l}-{end_l}/{count}, rev {short_rev}; already in context above). Pass force=true to re-read verbatim.")
                }));
            }
        }
    }
    loop {
        let stop = start + content.len();
        let end_line = line_location(&lines, stop.saturating_sub(1).max(start));
        let mut result = json!({
            "status": "ok", "delivery": if stop < end { "folded" } else { "inline" },
            "source": artifact.source, "result_ref": artifact.result_ref, "revision": artifact.revision,
            "total_bytes": text.len(), "total_lines": count, "eol": eol, "trailing_newline": trailing_newline,
            "range": {
                "byte_start": start, "byte_end": stop,
                "start_line": line_location(&lines, start), "end_line": end_line
            },
            "coverage": {"requested_bytes": end - start, "returned_bytes": content.len(), "complete": stop == end},
            "content": content
        });
        if stop < end {
            result["next"] = json!({"result_ref": artifact.result_ref, "start_byte": stop, "end_byte": end});
            if let Some(path) = outline_path {
                let outline = extract_outline(path, text, end_line, 128, 4096);
                if !outline.is_empty() {
                    result["outline"] = json!(outline);
                }
            }
        }
        if json_byte_len(&result) <= MAX_RESPONSE_BYTES { return Ok(result); }
        if content.is_empty() { return Ok(rejected("METADATA_LIMIT", "Source metadata exceeds the result budget.")); }
        content = truncate_utf8_bytes(content, content.len() / 2).0;
    }
}

fn format_directory_listing(ctx: &WorkspaceContext, dir: &Path, entries: &[PathBuf]) -> String {
    const COMPACT_MIN_FILES: usize = 60;
    const SUBTREE_EXPAND_MAX: usize = 25;
    const DIRECT_PREVIEW: usize = 10;
    if entries.is_empty() {
        return "(empty directory)\n".to_owned();
    }
    if entries.len() <= COMPACT_MIN_FILES {
        let mut out = entries.iter().map(|p| ctx.relative_display(p)).collect::<Vec<_>>().join("\n");
        out.push('\n');
        return out;
    }
    let dir_prefix = ctx.relative_display(dir);
    let join_prefix = |sub: &str| {
        if dir_prefix == "." { sub.to_owned() } else { format!("{dir_prefix}/{sub}") }
    };
    let mut direct: Vec<String> = Vec::new();
    let mut groups: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for p in entries {
        let disp = ctx.relative_display(p);
        let rel = p.strip_prefix(dir).unwrap_or(p).to_string_lossy().replace('\\', "/");
        match rel.split_once('/') {
            None => direct.push(disp),
            Some((top, rest)) => groups.entry(top.to_owned()).or_default().push((rest.to_owned(), disp)),
        }
    }
    let mut lines: Vec<String> = Vec::new();
    let push_slice = |out: &mut Vec<String>, items: &[String], label: &str| {
        if items.len() <= SUBTREE_EXPAND_MAX {
            out.extend(items.iter().cloned());
        } else {
            out.extend(items.iter().take(DIRECT_PREVIEW).cloned());
            out.push(format!("{label}/ (+{} more files — use read(path={label:?}) to list all)", items.len() - DIRECT_PREVIEW));
        }
    };
    push_slice(&mut lines, &direct, &dir_prefix);
    for (top, items) in groups {
        let top_disp = join_prefix(&top);
        if items.len() <= SUBTREE_EXPAND_MAX {
            lines.extend(items.into_iter().map(|(_, disp)| disp));
            continue;
        }
        let mut sub_direct: Vec<String> = Vec::new();
        let mut sub_groups: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (rest, disp) in items {
            match rest.split_once('/') {
                None => sub_direct.push(disp),
                Some((sub, _)) => sub_groups.entry(sub.to_owned()).or_default().push(disp),
            }
        }
        push_slice(&mut lines, &sub_direct, &top_disp);
        for (sub, files) in sub_groups {
            let sub_disp = format!("{top_disp}/{sub}");
            if files.len() <= SUBTREE_EXPAND_MAX {
                lines.extend(files);
            } else {
                lines.push(format!("{sub_disp}/ ({} files — use read(path={sub_disp:?}) to expand)", files.len()));
            }
        }
    }
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

pub fn read(ctx: &WorkspaceContext, journal: &mut Journal, run: usize, args: &Value) -> Reply {
    if let Some(error) = miswritten_read_arg(args) { return Ok(error); }
    let args: ReadArgs = match parse(args) { Ok(v) => v, Err(err) => return Ok(err) };
    if args.pattern.is_some() { return read_search(ctx, journal, run, &args); }
    let mut dir_meta = None;
    let mut shallow_listing = false;
    let mut lossy_replacements = None;
    let has_text_range = args.start_line.is_some()
        || args.end_line.is_some()
        || args.start_byte.is_some()
        || args.end_byte.is_some();
    let artifact = match (&args.path, &args.result_ref) {
        (Some(path), None) => {
            if let Some(dir) = external_directory(ctx, path) {
                let (listing, shown, complete) = shallow_directory_listing(&dir)?;
                dir_meta = Some((shown, complete));
                shallow_listing = true;
                journal.artifact(run, json!({"kind": "external", "path": path, "directory": true}), listing.as_bytes())?
            } else {
                let (file, path, external) = match read_target(ctx, path) { Ok(p) => p, Err(e) => return Ok(e) };
                if file.is_dir() {
                    let ignore = super::ignore::Ignore::read(ctx.root());
                    let (entries, stop) = walk_in(ctx.root(), &file, ctx.config().max_list_entries, &ignore, None)?;
                    let complete = stop == WalkStop::Complete;
                    dir_meta = Some((entries.len(), complete));
                    let mut listing = format_directory_listing(ctx, &file, &entries);
                    if !complete { listing.push_str("... (truncated at file limit)\n"); }
                    journal.artifact(run, json!({"kind": "directory", "path": path}), listing.as_bytes())?
                } else {
                    if let Some(ext_mime) = image_extension_mime(&file) {
                        if has_text_range {
                            return Ok(rejected(
                                "UNSUPPORTED_CONTENT",
                                "Image files cannot be sliced by line or byte range; call read(path=...) without range bounds to inspect visually.",
                            ));
                        }
                        return read_image_file(&file, &path, external, &args, journal, run, ext_mime);
                    }
                    let (bytes, replacements) = match file_text_lossy(&file, ctx.config().max_file_bytes) {
                        Ok(Some(read)) => read,
                        Ok(None) => return Ok(rejected("PATH_UNAVAILABLE", "File is missing.")),
                        Err(e) => return Ok(e),
                    };
                    if replacements > 0 { lossy_replacements = Some(replacements); }
                    let source = if external { json!({"kind": "external", "path": path}) } else { source(&path) };
                    journal.artifact(run, source, &bytes)?
                }
            }
        }
        (path, Some(reference)) => match journal.resolve(reference) {
            Some(a) if path.as_deref().is_none_or(|p| a.source["path"].as_str() == Some(p)) => a,
            Some(_) => return Ok(rejected("SOURCE_MISMATCH", "The supplied path does not identify the stored snapshot's source.")),
            None => return Ok(rejected("RESULT_NOT_FOUND", "No such snapshot in this session.")),
        },
        _ => return Ok(rejected("INVALID_ARGUMENT", "Supply either path or result_ref.")),
    };
    let raw = journal.get(&artifact.revision)?;
    if args.result_ref.is_some() {
        if let Some(mime) = detect_image_mime(&raw) {
            if has_text_range {
                return Ok(rejected(
                    "UNSUPPORTED_CONTENT",
                    "Stored artifact is a binary image; omit line/byte bounds to view it.",
                ));
            }
            let display_path = artifact.source["path"].as_str().unwrap_or(&artifact.result_ref);
            return Ok(image_result(&artifact, display_path, mime, &raw));
        }
    }
    let mut res = read_page(&raw, &artifact, &args, journal)?;
    if let Some((n, complete)) = dir_meta {
        res["directory_entries"] = json!(n);
        res["directory_complete"] = json!(complete);
    }
    if shallow_listing {
        res["shallow_listing"] = json!(true);
    }
    if let Some(replacements) = lossy_replacements {
        res["encoding"] = json!("utf-8-lossy");
        res["replacement_chars"] = json!(replacements);
    }
    Ok(res)
}

const MAX_SEARCH_HITS: usize = 500;
const MAX_HITS_PER_FILE_IN_DIR: usize = 100;
const MAX_DISTRIBUTION_FILES: usize = 100;

fn read_search(ctx: &WorkspaceContext, journal: &mut Journal, run: usize, args: &ReadArgs) -> Reply {
    let pat = args.pattern.as_deref().unwrap_or("");
    if pat.is_empty() { return Ok(rejected("INVALID_ARGUMENT", "pattern must be nonempty.")); }
    let ignore_case = args.ignore_case == Some(true);
    let ctx_lines = args.context_lines.unwrap_or(0).min(5);
    let re = if args.regex == Some(true) {
        Some(match regex::RegexBuilder::new(pat).case_insensitive(ignore_case).build() {
            Ok(r) => r, Err(e) => return Ok(rejected("INVALID_ARGUMENT", &e.to_string())),
        })
    } else { None };
    let pat_lower = ignore_case.then(|| pat.to_lowercase());
    let matches_line = |line: &str| match (&re, &pat_lower) {
        (Some(r), _) => r.is_match(line),
        (None, Some(low)) => line.to_lowercase().contains(low),
        (None, None) => line.contains(pat),
    };
    let (mut total, mut hits) = (0usize, Vec::new());
    let mut file_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut per_file_capped = false;
    let format_line = |label: &str, sep: char, ln: usize, line: &str| {
        let (snippet, clipped) = truncate_utf8_bytes(line, MAX_HIT_TEXT_BYTES);
        if clipped { format!("{label}{sep}{ln}\t{snippet}...") } else { format!("{label}{sep}{ln}\t{snippet}") }
    };
    let mut scan_text = |label: &str, text: &str, per_file_limit: usize| {
        let mut file_hits = 0usize;
        if ctx_lines == 0 {
            for (i, line) in text.lines().enumerate() {
                if matches_line(line) {
                    total += 1;
                    file_hits += 1;
                    if file_hits <= per_file_limit && hits.len() < MAX_SEARCH_HITS {
                        hits.push(format_line(label, ':', i + 1, line));
                    } else if file_hits > per_file_limit {
                        per_file_capped = true;
                    }
                }
            }
        } else {
            let lines: Vec<&str> = text.lines().collect();
            let mut matched = Vec::new();
            for (i, line) in lines.iter().enumerate() {
                if matches_line(line) {
                    total += 1;
                    file_hits += 1;
                    if file_hits <= per_file_limit && hits.len() + matched.len() < MAX_SEARCH_HITS {
                        matched.push(i);
                    } else if file_hits > per_file_limit {
                        per_file_capped = true;
                    }
                }
            }
            let mut last_emitted: Option<usize> = None;
            let matched_set: HashSet<usize> = matched.iter().copied().collect();
            for m in matched {
                let lo = m.saturating_sub(ctx_lines);
                let hi = (m + ctx_lines).min(lines.len().saturating_sub(1));
                if last_emitted.is_some_and(|prev| lo > prev + 1) { hits.push("--".to_owned()); }
                for (idx, line) in lines.iter().enumerate().take(hi + 1).skip(lo) {
                    if last_emitted.is_some_and(|prev| idx <= prev) { continue; }
                    let sep = if matched_set.contains(&idx) { ':' } else { '-' };
                    hits.push(format_line(label, sep, idx + 1, line));
                    last_emitted = Some(idx);
                }
            }
        }
        if file_hits > 0 {
            *file_counts.entry(label.to_owned()).or_insert(0) += file_hits;
        }
    };
    let label = match (&args.path, &args.result_ref) {
        (Some(p), None) => {
            let (file, rel, _) = match read_target(ctx, p) { Ok(v) => v, Err(e) => return Ok(e) };
            if file.is_dir() {
                let ignore = super::ignore::Ignore::read(ctx.root());
                let (files, _) = walk_in(ctx.root(), &file, ctx.config().max_list_entries, &ignore, None)?;
                for f in files {
                    let disp = ctx.relative_display(&f);
                    if let Ok(Some(bytes)) = file_bytes(&f, ctx.config().max_file_bytes) {
                        if let Ok(s) = std::str::from_utf8(&bytes) {
                            scan_text(&disp, s, MAX_HITS_PER_FILE_IN_DIR);
                        }
                    }
                }
            } else {
                if image_extension_mime(&file).is_some() {
                    return Ok(rejected(
                        "UNSUPPORTED_CONTENT",
                        "Cannot search text inside an image file; call read(path=...) without pattern to inspect visually.",
                    ));
                }
                let (bytes, _) = match file_text_lossy(&file, ctx.config().max_file_bytes) {
                    Ok(Some(b)) => b, Ok(None) => return Ok(rejected("PATH_UNAVAILABLE", "File is missing.")), Err(e) => return Ok(e),
                };
                let text = std::str::from_utf8(&bytes).unwrap_or_default();
                scan_text(&rel, text, MAX_SEARCH_HITS);
            }
            rel
        }
        (p, Some(reference)) => match journal.resolve(reference) {
            Some(a) if p.as_deref().is_none_or(|x| a.source["path"].as_str() == Some(x)) => {
                let raw = journal.get(&a.revision)?;
                let lbl = a.source["path"].as_str().unwrap_or(reference).to_owned();
                let Ok(text) = std::str::from_utf8(&raw) else {
                    return Ok(rejected("UNSUPPORTED_CONTENT", "Cannot search text inside a binary or image artifact."));
                };
                scan_text(&lbl, text, MAX_SEARCH_HITS);
                lbl
            }
            Some(_) => return Ok(rejected("SOURCE_MISMATCH", "The supplied path does not identify the stored snapshot's source.")),
            None => return Ok(rejected("RESULT_NOT_FOUND", "No such snapshot in this session.")),
        },
        _ => return Ok(rejected("INVALID_ARGUMENT", "Supply either path or result_ref with pattern.")),
    };
    let mut header = if hits.is_empty() {
        let looks_like_regex = re.is_none()
            && (pat.contains('|')
                || pat.contains(".*")
                || pat.contains(".+")
                || pat.starts_with('^')
                || pat.ends_with('$'));
        if looks_like_regex {
            format!("No literal matches for {pat:?} (pass regex=true for regex matching).\n")
        } else {
            format!("No matches for {pat:?}.\n")
        }
    } else if total > hits.len() {
        let cap_note = if per_file_capped { format!(", up to {MAX_HITS_PER_FILE_IN_DIR}/file") } else { String::new() };
        format!("{total} matches across {} file(s) (showing {}{cap_note}):\n", file_counts.len(), hits.len())
    } else {
        format!("{total} matches:\n")
    };
    if file_counts.len() > 1 {
        let mut ranked: Vec<(&String, &usize)> = file_counts.iter().collect();
        ranked.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
        let summary: Vec<String> = ranked
            .iter()
            .take(MAX_DISTRIBUTION_FILES)
            .map(|(f, n)| format!("{f} ({n})"))
            .collect();
        let more = if ranked.len() > MAX_DISTRIBUTION_FILES {
            format!(", ... (+{} files)", ranked.len() - MAX_DISTRIBUTION_FILES)
        } else {
            String::new()
        };
        header.push_str(&format!("Files: {}{more}\n", summary.join(", ")));
    }
    let body = if hits.is_empty() {
        header
    } else {
        format!("{header}{}\n", hits.join("\n"))
    };
    let art = journal.artifact(run, json!({"kind": "search", "path": label, "pattern": pat}), body.as_bytes())?;
    let mut res = read_page(body.as_bytes(), &art, &ReadArgs {
        path: None, result_ref: None, pattern: None, regex: None, ignore_case: None,
        context_lines: None, force: None,
        start_line: None, end_line: None, start_byte: None, end_byte: None,
    }, journal)?;
    res["total_matches"] = json!(total);
    res["files_matched"] = json!(file_counts.len());
    Ok(res)
}

pub(super) fn read_history(ctx: &WorkspaceContext, journal: &mut Journal, run: usize, raw_args: &Value) -> Reply {
    if !raw_args["paths"].is_null() { return Ok(rejected("INVALID_ARGUMENT", "Use history with optional path alone.")); }
    let args: ReadArgs = match parse(raw_args) { Ok(v) => v, Err(err) => return Ok(err) };
    if args.result_ref.is_some() { return Ok(rejected("INVALID_ARGUMENT", "Use history with optional path alone.")); }
    let filter_path = match args.path.as_deref().map(str::trim) {
        None | Some("") | Some(".") | Some("./") => None,
        Some(p) => match workspace_path(ctx, p, ResolvePath::MissingParents) {
            Ok((_, rel)) if rel.is_empty() || rel == "." => None,
            Ok((_, rel)) => Some(rel),
            Err(e) => return Ok(e),
        },
    };
    let mut entries: Vec<(usize, String)> = Vec::new();
    if let Some(target) = &filter_path {
        let (mut seen_revs, mut pending_initials) = (HashSet::new(), Vec::new());
        for e in &journal.events {
            if e.kind == "artifact" && e.data["source"]["kind"] == "workspace" && e.data["source"]["path"] == *target {
                let (r, rev) = (e.data["result_ref"].as_str().unwrap_or(""), e.data["revision"].as_str().unwrap_or(""));
                seen_revs.insert(rev.to_owned());
                entries.push((e.seq, format!("run {} event {} artifact result_ref={r:?} source={target:?} bytes={} rev={}", e.run, e.seq, e.data["bytes"], &rev[..rev.len().min(12)])));
            } else if e.kind == "edit_receipt" && e.data["status"] == "ok" && e.data["source"]["path"] == *target {
                let rev = e.data["revision"].as_str().unwrap_or("");
                let extra = e.data["diff_ref"].as_str().map(|d| format!(" diff_ref={d:?}")).unwrap_or_default();
                entries.push((e.seq, format!("run {} event {} edit path={target:?} rev={}{extra}", e.run, e.seq, &rev[..rev.len().min(12)])));
            } else if e.kind == "user" {
                if let Some(m_hash) = e.data["workspace_revision_at_start"].as_str() {
                    if let Ok(m) = journal.get(m_hash).and_then(|b| serde_json::from_slice::<BTreeMap<String, String>>(&b).map_err(|err| err.to_string())) {
                        if let Some(blob) = m.get(target) { pending_initials.push((e.run, e.seq, blob.clone())); }
                    }
                }
            }
        }
        for (u_run, u_seq, blob) in pending_initials {
            if !seen_revs.insert(blob.clone()) { continue; }
            if let Ok(bytes) = journal.get(&blob) {
                let art = journal.artifact(run, source(target), &bytes)?;
                entries.push((u_seq, format!("run {u_run} event {u_seq} initial_snapshot result_ref={:?} source={target:?} bytes={} rev={}", art.result_ref, bytes.len(), &blob[..blob.len().min(12)])));
            }
        }
        entries.sort_by_key(|(seq, _)| *seq);
    } else {
        let mut exec_cmds: std::collections::HashMap<&str, String> = std::collections::HashMap::new();
        for e in &journal.events {
            let Some(op) = e.data["operation"].as_str() else { continue };
            let raw = if e.kind == "exec_intent" {
                e.data["command"].as_str().map(str::to_owned).or_else(|| {
                    e.data["argv"].as_array().map(|arr| {
                        arr.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")
                    })
                })
            } else if e.kind == "tool_attempt" && e.data["name"] == "exec" && !exec_cmds.contains_key(op) {
                e.data["arguments"]
                    .as_str()
                    .and_then(|h| journal.get(h).ok())
                    .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                    .and_then(|args| {
                        args["command"].as_str().map(str::to_owned).or_else(|| {
                            args["argv"].as_array().map(|arr| {
                                arr.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" ")
                            })
                        })
                    })
            } else {
                None
            };
            if let Some(raw) = raw {
                let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
                if !collapsed.is_empty() {
                    let (head, clipped) = truncate_utf8_bytes(&collapsed, 100);
                    let preview = if clipped {
                        format!("{}...", truncate_utf8_bytes(head, 97).0)
                    } else {
                        head.to_owned()
                    };
                    exec_cmds.insert(op, preview);
                }
            }
        }
        for e in &journal.events {
            let line = match e.kind.as_str() {
                "user" => e.data["workspace_revision_at_start"].as_str().map(|r| format!("run {} event {} user checkpoint={}", e.run, e.seq, &r[..r.len().min(12)])),
                "artifact" if e.data["source"]["kind"] == "workspace" => {
                    let (r, p, rev) = (e.data["result_ref"].as_str().unwrap_or(""), e.data["source"]["path"].as_str().unwrap_or(""), e.data["revision"].as_str().unwrap_or(""));
                    Some(format!("run {} event {} artifact result_ref={r:?} source={p:?} bytes={} rev={}", e.run, e.seq, e.data["bytes"], &rev[..rev.len().min(12)]))
                }
                "edit_receipt" if e.data["status"] == "ok" => {
                    let (p, rev) = (e.data["source"]["path"].as_str().unwrap_or(""), e.data["revision"].as_str().unwrap_or(""));
                    let extra = e.data["diff_ref"].as_str().map(|d| format!(" diff_ref={d:?}")).unwrap_or_default();
                    let tx = e.data["tx_id"].as_str().map(|t| format!(" tx={t:?}")).unwrap_or_default();
                    Some(format!("run {} event {} edit path={p:?} rev={}{tx}{extra}", e.run, e.seq, &rev[..rev.len().min(12)]))
                }
                "changeset_receipt" if e.data["status"] == "ok" => {
                    let files: Vec<&str> = e.data["files"].as_array().into_iter().flatten()
                        .filter_map(|f| f["source"]["path"].as_str()).collect();
                    Some(format!("run {} event {} changeset tx={:?} files={files:?}", e.run, e.seq, e.data["tx_id"].as_str().unwrap_or("")))
                }
                "exec_receipt" => {
                    let ch = match (e.data["before_workspace_revision"].as_str(), e.data["workspace_revision"].as_str()) {
                        // A read-only exec records empty revisions on purpose:
                        // there is no manifest pair to diff.
                        (Some(bh), Some(ah)) if !bh.is_empty() && !ah.is_empty() => {
                            let mut paths = changed_paths(journal, bh, ah);
                            paths.truncate(6);
                            if paths.is_empty() { String::new() } else { format!(" changed={paths:?}") }
                        }
                        _ => String::new(),
                    };
                    let cmd = e.data["operation"]
                        .as_str()
                        .and_then(|op| exec_cmds.get(op))
                        .map(|c| format!(" cmd={c:?}"))
                        .unwrap_or_default();
                    Some(format!("run {} event {} exec exit={} result_ref={:?}{ch}{cmd}", e.run, e.seq, e.data["exit_code"], e.data["result_ref"].as_str().unwrap_or("")))
                }
                "validation_receipt" => Some(format!(
                    "run {} event {} validate check={:?} {} result_ref={:?}",
                    e.run, e.seq, e.data["check"].as_str().unwrap_or(""), if e.data["passed"] == true { "PASS" } else { "FAIL" }, e.data["result_ref"].as_str().unwrap_or("")
                )),
                "rollback_receipt" => Some(format!("run {} event {} rollback target_event={} paths={}", e.run, e.seq, e.data["checkpoint_event"], e.data["paths"])),
                _ => None,
            };
            if let Some(l) = line { entries.push((e.seq, l)); }
        }
    }
    let mut text = entries.into_iter().map(|(_, l)| l).collect::<Vec<_>>().join("\n");
    if text.is_empty() {
        if let Some(target) = &filter_path {
            text.push_str(&missing_history_path_message(journal, target));
        } else {
            text.push_str("No archived workspace timeline entries recorded in this session.\n");
        }
    } else if filter_path.is_some() {
        text.push_str("\nUse read(result_ref=\"...\") to inspect a historical snapshot; cite result_ref (e.g. r5) or event number when reporting a snapshot source.\n");
    } else {
        text.push_str("\nUse read(result_ref=\"...\") for snapshots/outputs (cite result_ref or event number as source), or rollback(to_event=..., paths=[...], dry_run=true).\n");
    }
    let artifact = journal.artifact(run, json!({"kind": "history_index", "path": filter_path}), text.as_bytes())?;
    read_page(text.as_bytes(), &artifact, &args, journal)
}

fn missing_history_path_message(journal: &Journal, target: &str) -> String {
    let mut touched = std::collections::BTreeSet::<String>::new();
    let mut snapshot_paths = std::collections::BTreeSet::<String>::new();
    for e in &journal.events {
        match e.kind.as_str() {
            "artifact" if e.data["source"]["kind"] == "workspace" => {
                if let Some(p) = e.data["source"]["path"].as_str().filter(|p| !p.is_empty()) {
                    touched.insert(p.to_owned());
                }
            }
            "edit_receipt" if e.data["status"] == "ok" => {
                if let Some(p) = e.data["source"]["path"].as_str().filter(|p| !p.is_empty()) {
                    touched.insert(p.to_owned());
                }
            }
            "changeset_receipt" if e.data["status"] == "ok" => {
                for p in e.data["files"].as_array().into_iter().flatten().filter_map(|f| f["source"]["path"].as_str()) {
                    if !p.is_empty() {
                        touched.insert(p.to_owned());
                    }
                }
            }
            "exec_receipt" => {
                for p in e.data["changed"].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    if !p.is_empty() {
                        touched.insert(p.to_owned());
                    }
                }
            }
            "user" => {
                if let Some(m_hash) = e.data["workspace_revision_at_start"].as_str().filter(|h| !h.is_empty()) {
                    if let Ok(m) = journal.get(m_hash).and_then(|b| {
                        serde_json::from_slice::<BTreeMap<String, String>>(&b).map_err(|err| err.to_string())
                    }) {
                        snapshot_paths.extend(m.into_keys());
                    }
                }
            }
            _ => {}
        }
    }
    if touched.is_empty() && snapshot_paths.is_empty() {
        return "No archived workspace timeline entries recorded in this session.\n".to_owned();
    }
    let target_base = target.rsplit('/').next().unwrap_or(target);
    let suffix = format!("/{target}");
    let mut matches = Vec::new();
    for path in touched.iter().chain(snapshot_paths.iter()) {
        if matches.iter().any(|m: &String| m == path) {
            continue;
        }
        let base = path.rsplit('/').next().unwrap_or(path);
        if path.ends_with(&suffix) || (!target_base.is_empty() && base.eq_ignore_ascii_case(target_base)) {
            matches.push(path.clone());
            if matches.len() >= 10 {
                break;
            }
        }
    }
    let mut msg = format!("No archived workspace timeline entries for {target:?}.");
    if !matches.is_empty() {
        msg.push_str(&format!(" Matching recorded paths: {}.", matches.join(", ")));
    } else {
        let pool = if !touched.is_empty() { &touched } else { &snapshot_paths };
        let shown: Vec<&str> = pool.iter().map(String::as_str).take(12).collect();
        if !shown.is_empty() {
            let more = if pool.len() > shown.len() { ", ..." } else { "" };
            msg.push_str(&format!(" Recorded paths in this session: {}{more}.", shown.join(", ")));
        }
    }
    msg.push_str(" Pass the full workspace-relative path, or omit path (`read(history=true)`) to list the full session timeline.\n");
    msg
}

pub(super) fn inspect_artifact_content(artifact: &Artifact, load: impl Fn(&str) -> Result<Vec<u8>, String>) -> Result<String, String> {
    let bytes = load(&artifact.revision)?;
    if let Some(mime) = detect_image_mime(&bytes) {
        let label = artifact.source["path"].as_str().unwrap_or(&artifact.result_ref);
        return Ok(format!("[image {mime}, {} bytes, source={label}, rev={}]\n", bytes.len(), artifact.revision));
    }
    String::from_utf8(bytes).map_err(|e| e.to_string())
}

fn conflict(journal: &mut Journal, run: usize, path: &str, before: &Option<String>, actual: Option<&[u8]>) -> Reply {
    let mut error = rejected("REVISION_CONFLICT", "Review the current content before changing this file.");
    error["path"] = json!(path);
    error["expected_revision"] = json!(before);
    if let Some(bytes) = actual {
        let artifact = file_snapshot(journal, run, path, bytes)?;
        let content = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
        error["source"] = json!(artifact.source);
        error["revision"] = json!(artifact.revision);
        error["current_revision"] = json!(artifact.revision);
        error["result_ref"] = json!(artifact.result_ref);
        error["preview"] = json!(truncate_utf8_bytes(content, 4096).0);
    } else {
        error["current_revision"] = Value::Null;
        error["reason"] = json!("The live file is absent. Read the path to confirm before recreating it.");
    }
    Ok(error)
}

pub(super) fn add_conflict_diff(journal: &mut Journal, run: usize, result: &mut Value) -> Result<(), String> {
    let (Some(before), Some(after)) = (result["expected_revision"].as_str(), result["current_revision"].as_str()) else { return Ok(()); };
    let (prev, curr) = (journal.get(before)?, journal.get(after)?);
    let diff = diffy::create_patch(
        std::str::from_utf8(&prev).map_err(|e| e.to_string())?,
        std::str::from_utf8(&curr).map_err(|e| e.to_string())?,
    ).to_string();
    let (preview, clipped) = truncate_utf8_bytes(&diff, 8192);
    let artifact = journal.artifact(run, json!({"kind": "diff", "path": result["path"], "before": before, "after": after}), diff.as_bytes())?;
    result["diff"] = json!(preview);
    if clipped { result["diff_ref"] = json!(artifact.result_ref); }
    Ok(())
}

fn edit_text(old: &str, changes: Vec<TextChange>) -> Result<String, Value> {
    if changes.is_empty() { return Err(rejected("EMPTY_EDIT", "Supply at least one local edit.")); }
    let mut located = Vec::new();
    let file_pure_crlf = detect_eol(old) == "crlf";
    for change in changes {
        if change.old_text.is_empty() { return Err(rejected("EMPTY_MATCH", "old_text must identify existing source text.")); }
        let needle = if file_pure_crlf && !change.old_text.contains("\r\n") && change.old_text.contains('\n') {
            change.old_text.replace('\n', "\r\n")
        } else {
            change.old_text
        };
        let replacement = if file_pure_crlf && !change.new_text.contains("\r\n") && change.new_text.contains('\n') {
            change.new_text.replace('\n', "\r\n")
        } else {
            change.new_text
        };
        let Some(start) = old.find(&needle) else { return Err(missing_text_error(old, &needle)); };
        let next = start + needle.chars().next().expect("nonempty").len_utf8();
        if let Some(other) = old[next..].find(&needle).map(|o| next + o) {
            let offsets = line_offsets(old);
            let mut error = rejected("AMBIGUOUS_MATCH", "old_text matches more than once. Include unique context.");
            let match_lines = [line_location(&offsets, start), line_location(&offsets, other)];
            error["match_lines"] = json!(match_lines);
            error["match_byte_starts"] = json!([start, other]);
            attach_edit_context(&mut error, old, &match_lines);
            return Err(error);
        }
        located.push((start, start + needle.len(), replacement));
    }
    located.sort_by_key(|edit| (edit.0, edit.1));
    let (mut cursor, mut candidate) = (0, String::new());
    for (start, end, new_text) in located {
        if start < cursor { return Err(rejected("OVERLAPPING_EDITS", "Changes overlap in the original revision.")); }
        candidate.push_str(&old[cursor..start]);
        candidate.push_str(&new_text);
        cursor = end;
    }
    candidate.push_str(&old[cursor..]);
    Ok(candidate)
}

fn missing_text_error(old: &str, needle: &str) -> Value {
    let mut error = rejected("TEXT_NOT_FOUND", "old_text is absent. Read the exact source range.");
    let (file_crlf, needle_crlf) = (old.contains("\r\n"), needle.contains("\r\n"));
    let swapped = if file_crlf && needle.contains('\n') && !needle_crlf { Some((needle.replace('\n', "\r\n"), "crlf", "lf")) }
        else if !file_crlf && needle_crlf { Some((needle.replace("\r\n", "\n"), "lf", "crlf")) } else { None };
    if let Some((converted, file_eol, needle_eol)) = swapped {
        if let Some(start) = old.find(&converted) {
            let offsets = line_offsets(old);
            error["reason"] = json!(format!("old_text is absent. The file uses {file_eol} line endings while old_text uses {needle_eol}; read the exact range before retrying."));
            error["line_ending_mismatch"] = json!({"file": file_eol, "old_text": needle_eol});
            let start_line = line_location(&offsets, start);
            let end_line = line_location(&offsets, start + converted.len().saturating_sub(1));
            error["candidate_range"] = json!({"start_line": start_line, "end_line": end_line});
            attach_edit_context(&mut error, old, &[start_line]);
            return error;
        }
    }
    let old_lines: Vec<&str> = old.lines().collect();
    let mut selected = None;
    for raw in needle.lines() {
        let anchor = raw.trim();
        if anchor.chars().count() < 3
            || !anchor.chars().any(|c| c.is_alphanumeric() || c == '_')
        {
            continue;
        }
        let mut hits = Vec::new();
        for (idx, line) in old_lines.iter().enumerate() {
            if line.trim().contains(anchor) {
                hits.push(idx + 1);
                if hits.len() > 3 { break; }
            }
        }
        if !hits.is_empty() && hits.len() <= 3 {
            selected = Some(hits);
            break;
        }
    }
    if let Some(hits) = selected {
        let first = hits[0];
        error["anchor_lines"] = json!(hits);
        error["candidate_range"] = json!({"start_line": first.saturating_sub(2).max(1), "end_line": (first + 2).min(old_lines.len().max(1))});
        attach_edit_context(&mut error, old, &hits);
    }
    error
}

/// On an edit miss, show the few lines around the failed anchor so the model
/// can retry without spending another round on `read`. Success paths never
/// pay for this. The block is capped at 2 KiB.
fn attach_edit_context(error: &mut Value, old: &str, centers: &[usize]) {
    let lines: Vec<&str> = old.lines().collect();
    if lines.is_empty() { return; }
    let mut wanted = std::collections::BTreeSet::new();
    for center in centers.iter().copied().take(3) {
        if center == 0 { continue; }
        let start = center.saturating_sub(3).max(1);
        let end = (center + 3).min(lines.len());
        for line in start..=end { wanted.insert(line); }
    }
    if wanted.is_empty() { return; }
    let mut text = String::from("Nearby source (line numbers):");
    for line in wanted {
        let (raw, _) = truncate_utf8_bytes(lines[line - 1], 300);
        let entry = format!("\n{line:>5} | {raw}");
        if text.len() + entry.len() > 2048 {
            let (cut, _) = truncate_utf8_bytes(&text, 1984);
            text = format!("{cut}\n... (truncated)");
            break;
        }
        text.push_str(&entry);
    }
    error["context"] = json!(text);
}

pub(super) fn resume_edit(ctx: &WorkspaceContext, journal: &mut Journal, run: usize, operation: &str) -> Option<Reply> {
    if let Some(receipt) = journal.events.iter().find(|e| e.kind == "edit_receipt" && e.data["operation"] == operation) {
        return Some(Ok(receipt.data.clone()));
    }
    if let Some(saved) = journal.events.iter().find(|e| e.kind == "edit_intent" && e.data["operation"] == operation) {
        let intent = serde_json::from_value(saved.data.clone()).map_err(|e| e.to_string());
        return Some(intent.and_then(|intent| commit(ctx, journal, run, &intent, true)));
    }
    None
}

pub(super) fn apply_edit(
    ctx: &WorkspaceContext, journal: &mut Journal, run: usize, operation: &str,
    (target, path): (PathBuf, String), expected: Option<Option<String>>, edit: Edit,
) -> Reply {
    let origin = match file_bytes(&target, ctx.config().max_file_bytes) { Ok(b) => b, Err(e) => return Ok(e) };
    let before = origin.as_deref().map(revision);
    if let Some(expected) = expected.filter(|exp| *exp != before) {
        return conflict(journal, run, &path, &expected, origin.as_deref());
    }
    if before.is_none() && !matches!(edit, Edit::Write(_)) {
        let mut error = rejected("FILE_NOT_FOUND", "The file is absent. Use write to create it.");
        error["path"] = json!(path);
        return Ok(error);
    }
    let old = std::str::from_utf8(origin.as_deref().unwrap_or_default()).map_err(|e| e.to_string())?;
    let next = match match edit { Edit::Text(c) => edit_text(old, c), Edit::Write(c) => Ok(c) } {
        Ok(next) => next,
        Err(mut error) => {
            let artifact = file_snapshot(journal, run, &path, old.as_bytes())?;
            error["source"] = json!(artifact.source);
            error["result_ref"] = json!(artifact.result_ref);
            error["current_revision"] = json!(artifact.revision);
            if let Some(range) = error.get("candidate_range").cloned() {
                error["read"] = json!({"result_ref": artifact.result_ref, "start_line": range["start_line"], "end_line": range["end_line"]});
            }
            return Ok(error);
        }
    };
    if next.len() > ctx.config().max_file_bytes {
        return Ok(rejected("FILE_LIMIT", "Candidate content exceeds the workspace file size limit."));
    }
    if let Some(bytes) = &origin { journal.put(bytes)?; }
    let after = journal.put(next.as_bytes())?;
    if before.as_deref() == Some(after.as_str()) {
        let artifact = file_snapshot(journal, run, &path, old.as_bytes())?;
        let mut error = rejected("NO_OP_EDIT", "The requested change produces identical file bytes; nothing was written.");
        error["source"] = json!(artifact.source);
        error["current_revision"] = json!(artifact.revision);
        error["result_ref"] = json!(artifact.result_ref);
        return Ok(error);
    }
    let intent = Intent { operation: operation.to_owned(), path, before, after, tx_id: None };
    journal.append(run, "edit_intent", json!(intent))?;
    commit(ctx, journal, run, &intent, false)
}

pub(super) fn apply_changeset(
    ctx: &WorkspaceContext, journal: &mut Journal, run: usize, operation: &str, items: Vec<ChangesetItem>,
) -> Reply {
    if let Some(saved) = journal.events.iter().find(|e| e.kind == "changeset_receipt" && e.data["operation"] == operation) {
        return Ok(saved.data.clone());
    }
    if let Some(event) = journal.events.iter().rev().find(|e| {
        e.kind == "changeset_recovery" && e.data["operation"] == operation && e.data["status"] == "conflict"
    }) {
        let mut err = rejected("CHANGESET_CONFLICT", "An earlier attempt at this atomic edit stopped partway and one of its files has changed since. Inspect the workspace before retrying.");
        err["path"] = event.data["path"].clone();
        return Ok(err);
    }
    if items.is_empty() {
        return Ok(rejected("INVALID_ARGUMENT", "files must contain at least one file edit."));
    }
    let mut seen = HashSet::new();
    let mut planned = Vec::with_capacity(items.len());
    for (idx, item) in items.into_iter().enumerate() {
        if !seen.insert(item.path.clone()) {
            let mut err = rejected("INVALID_ARGUMENT", "Duplicate path in atomic edit files list.");
            err["path"] = json!(item.path);
            err["failed_path"] = json!(item.path);
            err["failed_index"] = json!(idx);
            return Ok(err);
        }
        let origin = match file_bytes(&item.target, ctx.config().max_file_bytes) {
            Ok(b) => b,
            Err(mut err) => {
                err["failed_path"] = json!(item.path);
                err["failed_index"] = json!(idx);
                return Ok(err);
            }
        };
        let before = origin.as_deref().map(revision);
        if let Some(expected) = item.expected.filter(|exp| *exp != before) {
            let mut err = conflict(journal, run, &item.path, &expected, origin.as_deref())?;
            err["failed_path"] = json!(item.path);
            err["failed_index"] = json!(idx);
            return Ok(err);
        }
        if before.is_none() && !matches!(item.edit, Edit::Write(_)) {
            let mut err = rejected("FILE_NOT_FOUND", "The file is absent. Use content to create it.");
            err["path"] = json!(item.path);
            err["failed_path"] = json!(item.path);
            err["failed_index"] = json!(idx);
            return Ok(err);
        }
        let old = std::str::from_utf8(origin.as_deref().unwrap_or_default()).map_err(|e| e.to_string())?;
        let next = match match item.edit { Edit::Text(c) => edit_text(old, c), Edit::Write(c) => Ok(c) } {
            Ok(next) => next,
            Err(mut error) => {
                let artifact = file_snapshot(journal, run, &item.path, old.as_bytes())?;
                error["source"] = json!(artifact.source);
                error["path"] = json!(item.path);
                error["failed_path"] = json!(item.path);
                error["failed_index"] = json!(idx);
                error["result_ref"] = json!(artifact.result_ref);
                error["current_revision"] = json!(artifact.revision);
                if let Some(range) = error.get("candidate_range").cloned() {
                    error["read"] = json!({"result_ref": artifact.result_ref, "start_line": range["start_line"], "end_line": range["end_line"]});
                }
                return Ok(error);
            }
        };
        if next.len() > ctx.config().max_file_bytes {
            let mut err = rejected("FILE_LIMIT", "Candidate content exceeds the workspace file size limit.");
            err["path"] = json!(item.path);
            err["failed_path"] = json!(item.path);
            err["failed_index"] = json!(idx);
            return Ok(err);
        }
        let after = revision(next.as_bytes());
        if before.as_deref() == Some(after.as_str()) {
            let artifact = file_snapshot(journal, run, &item.path, old.as_bytes())?;
            let mut err = rejected("NO_OP_EDIT", "The requested change produces identical file bytes; nothing was written.");
            err["source"] = json!(artifact.source);
            err["path"] = json!(item.path);
            err["failed_path"] = json!(item.path);
            err["failed_index"] = json!(idx);
            err["current_revision"] = json!(artifact.revision);
            err["result_ref"] = json!(artifact.result_ref);
            return Ok(err);
        }
        planned.push((item.path, origin, next, before, after));
    }

    let before_workspace_revision = super::validation::save_workspace_best_effort(ctx, journal)?;
    let mut planned_files = Vec::with_capacity(planned.len());
    for (path, origin, next, before, after) in &planned {
        if let Some(bytes) = origin { journal.put(bytes)?; }
        journal.put(next.as_bytes())?;
        planned_files.push(json!({"path": path, "before": before, "after": after}));
    }
    journal.append(run, "changeset_intent", json!({
        "operation": operation, "tx_id": operation,
        "before_workspace_revision": before_workspace_revision, "files": planned_files,
    }))?;
    let mut receipts = Vec::with_capacity(planned.len());
    for (idx, (path, _, _, before, after)) in planned.into_iter().enumerate() {
        let sub_op = format!("{operation}.{}", idx + 1);
        let intent = Intent { operation: sub_op, path, before, after, tx_id: Some(operation.to_owned()) };
        journal.append(run, "edit_intent", json!(intent))?;
        let rec = commit(ctx, journal, run, &intent, false)?;
        if rec["status"] != "ok" {
            return Ok(rec);
        }
        receipts.push(rec);
    }
    let workspace_revision = super::validation::save_workspace_best_effort(ctx, journal)?;
    let receipt = json!({
        "status": "ok",
        "operation": operation,
        "tx_id": operation,
        "before_workspace_revision": before_workspace_revision,
        "workspace_revision": workspace_revision,
        "files": receipts,
    });
    journal.append(run, "changeset_receipt", receipt.clone())?;
    Ok(receipt)
}

fn pending_changeset(journal: &Journal) -> Option<(usize, Value)> {
    journal.events.iter().find_map(|event| {
        let operation = event.data["operation"].clone();
        let done = journal.events.iter().any(|other| {
            other.data["operation"] == operation
                && (other.kind == "changeset_receipt"
                    || (other.kind == "changeset_recovery" && other.data["status"] == "conflict"))
        });
        (event.kind == "changeset_intent" && !done).then(|| (event.run, event.data.clone()))
    })
}

pub(super) fn has_pending_changeset(journal: &Journal) -> bool {
    pending_changeset(journal).is_some()
}

pub(super) fn resume_changesets(ctx: &WorkspaceContext, journal: &mut Journal) -> Result<(), String> {
    loop {
        let Some((run, intent)) = pending_changeset(journal) else { return Ok(()); };
        let operation = intent["operation"].as_str().unwrap_or_default().to_owned();
        let (mut receipts, mut applied) = (Vec::new(), Vec::new());
        let mut blocked = None;
        for (index, file) in intent["files"].as_array().cloned().unwrap_or_default().into_iter().enumerate() {
            let path = file["path"].as_str().unwrap_or_default().to_owned();
            let (before, after) = (file["before"].as_str().map(str::to_owned), file["after"].as_str().unwrap_or_default().to_owned());
            let Ok((target, _)) = workspace_path(ctx, &path, ResolvePath::MissingParents) else {
                blocked = Some(path);
                break;
            };
            let current = match file_bytes(&target, ctx.config().max_file_bytes) {
                Ok(bytes) => bytes,
                Err(_) => {
                    blocked = Some(path);
                    break;
                }
            };
            let revision = current.as_deref().map(revision);
            if revision.as_deref() == Some(after.as_str()) {
                let sub_op = format!("{operation}.{}", index + 1);
                let saved = journal.events.iter().find(|event| event.kind == "edit_receipt" && event.data["operation"] == sub_op);
                receipts.push(match saved {
                    Some(saved) => saved.data.clone(),
                    None => {
                        let content = journal.get(&after)?;
                        let text = std::str::from_utf8(&content).unwrap_or_default();
                        json!({
                            "status": "ok", "outcome": "already_applied", "operation": sub_op,
                            "path": path, "source": source(&path), "revision": after, "bytes": content.len(),
                            "lines": line_offsets(text).len().saturating_sub(1), "eol": detect_eol(text),
                            "trailing_newline": content.ends_with(b"\n"),
                        })
                    }
                });
                applied.push(json!(path));
                continue;
            }
            if revision != before {
                blocked = Some(path);
                break;
            }
            let sub_op = format!("{operation}.{}", index + 1);
            let reply = match resume_edit(ctx, journal, run, &sub_op) {
                Some(reply) => reply,
                None => {
                    let intent = Intent { operation: sub_op, path: path.clone(), before, after: after.clone(), tx_id: Some(operation.clone()) };
                    journal.append(run, "edit_intent", json!(intent))?;
                    commit(ctx, journal, run, &intent, true)
                }
            };
            let receipt = reply?;
            if receipt["status"] != "ok" {
                blocked = Some(path);
                break;
            }
            receipts.push(receipt);
        }
        if let Some(path) = blocked {
            journal.append(run, "changeset_recovery", json!({
                "status": "conflict", "operation": operation, "path": path,
                "reason": "A file moved since the interrupted changeset; inspect the workspace before retrying."
            }))?;
            return Ok(());
        }
        let workspace_revision = super::validation::save_workspace_best_effort(ctx, journal)?;
        journal.append(run, "changeset_recovery", json!({
            "status": "completed", "operation": operation, "already_applied": applied,
        }))?;
        journal.append(run, "changeset_receipt", json!({
            "status": "ok", "operation": operation, "tx_id": operation,
            "before_workspace_revision": intent["before_workspace_revision"],
            "workspace_revision": workspace_revision, "files": receipts,
        }))?;
    }
}

pub(super) fn restore_file(
    ctx: &WorkspaceContext, journal: &mut Journal, run: usize, operation: &str, path: &str, before: Option<&str>, after: Option<&str>,
) -> Reply {
    let (target, name) = match workspace_path(ctx, path, ResolvePath::MissingParents) { Ok(v) => v, Err(e) => return Ok(e) };
    if name != path { return Ok(rejected("PATH_CHANGED", "The rollback path resolves to another file.")); }
    let current_hash = match fs::symlink_metadata(&target) {
        Ok(meta) if !meta.is_file() => return Ok(rejected("FILE_LIMIT", "Expected a regular file to restore.")),
        Ok(meta) => Some(super::validation::current_manifest_hash(path, &target, &meta)?),
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Ok(rejected("PATH_UNAVAILABLE", &err.to_string())),
    };
    if let Some(after) = after {
        if journal.events.iter().any(|e| e.kind == "edit_receipt" && e.data["operation"] == operation) {
            return Ok(if current_hash.as_deref() == Some(after) {
                json!({"status": "ok"})
            } else { rejected("REVISION_CONFLICT", "A restored file changed before rollback completed.") });
        }
        let next = match journal.get(after) {
            Ok(bytes) => bytes,
            Err(_) => {
                let mut err = rejected(
                    "SNAPSHOT_BLOB_MISSING",
                    &format!(
                        "Baseline content for {path} was not retained in snapshot blobs (exceeds {} MiB limit).",
                        super::validation::MAX_RETAINED_SNAPSHOT_BYTES / (1024 * 1024)
                    ),
                );
                err["path"] = json!(path);
                return Ok(err);
            }
        };
        let disposition = if current_hash.as_deref() == Some(after) {
            "observed_target_on_recovery"
        } else if current_hash.as_deref() != before {
            let mut err = rejected("REVISION_CONFLICT", "A file changed before rollback completed.");
            err["path"] = json!(path);
            err["expected_revision"] = json!(before);
            err["current_revision"] = json!(current_hash);
            return Ok(err);
        } else {
            let creating = current_hash.is_none();
            let parent = target.parent().ok_or("Missing target parent")?;
            if creating { if let Err(err) = create_parents(ctx, parent) { return Ok(err); } }
            if let Err(err) = verify_parent(parent) { return Ok(err); }
            let mut temp = tempfile::Builder::new().prefix(".sourceharness-write-").tempfile_in(parent).map_err(|e| e.to_string())?;
            temp.write_all(&next).map_err(|e| e.to_string())?;
            if !creating {
                temp.as_file().set_permissions(fs::metadata(&target).map_err(|e| e.to_string())?.permissions()).map_err(|e| e.to_string())?;
            }
            temp.as_file().sync_all().map_err(|e| e.to_string())?;
            if let Err(err) = verify_parent(parent) { return Ok(err); }
            let latest = match fs::symlink_metadata(&target) {
                Ok(meta) if meta.is_file() => Some(super::validation::current_manifest_hash(path, &target, &meta)?),
                Ok(_) => return Ok(rejected("FILE_LIMIT", "Expected a regular file to restore.")),
                Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                Err(err) => return Ok(rejected("PATH_UNAVAILABLE", &err.to_string())),
            };
            if latest.as_deref() != before {
                let mut err = rejected("REVISION_CONFLICT", "A file changed before rollback completed.");
                err["path"] = json!(path);
                err["expected_revision"] = json!(before);
                err["current_revision"] = json!(latest);
                return Ok(err);
            }
            let persisted = if creating {
                temp.persist_noclobber(&target)
            } else {
                temp.persist(&target)
            };
            if let Err(err) = persisted {
                if err.error.kind() == io::ErrorKind::AlreadyExists {
                    let mut err = rejected("REVISION_CONFLICT", "A file appeared before rollback completed.");
                    err["path"] = json!(path);
                    return Ok(err);
                }
                return Ok(rejected("WRITE_ERROR", &err.error.to_string()));
            }
            let observed = fs::symlink_metadata(&target)
                .map_err(|e| e.to_string())
                .and_then(|meta| super::validation::current_manifest_hash(path, &target, &meta))?;
            if observed != after {
                let mut err = rejected("REVISION_CONFLICT", "A restored file changed immediately after rollback write.");
                err["path"] = json!(path);
                err["expected_revision"] = json!(after);
                err["current_revision"] = json!(observed);
                return Ok(err);
            }
            "committed"
        };
        let original = before.and_then(|h| journal.get(h).ok()).unwrap_or_default();
        let mut receipt = match (std::str::from_utf8(&original), std::str::from_utf8(&next)) {
            (Ok(orig_str), Ok(next_str)) => {
                let dropped_trailing_newline = original.ends_with(b"\n") && !next.is_empty() && !next.ends_with(b"\n");
                let delta = diffy::create_patch(orig_str, next_str).to_string();
                let (preview, clipped) = truncate_utf8_bytes(&delta, 1024);
                let diff = journal.artifact(run, json!({"kind":"diff","path":path,"before":before,"after":after}), delta.as_bytes())?;
                let mut rec = json!({
                    "status": "ok", "outcome": disposition, "operation": operation, "source": source(path),
                    "before_revision": before, "revision": after, "bytes": next.len(),
                    "lines": line_offsets(next_str).len().saturating_sub(1), "eol": detect_eol(next_str),
                    "trailing_newline": next_str.ends_with('\n'), "diff": preview, "diff_complete": !clipped
                });
                if dropped_trailing_newline { rec["dropped_trailing_newline"] = json!(true); }
                if clipped { rec["diff_ref"] = json!(diff.result_ref); }
                rec
            }
            _ => json!({
                "status": "ok", "outcome": disposition, "operation": operation, "source": source(path),
                "before_revision": before, "revision": after, "bytes": next.len(),
                "binary": true, "diff": "(binary change)\n", "diff_complete": true
            }),
        };
        receipt["rollback"] = json!(true);
        journal.append(run, "edit_receipt", receipt.clone())?;
        return Ok(receipt);
    }
    if current_hash.is_none() {
        return Ok(json!({"status": "ok"}));
    }
    if before.is_some_and(|expected| current_hash.as_deref() != Some(expected)) {
        return Ok(rejected("REVISION_CONFLICT", "The created file has changed."));
    }
    if let Err(err) = verify_parent(target.parent().ok_or("Missing rollback parent")?) { return Ok(err); }
    fs::remove_file(&target).map_err(|e| e.to_string())?;
    Ok(json!({"status": "ok"}))
}

fn commit(ctx: &WorkspaceContext, journal: &mut Journal, run: usize, intent: &Intent, recovering: bool) -> Reply {
    let creating = intent.before.is_none();
    let resolve = if creating { ResolvePath::MissingParents } else { ResolvePath::MissingFile };
    let (target, path) = match workspace_path(ctx, &intent.path, resolve) { Ok(p) => p, Err(e) => return Ok(e) };
    if path != intent.path { return Ok(rejected("PATH_CHANGED", "The recorded path resolved to another file.")); }
    let before = match file_bytes(&target, ctx.config().max_file_bytes) { Ok(v) => v, Err(e) => return Ok(e) };
    let current = before.as_deref().map(revision);
    let next = journal.get(&intent.after)?;
    let disposition = if current.as_deref() == Some(&intent.after) {
        if recovering { "observed_target_on_recovery" } else { "already_current" }
    } else if current != intent.before {
        let mut result = conflict(journal, run, &path, &intent.before, before.as_deref())?;
        if recovering {
            result["planned_revision"] = json!(intent.after);
            if let Some(actual) = before.as_deref() {
                let delta = diffy::create_patch(
                    std::str::from_utf8(&next).map_err(|e| e.to_string())?,
                    std::str::from_utf8(actual).map_err(|e| e.to_string())?,
                ).to_string();
                let diff = journal.artifact(
                    run, json!({"kind":"diff","path":path,"before":intent.after,"after":current,"comparison":"planned_to_current"}), delta.as_bytes()
                )?;
                let (preview, clipped) = truncate_utf8_bytes(&delta, 800);
                result["planned_to_current"] = json!({"result_ref":diff.result_ref,"diff":preview,"complete":!clipped});
            }
        }
        return Ok(result);
    } else {
        let parent = target.parent().ok_or("Missing target parent")?;
        if creating { if let Err(err) = create_parents(ctx, parent) { return Ok(err); } }
        if let Err(err) = verify_parent(parent) { return Ok(err); }
        let mut temp = tempfile::Builder::new().prefix(".sourceharness-write-").tempfile_in(parent).map_err(|e| e.to_string())?;
        temp.write_all(&next).map_err(|e| e.to_string())?;
        if before.is_some() {
            temp.as_file().set_permissions(fs::metadata(&target).map_err(|e| e.to_string())?.permissions()).map_err(|e| e.to_string())?;
        }
        temp.as_file().sync_all().map_err(|e| e.to_string())?;
        if let Err(err) = verify_parent(parent) { return Ok(err); }
        let latest = match file_bytes(&target, ctx.config().max_file_bytes) { Ok(v) => v, Err(e) => return Ok(e) };
        if latest.as_deref().map(revision) != intent.before { return conflict(journal, run, &path, &intent.before, latest.as_deref()); }
        let persisted = if before.is_none() {
            temp.persist_noclobber(&target)
        } else {
            temp.persist(&target)
        };
        if let Err(err) = persisted {
            if err.error.kind() == io::ErrorKind::AlreadyExists {
                let now = match file_bytes(&target, ctx.config().max_file_bytes) { Ok(v) => v, Err(e) => return Ok(e) };
                return conflict(journal, run, &path, &intent.before, now.as_deref());
            }
            return Ok(rejected("WRITE_ERROR", &err.error.to_string()));
        }
        match std::env::var("SOURCE_HARNESS_TEST_INTERRUPT").as_deref() {
            Ok("after_file_replace") => std::process::exit(86),
            #[cfg(unix)] Ok("kill_after_file_replace") => unsafe { libc::raise(libc::SIGKILL); }
            #[cfg(not(unix))] Ok("kill_after_file_replace") => std::process::exit(86),
            _ => {}
        }
        let observed = match file_bytes(&target, ctx.config().max_file_bytes) { Ok(v) => v, Err(e) => return Ok(e) };
        if observed.as_deref().map(revision).as_deref() != Some(&intent.after) {
            return conflict(journal, run, &path, &Some(intent.after.clone()), observed.as_deref());
        }
        "committed"
    };
    let original = intent.before.as_deref().map(|h| journal.get(h)).transpose()?.unwrap_or_default();
    let next_str = std::str::from_utf8(&next).map_err(|e| e.to_string())?;
    let dropped_trailing_newline = original.ends_with(b"\n") && !next.is_empty() && !next.ends_with(b"\n");
    let delta = diffy::create_patch(std::str::from_utf8(&original).map_err(|e| e.to_string())?, next_str).to_string();
    let (preview, clipped) = truncate_utf8_bytes(&delta, 1024);
    let diff = journal.artifact(run, json!({"kind":"diff","path":path,"before":intent.before,"after":intent.after}), delta.as_bytes())?;
    let mut receipt = json!({
        "status": "ok", "outcome": disposition, "operation": intent.operation, "source": source(&path),
        "before_revision": intent.before, "revision": intent.after, "bytes": next.len(),
        "lines": line_offsets(next_str).len().saturating_sub(1), "eol": detect_eol(next_str),
        "trailing_newline": next_str.ends_with('\n'), "diff": preview, "diff_complete": !clipped
    });
    if dropped_trailing_newline { receipt["dropped_trailing_newline"] = json!(true); }
    if let Some(tx_id) = &intent.tx_id { receipt["tx_id"] = json!(tx_id); }
    if clipped { receipt["diff_ref"] = json!(diff.result_ref); }
    journal.append(run, "edit_receipt", receipt.clone())?;
    Ok(receipt)
}

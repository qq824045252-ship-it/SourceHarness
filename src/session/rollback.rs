use super::journal::{get_blob, Event, Journal};
use super::tools::{parse, rejected, restore_file, workspace_path, Reply, ResolvePath};
use super::validation::workspace_version;
use crate::budget::truncate_utf8_bytes;
use crate::workspace::WorkspaceContext;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

pub(super) type Manifest = BTreeMap<String, String>;

#[derive(Deserialize)]
struct Args { paths: Option<Vec<String>>, to_event: Option<usize>, dry_run: Option<bool> }

fn load_manifest(journal: &Journal, hash: &str) -> Result<Manifest, String> {
    serde_json::from_slice(&journal.get(hash)?).map_err(|err| err.to_string())
}

fn load_manifest_from(dir: &Path, hash: &str) -> Result<Manifest, String> {
    serde_json::from_slice(&get_blob(dir, hash)?).map_err(|err| err.to_string())
}

fn checkpoint(event: &Event) -> Option<&str> {
    match event.kind.as_str() {
        "user" => event.data["workspace_revision_at_start"].as_str(),
        "validation_receipt" if event.data["passed"] == true && event.data["workspace_changed_during_check"] == false => {
            event.data["workspace_revision"].as_str()
        }
        _ => None,
    }
}

fn is_state_event(kind: &str) -> bool {
    matches!(kind, "user" | "validation_receipt" | "exec_receipt" | "edit_receipt" | "changeset_receipt" | "rollback_receipt" | "handoff")
}

pub(super) fn reconstruct_manifest_at(
    events: &[Event], dir: &Path, upto_seq: usize, before_event: bool,
) -> Result<(usize, Manifest), String> {
    if upto_seq == 0 || upto_seq > events.len() {
        return Err(format!("Unknown event {upto_seq}"));
    }
    let target_ev = &events[upto_seq - 1];
    let (effective_seq, stop_exclusive) = if before_event {
        if matches!(target_ev.kind.as_str(), "edit_receipt" | "changeset_receipt") {
            if let Some(tx) = target_ev.data["tx_id"].as_str() {
                let first = events.iter()
                    .find(|e| e.run == target_ev.run && e.kind == "edit_receipt" && e.data["tx_id"].as_str() == Some(tx))
                    .map(|e| e.seq)
                    .unwrap_or(upto_seq);
                (first, first)
            } else {
                (upto_seq, upto_seq)
            }
        } else {
            (upto_seq, upto_seq)
        }
    } else {
        (upto_seq, upto_seq + 1)
    };

    let direct_hash = match target_ev.kind.as_str() {
        "user" => target_ev.data["workspace_revision_at_start"].as_str(),
        "validation_receipt" => target_ev.data["workspace_revision"].as_str(),
        "handoff" => target_ev.data["workspace_revision"].as_str(),
        "exec_receipt" => if before_event { target_ev.data["before_workspace_revision"].as_str() } else { target_ev.data["workspace_revision"].as_str() },
        "changeset_receipt" => if before_event { target_ev.data["before_workspace_revision"].as_str() } else { target_ev.data["workspace_revision"].as_str() },
        "rollback_receipt" if !before_event && target_ev.data["paths"].is_null() => target_ev.data["target"].as_str(),
        _ => None,
    }.filter(|h| !h.is_empty());
    if let Some(h) = direct_hash {
        return Ok((effective_seq, load_manifest_from(dir, h)?));
    }

    let base = events[..stop_exclusive.saturating_sub(1)].iter().rev().find_map(|e| {
        let hash = match e.kind.as_str() {
            "user" => e.data["workspace_revision_at_start"].as_str(),
            "handoff" => e.data["workspace_revision"].as_str(),
            "exec_receipt" | "changeset_receipt" | "merge_receipt" => e.data["workspace_revision"].as_str(),
            "validation_receipt" if e.data["workspace_changed_during_check"] == false => e.data["workspace_revision"].as_str(),
            _ => None,
        }.filter(|h| !h.is_empty())?;
        Some((e.seq, hash))
    }).ok_or("No recorded workspace checkpoint precedes the requested event.")?;

    let mut manifest = load_manifest_from(dir, base.1)?;
    for event in &events[base.0..stop_exclusive.saturating_sub(1)] {
        match event.kind.as_str() {
            "edit_receipt" if event.data["status"] == "ok" => {
                if let (Some(p), Some(r)) = (event.data["source"]["path"].as_str(), event.data["revision"].as_str()) {
                    manifest.insert(p.to_owned(), r.to_owned());
                }
            }
            "exec_receipt" | "changeset_receipt" | "merge_receipt" => {
                if let Some(ah) = event.data["workspace_revision"].as_str().filter(|h| !h.is_empty()) {
                    manifest = load_manifest_from(dir, ah)?;
                }
            }
            "rollback_receipt" => {
                if let Some(th) = event.data["target"].as_str().filter(|h| !h.is_empty()) {
                    let restored = load_manifest_from(dir, th)?;
                    if let Some(paths) = event.data["paths"].as_array() {
                        for p in paths.iter().filter_map(Value::as_str) {
                            match restored.get(p) {
                                Some(r) => { manifest.insert(p.to_owned(), r.clone()); }
                                None => { manifest.remove(p); }
                            }
                        }
                    } else {
                        manifest = restored;
                    }
                }
            }
            _ => {}
        }
    }
    Ok((effective_seq, manifest))
}

pub(super) fn run(ctx: &WorkspaceContext, journal: &mut Journal, run: usize, operation: &str, raw_args: &Value) -> Reply {
    let args: Args = match parse(raw_args) { Ok(a) => a, Err(e) => return Ok(e) };
    let path_filter = match args.paths {
        None => None,
        Some(list) if list.is_empty() => {
            return Ok(rejected("INVALID_ARGUMENT", "Supply one or more workspace-relative paths, or omit paths to rollback all touched files."));
        }
        Some(list) => {
            let mut set = BTreeSet::new();
            for p in list {
                match workspace_path(ctx, &p, ResolvePath::MissingParents) {
                    Ok((_, rel)) => { set.insert(rel); }
                    Err(e) => return Ok(e),
                }
            }
            Some(set)
        }
    };
    if args.dry_run != Some(true) {
        if let Some(saved) = journal.events.iter().rev().find(|e| e.kind == "rollback_receipt" && e.data["operation"] == operation) {
            return Ok(saved.data.clone());
        }
    }
    let actual = workspace_version(ctx, journal)?;
    let existing_intent = if args.dry_run == Some(true) { None }
        else { journal.events.iter().find(|e| e.kind == "rollback_intent" && e.data["operation"] == operation).map(|e| e.data.clone()) };
    let plan = if let Some(saved) = existing_intent { saved } else {
        let (entry_seq, target, original, scan_start) = match args.to_event {
            Some(seq) => {
                let Some(ev) = journal.events.iter().find(|e| e.seq == seq && is_state_event(&e.kind)) else {
                    return Ok(rejected("INVALID_ARGUMENT", "to_event must reference a user, edit_receipt, changeset_receipt, exec_receipt, validation_receipt, rollback_receipt, or handoff event in this session."));
                };
                let before_event = matches!(ev.kind.as_str(), "exec_receipt" | "edit_receipt" | "changeset_receipt");
                let (eff_seq, manifest) = reconstruct_manifest_at(&journal.events, journal.dir(), seq, before_event)?;
                let hash = journal.put(&serde_json::to_vec(&manifest).map_err(|e| e.to_string())?)?;
                let start = if before_event { eff_seq - 1 } else { eff_seq };
                (eff_seq, hash, manifest, start)
            }
            None => {
                let Some((seq, hash)) = journal.events.iter().rev().filter(|e| e.run == run).find_map(|e| checkpoint(e).map(|h| (e.seq, h.to_owned()))) else {
                    return Ok(rejected("NO_CHECKPOINT", "This run has no recorded workspace checkpoint."));
                };
                let manifest = load_manifest(journal, &hash)?;
                (seq, hash, manifest, seq)
            }
        };
        let (mut expected, mut touched) = (original.clone(), BTreeSet::new());
        for event in &journal.events[scan_start..] {
            match event.kind.as_str() {
                "edit_receipt" if event.data["status"] == "ok" => {
                    let path = event.data["source"]["path"].as_str().ok_or("Edit receipt has no path")?;
                    if path_filter.as_ref().is_none_or(|f| f.contains(path))
                        && event.data["before_revision"].as_str() != expected.get(path).map(String::as_str) { return Ok(conflict(Some(path))); }
                    expected.insert(path.to_owned(), event.data["revision"].as_str().ok_or("Edit receipt has no revision")?.to_owned());
                    touched.insert(path.to_owned());
                }
                "exec_receipt" | "merge_receipt" => {
                    let Some(ah) = event.data["workspace_revision"].as_str().filter(|h| !h.is_empty()) else { continue };
                    let after = load_manifest(journal, ah)?;
                    // A merge receipt records only the result, so there is no known-before state
                    // to compare against; take the merge as authoritative for the touched files.
                    let known_before = event.data["before_workspace_revision"].as_str()
                        .filter(|bh| !bh.is_empty() && *bh != ah)
                        .map(|bh| load_manifest(journal, bh))
                        .transpose()?;
                    let before = known_before.clone().unwrap_or_else(|| expected.clone());
                    for path in before.keys().chain(after.keys()).filter(|p| before.get(*p) != after.get(*p)).cloned().collect::<BTreeSet<_>>() {
                        if known_before.is_some() && path_filter.as_ref().is_none_or(|f| f.contains(&path))
                            && before.get(&path) != expected.get(&path) { return Ok(conflict(Some(&path))); }
                        match after.get(&path) { Some(r) => { expected.insert(path.clone(), r.clone()); } None => { expected.remove(&path); } }
                        touched.insert(path);
                    }
                }
                "user" => {
                    let Some(start) = event.data["workspace_revision_at_start"].as_str() else { continue };
                    let recorded = load_manifest(journal, start)?;
                    for path in recorded.keys().chain(expected.keys()).filter(|p| recorded.get(*p) != expected.get(*p)).cloned().collect::<BTreeSet<_>>() {
                        if path_filter.as_ref().is_none_or(|f| f.contains(&path)) { return Ok(conflict(Some(&path))); }
                    }
                    for path in recorded.keys().chain(expected.keys()).cloned().collect::<BTreeSet<_>>() {
                        if recorded.get(&path) == expected.get(&path) { continue; }
                        match recorded.get(&path) { Some(r) => { expected.insert(path.clone(), r.clone()); } None => { expected.remove(&path); } }
                        touched.insert(path);
                    }
                }
                "rollback_receipt" => {
                    let restored = load_manifest(journal, event.data["target"].as_str().ok_or("Rollback has no target")?)?;
                    if let Some(paths) = event.data["paths"].as_array() {
                        for p in paths.iter().filter_map(Value::as_str) {
                            match restored.get(p) { Some(r) => { expected.insert(p.to_owned(), r.clone()); } None => { expected.remove(p); } }
                            if expected.get(p) == original.get(p) { touched.remove(p); }
                        }
                    } else { expected = restored; touched.clear(); }
                }
                _ => {}
            }
        }
        let current = load_manifest(journal, &actual)?;
        let scoped: Vec<String> = touched.into_iter().filter(|p| path_filter.as_ref().is_none_or(|f| f.contains(p))).collect();
        for path in &scoped { if current.get(path) != expected.get(path) { return Ok(conflict(Some(path))); } }
        let paths: Vec<String> = scoped.into_iter().filter(|p| current.get(p) != original.get(p)).collect();
        if args.dry_run == Some(true) {
            let mut parts = Vec::new();
            for p in &paths {
                let (cur, tgt) = (current.get(p).and_then(|h| journal.get(h).ok()).unwrap_or_default(), original.get(p).and_then(|h| journal.get(h).ok()).unwrap_or_default());
                let patch = match (std::str::from_utf8(&cur), std::str::from_utf8(&tgt)) {
                    (Ok(a), Ok(b)) => diffy::create_patch(a, b).to_string(),
                    _ => format!("--- {p}\n+++ {p}\n(binary change)\n"),
                };
                parts.push(format!("=== {p} ===\n{patch}"));
            }
            let raw = if parts.is_empty() { "No changes to revert.".to_owned() } else { parts.join("\n") };
            let (clip, clipped) = truncate_utf8_bytes(&raw, 3072);
            let preview = if clipped { format!("{clip}\n... (truncated)") } else { raw };
            return Ok(json!({"status":"ok","dry_run":true,"checkpoint_event":entry_seq,"target":target,"paths":paths,"preview":preview}));
        }
        let plan = json!({"operation":operation,"from":actual,"target":target,"checkpoint_event":entry_seq,"paths":paths});
        journal.append(run, "rollback_intent", plan.clone())?;
        plan
    };

    let target = plan["target"].as_str().ok_or("Rollback has no checkpoint")?;
    let baseline = load_manifest(journal, target)?;
    let from = load_manifest(journal, plan["from"].as_str().ok_or("Rollback has no source")?)?;
    let current = load_manifest(journal, &actual)?;
    let plan_paths: Vec<String> = plan["paths"].as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect()).unwrap_or_default();
    for path in &plan_paths {
        let obs = current.get(path);
        if obs != from.get(path) && obs != baseline.get(path) {
            return Err(format!("Rollback paused because {path} changed. Inspect it before resuming."));
        }
    }
    let mut changed = Vec::new();
    for (index, path) in plan_paths.iter().enumerate() {
        let (before, after) = (from.get(path).map(String::as_str), baseline.get(path).map(String::as_str));
        if after == before { continue; }
        let result = restore_file(ctx, journal, run, &format!("{operation}.restore.{index}"), path, before, after)?;
        if result["status"] != "ok" { return Err(format!("Rollback paused at {path}. {}", result["reason"].as_str().unwrap_or("File changed."))); }
        changed.push(path.clone());
        if std::env::var("SOURCE_HARNESS_TEST_INTERRUPT").as_deref() == Ok("during_rollback") { std::process::exit(86); }
    }
    let final_manifest = load_manifest(journal, &workspace_version(ctx, journal)?)?;
    for path in &plan_paths {
        if final_manifest.get(path) != baseline.get(path) {
            return Err(format!("Rollback paused because {path} differs from the checkpoint. Inspect the workspace before resuming."));
        }
    }
    let recorded_from = if changed.is_empty() { target } else { plan["from"].as_str().unwrap_or(target) };
    let result = json!({"status":"ok","operation":operation,"target":target,"from":recorded_from, "checkpoint_event":plan["checkpoint_event"],"paths":changed});
    journal.append(run, "rollback_receipt", result.clone())?;
    Ok(result)
}

fn conflict(path: Option<&str>) -> Value {
    let mut result = rejected("ROLLBACK_CONFLICT", "A file changed outside this run's recorded edits. The checkpoint was left intact.");
    result["path"] = json!(path);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::WorkspaceConfig;
    use std::fs;

    #[test]
    fn dry_run_and_path_scoped_rollback_restore_only_selected_file() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "orig-a\n").unwrap();
        fs::write(dir.path().join("b.txt"), "orig-b\n").unwrap();
        let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(dir.path())).unwrap();
        let mut journal = Journal::open(&dir.path().join(".sourceharness/sessions/rb")).unwrap();
        let start_ws = super::super::validation::save_workspace(&ctx, &journal).unwrap();
        journal.append(1, "user", json!({"text": "edit both", "workspace_revision_at_start": start_ws})).unwrap();

        let e1 = super::super::compact::modify(
            &ctx, &mut journal, 1, "1.1.1", "write",
            &json!({"path": "a.txt", "content": "new-a\n"}),
        ).unwrap();
        assert_eq!(e1["status"], "ok");
        let e2 = super::super::compact::modify(
            &ctx, &mut journal, 1, "1.1.2", "write",
            &json!({"path": "b.txt", "content": "new-b\n"}),
        ).unwrap();
        assert_eq!(e2["status"], "ok");

        let preview = run(&ctx, &mut journal, 1, "1.2.1", &json!({"dry_run": true, "paths": ["a.txt"]})).unwrap();
        assert_eq!(preview["status"], "ok");
        assert_eq!(preview["dry_run"], true);
        assert_eq!(preview["paths"], json!(["a.txt"]));
        assert!(preview["preview"].as_str().unwrap().contains("-new-a"));
        assert_eq!(fs::read_to_string(dir.path().join("a.txt")).unwrap(), "new-a\n");

        let applied = run(&ctx, &mut journal, 1, "1.3.1", &json!({"paths": ["a.txt"]})).unwrap();
        assert_eq!(applied["status"], "ok");
        assert_eq!(applied["paths"], json!(["a.txt"]));
        assert_eq!(fs::read_to_string(dir.path().join("a.txt")).unwrap(), "orig-a\n");
        assert_eq!(fs::read_to_string(dir.path().join("b.txt")).unwrap(), "new-b\n");
    }
}

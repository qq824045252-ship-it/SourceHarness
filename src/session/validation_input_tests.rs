use super::*;
use crate::workspace::WorkspaceConfig;

#[test]
#[ignore = "subprocess fixture for declared external input validation"]
fn run_test_checker() {
    let rule = fs::read_to_string("rule_path.txt").expect("fixture has an external rule path");
    assert_eq!(fs::read(&rule).unwrap(), b"allow");
    if Path::new("change_rule_during_check").exists() {
        fs::write(rule, "deny").unwrap();
    }
}

#[test]
fn external_rule_content_changes_the_validation_and_its_provenance() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("workspace");
    fs::create_dir(&root).unwrap();
    let rule = temp.path().join("oracle.txt");
    fs::write(&rule, "allow").unwrap();
    fs::write(root.join("rule_path.txt"), rule.to_str().unwrap()).unwrap();

    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(&root)).unwrap();
    let mut journal = Journal::open(&root.join(".sourceharness/sessions/work")).unwrap();
    let child_test_name = format!(
        "{}::run_test_checker",
        module_path!().split_once("::").unwrap().1
    );
    let config = json!({"rule": {
        "program":std::env::current_exe().unwrap(),
        "args":["--exact",child_test_name,"--ignored"],
        "inputs":[rule],
    }});
    let commands: Commands = serde_json::from_value(config.clone()).unwrap();
    let profile = json!({"validation":commands});
    journal.append(1, "user", json!({"profile":profile})).unwrap();
    let tool_args = json!({"check":"rule"});
    let initial_inputs = commands.input_revision_profile();
    let first = run(&ctx, &mut journal, 1, "1.1.1", &commands, &tool_args).unwrap();
    assert_eq!(first["passed"], true);
    assert_eq!(first["input_revisions"][rule.to_str().unwrap()], revision(b"allow"));
    assert_eq!(first["input_revisions_stable"], true);

    fs::write(&rule, "deny").unwrap();
    assert_ne!(initial_inputs, commands.input_revision_profile());
    let second = run(&ctx, &mut journal, 2, "2.1.1", &commands, &tool_args).unwrap();
    assert_eq!(second["passed"], false);
    assert_eq!(first["workspace_revision"], second["workspace_revision"]);
    assert_eq!(first["program_revision"], second["program_revision"]);

    fs::write(&rule, "allow").unwrap();
    fs::write(root.join("change_rule_during_check"), []).unwrap();
    let changed = run(&ctx, &mut journal, 2, "2.2.1", &commands, &tool_args).unwrap();
    assert_eq!(changed["exit_code"], 0);
    assert_eq!(changed["passed"], false);
    assert_eq!(changed["input_revisions_stable"], false);
    assert_eq!(changed["input_revisions_after"][rule.to_str().unwrap()], revision(b"deny"));
}

#[test]
#[ignore = "subprocess fixture for incremental validation snapshots"]
fn run_snapshot_probe() {
    assert_eq!(std::env::var("SOURCEHARNESS_PROBE").as_deref(), Ok("on"));
    let counter = Path::new(".cache/probe-counter");
    fs::create_dir_all(".cache").unwrap();
    let next = fs::read_to_string(counter).ok().and_then(|t| t.trim().parse::<u32>().ok()).unwrap_or(0) + 1;
    fs::write(counter, next.to_string()).unwrap();
}

#[test]
fn check_env_and_snapshot_state_survive_a_rerun() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("workspace");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("a.txt"), "one").unwrap();
    fs::write(root.join(".gitignore"), ".cache/\n").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(&root)).unwrap();
    let mut journal = Journal::open(&root.join(".sourceharness/sessions/work")).unwrap();
    let child = format!("{}::run_snapshot_probe", module_path!().split_once("::").unwrap().1);
    let config = json!({"probe": {
        "program": std::env::current_exe().unwrap(),
        "args": ["--exact", child, "--ignored"],
        "env": {"SOURCEHARNESS_PROBE": "on"},
    }});
    let commands: Commands = serde_json::from_value(config.clone()).unwrap();
    journal.append(1, "user", json!({"profile": json!({"validation": commands})})).unwrap();
    let args = json!({"check": "probe"});
    assert_eq!(run(&ctx, &mut journal, 1, "1.1.1", &commands, &args).unwrap()["passed"], true);
    assert_eq!(run(&ctx, &mut journal, 2, "2.1.1", &commands, &args).unwrap()["passed"], true);
    let snapshot = root.join(".sourceharness/check-probe");
    assert_eq!(fs::read_to_string(snapshot.join(".cache/probe-counter")).unwrap(), "2");
    fs::remove_file(root.join("a.txt")).unwrap();
    assert_eq!(run(&ctx, &mut journal, 3, "3.1.1", &commands, &args).unwrap()["passed"], true);
    assert!(!snapshot.join("a.txt").exists(), "a tracked file removed from the workspace must leave the snapshot");
}

#[test]
#[ignore = "subprocess fixture for capture ignore rules"]
fn run_ignore_probe() {
    assert!(Path::new("src/keep.txt").is_file(), "tracked source must be captured");
    assert!(!Path::new("out/generated.bin").exists(), "a git-ignored directory must not enter the snapshot");
}

#[test]
fn a_reused_snapshot_drops_stray_files_and_restores_tampered_ones() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("workspace");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("a.txt"), "one").unwrap();
    fs::write(root.join(".gitignore"), ".cache/\n").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(&root)).unwrap();
    let mut journal = Journal::open(&root.join(".sourceharness/sessions/work")).unwrap();
    let child = format!("{}::run_snapshot_probe", module_path!().split_once("::").unwrap().1);
    let commands: Commands = serde_json::from_value(json!({"probe": {
        "program": std::env::current_exe().unwrap(),
        "args": ["--exact", child, "--ignored"],
        "env": {"SOURCEHARNESS_PROBE": "on"},
    }})).unwrap();
    journal.append(1, "user", json!({"profile": json!({"validation": commands})})).unwrap();
    let args = json!({"check": "probe"});
    assert_eq!(run(&ctx, &mut journal, 1, "1.1.1", &commands, &args).unwrap()["passed"], true);
    let snapshot = root.join(".sourceharness/check-probe");
    fs::write(snapshot.join("a.txt"), "dirty").unwrap();
    fs::write(snapshot.join("stray.tmp"), "leftover").unwrap();
    assert_eq!(run(&ctx, &mut journal, 2, "2.1.1", &commands, &args).unwrap()["passed"], true);
    assert_eq!(fs::read_to_string(snapshot.join("a.txt")).unwrap(), "one", "a tampered tracked file must be rewritten from the workspace");
    assert!(!snapshot.join("stray.tmp").exists(), "an undeclared leftover must not survive a rerun");
    assert_eq!(fs::read_to_string(snapshot.join(".cache/probe-counter")).unwrap(), "2", "ignored cache state still persists");
}

#[test]
fn ignored_directories_stay_out_of_the_validation_snapshot() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("workspace");
    fs::create_dir_all(root.join("src")).unwrap();
    fs::create_dir_all(root.join("out")).unwrap();
    fs::write(root.join(".gitignore"), "out/\n").unwrap();
    fs::write(root.join("src/keep.txt"), "keep").unwrap();
    fs::write(root.join("out/generated.bin"), "junk").unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(&root)).unwrap();
    let mut journal = Journal::open(&root.join(".sourceharness/sessions/work")).unwrap();
    let child = format!("{}::run_ignore_probe", module_path!().split_once("::").unwrap().1);
    let commands: Commands = serde_json::from_value(json!({"probe": {
        "program": std::env::current_exe().unwrap(),
        "args": ["--exact", child, "--ignored"],
    }})).unwrap();
    journal.append(1, "user", json!({"profile": json!({"validation": commands})})).unwrap();
    let result = run(&ctx, &mut journal, 1, "1.1.1", &commands, &json!({"check": "probe"})).unwrap();
    assert_eq!(result["passed"], true);
    assert!(!root.join(".sourceharness/check-probe/out/generated.bin").exists());
}

#[test]
fn large_binaries_are_hashed_for_change_detection_without_retaining_a_blob() {
    let root = tempfile::tempdir().unwrap();
    let big = vec![0x5Au8; MAX_RETAINED_SNAPSHOT_BYTES as usize + 1];
    fs::write(root.path().join("large.bin"), &big).unwrap();
    let ctx = WorkspaceContext::new(WorkspaceConfig::with_root(root.path())).unwrap();
    let journal = Journal::open(&root.path().join(".sourceharness/sessions/work")).unwrap();
    let manifest_ref = save_workspace(&ctx, &journal).unwrap();
    let manifest: BTreeMap<String, String> = serde_json::from_slice(&journal.get(&manifest_ref).unwrap()).unwrap();
    let hash = manifest.get("large.bin").expect("the large file is still part of the manifest");
    assert!(journal.get(hash).is_err(), "the 8 MiB+ binary must not be retained in session.db blobs");
}

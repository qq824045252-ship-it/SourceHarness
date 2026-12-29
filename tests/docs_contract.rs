use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

fn repo() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn read(rel: &str) -> String {
    fs::read_to_string(repo().join(rel)).unwrap_or_else(|error| panic!("read {rel}: {error}"))
}

fn package_version(manifest: &str) -> String {
    read(manifest)
        .lines()
        .find_map(|line| {
            line.trim()
                .strip_prefix("version = ")
                .map(|value| value.trim().trim_matches('"').to_owned())
        })
        .unwrap_or_else(|| panic!("{manifest} has no package version"))
}

fn changelog_version() -> String {
    read("CHANGELOG.md")
        .lines()
        .find_map(|line| {
            line.strip_prefix("## v")
                .and_then(|rest| rest.split_whitespace().next())
                .map(str::to_owned)
        })
        .expect("CHANGELOG.md has no `## vX.Y.Z` heading")
}

/// Keep the model-visible limit table honest with the kernel defaults. The
/// numeric source of truth stays in Rust; the docs promise the same numbers.
#[test]
fn documented_limits_match_the_kernel_contract() {
    let readme = read("README.md");
    let limits = read("docs/config-limits.md");
    let architecture = read("docs/architecture.html");

    for needle in ["192 KiB browse pages", "188 KiB", "192 KiB", "32 live files", "256 KiB", "1 MiB", "4 MiB", "10 MiB"] {
        assert!(readme.contains(needle), "README.md is missing `{needle}`");
    }
    for needle in ["192 KiB", "188 KiB", "256 KiB", "262144", "1048576", "单文件 192 KiB"] {
        assert!(limits.contains(needle), "docs/config-limits.md is missing `{needle}`");
    }
    assert!(architecture.contains("批量最多 32 文件"), "architecture read contract drifted");
    assert!(architecture.contains("MAX_SEED_BYTES = 192 KiB"), "architecture seed contract drifted");

    assert_eq!(source_harness::budget::MAX_RESPONSE_BYTES, 262_144);
    let defaults = source_harness::config::RuntimeLimits::default();
    assert_eq!(defaults.exec_default_timeout_seconds, 300);
    assert_eq!(defaults.exec_max_timeout_seconds, 1800);
    assert_eq!(defaults.exec_stream_limit_bytes, 4 * 1024 * 1024);
    assert_eq!(defaults.max_file_bytes, 32 * 1024 * 1024);
    assert_eq!(defaults.max_list_entries, 100_000);
    assert_eq!(defaults.handoff_soft_pct, 70);
    assert_eq!(defaults.handoff_hard_pct, 85);
    assert_eq!(defaults.loop_guard_threshold, 10);

    for needle in ["300", "1800", "4194304（4 MiB）", "33554432（32 MiB）"] {
        assert!(limits.contains(needle), "default `{needle}` is not documented");
    }
}

/// A release tag must not disagree with the binaries or the changelog. This
/// catches the exact drift that forced v2.7.0's tag to be moved.
#[test]
fn release_version_is_consistent() {
    let root = package_version("Cargo.toml");
    let tui = package_version("tui/Cargo.toml");
    let changelog = changelog_version();
    assert_eq!(root, tui, "root and TUI package versions differ");
    assert_eq!(root, changelog, "Cargo.toml and CHANGELOG.md versions differ");
    assert!(read("docs/config-limits.md").contains(&format!("source_harness {root}")));

    let lock = read("Cargo.lock").replace("\r\n", "\n");
    for package in ["source_harness", "source_harness-tui"] {
        let needle = format!("name = \"{package}\"\nversion = \"{root}\"");
        assert!(lock.contains(&needle), "Cargo.lock is stale for {package}");
    }
}

/// A module split must update the docs in the same change. Any `src/...` or
/// `tui/src/...` path named in the three contract documents must exist.
#[test]
fn documented_source_paths_exist() {
    let mut text = read("README.md");
    text.push_str(&read("docs/config-limits.md"));
    text.push_str(&read("docs/architecture.html"));

    let mut checked = BTreeSet::new();
    for token in text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '`' | '"' | '\'' | '(' | ')' | '<' | '>' | ',' | ';' | '|'
                    | '（' | '）' | '，' | '。' | '、'
            )
    }) {
        let token = token.trim_end_matches(['.', ':']);
        let raw = token.split(':').next().unwrap();
        let is_dir = raw.ends_with('/');
        let path = raw.trim_end_matches('/');
        if path.is_empty() || !(path.starts_with("src/") || path.starts_with("tui/src/")) {
            continue;
        }
        let is_source = path.ends_with(".rs") || path.ends_with(".md") || path.ends_with(".json");
        if !is_dir && !is_source {
            continue;
        }
        if checked.insert(path.to_owned()) {
            let target = repo().join(path);
            let exists = if is_dir { target.is_dir() } else { target.exists() };
            assert!(exists, "documented path is gone: {path}");
        }
    }
    assert!(checked.len() >= 10, "only found {} documented source paths", checked.len());
}

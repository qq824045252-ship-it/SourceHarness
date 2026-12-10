use std::collections::BTreeSet;
use std::fs;
use std::path::Path;

fn repo() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn read(rel: &str) -> String {
    fs::read_to_string(repo().join(rel)).unwrap_or_else(|error| panic!("read {rel}: {error}"))
}

/// Keep the model-visible limit table honest with the kernel defaults. The
/// numeric source of truth stays in Rust; the docs promise the same numbers.
#[test]
fn documented_limits_match_the_kernel_contract() {
    let readme = read("README.md");
    let limits = read("docs/config-limits.md");
    let architecture = read("docs/architecture.html");

    for needle in ["16 KiB browse pages", "48 KiB", "32 live files", "128 KiB", "1 MiB", "4 MiB"] {
        assert!(readme.contains(needle), "README.md is missing `{needle}`");
    }
    for needle in ["16 KiB", "48 KiB", "32 KiB", "131072", "1048576", "64 KiB"] {
        assert!(limits.contains(needle), "docs/config-limits.md is missing `{needle}`");
    }
    assert!(architecture.contains("批量最多 32 文件"), "architecture read contract drifted");
    assert!(architecture.contains("MAX_SEED_BYTES = 64 KiB"), "architecture seed contract drifted");

    assert_eq!(source_harness::budget::MAX_RESPONSE_BYTES, 131_072);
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
        if !(token.starts_with("src/") || token.starts_with("tui/src/")) {
            continue;
        }
        let path = token.split(':').next().unwrap().trim_end_matches('/');
        let is_source = path.ends_with(".rs") || path.ends_with(".md") || path.ends_with(".json");
        if !is_source {
            continue;
        }
        if checked.insert(path.to_owned()) {
            assert!(repo().join(path).exists(), "documented path is gone: {path}");
        }
    }
    assert!(checked.len() >= 10, "only found {} documented source paths", checked.len());
}

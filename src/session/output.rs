//! Lossless L1 output normalization and L2 tool-aware preview distillation.
//!
//! Shared by `exec` and `validate`:
//! - L0 (raw bytes) stays untouched in `journal` stream blobs for forensics.
//! - L1 (`clean_stream`) decodes UTF-8 (or Windows `CP_ACP` fallback), strips ANSI
//!   escape sequences, and collapses `\r` progress overwrites without dropping lines.
//! - L2 (`build_preview`) leaves short outputs verbatim (`<= 32768B`) and, on failure
//!   overflow, extracts verbatim high-signal error/traceback/summary lines for
//!   common developer tools (`cargo`, `pytest`, `python`, `node`/`tsc`/`npm`) with
//!   automatic fallback to tail-heavy truncation (`max=32768, head=6144`).

use crate::budget::{truncate_head_tail_utf8, truncate_utf8_bytes};
use std::path::Path;

pub(super) const DEFAULT_PREVIEW_BUDGET: usize = 32_768;
const SUCCESS_HEAD_BYTES: usize = 12_288;
const FAILURE_HEAD_BYTES: usize = 6_144;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolFamily {
    Cargo,
    Pytest,
    Python,
    NodeJs,
    Generic,
}

fn normalize_tool_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw);
    let lower = base.to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat", ".com", ".ps1"] {
        if let Some(stripped) = lower.strip_suffix(ext) {
            return stripped.to_owned();
        }
    }
    lower
}

fn classify_pair(prog: &str, arg1: Option<&str>, arg2: Option<&str>) -> ToolFamily {
    let name = normalize_tool_name(prog);
    match name.as_str() {
        "cargo" => ToolFamily::Cargo,
        "pytest" | "py.test" => ToolFamily::Pytest,
        "python" | "python3" | "py" => {
            if arg1 == Some("-m") && arg2.is_some_and(|a| normalize_tool_name(a) == "pytest") {
                ToolFamily::Pytest
            } else {
                ToolFamily::Python
            }
        }
        "npm" | "npx" | "pnpm" | "yarn" | "node" | "tsc" | "eslint" | "vitest" | "jest" | "bun"
        | "tsx" => ToolFamily::NodeJs,
        _ => ToolFamily::Generic,
    }
}

pub(super) fn detect_tool_from_argv(argv: &[String]) -> ToolFamily {
    let Some(first) = argv.first() else {
        return ToolFamily::Generic;
    };
    classify_pair(
        first,
        argv.get(1).map(String::as_str),
        argv.get(2).map(String::as_str),
    )
}

pub(super) fn detect_tool_from_program(program: &Path, args: &[String]) -> ToolFamily {
    let prog = program.to_string_lossy();
    classify_pair(
        &prog,
        args.first().map(String::as_str),
        args.get(1).map(String::as_str),
    )
}

pub(super) fn detect_tool_from_command(command: &str) -> ToolFamily {
    // Inspect command segments using the shared quote-aware shell splitter so
    // quoted separators (e.g. `echo "a; cargo"`) never spoof a tool family.
    let mut best = ToolFamily::Generic;
    for segment in super::exec::split_shell_segments(command) {
        let mut tokens = segment
            .split_ascii_whitespace()
            .skip_while(|t| {
                t.contains('=')
                    && !t.starts_with('=')
                    && !t.starts_with('-')
                    && !t.starts_with('"')
                    && !t.starts_with('\'')
            });
        if let Some(first) = tokens.next() {
            let clean_first = first.trim_matches(['"', '\'']);
            let arg1 = tokens.next().map(|s| s.trim_matches(['"', '\'']));
            let arg2 = tokens.next().map(|s| s.trim_matches(['"', '\'']));
            let fam = classify_pair(clean_first, arg1, arg2);
            if fam != ToolFamily::Generic {
                best = fam;
            }
        }
    }
    best
}

#[cfg(windows)]
fn decode_windows_acp(bytes: &[u8]) -> Option<String> {
    const CP_ACP: u32 = 0;
    #[link(name = "kernel32")]
    extern "system" {
        fn MultiByteToWideChar(
            code_page: u32,
            dw_flags: u32,
            lp_multi_byte_str: *const u8,
            cb_multi_byte: i32,
            lp_wide_char_str: *mut u16,
            cch_wide_char: i32,
        ) -> i32;
    }
    let len = i32::try_from(bytes.len()).ok()?;
    if len == 0 {
        return Some(String::new());
    }
    let needed = unsafe {
        MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0)
    };
    if needed <= 0 {
        return None;
    }
    let mut wide = vec![0u16; needed as usize];
    let written = unsafe {
        MultiByteToWideChar(CP_ACP, 0, bytes.as_ptr(), len, wide.as_mut_ptr(), needed)
    };
    if written <= 0 {
        return None;
    }
    wide.truncate(written as usize);
    Some(String::from_utf16_lossy(&wide))
}

fn decode_bytes(bytes: &[u8]) -> String {
    if let Ok(utf8) = std::str::from_utf8(bytes) {
        return utf8.to_owned();
    }
    #[cfg(windows)]
    if let Some(decoded) = decode_windows_acp(bytes) {
        return decoded;
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn strip_ansi(input: &str) -> String {
    if !input.contains('\x1b') {
        return input.to_owned();
    }
    let bytes = input.as_bytes();
    let n = bytes.len();
    let mut out = Vec::with_capacity(n);
    let mut i = 0;
    while i < n {
        if bytes[i] == 0x1b {
            if i + 1 >= n {
                break;
            }
            match bytes[i + 1] {
                b'[' => {
                    // CSI sequence: ESC [ ... final byte in 0x40..=0x7e
                    i += 2;
                    while i < n && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < n {
                        i += 1;
                    }
                }
                b']' => {
                    // OSC sequence: ESC ] ... BEL or ST (ESC \)
                    i += 2;
                    while i < n {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < n && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                _ => {
                    // Two-byte escape sequence
                    i += 2;
                }
            }
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())
}

fn collapse_cr_and_normalize(input: &str) -> String {
    if !input.contains('\r') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    for raw_line in input.split_inclusive('\n') {
        let (body, has_nl) = match raw_line.strip_suffix('\n') {
            Some(b) => (b, true),
            None => (raw_line, false),
        };
        let body = body.strip_suffix('\r').unwrap_or(body);
        if body.contains('\r') {
            let final_state = body
                .rsplit('\r')
                .find(|seg| !seg.trim().is_empty())
                .unwrap_or("");
            out.push_str(final_state);
        } else {
            out.push_str(body);
        }
        if has_nl {
            out.push('\n');
        }
    }
    out
}

/// L1 lossless normalization: UTF-8 / Windows ACP decode -> ANSI strip -> `\r` progress collapse.
pub(super) fn clean_stream(bytes: &[u8]) -> String {
    let decoded = decode_bytes(bytes);
    let no_ansi = strip_ansi(&decoded);
    collapse_cr_and_normalize(&no_ansi)
}

/// Combines cleaned stdout and stderr into a single L1 artifact string.
pub(super) fn merge_clean_streams(stdout: &[u8], stderr: &[u8], label_stderr: bool) -> String {
    let mut text = clean_stream(stdout);
    if !stderr.is_empty() {
        let err = clean_stream(stderr);
        if !err.is_empty() {
            if label_stderr {
                if !text.is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str("stderr:\n");
            }
            text.push_str(&err);
        }
    }
    text
}

/// L2 preview builder: returns `(preview, clipped)`.
/// Short outputs (`<= DEFAULT_PREVIEW_BUDGET`) are returned verbatim without modification.
pub(super) fn build_preview(
    clean: &str,
    exit_code: Option<i32>,
    timed_out: bool,
    family: ToolFamily,
) -> (String, bool) {
    if clean.len() <= DEFAULT_PREVIEW_BUDGET {
        return (clean.to_owned(), false);
    }
    if exit_code == Some(0) && !timed_out {
        return truncate_head_tail_utf8(clean, DEFAULT_PREVIEW_BUDGET, SUCCESS_HEAD_BYTES);
    }

    let distilled = match family {
        ToolFamily::Cargo => distill_cargo_failure(clean, DEFAULT_PREVIEW_BUDGET),
        ToolFamily::Pytest => distill_pytest_failure(clean, DEFAULT_PREVIEW_BUDGET),
        ToolFamily::Python => distill_python_failure(clean, DEFAULT_PREVIEW_BUDGET),
        ToolFamily::NodeJs => distill_nodejs_failure(clean, DEFAULT_PREVIEW_BUDGET),
        ToolFamily::Generic => None,
    };

    if let Some(preview) = distilled {
        let (bounded, _) = truncate_utf8_bytes(&preview, DEFAULT_PREVIEW_BUDGET);
        return (bounded.to_owned(), true);
    }
    truncate_head_tail_utf8(clean, DEFAULT_PREVIEW_BUDGET, FAILURE_HEAD_BYTES)
}

fn render_selected_lines(lines: &[&str], selected: &[bool], budget: usize) -> Option<String> {
    if !selected.iter().any(|&b| b) {
        return None;
    }
    let mut out = String::new();
    let mut i = 0;
    let mut omitted = 0usize;
    while i < lines.len() {
        if !selected[i] {
            omitted += 1;
            i += 1;
            continue;
        }
        if omitted > 0 {
            let marker = format!("[... {omitted} lines omitted ...]\n");
            if out.len() + marker.len() > budget {
                break;
            }
            out.push_str(&marker);
            omitted = 0;
        }
        let line = lines[i];
        let needed = line.len() + 1;
        if out.len() + needed > budget {
            let avail = budget.saturating_sub(out.len());
            if avail > 16 {
                let (part, _) = truncate_utf8_bytes(line, avail);
                out.push_str(part);
            }
            break;
        }
        out.push_str(line);
        out.push('\n');
        i += 1;
    }
    if omitted > 0 && out.len() + 36 <= budget {
        out.push_str(&format!("[... {omitted} lines omitted ...]"));
    }
    let trimmed = out.trim_end_matches('\n').to_owned();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn mark_range(selected: &mut [bool], start: usize, end_exclusive: usize) {
    let end = end_exclusive.min(selected.len());
    for slot in &mut selected[start.min(end)..end] {
        *slot = true;
    }
}

fn distill_cargo_failure(text: &str, budget: usize) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut selected = vec![false; lines.len()];
    let mut hits = 0usize;

    for (idx, line) in lines.iter().enumerate() {
        let t = line.trim_start();
        let is_err = t.starts_with("error[")
            || t.starts_with("error:")
            || (t.starts_with("thread '") && t.contains("panicked at"))
            || t == "failures:"
            || t.starts_with("test result: FAILED");
        if is_err {
            hits += 1;
            let ctx = if t.starts_with("test result:") { 2 } else { 7 };
            mark_range(&mut selected, idx, idx + ctx);
        }
    }
    if hits == 0 {
        return None;
    }
    // Always preserve the last 6 lines for final summary.
    let tail_start = lines.len().saturating_sub(6);
    mark_range(&mut selected, tail_start, lines.len());
    render_selected_lines(&lines, &selected, budget)
}

fn distill_pytest_failure(text: &str, budget: usize) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut selected = vec![false; lines.len()];
    let mut hits = 0usize;

    // 1. Short test summary info + FAILED lines + final summary line
    if let Some(summary_idx) = lines
        .iter()
        .position(|l| l.contains("short test summary info"))
    {
        hits += 1;
        mark_range(&mut selected, summary_idx, (summary_idx + 120).min(lines.len()));
    }
    for (idx, line) in lines.iter().enumerate() {
        let t = line.trim_start();
        if t.starts_with("FAILED ") || t.starts_with("ERROR ") {
            hits += 1;
            mark_range(&mut selected, idx, idx + 1);
        }
    }
    // 2. First few assertion/failure detail blocks under FAILURES
    if let Some(fail_idx) = lines.iter().position(|l| l.contains("=== FAILURES ===")) {
        hits += 1;
        let mut block_lines = 0usize;
        for (idx, line) in lines.iter().enumerate().skip(fail_idx) {
            if line.contains("short test summary info") {
                break;
            }
            let t = line.trim_start();
            if t.starts_with("___") || t.starts_with("E   ") || t.starts_with(">   ") || t.contains("AssertionError") {
                mark_range(&mut selected, idx, idx + 2);
                block_lines += 2;
                if block_lines >= 120 {
                    break;
                }
            }
        }
    }
    if hits == 0 {
        return None;
    }
    let tail_start = lines.len().saturating_sub(4);
    mark_range(&mut selected, tail_start, lines.len());
    render_selected_lines(&lines, &selected, budget)
}

fn distill_python_failure(text: &str, budget: usize) -> Option<String> {
    let tb_pos = text.rfind("Traceback (most recent call last):")?;
    let tail = &text[tb_pos..];
    if tail.len() >= budget.saturating_sub(64) {
        let (part, _) = truncate_utf8_bytes(tail, budget);
        return Some(part.to_owned());
    }
    let head_budget = budget.saturating_sub(tail.len() + 48).min(4096);
    if head_budget >= 64 && tb_pos > 0 {
        let (head, _) = truncate_utf8_bytes(&text[..tb_pos], head_budget);
        return Some(format!("{}\n[... output omitted ...]\n{}", head.trim_end(), tail));
    }
    Some(tail.to_owned())
}

fn distill_nodejs_failure(text: &str, budget: usize) -> Option<String> {
    let lines: Vec<&str> = text.lines().collect();
    let mut selected = vec![false; lines.len()];
    let mut hits = 0usize;

    for (idx, line) in lines.iter().enumerate() {
        let t = line.trim_start();
        let is_err = t.contains("error TS")
            || t.starts_with("FAIL ")
            || t.starts_with("npm ERR!")
            || t.starts_with("npm error")
            || t.starts_with("SyntaxError:")
            || t.starts_with("TypeError:")
            || t.starts_with("ReferenceError:")
            || t.starts_with("AssertionError")
            || t.contains("ERR_")
            || t.starts_with('✖')
            || t.starts_with('×');
        if is_err {
            hits += 1;
            mark_range(&mut selected, idx, idx + 4);
        }
    }
    if hits == 0 {
        return None;
    }
    let tail_start = lines.len().saturating_sub(10);
    mark_range(&mut selected, tail_start, lines.len());
    render_selected_lines(&lines, &selected, budget)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_ansi_and_collapses_carriage_return_progress() {
        let raw = b"\x1b[32mDownloading 10%\rDownloading 50%\rDownloading 100%\x1b[0m\r\nDone!\n";
        let cleaned = clean_stream(raw);
        assert_eq!(cleaned, "Downloading 100%\nDone!\n");
    }

    #[test]
    fn short_output_is_returned_verbatim() {
        let text = "error[E0432]: unresolved import\n";
        let (preview, clipped) = build_preview(text, Some(1), false, ToolFamily::Cargo);
        assert!(!clipped);
        assert_eq!(preview, text);
    }

    #[test]
    fn cargo_failure_distills_errors_past_compiling_noise() {
        let mut log = String::new();
        for i in 0..900 {
            log.push_str(&format!("   Compiling dep_{i} v0.1.0 (https://example.com/dep_{i})\n"));
        }
        log.push_str("error[E0432]: unresolved import `serde`\n");
        log.push_str(" --> src/main.rs:3:5\n");
        log.push_str("  |\n");
        log.push_str("3 | use serde::Deserialize;\n");
        log.push_str("  |     ^^^^^ no `serde` in the root\n");
        for i in 0..40 {
            log.push_str(&format!("warning: unused helper_{i}\n"));
        }
        log.push_str("error: could not compile `demo` due to 1 previous error\n");

        let (preview, clipped) = build_preview(&log, Some(101), false, ToolFamily::Cargo);
        assert!(clipped);
        assert!(preview.len() <= DEFAULT_PREVIEW_BUDGET);
        assert!(preview.contains("error[E0432]: unresolved import `serde`"));
        assert!(preview.contains("src/main.rs:3:5"));
        assert!(preview.contains("could not compile `demo`"));
    }

    #[test]
    fn pytest_failure_surfaces_summary_and_assertion() {
        let mut log = String::new();
        for i in 0..900 {
            log.push_str(&format!("tests/test_ok_{i}.py::test_pass PASSED\n"));
        }
        log.push_str("=== FAILURES ===\n");
        log.push_str("___ test_math ___\n");
        log.push_str(">   assert 1 + 1 == 3\n");
        log.push_str("E   assert 2 == 3\n");
        for i in 0..60 {
            log.push_str(&format!("captured stdout noise line {i}\n"));
        }
        log.push_str("=== short test summary info ===\n");
        log.push_str("FAILED tests/test_math.py::test_math - assert 2 == 3\n");
        log.push_str("=== 1 failed, 80 passed in 1.23s ===\n");

        let (preview, clipped) = build_preview(&log, Some(1), false, ToolFamily::Pytest);
        assert!(clipped);
        assert!(preview.contains("FAILED tests/test_math.py::test_math"));
        assert!(preview.contains("E   assert 2 == 3"));
    }

    #[test]
    fn python_failure_keeps_last_traceback() {
        let mut log = String::new();
        for i in 0..750 {
            log.push_str(&format!("processing batch item {i} with long payload padding...\n"));
        }
        log.push_str("Traceback (most recent call last):\n");
        log.push_str("  File \"app.py\", line 42, in main\n");
        log.push_str("    raise ValueError('bad input')\n");
        log.push_str("ValueError: bad input\n");

        let (preview, clipped) = build_preview(&log, Some(1), false, ToolFamily::Python);
        assert!(clipped);
        assert!(preview.contains("Traceback (most recent call last):"));
        assert!(preview.contains("ValueError: bad input"));
    }

    #[test]
    fn detects_tool_families_from_argv_and_command() {
        assert_eq!(
            detect_tool_from_argv(&["python.exe".into(), "-m".into(), "pytest".into()]),
            ToolFamily::Pytest
        );
        assert_eq!(
            detect_tool_from_command("cd sub && FOO=1 cargo clippy -- -D warnings"),
            ToolFamily::Cargo
        );
        assert_eq!(
            detect_tool_from_command("npm run build 2>&1"),
            ToolFamily::NodeJs
        );
    }
}

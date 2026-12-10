#!/usr/bin/env python3
"""Enforce structural engineering invariants across the repository.

Replaces prose-only rules with executable checks run both locally and in CI:
  - Cross-platform native execution: no OS-specific sandboxes (bwrap, seccomp,
    openat2, setrlimit/RLIMIT_*, landlock).
  - Single active architecture: no dual profiles or speculative mode flags
    (history_mode, receipt_mode, stale_projection, edit_mode, classic_mode).
  - Permissive model-facing inputs: no `#[serde(deny_unknown_fields)]` in
    model-facing tool modules.
  - One process, no resident daemon: no loopback TCP listeners/streams,
    `server.json`, `EventHub`, `ReplayRing`, or tray/daemon/server/host crates.

    python -B scripts/check_repo_invariants.py [--root <dir>]
"""

import argparse
import re
import sys
from pathlib import Path

TEST_MARKER = "#[cfg(test)]"

SANDBOX_RE = re.compile(
    r"\b(?:bwrap|bubblewrap|seccomp|openat2|setrlimit|RLIMIT_[A-Z0-9_]+|"
    r"SECCOMP_MODE_[A-Z0-9_]+|PR_SET_SECCOMP|landlock)\b"
)
SANDBOX_CRATE_RE = re.compile(r"^\s*(?:rlimit|seccomp|libseccomp|landlock)\s*=")
DUAL_ARCH_RE = re.compile(
    r"\b(?:history_mode|receipt_mode|stale_projection|edit_mode|"
    r"classic_mode|Profile::Classic)\b"
)
DENY_UNKNOWN_RE = re.compile(r"\bdeny_unknown_fields\b")
DAEMON_RE = re.compile(
    r"\b(?:TcpListener|TcpStream|EventHub|ReplayRing|serve_daemon)\b|"
    r"server\.json|source_harness-tray"
)
BANNED_CRATES = ("tray", "daemon", "server", "host")

MODEL_FACING_TOOL_FILES = (
    "src/session/compact.rs",
    "src/session/exec.rs",
    "src/session/tools.rs",
    "src/session/rollback.rs",
    "src/skills.rs",
    "src/mcp.rs",
)


def strip_line_comment(line: str) -> str:
    """Remove trailing `//` comment while preserving `://` inside URLs."""
    idx = 0
    while True:
        pos = line.find("//", idx)
        if pos == -1:
            return line
        if pos > 0 and line[pos - 1] == ":":
            idx = pos + 2
            continue
        return line[:pos]


def iter_shipping_rust_lines(path: Path):
    """Yield `(1-based lineno, stripped_code)` skipping `#[cfg(test)]` items."""
    lines = path.read_text(encoding="utf-8").splitlines()
    i = 0
    while i < len(lines):
        if lines[i].strip().startswith(TEST_MARKER):
            i += 1
            while i < len(lines) and (lines[i].strip().startswith("#[") or not lines[i].strip()):
                i += 1
            if i >= len(lines):
                break
            if lines[i].rstrip().endswith("{"):
                depth = 0
                while i < len(lines):
                    depth += lines[i].count("{") - lines[i].count("}")
                    i += 1
                    if depth <= 0:
                        break
            else:
                i += 1
            continue
        yield i + 1, strip_line_comment(lines[i])
        i += 1


def iter_source_rs_files(root: Path):
    for base in ("src", "tui"):
        folder = root / base
        if not folder.is_dir():
            continue
        for path in sorted(folder.rglob("*.rs")):
            yield path


def check_repo(root: Path) -> list[str]:
    violations: list[str] = []

    for path in iter_source_rs_files(root):
        rel = path.relative_to(root).as_posix()
        is_tool_file = rel in MODEL_FACING_TOOL_FILES
        for lineno, code in iter_shipping_rust_lines(path):
            if SANDBOX_RE.search(code):
                violations.append(
                    f"[no-os-sandbox] {rel}:{lineno}: banned OS-specific sandbox construct: {code.strip()}"
                )
            if DUAL_ARCH_RE.search(code):
                violations.append(
                    f"[single-arch] {rel}:{lineno}: banned dual-profile or speculative mode flag: {code.strip()}"
                )
            if DAEMON_RE.search(code):
                violations.append(
                    f"[no-daemon] {rel}:{lineno}: banned daemon/socket/tray construct: {code.strip()}"
                )
            if is_tool_file and DENY_UNKNOWN_RE.search(code):
                violations.append(
                    f"[permissive-input] {rel}:{lineno}: model-facing tool args must not use deny_unknown_fields"
                )

    for manifest_rel in ("Cargo.toml", "tui/Cargo.toml"):
        manifest = root / manifest_rel
        if not manifest.is_file():
            continue
        for lineno, raw in enumerate(manifest.read_text(encoding="utf-8").splitlines(), 1):
            code = raw.split("#", 1)[0]
            if SANDBOX_CRATE_RE.search(code):
                violations.append(
                    f"[no-os-sandbox] {manifest_rel}:{lineno}: banned OS sandbox dependency: {code.strip()}"
                )
            if DAEMON_RE.search(code):
                violations.append(
                    f"[no-daemon] {manifest_rel}:{lineno}: banned daemon/tray manifest entry: {code.strip()}"
                )
            if manifest_rel == "Cargo.toml":
                for banned in BANNED_CRATES:
                    if re.search(rf'"{banned}"', code):
                        violations.append(
                            f"[no-daemon] {manifest_rel}:{lineno}: banned workspace member '{banned}'"
                        )

    for banned in BANNED_CRATES:
        if (root / banned).is_dir():
            violations.append(f"[no-daemon] {banned}/: banned daemon/tray crate directory")

    return violations


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--root", type=Path, default=Path(__file__).resolve().parent.parent)
    args = ap.parse_args()

    violations = check_repo(args.root.resolve())
    if violations:
        print("repo invariants failed:")
        for item in violations:
            print(f"  {item}")
        return 1
    print("repo invariants: ok")
    return 0


if __name__ == "__main__":
    sys.exit(main())

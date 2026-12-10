#!/usr/bin/env python3
"""Enforce the kernel size budget (<3,800 non-test lines of Rust).

The budget covers the model-facing tool kernel and its primitives only. Test
modules and everything outside this list are not counted, so a large but
cohesive peripheral module (`handoff.rs`, `serve.rs`, `mini_shell.rs`, the TUI)
is never forced to split just to satisfy a number.

    python -B scripts/check_kernel_budget.py [--budget 3800] [--verbose]
"""

import argparse
import sys
from pathlib import Path

# Model-facing tool kernel + the primitives it is built from.
# Peripheral presentation/telemetry modules (`serve.rs`, `events_out.rs`,
# `handoff.rs`, `manage.rs`, `mini_shell.rs`) stay outside this list.
KERNEL = [
    "src/lib.rs",
    "src/budget.rs",
    "src/workspace/mod.rs",
    "src/transport/mod.rs",
    "src/session/tools.rs",
    "src/session/compact.rs",
    "src/session/journal.rs",
    "src/session/output.rs",
    "src/session/inbox.rs",
    "src/session/ignore.rs",
    "src/session/rollback.rs",
    "src/session/guard.rs",
]

# SSE wire framing is transport plumbing, not model-facing tool surface; its
# partial-stream handling stays next to the parser instead of inflating the
# kernel ratchet. The request/retry contract is still counted in transport/mod.rs.

BUDGET = 3800
TEST_MARKER = "#[cfg(test)]"


def non_test_lines(path):
    """Shipping lines only: skip every `#[cfg(test)]`-introduced item.

    `#[cfg(test)]` is not always an inline module at end of file: `tools.rs`
    declares `#[path = "write_tests.rs"] mod write_tests;` in the middle of real
    code. So this tracks the item that follows each `#[cfg(test)]` attribute —
    a one-line `mod x;` declaration, or an inline braced block — instead of
    truncating at the first marker.
    """
    try:
        lines = path.read_text(encoding="utf-8").splitlines()
    except FileNotFoundError:
        return None

    count = 0
    i = 0
    while i < len(lines):
        if lines[i].strip().startswith(TEST_MARKER):
            # Skip the attribute itself plus any further attributes on the item.
            i += 1
            while i < len(lines) and (lines[i].strip().startswith("#[") or not lines[i].strip()):
                i += 1
            if i >= len(lines):
                break
            if lines[i].rstrip().endswith("{"):
                # Inline test module: consume to its matching closing brace.
                depth = 0
                while i < len(lines):
                    depth += lines[i].count("{") - lines[i].count("}")
                    i += 1
                    if depth <= 0:
                        break
            else:
                i += 1  # `mod name;` one-liner pointing at an external test file.
            continue
        count += 1
        i += 1
    return count


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--budget", type=int, default=BUDGET)
    ap.add_argument("--verbose", action="store_true")
    args = ap.parse_args()

    root = Path(__file__).resolve().parent.parent
    rows, missing = [], []
    for rel in KERNEL:
        n = non_test_lines(root / rel)
        if n is None:
            missing.append(rel)
        else:
            rows.append((n, rel))

    if missing:
        print("kernel budget: listed files are missing from the tree:")
        for rel in missing:
            print(f"  {rel}")
        print("Update KERNEL in this script when the kernel layout changes.")
        return 2

    total = sum(n for n, _ in rows)
    if args.verbose:
        for n, rel in sorted(rows, reverse=True):
            print(f"{n:6d}  {rel}")
        print(f"{total:6d}  TOTAL")

    status = "ok" if total <= args.budget else "OVER"
    print(f"kernel {total} / {args.budget} non-test lines ({status})")
    if total > args.budget:
        print("Shrink the kernel, or move a module out of the list above if it is")
        print("genuinely peripheral. Do not raise the budget for sprawl.")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())

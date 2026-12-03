# SourceHarness Engineering Rules

1. Cross-platform first: every tool and test must run natively on Windows, Linux, and macOS. Never add OS-specific sandboxes (bwrap, seccomp, openat2, rlimit) unless explicitly requested. CI (`.github/workflows/ci.yml`) compiles and tests on all three runners in one matrix, so a `cfg(unix)`-only or `cfg(windows)`-only path is broken the moment it lands: keep the code path reachable, or gate it and provide the other branch, in the same change.

2. Single active architecture: never keep dual profiles (`classic` vs `compact`) or speculative experiment flags (`history_mode`, `receipt_mode`, `stale_projection`, `edit_mode`). Replace, don't accumulate. A superseded path is deleted in the same change that supersedes it, not left behind and re-pointed at.

3. Append-only model prefix: keep `instructions` and `tools` static, and never mutate historical items in `input`.

4. Permissive input, strict core: never put `#[serde(deny_unknown_fields)]` on model-facing tool arguments.

5. Justify every guard: only keep runtime guards backed by real observed failures (loop guard, workspace path containment, optimistic revision conflict, atomic journal recovery).

6. One process, no resident daemon: the TUI owns the session worker in the same binary and talks to it over in-memory `mpsc` plus a shared cancel flag. Never reintroduce a background host process, a loopback socket, a `server.json` pid/token record, an in-memory replay ring, or a system-tray shim to keep state alive across a closed terminal. Durability already lives on disk (`events.jsonl` + content-addressed `blobs/`), so a cold start re-projects history and timeline byte-identically and upstream prompt cache still hits. The only sanctioned cross-process transport is the optional `serve --stdio` JSONL pipe, for a future GUI/IDE frontend that owns the child's lifecycle.

7. Keep the kernel small: the model-facing tool kernel and its primitives (the files listed in `scripts/check_kernel_budget.py`) stay under 3,800 non-test lines of Rust, enforced by `python -B scripts/check_kernel_budget.py` in CI. Peripheral modules — `handoff.rs`, `serve.rs`, `mini_shell.rs`, `runner.rs`, `orchestrate.rs`, `merge.rs`, `branch.rs`, `validation.rs`, `mod.rs`, `main.rs`, and the whole `tui/` crate — are explicitly outside that budget; their size is governed by review, not by a line number. Do not split a cohesive module just to satisfy a count, and do not raise the budget to accommodate sprawl in the kernel.

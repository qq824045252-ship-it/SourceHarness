# Changelog

## v2.7.1 — 2026-12-10

### Fixed

- Read-only classification now rejects every `sed` short option that owns `-i`
  (`-i.bak`, `-Ei`, `-ri`, …) and no longer skips `nohup`, which can create
  `nohup.out`. POSIX `for` headers, `git for-each-ref` / `rev-list` /
  `shortlog` / `describe` / `ls-tree` / `cat-file` / `name-rev`, and `expr`
  are recognised as read-only; loop bodies are still scanned and validated
  individually.
- Batch read headers report the last rendered line instead of the requested
  range, and single-file reads journal `shown_ranges` rather than the requested
  page. Both paths now share the same false-dedup guard.
- Same-run repeats of `JOB_ALREADY_FINISHED` return one line plus a
  `result_ref` pointer instead of resending the preview; the guard counts
  repeats per job id so `b1` and `b2` cannot cross-contaminate the stall counter.

### Changed

- `architecture.html`, `config-limits.md`, and `README.md` now match the split
  `handoff/` and `mini_shell/` modules, list `manage.rs` / `output.rs` /
  `skills.rs` / `mcp.rs`, and drop personal machine paths and stale CLI gaps.
- `tests/docs_contract.rs` locks the documented limits and source paths to the
  kernel and keeps `Cargo.toml`, `tui/Cargo.toml`, and this changelog version in
  sync. `check_repo_invariants.py` rejects tracked files over 100 KiB and new
  raw `reports/*.jsonl|csv` traces outside an explicit historical whitelist.

### Removed

- Committed raw pair/corpus JSON under the v2.7 evidence directory and the
  `reports/live-1000` result dumps. Markdown summaries and `provenance.json`
  remain.

### Tests

- Windows MCP stdio test deadline raised from 10s to 30s for loaded runners.
  Three-platform CI: Windows, Ubuntu, macOS all green.

## v2.7.0 — 2026-12-10

### Fixed

- Batch reads now journal only the bytes actually rendered to the model. A
  32 KiB batch cap no longer makes a later single-file read report an unshown
  tail as "already in context"; a regression test reproduces the old
  `read_range=[0,14336]` claim and fails before the fix.
- `read(paths=[...])` accepts shared `start_line` / `end_line` / `line_count` /
  `force`, while search, history, and byte-offset options remain single-target.
- Polling a finished background job is now idempotent across `Session::open`:
  `job_finished` plus the matching `exec_receipt` yield `JOB_ALREADY_FINISHED`
  with the exit code and `result_ref`. Repeated polls count toward the loop
  guard instead of disappearing as `JOB_NOT_FOUND`.
- The read-only classifier no longer treats `xargs --replace rm` or
  `xargs --eof rm` as read-only: GNU xargs only accepts those optional long
  option values when attached with `=`, so the following word is the command.
- `git branch` / `git tag` list modes are recognised conservatively, `xargs`
  recurses into the program it runs, and loop bodies share one token parser
  with the ignored-directory scan.
- Parallel read-only exec sets `GIT_OPTIONAL_LOCKS=0` so concurrent
  `git status` / `git diff` calls do not race on `.git/index.lock`.
- Linux and macOS builds no longer fail on an unused Windows-only `io::self`
  import in the MCP spawn fallback, and the orchestrate mock gateway restores
  blocking mode on accepted sockets on Windows.

### Changed

- Model-visible `exec`/`read` descriptions: suite output should not be piped
  through `head`/`tail` because the kernel distils cargo/pytest summaries, and
  batch line bounds are documented. The single-commit A/B kept the change:
  100/100 paired live tasks passed in both arms, mean turns 3.72 → 3.68,
  effective cost 456,798 → 442,147 (-3.21%), wall time 1,074s → 1,046s.
- README, architecture, and limit docs were synchronised with the kernel;
  stale line counts and the removed `check_kernel_budget.py` reference are gone.

### Refactored

- `src/session/handoff.rs` is split into `handoff/{mod,ledger,seed,gc}.rs`
  with no behaviour change.
- `src/session/mini_shell.rs` is split into
  `mini_shell/{mod,parser,eval}.rs` with no behaviour change.

### Tests

- Added end-to-end batch-read delivery, batch line bounds, job idempotency
  across session reopen, and xargs optional-argument negative cases.
- Added Unix-only process-group kill (background grandchild) and symlink
  escape tests for the read/write boundary.

Verification evidence: `docs/evidence/v2.7-regression-2026-12-10/`.

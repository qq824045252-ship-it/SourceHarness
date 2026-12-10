# Changelog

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

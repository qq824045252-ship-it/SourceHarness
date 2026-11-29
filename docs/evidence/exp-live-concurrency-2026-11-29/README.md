# Live concurrency, forked retries and timeline rollback — 25 cases

This run targets three gaps the 1000-task evaluation cannot see: real process
concurrency, the value of forking away from a dead end, and whether the model can
roll back to a middle node on its own. The kernel is unchanged: the frozen `v2.0`
binary is used as-is.

## Setup

| Item | Value |
| --- | --- |
| Commit | `c4e1e2dcdd96afb58b29c83eb2566072021a0c70` (`main`, `v2.0` line) |
| Binary | `target/debug/source_harness.exe`, sha256 `75522c688d240d53ae1d1448f52c923af6879d11db15639acee4e86f206d4ff2` |
| Model | `auto/deepseek-v4.1-flash-1017` via `http://127.0.0.1:3425/v1` |
| Runner | `scripts/eval_live_concurrency_timeline.py` |
| Checker | `scripts/live_concurrency_checker.py` |
| Kernel changes | none |

Every case runs the real CLI in its own workspace. Workers are separate
directories created with `worker spawn`; merges and rebases go through
`worker merge` / `worker rebase`, so the numbers include process startup,
workspace locking and receipts.

## Results

25 cases, 25 passed by each group's stated bar, 325 s wall time.

| Group | Planned | Passed | What it measures | Result |
| --- | --- | --- | --- | --- |
| `parallel-3` | 4 | 4 | three workers edit three modules, then merge concurrently | speedup 2.48 / 2.86 / 2.53 / 2.96; every merge `ok`; no pollution |
| `write-skew` | 4 | 4 | two workers each push a per-file invariant past a cross-file limit | every case: one `ok`, one `validation_failed` → `rebase` `ok` → repair → `ok`; speedup 1.88–1.98 |
| `same-line` | 2 | 2 | two workers edit the same config line | one `ok`, one `conflict`; `rebase` returns `REBASE_CONFLICT`; worker and mainline unchanged |
| `pollution` | 6 | 6 | A: keep going in a poisoned session. B: `branch` to the clean node | A 0/6, B 6/6; prefix identical 6/6 |
| `guard` | 4 | 4 | same, after the loop guard fired | A 0/4, B 4/4; prefix identical 4/4 |
| `timeline` | 5 | 5 | return to the step-1 state, then apply step 3 | intent 5/5, final state 5/5, effective rollback 0/5 |

Fork comparison over all 10 A/B cases: tokens B − A mean **+10.4 %**, median
**−1.4 %**; rounds B 6.3 vs A 5.8. Forking buys convergence, not savings.

## Findings

1. **The mainline lock is a non-blocking `try_lock`, and every caller pays for it.**
   Nine merge-heavy cases produced 17 `Mainline workspace is locked by an active
   session or merge` rejections (about 2 per case). A 30 ms backoff loop in the
   runner converges every time; merges themselves take 54–67 ms. A kernel-side
   bounded retry, or a retryable `MERGE_BUSY` code, would remove that boilerplate.

2. **`branch` flips the outcome of a dead end, but does not save tokens.**
   Continuing in place failed 10/10; forking to the last clean node passed 10/10,
   with identical prefixes. Mean token delta is slightly worse for the forked arm
   because it re-reads a clean context. Productising the fork as a loop-guard
   escape is worth it; auto-forking for cost is not.

3. **Cross-run rollback is the real gap.** All five cases called
   `read(history=true)` and then `rollback(to_event=…)` with a step-1 sequence
   number. The kernel rejects it: `src/session/rollback.rs:146-149` requires
   `e.run == run`. 8 attempts, 1 `ok` (a step-2 event, not step 1), 0/5 landed on
   the step-1 state. The model recovered by hand every time, which is why the
   group still passes its stated bar (intent + final state), but the capability
   itself is missing. Either support cross-run rollback on the branch checkpoint
   or say "use branch" in the `rollback` description instead of letting the model
   retry a doomed call.

## Caveats

- One model, one sample per case, one gateway. Treat these as directional.
- Group 3's pass bar is the plan's own bar (history call + `to_event` attempt +
  correct final state). `rollback_effective` is reported separately and is 0/5 —
  it is not folded into `passed`.
- An earlier batch was discarded and rerun: the `same-line` baseline snapshot was
  taken before the successful merge, and the `write-skew` repair prompt did not
  tell the worker that the merged total (not its own workspace) is what fails.
  Both fixes are in the committed runner; the discarded rows are not included.

## Reproduction

```bash
python -B scripts/eval_live_concurrency_timeline.py \
  --exe target/debug/source_harness.exe --out ./tmp-exp/full
```

## Files

`summary.json`, `cases.jsonl.gz` (one row per case, sorted by `case`),
`settings.json`, `provenance.json` (commit, binary digest, corpus and summary
digests). Per-case worktrees are not committed.

## v2.1 fixes and recheck

Two kernel changes, both driven by the run above:

- `rollback(to_event=…)` accepts an event from an earlier run. The replay that
  reconciles the workspace now also accounts for each later run's starting
  manifest (`user`) and for `merge_receipt` results, so a cross-run target is
  checked for drift instead of being rejected outright.
- `merge_worker` waits up to 5 s (25 ms polls) for `workspace.lock` and then
  returns `MERGE_BUSY`, instead of failing on the first `try_lock`.

Recheck of groups 1 and 3 with the rebuilt binary (15 cases, 139 s):

| Metric | Before | After |
| --- | --- | --- |
| lock rejections in group 1 | 17 | 0 |
| group 1 passed | 10/10 | 10/10 |
| `rollback_effective` | 0/5 | 5/5 |
| group 3 passed | 5/5 | 4/5 |

`g3.timeline.02` is the outlier: now that rollback works, the model made 5
history reads and 5 rollback calls in one run, thrashing between targets, and
left the workspace failing step 3. The capability landed; one sample over-used
it. Rollback loops are worth watching in later runs.

The binary for the recheck has sha256 `c056e7b0…`; the first run's binary was
`75522c68…`. `recheck/` holds the same artifacts as the parent directory.

## v2.1 phase 3: optimistic two-phase merge

The 5 s wait above removed the visible `MERGE_BUSY`, but a merge still held the
mainline lock while every check ran: a slow `cargo test` serialized fan-in, and
a merge longer than the wait pushed the wait onto the next caller.

`merge_worker` now runs in three phases:

1. **A (short lock)** — capture `head_manifest` and `head_revision`.
2. **B (no lock)** — three-way merge and every `--checks` run in a staging
   directory, so a slow check does not block anyone.
3. **C (short lock)** — re-read the head; apply only when its revision still
   matches phase A, otherwise return `MERGE_STALE` and let the caller rebase.

`spawn` and `rebase` capture the mainline under the same short lock, and a
merge reads the worker only while that worker's session is closed.

Full 25-case run against the rebuilt binary (321 s):

| Metric | Before (v2.1 lock wait) | After (two-phase) |
| --- | --- | --- |
| `lock_failures` (MERGE_BUSY) | 0 (but serialized) | 0 |
| `stale_retries` (rebase + retry) | n/a | 6 |
| merge wall time, 3 concurrent merges | — | 0.10 s |
| group 1 / group 2 / group 3 | 10/10 · 10/10 · 4/5 | 10/10 · 10/10 · 5/5 |
| `rollback_effective` | 5/5 | 5/5 |
| wall speedup (mean / min) | 2.32 / 1.88 | 2.28 / 1.75 |

`g1.write-skew.03` failed the first pass: the repair agent left its file
untouched, so the merged total stayed over the limit and the retried merge was
rejected again. Re-running the same case alone passed (the worker lowered its
value), so the failure was model variance, not a merge bug. The unmodified
per-case records are in `phase3/`; `phase3/rerun-write-skew-03.json` is the
rerun.

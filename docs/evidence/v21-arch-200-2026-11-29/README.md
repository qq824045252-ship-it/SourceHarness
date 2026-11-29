# v2.1 architecture verification (200 cases)

Two 100-case tracks over ten shapes each, built to exercise the v2.1 seams through
the real CLI rather than through unit hooks:

- **Process layer** (`proc.*`, `runner.*`): background grandchildren after a clean
  exit, timeouts that must leave partial output, non-interactive environments,
  quoting, and diagnosing a hung service.
- **Durability** (`store.*`, `snap.*`): a torn journal tail, a merge that fails
  partway through applying its diff, snapshot reuse against dirty fixtures, and
  `.gitignore` plus hardlinked blob storage.
- **Concurrency and timeline** (`merge.*`, `concurrency.*`, `timeline.*`): stale
  CAS retry, torn reads during concurrent merges, same-line conflicts, three
  workers merging at once, cross-run rollback, and branch escape from a dead end.

## Record

| track | passed | seconds |
| --- | --- | --- |
| scripted (offline, no model) | 100/100 | 53.463 |
| live (end-to-end, real model) | 100/100 | 157.562 |

Environment: commit `fd4bfd4` (tag `v2.1.2`), binary sha256
`7bb2339ad02c2df786d77275894e3c15b95db6cff4aff9bf4eb2ef3a1559fb34`,
model `auto/deepseek-v4.1-flash-1017` through the local gateway, 8 workers.
`provenance.json` carries the exact commands and per-file digests.

A second full live batch of the same suite scored 99/100; the single miss was
`timeline.cross-run-rollback.07`, and shape-only reruns of that shape scored
30/30. Live numbers include model sampling variance.

### Shapes (both tracks: every shape 10/10)

Scripted track:

| merge.cas-stale-retry | 10/10 |
| merge.concurrent-torn-read | 10/10 |
| merge.slow-disjoint | 10/10 |
| proc.env-and-quotes | 10/10 |
| proc.orphan-exit0 | 10/10 |
| proc.timeout-tail | 10/10 |
| snap.dirty-fixture | 10/10 |
| snap.gitignore-hardlink | 10/10 |
| store.midway-merge-abort | 10/10 |
| store.partial-wal | 10/10 |

Live track:

| concurrency.same-line-conflict | 10/10 |
| concurrency.slow-merge-3w | 10/10 |
| concurrency.slow-write-skew | 10/10 |
| runner.bg-service-edit | 10/10 |
| runner.non-interactive-cmd | 10/10 |
| runner.timeout-diagnose | 10/10 |
| snapshot.dirty-test-loop | 10/10 |
| snapshot.gitignore-rollback | 10/10 |
| timeline.branch-escape | 10/10 |
| timeline.cross-run-rollback | 10/10 |

## The midway-abort oracle now discriminates

The first version of `store.midway-merge-abort` changed the blocker path on both
sides, so the three-way merge reported `MERGE_CONFLICT` before any file was
applied. It passed even on `1f7edbe`, where a partially applied diff was not
rolled back, which made it a vacuous test.

The rewritten case lets only the worker change the blocker path (the worker
creates a file where the mainline holds an empty directory), so the merge applies
earlier files and then fails on the blocker. Same suite, scripted track:

| binary | result |
| --- | --- |
| `1f7edbe` (v2.1.1, no rollback) | 0/10 |
| `fd4bfd4` (v2.1.2, rollback) | 10/10 |

Raw summaries and provenance for both sides are in `ab-midway-merge-abort/`.

## Suite bugs found and fixed before the record

1. `timeline.branch-escape` scored 0/10 because `branch` leaves a pending lesson
   run; the harness only accepts `--continue` (or `--resume`) for it, and the
   script started a fresh request instead. Fixed to `--continue --prompt`.
2. `concurrency.slow-merge-3w` graded byte-identical file content while models
   legitimately produced CRLF or dropped the trailing newline after a correct
   merge. It now compares the tokens the task asks for.
3. `runner.non-interactive-cmd` and `snapshot.dirty-test-loop` intermittently
   exhausted their turn budgets before the final `validate`, even though the
   output file was already correct. Budgets raised to 12 and 24; both shapes
   scored 10/10 on three consecutive reruns each.
4. `snapshot.gitignore-rollback` set up files through Windows text mode, so the
   comparison now normalises line endings before checking `val.txt` and records
   the final bytes for diagnosis.

## Evidence

| file | sha256 |
| --- | --- |
| `summary-scripted.json` | `5d2d346ac08dd41f35b7c691811a92445072c0fd63c5dceaa6c4a3b239432e34` |
| `summary-live.json` | `c126bddd7818c17030ebd10fc40fe12bbd0abb1e51689f22897ca9c76774bfdf` |
| `cases-scripted.jsonl.gz` | `d4ab401539ca8ace2978d6b64b95e65798dfc88f240b2398b745b55085e73463` |
| `cases-live.jsonl.gz` | `20eb055e6a6342aced03f49a68b69a81306a7699333d47e92ab6f2236a658fd8` |

Each `summary-*.json` was produced by the run that wrote the matching
`cases-*.jsonl.gz`; rows per track are 100 and the passing rows match the summary.

# v2.1 kernel regression — 1,000-task Track A

Purpose: check that the two v2.1 kernel changes (cross-run `rollback(to_event)` and the
bounded `workspace.lock` wait in `merge_worker`) do not regress the frozen 1,000-task Track A
corpus published in `docs/evidence/phase14-1000-2026-11-29/`.

| | v2.0 (`75522c68…`) | v2.1 (`c056e7b0…`) |
| --- | --- | --- |
| passed | 955 / 1000 | **954 / 1000** |
| requests | 6,141 | 6,038 |
| prefix exact pairs | 5,141 / 5,141 | 5,040 / 5,040 |
| seconds p95 | 15.21 | 17.84 |
| guard | 74 / 100 | 72 / 100 |
| inspect | 197 / 200 | 198 / 200 |
| patch | 200 / 200 | 200 / 200 |
| repair | 200 / 200 | 200 / 200 |
| report | 159 / 160 | 160 / 160 |
| workflow | 125 / 140 | 124 / 140 |

Per-case comparison against the v2.0 run flips 23 cases (11 fail → pass, 12 pass → fail), with
no shape-level shift outside sampling noise; `workflow.rollback-trial` — the only shape that
exercises the changed rollback path — stays at 20 / 20. The v2.0 figures are a single sample per
case collected at the same 32-worker concurrency, so a ±1 case delta is not evidence of
regression.

The 32-worker run left `guard.incompatible-checks.13` and `repair.status-filter.13` unevaluated
(two infrastructure attempts). Both were rerun green and their rows are included in
`cases.jsonl.gz`, which is why `summary.json` reports 954 / 1000 while
`summary-trackA-primary.json` keeps the raw 952 / 998 output of the primary run.

Files: `summary.json` (merged view), `summary-trackA-primary.json` (raw runner output),
`cases.jsonl.gz` (1,000 rows, sorted by case), `settings.json`, `provenance.json`.

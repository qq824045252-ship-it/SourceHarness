# v2.4 three-arm live A/B: entry folding, ledger, working set, and context-rot GC

Date: 2026-11-30
Branch: `v2.4-phase1-entry-folding`
Corpus: 40 cases (4 shapes x 10 variants), 3 arms, 3 repetitions = 360 live runs.

## Question

Phase 1-3 (entry folding, decision ledger, working set) and Phase 4
(`context_rot_gc`) all landed as patches that compiled and passed their gates.
This run asks two questions with real model traffic:

1. Does the v2.4 kernel actually cost less than the v2.3 tag on the same tasks?
2. Does switching the epoch when stale reads accumulate (`rot_gc_pct = 40`)
   pay for the cache restart it causes, and what should the default be?

## Arms

| Arm | Binary | Configuration |
| --- | --- | --- |
| A | `source_harness-v23.exe` (tag `v2.3`, commit `084f06e`) | baseline: no folding, ledger, working set, or GC |
| B | `source_harness-v24.exe` (commit `8786dae`) | `--rot-gc-pct 0`: Phase 1-3 on, GC shadow-only |
| C | `source_harness-v24.exe` | `--rot-gc-pct 40`: Phase 1-4, GC armed |

Binary hashes (sha256):

- A `f2dcf2cc8c9083093a09ffce16f4ab92dc1ba4e8eaf13c21112454297218c686`
- B/C `768ad554faaa08c5855856c75a9d4ee6beca58848ad96e9668f8052576624842`

Model: `auto/deepseek-v4.1-flash-1017`, gateway `http://127.0.0.1:3425/v1`.

## Corpus

| Shape | What it exercises | Window | Max turns |
| --- | --- | --- | --- |
| `big-file-outline` | 25-35 KB source, target function at the tail | 6000 | 20 |
| `tail-error-debug` | >10 KB exec output, real error in the last lines | 6000 | 20 |
| `multi-epoch-ledger` | multi-file refactor across 2-3 epochs, one early constraint overturned | 4500 | 22 |
| `edit-rollback-rot` | repeated read -> edit -> read and rollback-then-edit on notes files | 4500 | 20 |

Every case writes an answer file and must end with the token `DONE`; grading happens
in the harness, not from the transcript. Only `multi-epoch-ledger` has external
checks (the quota checker).

## Command

```bash
python -B scripts/v24_multiarms_ab.py \
  --exe-v23 tmp-v24-multi/bin/source_harness-v23.exe \
  --exe-v24 tmp-v24-multi/bin/source_harness-v24.exe \
  --workers 50 --out ./tmp-v24-multi/full
```

`--out` was `full`, `full-r2`, `full-r3` for the three repetitions. `effective_cost`
is `input_tokens - 0.9 * cached_input_tokens`, i.e. a cache read is billed at 10%.

## Results, pooled over three repetitions (120 runs per arm)

| Arm | Pass | Input | Cache hit | Effective cost | Handoffs | `context_rot_gc` | Wall |
| --- | --- | --- | --- | --- | --- | --- | --- |
| A (v2.3) | 120/120 | 2,712,991 | 87.60% | 573,957 | 46 | 0 | 917.6 s |
| B (v2.4, shadow) | 120/120 | 2,570,094 | 87.77% | 539,809 | 41 | 0 | 905.9 s |
| C (v2.4, GC 40%) | 119/120 | 2,527,701 | 86.77% | 553,749 | 70 | 30 | 1030.5 s |

- **B vs A: input -5.27%, effective cost -5.95%.** Phase 1-3 is cheaper on this
  corpus in every repetition (-2.7%, -1.4%, -13.6% effective).
- **C vs B: input -1.65%, effective cost +2.58%.** The GC arm saves raw tokens but
  loses more on cache restarts; the point estimate is slightly worse and the
  repetition spread (+14.5%, -7.3%, +1.7%) says the effect is not distinguishable
  from noise at n = 10 cases per shape.

Per repetition:

| Rep | A effective | B effective | C effective | C rot triggers | C pass |
| --- | --- | --- | --- | --- | --- |
| 1 | 179,270 | 174,437 | 199,772 | 10 | 40/40 |
| 2 | 199,565 | 196,739 | 182,438 | 10 | 39/40 |
| 3 | 195,123 | 168,633 | 171,540 | 10 | 40/40 |

## Per shape (pooled effective cost)

| Shape | A | B | C | C vs B | rot triggers |
| --- | --- | --- | --- | --- | --- |
| `big-file-outline` | 149,269 | 138,655 | 126,436 | -8.8% | 0 |
| `edit-rollback-rot` | 191,514 | 192,154 | 186,809 | -2.8% | 30 |
| `multi-epoch-ledger` | 114,582 | 106,144 | 119,065 | +12.2% | 0 |
| `tail-error-debug` | 118,593 | 102,856 | 121,439 | +18.1% | 0 |

**Noise warning.** Only `edit-rollback-rot` can trigger rot, yet the other shapes
still show C-vs-B deltas from -22.9% to +43.1% across repetitions. Trajectory
variance at 10 cases per shape dominates any configuration effect. Treat the
per-shape columns as directional only; the pooled numbers and the mechanism below
are the defensible part.

## Why the GC switch does not pay at these windows

Per-handoff accounting from repetition 1, arm C (`edit-rollback-rot`):

- stale reads removed: 3,484-5,608 bytes (~0.9-1.4 K tokens);
- pre-handoff input: 3,196-4,017 tokens; seed: 2,599-2,985 bytes;
- note turn: 3,461-4,282 input tokens, 91% cached, about 554 effective tokens.

At an 85-90% cache hit, a stale read token costs only ~0.1 token-equivalent on each
later request. Removing 1 K stale tokens saves ~100 tokens per remaining round,
while the switch pays a full prefix re-pay plus the note turn plus the extra round
it usually adds (10.0 vs 9.4 requests in repetition 1). Break-even needs roughly
10-12 KB of stale reads per switch, not the 3-5 KB these cases produce.

The 30 rot handoffs in the run were clean: 0 degraded, prefix exact every epoch,
no protected-file edits, no post-handoff check regressions. The mechanism works;
it is simply not economical at a 4.5-6 K window with 90% cache hits.

## Failure

One C run failed: `v24.big-file-outline.00` (repetition 2) produced an empty answer
file because the model refused the task, claiming the constant did not exist. That
case had **zero** handoffs and **zero** rot triggers, and the same case passed in
arms A and B of the same repetition; it is a model-behavior flake, not a GC
regression.

## Decision

`rot_gc_pct` defaults to **0** (shadow accounting only, matches the Phase 4 spec's
A/B mode). The shadow bytes (`stale_read_bytes`, `rolled_back_bytes`,
`epoch_tool_output_bytes`, `rot_pct`) are still recorded on every handoff event, so
the signal is observable without paying for the switch.

Enable it explicitly with `--rot-gc-pct <pct>` or `SOURCE_HARNESS_ROT_GC_PCT`.
For future tuning, gate on an absolute stale-byte floor (>= 10-12 KB) rather than a
pure ratio: a 40% ratio fires at 3-5 KB on small epochs, which is below break-even.

Known conservative boundary, to be documented in the v2.4 contract: a batched
`read` (`paths` array) has no top-level `source.path` and therefore does not enter
the stale accounting.

## Default regression: the 1,000-case overnight suite

With the default changed to `rot_gc_pct = 0`, the full overnight corpus ran at 50
workers against the release build of this tree:

```bash
python -B scripts/v23_overnight_runner.py \
  --exe target/release/source_harness.exe --workers 50 --out ./tmp-v24-overnight-1000
```

| Metric | v2.3, 50 workers | v2.4 default, 50 workers |
| --- | --- | --- |
| Pass | 989/1000 (98.9%) | **996/1000 (99.6%)** |
| Input tokens | 32.92 M | 31.81 M (-3.4%) |
| Cache hit | 83.1% | 84.4% |
| Effective cost | ~8.30 M | 7.65 M (-7.9%) |
| Handoffs | 741 | 636 |
| Degraded | 6 | 5 |
| Valid `sh.event.v1` streams | 1000/1000 | 1000/1000 |
| Wall | 450 s | 526 s |

The four failures are the known structural ones, not new regressions:

- `orch.long-handoff-2w.035`, `.099` — workers finished before the 6 K watermark
  (the one-shot retry also produced zero handoffs);
- `orch.write-skew-repair.068` — `orch_status=partial`, the second worker did not
  lower `b.py` within its repair rounds;
- `orch.shared-file-clean.087` — `mainline_check_failed: shared.(top_val(), bot_val())
  returned (43, 0)`, a worker's contribution missing after merge.

## Files

- `aggregate.json` — pooled arms, per-shape table, cross-arm deltas
- `full-summary.json`, `full-r2-summary.json`, `full-r3-summary.json` — raw runner output
- `full-provenance.json`, ... — binary hashes, environment, per-arm description
- `cases-full.jsonl.gz`, ... — one row per run (tokens, cache, handoffs, rot, wall)
- `rot-cases.jsonl.gz` — every run that triggered `context_rot_gc`
- `overnight-1000-summary.json`, `overnight-1000-cases.jsonl.gz` — the default-regression run above


# v2.4 Phase 2 — `long-handoff-2w` A/B (100 cases)

Date: 2026-11-30. Kernel: `b22f055` "session: add an append-only decision ledger and
configurable handoff cap" (branch `v2.4-phase1-entry-folding`).

Purpose. Phase 2 added the kernel-assigned decision ledger (`D*`/`X*`, 1500 B render
cap) and raised the per-run handoff cap from 6 to a configurable default of 12. This
run re-tests the weakest shape of the v2.3 overnight suite with three questions:

1. does the pass rate move past v2.3's 91/100;
2. does `HANDOFF_LIMIT_REACHED` disappear (v2.3: 3, at a 5200-token window);
3. do the ledger fields and the new note prompt hurt prefix-cache reuse or raise the
   degraded rate.

A second arm is included so the answers are not confounded with the corpus
calibration committed in `f51ae8a` (window 5200 -> 6000, plus a one-shot retry for
the zero-handoff failure).

## Setup

- Corpus: `scripts/v23_overnight_cases.py`, filter `long-handoff-2w`, 100 cases,
  50 workers. Each case runs two workers over a chain of 10-13 modules and checks
  `out_a.txt` / `out_b.txt`.
- Runner: `scripts/v23_overnight_runner.py`, model `auto/deepseek-v4.1-flash-1017`,
  base URL `http://127.0.0.1:3425/v1`, timeout 360 s.
- Arm A (Phase 2): `b22f055`; binary sha256
  `26857bd4f4938d6c396e1c83ce279491f03fb6e14a3864bb1ef1b81d554420bb`.
  A later rebuild of the same tree hashes to
  `152531ff05670d6587b0d844e7ea3490a07b681deadc391ddfa34d99f44e8770`; release
  builds on Windows are not byte-identical across rebuilds (PDB path/timestamp).
- Arm B (control): `9e45c08` "compact: fold long tool output at the entry boundary"
  (Phase 1 folding, no ledger, hardcoded cap 6); binary sha256
  `b94443877b49a572b2ebc71866ccff357cf99dbfab9f35aab93f1c7da15bf6bb`.

```
cargo build --release
python -B scripts/v23_overnight_runner.py \
  --exe target/release/source_harness.exe \
  --filter long-handoff-2w --workers 50 \
  --out ./tmp-v24-p2-long-handoff-100

python -B scripts/v23_overnight_runner.py \
  --exe C:/Users/servi/Documents/GitHub/sh-base-9e45c08.exe \
  --filter long-handoff-2w --workers 50 \
  --out ./tmp-v24-p2-long-handoff-base
```

`SOURCE_HARNESS_MAX_HANDOFFS=12` cannot affect the control: the environment variable
was introduced by `b22f055`, so the control ran with its hardcoded cap of 6.

## Results

| Metric | Phase 2 (`b22f055`) | Control (`9e45c08`) |
| --- | --- | --- |
| Passed | **96/100 (96.0%)** | 96/100 (96.0%) |
| Handoffs | 246 | 280 |
| Degraded handoffs | 1 (0.41%) | 1 (0.36%) |
| Prefix-cache hit | **77.98%** | 77.27% |
| Input tokens | 7,938,260 | 8,182,577 |
| Cached input tokens | 6,190,208 | 6,322,944 |
| Output tokens | 318,614 | 349,771 |
| Effective cost* | 2,367,073 | 2,491,927 |
| Wall time | 186.98 s | 189.66 s |
| Events valid | 100/100 | 100/100 |
| Stale retries | 5 | 8 |
| Repair rounds | 0 | 0 |
| Max handoffs in one case | 11 | 11 |
| `HANDOFF_LIMIT_REACHED` | 0 | 1 |

\* `effective = input - 0.9 * cached` (cache read priced at 1/10 of input), the same
formula used in the v2.2 phase 3 evidence.

Phase 2 versus control: pass-neutral, 1 fewer degraded handoff, +0.71 pp cache hit,
34 fewer handoffs (-12%), 3% fewer input tokens, 5% lower effective cost.

## The three checks

1. **Pass rate.** 96/100 versus v2.3's 91/100, but the control also reaches 96/100.
   The +5 over v2.3 comes from the already-committed `f51ae8a` corpus calibration
   (window 5200 -> 6000 and a one-shot retry), not from the ledger or the higher cap.
2. **`HANDOFF_LIMIT_REACHED`.** Zero in Phase 2 versus 1 in control
   (`orch.long-handoff-2w.003` paused with `HANDOFF_LIMIT_REACHED` at the old hardcoded
   per-worker cap of 6). Phase 2's sole 11-handoff failure (`orch.long-handoff-2w.086`)
   did not hit the handoff cap and paused on `MODEL_TURN_LIMIT` instead.
3. **Cache and degradation.** 77.98% versus 77.27% (+0.71 pp), 1 degraded handoff in
   both arms. The ledger snapshot and the supersedes-aware note prompt do not break
   static-prefix reuse; the fewer handoffs also mean fewer epoch-boundary cache
   restarts, which is why arm A spends less input in total.

## Failures

Phase 2 (4):

| Case | Failure | Handoffs | Wall |
| --- | --- | --- | --- |
| `orch.long-handoff-2w.004` | `expected_at_least_1_handoff_in_long_2w` | 0 | 13.1 s |
| `orch.long-handoff-2w.029` | `expected_at_least_1_handoff_in_long_2w` | 0 | 13.1 s |
| `orch.long-handoff-2w.046` | `expected_at_least_1_handoff_in_long_2w` | 0 | 12.2 s |
| `orch.long-handoff-2w.086` | `orch_status=partial`, `orch_exit=1`, `out_a.txt` empty (`MODEL_TURN_LIMIT`) | 11 | 131.5 s |

Control (4):

| Case | Failure | Handoffs | Wall |
| --- | --- | --- | --- |
| `orch.long-handoff-2w.071` | `expected_at_least_1_handoff_in_long_2w` | 0 | 17.2 s |
| `orch.long-handoff-2w.088` | `expected_at_least_1_handoff_in_long_2w` | 0 | 15.8 s |
| `orch.long-handoff-2w.049` | `out_b.txt` written space-separated instead of comma-separated | 1 | 27.9 s |
| `orch.long-handoff-2w.003` | `orch_status=partial`, `orch_exit=1`, `out_a.txt` empty (`HANDOFF_LIMIT_REACHED`) | 11 | 112.2 s |

Both arms fail in the same classes. The zero-handoff runs are structural: the model
reads a subset of the modules and answers in 12-17 s, before the 6000-token watermark.
The partial runs are one worker finishing with an empty output file after spending
all its handoffs. Neither class involves the ledger.

## Files

- `summary-phase2.json`, `summary-control.json` — runner summaries.
- `provenance-phase2.json`, `provenance-control.json` — binary/checker hashes, model,
  workers.
- `cases-phase2.jsonl.gz`, `cases-control.jsonl.gz` — one JSON object per case,
  100 rows each, gzipped.

Case workspaces are removed by the runner after each case; only journal-derived
aggregates survive.

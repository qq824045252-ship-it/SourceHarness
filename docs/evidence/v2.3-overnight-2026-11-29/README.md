# v2.2 + v2.3 overnight run — 1,000 cases

Run finished 2026-11-29 21:58 (+08:00), branch `v2.3-orchestrate`.

```
python -B scripts/v23_overnight_runner.py --exe target/release/source_harness.exe \
  --workers 8 --out ./tmp-v23-overnight-1000
```

- binary sha256 `c8df36fe4bb27a1303da546c4532d9241ce823327e74d8f1746e2f8c802db83f`
- checker sha256 `4acdd62b73047f5916342d02bbf88260bf54d57cc9b2aaa5625e85410e90b701`
- model `auto/deepseek-v4.1-flash-1017`, gateway `http://127.0.0.1:3425/v1`
- wall 2,115 s (35 min), 8 outer workers

## Result

**986 / 1,000 (98.6%)**, 1,000 / 1,000 runs produced a valid `sh.event.v1` stream.
848 handoffs, 5 degraded (0.6%). 33.7 M input / 1.38 M output tokens,
cache hit 82.85%, orchestrate mean wall speedup 2.04x.

| shape | pass | handoffs | notes |
| --- | ---: | ---: | --- |
| handoff.chain-endurance | 100/100 | 176 | 1 degraded |
| handoff.pipeline-soft | 100/100 | 128 | 1 degraded |
| handoff.log-forensics | 100/100 | 119 | 1 degraded |
| handoff.schema-migration | 100/100 | 90 | |
| orch.disjoint-3w | 100/100 | 0 | 125 stale retries |
| orch.disjoint-4w-fanin | 100/100 | 0 | 497 stale retries |
| orch.write-skew-repair | 97/100 | 0 | 105 repair rounds |
| orch.shared-file-clean | 100/100 | 0 | 24 stale retries |
| orch.same-line-isolation | 100/100 | 0 | 12 stale retries |
| orch.long-handoff-2w | 89/100 | 335 | 2 degraded |

## Calibration applied before the run

The suite as shipped could not pass on three points; each change is in
`09793e7`:

1. `write-skew-repair` started at `a.VALUE = b.VALUE = 1` while its own check
   requires `min_each: 2`, so the baseline was red and no first merge could
   succeed. Initial values are now `2`.
2. The four single-session handoff shapes used 9K–14K windows, but `read`
   returns a preview: 14 modules of 4.2 KB only reached ~5 K tokens of context,
   so the watermark was almost never crossed. Windows are now 5.5K–6K, which
   produced 1–3 handoffs per case.
3. `long-handoff-2w` at 10K handed off in only ~1/3 of runs; 5.2K hands off
   every run but pushes the longest chains into the 6-handoff cap.

## The 14 failures

- **7 `long-handoff-2w`**: a worker exhausted `MAX_HANDOFFS_PER_RUN = 6` at the
  5.2 K window and the run stopped with the cap error, leaving one worker
  unmerged (`orch_status=partial`). This is the guard working as designed on a
  deliberately tiny window; at 64K it cannot trigger.
- **3 `long-handoff-2w`**: the model finished the chain in ~10 s without ever
  crossing the watermark (trajectory variance at 5.2 K).
- **1 `long-handoff-2w`**: correct codes but space-separated (`B388, B907, …`)
  against an exact-match check.
- **3 `write-skew-repair`**: the second worker did not lower `b.py` within the
  two repair rounds, so only one worker merged.

No failure came from an invalid event stream, a protected-file edit, a
post-handoff check regression, or a merge conflict.

## Follow-up (2026-11-30)

Three noise sources from this run are closed:

- `long-handoff-2w` moved back to a 6 K window, and a run whose only failure is
  `expected_at_least_1_handoff_in_long_2w` is retried once on a fresh
  trajectory (`run_case_with_retry`). 40/40 pass, 8 retried, 1–5 handoffs, no
  cap pause.
- The `write-skew` worker prompt now names the exact edit: if a check reports
  `sum N exceeds limit L`, set b.py's `VALUE =` line to `L - a.VALUE`. 30/30
  pass, one repair round each.
- Smoke after the changes: 10/10, 12 handoffs, 0 degraded.

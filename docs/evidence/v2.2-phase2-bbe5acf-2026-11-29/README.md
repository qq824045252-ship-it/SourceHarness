# v2.2 Phase 2 verification (200 cases + live handoff)

Full architecture suite and a live watermark handoff smoke, run against the
phase 2 branch at commit `bbe5acf` on 2026-11-29.

## Record

| track | passed | seconds |
| --- | --- | --- |
| scripted (offline, no model) | 100/100 | 54.019 |
| live (end-to-end, real model) | 100/100 | 174.536 |

Environment: commit `bbe5acf` (`v2.2-phase1-handoff`), binary sha256
`6e1b36821caebd21bc589d63df058c243bd67b4e9c2021c6c64854f89d403889`, checker sha256
`49fec40ea2dea1f3e9bc7cc29ca1b1571dc9c21da9a65d9cd19ba2555d3a9524`, model
`auto/deepseek-v4.1-flash-1017` through the local gateway at
`http://127.0.0.1:3425/v1`, 8 workers.

Command:

```
python -B scripts/v21_arch_benchmark.py --exe target/debug/source_harness.exe \
  --track all --workers 8 --out ./tmp-v21-arch-200
```

The 200 cases are 100 offline scripted cases plus 100 live cases driven through
the real model and the real CLI. `provenance.json` carries the exact digests;
`cases-*.jsonl.gz` keeps the per-case records.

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

## Live handoff smoke

The 200-case suite uses short tasks, so it does not cross a context watermark.
A separate live run exercised the phase 2 automatic path end to end:

- Task: write `a.txt`, read it, run a passing `unit` check, write `b.txt`,
  read it, reply `FINISHED`; `--context-window 2400 --max-turns 14`.
- Three handoffs were recorded and the run still finished with `FINISHED`:
  - seq 24, `soft_milestone`, epoch 1, 1724 pre-handoff tokens, 790-byte seed
  - seq 52, `hard_budget`, epoch 2, 2017 pre-handoff tokens, 894-byte seed
  - seq 68, `hard_budget`, epoch 3, 2033 pre-handoff tokens, 877-byte seed
- Every handoff kept `degraded: false`, so the out-of-band note parsed.

`handoff-live/history.txt` is the timeline, `handoff-live/handoff-event-24.json`
is the expanded first packet, and `handoff-live/events.jsonl` is the raw journal
from that workspace.

## Notes

- This run changed no code; it is a zero-regression check on the 4 review fixes
  and the watermark handoff path.
- Live numbers include model sampling variance. A previous scripted-only run of
  the same suite on the same binary scored 100/100.

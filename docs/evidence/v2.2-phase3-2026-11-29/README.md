# v2.2 Phase 3 long-horizon A/B (watermark handoff)

Twenty same-start A/B pairs per run: arm A never hands off, arm B hands off at
soft/hard context watermarks. Four long-horizon shapes, five variants each, all
driven through the real model and the real CLI.

## Record

| window | runs | pairs | A pass | B pass | A input | B input | B + notes | saving (notes) | handoffs | degraded |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 6000 | 1 | 20 | 20/20 | 20/20 | 858,291 | 564,430 | 663,577 | 22.69% | 19 | 1 |
| 7000 | 4 | 80 | 80/80 | 80/80 | 3,245,060 | 2,165,312 | 2,481,656 | 23.53% | 62 | 0 |
| 8000 | 3 | 60 | 60/60 | 59/60 | 2,438,535 | 1,687,183 | 1,921,695 | 21.19% | 44 | 0 |
| 10000 | 1 | 20 | 20/20 | 20/20 | 783,913 | 733,728 | 791,062 | -0.91% | 10 | 0 |
| 12000 | 1 | 20 | 20/20 | 20/20 | 726,674 | 839,872 | 870,599 | -19.81% | 4 | 0 |

Pooled over runs at the same window, so a window is one number, not a mean of
ratios. `saving (notes)` charges arm B for the out-of-band semantic-note turn;
the analyzer's original fields (which omit that turn) are preserved unchanged
and are higher by roughly 6-8 points.

Per-run spread at 7000: 29.20 / 22.95 / 24.39 / 17.18 %. At 8000: 36.05 / 13.30
/ 11.67 %. Trajectory variance dominates a single 20-pair run; treat 7k and 8k
as statistically indistinguishable.

Per-shape pooled at 7000 (4 runs, 20 pairs per shape):

| shape | pairs | saving (notes) | handoffs | peak A | peak B |
| --- | --- | --- | --- | --- | --- |
| multi-module-pipeline | 20 | 34.44% | 22 | 7,842 | 7,420 |
| bug-hunt-with-logs | 20 | 18.84% | 13 | 14,052 | 9,238 |
| schema-migration-chain | 20 | 13.95% | 21 | 7,439 | 6,706 |
| deadend-recovery-long | 20 | -4.87% | 6 | 6,288 | 6,150 |

Structural invariants held in every run: per-epoch prefix reuse was exact
(591/591 pairs at 7000, 435/435 at 8000), zero protected-file amnesia, zero
post-handoff check regressions, no `HANDOFF_LIMIT_REACHED` pause (max three
handoffs in one case at 6000). The one failure at 8000 is
`v22.multi-module-pipeline.03` arm B: the workspace and its checks passed, but
the final message was prose instead of the required `{"status":"ok"}` JSON
(`answer_mismatch`). That is answer-format compliance, not a handoff defect.

Environment: branch `v2.2-phase1-handoff`, binary
`target/debug/source_harness.exe` sha256
`0b2f70e86a6681f225794586e3a7a3b20d5a64a5cf05fb30d15668613081e615`, model
`auto/deepseek-v4.1-flash-1017` through the local gateway at
`http://127.0.0.1:3425/v1`, 4 workers, 2026-11-29.

## Commands

Calibration smokes (4 pairs):

```
python -B scripts/v22_long_horizon_ab.py --exe target/debug/source_harness.exe \
  --smoke --workers 4 --context-window 7000 --out ./tmp-v22-ab-smoke
```

Full 20-pair runs (repeat `--out` for each repeat):

```
python -B scripts/v22_long_horizon_ab.py --exe target/debug/source_harness.exe \
  --workers 4 --context-window 7000 --out ./tmp-v22-ab-7000
python -B scripts/v22_long_horizon_ab.py --exe target/debug/source_harness.exe \
  --workers 4 --context-window 8000 --out ./tmp-v22-ab-8000-r2
```

`summary-ab-sweep.json` pools every run above; `summary-ab-7000.json` and
`summary-ab-8000.json` are the untouched per-run outputs, with
`provenance-*.json` and `cases-ab-7000.jsonl.gz`.

## Measurement notes

Two gaps were found while running the suite and fixed before the numbers above:

1. The gateway reports `usage.input_tokens_details.cached_tokens`, but
   `UsageMetrics` dropped it. It is now parsed into
   `cached_input_tokens` (see `src/transport/sse.rs`).
2. The out-of-band handoff note turn was not journaled at all, so any
   accounting based on `model_response` undercounted arm B. `handoff` events
   now carry `note_usage {input_tokens, cached_input_tokens, output_tokens,
   total_tokens}`, and `scripts/v22_long_horizon_ab.py` sums it additively into
   the `*_with_notes` fields.

Without both fixes, arm B's bill looked 6-8 points cheaper than it is.

## The handoff note turn and the prompt cache

The note turn deliberately sent `tools: []` so the model could not call a tool
while writing its JSON summary. That choice costs cache: the static prefix
(instructions + tools) differs from the main loop, so the conversation prefix
no longer matches.

| window | note input tokens | note cache hit | main-loop cache hit |
| --- | --- | --- | --- |
| 6000 | 99,147 | 20.4% | 79.5% |
| 7000 | 316,344 | 26.7% | 81.5% |
| 8000 | 234,512 | 25.9% | 82.7% |
| 10000 | 57,334 | 28.1% | 86.4% |
| 12000 | 30,727 | 4.2% | 88.3% |

The note turn costs about 5,100-5,330 input tokens per handoff at these
windows (roughly 0.75x the window, since it fires at 65-82%), and only a
quarter of that is cached. At 128k the same effect would make each handoff
note a ~83k-token mostly-uncached request.

## Token savings are not savings on the bill

The headline metric charges every input token the same. But 89% of arm A's
tokens are cache reads, 81.5% of arm B's main-loop tokens are, and only 26.7%
of B's note tokens are. If a cache read costs 1/10 of a miss (DeepSeek list
pricing), effective spend is `input - 0.9 * cached`:

| window | A effective | B effective | delta |
| --- | --- | --- | --- |
| 6000 | 165,470 | 241,729 | +46.1% |
| 7000 | 636,421 | 818,067 | +28.5% |
| 8000 | 491,633 | 610,901 | +24.3% |
| 10000 | 152,048 | 205,868 | +35.4% |
| 12000 | 144,804 | 202,001 | +39.5% |

At these windows the feature reduces tokens and increases billed work. Two
effects cause it: the note turn is a mostly-uncached full-context request, and
every epoch restarts the prefix cache, so the fresh epoch pays full price until
it warms up again. The corpus tasks are too short for the saved context to
amortise either effect.

The break-even condition scales with the window. At 128k a handoff fires near
83k tokens: the note turn is worth roughly `0.75 * window` at ~25% cache, about
64k full-price tokens, while each later round saved is worth about
`window * (0.11 + 0.89 * 0.1)` = 16.5k. That needs four rounds of post-handoff
work to break even. With a cache-friendly note turn (~85% hit) the note falls
to about 19.6k and break-even arrives after roughly one round.

## Reading of the data

- In token counts, watermark handoff pays only when it actually fires several
  times. At 12000 only four handoffs happened across the twenty B cases, and B
  is 19.81% worse: the note turn is paid, no rounds are saved. At 10000 it is
  break-even. The useful band in this corpus is 6000-8000.
- At 6000 the mechanism still passes, but the note turn is paid 19 times for a
  smaller win, one handoff degraded, and wall time doubles. 7000-8000 is the
  sane band for these ~2-8k-token tasks.
- In billed work (`input - 0.9 * cached`) no window is positive; the smallest
  loss is 24.3% at 8000. The token win is real but it is a win in tokens that
  were cheap to read, paid for with tokens that are expensive to read.
- The shapes that token-benefit are the ones whose context grows: multi-module
  and bug-hunt. `deadend-recovery-long` never crosses the watermark (peak
  ~2.4k), so its six handoffs are pure note-turn cost and it shows -4.87%.
- Savings are not from shorter answers: peak input at 8000 drops from 10,343
  to 9,569 max, while mean main-loop requests rise slightly (8.3-8.9 for A,
  8.65-10.0 for B). The extra rounds are consistent with a fresh epoch
  re-reading files it no longer remembers; that was not separately
  instrumented.

## Recommendation

Keep the 65/82 defaults, but do not cite this run as evidence that handoff saves
money. On this corpus it saves 21-24% of input tokens and loses 24-46% of
effective spend. The corpus tasks are 2-8k tokens, so they cannot exercise the
regime the feature exists for: at 128k a soft handoff replaces a context that
would have been paid round after round, and the arithmetic above says it breaks
even after about four rounds.

The one change worth making before wide use is the note turn's cache strategy:
send the note turn with the same `tools` array as the main loop and without
`tool_choice`. That keeps the static prefix identical, and the note turn then
rides the main conversation prefix at the main loop's ~90% cache hit instead of
~25%, cutting its effective price by about 4x. The addendum below measures that
change and a 64K endurance run where the feature finally pays.


## Addendum: cache-friendly note turn and a 64K endurance run

The paragraph above was measured on 2026-11-29, after the first report.

### Note turn

`tools: []` was replaced with the main loop's own definitions. The first
variant also set `tool_choice: "none"`, but a direct probe showed this gateway
drops the tools array upstream when that flag is present: the same prompt
reports 307 input tokens with tools and 53 without, and `tool_choice: "none"`
returned the 53-token form. The prefix missed anyway, so the flag was dropped
and the prompt's "do not call tools" instruction is the only guard.

| note turn | note input | note cached | note hit | effective delta vs A |
| --- | --- | --- | --- | --- |
| `tools: []` (4 pooled 7K runs) | 316,344 | 84,464 | 26.7% | +28.5% |
| `tools` + `tool_choice: none` | 85,180 | 28,032 | 32.9% | +26.1% |
| `tools` only | 85,857 | 80,128 | 93.3% | +0.9% |

The last row is one 20-pair 7K round (`summary-ab-7000-tools.json`): A 720,924
input tokens, B 530,182, 14 handoffs, 0 degraded, 20/20 in both arms with the
same checks and protected files as every earlier round. Effective spend at 7K
moves from +28.5% to within noise of zero; a 7K window is too small for the
feature to win, which is what the endurance case tests.

### Endurance case at 64K

`scripts/v22_endurance_case.py` builds 44 modules of about 4.9 KB. Every module
opens with `# NEXT:` and `# CODE:`; the chain forces one sequential read per
module, so context growth is measured rather than assumed. Arm A never hands
off and peaks at 112,539 input tokens (slightly above the 60-100K target). Arm
B runs the same task with `--context-window 64000`, i.e. hard handoff at 52.5K.

| metric | A no handoff | B 64K |
| --- | --- | --- |
| passed | 1/1 | 1/1 |
| input tokens | 2,675,996 | 1,269,973 |
| peak input tokens | 112,539 | 54,932 |
| handoffs | 0 | 2 (0 degraded) |
| note input / cached | - | 114,822 / 109,568 (95.4%) |
| cache hit | 95.7% | 90.9% |
| epoch prefix exact | - | 46/46 |
| wall seconds | 86.4 | 75.7 |
| effective spend | 370,153 | 246,734 (-33.3%) |

Token saving is 52.5% (48.3% counting the handoff notes). With the note turn
fixed, the endurance run is where the feature pays: a cache read costs one
tenth of a miss, and even though each epoch restarts the prefix, arm B's second
epoch never re-reads the first half of the chain. No exec calls were used, no
protected files were touched, and every post-handoff check still passed.

Reproduce:

```bash
python -B scripts/v22_endurance_ab.py --exe target/debug/source_harness.exe \
  --context-window 64000 --max-turns 70 --out ./tmp-v22-endurance-64k
```

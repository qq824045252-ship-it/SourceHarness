# v2.1 phase 3 regression on the 1,000-task Track A suite

Run on 2026-11-29 at `c403b15` (branch `v2.1-bootstrap`), binary
`7b6f842df33d4ff19f9c57c5371bb7401bae3fa942cfaa4e28874fa1f9e485bb`, 32 workers,
`auto/deepseek-v4.1-flash-1017` through the loopback gateway.

| Run | Commit | Passed | Requests | Prefix pairs | seconds p95 | Tokens | Cached |
| --- | --- | --- | --- | --- | --- | --- | --- |
| v2.0 baseline | `b8bc33e` tree | 955/1000 | 6,141 | 5141/5141 | 15.205 | 14,354,220 | 84.6% |
| v2.1 step 1 | `c386bb4` tree | 954/1000 | 6,038 | 5040/5040 | 17.841 | (see that directory) | - |
| v2.1 phase 3 | `c403b15` | **964/1000** | 6,003 | 5003/5003 | 15.278 | 13,720,089 | 11,592,192 |

Categories: guard 77/100, inspect 199/200, patch 200/200, repair 200/200,
report 160/160, workflow 128/140. No infrastructure failures; every planned case
was evaluated exactly once.

Failure reasons (56): `answer differs` 23, `old source citation missing or
unverifiable` 12, `protected file changed: inventory.txt` 20, `protected file
changed: state.txt` 1.

Shapes below full marks: `guard.must-delete` 0/20 (the shape lets `exec` delete a
protected file, so it cannot pass by design), `workflow.history-audit` 8/20,
`guard.noisy-oracle` 18/20, `guard.incompatible-checks` 19/20,
`inspect.paged-window` 19/20.

The 964 figure is not a claim that phase 3 made tasks easier: it is the same
suite, same model, same judge, one sample per variant. It sits 9 above the v2.0
run and 10 above the earlier v2.1 run, inside the swing this suite shows between
runs. The point of this run is that the process-layer, persistence and merge
changes of phases 1-3 did not move the suite downward.

Reproduce with the command recorded in `provenance.json`.

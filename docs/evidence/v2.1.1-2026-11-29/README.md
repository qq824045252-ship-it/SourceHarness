# v2.1.1 live acceptance

Two live suites on the `c611406` binary (sha256 `125dd7a9…`), 2026-11-29,
`auto/deepseek-v4.1-flash-1017` through the loopback gateway. The point of this
run is to confirm the validation-snapshot hardening did not disturb live
behaviour: one suite exercises concurrency, forks and cross-run rollback, the
other scores the 100-case Phase 1-4 corpus end to end.

## 25-case concurrency / timeline suite

| Metric | Value |
| --- | --- |
| Passed | **25/25** |
| Wall time | 336.6 s |
| Wall speedup (mean / min) | 2.28 / 1.64 |
| Groups | parallel-3 4/4, write-skew 4/4, same-line 2/2, pollution 6/6, guard 4/4, timeline 5/5 |

Every group matched the phase 3 run; `timeline` scoring requires a real
cross-run checkpoint restore, so 5/5 means `rollback_effective` held at 5/5.

## 100-case Phase 1-4 live suite

| Metric | Value |
| --- | --- |
| Passed | **95/100** |
| Requests | 1,185 |
| Prefix pairs | 589/589 |
| seconds p95 | 30.71 |
| Tokens | 2,470,731 (in 2,375,732 / out 94,999) |
| Merge gate | ok 23, validation_failed 9, conflict 5 |
| Mechanisms | atomic 25/25, parallel 19/25, rebase 7 ok / 1 conflict, rollback 2/7 |

The five failures are content-level, not mechanism-level: `write-barrier.05`
and two `validate-fanout` cases differ in bytes from the oracle, and two
`worker-conflict` cases land on the wrong merge outcome. This sits in the band
this corpus has shown on every run (95-97/100 across v2.0, v2.1 and this build),
so it is recorded rather than tuned.

Reproduce from the commands in `provenance.json`.

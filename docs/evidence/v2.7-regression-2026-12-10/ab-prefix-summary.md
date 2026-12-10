# Phase 3 paired A/B

- model: `auto/deepseek-v4.1-flash-1017`
- tasks: 100 (stride 10)
- baseline: `C:\Users\servi\Documents\GitHub\SourceHarness\target\ab\baseline.exe`
- candidate: `C:\Users\servi\Documents\GitHub\SourceHarness\target\ab\candidate.exe`

| metric | baseline | candidate | delta |
| --- | ---: | ---: | ---: |
| pass rate | 100/100 (100.0%) | 100/100 (100.0%) | +0.00 pp |
| mean turns | 3.72 | 3.68 | -0.04 |
| read/exec | 4.03 | 3.64 | - |
| effective cost | 456798 | 442147 | -3.21% |
| wall time | 1074.4s | 1046.0s | - |

Gate: pass rate >= -0.5 pp and cost <= +2%. **KEEP**

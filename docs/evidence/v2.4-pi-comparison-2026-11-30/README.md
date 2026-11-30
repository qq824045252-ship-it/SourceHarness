# SourceHarness vs `pi` 同题对比（v2.4，2026-11-30）

## 目的与方法

同一网关（`http://127.0.0.1:3425/v1`）、同一模型（`auto/deepseek-v4.1-flash-1017`）、同一份工作区初始文件、同一个最终 checker，比较两套 agent 在长程单 agent 任务上的成本与速度。

- 题库：`scripts/v23_overnight_cases.py` 的 1000 题里，只有 400 个 `handoff.*` 题是单 prompt 的（`mode=agent`）。另外 600 个 `orch.*` 题的 prompt 为空，工作内容在 `plan.workers[].prompt`，pi 没有等价的并发合流/合并语义，**不参与本轮对比**。
- 抽样：每个 shape（chain-endurance / pipeline-soft / log-forensics / schema-migration）取前 25 题 = 100 对，`--workers 20`，单题超时 600 s。
- 两臂命令见 `scripts/v24_pi_runner.py`：
  - SH：`source_harness agent --checks checks.json --events jsonl --model ... --effort low --max-turns <case> --context-window <case> --prompt ...`
  - pi：`pi -p --mode json --provider magpie --model ... --thinking low --no-session --no-context-files --no-extensions --no-skills --no-prompt-templates --no-mcp --offline --tools read,bash,edit,write -- <prompt>`
- pi 的 prompt 加了环境说明：把每个 `validate(check='X')` 映射成 `python -B <checker> <spec-X.json>`，通过它的 bash 工具执行；判定口径与 SH 相同（最终 checker、保护文件、最终 JSON 完全匹配）。
- 记账口径：pi 的 `usage.input` 是**未缓存**输入，`usage.cacheRead` 是缓存命中，本文件统一记 `input = input + cacheRead`，与 SH 的 total prompt 可比；`effective_cost = input - 0.9 * cached`。

## 总体（100 对，20 并发，600 s 超时）

| 指标 | SourceHarness | pi |
| --- | ---: | ---: |
| 通过 | **100/100** | **31/100**（56 超时 + 13 缺产物） |
| 输入 token（total prompt） | 3,211,257 | 6,395,906 |
| 其中缓存命中 | 2,570,496（80.05%） | 5,650,432（88.34%） |
| 输出 token | 120,191 | 130,346 |
| 总 token（输入+输出） | 3,331,448 | 6,526,252 |
| 轮数（模型响应） | 1,065（10.65/题） | 665（仅 44 个完成题计入） |
| 墙钟合计 | 2,605 s | 39,652 s（含 56×600 s 超时） |
| 墙钟 p50 / p95 | 21.4 s / 81.0 s | 600.1 s / 600.4 s |
| effective cost | 897,811 | 1,310,517 |

pi 有 56 题在 600 s 内没有返回（被 kill，token 记账为 0），所以 `all_100` 的 pi 列**低估**了真实消耗；能直接比的是两臂都跑完的 44 对。

## 同为「跑完」的 44 对（like-for-like）

| 指标 | SourceHarness | pi | 倍数 |
| --- | ---: | ---: | ---: |
| 通过 | 44/44 | 31/44 | — |
| 输入 token | 1,336,941 | 6,395,906 | **4.78×** |
| 缓存命中率 | 80.45% | 88.34% | +7.9 pp |
| 未缓存输入 | 261,357 | 745,474 | 2.85× |
| 输出 token | 49,959 | 130,346 | 2.61× |
| 总 token | 1,386,900 | 6,526,252 | 4.70× |
| 轮数/题 | 10.23 | 15.11 | 1.48× |
| 墙钟 p50 | 19.7 s | 81.4 s | 4.1× |
| 墙钟 p95 | 35.1 s | 450.6 s | 12.8× |
| effective cost | 368,915 | 1,310,517 | **3.55×** |

分 shape（仅按完成题配对）：

| shape | 配对 | 输入倍数 | 轮数 SH/pi | 墙钟均值 SH/pi |
| --- | ---: | ---: | ---: | ---: |
| chain-endurance | 10 | +364% | 10.6 / 21.2 | 17 s / 95 s |
| pipeline-soft | 11 | +230% | 13.8 / 13.0 | 29 s / 178 s |
| log-forensics | 10 | +424% | 8.6 / 11.2 | 33 s / 109 s |
| schema-migration | 13 | +580% | 8.2 / 15.2 | 18 s / 156 s |

## 速度：并发退化不是单纯「模型慢」

单 worker 顺序跑同一题时 pi 并不慢：`chain-endurance.000` 59 s / 9 轮，`pipeline-soft.000` 43 s / 11 轮。但在 20 并发下 pi 的 p50 直接顶到 600 s 超时——它的每次请求上下文是 SH 的 3–5 倍（不折叠、不交接、历史单调增长），并发时网关排队被放大；SH 同样 20 并发仍然 p50 21 s。

## 失败形态

- pi 31 个完成但判负的题里，13 个是最终 checker 打不开产物（缺 `result.txt`/`answer.txt` 一类），不是格式问题；56 个是 600 s 超时，均无 token 记账。
- SH 100/100 全部通过，包括最终的严格 JSON 匹配。

## 结论

- 同模型、同题、同并发下，SH 的 token 效率约为 pi 的 **4.8×**（effective cost 3.6×），墙钟约 **5.8×**（p50 4.1×），轮数 1.5×，缓存命中反而低 7.9 pp——SH 的缓存优势来自「折叠+交接重置」，它的 prefix 更小，绝对未缓存量只有 pi 的 35%。
- pi 的缓存命中更高但上下文总量太大，抵消了命中率优势；20 并发下它的吞吐瓶颈从「token 数」变成「单请求 prefill 时长」。

## 复现

```bash
cargo build --release
python -B scripts/v24_pi_runner.py --arm both --per-shape 25 --workers 20 --timeout 600 --out ./tmp-pi-100
python -B scripts/v24_pi_runner.py --arm pi --per-shape 1 --workers 1 --timeout 900 --out ./tmp-pi-solo
```

原始数据：`summary.json`、`cases.jsonl.gz`、`provenance.json`。`cases.jsonl.gz` 同时包含 100 对主跑与 2 条单 worker 样本。

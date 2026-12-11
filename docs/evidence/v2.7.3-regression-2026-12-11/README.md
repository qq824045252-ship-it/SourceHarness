# v2.7.3 回归证据（2026-12-11）

## 结论

- **确定性语料 1000/1000 通过**（15 组全绿），补上了 v2.7.2 被中断的评测缺口
  （12-11 trace 里 b2 被杀、`tmp-eval-v272/` 无 summary）。
- 全套门禁通过：clippy `-D warnings`、`cargo test --workspace --all-targets`
  **272 passed / 3 ignored / 0 failed**、仓库不变量 ok、Python 单测 38 pass（6 skipped）。
- 这是**第一次通过 exe-staging helper 跑完的完整语料**：评测从私有临时目录的
  字节相同副本启动，与 cargo 重链接 `target/` 不再互锁（12-11 os error 32 事故的根治验证）。

## 口径

- 提交：`22d707b`（main），二进制 SHA-256 见 `provenance.json`（构建于提交前一刻的同内容工作树）。
- 语料：`scripts/harness_tasks.jsonl`（SHA-256 与 v2.7 证据一致，同题库可比）。
- 命令：`python -B scripts/eval_tool_event_tree.py --exe target/debug/source_harness.exe --out tmp-eval-v273 --workers 4`。
- 脚本化网关（无 live 模型）；原始 `results.json` 按仓库卫生规则留在本地
  `tmp-eval-v273/`，不入库。

## 本轮改动与验证对应

| 改动 | 验证 |
| --- | --- |
| eval 脚本 staging（10 个入口） | `test_eval_exe.py` 字节相同/脱离原路径；本轮 1000 题全程走 staging |
| `pipeline_stage_failures` | 纯过滤函数 6 用例 + builtin 管道 plumbing + receipt 透出（status/guard 不变） |
| `EXEC_SUITE_PIPE` 预检拒绝 | 12 形态窄检测（含 `grep` 中间段、链式/引号负例）+ spawn 前拒绝 + 逃生参数 |
| JOB_STARTED 警示 | 双向 target/ 争用 + 缓冲尾段提示，纯附加不拒绝 |
| guard 进展豁免 | changed 非空的失败 exec 不计 stall；空 changed 仍计 |
| INVALID_ARGUMENT / job 上限 | 指认字段与范围；`JOB_WAIT_MAX_SECONDS` 单一来源 |

## 未完成项

- **live 1000 回归**：需要网关凭据，本轮未跑；基线为 v2.4 的 996/1000。
- **套件管道 A/B**：`EXEC_SUITE_PIPE` 以窄形态拒绝为默认上线；与"纯警示"臂的
  配对 live A/B 仍开放（见 `reports/sourceharness-v2.7.2-analysis-2026-12-11.md`
  第四、六节），不达标可按既有 A/B 门禁回退。

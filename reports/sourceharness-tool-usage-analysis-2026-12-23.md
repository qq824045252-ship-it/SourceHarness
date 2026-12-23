# SourceHarness 工具调用明细导出与工具取舍分析（2026-12-23）

> 数据源：本机全部 `**/.sourceharness/sessions/*/session.db`（19 个含数据的 workspace 根，29 个非空会话，284 个 run，7,223 次 `tool_attempt`）。
> 导出时间：2026-12-23 21:00 CST 左右。包含 `gurnard:acp-05`（当前会话）截至导出时的部分调用；剔除它后结论排序不变（exec 70.65%、read 15.65%、edit 11.06%、write 1.93%、job 0.54%、skill 0.17%）。
> 明细导出目录：`reports/tool-calls-2026-12-23/`（被 `.gitignore` 的 `reports/tool-calls-*/` 忽略，共 92 个文件、37.7 MiB）。每个 workspace 根一个子目录，含每会话 `<name>.jsonl`、合并 `all.jsonl`、`all.csv`、`summary.md`。行字段包含 `session/run/round/seq/time_utc/tool/operation/call_id/args/args_raw/status/code/exit_code/elapsed_ms/result_ref/source/guard/preview` 及对应 receipt 字段。

## 1. 工具使用排行

| 工具 | 调用数 | 占比 | 使用会话 | 使用 run | 错误数 | 错误率 | 结论 |
|---|---:|---:|---:|---:|---:|---:|---|
| `exec` | 5,123 | 70.93% | 29/29 | 282 | 282 | 5.50% | 不可删；命令/测试/构建主入口 |
| `read` | 1,114 | 15.42% | 26/29 | 141 | 9 | 0.81% | **不是最少；第二常用，不可删** |
| `edit` | 794 | 10.99% | 22/29 | 118 | 69 | 8.69% | 不可删；精确修改主入口 |
| `write` | 137 | 1.90% | 16/29 | 41 | 4 | 2.92% | 保留（新建文件/整体替换） |
| `job` | 43 | 0.60% | 8/29 | 21 | 5 | 11.63% | 保留（后台命令 wait/poll/kill） |
| `skill` | 12 | 0.17% | 7/29 | 9 | 2 | 16.67% | 保留（Agent Skills 入口） |
| `validate` | 0 | 0% | 0/29 | 0 | — | — | 未配置 checks 时本来就不暴露（29 个会话 validation 配置全为空） |
| `rollback` | 0 | 0% | 0/29 | 0 | — | — | 始终暴露但模型 0 次调用；用户 TUI 回滚走 serve 信号 |

没有 MCP 工具或其它自定义工具调用。`skill` 的 12 次中 10 次成功、2 次 `UNKNOWN_SKILL`（`docx-git` 在该环境不可用）。

## 2. 最少使用的工具逐个判断

- **`skill`（12 次）**：0.17% 只是“技能只在少数会话可用/适用”的结果（仅 7/29 会话有调用；22 个会话根本没调用）。它是 Agent Skills 的唯一入口，删除等于去掉整个 skills 能力（`docx-git`、`wordcraft`、`orca-computer-use` 等都走它）。**不建议删。**
- **`job`（43 次：wait 35、poll 6、list 1、kill 1）**：只在 `exec background=true` 后使用；每次覆盖的是长构建/测试/挂起命令。删除会让长任务只能阻塞在 `exec` 里（或失去并行/取消能力），与 600s 超时保护冲突。**不建议删。**
- **`write`（137 次，16 个会话）**：4 次错误全是 `INVALID_PATH`（模型试图写 `/tmp` 或工作区外，属正确拒绝）。用于新建文件、整文件替换、带 paths 的批量 changeset；`edit` 要求 `old_text` 锚点且面向已有文件，删除 `write` 会迫使模型用 `exec` heredoc/重定向，绕过路径契约、快照和字节校验。**不建议删。**
- **`read`（1,114 次，15.42%）**：**不是“用的最少”，是仅次于 exec 的第二常用工具**，26/29 个会话都在用。其调用构成（可重叠）：
  - 带行/字节范围读取：564 次
  - 图片视觉读取（.png/.jpg/.webp）：228 次（PulseScope 182、ponyfish 16、lancetfish 14 等，UI 验证场景）
  - 普通整文件读取：258 次
  - `result_ref` 结果回读：32 次
  - `paths` 批量读取：25 次
  - 目录列表：9 次；`:pattern` 搜索：7 次；`history=true`：6 次；`force`：8 次
  - 9 次错误（0.81%）：3 FILE_NOT_FOUND、2 INVALID_PATH、1 INVALID_ARGUMENT、1 INVALID_RANGE、1 SOURCE_MISMATCH、1 RESULT_NOT_FOUND，多为模型给错路径/参数，不是工具缺陷。
  删除 `read` 会把文件检查全部推回 `exec` 的 `cat/sed/rg/find`：失去精确行号/换行符/修订版本去重、批量读、图片多模态、result_ref 回读与 history 能力，还会提高扫描守卫触发率。**明确不能删。**

## 3. 错误构成（371 = 5.14%）

- `EXEC_FAILED` 200 次（2.77%）：测试/构建/脚本自身失败，属任务红绿循环。
- 守卫/路径 90 次（1.25%）：`EXEC_SUITE_PIPE` 44（新的最大摩擦，集中在 `cargo test | tail`）、`EXEC_IGNORED_DIRECTORY` 30、`INVALID_PATH` 13、`EXEC_BROAD_SCAN` 3。
- 编辑/模型参数 62 次：`TEXT_NOT_FOUND` 23、`INVALID_ARGUMENT` 16、`REVISION_CONFLICT` 10、`NO_OP_EDIT` 7、`AMBIGUOUS_MATCH` 4、`OVERLAPPING_EDITS` 2。
- 超时/取消 9 次：`EXEC_TIMEOUT` 6、`EXEC_CANCELLED` 3。
- 其它 10 次：read 的 7 次（见上）+ `UNKNOWN_SKILL` 2 + exec `INVALID_ARGUMENT` 1。

按天看：12-22 总计 5.19%（非任务错误 3.00%），12-23 3.92%（非任务 2.07%）；3.1.1 之后没有看到工具层回归。`read` 使用量反而在增长（12-23 单日 608 次），主要来自 UI 截图验证任务的图片读取。

## 4. 建议

1. 不要根据调用次数删 `read`；它是第二常用、错误率最低的核心工具。
2. `skill` / `job` / `write` 虽然次数少，但分别承担不可替代的能力入口（技能加载、后台任务控制、整文件写入），也不建议删。
3. 若目标是精简模型可见的 schema，唯一值得单独评估的是 `rollback`：它始终暴露却在 7,223 次调用里 0 次被模型调用（TUI 用户回滚走 `serve` 信号，不依赖这个模型工具定义）。但它是 guard 文案里的安全网，删除只省 schema token，风险大于收益，建议先保留观察。
4. `validate` 的 0 次是因为这批会话没有任何一个配置了 validation checks，不能作为“没人用”的依据。

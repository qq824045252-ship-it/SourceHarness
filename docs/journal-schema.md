# Journal Schema（`events.jsonl` 正式契约）

版本基准：`source_harness 2.8.0`。本文是模型与外部工具解析会话日志的契约文档；
实现出处用「符号 + 文件」标注，不引用行号。权威实现：`src/session/journal.rs`
（`Event` / `Journal::append` / `Journal::artifact` / `put_blob`）。

## 1. 会话目录

```text
<workspace>/.sourceharness/sessions/<name>/
├── events.jsonl    # 追加式事件日志，唯一事实来源
├── blobs/          # 内容寻址存储：文件名 = 内容的 SHA-256（64 位小写 hex，无扩展名）
├── meta.json       # 会话元数据（标题、创建时间等）
├── inbox.jsonl     # :steer 注入队列
└── session.lock    # 会话锁（勿递归扫描，见 §6）
```

## 2. 事件信封

每行一个 JSON 对象（`journal.rs` 的 `Event`）：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `seq` | int | 1 起递增，等于行号；`result_ref` 的 `rN` 即指向 `seq=N` 的 artifact 事件 |
| `ms` | int | Unix  epoch 毫秒 |
| `run` | int | 第几次 run（`--resume`/`--continue` 递增） |
| `kind` | string | 事件类型，见 §4 |
| `data` | object | 类型专属载荷 |

**不是所有事件都有 `round`**：`round` 只出现在工具/模型轮次相关事件的 `data` 里
（如 `tool_attempt`、`tool_result`、`model_request`）；`user`、`handoff`、`paused`
等没有。解析时永远用 `data.get("round")`，不要假设键存在。

## 3. 内联文本 vs blob 引用（最容易踩的坑）

`data` 里的字符串字段分两类，**必须区分**：

- **blob 引用**：64 位小写 hex（`is_sha256_hex`），是 `blobs/<hash>` 的文件名。
  例如 `tool_attempt.data.arguments`、`model_request.data.input`、
  `exec_receipt.data.streams.stdout/stderr`、`tool_result.data.output/model_output`。
- **内联文本**：其余字符串（如 `preview`、`reason`、`label`、`command`）直接就是
  内容，**不是**哈希，不要拿去拼 `blobs/` 路径。

判定规则：`len == 64 && 全部为 [0-9a-f]` 才按 blob 处理。读取用
`Journal::get(hash)`；外部脚本直接读 `blobs/<hash>` 文件并容忍缺失（§5）。

## 4. 事件类型（kind）清单

按因果顺序分组（完整集合以 `Journal::append` 调用点为准）：

| 组 | kinds | 关键 data 字段 |
| --- | --- | --- |
| 输入 | `user` | `text`；`workspace_revision_at_start`（本次 run 开始时的快照 revision，空串表示本会话已停用快照）；`workspace_checkpoint_notice`（仅在停用快照时出现，说明停用原因，重开会话后据此恢复提示）；恢复时带 `continuation`（`run`/`round`/`outputs`/`correction`/`carry_steering`） |
| 模型 | `model_request` | `round`、`input`（blob 引用，完整请求前缀） |
| | `model_response` / `model_partial` / `model_error` / `model_rejected` | `round`、usage、错误信息 |
| 工具 | `tool_attempt` | `operation`（如 `1.2.1`）、`round`、`call_id`、`name`、`arguments`（blob 引用） |
| | `tool_result` | `operation`、`attempt`（= attempt 事件 seq）、`round`、`name`、`output`（完整回执 blob）、`model_output`（模型实际看到的文本 blob）、`status`、`code`、`elapsed_ms`、`guard`、`live_observation`、可选 `read_range`/`live_observations` |
| 变更回执 | `edit_intent` / `edit_receipt`、`changeset_intent` / `changeset_receipt`、`changeset_recovery` | `operation`、`status`、`revision`、路径与 diff |
| 执行 | `exec_intent` / `exec_receipt` | `operation`、`command`/`argv`、`read_only`、`before_workspace_revision`、`workspace_revision`、`changed`、`exit_code`、`streams`（blob 引用）、`preview`（内联）、`result_ref`、`total_bytes`、可选 `pipeline_stage_failures`（v2.7.3：被末段 exit 0 掩盖的失败管道段，`[{command, exit_code}]`，仅同步 mini_shell 后端——background job 与 Git Bash/cmd/sh fallback 拿不到逐段退出码，恒为空） |
| 后台 | `job_started` / `job_finished` / `job_nudge` | `job_id`（`b1`…）、`label`、`timeout_seconds`、`read_only` |
| 验证/回滚 | `validation_intent` / `validation_receipt`、`rollback_intent` / `rollback_receipt` | `check`、`passed`、`from`/`target`、`paths` |
| 产物 | `artifact` | `result_ref`（`r<seq>`）、`source`、`revision`（blob 引用）、`bytes` |
| 控制 | `handoff` / `handoff_skipped`、`paused`、`steer`、`progress_nudge`、`merge_receipt` | 交接 seed、暂停原因、注入文本 |

`run_start` / `run_end` / `turn_start` / `turn_complete` / `notice` 是 **observer 事件**
（`src/session/events_out.rs`，供 TUI/stdio 消费），**不写入 journal**；
journal 里 run 的边界由 `user`（含 continuation）与 `paused`/`handoff` 推断。

`notice`（`level`、`text`）也是 observer 事件，承载会话级提示，例如
“本会话已停用回滚快照”。它必须走这条通道：kernel 的 stderr 到不了 TUI 界面，
TUI 把 `notice` 渲染成一条 `⚠` system 行。

## 5. prune 后的可回放边界

`session prune`（`src/session/manage.rs` 的 `prune_sessions` /
`prune_model_request_blobs`）：

- `--prune-requests`：删除**旧的** `model_request.input` 全前缀快照 blob，
  只保留最新若干份；被其他事件引用的哈希永不删除。
- `--gc-blobs`：回收无任何存活记录引用的 blob，范围是工作区级
  `.sourceharness/blobs` **和**每个未锁定会话的 `sessions/<name>/blobs`。
  可达集由全部会话的 `events.jsonl`、`branch.json`、`orch-*` worker 根的
  `worker.json`（`base_revision`），以及这些记录引用的 manifest 展开而成；
  构建可达集是 **fail-closed** 的：任一 journal / branch / worker 记录 /
  可达 manifest 读或解析失败，整轮 GC 中止且**不删除任何文件**。
  GC 全程持有 `.sourceharness/workspace.lock`（`lock::GC_WAIT`），所以要在没有
  会话运行时执行；`--dry-run` 在锁被占用时仍会跑，但只作参考（会打一行提示）。
  `orch-*` worker 目录只参与可达集计算：worker 可能只持自己目录的锁，主仓 GC
  不会删除 worker 自己的 blob。

删除会话仍然会立刻释放该会话本地的 `blobs/`。`--gc-blobs` 处理的是已经没有任何
存活会话/分支/worker 记录指向的残留 —— 典型来源是检查点被中断：blob 已经写入，
而引用它的 `user` 事件从未追加。

快照复用 `.sourceharness/stat-cache.json`（`len` + `mtime` → hash）时不会复用一个
已被回收的 hash：`Journal::retains` 要求 blob 仍在，否则重新读取并写入。
因此 gc 之后不可能出现“清单声称有内容、回滚却取不到”的记录。

因此 **prune 之后 `model_request.data.input` 可能指向已删除的 blob**。
解析器必须容忍 `FileNotFoundError`（跳过并计数，不要崩溃）；恢复/回放不依赖
这些旧请求体（checkpoint 由 response 与 tool_result 重建）。
`tool_result.data.output/model_output` 与 `exec_receipt.streams` 不受
`--prune-requests` 影响。

官方导出工具：`scripts/export_tool_calls.py`（已处理缺失 blob 与内联/引用区分），
优先用它而不是手写解析。

## 6. 解析注意事项

- `.sourceharness/` 与 `*.lock` 是保留路径：`grep -r` / `find` 递归扫描会撞
  `Device or resource busy`（Windows 锁文件），exec 的 ignored-directory
  防护会拦截大部分形态；外部脚本请显式排除。
- 事件按 `seq` 全序；同一 `operation` 的 intent/receipt 配对靠 `operation` 字符串。
- `tool_result.data.guard` 为 null 表示未触发守卫候选；非 null 时含
  `kind`/`state`/`count`/`fingerprint`/`stall`（`src/session/guard.rs`）。
- 导出自指盲区：导出命令自身的 `tool_attempt` 已落盘、但 `tool_result` 在导出
  之后才写，所以导出文件里最后一条调用可能没有回执——这是固有时序，不是丢事件。

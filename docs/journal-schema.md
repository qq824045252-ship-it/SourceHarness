# Journal Schema（`session.db` 正式契约）

版本基准：`source_harness 3.1.3`。本文是模型与外部工具解析会话日志的契约文档；
实现出处用「符号 + 文件」标注，不引用行号。权威实现：`src/session/journal.rs`
（`Event` / `Journal::open` / `Journal::append_with_blobs` / `Journal::artifact` / `Journal::put`）。

## 1. 会话目录与 SQLite 引擎

```text
<workspace>/.sourceharness/sessions/<name>/
├── session.db      # 单会话 SQLite 数据库（WAL 模式），events + blobs 唯一事实来源
├── meta.json       # 会话元数据与事件计数摘要缓存（标题、置顶、归档等）
├── inbox.jsonl     # :steer 注入队列
└── session.lock    # 会话写者互斥锁（勿递归扫描，见 §6）
```

每个会话独立持有 `session.db`（不做全工作区共享库），保持单会话失败域隔离；删除会话即删除整个目录并立刻回收磁盘空间。

连接初始化 PRAGMA：
- `PRAGMA journal_mode = WAL;`（内核单写 + TUI/历史/导出无锁并发只读）
- `PRAGMA synchronous = NORMAL;`
- `PRAGMA busy_timeout = 5000;`

核心两张表：

```sql
CREATE TABLE IF NOT EXISTS events (
    seq   INTEGER PRIMARY KEY,
    run   INTEGER NOT NULL,
    kind  TEXT    NOT NULL,
    ts_ms INTEGER NOT NULL,
    data  TEXT    NOT NULL
);

CREATE TABLE IF NOT EXISTS blobs (
    hash  TEXT PRIMARY KEY,
    bytes BLOB NOT NULL
);
```

- `blobs` 通过 `INSERT OR IGNORE` 天然内容寻址去重（`hash` 为内容的 64 位小写 SHA-256 hex）。
- `Journal::artifact` 与事件+快照写入封装在单次 `BEGIN IMMEDIATE ... COMMIT` 事务中，崩溃或失败自动回滚，从根源消灭孤儿 blob。

## 2. 事件信封

`events` 表每行对应一条 `Event`（`journal.rs`）：

| 列 | 类型 | 说明 |
| --- | --- | --- |
| `seq` | INTEGER | 1 起连续递增主键；`result_ref` 的 `rN` 即指向 `seq=N` 的 `artifact` 事件 |
| `run` | INTEGER | 第几次 run（`--resume`/`--continue` 递增） |
| `kind` | TEXT | 事件类型，见 §4 |
| `ts_ms` | INTEGER | Unix epoch 毫秒（序列化为 JSON `Event` 时字段名为 `ms`） |
| `data` | TEXT | JSON 对象字符串，类型专属载荷 |

**不是所有事件都有 `round`**：`round` 只出现在工具/模型轮次相关事件的 `data` 里
（如 `tool_attempt`、`tool_result`、`model_request`）；`user`、`handoff`、`paused`
等没有。解析时永远用 `data.get("round")`，不要假设键存在。

## 3. 内联文本 vs blob 引用（最容易踩的坑）

`data` 里的字符串字段分两类，**必须区分**：

- **blob 引用**：64 位小写 hex（`is_sha256_hex`），对应 `blobs.hash`。
  例如 `tool_attempt.data.arguments`、`model_request.data.input`、
  `exec_receipt.data.streams.stdout/stderr`、`tool_result.data.output/model_output`。
- **内联文本**：其余字符串（如 `preview`、`reason`、`label`、`command`）直接就是
  内容，**不是**哈希，不要去查 `blobs` 表。

判定规则：`len == 64 && 全部为 [0-9a-f]` 才按 blob 处理。读取用
`Journal::get(hash)` 或只读查询 `SELECT bytes FROM blobs WHERE hash = ?` 并容忍缺失（§5）。

## 4. 事件类型（kind）清单

按因果顺序分组（完整集合以 `Journal::append` / `append_with_blobs` 调用点为准）：

| 组 | kinds | 关键 data 字段 |
| --- | --- | --- |
| 输入 | `user` | `text`；`workspace_revision_at_start`（本次 run 开始时的快照 revision，空串表示本会话已停用快照）；`workspace_checkpoint_notice`（仅在停用快照时出现，说明停用原因，重开会话后据此恢复提示）；恢复时带 `continuation`（`run`/`round`/`outputs`/`correction`/`carry_steering`） |
| 模型 | `model_request` | `round`、`input`（blob 引用，完整请求前缀） |
| | `model_response` / `model_partial` / `model_error` / `model_rejected` | `round`、usage、错误信息 |
| 工具 | `tool_attempt` | `operation`（如 `1.2.1`）、`round`、`call_id`、`name`、`arguments`（blob 引用） |
| | `tool_result` | `operation`、`attempt`（= attempt 事件 seq）、`round`、`name`、`output`（完整回执 blob）、`model_output`（模型实际看到的文本或图片块 blob）、`status`、`code`、`elapsed_ms`、`guard`、`live_observation`、可选 `read_range`/`live_observations` |
| 变更回执 | `edit_intent` / `edit_receipt`、`changeset_intent` / `changeset_receipt`、`changeset_recovery` | `operation`、`status`、`revision`、路径与 diff |
| 执行 | `exec_intent` / `exec_receipt` | `operation`、`command`/`argv`、`read_only`、`before_workspace_revision`、`workspace_revision`、`changed`、`exit_code`、`streams`（blob 引用）、`preview`（内联）、`result_ref`、`total_bytes`、可选 `pipeline_stage_failures`（被末段 exit 0 掩盖的失败管道段，`[{command, exit_code}]`，仅同步 mini_shell 后端） |
| 后台 | `job_started` / `job_finished` / `job_nudge` | `job_id`（`b1`…）、`label`、`timeout_seconds`、`read_only` |
| 验证/回滚 | `validation_intent` / `validation_receipt`、`rollback_intent` / `rollback_receipt` | `check`、`passed`、`from`/`target`、`paths` |
| 产物 | `artifact` | `result_ref`（`r<seq>`）、`source`、`revision`（blob 引用）、`bytes` |
| 控制 | `handoff` / `handoff_skipped`、`paused`、`steer`、`progress_nudge`、`merge_receipt` | 交接 seed、暂停原因、注入文本 |

`run_start` / `run_end` / `turn_start` / `turn_complete` / `notice` 是 **observer 事件**
（`src/session/events_out.rs`，供 TUI/stdio 消费），**不写入 journal**；
journal 里 run 的边界由 `user`（含 continuation）与 `paused`/`handoff` 推断。

`notice`（`level`、`text`）也是 observer 事件，承载会话级提示，例如
“本会话已停用回滚快照”或启动期 Skill/MCP 隔离告警。它必须走这条通道：kernel 的 stderr 到不了 TUI 界面，
TUI 把 `notice` 渲染成一条 `⚠` system 行。

## 5. prune 后的可回放边界

`session prune`（`src/session/manage.rs` 的 `prune_sessions` /
`prune_model_request_blobs`）：

- 会话淘汰（`--days` / `--keep` / `--empty` / `--archived-only`）：直接删除整份会话目录（含 `session.db`）并立刻释放磁盘空间。
- `--prune-requests`：删除**旧的** `model_request.input` 全前缀快照 blob（事务内从 `blobs` 表删除），只保留最新若干份；被其他事件引用的哈希永不删除。

快照复用 `.sourceharness/stat-cache.json`（`len` + `mtime` → hash）时不会复用已不在 `blobs` 表中的 hash：`Journal::retains` 要求该 hash 存在，否则重新读取并写入。

因此 **prune 之后 `model_request.data.input` 可能指向已删除的 blob**。
解析器必须容忍缺失（跳过并计数，不要崩溃）；恢复/回放不依赖这些旧请求体（checkpoint 由 response 与 tool_result 重建）。
`tool_result.data.output/model_output` 与 `exec_receipt.streams` 不受 `--prune-requests` 影响。

官方导出工具：`scripts/export_tool_calls.py`（只读打开 `session.db`，已处理缺失 blob 与内联/引用区分），优先用它而不是手写解析。

## 6. 解析注意事项

- 外部读取请使用只读 SQLite URI（`?mode=ro`）并设置 `timeout` / `busy_timeout`，在 WAL 模式下可与活跃会话并发读取而不会出现半行截断。
- `.sourceharness/` 与 `*.lock` 是保留路径：`grep -r` / `find` 递归扫描会撞锁文件，exec 的 ignored-directory 防护会拦截大部分形态；外部脚本请显式排除。
- 事件按 `seq` 全序；同一 `operation` 的 intent/receipt 配对靠 `operation` 字符串。
- `tool_result.data.guard` 为 null 表示未触发守卫候选；非 null 时含 `kind`/`state`/`count`/`fingerprint`/`stall`（`src/session/guard.rs`）。
- 导出自指盲区：导出命令自身的 `tool_attempt` 已落盘、但 `tool_result` 在导出之后才写，所以导出文件里最后一条调用可能没有回执——这是固有时序，不是丢事件。

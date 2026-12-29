# SourceHarness 限制参数修改指南

版本基准：`source_harness 4.0.5`（`Cargo.toml`）。所有结论来自本仓库源码，出处见每节「代码位置」。

## 1. 改哪里

生效顺序从高到低（源码 `src/config.rs` 模块注释）：

| 顺序 | 位置 | 说明 |
| --- | --- | --- |
| 1 | CLI 参数 | 只在启动 `agent` / `chat` / `serve` / `acp` 时生效 |
| 2 | 环境变量 | 优先于所有配置文件 |
| 3 | `<workspace>/.sourceharness/model.json` | 只覆盖 `context_window`、`timeout_secs` 两项限制，其余字段属连接配置 |
| 4 | `<workspace>/.sourceharness/config.json` | 工作区级限制 |
| 5 | `~/.sourceharness/config.json` | 全局限制（`$SOURCE_HARNESS_HOME` 可改写目录） |
| 6 | 内置默认值 | `RuntimeLimits::default()` |

- 全局目录默认 `~/.sourceharness`；其中的 `config.json` 按需覆盖下表默认值。
- 工作区配置按字段覆盖全局配置，不是整文件替换：`merged.extend(obj)`。
- `.sourceharness/` 已列入 `.gitignore`，配置改动不会进版本库。
- 首次生成默认文件：`source_harness init`（全局）或 `source_harness init --root <dir>`（工作区 `.sourceharness/`）。两者都不覆盖已存在文件。

代码位置：`src/config.rs` 的 `load_file_only_with_global`、`global_config_dir`、`init_config_dir`。

## 2. 可改的参数（config.json 全部字段）

`RuntimeLimits` 共 17 个字段，`#[serde(default)]`，因此配置文件写部分字段即可，未写的继续用默认值。

| 字段 | 默认 | 作用 | 环境变量 | CLI 参数 |
| --- | --- | --- | --- | --- |
| `max_turns` | 0 | 单次 run 最多模型轮次，`0` = 不限 | `SOURCE_HARNESS_MAX_TURNS` | `--max-turns` |
| `timeout_secs` | 600 | 单次 HTTP 请求超时（秒） | `OPENAI_TIMEOUT_SECS`（>0） | `--timeout-secs`（≥1） |
| `context_window` | 160000 | 自动 handoff 判定用的上下文窗口，`0` = 关闭自动 handoff | `OPENAI_CONTEXT_WINDOW` | `--context-window` |
| `handoff_soft_pct` | 70 | 软 handoff 阈值（窗口百分比，支持 `cargo`/`pytest`/`npm` 等通过里程碑） | `SOURCE_HARNESS_HANDOFF_SOFT_PCT`（≤100） | 无 |
| `handoff_hard_pct` | 85 | 硬 handoff 阈值（窗口百分比） | `SOURCE_HARNESS_HANDOFF_HARD_PCT`（≤100） | 无 |
| `max_handoffs_per_run` | 0 | 单次 run 自动 handoff 上限，`0` = 不限 | `SOURCE_HARNESS_MAX_HANDOFFS` | `--max-handoffs` |
| `rot_gc_pct` | 0 | ContextRotGc 触发比例，`0` = 关闭，有效区间 1–100 | `SOURCE_HARNESS_ROT_GC_PCT`（≤100） | `--rot-gc-pct`（0–100） |
| `exec_default_timeout_seconds` | 300 | 模型未给 `timeout_seconds` 时 exec 的默认超时 | `SOURCE_HARNESS_EXEC_DEFAULT_TIMEOUT`（>0） | 无 |
| `exec_max_timeout_seconds` | 1800 | exec `timeout_seconds` 允许的上限 | `SOURCE_HARNESS_EXEC_MAX_TIMEOUT`（>0） | 无 |
| `exec_stream_limit_bytes` | 4194304（4 MiB） | stdout / stderr 各自捕获上限 | `SOURCE_HARNESS_EXEC_STREAM_LIMIT`（>0） | 无 |
| `max_file_bytes` | 33554432（32 MiB） | read / edit / write 单文件最大字节数 | `SOURCE_HARNESS_MAX_FILE_BYTES`（>0） | 无 |
| `max_list_entries` | 100000 | 工作区遍历返回条目上限 | `SOURCE_HARNESS_MAX_LIST_ENTRIES`（>0） | 无 |
| `max_replay_turns` | 0 | TUI 冷启动回放对话条数，`0` = 全部回放 | `SOURCE_HARNESS_MAX_REPLAY_TURNS` | 无 |
| `loop_guard_threshold` | 10 | 重复相同工具调用 + 相同错误指纹连续失败的暂停阈值，`0` = 关闭（只保留真正的死循环熔断） | `SOURCE_HARNESS_LOOP_GUARD_THRESHOLD` | 无 |
| `skills_inherit_global` | `null`（等同 `true`） | 工作区是否继承全局 skills（设 `false` 仅保留工作区 skills 与白名单） | 无 | 无 |
| `skills_enable` | `[]` | 全局 skill 白名单（即使 `skills_inherit_global: false` 也启用） | 无 | 无 |
| `skills_disable` | `[]` | 全局 skill 黑名单（屏蔽指定全局 skill） | 无 | 无 |
| `agents_md_inherit_global` | `null`（等同 `true`） | 工作区是否继承全局 `AGENTS.md`（设 `false` 仅加载工作区 `AGENTS.md`） | 无 | 无 |

加载后的强制修正（`normalize`，`src/config.rs`）：

- `timeout_secs` ≥ 1；`handoff_soft_pct`、`handoff_hard_pct`、`rot_gc_pct` 截到 ≤100。
- `exec_default_timeout_seconds` ≥ 1，且 `exec_max_timeout_seconds` 自动抬到不小于默认超时。
- `exec_stream_limit_bytes` ≥ 1024；`max_file_bytes` ≥ 1024；`max_list_entries` ≥ 1。

注意：

1. `max_turns`、`max_handoffs_per_run`、`context_window`、`max_replay_turns` 写 `0` 表示取消该上限，不是「禁用」。
2. 只有 5 个参数能用 CLI 覆盖（`src/main.rs` 的 `apply_gateway_flags`），其余只能走配置文件或环境变量。TUI 也认同样的 CLI 参数（`tui/src/main.rs`）。
3. 配置文件里未知字段不会报错，会被 serde 忽略——写错字段名是静默失效，改完务必核对生效值。

## 3. model.json 里的相关字段

`model.json` 支持扁平单模型或 `models` + `default` 预设（`ModelFile`；单档字段见 `ModelEntry`，均在 `src/config.rs`）。

| 字段 | 说明 |
| --- | --- |
| `base_url` / `api_key` / `api_key_env` / `model` / `reasoning_effort` | 连接与模型选择 |
| `context_window` | 覆盖 `config.json` 的同名字段 |
| `timeout_secs` | 覆盖 `config.json` 的同名字段（仅 >0 生效） |
| `vision` | 可选布尔值（默认 `true`），标记模型是否接受 `read` 返回的 `input_image` 块（环境变量 `OPENAI_VISION` 可覆盖） |

点击顺序上，`model.json` 的 `context_window` / `timeout_secs` 优先于两个 `config.json`，但低于 CLI 与环境变量。预设选择：`--profile <name>` > `SOURCE_HARNESS_MODEL_PROFILE` > `model.json` 的 `default`。

## 4. 不能通过配置改的硬编码上限

这些是 `const`，要改只能改源码并重新编译：

| 限制 | 值 | 位置 |
| --- | --- | --- |
| 单次工具响应硬预算 | 262144 字节（256 KiB） | `src/budget.rs` `MAX_RESPONSE_BYTES` |
| 搜索结果单条摘要 | 600 字节 | `src/budget.rs` `MAX_HIT_TEXT_BYTES` |
| 大响应折叠阈值（skill/mcp 转 artifact + 截断预览） | 262144 字节（256 KiB） | `src/session/mod.rs` `INLINE_LIMIT` |
| read 单页内容（盲读 192 KiB，带 outline 时 188 KiB；指定范围精准读 192 KiB；批量读总预算 256 KiB、单文件上限 192 KiB，`paths` 可共享 `start_line`/`end_line`/`force`，每条路径还可加 `:start-end` 指定独立行段） | 192 KiB（outline 188 KiB；单文件 192 KiB） | `src/session/tools.rs` / `src/session/compact.rs` |
| exec 输出预览上限（成功 32 KiB + cargo/pytest 摘要；失败 >32 KiB 触发 L2 提炼，上限 64 KiB） | 32 / 32 / 64 KiB | `src/session/output.rs` |
| exec 命令字符串上限 | 131072 字节（128 KiB） | `src/session/exec.rs` `MAX_COMMAND_BYTES` |
| exec stdin 上限 | 1048576 字节（1 MiB） | `src/session/exec.rs` `MAX_STDIN_BYTES` |
| 单次 read 批量文件数 | 32 | `src/session/compact.rs` `MAX_READ_PATHS` |
| `job wait` 的 `timeout_seconds` 上限（schema 与会话 clamp 共用同一常量） | 300 秒 | `src/session/compact.rs` `JOB_WAIT_MAX_SECONDS` |
| 搜索命中总数 / 单文件命中 / 目录分布文件数 | 500 / 100 / 100 | `src/session/tools.rs` |
| handoff 种子上限 / 触碰文件数 / 最小间隔轮数 | 192 KiB / 150 / 3 | `src/session/handoff/` |
| handoff 压缩保留原文尾巴 | 256 KiB | `src/session/handoff/mod.rs` `VERBATIM_TAIL_MAX_BYTES` |
| handoff note 单条上限 / 每类条数 | 8 KiB / 30 | `src/session/handoff/mod.rs` `MAX_NOTE_TEXT` / `MAX_NOTE_ITEMS` |
| handoff ledger / 工作集 / 单文件 / 工作文件数 / 失败预览 | 32 KiB / 64 KiB / 16 KiB / 8 / 16 KiB | `src/session/handoff/` |
| RotGC 触发下限（输入占比 / 工具输出字节） | 35% / 1024 | `src/session/handoff/` |
| HTTP 重试次数 / 退避毫秒 | 6 次 / `[1000, 2000, 4000, 8000, 15000]` | `src/transport/mod.rs` |
| MCP 默认请求超时 | 180 秒 | `src/mcp.rs` `DEFAULT_MCP_TIMEOUT_SECS` |
| `read` 本地图片内联上限（`.png`/`.jpg`/`.webp`） | 10 MiB | `src/session/tools.rs` `MAX_IMAGE_BYTES` |
| 同时保留的内联图片数（`cp.input`） | 12 | `src/session/mod.rs` `MAX_ACTIVE_INLINE_IMAGES` |
| 单份 `AGENTS.md` 注入上限（按 UTF-8 截断并产生启动告警） | 32 KiB | `src/agents_md.rs` `MAX_AGENTS_MD_BYTES` |
| Skill 目录简介截断 / 规范告警线（名称 / 简介 / 正文行 / 正文字节） | 600 字节 / 64 / 1024 / 500 行 / 24 KiB | `src/skills.rs` |

`MAX_RESPONSE_BYTES` 属于内核契约：`scripts/check_repo_invariants.py` 约束仓库不变量，`tests/` 与 `cargo test` 锁定行为。改这些常量后按 `AGENTS.md` 跑全套校验。

## 5. 改完怎么确认生效

1. 用 `source_harness --help` 确认 CLI 参数名（当前只列 5 个限制类参数）。
2. 改完重启进程；配置在启动时一次性加载，热改文件不生效。
3. 排错顺序：先看是否有环境变量覆盖（`SOURCE_HARNESS_*`、`OPENAI_TIMEOUT_SECS`、`OPENAI_CONTEXT_WINDOW`），再看 `model.json` 是否覆盖了 `context_window` / `timeout_secs`，最后看是否是第 4 节的硬编码常量。
4. `config.json` / `model.json` 的 JSON 解析错误或类型错误会以“Invalid `<path>`: ...”报错退出（退出码 3），不会静默回退默认值；只有「未知字段」是静默忽略。`api_key_env` 指向的变量缺失也走退出码 3（`src/main.rs` 的 `classify_error_exit_code`）。

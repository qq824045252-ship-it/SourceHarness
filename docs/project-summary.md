# SourceHarness 项目总结（截至 2026-12-10 / 2.7.0）

> 本文基于仓库当前 HEAD（`f1412c1`，分支 `v2.5-serve-and-tui`）、`Cargo.toml`、`README.md`、
> `docs/architecture.html`、`docs/config-limits.md`、`src/`、`tui/`、`tests/`、`scripts/`、
> `reports/` 与 `docs/evidence/` 的实际内容整理。行数为 `wc -l` 物理行数，会随代码演进变化。
>
> 本次复核执行结果（2026-12-10）：
>
> - `cargo clippy --workspace --all-targets -- -D warnings`：通过，无 warning。
> - `cargo test --workspace --all-targets`：233 个测试，0 失败（lib 167 个：164 通过 / 3 个显式 ignore 的子进程夹具；集成与 TUI 其余全部通过）。
> - `python -B scripts/check_repo_invariants.py`：`repo invariants: ok`。
> - `python -B scripts/eval_tool_event_tree.py --exe target/debug/source_harness.exe --out ./tmp-summary-check --workers 4 --limit 40`：抽查 40/40 通过（完整 1,000 例语料只在 CI 中跑）。

---

## 1. 一句话定位

SourceHarness 是一个用 Rust 写的**跨平台（Windows / Linux / macOS）编码 Agent 内核 + 可恢复工作区会话运行器**：

- 上游只依赖 **OpenAI Responses API**（无状态 SSE），不绑定任何 Agent 框架；
- 模型侧只暴露少量紧凑工具（`read` / `edit` / `write` / `exec` / `rollback` / `validate` / `job`，另加 `skill` 与 MCP 工具）；
- 所有事实来自一条 **append-only JSONL 事件日志 + SHA-256 内容寻址 blob 存储**，因此会话可重放、可回滚、可分叉、可并发合并；
- 交付形态是 **CLI + 单进程 Ratatui TUI + 可选 stdio JSONL 后端**，刻意没有常驻 daemon、回环 TCP、托盘进程或 `server.json`。

| 维度 | 现状 |
| --- | --- |
| 版本 | `source_harness 2.7.0` / `source_harness-tui 2.7.0` |
| 语言 / 工具链 | Rust 2021，`rust-toolchain.toml` 固定 `1.100.1` + clippy |
| 依赖面 | `diffy`、`regex`、`serde`、`serde_json`、`sha2`、`tempfile`、`ureq`、`windows-sys`；TUI 另加 `crossterm`、`ratatui` |
| 代码规模 | `src/` 23,122 行（含 1,569 行纯测试文件，扣掉后 21,553 行）；`tui/src/` 7,056 行（含 915 行测试文件，扣掉后 6,141 行）；`tests/` 2,688 行 |
| 历史规模 | 152 个提交，2026-11-26 → 2026-12-10，8 个 tag（`v2.0`–`v2.5`） |
| 变更体量 | 首个提交 → HEAD：284 个文件，+83,606 / −452（含 `docs/evidence/` 归档数据） |
| 许可证 | MIT |

---

## 2. 迭代轨迹：从一个工具原型长成一套会话运行时

提交历史不是线性“加功能”，而是**先立契约、再补状态、再做长程可靠性**。可以清晰分成 6 段：

| 阶段 | 时间 | 代表提交 / 标签 | 关键变化 |
| --- | --- | --- | --- |
| ① Stage 1 工具契约 | 11-26 | `9defa3e` → `224ece4` | 用 Responses API 工具内核替换原型；工具结果有界、错误结构化、检索边界可验证 |
| ② 会话化 | 11-27 | `65f53fa`、`2ef1770`、`6303a31` | 引入可恢复工作区会话、版本化证据、loop guard、compact 工具与配对评测 |
| ③ v2.0 工程化 | 11-28 | `8697d60`、`b8ee49e`，tag `v2.0` | 原子多文件变更集、同 turn 并行 validate、时间线分支、worker 三方合并 + validate 门禁；发布 200/1000 任务评测 |
| ④ v2.1 可靠性 | 11-29 | tag `v2.1` / `v2.1.1` / `v2.1.2` | 统一受控子进程 runner、持久化写入、乐观两阶段合并、验证快照复用与回滚 |
| ⑤ v2.2–v2.4 长上下文 | 11-29 → 11-30 | tag `v2.2` / `v2.3` / `v2.4` | 自动水位 handoff、epoch 台账、工作集预载、entry folding、ContextRotGc；orchestrate 扇入与 JSONL 事件流 |
| ⑥ v2.5 之后：产品化与日常化 | 11-30 → 12-10 | tag `v2.5`，之后 2.6/2.7 未打 tag | stdio serve + TUI；daemon → 托盘 → 单进程；全局配置 / skills / MCP / 会话管理；token 减负（reasoning 过滤、分级输出、read 去重、每日软 handoff）；长程与 Windows 文件系统加固 |

几个值得注意的“回头路”，说明项目在真实使用中自我修正：

- `a1da24d` 用系统托盘替代 detached daemon，`2127f86` 又把 session worker 折进 TUI，最终**删掉 daemon / 托盘 / 回环监听**，只保留进程内 `mpsc` + `AtomicBool` 和可选 stdio。
- `dd6231a` 删除了 3,800 行的 kernel budget 门禁——早期“内核必须小”的硬约束在功能增长后让位于可维护性。
- `7c804cb` 放宽运行时限制、`7c56093` 削减 token 膨胀，标志项目从“评测夹具”转向“日常可用工具”。

---

## 3. 架构分层

```
① 入口 / 外壳    main.rs (CLI) · tui/ (Ratatui) · session/serve.rs (stdio JSONL)
        ▼
② 会话编排      session/mod.rs (Session 状态机) · handoff · branch · merge · orchestrate
                · guard · inbox · events_out · manage
        ▼
③ 工具内核      tools.rs (schema/执行) · compact.rs (渲染/分页) · exec.rs
                · validation.rs · rollback.rs · mini_shell.rs (Windows)
        ▼
④ 基础设施      journal.rs (WAL + blobs) · runner.rs (进程树) · workspace/ (路径围栏)
                · budget.rs (字节预算) · ignore.rs · lock.rs
        ▼
⑤ 外部边界      transport/ (Responses SSE) · 子进程 · 磁盘 events.jsonl + blobs/
```

边界约定：

- `transport` 与 `workspace` **不知道“工具”存在**；工具层只通过 `Journal` / `WorkspaceContext` 落账。
- `instructions` 与 `tools` 在整条会话中保持字节不变，`input` 只追加——这既是 KV 缓存命中的前提，也是 `branch --event K` 能复用 `0..=K` 前缀的原因。
- 所有模型可见输入都“宽容解析”（无 `deny_unknown_fields`），所有错误统一成 `{status:"error", code, message, hint?}` 形状。

### 模块地图（生产代码）

| 区域 | 文件 | 行数 | 职责 |
| --- | --- | ---: | --- |
| 入口 | `src/main.rs` | 1,064 | CLI 解析、退出码、`agent/chat/serve/session/history/fork/branch/handoff/orchestrate/worker/init` 分发 |
| 入口 | `src/lib.rs` | 6 | 库入口 |
| 入口 | `tui/src/main.rs` | 390 | 单进程主循环、终端/键盘/鼠标/VT 输入 |
| 编排 | `src/session/mod.rs` | 1,436 | `Session` 状态机、run 循环、并行批次、steering、job、请求组装 |
| 编排 | `src/session/handoff.rs` | 2,193 | 上下文交接（本项目最重子系统） |
| 编排 | `src/session/serve.rs` | 1,654 | 进程内 handle、stdio 协议、时间线投影、会话热切换 |
| 编排 | `src/session/manage.rs` | 1,777 | 会话目录、meta、列表/树、prune、export、blob 裁剪 |
| 编排 | `src/session/merge.rs` | 676 | worker spawn / merge / rebase，三方合并 + validate 门禁 |
| 编排 | `src/session/orchestrate.rs` | 457 | 声明式 worker 图执行、修复轮、陈旧重试 |
| 编排 | `src/session/guard.rs` | 242 | 四类循环护栏 |
| 编排 | `src/session/events_out.rs` | 349 | stderr/stdout/file/writer sink + `JsonlObserver` |
| 编排 | `src/session/branch.rs` | 183 | 时间线分叉与 `branch.json` |
| 编排 | `src/session/inbox.rs` | 88 | 运行中消息队列 / `:steer` |
| 工具 | `src/session/tools.rs` | 1,472 | schema、参数解析、路径围栏、锚点匹配、CRLF 保持、变更集 |
| 工具 | `src/session/compact.rs` | 564 | 工具定义、结果渲染、分页、`rN` 引用、instructions 常量 |
| 工具 | `src/session/exec.rs` | 1,019 | shell 执行、只读判定、后台任务、快照/变更记录 |
| 工具 | `src/session/validation.rs` | 573 | 外部 checker、并行执行、快照、输入修订 |
| 工具 | `src/session/rollback.rs` | 437 | 按事件/manifest 回滚与 dry-run |
| 工具 | `src/session/mini_shell.rs` | 1,897 | Windows 内置 POSIX shell（仅 Windows/test 编译） |
| 工具 | `src/session/output.rs` | 663 | L1 清洗（ANSI/CP_ACP/`\r`）+ L2 工具感知预览 |
| 基础设施 | `src/session/runner.rs` | 1,225 | `ChildGuard` 进程树、超时、取消、流式捕获 |
| 基础设施 | `src/session/journal.rs` | 302 | JSONL WAL、blob、原子持久写、崩溃恢复 |
| 基础设施 | `src/budget.rs` | 91 | UTF-8 安全截断、128 KiB 响应硬预算 |
| 基础设施 | `src/session/lock.rs` | 126 | 有界等待文件锁（会话 / 日志 / 合并） |
| 配置 | `src/config.rs` | 730 | 14 项运行时限制、模型预设、全局/工作区优先级、init |
| 扩展 | `src/skills.rs` | 480 | `SKILL.md` 发现、目录注入、按需加载 |
| 扩展 | `src/mcp.rs` | 782 | stdio / Streamable HTTP MCP 客户端与工具注册 |
| 传输 | `src/transport/mod.rs` | 457 | 无状态 Responses 客户端、重试、usage、observer |
| 传输 | `src/transport/sse.rs` | 354 | SSE 增量解析与 reasoning/function_call 回放 |
| TUI | `tui/src/state/*` | 2,375 | 会话/时间线/输入/线协议状态机 |
| TUI | `tui/src/ui/*` | 2,537 | 布局、会话面板、侧栏、对话、输入框、文本换行 |
| TUI | `tui/src/events.rs` / `protocol.rs` / `vt_input.rs` | 1,632 | 事件处理、IPC 桥、Windows VT 输入 |

---

## 4. 核心机制

### 4.1 会话状态机与 append-only WAL

磁盘布局：

```
<workspace>/.sourceharness/
├── config.json / model.json / mcp.json / skills/     # 工作区覆盖（可选）
├── last_session
├── workspace.lock                                    # 一个工作区同时只有一个开放会话
└── sessions/<name>/
    ├── events.jsonl      # 唯一事实来源：user / model_response / tool_result / receipt / paused / handoff …
    ├── inbox.jsonl       # 运行中注入消息
    ├── branch.json       # 分叉来源（父会话 + seq + lesson）
    ├── meta.json         # 列表用摘要（open / 每 16 事件 / run 结束回写）
    ├── session.lock      # 单写者
    ├── blobs/            # SHA-256 内容寻址，跨会话 / worker 共享
    └── artifacts/        # validate 产物、超长结果
```

- `Journal::open` 修复被截断的尾行、按 `session.lock` 单写者打开、重放事件恢复上下文。
- 写入走 `atomic_write_durable`：临时文件 → fsync → rename → 目录 fsync；Windows 额外对 `ACCESS_DENIED(5)` / `SHARING_VIOLATION(32)` / `LOCK_VIOLATION(33)` 做 5 次退避重试（Defender/索引器/刚退出的子进程常造成瞬时占用）。
- 事件是因果链：`user → model_request → model_response → tool_attempt/tool_result → *_intent/*_receipt → validation_receipt → rollback_receipt`，另有 `handoff`、`paused`、`model_partial`、`job_started/job_finished`、`changeset_recovery`，所以回滚、分叉、时间线投影都只是对同一份日志的不同读法。
- 崩溃恢复会接着处理未完成的 changeset（`changeset_recovery`）；`session prune` 默认 `--days 14 --keep 10 --gc-blobs --prune-requests`，保留 pinned 会话与最近 10 个，回收冗余的 full-prefix `model_request` blob，但保留 checkpoint、artifact 与可回放性。

### 4.2 模型可见的工具契约

| 工具 | 真实约束（以源码为准） |
| --- | --- |
| `read` | 6 KiB 分页已是历史说法：盲读 16 KiB、带 outline 的精准读 48 KiB；批量 `paths` 最多 **32** 个；支持目录列举（尊重根 `.gitignore`）、文本/正则搜索、`glob`、`context_lines 0–5`、`result_ref` 翻页、`history` 因果时间线与文件历史快照；未变更的重复读返回紧凑指针，`force=true` 才重发 |
| `edit` / `write` | 单文件 exact replacement 或多文件原子变更集 `files=[{path, changes|content}]`（全成功或全不生效）；隐式 `observed_revision` 乐观锁；保留原 CRLF/LF；冲突返回 `REVISION_CONFLICT` + `diffy` 统一 diff；`TEXT_NOT_FOUND` 锚点诊断；`NO_OP_EDIT` 显式拒绝 |
| `exec` | 命令上限 **128 KiB**（不是 README 的 32 KiB）、stdin 上限 **1 MiB**、超时 1–1800 s（默认 300 s）、stdout/stderr 各 4 MiB 捕获；内置跨平台 POSIX shell 或 `argv` 直执行；`background=true` + `job` 工具；只读命令跳过工作区快照；变更后写 `exec_receipt` 并返回 `changed` |
| `validate` | 仅当 `--checks` 配置了外部 checker 时出现；checker 配置必须放在工作区外；同 turn 内 `std::thread::scope` 并行，但日志按调用顺序记账；超时清理整个进程组 |
| `rollback` | 回到最近一次通过的 validate / run 起点 / 任意 `to_event`；`paths` 限定范围；`dry_run` 预览 diff |
| `job` | `poll` / `wait`（≤300 s）/ `kill` / `list`；后台任务仍在运行时会给模型加一条 “不要假装完成” 的提示 |
| `skill` | 有 skills 时动态追加；目录只注入静态 instructions，正文按需加载 |
| MCP | 工具名 `mcp__<server>__<tool>`；stdio 子进程由会话拥有、drop 即终止；另有 Streamable HTTP |

另有 `inspect`（按 `result_ref` 取回归档内容）存在于 serve 协议与 CLI，不属于模型工具。

### 4.3 `exec`、进程树与安全边界

- 每个子进程由 `runner.rs` 的 `ChildGuard` 拥有，drop 时清理整棵树：Windows 用 **Job Object + `KILL_ON_JOB_CLOSE`**，Unix 用独立进程组 + `PR_SET_PDEATHSIG`（Linux）。
- 超时、用户取消（`Esc` / `cancel`）走同一条 20 ms 级进程树 kill 路径；后台任务在取消时一并清理。
- **`exec` 明确不做 OS 沙箱**：没有 bwrap / seccomp / landlock / RLIMIT；`check_repo_invariants.py` 会阻止这些依赖进入仓库。这是为了三平台行为一致，也意味着**不要在敏感主机上跑不可信 prompt**。
- 只读命令（`grep`/`rg`/`find`/`git status` 等）会跳过变更快照；递归扫描 ignored 目录默认拒绝，`allow_large_scan=true` 才放行，错误码 `EXEC_IGNORED_DIRECTORY`。
- `mini_shell.rs` 是 Windows 上的内置 POSIX shell（Git Bash → mini_shell → `cmd.exe` 的回退链），1,897 行，只在 Windows 与测试中编译。

### 4.4 validate + rollback：把“通过检查”变成可回滚的检查点

- `validate` 运行外部 checker，成功后保存工作区内容寻址快照（manifest: path → blob revision），并记录 `validation_receipt`。
- `rollback` 不靠“撤销命令”，而是按事件读取历史 blob 恢复文件；`to_event` 可定位 `user` / `edit_receipt` / `changeset_receipt` / `exec_receipt` / `validation_receipt` / `rollback_receipt`。
- 这是**因果回滚**：跨 run 也能回到某个已知良好状态；`dry_run` 先看 diff；`paths` 避免误伤无关文件。
- 失败反馈直接影响模型行为：`reports/live-rollback-baseline` 12 例中仅 3 例通过，加入“回滚反馈 + 陷阱检测”后 `reports/live-rollback-feedback` 达到 12/12——说明工具输出语义比工具本身更关键。

### 4.5 handoff：长任务跨上下文窗口（最重子系统）

`handoff.rs` 2,193 行，约占 `src/` 的 9.5%，解决的问题是：**模型窗口装不下长任务，人工压缩会丢信息且不可复现**。

- **epoch 台账**：每次交接产出结构化 JSON note：`completed` / `in_progress` / `remaining` / `decisions` / `dead_ends` / `supersedes` / `next_reads`；条数与单条长度都有上限。
- **L0 / L1 分层 seed**：L0 是指令 + 台账摘要；L1 是工作集（最多 4 个文件、每文件 ≤6 KiB、总工作集 ≤16 KiB）、最近失败 validate 预览（≤6 KiB）、触碰文件清单（≤150 个）。渲染总预算 **64 KiB**（`MAX_SEED_BYTES`），确定性截断保证同样事件序列渲染出字节相同的 seed。
- **触发条件**：软阈值 `handoff_soft_pct`（默认 70%）、硬阈值 85%、`max_handoffs_per_run`、`context_window`；软交接至少间隔 3 轮，硬交接立即执行；`ContextRotGc` 默认关闭（`rot_gc_pct=0`），开启后按输入占比 ≥35%、epoch 工具输出 ≥1 KiB、单次回滚 ≥4 KiB 触发。
- **异常路径**：上游 `context_length_exceeded` 时执行一次紧急 handoff 后重发请求；交接 note turn 复用主工具前缀以命中缓存；`MAX_HANDOFFS` 与每日软交接用于防止无限续命。
- 量化收益来自归档证据：v2.3 通宵 1,000 例 **986/1000（98.6%）**、848 次 handoff、cache hit **82.85%**、orchestrate 平均墙钟加速 **2.04x**（`docs/evidence/v2.3-overnight-2026-11-29/`）。

### 4.6 时间线分支、Worker 合并与编排

| 能力 | 入口 | 语义 |
| --- | --- | --- |
| 工作区快照分叉 | `fork --revision <rev> --to <dir>` | 把某个 workspace revision 完整拷出 |
| 对话分叉 | `branch --from <s> --to <s2> --event K [--lesson] [--no-restore]` | 复制 `0..=K` 字节相同前缀，100% 缓存复用；可回卷工作区并注入蒸馏教训 |
| 并行 Worker | `worker spawn --root <main> --name <w> --to <dir>` | 隔离副本 + 共享不可变 blob |
| 合并门禁 | `worker merge --from <dir> [--checks]` | `diffy::merge` 三方合并 → **强制** validate → 全过才落主线；失败回滚半应用合并 |
| 变基 | `worker rebase --worker <dir>` | 主线前进后把 worker 改动重放，必要时触发重试 |
| 程序化编排 | `orchestrate --plan <file>` | 声明式 worker 图：默认并行 3、修复轮 2、陈旧重试 2，扇入去重 |

设计要点：文本级三方合并对“语义互斥”是盲的（两个 worker 改不同文件但破坏契约），所以 validate 被提升为合并的**硬门禁**，这也是 `docs/evidence/` 中 Write Skew 实验的由来。

### 4.7 传输层：无状态 Responses + SSE

- `ResponsesClient` 每次请求都携带完整 `input`，不依赖 `previous_response_id`；`reasoning` / `function_call` / `function_call_output` 原样回放。
- 重试：最多 6 次，退避 `[1s, 2s, 4s, 8s, 15s]`；可重试 HTTP 码 `429/500/502/503/504/520/522/524`；同时识别代理超时、`server_error`、`overloaded`、`rate_limit_exceeded`、以及 `response.completed` 之前的干净 EOF。
- 流被中断时记录 `model_partial` 并要求模型继续；连续 3 次 partial 才暂停（`REPEATED_PARTIAL_RESPONSE`）。
- usage 记录含 `cached_input_tokens`，TUI 与评测据此计算缓存命中率。
- 退出码约定：`0` 正常、`1` 运行时、`2` CLI 用法、`3` 配置/checker、`4` 上游传输、`5` 暂停（轮次上限 / loop guard / 用户取消）。

### 4.8 护栏（guard）

四类模式，全部对应真实失败证据，触发时**暂停并解释原因**，而不是静默重试：

| 模式 | 含义 | 默认阈值 |
| --- | --- | --- |
| `REPEATED_FAILURE` | 同一工具连续相同失败 | `loop_guard_threshold`（默认 10） |
| `EDIT_ERROR_STREAK` | 连续编辑错误 | 同上 |
| `EXEC_WITHOUT_PROGRESS` | shell 探测无进展 | 2× 阈值 |
| `VALIDATION_OSCILLATION` | 验证反复在通过/失败间震荡 | 同上 |

`loop_guard_threshold=0` 可关闭自动强停（当前本机配置即如此）。

### 4.9 TUI 与 serve：单进程、无守护

- TUI 把 `Session` worker 线程放在同一进程，用 `mpsc::channel` + `Arc<AtomicBool>` 通信；`Esc` 取消直接进入进程树 kill。
- 关窗即停 worker；重开同一工作区时从 `events.jsonl` + `blobs/` 恢复对话与时间线，冷启动后仍能字节一致地续上 KV 缓存前缀。
- 交互能力：会话选择器（新建/重命名/标题/删除/归档/切换）、时间线侧栏（checkpoint / branch / handoff 节点）、鼠标选择与剪贴板、prompt 跳转、CJK 显示宽度换行、Windows VT 输入、bracketed paste。
- `serve --stdio` 是唯一保留的跨进程传输（JSONL）：`prompt` / `steer` / `resume` / `handoff` / `rollback` / `branch` / `inspect` / `list_sessions` / `switch_session` / `new_session` / `rename_session` / `update_session` / `delete_session` / `cancel` / `quit`，事件形如 `sh.event.v1`。

### 4.10 配置优先级与扩展

从高到低：

1. CLI 参数；
2. 环境变量（`SOURCE_HARNESS_*`、`OPENAI_*`）；
3. `<workspace>/.sourceharness/model.json`（仅 `context_window` / `timeout_secs` 覆盖限制）；
4. `<workspace>/.sourceharness/config.json`；
5. `~/.sourceharness/config.json`（`$SOURCE_HARNESS_HOME` 可改目录）；
6. `RuntimeLimits::default()`。

- `RuntimeLimits` 共 14 个字段，全部 `#[serde(default)]`，工作区按字段覆盖全局，不是整文件替换；未知字段静默忽略，JSON 解析错误则以退出码 3 报错。
- 只有 5 个限制参数有 CLI 覆盖：`--max-turns`、`--timeout-secs`、`--context-window`、`--max-handoffs`、`--rot-gc-pct`（另有连接类 `--profile/--model/--effort/--base-url`）。
- 配置只在启动时加载，热改文件不生效。
- skills：`~/.sourceharness/skills/<name>/SKILL.md` + 工作区覆盖；目录按名称排序后追加到静态 instructions，正文按需 `skill` 工具加载。
- MCP：全局与工作区 `mcp.json` 合并，同名 server 工作区覆盖；stdio 子进程随会话生命周期。

---

## 5. 工程约束与 CI

`AGENTS.md` 只有三条门槛：

```text
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
python -B scripts/check_repo_invariants.py
```

CI（`.github/workflows/ci.yml`）也是按这三条 + 跨平台矩阵执行：

- **三平台**：`windows-latest` / `ubuntu-latest` / `macos-latest`，覆盖 Unix 信号、macOS 剪贴板、Linux `PR_SET_PDEATHSIG`、Windows Job Object 等只有在对应平台才编译的路径。
- **工具链固定**：`rust-toolchain.toml` 与 CI 中的 `1.100.1` 必须一致，不一致直接失败——历史上出现过本地 1.97.1 与 CI 1.100.1 导致“CI 红、本地绿”。
- **Python 3.12**：语料驱动只依赖标准库，但要求 `python` 命令在各平台都存在。
- **端到端语料**：`scripts/eval_tool_event_tree.py` 用脚本化 gateway 驱动真实二进制，断言 wire 事件、事件树、时间线节点与最终文件；共 1,000 个任务（`scripts/harness_tasks.jsonl`），CI 中 `--workers 4`。
- **结构不变量**（`scripts/check_repo_invariants.py`）：
  - 禁止 OS 专属沙箱（bwrap / seccomp / openat2 / setrlimit / RLIMIT / landlock）；
  - 禁止双 profile / 实验开关（`history_mode`、`receipt_mode`、`classic_mode` 等）；
  - 模型可见工具参数禁止 `deny_unknown_fields`；
  - 禁止常驻 daemon / 回环 TCP / `EventHub` / `ReplayRing` / `server.json` / tray crate。
- **换行归一**：`.gitattributes` 全仓 `text=auto eol=lf`，二进制与 `.gz` 证据不转换；运行时 `edit`/`write` 仍保留文件原有 EOL。
- `cargo fmt --check` 被刻意排除在门槛外（工作流中有注释说明）。

---

## 6. 评测与证据体系

评测产物统一放在 `docs/evidence/<实验>-<日期>/`，每个实验尽量包含：

- `cases*.jsonl.gz`：逐例结果；
- `settings*.json`：固定参数（模型、窗口、轮次、checker）；
- `provenance*.json`：提交、二进制 sha256、命令、网关；
- `README.md` / `summary*.json`：结论与汇总。

当前可复核的关键结果：

| 实验 | 规模 | 结果 |
| --- | --- | --- |
| `reports/deterministic-1000` | 1,000 脚本化任务 | **1000/1000** |
| `reports/live-1000` | 1,000 真实模型任务 | **998/1000**（仅 `multifile` 68/70） |
| `reports/live-multifile-100` | 100 多文件真实任务 | **100/100** |
| `reports/live-crlf-after` / `nodesc` | 40 CRLF 真实任务 ×2 | 各 **40/40** |
| `reports/live-rollback-baseline` → `feedback` | 12 回滚陷阱任务 | **3/12 → 12/12** |
| `docs/evidence/v2.3-overnight` | 1,000 例通宵 | **986/1000（98.6%）**，848 handoff，cache 82.85%，orchestrate 2.04x |
| `docs/evidence/phase14-1000` | v2.0，Track A 1,000 + Track B 100 | Track A **955/1000**；Track B live **97/100**、scripted **100/100**；cache 84.6% |
| `docs/evidence/v2.4-multiarms` | 40 例 × 3 臂 × 3 次 | 比较 v2.3 / v2.4（GC 影子）/ v2.4（GC 开启）的成本与收益 |
| `docs/evidence/phase14-200`、`v21-arch-200`、`v2.1.1`、`v2.2-phase2/3`、`v2.4-phase2-long-handoff`、`v2.4-pi-comparison` | 200–1,000 例不等 | 各阶段回归与与 Pi 的对照 |

真实使用侧还有一份工具调用导出：`reports/tool-calls-2026-12-09/summary.md` 汇总 6 个会话、**1,488 次工具调用**（`exec` 1,257 次占绝对多数，`read` 162、`edit` 50、`write` 19），说明当前工作负载仍是“以 shell 为主、读写文件为辅”。

---

## 7. 当前状态与主要风险

### 7.1 文档与源码漂移（最需要先修）

`README.md` 与 `docs/architecture.html` 明显停留在更早的版本：

| 文档说法 | 源码实际 |
| --- | --- |
| read 6 KiB 分页 | 盲读 16 KiB / 精准读 48 KiB（`tools.rs:487`） |
| 批量最多 8 个文件 | 32 个（`compact.rs:33`） |
| exec 命令上限 32 KiB、stdin 64 KiB | 128 KiB / 1 MiB（`exec.rs:14-15`） |
| exec 默认 60 s、最大 300 s | 默认 300 s、最大 1800 s（`config.rs`） |
| 大响应超过 8 KiB 折叠 | 硬预算 128 KiB（`budget.rs:6`），inline artifact 阈值 64 KiB（`mod.rs:1145`） |
| 512 KiB 流捕获 | 默认 4 MiB / 流，可配置（`exec_stream_limit_bytes`） |
| 架构文档：`src/` 26 文件 / 9,896 行 | 实际约 23,122 行（含测试） |
| 架构文档：6 个工具 | 5 个核心 + 可选 `validate` + `job` = 6/7，另有 `skill` / MCP |
| 架构文档：`MAX_SEED_BYTES = 12 KiB` | 实际 64 KiB（`handoff.rs:13`） |
| 架构文档：工作集 2 个文件 / 1.5 KB | 实际 4 个文件 / 16 KiB（`handoff.rs:27-31`） |
| `docs/config-limits.md` 提到 `scripts/check_kernel_budget.py` | 该脚本已在 `dd6231a` 删除，只剩 `__pycache__` 残留 |

**根因**：这些常量分散在多个模块，没有“文档 ↔ 源码”的一致性测试。建议加一个脚本或测试，从源码提取关键 `const` 并与文档表格比对，至少覆盖上表项目。

### 7.2 版本、分支、tag 不一致

- `Cargo.toml` 已是 **2.7.0**，但 tag 只到 **v2.5**，分支名仍是 `v2.5-serve-and-tui`。
- 2.6 / 2.7 的改动（全局配置、skills、MCP、会话管理、token 减负、长程加固）没有对应的 release tag 与说明。
- 建议：补 `v2.6` / `v2.7` tag（或统一改回 2.5.x），并把分支按发布节奏重命名。

### 7.3 未跟踪产物

当前工作区有 5 项未跟踪内容：`docs/config-limits.md`、`reports/pi-eval-tool-calls-2026-12-09.{csv,jsonl}`、`reports/tool-calls-2026-12-09/`、`reports/verify-fix-f6ac6a0.md`、`scripts/export_tool_calls.py`。它们是有价值的分析产物，应明确“提交”或“加入 `.gitignore`”，避免每次 `git status` 都出现噪音。

### 7.4 体量集中与可维护性

- `handoff.rs` 2,193 行、`mini_shell.rs` 1,897 行、`manage.rs` 1,777 行、`serve.rs` 1,654 行、`tools.rs` 1,472 行、`mod.rs` 1,436 行——6 个文件约占 `src/` 的一半。
- 早期“内核 < 3,500 行”的硬门禁已删除，说明团队接受了增长；但 `handoff.rs` 仍可自然拆为“台账模型 / seed 渲染 / GC 策略”三块，`tools.rs` 可拆为 schema 常量与执行逻辑，降低单文件 review 成本。
- `mini_shell` 只覆盖 Windows，POSIX 语义靠自研实现，跨平台行为差异是长期测试重点。

### 7.5 安全边界

- `exec` 不做 OS 沙箱是**明确设计**（三平台一致 + 不引入平台专属依赖），但意味着工作区围栏只约束 `read`/`edit`/`write`，`exec` 以当前用户权限运行任意命令。README 已警告不要在敏感主机跑不可信 prompt；如果未来要托管多租户，需要外置容器/虚拟机隔离，而不是在内核里加沙箱。
- 模型可见参数刻意宽松（未知字段忽略、`additionalProperties: true`），好处是模型容错，坏处是拼写错误可能静默失效；错误诊断依赖 `rejected` 的 `code`/`hint`。

### 7.6 测试与评测覆盖

- 单元 + 集成测试 233 个，但 3 个 validate 子进程夹具是 `#[ignore]` 的，需要显式运行。
- 真实模型评测全部是**手动**的（需要 gateway 凭证），CI 只跑脚本化 corpus；`live-*` 结果依赖特定模型（`auto/deepseek-v4.1-flash-1017`）与本地网关，可复现性受环境影响。
- 证据目录以 `.jsonl.gz` 归档，体量大；建议维护一个机器可读的 `docs/evidence/index.json`（实验、提交、模型、通过率、关键指标），方便交叉引用。

---

## 8. 建议的下一步（按优先级）

1. **修文档漂移**：以源码为准重写 README 的常量段落与 `architecture.html` 的模块表/行数/工具数，并加一个 `scripts/check_docs_constants.py`（或 Rust 测试）防止再次漂移。
2. **对齐发布**：补 `v2.6` / `v2.7` tag 与 CHANGELOG，或把版本号回退到与 tag 一致；分支改名。
3. **清理工作区**：把分析产物提交或写进 `.gitignore`，让 `git status` 干净。
4. **拆分热点文件**：`handoff.rs` → `handoff/{ledger,seed,gc}.rs`；`tools.rs` → `tools/{schema,exec,changeset}.rs`。拆分时保持公共 API 不变，先搬代码再加测试。
5. **补文档一致性 CI**：把 README/architecture 中的关键数字纳入 `check_repo_invariants.py` 或独立脚本。
6. **补一个轻量 e2e 门禁**：CI 已跑 1,000 例脚本语料，可再加 `--limit 50` 的快速冒烟 job，缩短反馈时间。
7. **维护证据索引**：`docs/evidence/index.json` + 生成脚本，记录每次实验的提交、二进制 hash、模型、通过率与核心指标。

---

## 9. 快速上手

```powershell
# 构建
cargo build --release --workspace

# 首次初始化全局配置（~/.sourceharness：config.json / model.json / mcp.json / skills/）
target/release/source_harness init

# 单次任务
target/release/source_harness agent --root <dir> --prompt "..."

# 交互 / TUI
target/release/source_harness chat --root <dir>
target/release/source_harness-tui --root <dir>

# 恢复 / 继续 / 注入修正
target/release/source_harness agent --root <dir> --resume
target/release/source_harness agent --root <dir> --continue --prompt "correction"

# 会话管理与历史
target/release/source_harness session list --root <dir>
target/release/source_harness history --root <dir> --session <name> --timeline

# 分叉 / 多 worker / 编排
target/release/source_harness branch --root <dir> --from <s> --to <s2> --event <seq> --lesson "..."
target/release/source_harness worker spawn --root <main> --name w1 --to <worker-dir>
target/release/source_harness worker merge --root <main> --from <worker-dir> --checks <checks.json>
target/release/source_harness orchestrate --root <dir> --plan plan.json --checks <checks.json>
```

验证：

```powershell
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
python -B scripts/check_repo_invariants.py
python -B scripts/eval_tool_event_tree.py --exe target/debug/source_harness --out ./tmp-tree --workers 4
```

---

## 10. 结论

SourceHarness 的核心价值不在“又一个 coding agent CLI”，而在**把 Agent 运行过程变成一份可重放、可回滚、可分叉、可合并的因果日志**：

- 工具内核紧凑且契约明确（少量工具 + 结构化错误 + 乐观修订锁 + 原子变更集）；
- 长上下文问题用确定性 handoff 而不是人工摘要，且有 1,000 例级证据；
- 并发用“隔离副本 + 共享 blob + 三方合并 + validate 硬门禁”，正面处理 Write Skew；
- 工程上坚持三平台原生、单一活跃架构、无守护进程、CI 不漂移。

当前最需要做的不是加功能，而是**收口**：把文档、版本、tag、未跟踪产物与热点文件整理到与代码一致的状态，让这套已经很复杂的系统重新变得可讲、可审、可复现。

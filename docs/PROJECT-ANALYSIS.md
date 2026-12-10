# SourceHarness 项目分析总结

> 分析基准：`f1412c1`（2026-12-10，分支 `v2.5-serve-and-tui`，`Cargo.toml` 版本 `2.7.0`）
> 证据来源：Git 历史、`src/`、`tui/`、`tests/`、`scripts/`、`docs/evidence/`、`.github/workflows/ci.yml`

## 1. 一句话结论

SourceHarness 是一个用 Rust 编写的**编码 Agent 内核 + 可恢复工作区会话运行时**：它只暴露少量高密度工具，把每一次模型请求、工具调用、文件变更和验证结果都写进追加式日志，因此可以随时恢复、回溯、分支、回滚和多 Worker 合并；同时它把「前缀缓存复用」当成一等设计约束，用上下文交接（handoff）和多臂 A/B 基准来控制长程任务的 token 成本。

它不是一个通用聊天客户端，也不是 IDE 插件，而是**面向长程自动化编码任务的执行内核**，自带 TUI 与无头 stdio 前端。

## 2. 规模与结构

| 指标 | 数值 |
| --- | --- |
| 提交数 | 152（2026-11-26 → 2026-12-10，15 天） |
| Rust 代码 | 32,866 行 / 57 个文件（`src` 23,122 + `tui/src` 7,056 + `tests` 2,688） |
| Python 评测代码 | 13,816 行 / 52 个脚本 |
| 测试 | 237 个 `#[test]`，另有 5 个集成测试文件 |
| 证据归档 | `docs/evidence/` 下 15 组基准记录（含 `provenance.json` 与逐例结果） |
| 二进制 | `source_harness`、`source_harness-tui` 两个可执行文件 |

### 目录骨架

```text
src/
├── main.rs              CLI 入口（agent/chat/serve/session/history/fork/branch/orchestrate/worker/init）
├── config.rs            统一运行时限制与模型配置，6 级优先级
├── transport/           Responses API SSE 客户端、重试、reasoning 回放、usage 记账
│   ├── mod.rs
│   └── sse.rs
├── session/             内核主体（约 19k 行）
│   ├── mod.rs           Session 主循环、工具分发、并行批次、暂停语义
│   ├── compact.rs       模型可见的工具 schema 与展示层
│   ├── tools.rs         read/search/write/edit 的落地实现
│   ├── exec.rs          exec 与后台 job
│   ├── mini_shell.rs    Windows 上的零依赖 POSIX 子集解释器
│   ├── runner.rs        ChildGuard：进程树生命周期与输出捕获
│   ├── validation.rs    外部 checker、快照、并行验证
│   ├── rollback.rs      基于事件的重放式回滚
│   ├── journal.rs       events.jsonl + SHA-256 blob 存储
│   ├── manage.rs        会话目录、元数据、清理、导出、时间线投影
│   ├── handoff.rs       上下文水印交接、工作集预热、决策账本
│   ├── branch.rs        时间线分支（保留前缀缓存）
│   ├── merge.rs         Worker 隔离、三方合并、rebase
│   ├── orchestrate.rs   多 Worker 计划、并发、合流
│   ├── serve.rs         stdio JSONL 协议与 TUI 进程内后端
│   ├── guard.rs         循环检测
│   ├── inbox.rs         运行中 steer 输入队列
│   ├── lock.rs          有界等待的工作区锁
│   ├── ignore.rs        根 .gitignore 捕获过滤
│   └── output.rs        输出 L0/L1/L2 归一化与蒸馏
├── workspace/           路径包含、canonicalize、Windows verbatim 前缀处理
├── skills.rs            Agent Skills 发现与按需加载
├── mcp.rs               MCP stdio / Streamable HTTP 客户端
└── budget.rs            全局响应预算与 UTF-8 截断

tui/src/                 Ratatui 单进程前端（状态机、时间线、会话选择器、剪贴板、鼠标）
tests/                   恢复、交接、编排、会话管理、技能/MCP 集成测试
scripts/                 1000 题语料、评测器、checker、A/B runner、仓库不变量检查
docs/evidence/           每次重要迭代的基准证据（含负结果）
```

## 3. 运行时架构

```text
┌────────────┐   ┌──────────────────────────┐
│ CLI / TUI  │──▶│ Session worker (同进程线程) │
└────────────┘   │  · 组装 static prefix     │
                 │  · 轮次循环 / 并行工具批次 │
                 │  · guard / handoff / pause │
                 └───────┬───────────┬───────┘
                         │           │
             ┌───────────▼──┐   ┌────▼─────────────┐
             │ ResponsesClient│  │ Journal          │
             │ SSE + retry    │  │ events.jsonl     │
             │ reasoning 回放 │  │ blobs/ (SHA-256) │
             └───────┬────────┘  └────┬─────────────┘
                     │                │
             ┌───────▼────────┐  ┌────▼──────────────┐
             │ OpenAI 兼容网关 │  │ 恢复/回放/分支/回滚 │
             └────────────────┘  └───────────────────┘
                         │
             ┌───────────▼──────────────────────────┐
             │ WorkspaceContext（路径包含 + revision）│
             │ read / edit / write / exec / validate │
             │ rollback / job / skill / mcp__*       │
             └───────────┬──────────────────────────┘
                         │
             ┌───────────▼──────────┐
             │ ChildGuard 进程树管理 │
             │ Windows Job Object   │
             │ Unix process group   │
             └──────────────────────┘
```

一次 run 的主线（`Session::run` → `run_observed`）：

1. 组装**静态前缀**（instructions + tool schema + skills 目录），随后只追加 `input`，保证 KV-cache 前缀稳定。
2. 发 `model_request`，流式接收 `reasoning_delta` / `text_delta` / `function_call`。
3. 工具批次先做预检：只读命令跳过快照，`exec` 与 `validate` 可进入 `std::thread::scope` 真并行；结果按调用顺序写回，保证日志确定性。
4. 每个阶段落 receipt（`edit_receipt`、`changeset_receipt`、`exec_receipt`、`validation_receipt`、`rollback_receipt`），异常时可用 `changeset_recovery` 续做。
5. 循环守卫检测重复失败、编辑连败、无进展执行、验证振荡；触发后写 `paused` 并返回退出码 `5`。
6. 达到软/硬上下文水印时自动 handoff：生成结构化笔记，新 epoch 只带工作集与账本，不重复旧历史。

## 4. 核心机制

### 4.1 极简工具面

模型可见的内置工具只有 **7 个 + 2 类扩展**：

| 工具 | 设计要点 |
| --- | --- |
| `read` | 6 KiB 分页、行/字节/EOL 头、目录列表、文本/正则搜索、最多 32 文件批读、`result_ref` 回读、`history=true` 读因果时间线；重复读自动降级为指针 |
| `edit` | 精确替换，支持 `files=[...]` 原子多文件 changeset；保留 CRLF；冲突返回 `REVISION_CONFLICT` + 统一 diff |
| `write` | 新建或整体替换；与 `edit` 共享 revision 锁 |
| `exec` | 工作区根目录执行；`command` 或 `argv`；`stdin` 免临时脚本；`background` 返回 job id；忽略目录扫描需显式 `allow_large_scan` |
| `validate` | 运行配置的外部 checker，带快照、超时、进程组清理和并行执行 |
| `rollback` | 回滚到最近通过的 validate、run 起点或任意事件；支持 `paths` 与 `dry_run` |
| `job` | 后台任务 `poll/wait/kill/list` |
| `skill` | 按需加载 `SKILL.md` 正文，避免把全部技能塞进静态前缀 |
| `mcp__<server>__<tool>` | MCP 工具动态注入 |

关键取舍：**工具少而参数宽**（`additionalProperties: true`，不使用 `deny_unknown_fields`），把复杂度放在内核而不是 prompt；错误返回结构化 `code` 与可执行提示，而不是长堆栈。

### 4.2 追加式日志即事实来源

- 每个会话一个目录：`events.jsonl` + `blobs/` + `meta.json`。
- 事件类型覆盖 `user`、`model_request`、`model_response`、`tool_attempt`、`tool_result`、各类 `*_intent` / `*_receipt`、`handoff`、`paused`、`job_started/finished`。
- blob 以 SHA-256 内容寻址；大输出、snapshot、artifact 都只存引用。
- 崩溃恢复：`--resume` / `--continue` 从最后一致点继续；未完成的 changeset 有专门的恢复路径。
- `session prune --days 14 --keep 10 --gc-blobs --prune-requests` 回收冗余请求快照，但保留检查点与可回放性。

这带来了 `history`、`fork`、`branch`、`rollback`、`worker merge` 全部共享同一套语义，而不需要额外的数据库。

### 4.3 变更安全

- 所有路径经 `workspace::canonicalize_clean` + 边界检查，拒绝保留路径和逃逸 symlink。
- `edit` / `write` / `exec` 共享 workspace revision；编辑携带隐式 `observed_revision`，避免覆盖并发修改。
- 多文件 changeset 先全量预检再落盘，失败不留半成品。
- `rollback` 通过重放 manifest 恢复，而不是反向补丁；`dry_run` 先给 diff。
- `exec` 造成的文件变化会被识别并写回 observation，避免模型基于过期读继续编辑。

### 4.4 执行与输出

- `runner::ChildGuard`：Windows Job Object `KILL_ON_JOB_CLOSE`，Unix 独立进程组；子进程正常退出也不能留下后台孙进程。
- `mini_shell`：Windows 上直接解析 POSIX 子集（引号、变量、管道、重定向、`&&/||/;`、`~`、glob、内建命令），避免 `cmd.exe` / PowerShell 的转义地狱；失败时回退 Git Bash / `cmd.exe`。
- `output.rs` 三层输出：L0 原始字节留 blob；L1 去 ANSI、折叠 `\r` 进度条；L2 按工具族蒸馏 `cargo` / `pytest` / `python` / `node` 日志，成功与失败使用不同阈值。
- `exec` 明确**不做 OS 沙箱**：README 直接写明需要外部隔离。`check_repo_invariants.py` 反而禁止 bwrap/seccomp/landlock，以保持三平台行为一致。

### 4.5 长上下文与成本

- **handoff epoch**：软阈值（默认 70%）与硬阈值（85%）触发；生成确定性的交接笔记 + 工作集（最多 4 文件 / 16 KiB）+ 决策账本（`D*`/`X*`，渲染上限 1500 B）。
- **交接轮复用主工具前缀**，尽量不让 cache 整体失效；当前默认不设单次 run 上限（`0`），可按 run 配置；v2.4 曾把硬编码 6 改为可配 12 并用实验验证。
- **ContextRotGc**：按陈旧读比例切换 epoch；实测会打断缓存，因此默认 **shadow-only**（只记录不执行）。
- 模型请求侧过滤 reasoning 回放、分级工具输出、读去重、日常使用下的软交接，都是围绕「未缓存输入 token」做减法。

### 4.6 并发、分支与合并

- `branch`：从任意事件 `seq=K` 派生新会话，保留 `0..=K` 的字节级 prompt 前缀，可选回退工作区。
- `worker spawn/merge/rebase`：Worker 在隔离目录共享不可变 blob；合并走串行三方合并 + 强制 `validate` 语义门，先挡住 Write Skew 再碰主线。
- `orchestrate`：读取计划文件，按依赖并发启动 Worker，汇总 `ok / validation_failed / conflict / partial`。
- `workspace.lock` 使用有界轮询等待，而不是 `try_lock` 一次失败即报错。

### 4.7 传输层

- 无状态 Responses API SSE 客户端；`reasoning`、`function_call`、`function_call_output` 可回放。
- 重试覆盖 429/500/502/503/504/520/522/524 与 `proxy read timeout` 等关键词；SSE 中断可恢复 delta。
- 记录 `cached_input_tokens`，为成本分析提供口径。

### 4.8 前端

- `source_harness-tui` 是**单进程**：Ratatui 主循环与 Session worker 同进程，用 `mpsc` + `AtomicBool` 取消；无守护进程、无回环 TCP、无托盘宿主。
- 能力包括：会话选择器、时间线侧栏、checkpoint/branch 展示、鼠标选择与剪贴板、`Esc` 取消（20 ms 进程树 kill）、冷启动从 journal 回放。
- 唯一跨进程通道是可选 `serve --stdio` JSONL，留给未来 Electron/IDE 前端。

### 4.9 配置、技能与 MCP

优先级（`src/config.rs`）：CLI > 环境变量 > 工作区 `model.json`（仅窗口/超时）> 工作区 `config.json` > 全局 `~/.sourceharness/config.json` > 内置默认。`docs/config-limits.md` 已把 14 个限制字段、环境变量、CLI 覆盖范围写成表。

技能从 `~/.sourceharness/skills/` 与 `<workspace>/.sourceharness/skills/` 发现，按名称排序后只把目录追加到静态前缀，正文用 `skill` 工具按需读。MCP 配置同样全局 + 工作区合并，stdio 子进程由 Session 直接持有并在 drop 时终止。

## 5. 迭代史

| 阶段 | 日期 | 主题 | 代表提交 / 标签 |
| --- | --- | --- | --- |
| Stage 1 | 11-26 | 工具契约实验：结果有界、错误 slim、折叠、双 Host 对照 | `9defa3e` … `cb4e6ab` |
| 内核重写 | 11-26 | 用 Responses API 工具内核替换原型 | `cb4e6ab` |
| 会话化 | 11-27 | 可恢复会话、版本化证据、循环守卫、compact 工具面、Qwen/DeepSeek 基准 | `65f53fa`、`6303a31`、`028ad8f` |
| v2.0 | 11-28 | 精简工具、原子多文件编辑、并行 validate、时间线分支、Worker 合并门 | `9cd9c67`、`8697d60`、tag `v2.0` |
| v2.1.x | 11-29 | 受控子进程、durability、快照复用、merge/rebase、真实仓库 bootstrap | `620503b` … `fd4bfd4`，tags `v2.1`–`v2.1.2` |
| v2.2 | 11-29 | 手动/自动 handoff、缓存 token 记账、orchestrate fan-in | `641a97a`、`bbe5acf`、tag `v2.2` |
| v2.3 | 11-30 | 入口折叠、决策账本、可配交接上限、1000 题通宵 | `9e45c08`、`b22f055`、tag `v2.3` |
| v2.4 | 11-30 | 工作集预热、时间线遗忘、ContextRotGc、三臂 A/B、与 pi 对比 | `0382a6f`、`8431a45`、tag `v2.4` |
| v2.5 | 11-30 → 12-01 | stdio serve + Ratatui TUI、mini_shell、时间线侧栏 | `4bc72c9`、`e3c0fa7`、tag `v2.5` |
| 前端收敛 | 12-02 → 12-03 | 鼠标/剪贴板、托盘宿主、端到端取消、单进程重构删除托盘 | `2294a0b`、`a1da24d`、`2127f86` |
| 配置收敛（未打 tag） | 12-04 | 全部限制走一条优先级链、TUI 拆分、CI 固定工具链、锁改为有界等待 | `ef04790`、`fe29df6`、`20a3e7a` |
| v2.7 | 12-08 → 12-10 | 会话目录、技能、MCP、serve 会话管理、TUI 选择器、token 瘦身、reasoning/回滚/传输加固 | `0fa8ede`、`7c56093`、`f1412c1` |

### 演进主线

1. **先证明契约，再堆功能**（11-26）：早期提交几乎都在做 A/B 与「下一次调用是否正确」的验证，而不是直接加工具。
2. **把会话变成一等公民**（11-27）：journal 落地后，恢复、证据、回滚成为后续所有能力的地基。
3. **v2.0 定型**：7 工具 + 变更安全 + 并发合并，之后基本不再扩工具面。
4. **v2.1–v2.2 补可靠性**：进程树、持久化、快照、handoff；性能问题开始用 token 成本度量。
5. **v2.3–v2.4 做成本工程**：折叠、账本、工作集、GC，每个都用多臂实验决定是否默认开启。
6. **v2.5 做产品化前端**，随后主动删除托盘/守护进程，回到单进程。
7. **12-04 之后收敛配置与生态**：一条优先级链、技能、MCP、会话管理、CI 不变量（版本号在 12-08 直接跳到 2.7.0）。

## 6. 工程方法（这个项目最值得借鉴的部分）

- **证据驱动**：`docs/evidence/` 每个目录都有 `README.md` + `provenance.json` + 逐例 `.jsonl.gz`，记录二进制 SHA-256、模型、网关、命令、逐例结果；结论可以被重跑。
- **双臂/多臂 A/B**：v2.4 用 A（v2.3）/ B（新内核 shadow）/ C（GC 开启）三臂各 120 次运行，得出「B 省 5.95% 成本、C 反而贵 2.58%」，于是 GC 默认 shadow-only。
- **接受负结果**：`dd6231a` 删除了 3800 行的 kernel budget gate；v2.4 phase2 明确写「96/100 vs 96/100，提升来自语料校准而不是账本」。
- **不变量脚本化**：`scripts/check_repo_invariants.py` 把「不做 OS 沙箱」「不做双模式开关」「模型输入宽松」「单进程无守护」变成 CI 检查，而不是文档口号。
- **CI 与本地一致**：`rust-toolchain.toml` 固定版本，CI 先校验 pin 再构建；Windows/Linux/macOS 三平台矩阵。
- **失败分类**：1000 题结果按 shape 与失败原因拆开（答案不符、保护文件被改、引用缺失、未验证等），而不是只报一个通过率。

## 7. 关键决策与代价

| 决策 | 理由 | 代价 / 风险 |
| --- | --- | --- |
| `exec` 不做 OS 沙箱 | 三平台行为一致，Windows 无成熟等价物 | 不能直接跑不可信 prompt；依赖外部隔离 |
| 单进程、无守护进程 | 生命周期简单，冷启动靠 journal 恢复 | 不能常驻后台；跨进程集成只剩 stdio |
| 追加式 journal 为唯一事实源 | 恢复/回滚/分支/合并共享语义 | 日志与 blob 会膨胀，需要 prune |
| 静态前缀优先于功能丰富 | KV-cache 命中直接决定成本 | 技能正文、动态信息不能随便进 prompt |
| 只保留 7 个内置工具 | 降低模型选择成本与 schema token | 复杂操作要靠 `exec` 组合 |
| 删除 kernel budget gate | 行数上限阻碍必要修复，收益低 | 内核规模重新靠 review 控制 |
| Windows 自带 mini_shell | 避开 `cmd`/PowerShell 引号问题，降低延迟 | 需长期维护 POSIX 子集与边界行为 |
| 证据入库（gz） | 结论可审计、可复现 | 仓库体积增长；`reports/` 生成物需额外策略 |

## 8. 关键基准数据（摘自证据归档）

| 运行 | 结果 | 备注 |
| --- | --- | --- |
| v2.0 · Track A 1000 题（live，32 workers） | **955/1000** | 6,141 请求，p95 15.2 s，缓存命中 84.6% |
| v2.0 · Track B 机制 100 题 | 97/100 live；100/100 scripted | 合并门 `ok 25 / validation_failed 8 / conflict 4` |
| v2.1.2 架构验证 200 题 | 100/100 scripted；100/100 live（复跑 99/100） | 10 个 shape，覆盖进程/持久化/并发/时间线 |
| v2.2 phase2 | 200/200 | 100 scripted + 100 live |
| v2.3 通宵 1000 题 | **986/1000（98.6%）** | 848 次 handoff，degraded 0.6%，缓存 82.85%，orchestrate 平均加速 2.04× |
| v2.4 三臂 A/B（120 run/臂） | B vs A：输入 −5.27%，有效成本 −5.95%；C vs B：成本 +2.58% | GC 默认 shadow-only |
| v2.4 `long-handoff-2w` 100 题 | 96/100 vs 对照 96/100 | 交接少 12%，有效成本 −5%，`HANDOFF_LIMIT_REACHED` 0 vs 1 |
| 与 pi 同题 100 对 | SourceHarness **100/100**，pi **31/100** | like-for-like 44 对：有效成本 3.55×、p50 4.1×、输入 token 4.78× |

> 注意：这些数字来自特定网关（`127.0.0.1:3425/v1`）与 `auto/deepseek-v4.1-flash-1017`，不能直接外推到其他模型或公网服务。

## 9. 当前状态与风险

**工作区状态**：没有未提交的已跟踪改动，仅有 6 项未跟踪的分析产物：

- `docs/config-limits.md`
- `reports/pi-eval-tool-calls-2026-12-09.csv`
- `reports/pi-eval-tool-calls-2026-12-09.jsonl`
- `reports/tool-calls-2026-12-09/`
- `reports/verify-fix-f6ac6a0.md`
- `scripts/export_tool_calls.py`

这些都是有价值的内容，建议要么入库，要么明确写进 `.gitignore`，避免长期悬空。

### 风险清单

1. **版本与标签漂移**：`Cargo.toml` 是 `2.7.0`，但 tag 只到 `v2.5`；v2.6/v2.7 没有对应标签或 CHANGELOG。对外部读者不友好。
2. **双语言维护**：Rust 内核 33k 行 + Python 评测 13.8k 行。评测脚本里有大量一次性语料生成器（`phase14_*`、`v21_*`、`v22_*`、`v23_*`、`v24_*`），需要定期归档或合并。
3. **大文件**：`handoff.rs` 2,193 行、`mini_shell.rs` 1,897 行、`manage.rs` 1,777 行、`serve.rs` 1,654 行。虽然已按模块拆分，但这四个仍是后续 review 的热点。
4. **测试分布不均**：`src/session/tests.rs` 43 个测试、`tests/session_recovery.rs` 28 个，占了相当比例；传输层、MCP、技能、TUI 的单元测试相对薄。
5. **平台偏斜**：Windows 特有逻辑（mini_shell、Job Object、verbatim 路径）在本地验证充分，但 Linux/macOS 主要靠 CI 编译与通用测试；建议补 Linux/macOS 专属用例（signal、process group、PDEATHSIG）。
6. **安全边界**：`exec` 无沙箱是明确设计，但用户如果直接拿它跑外部 prompt，风险由宿主承担；README 已警告，仍建议在 CLI 启动时对大范围写操作做一次显式提示。
7. **仓库体积**：`docs/evidence/` 与 `reports/` 里含大量 `.jsonl.gz` 与生成物，需要确认 `.gitignore`/LFS 策略，避免 clone 变慢。

## 10. 建议的下一步

| 优先级 | 动作 | 收益 |
| --- | --- | --- |
| P0 | 补 `v2.6` / `v2.7` tag 与 `CHANGELOG.md`；把 6 项未跟踪产物归位 | 版本可追溯，工作区干净 |
| P0 | 给 `docs/config-limits.md`、`reports/verify-fix-f6ac6a0.md` 加索引链接 | 文档可发现 |
| P1 | 拆 `handoff.rs` / `manage.rs`：handoff 笔记渲染、工作集、账本各自成模块 | 降低 review 与回归成本 |
| P1 | 把评测脚本按世代收进 `scripts/archive/`，只保留当前 runner + checker | 减少 13.8k 行带来的认知负担 |
| P2 | 增加 Linux/macOS 专项用例（进程组、信号、PDEATHSIG、剪贴板） | 兑现三平台承诺 |
| P2 | 将 `docs/evidence` 的 `provenance.json` 生成过程脚本化 | 新实验更容易保持同等证据标准 |
| P3 | 把内核契约（v2.3/v2.4 已有文档）提升为正式 `docs/kernel-contract.md` | 外部集成者不必读源码 |

## 11. 快速上手与验证

```powershell
# 构建
cargo build --release --workspace

# 运行（需要网关与密钥）
source_harness agent --root <dir> --session demo --prompt "..." --checks checks.json
source_harness-tui  --root <dir> --session demo

# 会话管理
source_harness session list
source_harness history --root <dir> --session demo --timeline
source_harness branch --root <dir> --from demo --to alt --event 12 --lesson "..."

# 仓库门禁
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
python -B scripts/check_repo_invariants.py
cd scripts; python -B -m unittest discover -p "test_*.py"
```

## 12. 总结

SourceHarness 的竞争力不在「功能多」，而在三件事：

1. **可恢复性**：journal + blob + receipt 让恢复、回滚、分支、合并共享同一套事实，长程任务不会因为一次崩溃或上下文爆掉而重来。
2. **成本纪律**：静态前缀、工具输出折叠、handoff、工作集、账本，每一个都用真实模型 A/B 决定默认值；连「不采纳」也有证据。
3. **可验证的工程习惯**：不变量进 CI、基准带 provenance、负结果照实记录。

它当前更像一个**成熟的个人/团队级 Agent 内核**：内核稳定、证据充分，但外围（版本文档、评测脚本归档、跨平台专项测试）还有收敛空间。如果继续迭代，优先把「版本叙事」和「证据/脚本生命周期」补齐，收益会比再加一个工具更大。

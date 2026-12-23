# SourceHarness 工具调用错误率评估（2026-12-17 ~ 2026-12-20）

> 范围：5 个 Orca 工作区（`SourceHarness/gurnard`、`wavealstra_harness/ponyfish`、`SerialPortTool/shad`、`ProbeBench/probebench-dev`、`snap/*`）下的 19 个 `session.db`，其中 3 个空库、16 个有数据。本报告剔除正在运行、且本身就是本次分析过程的 `gurnard:acp-06`，以 **15 个历史会话 / 104 个 run / 2,998 次工具调用 / 146 次工具错误** 为统计口径。
> 数据源：各工作区 `.sourceharness/sessions/<name>/session.db` 的 `events`、`blobs` 表（SQLite WAL，只读打开）。
> 代码基线：`gurnard` 分支 `1608fed`（`fix(session): include workspace root in path errors and prioritize narrowing scans`）；主仓 `main` 已到 `3df9655`（v3.1.0）。快照时间：2026-12-20 22:50 CST。全部时间为 CST（UTC+8）。
> 卫生：本文只保留聚合结果与少量命令摘要，不包含原始 session dump / JSONL / CSV；原始日志留在本地 `session.db`。

---

## 一、结论摘要

1. **整体错误率没有单调上升。** 15 个会话的原始工具错误率是 **146 / 2,998 = 4.87%**，按天为 **6.03% → 2.78% → 4.89% → 4.86%**；去掉“命令自身非零退出”的 `EXEC_FAILED` 后只有 **56 / 2,998 = 1.87%**（按天 1.51% / 0% / 2.25% / 1.80%），基本持平。
2. **“错误率越来越高”的体感主要来自两条长验证型会话**：`ponyfish:acp-05`（38/293 = 13.0%）和 `ProbeBench:acp-01`（14/132 = 10.6%）。两者去掉 `EXEC_FAILED` 后分别为 2.7% 和 1.5%；错误集中在任务自身的 Electron/cargo 测试红绿循环，不是 harness 故障。
3. **错误构成**：`EXEC_FAILED` 90 次，占全部错误的 **61.6%**（占全部调用 3.00%）；守卫/路径/超时/取消类 34 次（23.3%，占调用 1.13%）；模型编辑参数/锚点类 22 次（15.1%，占调用 0.73%）。
4. **工具层近期改动没有回归。** 旧 `tools_revision=5f17351278`（cd41cdb 前）493 次调用，错误率 5.68%，守卫/路径拒绝率 1.62%；新 `tools_revision=934442ce29`（cd41cdb 后）2,505 次调用，错误率 4.71%，守卫/路径拒绝率 1.04%。旧版已知的 `rg --glob '!artifacts/**'` 误杀、workspace 内绝对路径 edit 误杀在新会话中均为 0。
5. **真正值得处理的三个摩擦点**：
   - **编辑锚点过期**：22 次编辑参数错误中 `TEXT_NOT_FOUND` 10 次，**10/10 都发生在同 run 内该文件已被成功 edit 过的前提下**（其中 8/10 还读过文件）；集中在 `shad:acp-02`（14/260 次 edit 出错，5.4%），单次 100 次调用窗口在 12-20 15:07 的非 EXEC 错误峰值因此达到 7%。
   - **重复失败守卫实际从未升级**：146 条错误结果的 guard 全部是 `REPEATED_FAILURE / state=observe / count=1`，没有 warn/pause；4 次 `paused` 全部是 `USER_CANCELLED`。默认阈值 10（exec stall 还要 ×2 = 20），且任何一次成功 edit 都会打断计数链——`ponyfish:acp-05` 连续 11 次 `genui-live-smoke` 失败（最长同命令 4 连败）期间均有 edit 夹在中间，所以守卫始终只观察。
   - **`.sourceharness` 只读检查的路径摩擦**：`read` 会因保留目录返回 `INVALID_PATH`，`exec find .sourceharness/sessions` 会触发 `EXEC_IGNORED_DIRECTORY`，模型需要绕道 `ls` + `sqlite3`/Python 才能看会话库（dogfooding 场景下会遇到）。
6. **评估口径需要拆分**：`scripts/export_tool_calls.py` 目前把 `tool_result.status == "error"` 全部算作错误，导致 `EXEC_FAILED`（测试红→绿，是任务进展信号）淹没真正的工具摩擦。建议 summary 至少分 `task_exec_failed` / `guard_path` / `model_edit_arg` 三类并分别报率。

---

## 二、数据与方法

### 2.1 数据口径

- **工具调用**：`kind='tool_attempt'` 事件；**工具错误**：对应 `tool_result` 的 `status == "error"`（按 `call_id` 关联）。
- **错误分类**（本报告自定义）：
  | 类 | 代码 | 含义 |
  |---|---|---|
  | 任务命令失败 `task_exec_failed` | `EXEC_FAILED`（含 `job` 工具透传的失败） | 测试/构建/脚本/git 非零退出，是任务反馈，不等于 harness 故障 |
  | 守卫/路径/超时/取消 `guard_path` | `EXEC_IGNORED_DIRECTORY`、`INVALID_PATH`、`EXEC_BROAD_SCAN`、`EXEC_SUITE_PIPE`、`EXEC_TIMEOUT`、`EXEC_CANCELLED` | 工具契约拒绝、命令超时或用户取消 |
  | 模型编辑参数 `edit_arg` | `TEXT_NOT_FOUND`、`INVALID_ARGUMENT`、`AMBIGUOUS_MATCH`、`OVERLAPPING_EDITS`、`NO_OP_EDIT` | 模型给的编辑锚点/参数不合法 |
  | 其他 | 其余 | 本样本没有 |
- `seq` 取 `tool_attempt` 的 `seq`（与 `scripts/export_tool_calls.py` 一致；对应 `tool_result` 的 seq 会略大几号）。
- 模型调用轮次取 `model_response` 事件数；token 取 `model_response.usage` 求和。
- **排除本次分析会话**：`SourceHarness/gurnard:acp-06`（22:34 开始、仍在增长，包含本评估自身产生的工具调用）。另有一个全局默认会话 `~/.sourceharness/sessions/default`（12-16 ~ 12-18，17 次调用、0 错误、126 个事件），仅作历史参考，不计入上表。

### 2.2 覆盖情况

| 工作区 | 会话数（非空） | 空库 | 调用数 | 错误数 | 错误率 | 非 EXEC 错误率 |
|---|---:|---:|---:|---:|---:|---:|
| `SourceHarness/gurnard` | 4（acp-01/02/05/06，acp-06 已剔除） | acp-03、acp-04 | 236 | 13 | 5.51% | 1.27% |
| `wavealstra_harness/ponyfish` | 5（acp-01..05） | — | 952 | 71 | 7.46% | 2.52% |
| `SerialPortTool/shad` | 1（acp-02） | acp-01 | 1,195 | 27 | 2.26% | 1.59% |
| `ProbeBench/probebench-dev` | 1（acp-01） | — | 132 | 14 | 10.61% | 1.52% |
| `snap/*` | 5（amphipod、ladyfish、shovelnose、butterfish×2） | — | 483 | 21 | 4.35% | 1.66% |
| **合计** | **15** | 3 | **2,998** | **146** | **4.87%** | **1.87%** |

### 2.3 限制

- 观察性评估，不是同任务 A/B；各会话任务类型差异很大（代码修复、UI/Electron 验证、Rust/Go/Python 测试、纯分析）。
- 按天样本少（12-17 只有 2 个会话、199 次调用；12-18 只有 108 次），日粒度比率波动受单条长会话支配。
- 当前工作区只有 `session.db`，没有 MyBuddy 等外部运行库；因此以 session 事件为唯一事实源。
- `EXEC_FAILED` 含预期中的测试失败、临时诊断脚本错误、工具链缺失（如 `esfmt`/`cargo-fmt` 未安装），不能直接与“基础设施故障率”混为一谈。
- `acp-06` 是正在进行的分析会话，未计入；文内提到它时单独注明。

---

## 三、总体数据

### 3.1 总览

- 2,998 次工具调用，146 次错误（**4.87%**），104 个 run；**65/104 个 run 全程 0 错误**（62.5%），39 个 run 出现过错误。
- 1,981 轮模型响应；输入 510.76M tokens（其中 503.30M 命中缓存，98.5%），输出 2.04M tokens，reasoning 1.12M tokens。
- 15 个会话中只有 1 个（`snap/shovelnose:acp-01`，14 次调用）完全无错误。
- 错误高度集中：`ponyfish:acp-05`（38）+ `shad:acp-02`（27）+ `ProbeBench:acp-01`（14）= **79/146 = 54.1%**；前 4 个会话占 62.3%（再加 `ponyfish:acp-03` 12）。
- 单 run 最多 22 次错误：`ponyfish:acp-05` run 4（111 次调用，19.8%），其余 13 个 run 中 10 个为 0 错误。

### 3.2 分工具统计

| 工具 | 调用数 | 错误数 | 错误率 | 错误构成 |
|---|---:|---:|---:|---|
| `exec` | 1,972 | 116 | 5.88% | 88 `EXEC_FAILED` + 21 `EXEC_IGNORED_DIRECTORY` + 2 `EXEC_BROAD_SCAN` + 2 `EXEC_SUITE_PIPE` + 2 `EXEC_TIMEOUT` + 1 `EXEC_CANCELLED` |
| `edit` | 508 | 25 | 4.92% | 22 编辑参数/锚点 + 3 `INVALID_PATH`（旧版绝对路径误杀、外部路径、`~/.bashrc`） |
| `write` | 133 | 3 | 2.26% | 3 `INVALID_PATH`（均为写 `/tmp` 越界） |
| `read` | 368 | 0 | 0.00% | — |
| `job` | 16 | 2 | 12.50% | 2 `EXEC_FAILED`（后台测试/race 失败透传） |
| `skill` | 1 | 0 | 0.00% | — |
| **合计** | **2,998** | **146** | **4.87%** | |

> 注：`EXEC_FAILED` 总数 90 = `exec` 88 + `job` 2；按百分比看，`job` 样本太小（16 次）不具代表性。

### 3.3 错误代码分布

| 代码 | 次数 | 占全部错误 | 占全部调用 | 归类 | 典型含义 |
|---|---:|---:|---:|---|---|
| `EXEC_FAILED` | 90 | 61.6% | 3.00% | task_exec | 测试/构建/脚本/git 非零退出 |
| `EXEC_IGNORED_DIRECTORY` | 21 | 14.4% | 0.70% | guard | 递归扫描命中被快照排除的目录 |
| `TEXT_NOT_FOUND` | 10 | 6.8% | 0.33% | edit_arg | `old_text` 在现文件中不存在 |
| `INVALID_PATH` | 6 | 4.1% | 0.20% | guard/path | 越界写/保留目录/外部路径（1 次为旧版误杀） |
| `INVALID_ARGUMENT` | 5 | 3.4% | 0.17% | edit_arg | JSON 截断（3）、重复路径（1）、缺 `old_text`（1） |
| `AMBIGUOUS_MATCH` | 3 | 2.1% | 0.10% | edit_arg | `old_text` 多处匹配 |
| `EXEC_BROAD_SCAN` | 2 | 1.4% | 0.07% | guard | `find /` 无 `-maxdepth` |
| `EXEC_SUITE_PIPE` | 2 | 1.4% | 0.07% | guard | `cargo test | tail` 截断套件汇总 |
| `EXEC_TIMEOUT` | 2 | 1.4% | 0.07% | guard/timeout | 600s Go bench、60s app 启动挂起 |
| `NO_OP_EDIT` | 2 | 1.4% | 0.07% | edit_arg | 新旧文本相同，未写入 |
| `OVERLAPPING_EDITS` | 2 | 1.4% | 0.07% | edit_arg | 同一 changeset 内锚点重叠 |
| `EXEC_CANCELLED` | 1 | 0.7% | 0.03% | guard/cancel | 用户取消 run 4 |
| **合计** | **146** | **100%** | **4.87%** | | |

- 按大类：`task_exec_failed` 90；`guard_or_path`（含超时/取消）34；`edit_arg` 22。
- **非 `EXEC_FAILED` 的真实工具摩擦 = 56 次 = 1.87%**。

### 3.4 分天趋势

| 日期（CST） | 会话数 | 调用 | 错误 | 错误率 | `EXEC_FAILED` | 守卫/路径等 | 编辑参数 | 非 EXEC 错误 | 非 EXEC 错误率 |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 12-17 | 2 | 199 | 12 | 6.03% | 9 | 3 | 0 | 3 | 1.51% |
| 12-18 | 2 | 108 | 3 | 2.78% | 3 | 0 | 0 | 0 | 0.00% |
| 12-19 | 7 | 1,023 | 50 | 4.89% | 27 | 17 | 6 | 23 | 2.25% |
| 12-20（不含 acp-06） | 4 | 1,668 | 81 | 4.86% | 51 | 14 | 16 | 30 | 1.80% |
| **合计** | **15** | **2,998** | **146** | **4.87%** | **90** | **34** | **22** | **56** | **1.87%** |

### 3.5 分会话明细

| 会话 | 窗口（CST） | runs | 调用 | 错误 | 错误率 | EXEC_FAILED | 守卫/路径等 | 编辑参数 | 非 EXEC 错误率 | rounds |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| `snap/amphipod:acp-01` | 12-17 09:46–11:14 | 9 | 119 | 4 | 3.4% | 3 | 1 | 0 | 0.8% | 127 |
| `snap/ladyfish:acp-01` | 12-17 11:18–11:54 | 2 | 80 | 8 | 10.0% | 6 | 2 | 0 | 2.5% | 74 |
| `snap/shovelnose:acp-01` | 12-18 13:23–13:24 | 1 | 14 | 0 | 0.0% | 0 | 0 | 0 | 0.0% | 7 |
| `snap/butterfish:acp-01` | 12-18 13:25–14:50 | 4 | 94 | 3 | 3.2% | 3 | 0 | 0 | 0.0% | 52 |
| `wavealstra_harness/ponyfish:acp-01` | 12-19 07:48–08:10 | 4 | 84 | 7 | 8.3% | 3 | 4 | 0 | 4.8% | 54 |
| `SourceHarness/gurnard:acp-01` | 12-19 08:19–20:57 | 11 | 126 | 7 | 5.6% | 6 | 1 | 0 | 0.8% | 100 |
| `wavealstra_harness/ponyfish:acp-02` | 12-19 09:43–11:47 | 9 | 259 | 8 | 3.1% | 2 | 3 | 3 | 2.3% | 165 |
| `wavealstra_harness/ponyfish:acp-03` | 12-19 12:47–14:18 | 8 | 220 | 12 | 5.5% | 9 | 1 | 2 | 1.4% | 160 |
| `wavealstra_harness/ponyfish:acp-04` | 12-19 19:37–12-20 11:30 | 6 | 96 | 6 | 6.2% | 3 | 3 | 0 | 3.1% | 57 |
| `SourceHarness/gurnard:acp-02` | 12-19 21:11–12-20 11:36 | 8 | 62 | 4 | 6.5% | 3 | 1 | 0 | 1.6% | 62 |
| `snap/butterfish:acp-02` | 12-19 21:26–23:14 | 6 | 176 | 6 | 3.4% | 1 | 4 | 1 | 2.8% | 117 |
| `wavealstra_harness/ponyfish:acp-05` | 12-20 09:02–15:27 | 14 | 293 | 38 | **13.0%** | 30 | 6 | 2 | 2.7% | 236 |
| `SerialPortTool/shad:acp-02` | 12-20 10:33–15:13 | 19 | 1,195 | 27 | 2.3% | 8 | 5 | 14 | 1.6% | 654 |
| `SourceHarness/gurnard:acp-05` | 12-20 12:09–12:31 | 2 | 48 | 2 | 4.2% | 1 | 1 | 0 | 2.1% | 30 |
| `ProbeBench/probebench-dev:acp-01` | 12-20 20:59–21:22 | 1 | 132 | 14 | **10.6%** | 12 | 2 | 0 | 1.5% | 86 |

---

## 四、“错误率越来越高”是否成立

### 4.1 时间序列

- 按天原始错误率：**6.03% → 2.78% → 4.89% → 4.86%**；去掉 `EXEC_FAILED`：**1.51% → 0% → 2.25% → 1.80%**。没有持续上升。
- 100 次调用滑动窗口里真正显眼的尖峰只有三个，且都能归因到单条会话/单类问题：
  | 窗口起点（CST） | 错误/调用 | 非 EXEC 错误 | 来源 |
  |---|---:|---:|---|
  | 12-20 09:05 | 22/100（22.0%） | 4 | `ponyfish:acp-05` run 4 的 Electron + pnpm 验证循环 |
  | 12-20 15:07 | 8/100（8.0%） | 7 | `shad:acp-02` 的编辑锚点/参数错误集中段 |
  | 12-20 21:05 附近（整条会话） | 14/132（10.6%） | 2 | `ProbeBench:acp-01` 单 run 的 cargo 测试红绿循环 |
  | 12-17 10:49 | 8/100（8.0%） | 2 | `snap/ladyfish` 编译/类型检查失败 |
- 200 次调用窗口最高 25/200（12.5%，12-19 22:57 起，含 `butterfish:acp-02` 与 `ponyfish:acp-05` 起始段），次高 21/200（10.5%，12-20 15:07 起）。

### 4.2 错误集中度

- 前 3 个会话贡献 79/146（**54.1%**）的错误；前 4 个 62.3%。
- 104 个 run 中 65 个完全干净（62.5%），16 个只有 1 次错误，8 个 2 次，6 个 3–5 次，6 个 6–10 次，仅 3 个 >10 次（最高 22、14、12）。
- 按 run 长度分桶，错误率也不是随长度单调上升：

| run 调用数 | run 数 | 调用数 | 错误数 | 错误率 |
|---|---:|---:|---:|---:|
| 1–5 | 40 | 105 | 2 | 1.90% |
| 6–20 | 27 | 284 | 14 | 4.93% |
| 21–50 | 19 | 584 | 25 | 4.28% |
| 51–100 | 10 | 660 | 27 | 4.09% |
| 101–200 | 6 | 786 | 61 | 7.76% |
| ≥201 | 2 | 579 | 17 | 2.94% |

“体感变高”的直接来源：最近几个会话（`ponyfish:acp-05`、`ProbeBench:acp-01`）恰好都是验证密集型长任务，且原始计数把 `EXEC_FAILED` 全部算作错误；`shad:acp-02`（1,195 次调用、最大样本）原始错误率反而只有 2.26%。

---

## 五、重点会话复盘

### 5.1 `wavealstra_harness/ponyfish:acp-05`（38/293，13.0%）

- 14 个 run 中 10 个 0 错误；全部 38 次错误集中在 4 个 run：
  | run | 用户输入（节选） | 调用 | 错误 | 主要错误 |
  |---:|---|---:|---:|---|
  | 4 | “全部做完，然后真实任务测试，通过后提交并推送” | 111 | 22 | `EXEC_FAILED` 18、`OVERLAPPING_EDITS` 1、`INVALID_PATH` 1、`AMBIGUOUS_MATCH` 1、`EXEC_CANCELLED` 1 |
  | 695 | “你处理完 5173 继续真实任务” | 13 | 2 | `EXEC_FAILED` 2（genui-live-smoke） |
  | 879 | 执行 dots delivery 计划 | 102 | 7 | `EXEC_FAILED` 7（typecheck/desktop smoke） |
  | 1614 | 按 BloubBot 实测源码整理落地清单 | 38 | 7 | `EXEC_FAILED` 3、`EXEC_IGNORED_DIRECTORY` 4 |
- **30 次 `EXEC_FAILED` 都是任务自身的验证/工具链问题**：
  - `genui-live-smoke` 11 次（run 4：09:12–09:44 连续尝试 9 次左右；run 695：09:46、09:47 再失败 2 次）；失败原因在 `Timeout`、`AssertionError`、卡片高度断言之间切换。
  - `chat-resync-desktop` 4 次（含 09:10 用 `git stash -u` 做基线复现同样失败）、`pnpm run typecheck` 3 次、`chat-reply-content` 2 次、`dots-desktop`/`dots-delivery-smoke` 各 2 次、`dots-avatar-smoke` 1 次、`pnpm add` 2 次（`ERR_PNPM_ADDING_TO_ROOT` / lockfile 过程）、1 次 git stash 包装命令。
  - 这不是“pnpm 坏了”：同一会话里 `pnpm run typecheck && pnpm run lint:invariants && ...`、`test:detail-card-layout-stability` 等随后通过；失败集中在被测 UI 卡片高度/Electron 冒烟断言。
- **循环与中断**：
  - run 4 在 09:24:57、09:26:05、09:27:34、09:35:31 连续 4 次以完全相同命令运行 `genui-live-smoke`（均 exit 1），每次失败后都夹着一次成功的 `edit`（op 4.70.1 / 4.72.1 / 4.74.1 / 4.76.1，状态 ok）；09:44:10 又一次失败，09:44:18 被用户取消（`EXEC_CANCELLED`）。
  - run 695 在 09:46、09:47 再失败两次，09:48:55 改用 `pnpm run typecheck && test:chat-reply-content && test:detail-card-layout-stability` 通过；run 784 重新编辑 `genuiInlineHeight.ts` 并 `typecheck + git commit` 成功（含 `fix(genui): preserve overflow state in HTML preview height cache`）。
- **守卫表现**：这些失败结果全部是 `REPEATED_FAILURE / observe / count=1`；虽然同命令 4 连败，但因为每次之间都有成功 edit，守卫计数链每次都被打断（见第八节）。
- **其余 8 次非 EXEC 错误**：4 次 `EXEC_IGNORED_DIRECTORY`（见第六节）、1 次 `INVALID_PATH`（写 `/tmp/genui-live-smoke.cjs`）、1 次 `EXEC_CANCELLED`（用户取消）、1 次 `OVERLAPPING_EDITS`（package.json）、1 次 `AMBIGUOUS_MATCH`（tmp smoke 脚本），后两次的下一次同文件编辑均成功。
- 去掉 `EXEC_FAILED` 后错误率 8/293 = **2.7%**；问题在模型验证策略（反复跑慢 Electron E2E）和任务本身，而不是工具层。

### 5.2 `ProbeBench/probebench-dev:acp-01`（14/132，10.6%）

- 单 run 86 轮、132 次调用、21:00–21:22（约 22 分钟），模型 `deepseek-v4.1-flash-1214`、effort `max`，输入 23.5M tokens（98.5% cached）、output 235k（reasoning 132k）。
- 14 次错误构成：
  - `EXEC_SUITE_PIPE` 1 次（21:00:26）：`cargo test --workspace 2>&1 | tail -100; echo '---gh---'; which gh && gh auth ...` 被整条拒绝；模型随后拆开执行。守卫按设计正确，但复合命令中非测试段也被一起拒绝（轻微摩擦）。
  - `EXEC_FAILED` 12 次，全部是 cargo 测试/构建/格式化命令（exit 101 共 11 次，exit 1 共 1 次）：
    - `cargo test -p transport` ×3（21:05:15 / 21:05:25 / 21:05:28，exit 101）——三次之间都有编辑（workspace revision：`00a110d3` → `6be2ea92` → `3804074d`）；
    - `grep ...; cargo test -p pipeline` + `cargo test -p pipeline` ×2（21:07:03–21:07:30）；
    - `cargo test -p daemon --test stage1 -- --nocapture` ×2（21:16:05/11）；
    - `cargo test --workspace`/manifest 修复与 `cargo test -p transport --features probe-rs-backend`（21:19:07/18）；
    - 追加 stage1 测试后 `cargo test`（21:20:08，exit 101）；
    - `cargo fmt` 不存在（21:21:15，exit 1：`'cargo-fmt' is not installed for toolchain 1.100.1`）。
  - `INVALID_PATH` 1 次：`write` 目标 `/tmp/placeholder.rs`（工作区外），正确拒绝；模型改用工作区内路径。
- 去掉 `EXEC_FAILED` 后 2/132 = **1.5%**。这是典型的新仓库测试红绿循环：12 个失败全部在随后的编辑/重跑里推进，不是 harness 故障。
- 该会话的 guard 同样全部 `observe/count=1`，因为三次 `cargo test -p transport` 之间都有成功编辑。

### 5.3 `SerialPortTool/shad:acp-02`（27/1,195，2.3%；编辑错误集中区）

- 长会话：19 个 run、654 轮模型响应、1,195 次工具调用；输入 246.9M tokens（98.9% cached）、输出 925k（reasoning 525k）。整体错误率只有 2.26%，非 EXEC 1.59%。
- 错误构成：`edit` 14 次（260 次 edit 的 5.4%）、`exec` 11 次（其中 `EXEC_FAILED` 7、`EXEC_IGNORED_DIRECTORY` 1、`EXEC_TIMEOUT` 2）、`job` 1 次 `EXEC_FAILED`、`write` 1 次 `INVALID_PATH`。
- **编辑错误 14 次**全部集中在两个长 run（run 4456：357 次调用、12 错；run 1498：222 次调用、5 错）和收尾 run 6508（2 错）：
  - `TEXT_NOT_FOUND` 9 次（run 1498：3；run 4456：6）；`AMBIGUOUS_MATCH` 2（framing.go 匹配 193/216 行；recording_ui_test.go 匹配 188/263 行）；`NO_OP_EDIT` 1（新旧字节相同）；`OVERLAPPING_EDITS` 1（phase1_test.go）；`INVALID_ARGUMENT` 1（缺 `old_text`）。
  - **10 次 `TEXT_NOT_FOUND`（含 `ponyfish:acp-02` 1 次）全部发生在同 run 内该文件已经被成功 edit 过之后**；`shad` 的 9 次中 8 次此前还 read 过该文件（只有 `binary_test.go` 没有），同 run 同文件先前成功 edit 次数为 1–7 次（例如 `recording.go` 7 次、`view.go` 7 次、`recording.go` 另一文件 5 次）。不是“没先读”，而是长 run 中反复自改后继续使用旧锚点。
  - 诊断有效性：`shad` 的 14 次编辑错误之后，**14/14 下一次同文件 edit/write 均成功**（有 nearby source 提示的 5 次与没有提示的 4 次都一样在下一轮修正）；错误可恢复，但每次消耗 1 轮模型调用。
  - `TEXT_NOT_FOUND` 提示在部分场景缺失 nearby source（如 `AGENT-BRIEF.md`、`config.go`、`config_actions.go`、`recording.go`），可考虑按首行/前缀搜索补候选片段。
- 其余错误：`EXEC_BROAD_SCAN` 1（`find / -name libduckdb.so*`）；`write /tmp/sqlitebench/main.go` `INVALID_PATH`；`EXEC_TIMEOUT` 2（600s `go test -bench` 卡住；60s Xvfb 启动超时）；`EXEC_IGNORED_DIRECTORY` 1（根 grep 漏掉 `build`）；`EXEC_FAILED` 7（Go test/race、`go test` 编译失败、`gofmt`/`vet` 链路、`go test` 退出 2、`pkill -f` 误杀自身进程导致 exit null 两次等）；`job EXEC_FAILED` 1（后台 race 测试失败透传）。

### 5.4 `SourceHarness/gurnard` 自举会话（acp-01/02/05/06）

- 剔除本次分析会话 `acp-06` 后，3 个历史会话共 236 次调用、13 次错误（5.51%），其中 `EXEC_FAILED` 10、守卫/路径 3、编辑参数 0：
  - `acp-01`（126 次，7 错）：`EXEC_FAILED` 6（`cargo test --workspace` 两次真实测试失败——`a_missing_receipt_shaped_path_points_at_result_ref` 与 `hard_budget_preserves_raw_summary_text_when_json_parse_fails`；一次 `cargo test` 多测试过滤参数用法错误；一次复跑仍失败；一次 `git push` refspec 失败——commit 成功但 `src refspec fix-exec-rg-guard does not match any`；一次分析用 Python 脚本 exit 1）、`EXEC_SUITE_PIPE` 1（`cargo test --workspace --all-targets 2>&1 | tail -60`，模型违反既有规则，正确拒绝）。
  - `acp-02`（62 次，4 错）：`EXEC_FAILED` 3 + `EXEC_IGNORED_DIRECTORY` 1。前者全是分析脚本问题（`sqlite3` 查询用了不存在的 `id`/`ts` 列；`python3 - <<'PY' ... import json,globo` 拼写错误；`KeyError: 'output'`）；后者是 `find .sourceharness/sessions ~/.sourceharness/sessions` 触发保留目录扫描守卫（随后 `ls` + `sqlite3` 正常，见第六节）。
  - `acp-05`（48 次，2 错）：1 次分析脚本 `EXEC_FAILED`（`datetime` 相关脚本错误）+ 1 次 `find .` 漏排 `target` 被 `EXEC_IGNORED_DIRECTORY` 拦截（合理）。
- `acp-06`（本次分析，22:34 起）在剔除前快照 45 次调用、1 次错误：第一阶段 `read(path=".sourceharness")` 被 `INVALID_PATH` 拒绝（保留目录路径契约），其余为本次评估的 SQLite 只读查询，全部成功。
- **没有出现 cd41cdb/1608fed 之后的守卫误杀或路径契约误杀。**

---

## 六、守卫 / 路径拒绝逐项审计（34 次）

### 6.1 汇总

| 代码 | 次数 | 结论 |
|---|---:|---|
| `EXEC_IGNORED_DIRECTORY` | 21 | 16 次明确应拦；2 次“显式文件 glob 落在排除目录”属低成本的过宽拦截；2 次对排除目录执行 `du` 按规则拦（可算保守）；1 次旧版本已修误杀（`rg --glob '!artifacts/**'`，cd41cdb 修复） |
| `INVALID_PATH` | 6 | 3 次写 `/tmp`（越界写）、1 次编辑 `~/.bashrc`、1 次编辑另一个 checkout（`~/Projects/github/wavealstra_harness/...`）、1 次旧版本 workspace 内绝对路径 edit 误杀（cd41cdb 修复） |
| `EXEC_SUITE_PIPE` | 2 | 均为 `cargo test ... | tail` / `| tail -100`，正确拦截；模型两次都随后拆开重跑 |
| `EXEC_BROAD_SCAN` | 2 | 均为 `find / ...`，正确拦截 |
| `EXEC_TIMEOUT` | 2 | `shad` 的 `go test -bench`（600s）与 Xvfb 启程序（60s）挂起，命令层超时，非守卫误判 |
| `EXEC_CANCELLED` | 1 | `ponyfish:acp-05` run 4 用户取消，非错误 |
| **合计** | **34** | |

### 6.2 `EXEC_IGNORED_DIRECTORY` 的 21 次拆解

- **16 次正确拦截**：根目录 `grep -rn ... .` / `find .` 会下探到未排除重目录（`build`、`target`、`artifacts`、`node_modules`、`.nsh/*`、`.sourceharness/sessions` 等）；或直接对 `node_modules/...`、`out/renderer`、`.nsh/types` 做递归搜索。`ponyfish:acp-02` seq 1240 成功验证了“一次列全 4 个目录 + 给出完整 `--exclude-dir` 串”的新文案：模型下一轮 `1247` 直接照抄 4 个排除参数并通过。
- **2 次低成本命令过宽拦截（建议后续优化）**：
  - `snap/butterfish:acp-02` seq 369：`grep -rn "0.10.0" ext/.../Cargo.toml .nsh/rust/Cargo.lock .nsh/rust/*/Cargo.toml`。`*` 位于目录段，guard 把 `.nsh/rust` 当作递归扫描目标；shell 展开后实际只匹配文件，命令成本很低被拒。
  - `wavealstra_harness/ponyfish:acp-05` seq 1725：`grep -rn "paper" node_modules/@meowsora/bloub/dist/*.js node_modules/@meowsora/bloub/dist/**/*.js ...`。因为含 `**`，`is_file_name_glob` 返回 false，guard 以 `node_modules/.../dist` 目录递归为由拒绝；`/bin/sh` 下 `**` 并不会跨层递归。
  - 共同根因：guard 只看 positionals 前缀是否落在 ignored 目录，而不看是否带显式文件扩展名 glob/`--include`；对 `du -sh target` / `du -sh out/renderer`（`ladyfish` seq 333、`ponyfish:acp-05` seq 1808）也按“du 必递归”拦截。若后续要降摩擦，可对“纯显式文件名 glob + 无 `-r` 目录参数”与 `du` 的显式单目录参数做白名单/降级提示。
- **1 次旧版本误杀已闭环**：`ponyfish:acp-01` seq 118 的 `run --glob '!artifacts/**' --glob '!out/**' --glob '!node_modules/**' .` 在旧二进制（5f17351278）仍被拦；cd41cdb 之后（934442ce29）的会话没有再出现这种形态的拒绝。`ponyfish:acp-01` seq 129 的 workspace 内绝对路径 edit 被拒同样已修。

### 6.3 其他路径契约观察

- **`.sourceharness` 会话检查摩擦**：`read(path=".sourceharness")` 因保留目录返回 `INVALID_PATH`（本次 `acp-06` 复现）；`exec` 的 `find .sourceharness/sessions ...` 因 `.sourceharness/sessions` 被快照排除返回 `EXEC_IGNORED_DIRECTORY`（`gurnard:acp-02` seq 111）。模型随后用 `ls -lat .sourceharness/sessions/...` 和 `sqlite3 ...` 成功读取，但首次尝试多花了 1 轮。建议在守卫文案里直接提示“查看会话库请用 `sqlite3 .sourceharness/sessions/<name>/session.db` 或 `ls`（无需递归扫描）”，或在 `read` 中允许只读 `.sourceharness/sessions/<name>/meta.json`。
- **`INVALID_PATH` 写 `/tmp` 3 次**：`ponyfish:acp-05`、`shad`、`ProbeBench` 都试图把临时测试脚本写到 `/tmp`；模型随后都改为工作区内 `scripts/tmp-*.cjs`。契约本身正确；如果希望减少这一类摩擦，可在提示/工具文案里强调“临时脚本请写到工作区 `scripts/` 或 `.sourceharness/tmp/`”。
- **`EXEC_SUITE_PIPE` 的复合命令**：`ProbeBench` seq 75 的命令把 `cargo test --workspace | tail -100` 和 `which gh && gh auth status` 串在一起，守卫拒绝整条命令，后续信息（gh 认证状态）也要重跑。可在 `suite_pipe_reply` 中提示“把套件命令与其它探测命令拆成两条 exec”，或只对包含套件的 segment 给出拆解建议。

### 6.4 守卫按 `tools_revision` 的前后对比

| `tools_revision` | 会话（时间） | 调用 | 错误 | 错误率 | `EXEC_FAILED` | 守卫/路径 | 编辑参数 |
|---|---|---:|---:|---:|---:|---:|---:|
| `5f17351278`（cd41cdb 部署前） | 12-17 ~ 12-19 早段 | 493 | 28 | 5.68% | 20 | 8（1.62%） | 0 |
| `934442ce29`（cd41cdb 部署后） | 12-19 09:43 ~ 12-20 | 2,505 | 118 | 4.71% | 70 | 26（1.04%） | 22 |

- 守卫/路径拒绝率从 1.62% 降到 1.04%，旧版已知误杀在部署后消失；上升的只有编辑参数类（22 次，其中 14 次来自 `shad:acp-02` 一条超长会话），与守卫/路径改动无关。

---

## 七、编辑锚点 / 参数错误专项（22 次）

### 7.1 构成

| 代码 | 次数 | 分布 | 说明 |
|---|---:|---|---|
| `TEXT_NOT_FOUND` | 10 | `shad` 9、`ponyfish:acp-02` 1 | 9/9（shad）与 1/1（ponyfish）均发生在同 run 内该文件已成功 edit 之后；8/10 还先读过文件 |
| `INVALID_ARGUMENT` | 5 | `ponyfish` 4、`shad` 1 | 3 次 JSON 截断（`EOF while parsing a list`，列 1235 / 5703 / 4719）；1 次原子 `files` 重复路径；1 次缺少 `old_text` 字段 |
| `AMBIGUOUS_MATCH` | 3 | `shad` 2、`ponyfish:acp-05` 1 | `old_text` 命中多处（193/216、188/263、33/92 行） |
| `NO_OP_EDIT` | 2 | `shad` 1、`butterfish:acp-02` 1 | 新旧字节相同（模型一次把 old/new 写成相同，一次 changeset 未真正改内容） |
| `OVERLAPPING_EDITS` | 2 | `ponyfish:acp-05` 1、`shad` 1 | 同 changeset 内两处锚点区间重叠 |
| **合计** | **22** | | |

### 7.2 失效模式与诊断有效性

- **不是“没有 read-before-edit”**：10 次 `TEXT_NOT_FOUND` 全部是在同一 run 里已经成功编辑过该文件后发生的；典型场景是长 run（`shad` 的 222/357 次调用两个 run）中模型连续对同一文件做 5–7 次编辑后，仍引用更早版本的片段作为 `old_text`。
- **诊断是可操作的**：`shad` 的 14 次编辑错误之后，下一次同文件 edit/write **14/14 成功**；带 `Nearby source (line numbers)` 的 `TEXT_NOT_FOUND`（如 `view.go`、`recording.go`）模型能按行号快速修正。无 nearby 的 4 次（`AGENT-BRIEF.md`、`config.go`、`config_actions.go`、`recording.go` 早期）也能通过重新读取恢复，但都消耗了 1 轮工具调用。
- **模型侧参数问题**：3 次 JSON 截断集中在大 `files` 变更集（长 `old_text`+`new_text`），并且发生在一次请求的输出边界；`INVALID_ARGUMENT` 的 duplicate path 是模型把同一文件拆成两个 changeset 条目。可在 edit 工具错误里提示“同一文件合并为单个 changes 列表”。
- **建议**：
  1. `TEXT_NOT_FOUND` 在精确行号匹配失败时，增加“按 `old_text` 前 1–2 行做前缀搜索”的候选片段（即使没有完整匹配也返回最近候选的行号+内容），把当前部分场景的 1 轮重读提前到错误响应里。
  2. 对长 run 内的编辑，`edit` 结果已有 `before_revision`/`after_revision`；可考虑在错误信息里附带“该文件在本 run 已被编辑 N 次，最近一次成功在 seq X”，提示模型直接用最新读到的范围。
  3. 编辑前若模型手里有旧 read ref，考虑在 `TEXT_NOT_FOUND`/`AMBIGUOUS_MATCH` 响应中直接给一个 `read` 参数建议（`path` + `start_line`），减少一次推理。

---

## 八、重复失败守卫为何没有升级

### 8.1 观测结果

- 146 条错误结果全部带 guard 信号，且全部是 `kind=REPEATED_FAILURE, state=observe, count=1`；没有任何 `warn` 或 `pause`。
- 所有 4 次 `paused` 事件都是 `reason=USER_CANCELLED`（`amphipod` 2 次、`shovelnose` 1 次、`ponyfish:acp-05` run 4 1 次），与 guard 无关。
- 同命令失败 streak 最长只有 4（`ponyfish:acp-05` 的 genui-live-smoke）、3（`ProbeBench` 的 `cargo test -p transport`）、2（`ponyfish:acp-03` 的 typecheck）。

### 8.2 机制原因

- 默认阈值：`src/config.rs` 的 `loop_guard_threshold: usize = 10`；`src/session/guard.rs` 中 exec 的 stall 阈值是 `pause_threshold * 2`，即 **20**；`warn` 要到 9/19，`pause` 要到 10/20。
- `guard.rs` 计算 `exact`（完全相同的 `diagnostic`：工具 + 参数 + code + exit + streams）与 `stalled`（`EXEC_WITHOUT_PROGRESS` 且 `workspace_revision` 相同），并在向前回溯时遇到以下任一事件就 **break**：成功的 `edit_receipt` / `changeset_receipt`、通过的 `validation_receipt`、发生变化的 `rollback_receipt`、`changed` 非空的 `exec_receipt`、`steer` / `paused` / `handoff`。只要两次失败之间有一次成功编辑，计数链立即重置。
- 实证（`ponyfish:acp-05` run 4）：
  - seq 597 失败（wsrev `3d403966`）→ seq 590 edit 成功（op 4.70.1）→ seq 611 失败 → edit 成功（4.72.1）→ seq 625 失败 → edit 成功（4.74.1）→ seq 639 失败 → edit 成功（4.76.1）。每次失败结果都是 `count=1, observe`。
  - 这不是 bug——设计上“有改动就算有进展”；但对“改一点 → 重跑同一个慢冒烟”的循环，edits 把 stall 链切碎了，守卫永远到不了 warn/pause。
  - 另一个约束是 `stalled` 要求 `workspace_revision` 相同；而成功 edit 本身会改变 revision，即便 edit 只改了临时测试脚本（本会话编辑的正是 `scripts/tmp-genui-live-smoke.cjs` 或被测 `DetailCard.tsx`），也会造成同样重置。

### 8.3 建议

- 保留“有真实进展就重置”的原则，但对**同类失败**增加跨 edit 的粗粒度签名计数：例如对 `EXEC_FAILED` 取 `工具 + 命令的规范化前缀（脚本/测试名，不含临时输出目录的随机时间戳）+ 首行错误类别`，对同一签名在 N 次连续失败（中间允许 edit/read）后注入一次 `steer`（“同一验证已连续失败 3 次：先缩小范围/加日志，或换单测验证”），并在 6 次时升级为 `warn`。这样 `ponyfish:acp-05` 的 09:21–09:35 四连败会在第 3 次触发一次策略提醒，而不会误伤正常的红→改→绿。
- 可同时把 exec stall 的 2× 系数（20）暴露为独立可配项；当前默认值在真实会话里从未接近。

---

## 九、评估口径与工具改进建议

### 9.1 当前 `export_tool_calls.py` 的问题

- `summary["errors"] = sum(1 for row in rows if row.get("status") == "error")`：把 `EXEC_FAILED`、守卫拒绝、编辑参数错误混为一谈，也没有 per-class breakdown。用它观察“错误率”会被长测试任务带偏。
- 建议在 `collect_session` / `write_summary` 中增加分类字段（映射见 2.1）并输出：
  - `calls`, `errors`, `error_rate`
  - `task_exec_failed`, `guard_path`, `edit_arg`, `infra_error`（`UNKNOWN_TOOL`、journal/transport 等）
  - `clean_runs` / `total_runs`、`same_command_fail_streak_max`
  - `guard_state_counts`（observe/warn/pause）
  - 可选 `guard_verdict`（按代码 + 命令形态打“合理/过宽/误杀”标签）
- 该类改动不会改变 raw trace 存储；raw JSONL 仍按仓库卫生规则留在本地。

### 9.2 建议对外报告的核心指标

| 指标 | 公式 | 用途 |
|---|---|---|
| 原始工具错误率 | `errors / calls` | 兼容旧口径，但易受 `EXEC_FAILED` 影响 |
| 任务命令失败率 | `EXEC_FAILED / calls` | 反映任务红绿循环强度，不是 harness 健康度 |
| 守卫拒绝率 | `guard_path / calls` | 反映扫描/路径契约触发频率 |
| 守卫误杀率 | 人工/规则标记为 false positive 的 guard 数 / guard 总数 | 保护用户体验的核心指标（本样本约 1–2/34，且旧版 1 次已修） |
| 模型参数错误率 | `edit_arg / calls`（或 / edit 调用数） | 编辑质量与锚点改进的抓手（本样本 22/2,998，shad 5.4% edit） |
| 守卫升级率 | `warn|pause` 数 / 错误数 | 检查 loop guard 是否实际生效（本样本 0） |

---

## 十、优先级建议

| 优先级 | 事项 | 依据 | 预期收益 |
|---|---|---|---|
| P1 | `edit` 的 `TEXT_NOT_FOUND`/`AMBIGUOUS_MATCH` 增强候选片段（前缀搜索、最近 read/edit 位置），或在长 run 中提示 stale anchor | 10/10 `TEXT_NOT_FOUND` 发生在同 run 已成功 edit 的文件上；shad 14/260 次 edit 出错 | 直接减少长任务每文件 1 轮重读，降低 15:07 窗口的非 EXEC 错误峰值（x7/100） |
| P1 | 重复失败守卫增加跨 edit 的同类失败签名计数与 steering（3 次 warn，6 次 pause） | 146/146 guard 为 observe/count=1；ponyfish 4 连同命令失败 + 共 11 次 smoke 失败无提醒 | 早期打断慢 E2E 循环，节省 4 分钟级命令与 token |
| P2 | `.sourceharness/sessions` 读取指引：允许 `read` 会话 `meta.json` 或把 `sqlite3`/`ls` 建议写入 `EXEC_IGNORED_DIRECTORY` 文案 | gurnard acp-02 seq 111 + acp-06 read 均被挡；模型绕道成功但多 1 轮 | 改善自举/会话分析任务体验 |
| P2 | `EXEC_IGNORED_DIRECTORY` 对“显式文件 glob”和 `du -sh <excluded>` 的过宽拦截收敛；`EXEC_SUITE_PIPE` 文案提示拆分复合命令 | 2 次显式 glob 误拦 + 2 次 du 保守拦截 + 2 次复合命令整条被拒 | 再降少量守卫摩擦，不牺牲慢扫描保护 |
| P2 | `export_tool_calls.py` 增加错误分类与 clean-run/stall 指标 | 当前 summary 无法区分 4.87% 中的 61.6% 任务失败 | 让后续“错误率是否升高”的评估不再被任务测试污染 |
| P3 | 若继续缩减 `edit` JSON 截断（3 次 EOF），可在工具 schema/提示中建议“大文件用多次小 changeset，不要一次塞长文本” | 3 次截断集中在长 `files` 参数 | 小概率但每次浪费整轮输出 |

不建议做的事：回滚或继续收紧守卫判定逻辑——当前样本里约 16/21 的 `EXEC_IGNORED_DIRECTORY` 是明确正确的根/排除目录保护，且新 `tools_revision` 下守卫拒绝率已从 1.62% 降到 1.04%。

---

## 十一、复现与限制说明

### 11.1 复现方法（只读）

```python
# 每个 session.db：
# 1) 取 tool_attempt，按 call_id 关联 tool_result：
#    SELECT seq, run, kind, ts_ms, data FROM events ORDER BY seq
#    kind == 'tool_attempt' 计一次调用；对应 tool_result 的 status=='error' 且 code 为错误码。
# 2) 错误分类：EXEC_FAILED -> task_exec_failed；
#    EXEC_IGNORED_DIRECTORY/INVALID_PATH/EXEC_BROAD_SCAN/EXEC_SUITE_PIPE/EXEC_TIMEOUT/EXEC_CANCELLED -> guard_path；
#    TEXT_NOT_FOUND/INVALID_ARGUMENT/AMBIGUOUS_MATCH/OVERLAPPING_EDITS/NO_OP_EDIT -> edit_arg。
# 3) blobs 表按 hash 读取 arguments / model_output，用于还原命令与错误首行（仅用于本报告聚合）。
# 4) 按 user 事件的 profile.tools_revision、workspace、text 做分组与会话归属。
```

- 数据库：`/home/krafemo/orca/workspaces/*/*/.sourceharness/sessions/*/session.db` 共 19 个（3 个空库）；另检查了 `~/.sourceharness/sessions/default/session.db`（17 次调用、0 错误，未计入）。
- 报告快照：2026-12-20 22:50 CST；`gurnard` 工作区 HEAD `1608fed`；`main` worktree `3df9655`（v3.1.0）。
- 剔除：当前分析会话 `SourceHarness/gurnard:acp-06`（仍在增长，且工具调用属于评估过程本身）；文内单独提及其 1 次 `INVALID_PATH`。

### 11.2 限制

- 错误计数含预期测试失败；会话来自不同仓库与任务类型，跨会话错误率不可直接当作同任务基准。
- 本报告没有做 live 复现或 A/B；结论是对截至快照的 15 个 session 的观察性审计，不替代 `scripts/eval_*.py` 的受控评测。
- `EXEC_FAILED` 的退出码从 `exec_receipt.exit_code` 读取；两条 `exit=null` 的非零失败（`pkill -f` 误杀自身/信号终止）按失败命令归类，不影响分类汇总。
- 守卫“过宽/误杀”的判断基于命令静态形态与上下文（例如显式文件 glob 与 `--include`），并非全部经过人工执行复现。

# SourceHarness ACP 更新后评估（2026-12-12，acp-08 三条 run）

> 样本：MyBuddy `external_agent_runs` 中 `agent_id=sourceharness`、同一任务 `remote-bde63b78-430e-4605-9f45-ce9546ebeeff`、同一会话 `acp-08` 的三条运行。
> 数据：`~/.mybuddy/app.db` + `C:\Users\servi\Documents\GitHub\dsh-desktop-shell\.sourceharness\sessions\acp-08\events.jsonl` 及其 blobs。
> 时间：2026-12-12 07:54 / 08:04 / 08:07（Asia/Shanghai）。
> 版本：`11f254e`（cancel 复位 + 降级持久化）、`f7ef346`（exec 扫描误杀修复）之后。

---

## 一、结论

1. **`session/resume` 生效且效果明确。** 三条 run 共用 `acp-08`；后两条 `continuation_mode=resume`，prompt 只有 45 / 9 个字符，不再出现之前 9,345 字符的历史转录。08:04 那条只用了 6 轮、7 个工具、0 错误就完成了澄清，直接证明它复用了前一轮上下文。

2. **`EXEC_IGNORED_DIRECTORY` 误杀归零。** 三条 run 共 20 个工具错误，guard 误杀 **0**；更新前 11 个 journal 里是 20 次。这项修复是有效的。

3. **handoff 在超长 run 中正常工作。** 08:07 的 24 分钟 run 触发两次 handoff（hard budget 137,655 input、soft milestone 113,219 input），最终上下文回落到 28,294，没有撞 context limit。

4. **完成质量高，但代价明显。** 08:04 的回答质量最好（纠偏、给方案、不中断 dsh）；08:07 完成了跨仓库实现，构建/测试 receipt 全绿，并诚实报告“实机 1 分钟回收被旧 DSH Shell 进程占用单实例锁阻塞”。代价是 115 轮、149 次工具、7.55M input tokens、24 分钟。

5. **下一瓶颈不是 resume/guard，而是“工作区外仓库”的支持。** 08:07 有 5 次 `INVALID_PATH`，全部来自 `../mygo` 的 read/edit/write；模型最终用 `exec` + Python 改外部仓库，绕过了快照、rollback 和乐观锁。

---

## 二、总览

同一任务、同一会话 `acp-08`：

| # | 时间 | 模式 | 时长 | 轮次 | 工具 | 错误 | 输入 tokens | 其中缓存 | 未缓存 | 输出 | reasoning | 最终长度 |
|---|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| A | 07:54 | `new` | 391.7s | 40 | 54 | 6 | 1,966,050 | 1,912,636 | 53,414 | 28,495 | 20,053 | 5,082 字 |
| B | 08:04 | `resume` | 72.5s | 6 | 7 | **0** | 474,036 | 463,872 | 10,164 | 8,044 | 6,208 | 2,427 字 |
| C | 08:07 | `resume` | **1,447.0s** | 115 | 149 | 14 | 7,547,636 | 7,357,461 | 190,175 | 86,151 | 58,506 | 2,626 字 |

合计：**9,987,722 input tokens（97.5% 命中缓存，未缓存 253,753）、122,690 output tokens、约 31 分钟模型 + 工具时间**。

> A 是升级后的第一次运行，旧的 run 在 MyBuddy 里仍标记 `resumeSupported=false`，所以它走 `new`；A 跑完后，B/C 才开始走 `resume`。这与预期一致。

---

## 三、修复验证

### 3.1 `session/resume`

- 三条 run 的 `sessionId` 都是 `acp-08`；B/C 的 `continuation_mode=resume`。
- B 的 prompt 是 45 字符，C 是 9 字符；MyBuddy 不再把历史转录拼进 prompt。
- B 的首轮 input 是 **73,762 tokens**，C 的首轮是 **85,836 tokens**；这是 A 留下的 journal 上下文，说明续接确实带回了完整工作集。
- B 只用了 7 个工具就完成澄清，说明它不需要重新探索项目。

### 3.2 `EXEC_IGNORED_DIRECTORY`

| 窗口 | 样本 | guard 误杀 |
|---|---|---:|
| 更新前 | 11 个 journal | **20** |
| 更新后 | acp-08 三条 run | **0** |

更新后其余错误属于另外几类：外部路径、宽泛外部扫描、脚本/构建失败、skill 不存在、编辑锚点失效。guard 误杀不再消耗轮次。

### 3.3 cancel 复位与降级持久化

这两项没有出现在 acp-08 的任务路径里（没有取消，dsh 仓库也不超大），但已有：

- cancel 复位：ACP E2E 覆盖“取消后下一轮必须 `end_turn` 并正常输出”。
- 降级持久化：真实 `C:\Users\servi\Documents` 两进程测试，第一轮 7.9s 扫到上限并降级，第二轮 `session/resume` **0.0s**、无降级日志。

---

## 四、Token 与上下文

### 4.1 每条 run 的上下文增长

| run | 首轮 input | 末轮 input | 工具 model_output | 助手输出 blob |
|---|---:|---:|---:|---:|
| A | 2,350 | 73,506 | 148.7 KB | 114.9 KB |
| B | 73,762 | 83,247 | 14.0 KB | 31.8 KB |
| C | 85,836 | 28,294（两次 handoff 后） | 334.2 KB | 347.4 KB |

B 的 83k 主要是继承 A 的上下文，本轮只新增 14KB 工具内容；这解释了它为什么 72 秒就能完成澄清。

### 4.2 08:07 run 的最终请求构成

最后一次 `model_request`（handoff 之后），body 109,630 B，`input_tokens=28,294`：

| 来源 | 体积 | 占比 | 约合 tokens |
|---|---:|---:|---:|
| exec 工具输出 | 28,977 B | 26.4% | ~7.5k |
| reasoning items | 27,898 B | 25.4% | ~7.2k |
| user 消息（含 handoff seed） | 17,916 B | 16.3% | ~4.6k |
| read 工具输出 | 15,271 B | 13.9% | ~3.9k |
| assistant tool_call 参数 | 8,742 B | 8.0% | ~2.3k |
| 7 个工具定义 | 6,363 B | 5.8% | ~1.6k |
| assistant 文本 | 2,371 B | 2.2% | ~0.6k |
| instructions | 2,092 B | 1.9% | ~0.5k |

这是一条 **exec-heavy** 的 run：它主要在外部 `../mygo` 里 grep、构建、测试和用 Python 打补丁，所以 exec 超过 read。和前两条 run 的 read-heavy 形态不同。

### 4.3 handoff

08:07 run 触发了两次：

| trigger | pre-handoff input | seed | 结果 |
|---|---:|---:|---|
| `hard_budget` | 137,655 | 3,284 B | 上下文被强制重置 |
| `soft_milestone` | 113,219 | 16,482 B | 再次压缩，最终 28,294 |

没有 handoff 的话，115 轮、7.55M input 的长 run 很可能撞 window 或更贵；两次 handoff 把上下文控制在可运行范围内，属于机制正常工作。

### 4.4 与更新前对比

| 指标 | 更新前代表（acp-05 / acp-07） | 更新后 acp-08 |
|---|---|---|
| continuation_mode | 全部 `new` | A=`new`，B/C=`resume` |
| guard 误杀 | 20 次 / 11 journals | 0 次 / 3 runs |
| 历史转录 prompt | acp-07 9,345 字符 | B 45 字符、C 9 字符 |
| 上下文上限 | 50–80k，无 handoff | 137k 触发 handoff，最终 28k |
| 主要上下文来源 | read 26–45%、reasoning 22–25% | 本次 exec 26%、reasoning 25%、read 14% |

---

## 五、工具调用与错误

### 5.1 工具分布

| run | exec | read | edit | write | job | skill | 合计 |
|---|---:|---:|---:|---:|---:|---:|---:|
| A | 43 | 7 | 0 | 3 | 1 | 0 | 54 |
| B | 7 | 0 | 0 | 0 | 0 | 0 | 7 |
| C | 104 | 29 | 7 | 8 | 0 | 1 | 149 |

C 的 exec 占 70%，工具时间 689.8s，模型时间 740.4s；这条 run 的成本主要来自外部仓库的构建、测试、grep 和脚本修改。

### 5.2 错误分类

| code | A | B | C | 说明 |
|---|---:|---:|---:|---|
| `EXEC_FAILED` | 5 | 0 | 6 | PowerShell 探针、Python heredoc 补丁、`set -e` 构建链等 |
| `INVALID_PATH` | 1 | 0 | 5 | 全部是 `../mygo` 的 read/edit/write |
| `EXEC_TIMEOUT` | 0 | 0 | 1 | `find /c/Program Files*` + `find ~` 找 WebView2.h |
| `UNKNOWN_SKILL` | 0 | 0 | 1 | 尝试 `mygo-maintenance`，实际只有 `officecli` |
| `TEXT_NOT_FOUND` | 0 | 0 | 1 | README 编辑锚点不匹配 |
| `EXEC_IGNORED_DIRECTORY` | 0 | 0 | 0 | 修复生效 |

### 5.3 工作区外仓库是新的主要摩擦

C 的 5 次 `INVALID_PATH`：

- `read ../mygo/internal/platform/platform.go`
- `edit ../mygo/internal/platform/platform.go`
- `write ../mygo/suspend.go`
- `read ../mygo/page.go`
- `read ../mygo/window.go`

SourceHarness 的 `read/edit/write` 只接受工作区内相对路径；外部文件只能绝对路径只读，外部修改只能 `exec`。模型最终确实改用 `exec` + Python 修改 `../mygo`，并在最终答案里写了“workspace 外，用 exec 修改”。

后果：

- 5 轮被浪费在错误路径上；
- `../mygo` 的修改绕过 workspace 快照、rollback、乐观锁；
- 错误文案“Use a relative workspace path…”没有明确告诉模型“外部文件用绝对路径读取，外部修改用 exec”。

### 5.4 外部扫描与 skill

- `EXEC_TIMEOUT` 来自 `find /c/Program Files*` + `find ~`，这类工作区外递归扫描没有 guard；300s 超时直接吃掉工具时间。
- `UNKNOWN_SKILL` 说明模型会猜技能名；当前 SkillRegistry 只暴露 `officecli`，应在 prompt/错误里明确可用列表，或让模型不要凭空调用。

---

## 六、完成质量

### 6.1 08:04（72.5s，6 轮，0 错误）——最好的一轮

- 用三句话讲清“回收只动页面，不碰 dsh node 进程”。
- 撤回“停 dsh 重启”和“卸载页面”两个会中断任务的方案。
- 主动纠正上一轮“能省 1.2 GB”的错误：WebView2 环境不释放，335 MB 地板还在，实际能收回的是渲染进程 700–800 MB。
- 给出 A–E 五个 mygo 优化点、代码落点和工作量，并建议先做 A+B 再做 C。

质量判断：**高**。短、准、承认前一轮不准确，且没有工具浪费。

### 6.2 08:07（24 分钟，115 轮，149 工具）——完成但重

最终答案的结构：

- mygo：`suspend.go`、`internal/windows/suspend.go`、`internal/fake/suspend.go`、darwin/linux/web 空实现。
- 外壳：`memory.go`、`reclaim.go`、`reclaim_windows.go`、`app.go` 接线、`docs/memory.md`、README。
- 验证：shell `go test`/`go vet` 多次 exit 0；mygo `go build ./...`、`go test ./...`、Linux/wasm 交叉构建 exit 0；最终 `gofmt` 干净。
- 唯一未完成项：实机 1 分钟回收观察，被旧 `DSH Shell.exe`（pid 20156）占用单实例锁阻塞；没有擅自杀用户进程，给出 3 分钟手动验证步骤。
- 额外：一次 `set -e` 构建失败在下一轮修好；`gofmt` 最后干净。

质量判断：**高，但成本过高**。不是“假完成”：最终答案里的构建/测试声明与 receipt 对得上；阻塞点也描述得具体。问题是 115 轮里包含大量外部仓库探索和 Python 补丁，工具时间 690s、模型时间 740s。

### 6.3 07:54（392s，40 轮，6 错误）——基线

- 任务是“怎么减少 mygo 套壳 dsh 的性能消耗”，它做了进程/内存探针。
- 最终答案诚实说明后台任务 b1 是中途手动结束的探针，exit 127 不是项目失败。
- 6 个错误主要是 PowerShell 探针和 `go build` 探针失败；不影响结论。

质量判断：**中上**，探索型任务，错误可解释。

---

## 七、下一轮优先级

### P0：工作区外仓库支持 / 明确边界

- ACP `session/new` 与 `session/resume` 已有 `additionalDirectories` 字段；SourceHarness 目前忽略它。
- 方案一（推荐）：把 `additionalDirectories` 纳入 `WorkspaceContext`，让 `read/edit/write` 在显式声明的额外根内工作，继续享受快照/rollback/锁。
- 方案二（小步）：至少把外部路径错误改成可执行提示：
  - 外部只读：`read` 提示“使用绝对路径”；
  - 外部修改：`edit/write` 明确 `EXTERNAL_WRITE_UNSUPPORTED` + “请用 exec 或声明 additionalDirectories”；
  - 不再让模型反复试 `../mygo`。

### P1：工作区外递归扫描 guard

- `find /c/Program Files*`、`find ~` 这类命令应在 preflight 阶段提示 `-maxdepth` / 指定子目录，或直接拒绝并给替代命令。
- 这类扫描不会碰 workspace 快照，但会吃满 300s exec 超时，是 08:07 工具时间的重要组成。

### P2：skill 可用性与 thinking 噪声

- `UNKNOWN_SKILL mygo-maintenance`：在工具描述/错误里给出当前可用 skill 列表，或在选择前查询。
- 08:07 的 `thinking_text` 220 KB，最终答案 2.6 KB；不是错误，但 MyBuddy 侧可考虑折叠/摘要显示。

### 不建议现在做的

- 不再加批量 read 的 32 KB 预算：代码里已有 `batch_budget = budget.min(32_768)`；历史 11 个 journal 中最大单次 model_output 只有 35.5 KB，预算已经生效。
- 不把 Go/Rust 专属规则塞进通用 instructions；先消除外部路径和外部扫描这两个结构性摩擦。
- 不在 resume 压缩上急着动手；先攒更多真正走 `resume` 的样本，观察 97.5% 缓存命中下的实际成本。

---

## 八、方法与限制

- Token 来自 `model_response.usage`：`input_tokens` 含缓存命中，`uncached = input_tokens - cached_input_tokens`；`output_tokens` 包含 `reasoning_tokens`（观测到 `total = input + output`）。
- 请求体构成来自最后一条 `model_request.input` blob（完整 body：instructions、tools、input items）；A/B 的早期 body 已被 prune，只有 C 的最终 body 可精确拆分。
- 工具体积用 `tool_result.model_output`（真正进上下文的内容）与 `output`（原始工具 JSON）分别统计；本样本 C 的 model_output 334.2 KB、raw 394.0 KB。
- 错误来自 `tool_result.status != ok` 的 `code`。
- 这是同一任务的三条 run，不是统计显著样本；完成质量按最终答案 + 构建/测试 receipt 判断，不代表业务结果已被人工验收。

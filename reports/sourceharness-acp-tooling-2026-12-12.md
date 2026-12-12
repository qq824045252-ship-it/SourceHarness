# SourceHarness ACP 工具调用评估（2026-12-12）

> 数据：MyBuddy `external_agent_runs`（42 条 SourceHarness ACP run）+ 各工作区 `.sourceharness/sessions/acp-*` journal。
> 时间：2026-12-11 18:05 至 2026-12-12 22:29（Asia/Shanghai）。
> 重点：最近 9 条 run（20:14–22:29）的工具调用；同时给出全部 ACP 的基线。

---

## 一、结论

1. **工具层已经稳定。** 最近 9 条 run 全部 completed，共 461 次工具调用、17 个工具错误（3.7%）。
2. **这 17 个错误基本不是工具基础设施故障。** 9 次 `EXEC_FAILED` 中 7 次是测试/构建失败，1 次是 `git grep` 参数顺序，1 次是 shell glob 无匹配；7 次是编辑锚点问题（ambiguous / text not found / no-op）；1 次是读不存在的文件。
3. **护栏误杀已经消失。** 20:14 之后的 9 条 run 没有 `EXEC_IGNORED_DIRECTORY`；此前的 3 次拦截都是真正的根目录扫描，不是 quoted pattern 或管道误杀。
4. **工具选择更克制。** 20:47 的纯状态问答 0 次工具；22:28 的“还有什么问题吗”只读 1 次；最近 9 条的 read:exec 比例明显高于早期。
5. **当前瓶颈不是工具正确性，而是长任务成本。** 20:49 和 21:19 两条 run 合计 309 次工具、17.3M input；测试失败重试和 32 次 edit 是主要来源。

一句话：**底座可以日常托付；工具层不是短板，成本和长任务收敛才是。**

---

## 二、口径与样本

- DB 中 `agent_id=sourceharness` 共 **42 条 run**：
  - completed 37
  - failed 3
  - cancelled 2
- `continuation_mode`：new 17、resume 25。
- 37 条有完整 journal；另外 5 条没有可读 journal，因此 token/tool 总量按 37 条统计。
- 6 个工作区：
  - `SerialPortTool` 15 条
  - `wavealstra_harness` 10 条
  - `dsh-desktop-shell` 10 条
  - `snap` 2 条
  - `Documents` 2 条
  - MyBuddy 本地任务工作区 3 条
- 最近 9 条：20:14、20:47、20:49、21:13、21:19、21:32、21:55、22:28、22:29。
- token 口径：journal `model_response.usage`；`input_tokens` 包含 cached，`cached_input_tokens` 是其中命中缓存的部分。
- 工具错误口径：`tool_result.status != "ok"` 的 `code`。`EXEC_FAILED` 只表示命令 exit code 非 0，不代表工具桥本身坏了。

---

## 三、全部 ACP 基线

### 3.1 运行结果

| 指标 | 数值 |
|---|---:|
| ACP run | 42 |
| completed | 37（88.1%） |
| failed | 3（7.1%） |
| cancelled | 2（4.8%） |
| 有 journal 的 run | 37 |
| 总轮次 | 1,401 |
| 总工具调用 | 1,856 |
| input tokens | 96,257,455 |
| cached input | 93,674,657（97.3%） |
| 未缓存 input | 2,582,798 |
| output tokens | 929,850 |
| reasoning tokens | 590,747 |
| handoff | 20 |
| 工具 model_output | 6.70 MB |

失败的 3 条：

- 12-11 18:10：`C:\Users\servi\Documents` 超过 100,000 文件的 validation manifest 限制；后续已修复。
- 12-12 12:33：SSE 坏帧（`trailing characters at line 1 column 1163`），resume 后完成。
- 12-12 16:45：SSE 坏帧（`trailing characters at line 1 column 1148`），resume 后完成。

取消的 2 条发生在 12-11 18:06 / 18:11，是用户主动取消。

### 3.2 时长

以 DB 的 `completed_at - started_at`：

- 中位数 **126 秒**
- 平均 **341 秒**
- 最长 **2,173 秒（36.2 分钟）**

分布是明显的长尾：大多数 run 在 1–4 分钟，少数几条 15–36 分钟。

### 3.3 工具构成

| 工具 | 调用 | 占比 |
|---|---:|---:|
| exec | 1,015 | 54.7% |
| read | 575 | 31.0% |
| edit | 226 | 12.2% |
| write | 36 | 1.9% |
| job | 3 | 0.2% |
| skill | 1 | 0.1% |

全部 37 条 journal 的工具错误：

| 错误码 | 次数 |
|---|---:|
| EXEC_IGNORED_DIRECTORY | 31 |
| EXEC_FAILED | 31 |
| TEXT_NOT_FOUND | 10 |
| INVALID_PATH | 7 |
| INVALID_ARGUMENT | 4 |
| NO_OP_EDIT | 3 |
| AMBIGUOUS_MATCH | 2 |
| OVERLAPPING_EDITS | 2 |
| FILE_NOT_FOUND | 2 |
| EXEC_TIMEOUT | 1 |
| UNKNOWN_SKILL | 1 |
| **合计** | **94（5.1%）** |

这 94 个错误包含大量早期护栏误杀和测试失败，不能直接当“工具故障率”。

---

## 四、最近 9 条：工具调用明细

| 时间 | 轮/工具 | 工具构成 | 错误 | input | handoff | 任务 |
|---|---|---:|---|---:|---:|---|
| 20:14 | 25 / 42 | read 38, exec 4 | 1 exec | 1.88M | 1 | 示波器/频谱规划审查 |
| 20:47 | 1 / 0 | 无 | 0 | 0.12M | 0 | 状态问答 |
| 20:49 | 136 / 197 | read 91, exec 74, edit 32 | 7 | 11.07M | 3 | “把所有问题都修了” |
| 21:13 | 9 / 17 | read 16, exec 1 | 0 | 1.01M | 0 | 频谱频率准确性审查 |
| 21:19 | 92 / 112 | read 50, exec 36, edit 23, write 3 | 7 | 6.27M | 2 | “做进去”（设备时间戳时间基准） |
| 21:32 | 37 / 53 | read 24, exec 23, edit 5, write 1 | 1 | 2.42M | 1 | 复查示波器 |
| 21:55 | 8 / 8 | exec 5, read 1, edit 2 | 0 | 0.68M | 0 | 快速修复 |
| 22:28 | 2 / 1 | read 1 | 0 | 0.18M | 0 | “还有什么问题吗” |
| 22:29 | 25 / 31 | exec 17, read 7, edit 7 | 1 | 1.59M | 1 | “都修复了” |

合计：

- **335 轮、461 次工具、17 个错误（3.7%）**
- **25.22M input，24.45M cached（96.9%），未缓存 0.77M**
- 277.7k output
- 8 次 handoff
- 工具 model_output 约 2.20 MB

最近 9 条工具构成：

| 工具 | 调用 | 占比 |
|---|---:|---:|
| read | 228 | 49.5% |
| exec | 160 | 34.7% |
| edit | 69 | 15.0% |
| write | 4 | 0.9% |

与全部 37 条相比，recent 9 的 `read` 占比从 31% 升到 49.5%，`exec` 从 54.7% 降到 34.7%。这不是工具层变化，而是任务类型从“大范围执行/测试”转向“读代码、审查、定点修复”。

---

## 五、17 个错误逐类分析

### 5.1 EXEC_FAILED：9 次，8 次是测试/构建失败

| run | 命令 | 实际原因 |
|---|---|---|
| 20:14 | `ls internal/app && wc -l ... arrival*.go` | `arrival*.go` 没有匹配，`wc` exit 1 |
| 20:49 | `git grep -n ... -n internal/app` | `-n` 放在路径后，`git grep` 报参数顺序错误 |
| 21:19 | `go test ./internal/app -run ...` | `declared and not used: s`，测试编译失败 |
| 21:19 | 同上 | `TestSpectrumDeviceGapRestartsWindowAndCounts` 的 gap count 断言失败 |
| 21:19 | 同上 | gap not reported，断言失败 |
| 21:19 | 同上 | 同一测试继续失败 |
| 21:19 | `go test ... -run TestSpectrumDeviceGapRestartsWindowAndCounts` | 仍是 gap count |
| 21:19 | `gofmt -l ... && go test ...` | gofmt 有输出 + 测试失败 |
| 21:32 | `go test ... TestSpectrumContinuityBoundaryRestoresConfiguredRate` | 连续性边界断言失败 |

这些是 TDD 红→绿循环，说明工具正确返回了 exit code、stdout/stderr，模型据此修复。21:19 最终 `go build`、`go vet`、`go test ./...` 全绿。

### 5.2 编辑错误：7 次，都是锚点问题

| 错误 | 次数 | 工具返回的诊断 |
|---|---:|---|
| `AMBIGUOUS_MATCH` | 2 | `match_lines: [35, 76]` / `[73, 321]` |
| `TEXT_NOT_FOUND` | 4 | `candidate_range` + `read` result ref |
| `NO_OP_EDIT` | 1 | 改完字节没变化 |
| 合计 | 7 | 模型均能据此重读/收窄锚点 |

代表性例子：

- 20:49 `internal/app/scope_controller.go`：`old_text` 匹配两处，工具返回 `match_lines`；
- 21:19 `internal/app/spectrum_controller.go`：`old_text` 已不存在，工具返回 `candidate_range`；
- 22:29 `internal/app/oscilloscope_test.go`：读到的锚点过期。

这说明 edit 工具的**错误反馈是可操作的**，不是“报错就卡死”。

### 5.3 其他

- `FILE_NOT_FOUND` 1 次：读 `internal/app/spectrum.go`，文件不存在；工具建议用 `write`。
- `EXEC_TIMEOUT`、`UNKNOWN_SKILL`、`INVALID_ARGUMENT`、`INVALID_PATH`、`OVERLAPPING_EDITS`：最近 9 条均为 0。

### 5.4 护栏

- 20:14 之后 **0 次** `EXEC_IGNORED_DIRECTORY`。
- 16:07、17:26、18:41 的三次是真正根扫描：
  - `grep -rn ... .`
  - `find .sourceharness ...`
- 这些不是 quoted pattern / 管道误杀；053c400 修复在真实调用里生效。

---

## 六、工具设计上的好信号

1. **read-before-edit 成为默认路径。** 最近 9 条 49.5% 是 read，编辑前通常有明确读取；20:14、21:13 的纯审查任务几乎全是 read。
2. **edit 的错误信息足够模型自我修复。** `AMBIGUOUS_MATCH` 给匹配行，`TEXT_NOT_FOUND` 给候选范围和 read ref，`NO_OP_EDIT` 明确说字节没变。
3. **测试失败被当作正常反馈，而不是异常中断。** `EXEC_FAILED` 保留 exit code、stdout、stderr、workspace revision；模型可以继续修。
4. **工具选择有纪律。** 20:47 的“还没运行完吗？”没有为了凑动作而调工具；22:28 只读一次就回答。
5. **验证闭环真实存在。** 20:49、21:19、22:29 最终都跑到构建/静态检查/测试，并在最终回答里列出命令与结果；对未验证的真实硬件、`-race` 也明确标注。
6. **没有基础设施级错误。** 最近 9 条没有超时、没有 ACP 断连、没有未知工具、没有 journal 损坏。

---

## 七、成本与长任务

最近 9 条共 25.22M input，其中 96.9% 是 cached；真正未缓存约 0.77M。绝对量仍然大，但主要来自两条长 run：

- 20:49：136 轮 / 197 次工具 / 11.07M input / 32 次 edit；
- 21:19：92 轮 / 112 次工具 / 6.27M input / 23 次 edit + 6 次测试失败。

它们的成本结构是：

- 大量 read（91 / 50）建立上下文；
- 多轮 edit（32 / 23）修正；
- 多轮 `go test`（失败后逐个修）；
- 3 + 2 次 handoff 维持上下文。

这不是工具 bug，而是**任务范围 + 测试循环**。如果只改一个文件，成本会回到 21:55/22:28 那种 1–8 次工具的量级。

---

## 八、建议

### 8.1 编辑精度（收益最高）

- 在 edit 前自动 re-read `old_text` 所在范围，或让 edit 在 `TEXT_NOT_FOUND` 时直接返回候选块内容，而不仅是 range；
- 对 `AMBIGUOUS_MATCH` 返回每个候选的上下文片段，模型可一次选对；
- 这不是必须改工具，也可以先在系统提示里要求“edit 前必须 read 最近 revision”。

### 8.2 测试循环

- 21:19 连续 6 次 `go test` 失败，每次只修一处；更省的方式是先跑一次完整测试收集全部失败，再批量修；
- 可以给模型的提示里加一条：同一包测试连续失败 2 次后，先读完整失败列表，再改。

### 8.3 长任务预算

- 最近 9 条里 2 条超过 6M input；全部 37 条里 3 条超过 5M；
- 建议在 5M input 或 20 分钟附近强制 checkpoint/handoff，而不是等到上下文窗口；
- 现在 handoff 只管上下文，不管总成本。

### 8.4 传输

- 两次 SSE 坏帧都靠 resume 恢复；不要盲目重试（已流出文本会重复）；
- 诊断已加，等下一次坏帧抓到 raw 片段后再决定修 Magpie 还是 SourceHarness。

### 8.5 验证

- 工具层已经能返回测试结果，但“是否允许宣告完成”仍由模型判断；
- 对代码任务可以增加一个轻量门禁：最终回答前必须有一次成功的 `build` / `test` receipt，否则标记“未验证完成”。

---

## 九、限制

- 42 条 DB run 中只有 37 条有完整 journal；token/tool 总量是这 37 条的合计。
- 最近 9 条集中在 `SerialPortTool`，不能代表所有仓库；但工具层行为与仓库无关。
- 工具错误数包含大量**预期中的测试失败**，不能直接与“基础设施故障率”混为一谈。
- 没有做同任务 A/B，也没有做并发/故障注入；结论是运行记录评估，不是基准测试。

---

## 十、总评

| 维度 | 评价 |
|---|---|
| 工具桥 / ACP | **A-**：1,856 次调用，无断连/超时/未知工具 |
| 护栏 | **A-**：误杀已消失，剩余拦截是真根扫描 |
| 编辑工具 | **B+**：诊断可操作，但模型仍会拿旧锚点 |
| 测试反馈 | **A-**：exit code/stdout/stderr 完整，支持红绿循环 |
| 成本治理 | **C+**：长任务可到 11M input / 197 次工具，无硬预算 |
| 验证闭环 | **B**：有真实测试，但依赖模型主动执行 |

**判断：工具底座已经可以日常使用；下一步的投入应该从“修工具”转向“减少无效编辑轮次、压缩测试循环、给长任务设预算”。**

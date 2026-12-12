# SourceHarness ACP 后续运行评估（2026-12-12，acp-01 七条 run）

> 样本：MyBuddy `external_agent_runs` 中 `agent_id=sourceharness`、任务 `remote-4702678c-d6aa-4cb3-a87c-67b7039444d8`、会话 `acp-01` 的 7 条后续运行（09:59 之后）。
> 数据：`~/.mybuddy/app.db` + `C:\Users\servi\Documents\GitHub\wavealstra_harness\.sourceharness\sessions\acp-01\events.jsonl`。
> 时间：2026-12-12 10:08 / 10:11 / 10:32 / 10:36 / 10:58 / 12:33 / 13:17（Asia/Shanghai）。
> 版本：`6990817`（P0/P1 路径与 find guard）之后。

---

## 一、结论

1. **普通对话轮次已经稳定。** 10:08、10:32、10:36 三条都在 47–64 秒完成，0 工具错误；10:11 也只有 214 秒。
2. **大重构仍是成本炸弹。** 10:58 的“项目模块下线第一步”用了 23.4 分钟、4.88M input；13:17 的“第二步物理删除”用了 **36.2 分钟、282 轮、367 次工具、22.1M input**，触发 3 次 handoff。
3. **resume + handoff 经受了真实故障。** 12:33 上游 SSE 返回损坏 JSON，run 失败；13:17 从 checkpoint 续接并完成剩下的工作。
4. **guard 仍有残余误杀。** 后续 7 次 `EXEC_IGNORED_DIRECTORY` 中至少 4 次是误杀：quoted regex 被拆成路径、管道里的 `rg -v`/`rg -i` 无路径被当成根扫描；另外 3 次是确实该拦的根扫描/显式 artifacts 扫描。
5. **工作区留下一个未提交的大重构。** 54 个文件、+165/−1199，包含大量 `project-*` 测试删除；`typecheck` 和 `lint:invariants` 通过，但需要单独 review/commit。

---

## 二、七条运行总览

| # | 时间 | 模式 | 时长 | 轮次/工具 | 工具错误 | input（缓存） | 未缓存 | 输出 | 结果 |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| 1 | 10:08 | resume | 47.0s | 7 / 11 | 1 | 557,554（539,295） | 18,259 | 4,733 | 完成，快速问答 |
| 2 | 10:11 | resume | 213.7s | 26 / 36 | 5 | 1,314,494（1,274,375） | 40,119 | 16,802 | 完成，1 次 handoff |
| 3 | 10:32 | resume | 63.2s | 7 / 10 | 0 | 341,717（328,332） | 13,385 | 6,791 | 完成，项目定位分析 |
| 4 | 10:36 | resume | 63.9s | 8 / 13 | 0 | 519,563（495,393） | 24,170 | 7,513 | 完成，侧栏定位澄清 |
| 5 | 10:58 | resume | **1,405.6s** | 70 / 84 | 4 | 4,878,026（4,747,218） | 130,808 | 37,755 | 完成第一步 UI 下线 |
| 6 | 12:33 | resume | 104.7s | 20 / 30 | 1 | 1,967,824（1,924,805） | 43,019 | 9,662 | **失败：SSE JSON 损坏** |
| 7 | 13:17 | resume | **2,173.4s** | 282 / 367 | 8 | **22,098,870（21,620,065）** | 478,805 | 103,381 | 完成第二步物理删除 |

合计：

- **67.9 分钟**（4,071.5s）；
- **420 轮模型调用、551 次工具调用、19 个工具错误（3.4%）**；
- **31.68M input tokens，30.93M 命中缓存（97.6%），未缓存 748.6k**；
- **186.6k output tokens**，其中 reasoning 约 92.8k；
- 5 次 handoff：10:11、10:58、13:17（3 次）。

---

## 三、短轮次：已经“顺”的部分

### 10:08（47s，7 轮，11 工具）

- prompt 18 字符：“看板要不要挪动到侧栏用量统计上方位置”。
- 只读 11 次，无 exec；1 次 `FILE_NOT_FOUND`，随后纠正。
- 47 秒给出布局建议，符合“轻量咨询”的预期。

### 10:32 / 10:36（63–64s，0 错误）

- 10:32：“这个项目定位其实很尴尬，你帮我分析下” → 8 轮、10 次工具、0 错误。
- 10:36：“不是这个，我说的是侧栏，比例和自动化中间那个项目” → 8 轮、13 次工具、0 错误。
- 这两轮说明：**resume 上下文 + 短 prompt 已经能稳定承接前文纠正**，不需要重新探索项目。

### 10:11（214s，26 轮，36 工具，5 错误）

- 任务：“任务成果和工作台挪下去吧”。
- 3 次 guard 误杀 + 2 次 exec 失败；仍完成。
- 触发一次 soft handoff（116,855 → seed 12,841），最终 context 39,755。
- 这条是“中等改动”的正常成本，错误主要来自 guard，而不是工具语义。

---

## 四、长 run：能做完，但代价过高

### 10:58（23.4 分钟，第一步 UI 下线）

- prompt 4,340 字符，是一份详细的“两步砍掉项目模块”执行清单。
- 70 轮、84 次工具：exec 59、read 11、edit 14。
- 模型 343s；工具 1,056s，接近 18 分钟——主要花在 build/test/typecheck 和多轮验证。
- 一次 soft handoff（113,651 → seed 24,146），最终 context 78,149。
- 完成内容：导航/路由、项目通知、ChatInput/ChatView、TaskBoard 项目分组、相关测试适配。
- 质量：`typecheck`、`lint:invariants`、`test:task-board` 通过；桌面测试的“系统通知”坐标点击失败，用 `git stash` 回退本次 4 个文件到 HEAD 复现，证明不是本次引入。
- 最终明确说“第二步尚未执行”，并给出 Blueprint 复用 resolver 的避坑步骤——**边界清楚、没有硬删**。

### 13:17（36.2 分钟，第二步物理删除）

- 282 轮、367 次工具：exec 239、read 75、edit 48、write 4、job 1。
- 模型 1,361s；工具 789s；合计 36 分钟；三次 handoff（136,144 → seed 14,789；124,416 → seed 21,593；117,221 → seed 24,509），最终 context 110,675。
- 8 个错误：guard 3、invalid argument 1、exec failed 4；没有 timeout。
- 完成内容：
  - 删除 `src/main/project/`、renderer project 目录/Store、IPC/Preload、20+ 测试脚本；
  - 修 `scripts/remote-access-test.ts` 中 5 处旧位置参数；
  - 移除 app-store 的旧 `listProjects` stub；
  - 更新 `architecture-graph-baseline.json`（fileCount 1690、edgeCount 6413、preloadContract.keys 75）；
  - 更新 README 与 `docs/projects-module-retirement.md`；
  - 删除根目录 79 个 `UsersserviAppDataLocalTempcrowncad*.js` 残留（约 20MB）。
- 验证：
  - 我独立复跑：`pnpm typecheck` 通过、`pnpm run lint:invariants` 通过。
  - 最终自述：architecture 270/270、architecture-graph 5/5、ipc-channel-inventory、library/notes/work-graph/runtime-materials/agent-loadout/task-board/app-store/gateway/remote/cron/acp 相关测试通过。
  - 既有失败：`test:dots-reply-recovery`（HEAD 独立 worktree 复现）、`test:answer-routing-dev`（需要交互 Electron）、`test:db-migration`（Windows 临时目录 EPERM）。
- 质量判断：**完成度高、验证扎实**，但 22.1M input、282 轮说明这类大重构应该拆成多个 SourceHarness run，而不是一次性跑完。

---

## 五、SSE 失败与恢复

12:33 run 的 DB/ACP 错误：

```
SSE protocol error: Invalid JSON in SSE event: trailing characters at line 1 column 1163. The run can be resumed.
source_harness acp: ACP v1 over stdio
```

- 这是上游 gateway/SSE 响应格式问题，不是 ACP 帧、不是 SourceHarness 工具错误。
- 20 轮、30 工具、1.97M input，运行 104.7s 后失败；`recovery_state=resume-available`。
- 13:17 成功从 checkpoint 续接，最终完成第二步；**resume 的价值在这里得到验证**。
- 但 13:17 最终回答把上一轮解释成“被运行轮次上限中断”，与记录中的 SSE JSON 损坏不一致。恢复动作正确，归因需要复核；否则用户会误以为只是 turn cap。

---

## 六、guard 误杀：残余问题

后续 7 次 `EXEC_IGNORED_DIRECTORY`：

| run | 命令要点 | 判定 |
|---|---|---|
| 10:11 / 543.3.2 | `rg -n "function UiIcon\|export .*UiIcon" shared/src ... \| head` | **误杀**：quoted regex 被 `command_tokens` 拆开，`.*UiIcon"` 被当成路径，`prefix "."` 触发根扫描 |
| 10:11 / 543.18.1 | `rg ... \| rg -v "extensionModes\|..." \| head` | **误杀**：管道中的 `rg -v` 无路径，被当成扫描工作区根 |
| 10:11 / 543.19.1 | `rg ... \| rg -i "nav\|rail..." \| head` | **误杀**：同上 |
| 10:58 / 849.64.1 | `grep -rln ... src scripts artifacts package.json README.md` | **正确**：显式包含 `artifacts`，按策略拦截 |
| 13:17 / 1547.60.1 | `grep -rn "class .*ImBuffer\|record(" ...` | **误杀**：quoted regex 被拆，`.*ImBuffer` 触发根扫描 |
| 13:17 / 1547.141.1 | `grep -rln ... .`（无 exclude） | **正确**：根目录扫描且会进 `build`/`artifacts` |
| 13:17 / 1547.142.1 | `grep -rln ... --exclude-dir=node_modules --exclude-dir=artifacts --exclude-dir=out .` | **正确**：仍会进 `build`，当前环境确实存在 |

小结：**4 次误杀、3 次正确拦截**。根因不是 `cd`/`*.go`（上次已修），而是：

1. `check_scan_segment` 仍用不尊重引号的 `command_tokens`，把 `.*pattern` 当成路径；
2. 管道中的 `rg -v`/`rg -i` 没有路径，被当成磁盘根扫描。

这两类都可以用现有 `shell_words` + 管道上下文修正，属于下一轮的小补丁。

---

## 七、Token 与上下文

### 7.1 总量

| 指标 | 值 |
|---|---:|
| input tokens | 31,678,048 |
| cached input | 30,929,483（97.6%） |
| uncached input | 748,565 |
| output tokens | 186,637 |
| reasoning tokens | 92,849 |
| 工具 model_output | 约 1.55 MB |
| 工具调用 | 551 |
| 工具错误 | 19（3.4%） |

### 7.2 上下文与 handoff

| run | 首轮 input | 末轮 input | handoff |
|---|---:|---:|---|
| 10:11 | 89,009 | 39,755 | soft 116,855 → seed 12,841 |
| 10:58 | 77,005 | 78,149 | soft 113,651 → seed 24,146 |
| 13:17 | 111,094 | 110,675 | hard 136,144 → 14,789；soft 124,416 → 21,593；soft 117,221 → 24,509 |

13:17 是最典型的：282 轮、22.1M input，如果没有 handoff，上下文早已越界；三次 handoff 把工作集稳定在 11 万左右，最终仍能完成。

---

## 八、完成质量

### 好的部分

- 10:58 第一步与 13:17 第二步都按清单执行，没有把“物理删除”硬塞进第一步。
- 13:17 修了两个真实的迁移遗留：`remote-access-test.ts` 的位置参数、app-store 的旧 stub；不是只改实现不管测试。
- 既有失败用 HEAD 独立 worktree 对照，明确区分“本次引入”和“既有环境问题”。
- 清理了 79 个临时 bundle，工作区少约 20MB 垃圾。
- 我独立验证了 `pnpm typecheck` 与 `pnpm run lint:invariants` 都通过。

### 不足

- 13:17 对上一轮失败原因的解释（“轮次上限”）与 SSE 记录不一致。
- guard 仍有 4/7 误杀，且都在 quoted regex 或管道过滤场景；这些会浪费轮次。
- 大重构一次性跑 282 轮/36 分钟，成本过高，也不利于 review。
- 项目模块下线第二步还没有提交，工作区有 54 个文件、+165/−1199，含大量测试删除；需要单独 review/commit。

---

## 九、建议

1. **先修 guard 的两类残余误杀**：
   - `check_scan_segment` 改用 quote-aware tokenizer；
   - 管道中的 `rg -v`/`grep -v` 无路径时视为 stdin 过滤，不触发根扫描。
2. **把项目模块下线拆成可审的提交**：
   - 第一步 UI 下线；
   - 第二步物理删除 + baseline/test 适配；
   - 已知既有失败单独记录，不混入“本次全绿”。
3. **SSE 失败要抓原始响应**：下次出现 `trailing characters` 时保留 gateway 原始 body，确认是代理拼接还是事件格式问题；否则 resume 只能补救，不能预防。
4. **大任务主动拆 run**：像“删项目模块”这种跨 50+ 文件的改动，按阶段让 SourceHarness 每轮只做一个可验证单元，避免 22M input、282 轮的巨型 run。
5. **提交前复核**：当前 typecheck/invariants 已过，但 54 文件的重构需要人工看 diff，尤其是删除的测试脚本与 IPC 基线。

---

## 十、方法与限制

- Token 来自 `model_response.usage`；`uncached = input_tokens - cached_input_tokens`，`output_tokens` 含 reasoning。
- 工具错误来自 `tool_result.status != ok` 的 `code`；guard 判定逐条读取原始 `tool_attempt` 参数后人工分类。
- 时长为 DB `completed_at - started_at`；模型/工具时间来自事件 `elapsed_ms`。
- 这是同一任务、同一会话的 7 条样本，不代表所有任务；完成质量按最终答案、测试 receipt 与独立复跑判断。

# SourceHarness v2.7.2 问题分析与改进规划

> 基准：`673a017`（tag `v2.7.2`，`Cargo.toml` 2.7.2），2026-12-11。
> 方法：结构化分析两份工具调用导出——`reports/tool-calls-2026-12-11/`（1 会话 39 次调用，v2.7.2 自评运行）与 `reports/local-archive/reports/tool-calls-2026-12-09/`（6 会话 1488 次调用，v2.7.0 前后），并对照当前源码核实机制（`exec.rs`、`mini_shell/eval.rs`、`compact.rs`、`guard.rs`）。
> 与 12-10 旧分析（`reports/local-archive/reports/sourceharness-project-analysis-2026-12-10.md`）的关系：旧稿的 P0（README/文档漂移、版本标签断裂、CHANGELOG 缺失）已确认修复——tag 已到 `v2.7.2`，README 限额与内核一致，`tests/docs_contract.rs` 锁文档契约。本稿聚焦**调用记录里暴露的行为层问题**，不重复文档审计。

---

## 一、结论

v2.7.2 的内核修复是真实有效的：12-11 会话错误率 3/39（7.7%，且其中 2 条是环境/复合命令问题），对比 12-09 档案的 48/1488；模型已正确使用 `background=true` + `job` 跑长构建，不再 `sleep 240` 轮询 CI。

但最新一次运行暴露了一条**完整的新问题链**：两个合法后台 job 在 Windows 上争用 `target/` 构建产物 → 管道退出码掩盖构建失败 → 模型为解锁 exe 杀掉评测 job → 重跑测试时又用 `| tail` 截掉聚合行 → 被迫第三次全量重跑。一次 4 分钟的自评里，约 94 秒花在重复跑同一套测试，v2.7.2 的确定性评测语料则被杀在半途、没有产出 summary。

**当前短板不在单工具语义，而在三处"组合场景"：job 之间的资源感知、管道语义对模型的可观测性、以及软性描述约束的执行力。**

---

## 二、12-11 最新 trace（v2.7.2）：逐条问题与证据

会话 `s-20261211-034036`（"又更新了，你重新评价下你自己，然后导出工具调用记录"），39 次调用：exec 27 / read 9 / job 3。

### P0-1 后台 job 之间无资源感知：Windows 构建产物争用

- `seq107`：b1 = `cargo clippy … && cargo test …`（background）。
- `seq129`：b2 = `python scripts/eval_tool_event_tree.py --exe target/debug/source_harness.exe …`（background）。
- `seq170` poll b1：clippy 通过，但 cargo test 报
  `error: failed to remove file …\target\debug\source_harness.exe — 另一个程序正在使用此文件 (os error 32)`。

原因：b2 的评测反复启动 `target/debug/source_harness.exe`，b1 的 cargo test 要重链接同一文件。内核有 workspace revision 乐观锁管 edit/exec 写冲突，有 `GIT_OPTIONAL_LOCKS=0` 管 git 索引竞争，但**对"构建会替换正在被其他 job 使用的产物"没有任何感知**。模型被迫在 `seq179` 杀掉 b2 来解锁——这是正确的自救，但代价是评测中断。

环境放大因素（本轮实测确认）：本机 cargo 为带全局共享构建缓存的 fork（`huacnlee/cargo 0.103.0-2`），target 强制落在 `~/.cargo/targets/<项目哈希>` 且 **`CARGO_TARGET_DIR` 覆盖无效**（本轮验证门禁两次尝试均被重定向回共享路径）；b1 回执里的 `Cleaned 109 stale build units, 1.2GiB freed (build.gc)` 即该 fork 的自动 GC。这意味着"给 eval 设独立 CARGO_TARGET_DIR"在此环境不可行，缓解方案应以**复制 exe 到独立路径**为主。

### P0-2 管道退出码掩盖失败：`cargo test | tail && echo TESTS_DONE` 回执为 ok

`mini_shell/eval.rs` 的管道语义是 POSIX 标准的"取末段退出码"。b1 里 `cargo test 2>&1 | tail -40` 的退出码是 tail 的 0，于是 `&& echo TESTS_DONE` 照常执行、job 回执 `status=ok`——**构建失败被管道吞掉**，模型只能靠读 preview 里的 `warning: build failed` 文本来发现。对人是常识，对把回执当结构化事实的模型是陷阱；loop guard 与 orchestrate 的 ok/failed 判定同样会被骗。

### P0-3 "不要管道截断套件输出"的软约束无效：两次全量重跑，94 秒浪费

`compact.rs:41` 的 exec 描述明确写着 *Do not pipe cargo/pytest through head/tail*，v2.7.2 还专门修了蒸馏预算（CHANGELOG："no longer … provokes a full cargo test | grep rerun"）。但 12-11 trace 里：

- `seq187`：`cargo test … 2>&1 | tail -35`（47.8s）——tail 只留 2417 字节，多 target 的 `test result:` 聚合行被截掉，**蒸馏器根本拿不到完整日志**（v2.7.2 的修复只覆盖内核侧，管不住模型侧的管道）。
- `seq194`：`cargo test … | grep -E "^test result:|…" | tail -30`（46.5s）——第三次全量重跑才拿到聚合行。

同一套测试跑了三遍（b1 一次 + 前台两次）。描述性引导对"肌肉记忆式"的 `| tail` 约束力不足，需要内核级检测/提示。

### P1-4 管道让后台 job 失去可观测性；v2.7.2 评测证据缺口

- `seq175` poll b2：`still running (26602 ms of 300s). Latest output: (none yet)`——命令以 `| tail -15` 结尾，shell 管道缓冲导致**结束前零输出**，poll 永远看不到进度。
- b2 随后因 P0-1 被杀。`tmp-eval-v272/` 只有 ws 工作区、**没有任何 summary/results 文件**：v2.7.2 的确定性语料评测至今没有完成记录（`docs/evidence/` 最新一组仍是 12-10 的 v2.7-regression，覆盖 v2.7.0）。

### P1-5 复合命令的部分失败污染整体状态

`seq163`：`git log …; echo ---; git diff --stat …; echo ---; python -c "…"`——git 部分全部成功且有输出，末尾 python 因 reports 路径已迁移到 local-archive 而 exit 1，整条回执 `EXEC_FAILED`。模型拿到有用输出却背上一次"失败"，guard 的失败计数也被污染。12-09 档案里这类"复合命令尾段失败"是 EXEC_FAILED 的最大来源之一（30 条中约半数）。

### P1-6 journal schema 无正式契约，模型反复逆向解析失败

- 12-11 `seq93`：模型自写脚本把事件里的**内联文本**当 blob 哈希拼路径，`OSError: [Errno 22] … blobs\# SourceHarness v2.7.1 现状评估…`。
- 12-09 档案同类失败至少 5 条：`KeyError: 'run'`（×2）、`'NoneType' object has no attribute 'decode'`、`join() argument … not 'NoneType'`、heredoc 截断。

`events.jsonl` 是恢复/回放/审计的唯一事实来源，但字段语义（内联 vs blob 引用、哪些事件带 run/round、prune 后哪些 blob 会消失）没有文档，每个会话都要重新试错。`scripts/export_tool_calls.py` 已是正确方向，应升格为带 schema 文档的正式契约。

### P2-7 导出自指盲区（固有限制，说明即可）

`seq208`（导出命令本身）在导出里没有回执（status=None）——导出发生在该调用执行中，永远无法包含自己。属固有限制，建议在 export summary 里注明"最后一条调用为导出自身，无回执"。

---

## 三、12-09 档案（1488 次）：历史模式盘点

### 已被 v2.7.x 修复（对照源码确认）

| 旧模式 | 证据 | 现状 |
| --- | --- | --- |
| grep 无匹配 exit 1 被记 EXEC_FAILED、喂 guard | 12 条纯 grep 失败；guard `REPEATED_FAILURE` 共 46 次 | `exec.rs:852` `search_no_match` 已放行（限单命令、stderr 为空） |
| `sleep 240; gh run view` 前台轮询 CI | 39 条 sleep 调用，累计 **1634 秒**纯等待 | job 工具 + 12-11 已正确使用 background |
| 完成 job 重 poll 得 JOB_NOT_FOUND | — | v2.7.0 幂等回放已修 |
| 版本/文档漂移 | 旧分析 P0 | tag v2.7.0/.1/.2、CHANGELOG、docs_contract 测试均已落地 |

### 仍然存在

1. **exec:read = 1257:162（约 8:1）**。read 平均 50ms，exec 平均 4.8s（含 sleep 长尾；纯命令也在 100–500ms 量级，且非只读 exec 前后各一次工作区快照）。12-11 仍有 7 次 `ls`、2 次 `cat`、1 次 `grep` 走 exec。`compact.rs:16` 已有 read-first 引导，方向对、力度不够。
2. **973 条 `cd` 前缀**（`cd . &&`、`cd "$(pwd)"`、`cd /c/Users/…`）：exec 本就锚定工作区根，这些前缀纯耗 token，还引入 Git Bash 路径风格混用。
3. **133 条 heredoc（10 条失败）**：Windows 路径反斜杠进 Python 字符串引发 SyntaxError、heredoc 被截断（`here-document … delimited by end-of-file`）。描述已引导用 `stdin`，但历史会话证明 heredoc 是高频陷阱。
4. **40 条 `/tmp` 引用**：mini_shell 的重定向把 `/tmp` 映射到平台临时目录，但原生程序收到的 `/tmp/...` 参数按 `C:\tmp` 解析——`cat > /tmp/an.py` 成功、`python /tmp/an.py` 找不到文件（12-08 `seq710`）。**跨后端路径语义不一致**。
5. **递归扫描撞保留目录**：`grep -r` 扫到 `.sourceharness/*.lock` 报 `Device or resource busy` 且 EXEC_TIMEOUT（2 条）；`du -sh .` 扫 target/ 超时。现有 `EXEC_IGNORED_DIRECTORY` 防护未覆盖这些形态。
6. **INVALID_ARGUMENT 不指认字段**：`Supply optional stdin up to 65536 bytes and a timeout of 1–300 seconds`——既没说是哪个参数错了，限额文案也落后于现行 1 MiB / 1800s（12-08 两条因此浪费轮次）。
7. **106 条套件输出被管道截断**（cargo/pytest/unittest | tail/head/grep）：P0-3 不是偶发，是贯穿两个世代的稳定行为模式。

---

## 四、改进规划

原则：延续仓库一贯的"先证据后改动"——每项都给出落点与可 A/B 的验收口径；遵守既有不变量（不做 OS 沙箱、工具参数保持宽松、单进程）。

### P0（下一版 v2.7.3 / v2.8 主题：组合场景的正确性与可观测性）

| # | 改动 | 落点 | 验收 |
| --- | --- | --- | --- |
| 1 | **管道阶段退出码进回执**：mini_shell 已知每段退出码，receipt 增加 `pipeline_stage_failures: [{segment, exit_code}]`；末段 0 但前段非 0 时 preview 顶部加一行警示。可选 `pipefail=true` 参数（默认关闭，保持 POSIX 兼容） | `mini_shell/eval.rs`、`exec.rs::finish` | 复现 b1 场景：`false \| tail && echo DONE` 回执必须暴露前段失败；新增回归测试 |
| 2 | **套件管道检测**：preflight 识别 `cargo/pytest/unittest … \| tail/head/grep`，前台在回执附警示（"聚合行可能被管道截断，exec 会自动蒸馏，勿加管道"），后台在 JOB_STARTED 文案中警示"管道缓冲导致 poll 无进度"。不拒绝执行（保持参数宽松不变量），只提示 | `exec.rs` preflight、`output.rs` | 12-11 场景重放：seq187 形态的调用应携带警示；用一对 A/B（各 100 题）验证重跑率下降 |
| 3 | **job 间构建产物争用防护**：启动 cargo build/test/clippy 族时，若存在命令引用 `target/` 产物的运行中 job，回执/JOB_STARTED 给出明确警示（或提供 `serialize_with_jobs` 选项排队）；同时在 eval 脚本侧默认把 `--exe` 复制到独立临时路径或设独立 `CARGO_TARGET_DIR`，从根上消除争用 | `exec.rs`/`mod.rs` job 表、`scripts/eval_tool_event_tree.py` | 复现 b1+b2 并发：不再出现 os error 32；评测与构建可并行完成 |
| 4 | **补 v2.7.2 回归证据**：完成被杀掉的确定性语料（`eval_tool_event_tree` 全量）+ 一次 1000 题 live 复跑，归档 `docs/evidence/v2.7.2-*/`（README + provenance + cases.jsonl.gz） | scripts 现成 | 证据目录落地，通过率与 v2.7.0 基线（996/1000）可比 |

### P1（v2.8：失败归因与契约化）

| # | 改动 | 落点 | 验收 |
| --- | --- | --- | --- |
| 5 | **复合命令失败归因**：receipt 记录各 segment 退出码；guard 对"前段成功、尾段失败"的复合命令降权计数；`grep;echo;grep` 形态的无匹配不再产生 EXEC_FAILED | `exec.rs`、`guard.rs` | 12-09 的 30 条 EXEC_FAILED 重放，误报率显著下降；REPEATED_FAILURE 触发数对照 |
| 6 | **journal schema 正式契约**：`docs/journal-schema.md`（事件类型、内联 vs blob 引用、prune 后的可回放边界）；export 脚本容忍缺失 blob、输出 schema 版本号；`tests/docs_contract.rs` 纳入 | `docs/`、`scripts/export_tool_calls.py` | 模型按文档一次写对解析脚本（可用 3 个 scripted 任务验证） |
| 7 | **INVALID_ARGUMENT 指认字段**：报错必须包含出错参数名、给定值、现行允许范围（从 RuntimeLimits 渲染，杜绝文案漂移） | `exec.rs` 参数校验 | 超时 600 在默认配置下报错应写明 `timeout_seconds=600 > 300` |
| 8 | **保留目录扫描防护扩展**：`grep -r`/`find`/`du` 命中 `.sourceharness`、锁文件时给 EXEC_IGNORED_DIRECTORY 式提示或自动排除建议 | `exec.rs::recursive_ignored_scan` | 复现 12-09 两条 EXEC_TIMEOUT 形态，不再超时 |

### P2（持续：经济性与卫生）

| # | 改动 | 说明 |
| --- | --- | --- |
| 9 | `cd . &&` / `cd "$(pwd)"` 前缀规范化 | preflight 剥离并在回执注明，省 token、消除路径风格混用；973/1257 的前缀率说明收益稳定 |
| 10 | `/tmp` 跨后端语义统一 | 要么 mini_shell 对原生程序参数做同样的映射，要么在描述中明确"/tmp 仅用于重定向，勿作程序参数"；配合 stdin 引导继续压 heredoc（133→目标 <20） |
| 11 | read-first 继续加压 | 对 `ls/cat/grep/sed -n` 形态的 exec，回执附"read(...) 更快且免快照"提示；用 A/B 验证 exec:read 比从 8:1 降到 4:1 以下、有效成本变化 |
| 12 | 大文件继续拆分 | `manage.rs`（~1.8k 行）、`serve.rs`（~1.7k 行）沿 v2.7.0 handoff/mini_shell 拆法继续；`src/session.zip` 未跟踪且未被 .gitignore 覆盖，删除或入库 |
| 13 | export 自指说明 | summary.md 注明末条导出调用无回执，避免误读为丢事件 |

### 有效性自评（2026-12-11 复核，按证据强度分级）

| 提案 | 证据强度 | 诚实评估 |
| --- | --- | --- |
| eval 复制 exe（P0-1 脚本侧） | **确定** | 因果链完整（b1 失败→b2 被杀→无 summary），几行代码的确定性修复 |
| 套件管道检测（P0-3） | **高，但方案需升级** | 106+2 次证据最硬；但描述已写"勿管道"仍被违反，"回执警示"可能重蹈覆辙。应升级为 `EXEC_IGNORED_DIRECTORY` 式**预检拒绝 + 逃生参数**（如 `allow_suite_pipe=true`），合规确定、不赌模型自觉。trace 内最强论据：sleep→job 的结构性改动消灭 1634s 等待，而文案引导实测仅 -3.21%（v2.7.0 A/B） |
| pipeline_stage_failures（P0-2） | 中（保险） | 本次模型自己从文本发现了 build failed，掩盖未造成实际失败；价值在 orchestrate/guard/job 的结构化判定不被骗，trace 中无实例。低成本正确性保险，勿当已量化止损 |
| 复合命令归因（P1-5） | 中低 | 46 次 guard 命中全为 observe，**无一次误暂停**；实际代价仅失败噪声 token |
| journal schema 文档（P1-6） | 降级 | export 脚本已存在且被使用，手写解析需求在消失，边际价值低于初评 |
| job 管道可观测性（P1-4） | 降级 | b2 被杀系锁争用而非 poll 无进度；该收益场景在 trace 中未实际出现 |
| P2 全部 | 边际 | 973 个 cd 前缀 ≈ 1 万 token，摊到百万级用量是零头；卫生项而非性能项 |

样本与环境边界：最新 trace 仅 1 会话 39 调用且为自评任务；P0-3 的普遍性须按仓库既有方法论做 1000 题配对 A/B（每项设 kill 标准，参照 ContextRotGc 实测否决的先例）。os error 32 依赖本机 cargo fork + Windows + 特定并发，标准语料测不出 P0-1 内核侧收益，需专门争用回归用例验收。

### 不建议做的

- **不要**给 exec 加 OS 沙箱或默认 pipefail：前者违反三平台一致性不变量，后者破坏 POSIX 语义、会让历史命令行为漂移；用"暴露信息 + 提示"替代"改变语义"。
- **不要**靠继续加长工具描述解决 P0-3：12-11 证明描述已写到位但行为依旧，边际收益趋零，应转为内核级检测。

---

## 五、边界与未验证项

- 12-11 结论基于单次 39 调用会话，样本小；P0-3 的"重跑率"需按第四节口径做配对 A/B 确认。
- 12-09 档案跨 v2.5→v2.7.0 多个版本，部分模式（sleep 轮询、grep exit 1）已被修复，引用时已区分。
- os error 32 的归因（b2 持有 exe 句柄）来自时序与错误文本推断，未做句柄级抓证；可用 Process Explorer/重放实验确证。
- 本轮验证门禁已实跑（2026-12-11，HEAD `673a017`）：`cargo clippy -D warnings` 通过；`cargo test --workspace --all-targets` 259 passed / 3 ignored / 0 failed；`check_repo_invariants.py` ok。未跑 live 模型评测。
- 门禁需越出 DSH 工作区沙箱才能运行（cargo fork 共享缓存路径在工作区外），这一点本身佐证了 P0-1 的环境放大因素。

## 六、对外部评审的核实（2026-12-11 第二轮）

一份代码级评审对本报告做了逐行核对，经源码验证：其行号引用几乎全部精确（runner.rs:140–157 逐段退出码已收齐只取末段、eval.rs:467–478 管道缓冲致 "(none yet)"、Fallback::Posix 丢失逐段码、tools.rs:66 serde 直透、compact.rs:73–74 job 超时硬编码 300、mod.rs:1015/1093、各文件行数），三个实现边界（SIGPIPE 断管误报、仅覆盖 mini_shell 后端、guard 只读 status 不介入）采纳为实现契约的必备条款。需修正两处：

1. **脚本修复清单漏掉事故脚本**：评审点名 eval_session.py/eval_live_tasks.py，但 trace 中被杀的 b2 是 `eval_tool_event_tree.py`（:230/:239 同样直吃 --exe）；直接 spawn --exe 的评测脚本约 10 个，应抽共享"复制 exe"helper 全量接入，否则事故原样复发。
2. **guard 机制误读一半**：fingerprint 已含 workspace revision（guard.rs:58/:75），edit_receipt/通过 validate/回滚断链（:64–68），文件级进展本就会重置 stall。残余缺口仅：(a) `.git` 为保留目录（tools.rs:70），git commit 不改 revision，提交型进展不重置；(b) 失败 exec 自身 changed 非空仍计 stall。修复应针对这两点，勿重复实现已有重置。

设计分歧保留：评审主张套件管道"只警示、千万不拦截"。结合其边界 C（不改 status、guard 不介入），整个 v2.7.3 将成纯信息投递，而 trace 已证明静态文案对该习惯无效（106+2 次）。"调用时警示更有效"是未验证假设。折中：最窄形态 `cargo/pytest/unittest … | tail/head` 预检拒绝 + `allow_suite_pipe` 逃生参数（EXEC_IGNORED_DIRECTORY 先例），或事后检测缺聚合行再定向提示（零误伤）；与纯警示版做三臂 A/B 裁决。SIGPIPE 过滤需分平台（Windows 无 SIGPIPE），builtin 段走 tempfile（eval.rs:445）无断管。

执行顺序采纳"脚本先行→内核小改→schema 文档"，附加条件：脚本修复全量覆盖；内核改动配 A/B 与专门并发争用回归用例。

## 附录：证据索引

| 主题 | 路径 |
| --- | --- |
| v2.7.2 自评 trace（39 调用） | `reports/tool-calls-2026-12-11/all.jsonl`（seq 93/107/129/163/170/175/179/187/194/208） |
| 历史 trace（1488 调用） | `reports/local-archive/reports/tool-calls-2026-12-09/all.jsonl` |
| 上一轮项目分析（v2.7.0） | `reports/local-archive/reports/sourceharness-project-analysis-2026-12-10.md` |
| 管道语义 | `src/session/mini_shell/eval.rs`（last_exit） |
| grep 无匹配放行 | `src/session/exec.rs::finish`（search_no_match） |
| 套件管道软约束 | `src/session/compact.rs` exec_desc |
| 未完成的 v2.7.2 评测 | `tmp-eval-v272/`（仅 ws，无 summary） |

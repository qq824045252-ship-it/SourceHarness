# SourceHarness v2.7.3 复评（HEAD `cbba032`，2026-12-11）

> 基准：`cbba032`（tag `v2.7.3` + 2 个提交；`Cargo.toml` 2.7.3），运行中二进制
> `tools_revision=7e699d57f666`（本轮会话即由该构建驱动）。
> 方法：用运行中的内核**实测**新机制（探针命令 + 回执），在 HEAD 上重跑门禁与两套语料，
> 对照 `v2.7.2..HEAD` 源码 diff，并复核两份 trace：`s-20261211-034036`（v2.7.2 自评，32 exec/9 read）
> 与 `s-20261211-043124`（v2.7.3 开发会话，37 exec/14 read）。原始证据见文末索引。
> 与 `reports/sourceharness-v2.7.2-analysis-2026-12-11.md` 的关系：该稿的 P0-1/2/3/4 在本版全部落地，
> 本稿验证其真实效果，并报告**新暴露的问题**（其中一条是 P0）。

---

## 一、结论

1. **v2.7.3 的三条 P0 都真的落地了，而且实测有效**：套件管道预检拒绝、管道阶段失败透出、
   eval 侧 exe 分阶段拷贝。回执文案质量高，逃生参数齐全（见 §二）。
2. **但"后台 job"这条主线上存在一个 P0 级正确性缺陷**：job 的收尸是**惰性**的（只在 job 工具被调用时发生），
   而超时判断在 `poll()` 之前执行，于是"早已成功退出、只是没人轮询"的 job 会在下一次轮询时被
   **误报为 `EXEC_TIMEOUT`**（status=error、exit_code=null）。3 秒 + 睡 6 秒即可复现（§三 P0-1）。
   这条恰好命中本版最推荐的用法（长构建 → 后台 job → 做别的事 → 回来轮询）。
   除受控复现外，本轮还撞上一条**非探针**的同形状 A/B（b12 在 +10 s 收走 → `ok`；b13 在 +347 s 才收 → 超时），
   以及 `job_nudge` 因同一张未收尸的表而催促模型去 poll 一个早已完成的 job（§三 P0-1 证据 2/5）。
3. **空 heredoc 的 300 秒静默超时仍在**：12-11 那次 300 秒事故（`seq525`）本轮复现 6 次
   （5 次探针 + 1 次写稿时漏掉 heredoc 终止行的现场事故，同样烧满 300 s）；
   根因在 Python 3.14 + Windows NUL stdin（`isatty()` 为真 → `_pyrepl` 死循环刷 traceback），
   内核本身没做错，但**只有内核能把 300 秒变成 1 秒**（§三 P0-2）。
4. 预检有 3 个精度缺口：一层 `sh -c` 即可绕过；`pytest --version | head` 被误伤；
   `head` 消费的掩盖被当成 broken pipe 过滤掉（Windows 上并没有 SIGPIPE）（§四）。
5. **read-first 依旧无效**——终版统计 `exec` **140** : `read` **19**（7.4:1），其中 42 条以
   `cat/head/tail/sed -n/grep` 开头（`read` 可直接覆盖，占 exec 的 30%），10 条是反复 `cd .sourceharness/… &&
   python -c` 的分析命令（见 §八 自评）；12-11 两次自然会话为 3.6:1 与 2.6:1，也没有到 read 优先。
   问题不在措辞，在**工具定义顺序**（`exec` 仍排在 `read` 前）与零成本违约。
6. 证据链已补齐：HEAD 上 **1000/1000** 确定性语料、**150/150** 并发重建下的复跑、
   clippy 0 + **272 passed / 3 ignored**、invariants ok、38 条 Python 单测、
   **live 22/22（策展集）+ live 100/100（edit_value 切片）**。
7. 版本语义：从内核 API 看这是 patch；从**模型契约**看这是 breaking（原本合法的命令现在直接 error）。
   项目自己用 `tests/docs_contract.rs` 把工具契约当对外契约看待，因此按项目标准，这次**更像 2.8.0**，
   至少需要在 CHANGELOG 顶部单列 "Contract changes"（§六）。

---

## 二、新机制逐条实测（本轮真实回执）

| # | 机制 | 实测命令 | 回执（节选） | 判定 |
| --- | --- | --- | --- | --- |
| 1 | 套件管道拒绝 | `cargo test --workspace 2>&1 \| tail -3` | `EXEC_SUITE_PIPE` + "aggregate `test result:` lines are lost and the suite usually gets rerun in full … or pass allow_suite_pipe=true"（seq174） | ✅ 文案可直接行动 |
| 2 | 非测试 cargo 放行 | `cargo --version \| head -1` | `cargo 1.102.0 …` 正常执行 | ✅ 未误伤 |
| 3 | 逃生参数 | `pytest --version 2>&1 \| head -2` + `allow_suite_pipe=true` | 通过预检，走到 `EXEC_UNAVAILABLE: pytest: program not found` | ✅ 逃生门有效 |
| 4 | 阶段失败透出 | `false \| echo masked-stage-probe` | preview 顶部：`warning: a pipeline stage failed while the final exit code was 0: false (exit 1)`；receipt `pipeline_stage_failures=[{"command":"false","exit_code":1}]`（exec_receipt seq178），`status=ok`、`exit_code=0` 不变 | ✅ 结构化 + 人读两边都有 |
| 5 | INVALID_ARGUMENT 指认字段 | `timeout_seconds=99999` | `timeout_seconds=99999 is outside the allowed range 1–1800.`（seq181） | ✅ 从 `RuntimeLimits` 渲染 |
| 6 | job 缓冲警示 | `echo buffered-probe \| tail -1`（background） | `JOB_STARTED` 附带 "The trailing `tail` buffers the whole stream … Drop the pipe for live progress" | ✅ 触发正确（但该形状随后撞上 P0-1） |
| 7 | 忽略目录防护 | `grep -r "seq" .sourceharness` | `EXEC_IGNORED_DIRECTORY: … Inspect a specific file or subdirectory, or pass allow_large_scan=true`（seq457） | ✅ 12-11 规划 P1-8 其实已落地 |
| 8 | eval 侧 exe staging（争用根治） | 150 题语料运行中执行 `touch src/session/mod.rs && cargo build --workspace --all-targets` | 构建 `Finished … in 2.93s`、`BUILD_EXIT=0`、日志 0 处 os error 32；同时评测 `150/150` 通过 | ✅ 12-11 的 os error 32 事故因果链被真正切断 |

补充：`pipeline_stage_failures` 仍只覆盖同步 `mini_shell` 后端，后台 job 与 Git Bash 回退不可见——
这与 README/CHANGELOG 的限定一致，不是缺陷，但**恰好与 P0-1 叠加**：后台 job 既看不到阶段失败，又可能被误报超时。

---

## 三、新发现（P0）

### P0-1 job 轮询把"早已成功"误判为超时（3 秒复现，影响默认 300s 场景）

证据链（同一会话，可回放）：

1. **受控复现**：`echo controlled-repro | cat`，`background=true, timeout_seconds=3`；
   等 6 秒后第一次 `job poll` → `EXEC_TIMEOUT: Command timed out. (exit null)`，
   但 preview 里明明有 `controlled-repro`（exec_receipt seq620 / job_finished seq621，`timed_out:true`）。
2. **同形状 A/B（自然发生，不是探针）**：b12 = `echo load1 | tail -1`、b13 = `echo load2 | tail -1`，
   同为 `timeout_seconds=30`、`read_only`，起跑只差 57 ms（seq573 15:09:48.623 / seq576 15:09:48.680）。
   b12 在 +10.4 s 被收走 → `status=ok, exit_code=0`（seq588）；b13 直到 **+347.4 s** 才第一次被 poll →
   `status=error, code=EXEC_TIMEOUT, exit_code=null`，而 preview 里躺着它 0 秒就该打印的 `load2`（seq772/773）。
   **同一条命令、同一个超时，差别只在"谁先来收尸"。**
3. **自然插入**：`echo buffered-probe | tail -1`（timeout 300）在 `job list` 之前无人轮询，
   干了 0 秒的活，却在 396 秒后被判定 `timed_out`（seq500/501）。
4. **同批旁证**：两个 `cargo tree` 后台 job 的 `job_finished` 比实际完成晚 **104 秒**；
   `tmp-eval-v28/t1.txt` 的 mtime 是 15:07:12.583，而 job 起始 15:07:12.177、`job_finished` 落在 15:08:56.786
   —— 命令 0.4 秒就写完了文件，收尸却拖到下一次 job 工具调用。
5. **`job_nudge` 把 bug 变成必经路径**：seq767（round 81）内核提示
   "Background jobs are still running: b13. Poll them with `job(action=\"poll\" …)` … Do not answer as if they finished"，
   而 b13 在此之前 340 秒就已经退出——提示文本由同一张未收尸的表算出，于是
   **内核主动要求模型去 poll 一个已完成的 job，而 poll 恰好把它改写成超时**（6 秒后 seq772 即发生）。

根因（`src/session/mod.rs:1092–1114`，`action="poll"` 与 `action="wait"` 共用这段循环）：

```rust
if entry.job.elapsed_ms() / 1000 >= entry.timeout_secs as u128 {
    finished = Some(entry.job.timeout_and_collect()?);   // ← 先判超时
} else {
    match entry.job.poll()? { ... }                      // ← 后看是否已结束
}
```

job 只在 `job` 工具（poll/wait）里被 `finalize_job`，进程早已退出这件事没有任何后台线程去发现；
等模型下次来时，`elapsed` 已经越界，于是走 `timeout_and_collect()`，把"已完成"改写成"超时"。
两处代码细节把"误判"钉死：`BackgroundJob::poll()` 就是 `try_wait()`（`runner.rs:398`），**本来会返回
`Some(code)`**；而 `timeout_and_collect()`（`runner.rs:415`）按构造丢码——`collect(None, true, false)`，
`exit_code` 恒为 `null`、`timed_out` 恒为 `true`。另外 `action="list"`（`mod.rs:1062–1067`）既不 `poll`
也不 `finalize`，只是把表里的 `elapsed_ms` 打印成 "Running jobs:"，所以**已完成的 job 会一直"仍在运行"**，
直到被 poll/kill——这也是 `job_nudge` 误报的来源。

影响：
- 默认 `exec` 超时 300s，而后台 job 的典型用法就是"起长构建 → 读代码/改文件 → 回来看"；
  只要回看时间 ≥ timeout，就会拿到 `status=error`，模型会**重跑已经成功的构建**（12-11 报告里 P0-3 想省的正是这种浪费）。
- `job list` 把已完成的 job 一直显示成 running，而且条目永不清理（它既不 `poll` 也不 `finalize`）。

修复（小、可回归）：
1. `Session::job` 与 `job list` 一律**先 `poll()`**，只有返回 `None` 且 `elapsed >= timeout` 才超时收尸——
   即把"超时"从**前置判据**降级为"仍在运行时的兜底"：

   ```rust
   match entry.job.poll()? {
       Some(outcome) => finished = Some(outcome),              // 已退出：保留真实 exit_code
       None if entry.job.elapsed_ms() / 1000 >= entry.timeout_secs as u128 =>
           finished = Some(entry.job.timeout_and_collect()?),   // 仅"确实还在跑"才判超时
       None => running = Some(/* JOB_RUNNING 分支，照旧 */),
   }
   ```

   `action="list"` 顺带对每个 entry 做一次 `poll()`：已结束的收进 `job_finished` 并移出表，`job_nudge`
   也改为只对 `poll()` 返回 `None` 的 job 提示，否则"催模型去 poll"等于"催模型触发误报"；
2. 回归测试：起 `true`/`echo` 后台 job，`timeout_seconds=1`，睡 2 秒后 poll → 必须 `status=ok` 且带 `exit_code`
   （禁止 `EXEC_TIMEOUT`）；
3. 可选：给 job 表加一个 100–200ms 的收尸线程或 `try_wait` 心跳，让 `job list` 不再是"事实来源"。

### P0-2 空 heredoc → 300 秒超时 + 4 MiB 噪声（12-11 事故重放）

- 事故原文：`s-20261211-043124` seq525，`python -B - <<'PY' > /dev/null 2>&1 || true` + 空体 +
  第二个 heredoc → `EXEC_TIMEOUT` 300.1s，整条命令的后半段从未执行。
- 本轮复现（5 次，均为 `EXEC_TIMEOUT`）：空体 + 重定向（seq283）、空体 + 第二个 heredoc（seq288）、
  空体 + 后续命令（seq317）、`sh` 脚本里同样写法（seq334）、`python -B - < /dev/null`（seq361）。
- 探针为省时间把超时压到 5–20 s（依次 10 / 10 / 5 / 20 / 10 s），回执 `elapsed` 依次
  10.15 / 10.17 / 5.20 / 20.17 / 10.21 s ——**每一次都精确撞在 cap 上**：它不"慢"，而是"无界"
  （给多少秒就烧多少秒），所以 12-11 的 300 s 只是同一个循环撞上了更大的 cap。
- **第 6 次是现场事故，不是探针**：写这份报告时我把 `python - <<'PY' … || python -c "…"` 的终止行 `PY` 漏了
  （seq1014），bash 只回一句 `warning: here-document at line 38 delimited by end-of-file (wanted \`PY')`，
  随后静默烧满 **300.128 s** 才 `EXEC_TIMEOUT`，回执总共 105 字节。**一个漏行就能重放 12-11 的 300 s 事故**——
  这正是“预检把 300 s 变成 1 s”的价值：`<<'X'` 在命令里找不到终止行是纯静态可判定的，
  和“体为空”（同样静态）一起构成本条 P0 的最小预检面。
- 根因**不在 mini_shell**：Windows 的 NUL 设备被 Python 3.14 判成 tty
  （实测 `python -c "print(sys.stdin.isatty())" < /dev/null` → `True`），空脚本让 `python -` 进入
  `_pyrepl`，控制台句柄不可用 → 无限 traceback 刷屏（4 MiB 上限打满）直到超时。真 shell 里同样复现。
- 内核能做的三件事（按性价比排序）：
  1. **空 heredoc 预检**：`<<'X'` 紧接终止行 `X`（体为空）时直接报
     `EXEC_EMPTY_HEREDOC`，文案指向 `stdin` 参数（`command="python -", stdin="…"`）；
  2. **输出风暴熔断**：同一行/同一 traceback 重复 N 次（如 200）即终止进程、回执标注
     `EXEC_OUTPUT_STORM`，避免 300s 空等；
  3. 超时回执附"最后 1 秒输出行数/字节数"，让"卡住"和"刷屏"可区分。

---

## 四、精度缺口（P1/P2，均有实测）

| # | 问题 | 证据 | 建议 |
| --- | --- | --- | --- |
| P1-3 | 套件预检可被一层 shell 绕过 | `sh -c "cargo test --workspace 2>&1 \| tail -2"` → 正常执行（走真实 shell，**丢蒸馏也丢阶段报告**） | `sh/bash/zsh/dash -c`、`cmd /c` 单层解包后复用同一判定；错误文案里写明"包一层 shell 不是逃生门" |
| P1-4 | `pytest --version \| head` 被误伤（seq190） | 该形状没有 `test result:` 聚合行、没有重跑成本 | `--version/-V/--help/--collect-only/--co` 直接放行；`cargo test --no-run` 同理可议 |
| P1-5 | `head` 消费的掩盖被当 broken-pipe 过滤 | `false \| head -1` → exit 0、无警示；`masked_stage_failures` 对 head 消费者跨平台放行，而 Windows 无 SIGPIPE | 仅当生产者被信号/141 结束时过滤；或"生产者属于套件族"时不过滤；Windows 上至少降级为提示 |
| P1-6 | read-first 引导无效 | 终版统计 `exec` **140** : `read` **19**（7.4:1），其中 42 条以 `cat/head/tail/sed -n/grep` 开头（`read` 可直接覆盖，占 exec 30%），另 17 条为 `ls/wc/find/git log\|diff`（`read` 不覆盖）；12-11 两次为 32:9 → 37:14；`compact.rs` 里 `exec` 定义仍排在 `read` **前面** | ① 把 `read` 提到 `definitions` 第一位；② 对纯读形态 exec 回执追加一行 "read(...) 更快且免快照"；③ A/B 看 exec:read 是否降到 4:1 以下 |
| P2-7 | 文档契约没锁住新行为 | `tests/docs_contract.rs` 只校验限额/版本/路径；`EXEC_SUITE_PIPE`、`allow_suite_pipe`、`pipeline_stage_failures`、`docs/journal-schema.md` 章节无人守 | 把上述四项纳入 docs_contract（schema 文件存在性 + 关键字段名 + 错误码） |
| P2-8 | `/tmp` 跨后端语义仍分裂 | `printf 'hi\n' > /tmp/shprobe.txt` 成功；`python -c "open('/tmp/shprobe.txt')"` → `FileNotFoundError`（seq461） | 原生程序参数做同样的映射，或在描述里写明"/tmp 仅用于重定向，勿作程序参数" |
| P2-9 | 证据落后 HEAD | `docs/evidence/v2.7.3-regression-2026-12-11` 记录的是 `22d707b`；HEAD 的套件预检收窄（`cbba032`）没有对应证据 | 本轮已补（见 §五），建议把"证据必须指向 HEAD 或其祖先中最后一条改行为的提交"写进发布清单 |
| P2-10 | 大文件未拆 | `manage.rs` 1777、`serve.rs` 1654、`exec.rs` 1602 行 | 延续 handoff/mini_shell 的拆法 |
| P2-11 | PATH 上的旧二进制 | `~/.cargo/bin/source_harness.exe`（12-04 构建）`--version` 直接 `exit 1: Unknown subcommand`，README 的 CLI 契约在本机 PATH 上不成立 | 发布脚本里加 `--version` 冒烟；本机重装一次即可 |

---

## 五、HEAD 上的复跑证据（补 P2-9）

| 门禁 | 结果 | 原始日志 |
| --- | --- | --- |
| `cargo clippy --workspace --all-targets -- -D warnings` | `CLIPPY_EXIT=0` | `tmp-eval-v28/gates.log` |
| `cargo test --workspace --all-targets` | **272 passed / 0 failed / 3 ignored**（200+3+3+3+3+3+28+1+28） | 同上 |
| `scripts/eval_tool_event_tree.py`（1000 题，workers 4） | **1000/1000** | `tmp-eval-v28/corpus.log` |
| 并发重建 + 150 题语料 | 构建 exit 0、`150/150`、0 处 os error 32 | `tmp-eval-v28/{conc,relink}.log` |
| `scripts/check_repo_invariants.py` | ok（`INVARIANTS_EXIT=0`） | `tmp-eval-v28/corpus.log` |
| `scripts -m unittest discover` | `Ran 38 tests … OK (skipped=6)` | 同上 |
| live 策展集（22 题，gateway `deepseek-v4.1-flash-1017`） | **22/22** | `tmp-eval-v28/live.log` |
| live 语料切片（100 题，edit_value 族） | **100/100** | `tmp-eval-v28/live100.log` |

> 口径说明：live 100/100 只覆盖 `edit_value` 单族（`--limit` 取前 100 条），不等于 1000 题 live 回归；
> 1000 题 live 需要 2–4 小时，本轮未跑。

---

## 六、"算大版本吗"——版本语义判断

| 视角 | 判断 |
| --- | --- |
| crate/二进制 API | 无破坏性变更（bin + tui，无库导出契约） |
| **模型可见契约** | **breaking**：同一 `command` 字符串从"执行"变成"拒绝（status=error）"；新增回执字段 `pipeline_stage_failures`；新增 `allow_suite_pipe` 参数 |
| 外部编排/脚本 | `orchestrate` 计划、MCP 客户端、CI 脚本里若存在 `cargo test \| tail`，升级后立刻报错 |
| 项目自身标准 | `tests/docs_contract.rs` 的存在说明项目把工具契约当对外契约 → 这次达到 minor（2.8.0）的语义门槛 |

建议（二选一，均可接受）：
- **升 2.8.0**，CHANGELOG 顶部加一节 `Contract changes`：列出"拒绝的形状 / 逃生参数 / 新增回执字段 / 适用后端"；
- 或保留 2.7.3，但 README 的 exec 段落补一句"此版本起同类命令会被拒绝（此前是静默截断）"，并把上述三项纳入 docs_contract。

无论选哪种，**release note 必须显式点名 breaking**——现在它被写在 `### Added` 里，读者会当成纯增量。

---

## 七、建议的 v2.8 优先级

| 优先级 | 改动 | 落点 | 验收 |
| --- | --- | --- | --- |
| P0-1 | job 先 `poll()` 再判超时；`list`/`nudge` 同步修 | `src/session/mod.rs::Session::job` | 受控回归：`timeout=1s`、睡 2s 后 poll → ok + exit_code；b13 形态（30s 超时、+347s 才 poll）→ `status=ok, exit_code=0`；b2/b14 形态不再出现 |
| P0-2 | 空 heredoc 预检 + 输出风暴熔断 | `mini_shell/parser.rs`、`exec.rs` | 空体 heredoc 1 秒内报 `EXEC_EMPTY_HEREDOC`；12-11 seq525 形态重放不再 300s |
| P1-3 | `sh -c` 单层解包后复用套件判定 | `exec.rs::suite_pipe_truncation` | 本轮 `sh -c "cargo test \| tail"` 形态被拒或至少警示 |
| P1-4 | 套件工具 `--version/--help/--collect-only` 放行 | `exec.rs::is_suite_segment` | `pytest --version \| head` 不再报 `EXEC_SUITE_PIPE` |
| P1-5 | head 消费的掩盖不再一律过滤 | `mini_shell/eval.rs::masked_stage_failures` | `false \| head -1` 在 Windows 给出提示；`cargo test \| head` 不再静默 |
| P1-6 | `read` 提到定义第一位 + 纯读 exec 回执提示 | `compact.rs`、`exec.rs::finish` | 自然会话 exec:read 从 50:1 降到 10:1 以下；A/B 各 100 题 |
| P2-7 | docs_contract 锁新契约 | `tests/docs_contract.rs` | 删掉 README 里任一关键短语即测试失败 |
| P2-8 | `/tmp` 参数映射或描述澄清 | `mini_shell/parser.rs`、`compact.rs` | 本轮 `python open('/tmp/…')` 形态可用或给出明确警告 |

---

## 八、边界与未验证

- **P0-1 的修复未实现**，本稿只给根因、代码形状与回归口径；本轮未改源码。
- live 证据（22/22、100/100）跑在 `deepseek-v4.1-flash-1017` + 本地 gateway 上，**与 v2.4 的 996/1000 基线模型不同**，
  只能作为"本版无回归"的信号，不能直接对比历史通过率。
- `guard` 的进展豁免、job 争用的 `target/` 双向提示只有单测与源码核对，未做真实 A/B。
- 空 heredoc 的根因在 Python 3.14 + Windows NUL stdin，未在 Linux/macOS 复现；若上游修了 `_pyrepl`，
  该 P0 的**触发概率**会下降，但"空 heredoc 该被预检"仍然成立。
- 本轮共 9 次 `EXEC_TIMEOUT`，构成：6 次空/缺终止行 heredoc（283/288/317/334/361 探针，
  上限压到 5–20 s；1014 为 300 s 现场事故）、
  3 次 P0-1（620 = 受控 `timeout 3s` + 睡 6s；500 = b2 在 +396 s 被判超时；772 = b13 在 +347 s 被判超时，
  与 b12 构成同形状 A/B）。**P0-1 在非受控条件下也已出现**，不只是探针产物；触发条件是"回看间隔 ≥ 超时"，
  自然会话里是否常见取决于模型节奏——12-11 已出现 104 s 的收尸延迟，只是没越过 300 s 阈值。
  评估会话本身也会制造噪声，量比需按自然会话复核。
- **本会话自评（183 次调用，按 `reports/tool-calls-2026-12-11-v2.7.3/all.jsonl`）**：3 次是我的锅而非内核问题——
  seq163 把 `job(action="poll")` 当 shell 命令塞给 `exec`、seq1014 漏写 heredoc 终止行（300 s）、
  seq1028 用 `read(path="r1023")` 而不是 `result_ref`；6 次重复读同一份报告且文件未变
  （786/790/799/803/880/964），属“验证表演”；10 条分析命令反复 `cd .sourceharness/… && python -c`
  重解析同一份 `events.jsonl`——这 10 条也把 exec 数推高，**污染了 §四 P1-6 的分子**；
  另有 1 次口径不一致：打印的表取自 seq≤1000 的旧快照，而导出文件已是 183 条。

---

## 附录：证据索引

- 本轮会话（含全部回执与 seq）：`.sourceharness/sessions/s-20261211-065943/events.jsonl`
  - seq174 / seq190：`EXEC_SUITE_PIPE`；seq181：`INVALID_ARGUMENT`；seq178：`pipeline_stage_failures` 回执；
  - seq283/288/317/334/361（`exec_receipt`）：空 heredoc 超时复现（上限压到 5–20 s，均撞 cap）；
    seq1014：终止行整个缺失的 heredoc（`|| python -c` 形式）→ 300.128 s，**非探针**；
  - seq573/576（b12/b13 `job_started`）、588（b12 正常收尾）、767（`job_nudge` 误报 running）、
    772/773（b13 被改写为超时）：**P0-1 的同形状 A/B**；seq500/501：b2；seq620/621：受控复现；
  - seq457：`EXEC_IGNORED_DIRECTORY`；seq461：`/tmp` 分裂。
- 12-11 两次 trace：`s-20261211-034036`（v2.7.2 自评）、`s-20261211-043124`（v2.7.3 开发会话，seq525 = 300s 超时）。
- 门禁与语料原始日志：`tmp-eval-v28/{gates,corpus,live,live100,conc,relink}.log`、`tmp-eval-v28/*/results.json`
  （`tmp-*/` 已 gitignore，按仓库卫生规则不入库）。
- 源码对照：`src/session/mod.rs:1092–1114`（poll/wait 共用的超时前置分支）、`mod.rs:1062–1067`（`list` 不 poll）、
  `src/session/runner.rs:398`（`poll` = `try_wait`）/`:415`（`timeout_and_collect` 丢 exit_code）、
  `src/session/exec.rs`（`is_suite_segment` / `suite_pipe_truncation` / `PreparedBackground::start_hints` / `finish`）、
  `src/session/mini_shell/eval.rs`（`masked_stage_failures`）、`src/session/guard.rs`（`compact_signal`）、
  `src/session/compact.rs`（工具定义顺序、`JOB_WAIT_MAX_SECONDS`）。

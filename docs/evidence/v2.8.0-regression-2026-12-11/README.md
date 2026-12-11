# v2.8.0 回归证据（2026-12-11）

## 结论

- 三项 P0 根因修复 + 三项 P1 收口落地。干净 worktree 上：clippy `-D warnings`
  无输出、`cargo test --workspace --all-targets` **282 passed / 3 ignored /
  0 failed**、仓库不变量 ok、Python 单测 38（6 skipped）。
- Windows 空 stdin 的 300 s 级挂起在本机复现并消除：修复前三种形状全部撞上
  12 s 探针上限（`timeout` exit 124），修复后 0.31–0.39 s 正常返回。
- **一处与规划不同的实测结论**：未闭合 heredoc 本身不会挂起。Git Bash 只警告
  一次（`here-document ... delimited by end-of-file`）后照常执行，0.23 s 结束；
  300 s 烧时全部来自 `NUL` 被当成终端（`isatty(0)=True` → Python 3.14
  `_pyrepl` 循环）。heredoc 预检因此按"脚本其余部分会被吞进正文"的口径正确性
  上线，不作为超时根因。

## 口径

- 机器：Windows 11；Git Bash `C:\Program Files\Git\bin\bash.exe`；Python 3.14.5
  （uv 管理的 CPython）；探针用 bash 自带 `timeout` 封顶 12 s。
- 提交：tag `v2.8.0` 指向的 release 提交（版本 2.8.0）；回归在该提交的干净
  worktree 上执行，没有夹带工作树里其他人的 TUI 改动。
- 探针脚本与原始输出：本地 `tmp-v28-probe/`（`tmp-*/` 已被 .gitignore 覆盖；
  按仓库卫生规则不入库）。

## 修复前后测量

| 形状 | 修复前 | 修复后 |
| --- | --- | --- |
| `python -B -`（无 stdin） | 撞 12 s 上限（exit 124）；`isatty(0)=True`，`_pyrepl` 反复抛 `WinError 123` | 0.31 s，exit 0 |
| `python -B - < /dev/null` | 撞 12 s 上限 | 0.35 s，exit 0 |
| `python -B - <<'PY'\nPY`（空 heredoc） | 撞 12 s 上限 | 0.39 s，exit 0 |
| `python -B - <<'PY'\nprint(1)`（未闭合） | 0.23 s，exit 0 + bash 警告，正文被吞 | spawn 前 `INVALID_ARGUMENT` |
| `python -B -c '...sys.stdin.isatty()'` | `isatty: True` | 内核路径 `False` |

"修复后"一列用与内核相同的两层（磁盘空文件 stdin + `PYTHON_BASIC_REPL=1`）
测得；内核路径本身由下面两条测试覆盖，不依赖手工脚本。

## 两层修复各自覆盖的形状

| 形状 | 磁盘空文件 stdin（`runner::empty_stdin`） | 追加 `PYTHON_BASIC_REPL=1` |
| --- | --- | --- |
| `python -`（无 stdin）、mini_shell 的 `< /dev/null` | 修复 | 已不需要 |
| 空 heredoc（Git Bash 自己造 `/dev/null`） | **不修复**，仍撞上限 | 修复，0.38 s |

结论：两层都要留。Git Bash 为空 heredoc 打开的 `/dev/null` 不经过父进程句柄，
只有环境变量兜底能到；反过来 `PYTHON_BASIC_REPL` 只解决"进了 REPL 之后怎么退"，
把 stdin 真正修成非终端才能让 `python -` 读到 EOF 而不是先打印 REPL banner。

## 本轮改动与验证对应

| 改动（落点） | 验证 |
| --- | --- |
| 先收尸再判超时（`src/session/mod.rs`） | `a_job_that_finished_before_its_timeout_is_not_reported_as_timed_out`：sleep 1.5 s 后 poll 仍是 `status=ok` / `exit_code=0` / `timed_out=false` |
| `list` 显示未收尸（同上） | `list_reports_a_finished_job_as_uncollected_and_the_first_poll_still_pays_out`：`finished, uncollected` + 首个 poll 回完整回执，第二次才是 `JOB_ALREADY_FINISHED` |
| kill 不改写退出码（同上） | `kill_after_a_normal_exit_keeps_the_real_exit_code`：已退出 job 被 kill 仍 `exit_code=0`、无 `code` |
| nudge / 争用提示（同上） | `job_nudge_separates_running_jobs_from_finished_ones`、`job_state_lists_classifies_unread_jobs_by_real_process_state` |
| `empty_stdin` + `PYTHON_BASIC_REPL`（`src/session/runner.rs`、`src/session/mini_shell/eval.rs`） | `windows_children_see_an_empty_stdin_instead_of_the_nul_terminal`（`isatty=False`、`python -` 读 EOF 退出）、`empty_stdin_shapes_finish_instead_of_blocking_python`（三种形状端到端） |
| heredoc 预检三入口合并（`src/session/exec.rs`） | `unterminated_heredoc_detection_is_narrow`（20 形态）、`every_exec_entry_point_rejects_an_unterminated_heredoc_before_spawn`（run / parallel / background） |
| pytest 版本探针放行（同上） | `suite_pipe_truncation_detection_is_narrow` 新增 4 条反向 + 既有 `pytest -q | head.exe` 正例 |
| `read(path="rNNN")` 引导（`src/session/compact.rs`） | `a_missing_receipt_shaped_path_points_at_result_ref`：receipt 形状指向 `result_ref`，普通缺失路径仍提示 `write` |
| `read` 前置（同上） | 工具名集合与 schema 不变；`definitions_include_line_count_and_glob_on_read` 等既有断言全绿 |

## 门禁

在 `git worktree add ../SourceHarness-v280-verify d8c4887` 的干净树上执行：

- `cargo clippy --workspace --all-targets -- -D warnings`：无警告。
- `cargo test --workspace --all-targets`：282 passed / 3 ignored / 0 failed
  （source_harness 210 lib + 44 integration，TUI 28）。
- `python -B scripts/check_repo_invariants.py`：ok。
- `python -B -m unittest discover -s scripts -p "test_*.py"`：38 tests，OK（6 skipped）。

说明：主工作树的 `tui/src/**` 同时被另一个进程编辑（`AppState::scrollbar_drag`
尚未定义，`--workspace` 无法编译），因此全工作区门禁改在 release 提交的干净
worktree 上执行；那些 TUI 改动不属于本版，也未进入任何提交。

## 未完成项

- **live 1000 题语料与套件管道 A/B**：需要网关凭据，本轮未跑。

## 推送后补记

- `origin/main` 与 tag `v2.8.0` 已推送。推送后 CI 在 ubuntu/macos 的
  `cargo build` 上暴露了一个**与本次行为修复无关**的既有门禁问题：
  `WaitOutcome::Finished::stage_codes` 只有 Windows 的 mini_shell 后端读取，
  在 `RUSTFLAGS=-D warnings` 下等于 unix 上的 dead_code（`cbba032` 起就红）。
  已补 `#[cfg_attr(not(windows), allow(dead_code))]` 并随实现说明归档。

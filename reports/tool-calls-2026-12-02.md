# Tool-call export — SourceHarness evaluation session (run 1)

Export of every tool invocation made during the evaluation run
(`run 1`, 2026-12-02, workspace root `C:\Users\servi\Documents\GitHub\SourceHarness`).

- **42 calls total**: 35 `exec`, 7 `read`; **1 failed call** (`seq 40`, `exit=2`).
- Machine-readable copy: [`tool-calls-2026-12-02.jsonl`](tool-calls-2026-12-02.jsonl).

## Provenance and how this was produced

- `tool` and the arguments are the run's own invocations, recorded verbatim (exec command
  strings are reproduced exactly; multi-line commands here are shown on one line).
- `event` / `result_ref` columns were cross-checked against this session's own timeline
  (`read(history=true)`, line 253): the timeline reports **35 `exec` events**, of which
  exactly **one** has `exit=2` at `event 242 / result_ref="r241"`. That is the single
  failed `grep` in this export, so the exec↔ref alignment below is order-verified and
  not inferred.
- `.sourceharness/` (the on-disk journal with raw argv) was deliberately **not** read;
  the run's tool-call constraint forbids inspecting it. If you need byte-exact argv from
  the journal instead of the invocation record, export it from the harness side:

  ```
  source_harness history --root <dir> --session <name> --event <seq>
  ```

## Summary

| tool | calls | ok | failed |
| --- | ---: | ---: | ---: |
| `exec` (shell) | 35 | 34 | 1 |
| `read` (inspect) | 7 | 7 | 0 |

Purpose breakdown of the 35 `exec` calls:

| purpose | count | seq |
| --- | ---: | --- |
| build / test / lint / fmt gates | 7 | 8, 11, 17, 26, 33, 34, 21 |
| source inspection (`sed`/`wc`/`head`) | 9 | 9, 16, 19, 20, 23, 24, 32, 36, 6 |
| contract & schema greps | 7 | 22, 25, 27, 37, 38, 39, 41 |
| repo / git / hygiene inventory | 6 | 3, 4, 7, 10, 18, 31 |
| docs & evidence checks | 4 | 13, 29, 30, 35 |
| misc probes | 2 | 28, 40 (failed) |

## Call log

| seq | event | tool | arguments (abridged) | outcome | result_ref |
| ---: | ---: | --- | --- | --- | --- |
| 1 | 1 | read | `path="."` | 3,269-file recursive listing | — |
| 2 | 10–12 | read | `paths=[README.md, AGENTS.md, Cargo.toml]` | 3 files, 6,425/900/842 B | r10, r11, r12 |
| 3 | 17 | exec | `ls` + `ls src` | exit 0 | r16 |
| 4 | 24 | exec | `find … \| xargs wc -l \| sort -n \| tail -60` | exit 0, per-file LOC | r23 |
| 5 | — | read | `README.md` from `start_line=14` | lines 14–72 | — |
| 6 | 33 | exec | `cat src/**/*.rs \| wc -l`, `du -sh …` | exit 0, `src/` 13,732 lines | r32 |
| 7 | 38 | exec | `.gitignore`, `git log -15`, `git status --short` | exit 0, 4 dirty files | r37 |
| 8 | 45 | exec | `cargo test --all-targets \| tail -40` | exit 0, all suites green | r44 |
| 9 | 52 | exec | `main.rs` head + `unsafe`/`unwrap`/`TODO` greps | exit 0, 0 `unwrap()` | r51 |
| 10 | 57 | exec | `ls dist downloads generated reports scripts` | exit 0 | r56 |
| 11 | 64 | exec | `cargo clippy --all-targets -- -D warnings` | exit 0, no warnings | r63 |
| 12 | 67 | read | `reports/FINDINGS.md` | lines 1–98 | r67 |
| 13 | 76 | exec | `grep -c "" reports/README.md`, `head -60` | exit 0 | r75 |
| 14 | — | read | `reports/FINDINGS.md` from `start_line=96` | lines 96–172 | — |
| 15 | 81 | read | `src/session/mod.rs` `end_line=120` | lines 1–120 | r81 |
| 16 | 86 | exec | `sed -n 1,80p mini_shell.rs`, `1,60p journal.rs` | exit 0 | r85 |
| 17 | 93 | exec | `cargo test` ×2, `grep "^test result"` / `grep -c` | 111 passed, 3 ignored | r92 |
| 18 | 98 | exec | `git count-objects -vH`, `du .git`, `git ls-files` | 49 MB pack, 263 files | r97 |
| 19 | 105 | exec | `ls -la docs`, `architecture.html` head, `Cargo.toml`s | exit 0 | r104 |
| 20 | 110 | exec | `guard.rs` 1–60, `tools.rs` 1–50 | exit 0 | r109 |
| 21 | 117 | exec | `python -m pytest scripts -q` | exit 0 (no pytest installed) | r116 |
| 22 | 122 | exec | `additionalProperties` grep, tray structs, `ls src/session` | exit 0 | r121 |
| 23 | 129 | exec | `sed -n 560,720p src/session/runner.rs` | exit 0 | r128 |
| 24 | 136 | exec | `wc -l workspace/mod.rs …`, `sed 1,80p` | exit 0 | r135 |
| 25 | 141 | exec | `canonicalize`/`starts_with` containment greps | exit 0 | r140 |
| 26 | 148 | exec | `cargo build -q`, run built binary (usage) | exit 0 | r147 |
| 27 | 153 | exec | `grep -n "workspace_relative\|contained\|…" tools.rs` | exit 0 | r152 |
| 28 | 160 | exec | `serve` subcommand greps in `main.rs` / `serve.rs` | exit 0 (no match) | r159 |
| 29 | 167 | exec | `grep -n "serve" src/main.rs` | exit 0, **help text drift found** | r166 |
| 30 | 174 | exec | evidence README head, `json.load` on results, `ls live-1000` | exit 0 | r173 |
| 31 | 179 | exec | `ls tmp-live tmp-discard-*`, `tail audit.log`, `ls -la` | exit 0 | r178 |
| 32 | 186 | exec | journal `revision`/`manifest` greps, `ignore.rs` 1–60 | exit 0 | r185 |
| 33 | 193 | exec | `ls -a`, `ls .github`, rustfmt/clippy grep, `cargo fmt --check` | exit 0, **no CI** | r192 |
| 34 | 200 | exec | `cargo fmt --check \| grep -c "^Diff in"` | exit 0, **839 hunks** | r199 |
| 35 | 207 | exec | `cfg(windows)` / `cfg(unix)` inventory | exit 0, ~26 sites | r206 |
| 36 | 214 | exec | `sed -n 40,75p src/session/compact.rs` | exit 0 | r213 |
| 37 | 221 | exec | `definition(` grep in `tools.rs`, `compact::definitions` | exit 0 | r220 |
| 38 | 228 | exec | `definition` grep across `src` | exit 0 (empty) | r227 |
| 39 | 235 | exec | `definition` in `compact.rs`, `use super::tools`, `mod.rs:208` | exit 0 | r234 |
| 40 | 242 | exec | `grep -rn "#\[ignore" …` | **exit 2** — `Unmatched [ or [^` | r241 |
| 41 | 249 | exec | `grep -rn "ignore = " …` (retry, escaped pattern) | exit 0, 3 fixtures | r248 |
| 42 | 253 | read | `history=true` (causal timeline) | 42 events listed | — |

## The one failed call

`seq 40` was my own quoting mistake, not a workspace fault: the POSIX bracket expression
`#\[ignore` in a double-quoted shell string never reached `grep` intact, so `grep`
aborted with `exit 2` and `Unmatched [, [^, [:, [., or [=`. `seq 41` retried it as
`"ignore = "`, which is what the three `#[ignore = "..."]` fixtures actually match.
No file was modified by either call (`workspace_changed=false`).

## Workspace effect

All 42 calls are read-only or informational except `cargo build`/`cargo test`/`clippy`/
`fmt --check`, which write only into `target/` (git-ignored). No source file was edited
during the evaluation run, so `rollback` has nothing to revert.

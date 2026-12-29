# Changelog

## v4.0.5 — 2026-12-29

### Changed

- **Edit fallback and argument compatibility**:
  - `edit` now tries the live anchor before rejecting a stale `observed_revision`:
    when every `old_text` matches the current file exactly once and the changes do
    not overlap, the edit is applied instead of returning `REVISION_CONFLICT`.
    Whole-file `write` keeps the strict revision guard.
  - Atomic multi-file `edit` preflight collects every failing file and returns it
    through `failed_files` in one response, still applying all-or-nothing.
  - Empty placeholder fields (`files: []`, `path: ""`, `changes: []`) are treated as
    absent; a non-empty `path` without `changes` gets a targeted error.
  - Removed the dead `exec_receipt.changed` / `workspace_revision` branch from
    `observed_revision()`.
- **Pi-style handoff tail**: compaction keeps up to 96 KiB of recent complete turn
  groups verbatim after the deterministic seed, preserving paired
  `function_call` / `function_call_output` items and dropping orphaned outputs.
- **Removed `progress_nudge`**: the read-only streak reminders and their tests are
  gone; historical `progress_nudge` journal events still replay for old sessions.
  `guard.rs` now only detects truly repeated identical failures
  (`REPEATED_FAILURE`); `loop_guard_threshold = 0` still disables it.
- **Larger output and read budgets**: `MAX_RESPONSE_BYTES` is 256 KiB; MCP/skill
  folding uses the same 256 KiB budget; `read` pages are 64 KiB / 60 KiB with an
  outline / 192 KiB for explicit ranges; exec previews are 32 KiB success and
  64 KiB failure. Inline images are capped at 10 MiB per image and 20 MiB per call.
- **Path and repository gates relaxed**: `.git` and `.sourceharness` stay
  write-protected but are readable; `.env`, `.env.local`, and `target` are no longer
  reserved; relative `..` paths and external directory reads resolve normally
  (relative symlink escapes remain blocked); read dedup only applies to unranged
  whole-file reads; the 100 KiB tracked-source size check was removed.

## v4.0.2 — 2026-12-24

### Changed

- **Remove remaining exec & path friction gates**:
  - **Auto-strip suite `head`/`tail` pipes instead of rejecting (`EXEC_SUITE_PIPE` removed)**:
    `cargo test`/`nextest`, `pytest`, and `unittest` pipelines ending in `head`/`tail`
    (including behind `grep`) now automatically strip the truncating pipe suffix while
    preserving surrounding `&&`/`||`/`;` commands, prepending an `[auto-stripped '...']`
    notice to the preview and recording `rewritten_suite_pipe` in the receipt.
  - **Allow external absolute paths in `edit`, `write`, and `read(pattern=...)`**:
    `edit` and `write` now accept absolute paths outside `ctx.root()` (creating missing
    parent directories as needed) and share canonical path labels with `read` so
    `observed_revision` and `REVISION_CONFLICT` work seamlessly across repositories.
    `read(path="/abs/dir", pattern="...")` now searches external absolute directories
    using that directory's `.gitignore`. Relative `..` escapes and reserved paths
    (`.git`, `.sourceharness`, `.env`) remain blocked.
  - **Remove `EXEC_IGNORED_DIRECTORY`, `EXEC_BROAD_SCAN`, and `exec.allow_large_scan`**:
    Deleted `src/session/exec_guard.rs` and `src/session/exec_guard_tests.rs`; `exec`
    no longer rejects recursive directory scans or broad `find` commands.
  - **Accept JSON-encoded `edit.files` strings**: `edit` now parses stringified JSON
    arrays in `files` instead of failing with `INVALID_ARGUMENT`.

## v4.0.1 — 2026-12-23

### Fixed

- **Handoff continuity after v4.0.0 snapshot & `validate` removal**:
  - Automatically runs `git -C <root> status --porcelain=v1 -z --branch --untracked-files=normal`
    with `GIT_OPTIONAL_LOCKS=0` and a 5-second safety timeout only at handoff time
    (zero startup or per-turn cost; silently skipped outside git repositories).
    Uncommitted paths outside `edit`/`write` are rendered in a dedicated
    `# Uncommitted Git Changes (outside edit/write)` section without polluting the
    4-file `# Working Set` preload budget; rename/copy double-NUL records and
    subdirectory prefixes are handled cleanly.
  - Restored `# Check Status` and `# Working Set` failed-check preloading from
    verification `exec_receipt` events (`cargo`, `pytest`, `node`, `go test`,
    `unittest`, `ctest`, `make test`). Intermediate read-only commands such as
    `rg` or `git diff` no longer clear an unresolved verification failure, and
    `preview` is preferred over the generic `Command failed.` reason.
  - Replaced the blank `revision: ` line in handoff seeds with `git: <branch>`
    when inside a git repository, and omitted `# Check Status` when no
    verification commands have run.
  - Hardened semantic handoff summaries: sharpened `HANDOFF_NOTE_PROMPT` to
    require concrete file paths, symbols, error causes, and up to 4 plain
    `next_reads` paths; made `parse_semantic_note` permissive to `null`,
    string/array scalars, and `next_steps` aliases so minor formatting drift no
    longer degrades the whole note; stripped `:start-end` suffixes from
    `next_reads` before preloading `# Working Set`.
  - Preserved multi-turn `Start::Prompt` user messages and `steer` events
    chronologically in `# User Corrections` (with per-entry byte caps) and
    fixed overflow truncation to keep the newest turns instead of the oldest.

## v4.0.0 — 2026-12-23

### Removed (Breaking)

- **Workspace snapshots & `validate` tool**: removed `src/session/validation.rs`,
  `src/session/validation_input_tests.rs`, `save_workspace*`, `workspace_version`,
  `snapshots_disabled`, `checkpoint_notice`, `Commands` / `--checks`, and the `fork`
  subcommand. Sessions no longer walk or snapshot the workspace tree on open,
  per-turn, or around `exec`.
- **`rollback` tool & timeline rollback**: removed `src/session/rollback.rs`,
  `src/session/rollback_notice_tests.rs`, `LoopSignal::Rollback`, and TUI
  timeline rollback preview/execution (`Ctrl+T` rollback).
- **Session branching (`branch`)**: removed `src/session/branch.rs`, CLI `branch`,
  `LoopSignal::Branch`, `branch.json` / `BranchInfo` / `BranchSummary`, and TUI
  branch tree / branch creation controls.
- **Multi-worker `orchestrate` & `merge`**: removed `src/session/orchestrate.rs`,
  `src/session/merge.rs`, `tests/orchestrate_flow.rs`, CLI `orchestrate`, and
  `worker` (`spawn`/`rebase`/`merge`) subcommands.
- **Exec change detection**: without workspace snapshots `exec_receipt.changed`
  is always empty and `exec` never reports `workspace_changed` / `Workspace
  changed: ...`; timeline nodes use `exec_ok` even when the command writes files.
  The deterministic corpus shrank from 1000 to 900 tasks (validate/rollback
  groups and `checks` fields removed).

### Preserved

- Core 5-tool model surface (`read` with `paths=["path:start-end"]`, `edit` with
  single-file hash `revision()` & `REVISION_CONFLICT`, `write`, `exec`, `job`)
  plus conditional `skill`.
- Per-session `session.lock`, run-scoped `.sourceharness/workspace.lock`,
  `session.db` logging, `result_ref` folding, and `handoff` conversation
  compression (deriving touched files from `edit_receipt`/`changeset_receipt`).

## v3.1.3 — 2026-12-23

### Added

- `read(paths=[...])` entries now accept an optional `:start-end` line-range
  suffix, e.g. `paths=["src/decoder.rs:590-740", "src/history.rs:425-530"]`.
  One flat batch call can read heterogeneous line ranges from multiple files
  with no nested objects or extra parameters; a per-path suffix overrides the
  batch's shared `start_line`/`end_line`, while line numbers, revisions,
  dedup observations, and `force` keep working per file.

### Tests

- Added regression coverage for per-path line ranges, suffix override of
  shared bounds, Windows drive paths, malformed range suffixes, out-of-range
  `INVALID_RANGE` results, and stripped error paths.

## v3.1.2 — 2026-12-21

### Changed

- Trimmed the model-facing tool surface while keeping permissive inputs and
  `additionalProperties: true`: removed `exec.argv` from the schema and
  description only (the backend still accepts direct argv and the CI corpus
  keeps its 219 `argv` tasks), and removed `allow_suite_pipe`, `read.glob`,
  `read.line_count`, and `edit.files[].content` end-to-end from the schema,
  backend, tests, docs, and deterministic corpus. `edit.files[]` now requires
  a `changes` array.
- Session instructions no longer ask for the ineffective `prefer stdin over
  heredocs` and `avoid cat/sed substitutes for read` rules; directory-search
  wording now mentions only the remaining `pattern` option.
- Targeted misspelling rejection without enabling `deny_unknown_fields`:
  `exec.timeout_ms` (without `timeout_seconds`) and `exec.input` (without
  `command`/`argv`) return `INVALID_ARGUMENT` pointing at `timeout_seconds` /
  `command`, and `read.end_line_r` points at `end_line` instead of silently
  reading to end of file. Missing `changes` on `edit.files[]` entries now
  reports the standard `{"path":"...","changes":[{"old_text":"...","new_text":"..."}]}`
  shape.
- `scripts/export_tool_calls.py --since` now recomputes per-session tool
  counts and the first/last timestamp window from the filtered rows.

### Fixed

- `write`/`edit` attempts targeting `/tmp/<name>` now return an `INVALID_PATH`
  message that directs the model to keep temporary files inside the workspace
  (for example `scripts/tmp-*`) and clean them up, rather than suggesting
  `exec` as an external escape. Nested paths such as
  `/tmp/<other-workspace>/...` keep the ordinary external-path message.
- README, architecture, config-limits, and multi-root docs were synchronized
  with the removed parameters and remaining search vocabulary.

### Tests

- Updated unit/integration tests and regenerated `scripts/harness_tasks.jsonl`
  for the removed parameters, and added regression coverage for misspelled
  argument errors, `/tmp` guidance, and missing `changes`; a path test moved
  from `src/session/tests.rs` to `src/session/path_tests.rs` to keep
  `tests.rs` under the 100 KiB tracked-file limit.

## v3.1.1 — 2026-12-21

### Changed

- Workspace locking is now run-scoped: `Session::open` no longer holds
  `.sourceharness/workspace.lock` for the lifetime of the session. Each run
  acquires it and drops it on return, so multiple ACP/serve sessions can stay
  open in one workspace while two runs never overlap. A restoring `branch`,
  user-triggered `rollback`, and resumed `changeset` recovery take the same
  lock around their workspace writes; a still-running background job keeps the
  lease after an error/cancel return until it is drained or killed.

### Fixed

- An `edit` miss now searches every informative line of `old_text` (skipping
  short generic punctuation) and uses the first line that appears 1–3 times in
  the file as the nearby-source anchor, instead of giving up after the first
  line.
- `scripts/export_tool_calls.py` summary now splits errors into
  `task_exec_failed`, `guard_path`, `timeout_or_cancel`, `edit_arg`, and
  `infra_error`, and reports `runs` / `clean_runs` so `EXEC_FAILED` test
  feedback no longer reads as harness friction.
- `EXEC_SUITE_PIPE` guidance now also asks the model to split compound
  commands into separate `exec` calls.

## v3.1.0 — 2026-12-19

### Added

- TUI right sidebar branch tree: shows branch epochs, folds abandoned attempts
  under their anchor, and shares the scroll column with the conversation log.
- TUI process rows: contiguous Thinking and tool steps collapse into one
  expandable `ProcessGroup` row with counts, tool breakdown, elapsed time, and
  a live spinner; timeline navigation expands and scrolls to the hidden row.

### Fixed

- User rollbacks from the TUI are replayed into the model's next checkpoint as
  a bounded Timeline Rollback Notice, so the model sees reverted paths without
  breaking function-call pairing.
- Context images: keep at most two inline `input_image` outputs active, prune
  older ones to `read(result_ref)` notes, and exclude base64 payloads from the
  hard byte budget; add a 1.5 MiB ceiling for carried transcripts.
- Multi-file batch reads, progress nudge escalation, handoff handling, and
  continuation prompts are tightened; cancelled runs continued with a user
  message get a neutral prompt.
- Scan guards honor negative `rg`/`grep` exclusions and report all scanned
  heavy directories; workspace paths are accepted for edit/write/history with
  symlink checks, and path errors name the canonical workspace root.
- `EXEC_WITHOUT_PROGRESS` now survives intervening exit-0 non-mutating exec
  calls until real workspace changes or passing checks occur.

## v3.0.1 — 2026-12-16

### Fixed

- `skills.rs`: when `SOURCE_HARNESS_HOME` is explicitly set,
  `load_for_workspace_with_filter` skips `~/.agents/skills` (matching
  `AGENTS.md` discovery) so isolated homes do not see the host user's skills.
- `skills.rs`: flow-map metadata parsing tracks nested `{ ... }` brace depth
  and no longer truncates at the first inner `}`; commas inside nested maps
  stay in the value.
- `mcp.rs`: workspace partial `mcpServers` overrides only merge into entries
  that survived inheritance (`inherit_global: false` can no longer be
  bypassed); an unmatched partial override is skipped with a warning. An
  omitted `disabled` field now keeps the inherited value instead of silently
  re-enabling the server.
- `session/compact.rs`: batch `read(paths=[...])` caps total inline image bytes
  per call at 8 MiB; images beyond that budget degrade to a text hint with no
  delivered range, avoiding HTTP 413 on oversized multimodal requests.

## v3.0.0 — 2026-12-16

### Added

- Automatic global and workspace `AGENTS.md` loading (`src/agents_md.rs`):
  layers `~/.agents/AGENTS.md` (when `SOURCE_HARNESS_HOME` is unset),
  `~/.sourceharness/AGENTS.md`, `<workspace>/AGENTS.md`, and
  `<workspace>/.sourceharness/AGENTS.md` once at session start (symlink
  deduplicated, 32 KiB cap per file with UTF-8 truncation warnings,
  `agents_md_inherit_global` opt-out in `config.json`, and `agents_md_revision`
  tracking for deterministic `--resume`).
- Multimodal image reading in `read`: local `.png`, `.jpg`/`.jpeg`, and `.webp`
  images (up to 4 MiB, validated by magic bytes) return structured
  `input_image` blocks for vision-capable models (`model.json` `"vision": true`,
  defaulting to `true`) and degrade cleanly to text metadata when vision is
  disabled or an image exceeds the size cap.
- Agent Skills standard support (`skills.rs`): zero-dependency YAML frontmatter
  parser, multi-directory discovery precedence (`~/.sourceharness/skills` <
  `~/.agents/skills` < `<workspace>/.sourceharness/skills` <
  `<workspace>/.agents/skills`), lenient spec-validation warnings, workspace
  isolation controls (`skills_inherit_global`, `skills_enable`,
  `skills_disable` in `config.json`), activation-time `x-cli-bin` PATH checks,
  and `source_harness skills check [--root <dir>]`.
- Three-layer MCP configuration governance (`mcp.rs`): global
  `~/.sourceharness/mcp.json`, workspace `<workspace>/.sourceharness/mcp.json`
  with `inherit_global`/`enable`/`disable` and partial `mcpServers` overrides,
  and runtime ACP `extra_mcp` overlays, with startup diagnostics routed through
  a unified non-blocking warning channel (CLI stderr, TUI `⚠` notice, ACP
  stderr).
- Single-session SQLite WAL storage (`sessions/<name>/session.db` via bundled
  `rusqlite`): atomic `events` + SHA-256 content-addressed `blobs` tables in
  one file per session with concurrent read-only WAL access, single-transaction
  branch prefix cloning, and in-connection live request-blob pruning.

### Changed

- Simplified kernel `INSTRUCTIONS` to a minimal four-line invariant core,
  moving operational guidance into tool schemas and error hints while
  calibrating `read` browse/range wording.
- TUI Thinking panels now start collapsed by default with a single-line
  summary (`Ctrl+T` toggles expansion).
- `scripts/export_tool_calls.py` now reads `session.db` directly via Python's
  standard-library `sqlite3`.

### Removed

- Replaced legacy `events.jsonl` + per-session `blobs/` storage, file-system
  durability shims (`sync_dir`, `atomic_write_durable`, `persist_temp_file`,
  `remove_file_retry`), and cross-session `--gc-blobs` reachability sweeps with
  self-contained `session.db` files.

### Fixed

- Disabled `officecli` auto-resident (`OFFICECLI_NO_AUTO_RESIDENT=1`) in
  `NON_INTERACTIVE_ENV` and ignored Excel/WPS (`~$*`) and LibreOffice
  (`.~lock.*#`) lock files during workspace capture.
- Hardened `read` against binary/image `result_ref` UTF-8 errors, range-sliced
  or pattern-searched image files, and `revision: null` observations from
  oversized omitted images.
- Ensured workspace MCP `disable` lists win over partial `mcpServers`
  overrides, excluded explicitly disabled skills from missing-`enable`
  warnings, and made `skills check` fail fast on invalid workspace
  `config.json`.

## v2.9.0 — 2026-12-14

### Added

- ACP v1 over stdio: `initialize`, `session/new|resume|prompt|cancel|close`,
  streamed text, reasoning, tool calls and usage, MCP servers merged into the
  workspace configuration, and durable sessions that survive a per-turn
  client process. A cancelled run resumes on the next prompt instead of being
  rejected, and completed/cancelled/max-turn responses carry the aggregated
  experimental `PromptResponse.usage` fields.
- The TUI gained a draggable scroll column for the conversation, the timeline
  and the sidebar; GFM tables with measured columns, fenced-block language
  headers and right-aligned ordered lists; a color-coded step axis on the
  conversation column whose dots hover, jump and link to timeline nodes; a key
  cheat sheet (`?`/F1), `:` command completion and `@` workspace-path
  completion; diff/code tinting; and collapsed tool groups that name the edited
  files and the last verification instead of a bare tally. Frames are wrapped
  in DEC 2026 synchronized output.
- A run-start checkpoint reuses `.sourceharness/stat-cache.json` (`len` +
  `mtime` → hash) and re-reads only files that changed, instead of hashing the
  whole workspace on every turn. A 5,000-file tree went from **14.8 s per
  checkpoint to ~0.9 s** (measured on this workstation; the first pass still
  pays for every file). The map follows git's index rule: a stat match is
  trusted only while the recorded mtime is older than the 2 s racy window, and
  a retained checkpoint never reuses a hash whose blob is gone
  (`Journal::retains`), so `--gc-blobs` cannot leave a manifest naming content
  that rollback cannot serve.
- A degraded workspace now says so in the session instead of only on the
  kernel's stderr, which the TUI never shows. `RunObserver::on_notice` emits a
  `notice` wire event (`level`, `text`), the TUI renders it as a `⚠` system
  line, and the reason is recorded on the run's `user` event
  (`workspace_checkpoint_notice`) so reopening the session explains itself
  again. One line per session, not per turn.

### Changed

- Checkpoint budgets are per phase: listing the workspace gets 10 s (a folder
  that cannot even be listed is not a source tree), hashing gets 120 s (one
  cold pass over a large repository must fit, and the stat cache makes every
  later pass cheap). Before, a single 10 s ceiling would have degraded any
  workspace above ~3.5k files on its first run.

### Fixed

- `session prune --gc-blobs` reclaims orphaned blobs in session stores, not just
  the workspace store. An interrupted run-start checkpoint writes file-content
  blobs and can die before the `user` event that anchors them; on this
  workstation that left 21,397 files / 1,418 MB and 11,159 / 432 MB behind,
  and nothing swept session-local stores. The pass now also fails closed - an
  unreadable or unparseable journal, branch file, worker record or reachable
  manifest aborts it before anything is deleted - keeps the store each manifest
  hash can be read from (per-session blobs are never searched across sessions),
  and holds `.sourceharness/workspace.lock` for the whole mark-and-sweep, so it
  refuses while a session is open. `orch-*` worker roots are marked read-only:
  the main pass keeps their `base_revision` alive but never deletes inside a
  worker workspace. The report gains `pruned_local_blobs` and
  `freed_local_blob_bytes`.
- A run in a folder with a huge tree no longer dies before the first model
  call. In `C:\Users\<user>\Documents` (750k files, 84k directories) the walk
  reached a checked-out repository that contains a file literally named `NUL`;
  `symlink_metadata` on that path resolves to the Windows device and fails
  with `os error 1`, which aborted the whole run with a bare
  `函数不正确。 (os error 1)` and no tool activity at all. Checkpoints now skip
  entries they cannot include and name them on stderr, so one unreadable file
  costs that file's place in the checkpoint instead of the run. A failure to
  *store* retained bytes stays fatal and names the file.
- Run-start checkpoints are bounded in time (`CHECKPOINT_WALK_BUDGET`,
  `CHECKPOINT_HASH_BUDGET`). Before this, the same workspace walked and hashed
  every entry before each run and only stopped when a read failed ~3 minutes
  in; past a budget the session now continues without rollback checkpoints
  after one warning — the same degradation `max_list_entries` already used,
  which a raised `max_list_entries` (100M) had made unreachable.
- `exec`'s broad-scan guard no longer refuses a quoted pattern or a pipe
  filter, judges recursive scans from the effective `cwd`, and `find` roots are
  checked the same way. An `edit` anchor miss now carries the source context it
  matched, a malformed SSE frame reports the frame it choked on, and `read`
  explains why a path outside the workspace cannot be edited.

### Tests

- New regressions: a workspace containing a device-named `NUL` entry completes
  both the best-effort and the strict checkpoint while skipping exactly that
  entry; an exhausted budget degrades once instead of failing; a stat-cache hit
  returns the cached hash without reading the file; a same-length rewrite and a
  deleted blob both force a re-read; the degradation notice is reported once
  and survives reopening the session; the TUI parses `notice` and renders it as
  a system line.
- The masked-pipeline-stage receipt test is Windows-only: it exercises the
  `mini_shell` backend, which `exec` only routes to on Windows, so the POSIX CI
  jobs were red on a test that asserted a platform that cannot produce it.

## v2.8.0 — 2026-12-11

### Contract changes

- `exec` rejects `cargo test`/`nextest`, `pytest`, and `python -m unittest`
  piped into `tail`/`head` with `EXEC_SUITE_PIPE` unless `allow_suite_pipe=true`.
  This changes what a previously accepted `cargo test 2>&1 | tail -40` does,
  so it is stated here — it shipped in 2.7.3 and was buried under "Added".
- `exec` receipts can carry `pipeline_stage_failures`: the non-final pipeline
  stages that failed while the final exit code was 0 (2.7.3).
- An unterminated heredoc (a `<<EOF` with no closing `EOF` line) is now a
  pre-spawn `INVALID_ARGUMENT` that names the missing delimiter line. The
  shell used to warn once and feed the rest of the script to the body, so the
  commands after it silently never ran.

### Fixed

- A background job that exited on its own is collected before the deadline is
  judged. `job poll`/`wait` checked `elapsed >= timeout_secs` first and called
  `timeout_and_collect()`, so a job polled after its deadline reported
  `EXEC_TIMEOUT` with `exit_code: null` even though it had finished long
  before. `list` now collects too and says "finished, uncollected" instead of
  reporting a running job, the job nudge no longer claims a finished job is
  still running, `kill` keeps a real exit code instead of rewriting it as
  `EXEC_CANCELLED`, and the `target/` contention hint only counts jobs whose
  process is still alive.
- Windows empty stdin is a zero-length disk file instead of `NUL`. `NUL`'s
  file type is `FILE_TYPE_CHAR`, so `isatty(0)` reported true, Python 3.14
  started its new `_pyrepl` REPL and looped until the exec timeout — the 300 s
  burns behind `python -`, `< /dev/null`, and an empty heredoc. The
  `PYTHON_BASIC_REPL=1` fallback covers the `/dev/null` that Git Bash
  manufactures for an empty heredoc, which no parent-supplied handle can reach.
- `pytest --version` / `-V` / `--help` / `-h` piped into `head`/`tail` is no
  longer rejected as a truncated suite: a version probe has no summary to lose.
- `read(path="r1023")` now points at `read(result_ref="r1023")` instead of
  "use write", which created a file named after a receipt that was already
  stored.

### Changed

- The tool list offers `read` before `exec` (inspection is the first step of
  most tasks). Schemas and behaviour are unchanged; only the order differs.

### Tests

- New regressions: late-poll collection (`exit 0`, not `EXEC_TIMEOUT`) plus
  `list`/nudge/kill classification, Windows `isatty` and `python -` probes
  through the real runner, the three empty-stdin shapes end to end, 20 narrow
  heredoc shapes (terminator/`<<-` tabs/here-string/arithmetic/quotes/
  comments), and the receipt-shaped `read` hint.

## v2.7.3 — 2026-12-11

### Fixed

- Evaluation scripts no longer launch `--exe` directly from `target/`: a shared
  `scripts/eval_exe.py` helper stages a byte-identical copy in a private temp
  directory (all 10 eval entry points, including `eval_tool_event_tree.py` —
  the script killed by the 12-11 build-lock incident). A concurrent cargo
  relink can no longer fail with Windows os error 32 because an evaluation
  holds the binary open; provenance SHA-256 hashes are unchanged.
- A failed exec whose own receipt reports `changed` files no longer feeds the
  `EXEC_WITHOUT_PROGRESS` stall counter: a compound command whose early
  segments made progress is not "no progress". File-level progress already
  reset the chain via the workspace fingerprint; this closes the residual gap.
- `INVALID_ARGUMENT` for exec now names the offending field and its allowed
  range (`timeout_seconds=… is outside 1–…`, `stdin is … bytes above …`)
  instead of one combined sentence, and the `job wait` cap is a single shared
  constant (`JOB_WAIT_MAX_SECONDS`) rendered into both the model-visible
  schema and the session clamp.
- Pre-tag review fixes: the suite-pipe rejection only matches `cargo test` /
  `cargo nextest` — `cargo tree | head`, `cargo check | head`, `cargo build |
  tail` and other non-test subcommands stay allowed (they have no aggregate
  `test result:` lines to lose). The `JOB_STARTED` buffering hint now verifies
  a real `|` before the trailing consumer, so `cmd && tail build.log` chains
  no longer trigger it.

### Added

- `exec` receipts expose `pipeline_stage_failures`: non-last pipeline stages
  that failed while the final exit code was 0 (the POSIX `suite | tail`
  masking case), with a one-line preview warning. Informational only —
  `status`, exit code, and guard semantics are unchanged. Coverage is the
  synchronous `mini_shell` backend; background jobs and Git Bash / cmd / sh
  fallbacks cannot observe per-stage exits. Broken-pipe noise is filtered
  (Unix SIGPIPE shapes; a later `head` that exited 0 on any platform).
- Suite-pipe preflight: `cargo test`/`nextest`, `pytest`, or `python -m
  unittest` piped into `tail`/`head` (possibly behind a `grep` filter) is
  rejected before any snapshot or spawn with `EXEC_SUITE_PIPE` and an
  `allow_suite_pipe=true` escape hatch, mirroring the `EXEC_IGNORED_DIRECTORY`
  pattern. Chains (`&&`/`||`/`;`), quoted text, `| grep` filters, non-test
  cargo subcommands, and non-suite producers are deliberately not matched.
- `JOB_STARTED` carries non-blocking hints: a trailing `tail`/`head`/`sort`/
  `wc` buffers the stream (job poll shows no progress until exit), and a
  cargo job overlapping another job that references `target/` risks the
  Windows os error 32 relink failure. Hints never reject or queue a job.
- `docs/journal-schema.md`: formal `events.jsonl` contract — event envelope,
  inline text vs SHA-256 blob references, the full kind list, prune/replay
  boundaries, and the export self-reference blind spot.

### Tests

- New regressions: masked-stage reporting (pure filter + builtin pipeline
  plumbing + receipt surfacing), narrow suite-pipe detection (17 shapes incl.
  non-test cargo subcommands), background rejection before spawn, job-start
  hints in both contention directions plus chain-separator negatives, guard
  progress exemption, and exe staging byte-identity.

## v2.7.2 — 2026-12-10

### Fixed

- `exec(background=true)` now snapshots the workspace *before* the child starts.
  `Session::start_background` used to call `exec::start_background`, which had
  already spawned the process, and only then recorded
  `before_workspace_revision`: a command that wrote on startup landed inside its
  own "before" revision, `changed` under-reported it, and a failed snapshot left
  a live process behind. `exec::prepare_background` now only validates and
  classifies, and `spawn_background` runs after the snapshot. Read-only jobs
  still skip the snapshot, and argument / `EXEC_IGNORED_DIRECTORY` rejections
  still return before any disk work or spawn.
- Read-only foreground and background execs now receive `GIT_OPTIONAL_LOCKS=0`,
  matching the parallel path. A background `git` command and the next turn's
  read-only `git status` / `git diff` could still race on `.git/index.lock`. The
  override only drops git's optional index-refresh lock; the mandatory locks of
  `git add` / `commit` / `checkout` are unaffected.
- Cargo and pytest success distillation reserves the budget for the mandatory
  rows first — every `test result:`, every `===` block, plus the log tail — and
  only spends the remainder on `Finished ` / `Running ` / `warning:` context. A
  noisy multi-target log no longer pushes the aggregate line out of the 8 KiB
  preview and provokes a full `cargo test | grep` rerun. When the mandatory set
  alone overflows the budget (hundreds of test binaries), the newest rows are
  kept instead of truncating from the top.
- `prepare_parallel` resolves the tool family through the same
  `sh -c` / `bash -c` unwrapping as the serial and background paths, so a shell
  wrapper can no longer hide `cargo` / `pytest` / `npm` from the distiller.
- The `job` schema no longer promises that a finished job is "reported once and
  then forgotten", which contradicted the v2.7.0 idempotent replay. It now
  documents the first full receipt plus the later `result_ref` summaries.
- `read(history=true)` states its real scope: workspace checkpoints, snapshots,
  edits, and exec/validate/rollback receipts. It deliberately does not replay
  per-call tool arguments, so `rollback(to_event=...)` targets stay small.
- Folded `exec` / `job` output now advertises
  `read(result_ref=..., pattern="...")` beside the plain pointer, so a model can
  filter the saved output instead of rerunning a slow command with `| grep`.
- An excluded-directory scan reports `excluded directory
  (build/vendor/VCS/output)` instead of calling a `.git` scan a build directory,
  and the read-only `history` path skips the manifest diff when both revisions
  are empty.

### Tests

- Fifteen new regressions: pre-spawn snapshot with accurate `changed` and a clean
  rollback, read-only jobs still skipping the snapshot, the read-only
  environment decision, both distillation overflow shapes, the byte-identical
  fitting case, the tight-budget omission-marker invariant, the newest-row
  fallback, folded-output hints, shell-wrapped family detection, and the `job` /
  `history` contracts.

## v2.7.1 — 2026-12-10

### Fixed

- Read-only classification now rejects every `sed` short option that owns `-i`
  (`-i.bak`, `-Ei`, `-ri`, …) and no longer skips `nohup`, which can create
  `nohup.out`. POSIX `for` headers, `git for-each-ref` / `rev-list` /
  `shortlog` / `describe` / `ls-tree` / `cat-file` / `name-rev`, and `expr`
  are recognised as read-only; loop bodies are still scanned and validated
  individually.
- Batch read headers report the last rendered line instead of the requested
  range, and single-file reads journal `shown_ranges` rather than the requested
  page. Both paths now share the same false-dedup guard.
- Same-run repeats of `JOB_ALREADY_FINISHED` return one line plus a
  `result_ref` pointer instead of resending the preview; the guard counts
  repeats per job id so `b1` and `b2` cannot cross-contaminate the stall counter.

### Changed

- `architecture.html`, `config-limits.md`, and `README.md` now match the split
  `handoff/` and `mini_shell/` modules, list `manage.rs` / `output.rs` /
  `skills.rs` / `mcp.rs`, and drop personal machine paths and stale CLI gaps.
- `tests/docs_contract.rs` locks the documented limits and source paths to the
  kernel and keeps `Cargo.toml`, `tui/Cargo.toml`, and this changelog version in
  sync. `check_repo_invariants.py` rejects tracked files over 100 KiB and new
  raw `reports/*.jsonl|csv` traces outside an explicit historical whitelist.

### Removed

- Committed raw pair/corpus JSON under the v2.7 evidence directory and the
  `reports/live-1000` result dumps. Markdown summaries and `provenance.json`
  remain.

### Tests

- Windows MCP stdio test deadline raised from 10s to 30s for loaded runners.
  Three-platform CI: Windows, Ubuntu, macOS all green.

## v2.7.0 — 2026-12-10

### Fixed

- Batch reads now journal only the bytes actually rendered to the model. A
  32 KiB batch cap no longer makes a later single-file read report an unshown
  tail as "already in context"; a regression test reproduces the old
  `read_range=[0,14336]` claim and fails before the fix.
- `read(paths=[...])` accepts shared `start_line` / `end_line` / `line_count` /
  `force`, while search, history, and byte-offset options remain single-target.
- Polling a finished background job is now idempotent across `Session::open`:
  `job_finished` plus the matching `exec_receipt` yield `JOB_ALREADY_FINISHED`
  with the exit code and `result_ref`. Repeated polls count toward the loop
  guard instead of disappearing as `JOB_NOT_FOUND`.
- The read-only classifier no longer treats `xargs --replace rm` or
  `xargs --eof rm` as read-only: GNU xargs only accepts those optional long
  option values when attached with `=`, so the following word is the command.
- `git branch` / `git tag` list modes are recognised conservatively, `xargs`
  recurses into the program it runs, and loop bodies share one token parser
  with the ignored-directory scan.
- Parallel read-only exec sets `GIT_OPTIONAL_LOCKS=0` so concurrent
  `git status` / `git diff` calls do not race on `.git/index.lock`.
- Linux and macOS builds no longer fail on an unused Windows-only `io::self`
  import in the MCP spawn fallback, and the orchestrate mock gateway restores
  blocking mode on accepted sockets on Windows.

### Changed

- Model-visible `exec`/`read` descriptions: suite output should not be piped
  through `head`/`tail` because the kernel distils cargo/pytest summaries, and
  batch line bounds are documented. The single-commit A/B kept the change:
  100/100 paired live tasks passed in both arms, mean turns 3.72 → 3.68,
  effective cost 456,798 → 442,147 (-3.21%), wall time 1,074s → 1,046s.
- README, architecture, and limit docs were synchronised with the kernel;
  stale line counts and the removed `check_kernel_budget.py` reference are gone.

### Refactored

- `src/session/handoff.rs` is split into `handoff/{mod,ledger,seed,gc}.rs`
  with no behaviour change.
- `src/session/mini_shell.rs` is split into
  `mini_shell/{mod,parser,eval}.rs` with no behaviour change.

### Tests

- Added end-to-end batch-read delivery, batch line bounds, job idempotency
  across session reopen, and xargs optional-argument negative cases.
- Added Unix-only process-group kill (background grandchild) and symlink
  escape tests for the read/write boundary.

Verification evidence: `docs/evidence/v2.7-regression-2026-12-10/`.

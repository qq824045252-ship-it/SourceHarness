# SourceHarness

SourceHarness is a cross-platform (Windows, Linux, macOS) Responses API coding agent kernel and resumable workspace session runner written in Rust.

## Architecture

- **Compact Tool Kernel (`src/session/`)**:
  - `read`: Read numbered UTF-8 text (16 KiB browse pages, 14 KiB when an outline is attached, 48 KiB for explicit ranges; headers report line/byte/EOL/`rN` refs), visually inspect local images (`.png`/`.jpg`/`.webp`, up to 4 MiB, returning multimodal `input_image` blocks for vision-capable models and gracefully degrading otherwise), batch up to 32 live files (`paths`, with shared `start_line`/`end_line`/`force` and optional per-path `:start-end` line ranges such as `paths=["src/session/compact.rs:10-20","src/session/tools.rs:30-40"]`), page stored outputs (`result_ref`), inspect the causal session timeline (`history=true`, or `history=true` + `path` incl. run-start snapshots), or list directories (`path="."`, respecting root `.gitignore`) and search text/regex (`pattern`, `regex=true`). Absolute directories outside the workspace are listed one level deep (max 500 entries) instead of being rejected. A single tool response is capped at 128 KiB (`MAX_RESPONSE_BYTES`), with `result_ref` pointers for oversized payloads.
  - `edit` & `write`: Workspace-contained mutations supporting single-file edits and atomic multi-file changesets (`files=[{path, changes}]` with all-or-nothing preflight), implicit optimistic revision locking (`observed_revision`, synchronized across `exec` workspace mutations), auto-CRLF preservation, trailing-newline drop warnings, `REVISION_CONFLICT` unified diffs (`diffy`), `TEXT_NOT_FOUND` anchor diagnostics, and `NO_OP_EDIT` protection.
  - `exec`: Cross-platform shell execution anchored with `cwd` at the workspace root (`/bin/sh -c` on Unix, built-in `mini_shell` delegating to Git Bash or `cmd.exe` on Windows) with a 128 KiB command limit, optional `stdin` up to 1 MiB (avoiding temporary helper scripts), configurable timeout (built-in default 300s, max 1800s; see `RuntimeLimits`) with full process-tree cleanup on timeout, 4 MiB per-stream capture, tiered output previews (8 KiB success / 16 KiB failure), and `before_workspace_revision`/`workspace_revision` tracking. Suite output piped through `head`/`tail` (`cargo`/`pytest`/`unittest`) is rejected before any disk work (`EXEC_SUITE_PIPE`) because the kernel distills suite summaries automatically; receipts expose `pipeline_stage_failures` when a pipeline stage failed behind a final exit 0 (synchronous mini_shell backend only — not background jobs or shell fallbacks; informational, status and guard semantics unchanged). Suite rejection covers `cargo test`/`nextest`, pytest, and unittest — other cargo subcommands piped into `head` stay allowed. Background `job` starts carry non-blocking hints for stream-buffering pipes and `target/` build-artifact contention (Windows os error 32).
  - **Workspace Containment & `exec` Boundary**: `read`, `edit`, and `write` strictly enforce relative workspace paths via `permitted()` + canonicalized boundary checks (blocking reserved paths and escaping symlinks). By design, **`exec` is NOT OS-sandboxed**: it runs native toolchain commands under the current user's permissions with `cwd` set to the workspace root (OS-specific sandboxes like `bwrap`/`seccomp`/`landlock` are explicitly disallowed by `scripts/check_repo_invariants.py` so Windows, Linux, and macOS stay uniform). Do not run untrusted prompts on sensitive hosts without external isolation.
  - `validate`: Runs external configured checkers (`--checks <file>`) against captured workspace snapshots with process-group cleanup on timeout and intra-turn parallel execution (`std::thread::scope`) while preserving deterministic call-order journaling.
  - `rollback`: Reverts files touched by `edit`, `write`, or `exec` back to the latest passing `validate` snapshot, run start, or any state event (`user`, `edit_receipt`, `changeset_receipt`, `exec_receipt`, `validation_receipt`, `rollback_receipt`) via `to_event`, with optional `paths` scoping and `dry_run=true` diff preview. Checkpoints re-read only files that changed: a persisted `len` + `mtime` → hash map (`.sourceharness/stat-cache.json`) is trusted only outside a 2 s racy window and only while the bytes it names are still stored. When a workspace exceeds `max_list_entries`, needs more than 10 s just to be listed (a user data folder with hundreds of thousands of entries), or cannot finish hashing inside 120 s, ordinary turns disable snapshots once and `rollback` returns `ROLLBACK_UNAVAILABLE`, reported as a `⚠` line in the session; `validate` keeps strict, unbounded snapshot behavior. Entries a checkpoint cannot include (a file Windows cannot stat, an AV-locked or permission-denied file) are skipped by name instead of failing the run.
- **Timeline Branching & Multi-Worker Merge Gate (`branch.rs`, `merge.rs`)**:
  - `branch`: Forks a new session from any event `seq=K` with byte-identical `0..=K` prompt prefix preservation (100% KV-cache reuse), optional workspace rewind, and distilled lesson steering without dead-end history noise.
  - `worker spawn` / `worker merge`: Runs concurrent agents in isolated workspace copies sharing immutable SHA-256 blobs, then merges back through a serial three-way merge (`diffy::merge`) + mandatory `validate` semantic gate (blocking Write Skew / cross-file semantic conflicts before touching mainline).
- **Durable SQLite WAL & Guard (`journal.rs`, `inbox.rs`, `guard.rs`)**:
  - Single-session SQLite database (`sessions/<name>/session.db` in WAL mode with atomic `events` + SHA-256 content-addressed `blobs` tables) supporting concurrent read-only inspection, crash recovery (`--resume`, `--continue`), and interactive chat steering (`:steer`). The formal event contract (schema, inline text vs blob references, prune/replay boundaries) is documented in `docs/journal-schema.md`.
  - Loop guard detecting `REPEATED_FAILURE`, `EDIT_ERROR_STREAK`, `EXEC_WITHOUT_PROGRESS`, and `VALIDATION_OSCILLATION` while preserving static `instructions`, `tools`, and append-only `input` prefixes for prompt caching.
- **Responses Transport (`src/transport/`)**:
  - Stateless SSE client over the OpenAI Responses API with `reasoning`, `function_call`, and `function_call_output` replay and incremental terminal streaming.

## Global & Workspace Configuration (`~/.sourceharness`)

Run `source_harness init` once to create `~/.sourceharness/` (overridable via `SOURCE_HARNESS_HOME`):

```text
~/.sourceharness/
├── AGENTS.md     # Optional global agent instructions (layered with ~/.agents/AGENTS.md, <workspace>/AGENTS.md, and <workspace>/.sourceharness/AGENTS.md)
├── config.json   # Global runtime limits & skill/AGENTS.md isolation defaults (overridden field-by-field by <workspace>/.sourceharness/config.json)
├── model.json    # Global model profiles, gateway config, and optional `vision` flag (overridden by <workspace>/.sourceharness/model.json)
├── mcp.json      # Global MCP servers (stdio or Streamable HTTP; workspace supports `inherit_global`, `enable`, `disable`, and partial overrides)
└── skills/       # Auto-discovered Agent Skills (<skill-name>/SKILL.md)
```

Instruction files (`AGENTS.md`, up to 32 KiB per file, deduplicated across symlinks) are loaded once at session start in ascending precedence: `~/.agents/AGENTS.md` (skipped when `SOURCE_HARNESS_HOME` is set) -> `~/.sourceharness/AGENTS.md` -> `<workspace>/AGENTS.md` -> `<workspace>/.sourceharness/AGENTS.md` (disable global inheritance with `"agents_md_inherit_global": false` in `config.json`).

Skill discovery follows ascending precedence: `~/.sourceharness/skills/` < `~/.agents/skills/` < `<workspace>/.sourceharness/skills/` < `<workspace>/.agents/skills/`, with optional workspace isolation via `skills_inherit_global`, `skills_enable`, and `skills_disable` in `config.json`. Run `source_harness skills check [--root <dir>]` to audit skills against the Agent Skills specification.

Environment variables and CLI flags still override both workspace and global files:

```powershell
$env:OPENAI_BASE_URL = "https://api.openai.com/v1"
$env:OPENAI_API_KEY  = "sk-..."
$env:OPENAI_MODEL    = "gpt-4.1"
```

## CLI Subcommands

```powershell
source_harness --version
source_harness init [--root <dir>]
source_harness agent --root <dir> [--session <name> | --new [<prefix>]] (--prompt <text> | --resume | --continue [--prompt <correction>]) [--checks <file>] [--model <m>] [--effort <e>] [--max-turns <n>]
source_harness orchestrate --root <dir> --plan <plan.json | -> [--checks <file>] [--session <main-session>]
source_harness chat --root <dir> [--session <name> | --new [<prefix>]] [--checks <file>] [--model <m>] [--effort <e>] [--max-turns <n>]
source_harness session <list|new|show|switch|rename|title|pin|unpin|archive|unarchive|delete|prune|export> [args...]
source_harness history --root <dir> --session <name> [--ref <result_ref> | --event <seq> | --timeline]
source_harness fork --root <dir> --session <name> --revision <workspace_revision> --to <new-directory>
source_harness branch --root <dir> --from <session> --to <new-session> --event <seq> [--lesson <text>] [--no-restore]
source_harness handoff --root <dir> [--session <name>] [--note <text>]
source_harness worker spawn --root <main-dir> --name <worker> --to <worker-dir>
source_harness worker rebase --root <main-dir> --worker <worker-dir>
source_harness worker merge --root <main-dir> --from <worker-dir> [--checks <file>] [--session <main-session>]
source_harness skills check [--root <dir>]
```

- Unknown flags are rejected (exit code `2`), and nested subcommands accept flags in any order (e.g. `session --root <dir> list`).
- Exit codes: `0` ok, `1` runtime error, `2` CLI usage/argument error, `3` configuration/check error, `4` upstream transport/HTTP error, `5` paused (turn limit, loop guard, or user cancel).
- Disk retention: `source_harness session prune [--dry-run]` defaults to `--days 14 --keep 10 --prune-requests` (reclaiming redundant full-prefix `model_request` blobs inside `session.db` while preserving checkpoints, artifacts, and replayability).
- Interactive `chat` accepts `:steer <instruction>` to redirect an active run, `:resume` to resume a paused run, and `:quit`/`:exit` to leave.
- Pass `--checks <file>` (placed outside the workspace) mapping check names to `{ "program", "args", "description", "artifacts", "inputs", "timeout_seconds" }`.

## TUI (single process) & Headless Stdio

`source_harness-tui` is a single process: the Ratatui main loop and the `Session` worker
thread live in the same binary and talk over an in-memory `mpsc::channel` plus a shared
`Arc<AtomicBool>` cancel flag. No daemon, no loopback TCP listener, no `server.json`, no
tray host, no console-handle inheritance: `Esc` cancels into the same 20 ms process-tree
kill.

Closing the window stops the worker; reopening the same workspace restores the
conversation and the timeline from the durable SQLite journal (`session.db`), so
a cold start after a reboot resumes byte-identically. Reasoning (`Thinking`) blocks
start collapsed as a single-line summary (`click` or `Ctrl+K` to expand/collapse).
Upstream KV-cache reuse depends on that byte-identical prefix plus gateway cache TTL,
not on a resident process.

```powershell
source_harness-tui  --root <dir> [--session <name>] [--checks <file>] [--model <m>] [--effort <e>]
```

The only cross-process transport left is the optional headless JSONL pipe, kept for a
future Electron/Web/IDE frontend that wants to own the child's lifecycle:

```powershell
source_harness serve --stdio --root <dir> [--session <name>] [--checks <file>] [--model <m>]
```

## ACP Agent (`source_harness acp`)

`src/session/acp.rs` serves ACP v1 (Agent Client Protocol) over the same
single-process stdio pipe, so MyBuddy, Zed, and any other ACP client can spawn
`source_harness` as an external agent:

```powershell
source_harness acp [--profile <name>] [--model <m>] [--base-url <url>] [--api-key <key>] [--effort <e>] [--max-turns <n>] [--context-window <n>] [--max-handoffs <n>] [--rot-gc-pct <n>]
```

- Transport: newline-delimited JSON-RPC 2.0 on stdin/stdout. stdout carries
  protocol frames only; logs go to stderr. No TCP listener and no daemon.
- Methods: `initialize`, `session/new`, `session/resume`, `session/prompt`,
  `session/cancel`, `session/close`. `session/prompt` runs on a worker thread so
  cancellation and close requests are served while a model or tool call is in
  flight.
- Each `session/new` uses the ACP `cwd` as the workspace root, creates a durable
  SourceHarness session there, and merges ACP `mcpServers` over that workspace's
  `mcp.json`. Tools stay the built-in `read`/`edit`/`write`/`exec`/`job`/
  `validate`/`rollback` kernel; the agent does not call back into ACP `fs/*` or
  `terminal/*` yet.
- `session/resume` reopens that durable session in a new process without
  replaying the transcript, so clients that start one ACP process per turn
  (MyBuddy) keep the full journal and model context. A pending cancelled run is
  continued by the next prompt instead of being rejected.
- Streaming: text and reasoning map to `agent_message_chunk` /
  `agent_thought_chunk`, tool activity to `tool_call` / `tool_call_update`, and
  per-turn token usage to `usage_update`.
- Exit codes follow the CLI contract; closing stdin cancels in-flight runs and
  exits cleanly.

## Verification

`.github/workflows/ci.yml` runs exactly these gates on Windows, Linux, and macOS.
The Rust version is pinned in `rust-toolchain.toml` (and matched by CI, which fails
if the two disagree), so a newly added clippy lint cannot turn the build red in CI
while a local toolchain still passes.

```powershell
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
python -B scripts/eval_tool_event_tree.py --exe <source_harness_exe> --out <dir> --workers 4
python -B scripts/check_repo_invariants.py
cd scripts; python -B -m unittest discover -p "test_*.py"
```

`scripts/check_repo_invariants.py` enforces no OS-specific sandboxes, no dual-profile mode flags, permissive model-facing tool inputs, and single-process/no-daemon invariants locally and in CI. `cargo fmt --check` is intentionally not a gate; see the comment in the workflow.

### Concurrency

The workspace lock (`.sourceharness/workspace.lock`) is held per active run (and
per workspace-mutating command such as a restoring branch or rollback), not for
the lifetime of an open session: several ACP/serve sessions can stay open in one
workspace while two runs never overlap. Every lock goes through
`src/session/lock.rs`, which polls a bounded wait instead of failing on the first
`try_lock` collision: a transient holder releases quickly, so an overlap is a
short queue, not an error. The bound is what makes the guarantee testable — a
live run outlasts it and is rejected, a dropped one is free immediately.

The live-model checks below are run manually, since they need gateway credentials:

```powershell
python scripts/eval_compact_adversarial.py --exe <source_harness_exe> --out <dir> --verify
python scripts/eval_compact_adversarial.py --exe <source_harness_exe> --out <dir> --session-check
```

## License

Released under the [MIT License](LICENSE).

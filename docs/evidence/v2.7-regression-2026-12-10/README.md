# v2.7.0 regression: batch-read delivery, prefix A/B, and pure-move splits

Date: 2026-12-10
Branch: `v2.5-serve-and-tui`
Model: `auto/deepseek-v4.1-flash-1017`, gateway `http://127.0.0.1:3425/v1`

## Questions

1. Does the Phase 3 model-visible description change keep task quality and
   reduce effective cost on the same 100 paired live tasks?
2. Does the final v2.7.0 kernel still pass the 1000-case scripted corpus after
   the batch-read, job, classifier, and pure-move refactors?

## Phase 3 paired A/B

The only intentional `tools_revision` change is commit `99a98e7`: `exec` tells
the model not to pipe cargo/pytest through `head`/`tail`, and `read` documents
shared line bounds on `paths`. Both binaries are debug builds from the same
workstation and toolchain.

| Arm | Commit | SHA-256 | Description |
| --- | --- | --- | --- |
| baseline | `01bfdb3` (pre-prefix) | `6ae4a6f29a629824f8b3125aa4a69014aefd790fe9c328853892a173e84ffe38` | Phase 1–2 fixes only |
| candidate | `99a98e7` | `bd130716623afa10e29ec89943fcc382655e7907b8479f90154ae7bd11f09ae6` | Phase 3 description change |

Corpus: every 10th task of `scripts/live_tasks.jsonl` (100 tasks, all
families), run pairwise (baseline then candidate per task), 6 workers,
one transient retry. Selected IDs are in `ab-prefix-selected.json`.

| Metric | Baseline | Candidate | Delta |
| --- | ---: | ---: | ---: |
| Pass rate | 100/100 (100.0%) | 100/100 (100.0%) | +0.00 pp |
| Mean turns | 3.72 | 3.68 | -0.04 |
| read/exec calls | 4.03 | 3.64 | - |
| Effective cost (`input - 0.9*cached`) | 456,798 | 442,147 | **-3.21%** |
| Wall time | 1,074.4s | 1,046.0s | **-2.6%** |

Gate: pass rate must stay within -0.5 pp and effective cost within +2%.
**Decision: KEEP** (exit 0). Raw pair rows stay in the local run directory
(`tmp-ab-phase3/summary.json`) and the CI artifact; only the Markdown summary
and provenance are committed.

## Final kernel gates

| Gate | Result |
| --- | --- |
| `cargo clippy --workspace --all-targets -- -D warnings` | pass, no warnings |
| `cargo test --workspace --all-targets` | pass (lib 170 passed / 3 ignored; all integration and TUI targets pass) |
| `python -B scripts/check_repo_invariants.py` | `repo invariants: ok` |
| `python -B scripts/eval_tool_event_tree.py --workers 8` | **1000/1000** with timeline assertions |
| `python -B -m unittest discover -s scripts -p "test_*.py"` | 35 tests pass (6 skipped) |
| GitHub Actions `48473693591` | Windows, Ubuntu, macOS all `success` |

The corpus `results.json` is uploaded as a CI artifact and kept in the local
run directory (`tmp-v27-corpus/`); it is not committed.

## Pure-move refactors

- `session/handoff.rs` → `handoff/{mod,ledger,seed,gc}.rs` (commit `6f06ac1`,
  merge `c37ea3f`).
- `session/mini_shell.rs` → `mini_shell/{mod,parser,eval}.rs` (commit
  `b9d78fa`, merge `c9f0f12`).

Both were audited by comparing the multiset of non-blank source lines before
and after, normalising visibility prefixes. The only differences are module
declarations, imports/re-exports, `pub(super)` promotions needed across the new
module boundary, and one six-line signature wrap. No logic or assertion
changes. Test counts and assertions are unchanged.

## Script archival note

The legacy generation scripts in `scripts/` (`phase14_*`, `v21_*` … `v24_*`,
`qwen_*`) are referenced by their `docs/evidence/*/README.md` reproduction
commands. Moving them into `scripts/archive/` would silently break those
historical commands, so this release leaves them in place. Only scripts with
no evidence references should be archived in a future cleanup.

## Reproduce

```powershell
cargo build --workspace
python -B scripts/eval_tool_event_tree.py --exe target/debug/source_harness --out ./tmp-v27-corpus --workers 8
python -B scripts/eval_prefix_ab.py --baseline-exe target/ab/baseline.exe --candidate-exe target/ab/candidate.exe --out tmp-ab-phase3 --limit 100 --stride 10 --workers 6 --retries 1
```

See `provenance.json` for hashes, tool versions, and exact commits.

# Verification

Run before finishing:
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace --all-targets`
- `python -B scripts/check_repo_invariants.py`

# Repository hygiene

- Do not commit raw evaluation/trace dumps, session JSONL/CSV exports, or
  workspace copies. Git keeps Markdown summaries and `provenance.json`; files
  over 100 KiB stay local or attach to a GitHub Release.

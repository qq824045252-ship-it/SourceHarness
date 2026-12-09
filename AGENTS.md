# Verification

Run before finishing:
- `cargo clippy --workspace --all-targets -- -D warnings`
- `cargo test --workspace --all-targets`
- `python -B scripts/check_kernel_budget.py`
- `python -B scripts/check_repo_invariants.py`

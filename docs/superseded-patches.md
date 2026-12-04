# Superseded patches

Patches that were proposed, reviewed, and then **not applied** as-is — because the
work landed another way, or because the code they anchored on no longer exists.
Kept as a list rather than as files: the tree is the source of truth, and a stale
diff of a deleted file is worse than a paragraph explaining why it was deleted.

---

## `v2.7-windows-paste-burst-fix.patch`

**Status:** rejected, never applied. **Superseded by:** `tui/src/vt_input.rs`
(bracketed paste), landed in `fe29df6`.

The patch added a debounce to the Windows console reader so a burst of key events
arriving in the same tick would be coalesced into one paste. The anchor code it
edited (`ReadConsoleInputW` result handling inside `tui/src/main.rs`) was replaced
by a dedicated VT input parser that asks the terminal for
`ESC[200~ ... ESC[201~` bracketed paste instead of trying to infer a paste from
timing. The protocol-level fix needs no delay heuristic and behaves identically on
all three platforms, so the debounce would have been a second, weaker mechanism
for the same problem — exactly what AGENTS.md rule 2 forbids.

Applying it is impossible anyway: `git apply` fails because the anchor no longer
exists.

## `v2.7-configurable-limits-and-cleanup.patch`, `v2.7-model-json-config.patch`

**Status:** landed, as commits `ef04790` and `fe29df6` — the patch files are stale
snapshots of work already in the tree, not pending work.

Together they moved every runtime limit behind one precedence chain
(CLI flag > env var > `<workspace>/.sourceharness/config.json` > built-in default)
into `src/config.rs`, and added `.sourceharness/model.json` (workspace, then
`~/.sourceharness/`) for connection and per-model parameters. `git apply --check`
now fails on both: `src/config.rs` already exists, and `src/main.rs` has moved on.

Do not re-apply them. If a limit or model field is missing, add it to
`src/config.rs` directly.

## `v2.7-tui-module-split.patch`

**Status:** landed, as commit `fe29df6`.

Split `tui/src/state.rs` (1945 lines) and `tui/src/ui.rs` (1689 lines) along the
seams that already existed, into `state/{mod,timeline,wire,format,input,tests}.rs`
and `ui/{mod,conversation,sidebar,input,text,tests}.rs`, plus `events.rs` and
`clipboard.rs` lifted out of `main.rs`. The patch is a stale snapshot: the files it
creates are already present, and `tui/src/main.rs` has changed since.

## Not in this list

`nshsnap-longshot-*.patch`, `upgrade-pi-1.8.patch`, `fix-pi-1.8-*.patch` are
patches for a different repository (`native/`, `scripts/*.ts`, `package.json`) and
have nothing to do with SourceHarness. They are not archived here.

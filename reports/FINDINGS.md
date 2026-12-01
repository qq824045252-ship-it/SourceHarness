# Findings

Everything found while landing the timeline patch and building the two test
layers, ordered by how much it matters. Items marked **fixed** carry a commit;
the rest are open and need a decision.

## Blocking defects in the patch (fixed)

**The patch did not compile.** `src/session/serve.rs` passed an `&str` where
`BTreeMap<String, String>::insert` needs a `String`; `truncate_utf8_bytes`
returns `(&str, bool)`. `cargo test` fails on the first build, so the patch was
never verified before being handed over. Fixed in `d8c8151`.

**The patch left a test contradicting its own new behaviour.** It stopped
replaying `text_delta`/`reasoning_delta`, but
`event_hub_replays_session_ready_and_recent_history` still asserted a delta in
the replay. The suite therefore failed even once it compiled. A contract change
shipped without its test.

**Mid-turn re-attach silently lost streamed text** (regression). Dropping deltas
from the replay ring also dropped the only copy of an in-flight answer: a client
that detached at chunk 2 reconnected into a stream starting at chunk 3. Proven
against a real daemon, then fixed by coalescing adjacent deltas of a turn into
one replay slot (128 KiB cap) instead of discarding them, so one streamed turn
costs one slot and text survives. Fixed in `065384f`.

**A fresh session replayed an empty timeline snapshot** (`steps: 0,
children: []`) that the following history immediately superseded. Now emitted
only when the journal is non-empty. Fixed in `065384f`.

## Open defect: silent corruption behind a confident answer

This is the one worth acting on.

In the 1000-task live run two multi-file tasks failed, and the failures were not
wrong edits. In both, a long exec-heavy trajectory (9 and 16 tool calls) piped a
byte dump into the very file being inspected, so `b.txt` became a hex dump of
itself. The agent then reported success and claimed the file had *always* been a
hex dump, citing the corrupted content as evidence:

> `b.txt` is *not* plain text — it's a 60-byte hex-dump line of a file
> containing `tag=v59\n`

So: the workspace is destroyed, the event tree shows a reassuring `exec_changed`,
and the answer invents a rationale. Nothing in the replay or the timeline
distinguishes this from a normal edit.

Rate: 2 in 170 targeted attempts, about 1% (95% CI roughly 0.1–4.3%). A
concentrated 100-task rerun of that exact family produced 0 failures and used at
most 7 calls per run, so the trigger is a rare degenerate trajectory rather than
the task shape.

A guard belongs in the tool layer: an exec whose stdout redirects onto a file it
also reads should be refused, or at least surfaced in the event tree. More test
cases cannot pin a 1% trajectory, which is why this is filed as a defect rather
than a coverage gap.

## Behaviour worth knowing, not a bug

**The model routes around `edit`.** On CRLF files and large files it often
rewrites through `exec` + Python instead. Results were byte-correct in every
case observed, but that path skips `edit`'s guarantees: anchor uniqueness,
atomic changesets, automatic line-ending preservation. If edits are meant to go
through `edit`, that needs an instruction or a guard; the test suite can only
see the result and it looked fine.

## Structural debt

**`src/` is 12,139 lines against an AGENTS.md target under 3,500.** Pre-existing,
not introduced here; this patch added about 340. `handoff.rs` alone is 1,823.

**`--checks` requires an absolute path** to the validation executable, and
rejects a bare `python`. Nothing documents it; the error appears only at run
time. Tests now substitute an absolute interpreter.

## My own mistakes

Recorded because they cost real time and one of them touched the remote.

**I prescribed the tool instead of the outcome.** Two live tasks asserted
"must use `edit`" and "failed" while producing byte-correct files through exec.
That is the anti-pattern the suite is supposed to avoid. Replaced with a
"workspace changed" assertion.

**I asserted bytes the prompt never specified.** One task required a trailing
newline it never asked for; another required LF where Windows text mode yields
CRLF. Both became false failures. Byte-level expectations now only appear where
the prompt states them.

**The live suite had no retry,** so its first number (994/1000) was mostly
gateway noise: five of six failures were connection timeouts and provider
`server_error`. Retries now apply only to runs that never reached a verdict, and
a wrong file is never retried.

**I deleted the first 1000-task run's results** during cleanup, then had to
re-run for an hour to have an artifact worth committing.

**I committed 2362 throwaway fixture files** by running `git add reports/`, and
pushed it. Corrected with `git rm --cached`, `.gitignore` entries for
`reports/*/ws/` and `reports/*/logs/`, an amend and a `--force-with-lease`
push. The stray commit is unreachable and will be collected.

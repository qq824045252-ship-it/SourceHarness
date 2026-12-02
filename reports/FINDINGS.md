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

## Silent corruption behind a confident answer (fixed)

**My first attribution of this was wrong, and the guard I proposed would not
have caught it.** The trace shows what actually happened.

The destructive write is the *first* command of the run, not the end of a long
exec-heavy sequence:

```
[11] exec_intent argv=["xxd", "a.txt", "b.txt"]
[13] exec_receipt exit=0 changed=True
[14] tool_result  exec status=ok  preview=""  total_bytes=0
```

`xxd`'s second positional argument is an *output* file, so `xxd a.txt b.txt`
wrote a hex dump of `a.txt` over `b.txt` and printed nothing. There is no shell
redirect and the file read is not the file written, so "refuse a redirect onto a
file being read" would have matched neither condition. Sequence length was a
consequence of the confusion, not its cause: `LV-MULTI-0048` hit the same
first-exec overwrite (`exec_changed`) and passed, because it called `rollback`
and recovered. Across all 70 multi-file runs only 3 ever produced
`exec_changed`, and all 3 did so on the first exec.

The real defect is that the overwrite was silent. The workspace moved from
revision `f902…` to `5163…`, the receipt knew it, and the model was told
nothing: empty stdout, empty stderr, `Exit 0.`. It then read `b.txt`, saw a hex
dump, had no record of having created it, and rationalised it as the file's
original content:

> `b.txt` is *not* plain text — it's a 60-byte hex-dump line of a file
> containing `tag=v59\n`

It then "helpfully" edited both the hex and the ASCII column. Silent corruption,
plus a fabricated explanation, plus a reassuring `exec_changed` in the tree.

Fixed by telling the model what it changed. When the before and after workspace
revisions differ, `exec` now returns the changed paths and the presented result
ends with `Workspace changed: b.txt.` The manifest diff already existed for the
`read(history=true)` view; it is now one helper (`tools::changed_paths`) used by
both, and the receipt carries the list, so the fact also lands in the journal.

The mechanism is verified deterministically: the model receives the fact,
including a negative case where a read-only command must not claim a change.

Its live benefit is now measured too. A closed-loop A/B over 12 tasks, each run
against a binary with and without the line, gives **3/12 baseline vs 12/12 with
the feedback**, on runs where the trap provably fired in all 24 cases. Without
the line the model reaches for `rollback` in 1 of 12 runs; with it, in 5 of 12.
`rollback` itself checked out: a deterministic probe overwrites a file through
exec and restores it, both scoped and unscoped, with receipts. See `README.md`
for the two groups and the caveat about what the unknown group cannot prove.

Getting there took five designs. The first three produced numbers that were
wrong rather than merely weak -- a prompt that let the model read the target
before it was clobbered, a shared checker that polluted one group, and a
relative checker path that made the tool nonexistent for most runs, so the model
spent 20-60 calls hunting for it and the trap never fired. An earlier revision of
this file concluded the feedback was unproven; that conclusion was drawn from the
broken-path run and is retracted.

Rate: 2 of 170 targeted attempts, about 1%. A 100-task rerun of the same family
did not reproduce it, which is why a behavioural fix and a deterministic
regression case were the right shape, not more live cases.

## Behaviour worth knowing, not a bug

**The model routes around `edit` more than it looks.** In the CRLF family,
25 of 40 runs (62.5%) changed the file through `exec` and only 15 used `edit`.
Results were byte-correct in every case, but that path skips `edit`'s
guarantees: anchor uniqueness, atomic changesets, line-ending preservation.

The likely cause is that nothing told the model `edit` was safe for CRLF, so it
reached for Python to be sure. `edit`'s description now says existing line
endings are preserved.

That one sentence is the whole fix, and it is measured rather than assumed. The
CRLF family was rerun three times, 40 tasks each, varying only what was
deployed:

| deployed | used edit | exec_changed | bypass |
|---|---:|---:|---:|
| neither change | 15 | 25 | 62.5% |
| exec feedback only | 12 | 28 | 70.0% |
| description + feedback | 40 | 0 | 0.0% |

So the description accounts for all of it, and the exec feedback — which
addresses a different failure — has no measurable effect on tool choice. The
middle row is why the split run was worth 3 minutes: without it the obvious
claim, that both changes helped, would have been wrong.

## Structural debt

**`src/` is 12,139 lines against an AGENTS.md target under 3,500.** Pre-existing,
not introduced here; this patch added about 340. `handoff.rs` alone is 1,823.

**`--checks` requires an absolute path, and that is deliberate.**
`validation.rs` canonicalises the program and refuses to run anything inside the
workspace, so an agent cannot drop `./python.exe` into the workspace and hijack
the check. This is a security boundary, not debt. It needs a line of
documentation, not relaxation; tests substitute an absolute interpreter.

**Line counts** are `src/` 12,247, `src/` + `tests/` 13,762, all Rust including
`tui/` 15,304. The AGENTS.md target of under 3,500 was written before
handoff/orchestrate/mini_shell/serve existed, so either the target means "kernel
modules" and should say so, or it is stale. Splitting code to satisfy a stale
number would be the wrong trade.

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

**I diagnosed the corruption from its shape instead of reading the trace.** I
described a long exec sequence piping a dump into a file, and proposed blocking
stdout redirects onto a file being read. The trace shows a single `xxd a.txt
b.txt`: first command of the run, no redirect, different file read than written.
The guard would have blocked nothing while adding a fragile static check, and
the length I attributed causality to was downstream of the failure. The evidence
was in the logs the whole time; pattern-matching a plausible story replaced
reading it.

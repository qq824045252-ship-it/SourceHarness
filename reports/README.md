# Test run reports

Checked-in evidence for the two evaluation layers. Both are reproducible; these
files are the output of the runs described by the commit history, kept so a
reviewer does not have to burn an hour of model calls to see the numbers.

## `deterministic-1000/results.json`

The scripted corpus (`scripts/harness_task_corpus.py`). A mock gateway replays
one tool call per turn, so the tool layer and the projected event tree are
fully determined.

- 1000 tasks, **1000 passed**
- Asserts tool name, status, error code, `workspace_changed`, whether a
  checkpoint was recorded, the `user_checkpoint` count, the timeline node
  sequence, and the resulting files.

```bash
python -B scripts/eval_tool_event_tree.py --exe target/debug/source_harness --workers 6
```

## `live-1000/results.json`

The live corpus (`scripts/live_task_corpus.py`). A real model receives a
natural-language instruction, 16 families, 5-way parallelism, 3 retries for
transport faults.

- 1000 tasks, **998 passed**
- 3 tasks needed a retry (`attempts: 2`); every retry succeeded, so no transport
  fault is counted as a failure.
- Graded on the exact workspace afterwards plus the projected timeline, never
  on which tools the model chose.

```bash
python -B scripts/eval_live_tasks.py --exe target/debug/source_harness \
    --corpus scripts/live_tasks.jsonl --workers 5 --retries 3
```

### The two failures

`LV-MULTI-0021` and `LV-MULTI-0059`, both multi-file updates. The expected
content of `b.txt` was `tag=v22\n` and `tag=v60\n`; the agent wrote a hex dump
into the file instead:

```
00000000: 7461 673d 7632 320a                      tag=v22.\n
```

Both runs used roughly a dozen `exec` calls to verify bytes and then a final
`edit`. The agent overwrote the target with the diagnostic dump it had just
produced. That is a real destructive-verification defect, reproducible in
about 3% of the multi-file family, not a harness artefact. Worth fixing before
trusting the agent on multi-file work: a verification step must never be able
to become the file's new contents.

Note that the earlier run (before retries existed) failed differently: five
transport faults and one dropped trailing newline. Those were transient and
all passed on immediate retry, which is why the runner now retries only runs
that never reached a verdict.

## `live-multifile-100/results.json`

A targeted rerun of the family that failed, 100 new tasks
(`scripts/live_multifile_corpus.py`): tag bumps, key/value changes, renames,
three-file updates and mixed CRLF/LF updates.

- 100 tasks, **100 passed**, none needed a retry
- Tool use was ordinary: at most 7 calls per run, 43 exec calls in total

So the defect did not reproduce in 100 attempts. Combined with the first run it
is about 2 in 170, roughly 1%. The two failures share a signature the passing
runs never showed: an unusually long tool sequence (9 and 16 calls, mostly
exec) in which the agent piped a byte dump into the file it was inspecting,
`b.txt` became the dump, and the final answer then claimed the file had always
been a hex dump. That is silent corruption plus a fabricated explanation, not a
mere wrong edit, and it is worth a guard: an exec whose stdout is redirected
onto a file it also reads should be refused or at least surfaced in the event
tree.

That diagnosis was later corrected; see `FINDINGS.md`. The command was a single
`xxd a.txt b.txt` on the first turn, and the fix is to report the changed paths
in the exec result.

## `live-crlf-nodesc/` and `live-crlf-after/`

Two 40-task reruns of the CRLF family, used to attribute the drop in `exec`
bypass rather than assume it. Only what was deployed differs:

| deployed | used edit | exec_changed | bypass |
|---|---:|---:|---:|
| neither change (`live-1000` baseline) | 15 | 25 | 62.5% |
| exec feedback only (`live-crlf-nodesc`) | 12 | 28 | 70.0% |
| description + feedback (`live-crlf-after`) | 40 | 0 | 0.0% |

All three runs passed 40/40; only the route changed. The description sentence is
the entire cause, and the exec feedback does not affect tool choice.

## `live-rollback-baseline/` and `live-rollback-feedback/`

A closed-loop A/B for the exec feedback: 12 tasks, each run against both a
baseline binary (feedback line removed, verified by 0/3 on the `tool_feedback`
group) and the current one. The checker lives outside the workspace so the model
cannot read its source, and it prints nothing.

`clobber-known`: the prompt states the clobbered file's content, so the model can
rebuild it. `clobber-unknown`: the checker clobbers `audit.log` as a side effect,
a file the prompt never names, so its original bytes cannot be reconstructed --
only `rollback` restores them.

| group | baseline recovered | feedback recovered |
|---|---:|---:|
| clobber-known | 6/6 | 6/6 |
| clobber-unknown | 2/6 | 1/6 |

**This does not confirm the feedback.** The known group does not discriminate at
all, and the unknown group is, if anything, slightly worse under the feedback.
The trajectories explain why: 22-59 tool calls per run, heavy exec thrash, and
`a.txt` often ending unchanged after an edit was applied and then lost. `rollback`
appears in 3/6 baseline and 1/6 feedback runs -- the model is not
reliably connecting "Workspace changed: audit.log." to "undo this".

Three earlier designs were discarded along the way, and they are worth naming
because each looked fine until the data disagreed:

1. Asking the model to compare two named files let it `read` both first, so it
   already knew the original bytes and could rewrite instead of rolling back.
2. A single shared checker for both groups silently changed the known group's
   behaviour and polluted its result with an extra file.
3. With n=6 per cell and 20-60 call trajectories, the variance swamps the
   effect being measured.

So the honest state is: the mechanism is proven deterministically, its live
benefit is unproven, and a decisive experiment needs larger cells and a task that
does not let the model reconstruct the lost bytes.

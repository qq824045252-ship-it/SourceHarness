"""Deterministic 1000-task corpus for tool-call and event-tree testing.

Every task drives the real ``source_harness`` binary through a scripted model
gateway: the gateway replays ``script`` one tool call per turn, so the tool
execution and the resulting event tree are deterministic and offline. Each
task records what the wire events and the projected timeline must look like.

Expectations encode behaviour verified against the real binary, not assumed:

* ``read`` never checkpoints and never adds a timeline node, even on success.
* ``exec`` with a zero exit keeps its checkpoint; a non-zero exit or timeout
  still checkpoints and adds ``exec_fail``.
* ``validate`` reports ``status: ok`` for a failing check too -- pass/fail is
  only visible in the timeline, so it is asserted there.
* ``rollback`` with ``dry_run`` checkpoints nothing and adds no node; a real
  rollback records the restored file as an extra ``edit`` node before
  ``rollback``.

Run ``python -B scripts/harness_task_corpus.py --out scripts/harness_tasks.jsonl``
to materialise the corpus, or import ``tasks()`` directly.
"""

import json
from pathlib import Path

TOTAL = 1000
PYTHON = "@python"  # the runner substitutes an absolute interpreter path

PASS_CHECK = {"acceptance": {"program": PYTHON, "args": ["-c", "import sys; sys.exit(0)"]}}
FAIL_CHECK = {"acceptance": {"program": PYTHON, "args": ["-c", "import sys; sys.exit(1)"]}}

OK = {"status": "ok", "error_code": None}


def err(code):
    return {"status": "error", "error_code": code}


def call(name, expect, workspace_changed=False, checkpoint=True):
    return {
        "name": name,
        "status": expect["status"],
        "error_code": expect["error_code"],
        "workspace_changed": workspace_changed,
        "checkpoints": checkpoint,
    }


def task(tid, group, tool, title, seed, script, calls, timeline, *, checks=None,
         files=None, note="", result_contains=(), result_not_contains=()):
    return {
        "id": tid,
        "group": group,
        "tool": tool,
        "title": title,
        "note": note,
        "seed": seed,
        "checks": checks,
        "script": script,
        "expect": {
            "tool_calls": calls,
            "timeline_kinds": timeline,
            "epochs": 1,
            "user_checkpoints": 1,
            "files": files or {},
            "result_contains": list(result_contains),
            "result_not_contains": list(result_not_contains),
        },
    }


def py(code):
    return ["python", "-c", code]


# ---------------------------------------------------------------- exec

def exec_basic():
    out = []
    quiet = [
        ("echo", {"command": "echo hello"}),
        ("python", {"argv": py("print('hello')")}),
        ("stdin", {"argv": [PYTHON, "-"], "stdin": "print('piped')"}),
        ("true", {"argv": [PYTHON, "-c", "pass"]}),
        ("listdir", {"argv": py("import os; print(sorted(os.listdir('.')))")}),
    ]
    kinds = ["echo", "python", "stdin", "true", "listdir"]
    for i in range(70):
        label, args = quiet[i % len(quiet)]
        seed = {"a.txt": f"alpha {i}\n"}
        out.append(task(
            f"EXEC-OK-{i:04d}", "exec_basic", "exec",
            f"exec {kinds[i % len(kinds)]} exits 0 without touching the workspace ({i})",
            seed, [{"name": "exec", "args": args}],
            [call("exec", OK, workspace_changed=False)],
            ["run_start", "exec_ok"],
            note="A zero-exit command that rewrites nothing yields exec_ok, not exec_changed.",
        ))
    mutate = [
        ("python-write", py("open('made.txt','w').write('x')"), "made.txt"),
        ("python-touch", py("open('touched.txt','a').close()"), "touched.txt"),
    ]
    for i in range(50):
        label, args, made = mutate[i % len(mutate)]
        out.append(task(
            f"EXEC-MUT-{i:04d}", "exec_basic", "exec",
            f"exec {label} changes the workspace revision ({i})",
            {"a.txt": f"alpha {i}\n"},
            [{"name": "exec", "args": {"argv": args}}],
            [call("exec", OK, workspace_changed=True)],
            ["run_start", "exec_changed"],
            files={made: "x"} if made.endswith(".txt") and "write" in label else {},
            note="A revision change is what separates exec_changed from exec_ok.",
        ))
    return out


def exec_failure():
    out = []
    for i in range(30):
        code = 1 + (i % 7)
        out.append(task(
            f"EXEC-EXIT-{i:04d}", "exec_failure", "exec",
            f"exec exits {code} and still checkpoints the run ({i})",
            {"a.txt": f"alpha {i}\n"},
            [{"name": "exec", "args": {"argv": [PYTHON, "-c", f"raise SystemExit({code})"]}}],
            [call("exec", err("EXEC_FAILED"), workspace_changed=False)],
            ["run_start", "exec_fail"],
            note="A failing command still produces a checkpoint and an exec_fail node.",
        ))
    for i in range(20):
        out.append(task(
            f"EXEC-MISS-{i:04d}", "exec_failure", "exec",
            f"exec of a missing program is rejected without a checkpoint ({i})",
            {"a.txt": f"alpha {i}\n"},
            [{"name": "exec", "args": {"argv": [f"no_such_program_{i}"]}}],
            [call("exec", err("EXEC_UNAVAILABLE"), checkpoint=False)],
            ["run_start"],
            note="Spawning never happened, so nothing is checkpointed and no node appears.",
        ))
    for i in range(15):
        out.append(task(
            f"EXEC-TIMEOUT-{i:04d}", "exec_failure", "exec",
            f"exec timeout kills the run and records exec_fail ({i})",
            {"a.txt": f"alpha {i}\n"},
            [{"name": "exec", "args": {
                "argv": [PYTHON, "-c", "import time; time.sleep(30)"],
                "timeout_seconds": 1}}],
            [call("exec", err("EXEC_TIMEOUT"), workspace_changed=False)],
            ["run_start", "exec_fail"],
            note="A timeout checkpoints like any other completed exec.",
        ))
    for i in range(15):
        out.append(task(
            f"EXEC-ARGS-{i:04d}", "exec_failure", "exec",
            f"exec with neither argv nor command is rejected ({i})",
            {"a.txt": f"alpha {i}\n"},
            [{"name": "exec", "args": {"timeout_seconds": 5}}],
            [call("exec", err("INVALID_ARGUMENT"), checkpoint=False)],
            ["run_start"],
            note="Argument validation happens before any process is spawned.",
        ))
    return out


# ---------------------------------------------------------------- read

def read_file():
    out = []
    bodies = [
        ("plain", "alpha beta\ngamma delta\n"),
        ("cjk", "配置项=超时\n重试=2\n"),
        ("crlf", "one\r\ntwo\r\n"),
        ("empty", ""),
        ("one-line", "single line without newline"),
    ]
    for i in range(70):
        label, body = bodies[i % len(bodies)]
        out.append(task(
            f"READ-FILE-{i:04d}", "read_file", "read",
            f"read a {label} file returns ok and touches nothing ({i})",
            {"data.txt": body},
            [{"name": "read", "args": {"path": "data.txt"}}],
            [call("read", OK, checkpoint=False)],
            ["run_start"],
            note="read never checkpoints and never adds a timeline node.",
        ))
    for i in range(40):
        body = "".join(f"line {n}\n" for n in range(1, 21))
        start = 1 + (i % 10)
        out.append(task(
            f"READ-RANGE-{i:04d}", "read_file", "read",
            f"read lines {start}-{start + 3} of a 20-line file ({i})",
            {"long.txt": body},
            [{"name": "read", "args": {"path": "long.txt", "start_line": start,
                                       "end_line": start + 3}}],
            [call("read", OK, checkpoint=False)],
            ["run_start"],
            note="Range bounds narrow the payload without changing the event tree.",
        ))
    return out


def read_search():
    out = []
    for i in range(40):
        out.append(task(
            f"READ-SEARCH-{i:04d}", "read_search", "read",
            f"pattern search across a directory ({i})",
            {"src/a.txt": f"needle {i}\n", "src/b.txt": "other\n"},
            [{"name": "read", "args": {"path": "src", "pattern": "needle"}}],
            [call("read", OK, checkpoint=False)],
            ["run_start"],
            note="Directory search returns matches without any workspace write.",
        ))
    for i in range(30):
        out.append(task(
            f"READ-REGEX-{i:04d}", "read_search", "read",
            f"regex search finds numbered hits ({i})",
            {"log.txt": "".join(f"item{n}\n" for n in range(1, 11))},
            [{"name": "read", "args": {"path": "log.txt", "pattern": r"item\d+", "regex": True}}],
            [call("read", OK, checkpoint=False)],
            ["run_start"],
            note="regex=true switches the matcher, not the event shape.",
        ))
    return out


def read_batch():
    out = []
    for i in range(30):
        files = {f"f{n}.txt": f"body {n}\n" for n in range(1, 6)}
        paths = [f"f{n}.txt" for n in range(1, 1 + (i % 5) + 1)]
        out.append(task(
            f"READ-BATCH-{i:04d}", "read_batch", "read",
            f"batch read of {len(paths)} existing files ({i})",
            files,
            [{"name": "read", "args": {"paths": paths}}],
            [call("read", OK, checkpoint=False)],
            ["run_start"],
            note="A batch is one tool call regardless of how many files it touches.",
        ))
    for i in range(10):
        out.append(task(
            f"READ-BATCH-MISS-{i:04d}", "read_batch", "read",
            f"batch read succeeds while one member is missing ({i})",
            {"f1.txt": "body\n"},
            [{"name": "read", "args": {"paths": ["f1.txt", "gone.txt"]}}],
            [call("read", OK, checkpoint=False)],
            ["run_start"],
            note="A partial batch is still ok; only an all-missing batch fails.",
        ))
    return out


def read_errors():
    out = []
    for i in range(10):
        out.append(task(
            f"READ-ERR-MISS-{i:04d}", "read_errors", "read",
            f"read a missing file fails with FILE_NOT_FOUND ({i})",
            {"a.txt": "alpha\n"},
            [{"name": "read", "args": {"path": f"absent_{i}.txt"}}],
            [call("read", err("FILE_NOT_FOUND"), checkpoint=False)],
            ["run_start"],
            note="A rejected read leaves the event tree with only the run checkpoint.",
        ))
    for i in range(8):
        out.append(task(
            f"READ-ERR-PATH-{i:04d}", "read_errors", "read",
            f"read rejects a path escaping the workspace ({i})",
            {"a.txt": "alpha\n"},
            [{"name": "read", "args": {"path": "../../etc/passwd"}}],
            [call("read", err("INVALID_PATH"), checkpoint=False)],
            ["run_start"],
            note="Workspace containment is enforced before the filesystem is touched.",
        ))
    for i in range(6):
        out.append(task(
            f"READ-ERR-REF-{i:04d}", "read_errors", "read",
            f"read of an unknown result_ref fails ({i})",
            {"a.txt": "alpha\n"},
            [{"name": "read", "args": {"result_ref": f"r{900 + i}"}}],
            [call("read", err("RESULT_NOT_FOUND"), checkpoint=False)],
            ["run_start"],
        ))
    for i in range(6):
        out.append(task(
            f"READ-ERR-BATCH-{i:04d}", "read_errors", "read",
            f"batch read where every member is missing fails ({i})",
            {"a.txt": "alpha\n"},
            [{"name": "read", "args": {"paths": [f"x{i}.txt", f"y{i}.txt"]}}],
            [call("read", err("READ_BATCH_FAILED"), checkpoint=False)],
            ["run_start"],
            note="The batch failure code differs from the single-file one.",
        ))
    return out


# ---------------------------------------------------------------- edit / write

def edit_single():
    out = []
    for i in range(70):
        out.append(task(
            f"EDIT-OK-{i:04d}", "edit_single", "edit",
            f"exact single replacement lands and checkpoints ({i})",
            {"a.txt": f"alpha {i} beta\n"},
            [{"name": "edit", "args": {"path": "a.txt", "changes": [
                {"old_text": f"alpha {i}", "new_text": f"ALPHA {i}"}]}}],
            [call("edit", OK, workspace_changed=True)],
            ["run_start", "edit"],
            files={"a.txt": f"ALPHA {i} beta\n"},
            note="A successful edit changes the revision and adds one edit node.",
        ))
    for i in range(20):
        out.append(task(
            f"EDIT-MULTI-{i:04d}", "edit_single", "edit",
            f"two non-overlapping replacements in one call ({i})",
            {"a.txt": "one two three\n"},
            [{"name": "edit", "args": {"path": "a.txt", "changes": [
                {"old_text": "one", "new_text": "1"},
                {"old_text": "three", "new_text": "3"}]}}],
            [call("edit", OK, workspace_changed=True)],
            ["run_start", "edit"],
            files={"a.txt": "1 two 3\n"},
            note="Several replacements in one call are still one edit node.",
        ))
    for i in range(20):
        out.append(task(
            f"EDIT-CRLF-{i:04d}", "edit_single", "edit",
            f"edit preserves CRLF line endings ({i})",
            {"win.txt": "one\r\ntwo\r\n"},
            [{"name": "edit", "args": {"path": "win.txt", "changes": [
                {"old_text": "two", "new_text": f"TWO{i}"}]}}],
            [call("edit", OK, workspace_changed=True)],
            ["run_start", "edit"],
            note="Line-ending preservation must not change the event shape.",
        ))
    return out


def edit_changeset():
    out = []
    for i in range(50):
        out.append(task(
            f"EDIT-TX-{i:04d}", "edit_changeset", "edit",
            f"atomic multi-file changeset writes {2 + i % 2} files ({i})",
            {"a.txt": "alpha\n", "b.txt": "beta\n"},
            [{"name": "edit", "args": {"files": [
                {"path": "a.txt", "changes": [{"old_text": "alpha", "new_text": f"A{i}"}]},
                {"path": "b.txt", "changes": [{"old_text": "beta", "new_text": f"B{i}"}]}]}}],
            [call("edit", OK, workspace_changed=True)],
            ["run_start", "edit"],
            files={"a.txt": f"A{i}\n", "b.txt": f"B{i}\n"},
            note="A changeset collapses to a single edit node with a file count.",
        ))
    return out


def edit_errors():
    out = []
    cases = [
        ("TEXT_NOT_FOUND", "old_text absent"),
        ("AMBIGUOUS_MATCH", "old_text occurs twice"),
        ("NO_OP_EDIT", "old_text equals new_text"),
        ("EMPTY_EDIT", "no changes supplied"),
    ]
    for i in range(60):
        code, why = cases[i % len(cases)]
        if code == "TEXT_NOT_FOUND":
            seed, changes = {"a.txt": "alpha\n"}, [{"old_text": "missing", "new_text": "x"}]
        elif code == "AMBIGUOUS_MATCH":
            seed, changes = {"a.txt": "x and x\n"}, [{"old_text": "x", "new_text": "y"}]
        elif code == "NO_OP_EDIT":
            seed, changes = {"a.txt": "alpha\n"}, [{"old_text": "alpha", "new_text": "alpha"}]
        else:
            seed, changes = {"a.txt": "alpha\n"}, []
        out.append(task(
            f"EDIT-ERR-{i:04d}", "edit_errors", "edit",
            f"edit rejected: {why} ({code}) ({i})",
            seed,
            [{"name": "edit", "args": {"path": "a.txt", "changes": changes}}],
            [call("edit", err(code), workspace_changed=False, checkpoint=False)],
            ["run_start"],
            note="A rejected edit must not checkpoint or add a node.",
        ))
    return out


def write_group():
    out = []
    for i in range(60):
        nested = i % 3 == 0
        path = f"deep/nest/out{i}.txt" if nested else f"out{i}.txt"
        body = "" if i % 7 == 0 else f"payload {i}\n"
        out.append(task(
            f"WRITE-{i:04d}", "write", "write",
            f"write {'creates nested parents' if nested else 'creates a file'} ({i})",
            {"seed.txt": "seed\n"},
            [{"name": "write", "args": {"path": path, "content": body}}],
            [call("write", OK, workspace_changed=True)],
            ["run_start", "edit"],
            files={path: body},
            note="write reuses the edit node; it is not a separate node kind.",
        ))
    return out


# ---------------------------------------------------------------- validate / rollback

def validate_group():
    out = []
    for i in range(25):
        out.append(task(
            f"VALID-PASS-{i:04d}", "validate", "validate",
            f"passing configured check adds valid_pass ({i})",
            {"a.txt": f"alpha {i}\n"},
            [{"name": "validate", "args": {}}],
            [call("validate", OK, workspace_changed=False, checkpoint=True)],
            ["run_start", "valid_pass"],
            checks=PASS_CHECK,
            note="A passing validate reports status ok and a valid_pass node.",
        ))
    for i in range(15):
        out.append(task(
            f"VALID-FAIL-{i:04d}", "validate", "validate",
            f"failing check stays status ok but adds valid_fail ({i})",
            {"a.txt": f"alpha {i}\n"},
            [{"name": "validate", "args": {}}],
            [call("validate", OK, workspace_changed=False, checkpoint=True)],
            ["run_start", "valid_fail"],
            checks=FAIL_CHECK,
            note="Pass/fail is only visible in the timeline, not in the tool status.",
        ))
    for i in range(5):
        out.append(task(
            f"VALID-UNKNOWN-{i:04d}", "validate", "validate",
            f"validate names a check that is not configured ({i})",
            {"a.txt": "alpha\n"},
            [{"name": "validate", "args": {"check": f"nope{i}"}}],
            [call("validate", err("UNKNOWN_CHECK"), checkpoint=False)],
            ["run_start"],
            checks=PASS_CHECK,
        ))
    for i in range(5):
        out.append(task(
            f"VALID-NONE-{i:04d}", "validate", "validate",
            f"validate without any configured checks ({i})",
            {"a.txt": "alpha\n"},
            [{"name": "validate", "args": {}}],
            [call("validate", err("NO_CHECKS"), checkpoint=False)],
            ["run_start"],
            checks=None,
        ))
    return out


def rollback_group():
    out = []
    for i in range(25):
        out.append(task(
            f"ROLLBACK-{i:04d}", "rollback", "rollback",
            f"real rollback restores the file and records its own edit node ({i})",
            {"a.txt": f"alpha {i}\n"},
            [{"name": "edit", "args": {"path": "a.txt", "changes": [
                {"old_text": f"alpha {i}", "new_text": f"BETA {i}"}]}},
             {"name": "rollback", "args": {}}],
            [call("edit", OK, workspace_changed=True),
             call("rollback", OK, workspace_changed=True, checkpoint=True)],
            ["run_start", "edit", "edit", "rollback"],
            files={"a.txt": f"alpha {i}\n"},
            note="The restore is recorded as an edit receipt, then the rollback node.",
        ))
    for i in range(15):
        out.append(task(
            f"ROLLBACK-DRY-{i:04d}", "rollback", "rollback",
            f"dry-run rollback previews without touching anything ({i})",
            {"a.txt": f"alpha {i}\n"},
            [{"name": "edit", "args": {"path": "a.txt", "changes": [
                {"old_text": f"alpha {i}", "new_text": f"BETA {i}"}]}},
             {"name": "rollback", "args": {"dry_run": True}}],
            [call("edit", OK, workspace_changed=True),
             call("rollback", OK, workspace_changed=False, checkpoint=False)],
            ["run_start", "edit"],
            files={"a.txt": f"BETA {i}\n"},
            note="dry_run leaves no receipt, no node, and no checkpoint.",
        ))
    for i in range(10):
        out.append(task(
            f"ROLLBACK-PATH-{i:04d}", "rollback", "rollback",
            f"rollback restricted to one path ({i})",
            {"a.txt": f"alpha {i}\n", "b.txt": "beta\n"},
            [{"name": "edit", "args": {"files": [
                {"path": "a.txt", "changes": [{"old_text": f"alpha {i}", "new_text": f"A{i}"}]},
                {"path": "b.txt", "changes": [{"old_text": "beta", "new_text": f"B{i}"}]}]}},
             {"name": "rollback", "args": {"paths": ["a.txt"]}}],
            [call("edit", OK, workspace_changed=True),
             call("rollback", OK, workspace_changed=True, checkpoint=True)],
            ["run_start", "edit", "edit", "rollback"],
            note="A scoped rollback restores just that path and still checkpoints.",
        ))
    return out


# ---------------------------------------------------------------- chains / protocol

def chains():
    out = []
    plans = [
        ([("edit", {"path": "a.txt", "changes": [{"old_text": "alpha", "new_text": "A"}]}),
          ("read", {"path": "a.txt"})],
         ["run_start", "edit"],
         [call("edit", OK, workspace_changed=True), call("read", OK, checkpoint=False)]),
        ([("edit", {"path": "a.txt", "changes": [{"old_text": "alpha", "new_text": "A"}]}),
          ("exec", {"argv": py("print('checked')")})],
         ["run_start", "edit", "exec_ok"],
         [call("edit", OK, workspace_changed=True), call("exec", OK, workspace_changed=False)]),
        ([("write", {"path": "n.txt", "content": "x\n"}),
          ("exec", {"argv": py("open('m.txt','w').write('y')")})],
         ["run_start", "edit", "exec_changed"],
         [call("write", OK, workspace_changed=True), call("exec", OK, workspace_changed=True)]),
        ([("read", {"path": "a.txt"}),
          ("edit", {"path": "a.txt", "changes": [{"old_text": "alpha", "new_text": "A"}]}),
          ("read", {"path": "a.txt"})],
         ["run_start", "edit"],
         [call("read", OK, checkpoint=False), call("edit", OK, workspace_changed=True),
          call("read", OK, checkpoint=False)]),
        ([("edit", {"path": "a.txt", "changes": [{"old_text": "absent", "new_text": "x"}]}),
          ("read", {"path": "a.txt"})],
         ["run_start"],
         [call("edit", err("TEXT_NOT_FOUND"), checkpoint=False), call("read", OK, checkpoint=False)]),
        ([("exec", {"argv": [PYTHON, "-c", "raise SystemExit(2)"]}),
          ("read", {"path": "a.txt"})],
         ["run_start", "exec_fail"],
         [call("exec", err("EXEC_FAILED")), call("read", OK, checkpoint=False)]),
    ]
    for i in range(84):
        steps, timeline, calls = plans[i % len(plans)]
        script = [{"name": n, "args": a} for n, a in steps]
        out.append(task(
            f"CHAIN-{i:04d}", "chains", steps[0][0],
            f"{len(steps)}-step chain: " + " -> ".join(n for n, _ in steps) + f" ({i})",
            {"a.txt": "alpha\n"},
            script, calls, timeline,
            note="Chained calls must keep their order and their own node kinds.",
        ))
    return out


def tool_feedback():
    """An exec that writes without being asked must say so in its result.

    The model cannot tell a silent overwrite from the file's real content: in
    the live run it dumped a.txt onto b.txt with ``xxd a.txt b.txt``, then
    treated the dump as b.txt's original bytes. The result text is therefore
    asserted, not just the workspace revision.
    """
    out = []
    for i in range(3):
        out.append(task(
            f"FEEDBACK-WRITE-{i:03d}", "tool_feedback", "exec",
            f"exec rewrites b.txt while only a.txt was read ({i})",
            {"a.txt": f"alpha {i}\n"},
            [{"name": "exec", "args": {"argv": [PYTHON, "-c",
                "import pathlib;pathlib.Path('b.txt').write_bytes("
                "pathlib.Path('a.txt').read_bytes())"]}}],
            [call("exec", OK, workspace_changed=True)],
            ["run_start", "exec_changed"],
            files={"a.txt": f"alpha {i}\n", "b.txt": f"alpha {i}\n"},
            result_contains=["Workspace changed: b.txt"],
            note="Without the line, the overwrite reads as the file's real content.",
        ))
    out.append(task(
        "FEEDBACK-CREATE-000", "tool_feedback", "exec",
        "exec creating a file names that file in the result",
        {"seed.txt": "seed\n"},
        [{"name": "exec", "args": {"argv": [PYTHON, "-c",
            "import pathlib;pathlib.Path('generated.txt').write_bytes(b'x\\n')"]}}],
        [call("exec", OK, workspace_changed=True)],
        ["run_start", "exec_changed"],
        files={"seed.txt": "seed\n", "generated.txt": "x\n"},
        result_contains=["Workspace changed: generated.txt"],
    ))
    out.append(task(
        "FEEDBACK-QUIET-000", "tool_feedback", "exec",
        "a read-only exec must not claim a workspace change",
        {"a.txt": "alpha\n"},
        [{"name": "exec", "args": {"argv": py("print(open('a.txt').read())")}}],
        [call("exec", OK, workspace_changed=False)],
        ["run_start", "exec_ok"],
        files={"a.txt": "alpha\n"},
        result_not_contains=["Workspace changed"],
        note="A false positive would teach the model to distrust the line.",
    ))
    out.append(task(
        "FEEDBACK-OVERFLOW-000", "tool_feedback", "exec",
        "an exec touching many files reports how many were hidden",
        {"seed.txt": "seed\n"},
        [{"name": "exec", "args": {"argv": [PYTHON, "-c",
            "import pathlib;[pathlib.Path(f'f{n}.txt').write_bytes(b'x\\n') "
            "for n in range(8)]"]}}],
        [call("exec", OK, workspace_changed=True)],
        ["run_start", "exec_changed"],
        files={"seed.txt": "seed\n", **{f"f{n}.txt": "x\n" for n in range(8)}},
        result_contains=["(+2 more)"],
        note="Truncating silently would hide that 2 more files also changed.",
    ))
    return out


def protocol_events():
    out = []
    for i in range(80):
        edit_step = ("edit", {"path": "a.txt",
                              "changes": [{"old_text": "alpha", "new_text": f"A{i}"}]})
        patterns = [
            [("read", {"path": "a.txt"})],
            [("read", {"path": "a.txt"}), ("read", {"path": "a.txt"})],
            [edit_step],
            [edit_step, ("read", {"path": "a.txt"})],
        ]
        steps = patterns[i % len(patterns)]
        script = [{"name": n, "args": a} for n, a in steps]
        calls, timeline = [], ["run_start"]
        for n, _ in steps:
            if n == "read":
                calls.append(call("read", OK, checkpoint=False))
            else:
                calls.append(call("edit", OK, workspace_changed=True))
                timeline.append("edit")
        out.append(task(
            f"PROTO-{i:04d}", "protocol_events", steps[0][0],
            f"wire protocol: checkpoint link and run checkpoint for {len(steps)} call(s) ({i})",
            {"a.txt": "alpha\n"},
            script, calls, timeline,
            note="Every run emits exactly one user_checkpoint; reads never checkpoint.",
        ))
    return out


GROUPS = [
    ("exec_basic", exec_basic, 120),
    ("exec_failure", exec_failure, 80),
    ("read_file", read_file, 110),
    ("read_search", read_search, 70),
    ("read_batch", read_batch, 40),
    ("read_errors", read_errors, 30),
    ("edit_single", edit_single, 110),
    ("edit_changeset", edit_changeset, 50),
    ("edit_errors", edit_errors, 60),
    ("write", write_group, 60),
    ("validate", validate_group, 50),
    ("rollback", rollback_group, 50),
    ("chains", chains, 84),
    ("tool_feedback", tool_feedback, 6),
    ("protocol_events", protocol_events, 80),
]


def tasks():
    out = []
    for name, fn, expected in GROUPS:
        produced = fn()
        assert len(produced) == expected, f"{name}: {len(produced)} != {expected}"
        out.extend(produced)
    ids = [t["id"] for t in out]
    assert len(ids) == len(set(ids)), "duplicate task ids"
    assert len(out) == TOTAL, f"corpus is {len(out)}, expected {TOTAL}"
    return out


def main():
    import argparse

    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", type=Path, default=Path("scripts/harness_tasks.jsonl"))
    args = ap.parse_args()
    corpus = tasks()
    args.out.parent.mkdir(parents=True, exist_ok=True)
    with args.out.open("w", encoding="utf-8", newline="\n") as fh:
        for t in corpus:
            fh.write(json.dumps(t, ensure_ascii=False, sort_keys=True) + "\n")
    groups = {}
    for t in corpus:
        groups[t["group"]] = groups.get(t["group"], 0) + 1
    print(f"wrote {len(corpus)} tasks to {args.out}")
    for name, count in sorted(groups.items()):
        print(f"  {name:18s} {count:5d}")


if __name__ == "__main__":
    main()

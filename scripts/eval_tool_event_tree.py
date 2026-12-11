"""Execute the tool-call / event-tree corpus against the real binary.

Each task seeds a throwaway workspace, replays a scripted model gateway (one
tool call per turn, so tool execution is deterministic), runs ``source_harness
agent``, then asserts:

* the wire ``tool_call`` events: name, status, error code, workspace_changed,
  and whether a checkpoint was recorded;
* that exactly one ``user_checkpoint`` is emitted per run;
* the projected event tree re-read from the finished journal on disk:
  epoch count and the ordered timeline node kinds;
* the resulting workspace files.

Usage:
  python -B scripts/eval_tool_event_tree.py --exe target/debug/source_harness --out ./tmp-tree
"""

import argparse
import json
import os
import shutil
import subprocess
import sys
import threading
from concurrent.futures import ThreadPoolExecutor
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from eval_exe import stage_exe


def make_handler(script, capture_path=None):
    """One scripted gateway per task, so parallel workers never share state.

    When ``capture_path`` is given, every request body is appended to it so a
    task can assert on the text the model actually received.
    """
    state = {"idx": 0}

    class Handler(BaseHTTPRequestHandler):
        def log_message(self, *a):
            pass

        def do_POST(self):
            n = int(self.headers.get("Content-Length") or 0)
            raw = self.rfile.read(n)
            if capture_path is not None:
                with open(capture_path, "ab") as fh:
                    fh.write(raw + b"\n")
            i = state["idx"]
            state["idx"] += 1
            if i < len(script):
                step = script[i]
                items = [{"type": "function_call", "call_id": f"call_{i}",
                          "name": step["name"], "arguments": json.dumps(step["args"])}]
            else:
                items = [{"type": "message", "role": "assistant",
                          "content": [{"type": "output_text", "text": "done"}]}]
            event = {"type": "response.completed", "response": {
                "output": items,
                "usage": {"input_tokens": 128, "cached_input_tokens": 0,
                          "output_tokens": 16, "total_tokens": 144}}}
            payload = ("data: " + json.dumps(event) + "\n\n").encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(payload)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(payload)

    return Handler


def substitute_checks(checks):
    if not checks:
        return None
    text = json.dumps(checks).replace('"@python"', json.dumps(sys.executable))
    return json.loads(text)


def substitute_script(script):
    """Resolve the portable ``@python`` placeholder to this interpreter."""
    text = json.dumps(script).replace('"@python"', json.dumps(sys.executable))
    return json.loads(text)


def read_events(log):
    if not log.exists():
        return []
    return [json.loads(line) for line in log.read_text(encoding="utf-8").splitlines() if line.strip()]


def read_exact(path):
    """Read text with every newline preserved exactly as on disk.

    Deliberately not `Path.read_text(newline="")`: that keyword only exists on
    Python 3.13+, and CI pins 3.12, where it raises TypeError at the call site.
    `open(..., newline="")` gives the same no-translation read on every version.
    """
    with open(path, "r", encoding="utf-8", newline="") as fh:
        return fh.read()


def write_exact(path, content):
    """Write text without newline translation, for the same reason as `read_exact`."""
    with open(path, "w", encoding="utf-8", newline="") as fh:
        fh.write(content)


def read_timeline(exe, root, session, env):
    """Read the projected timeline straight from the finished journal.

    No daemon, no TCP, no ``server.json``: ``history --timeline`` re-projects the
    same epoch tree the TUI hydrates from ``events.jsonl`` on a cold start.
    """
    proc = subprocess.run([exe, "history", "--root", str(root), "--session", session,
                           "--timeline"], env=env, capture_output=True, timeout=120)
    if proc.returncode != 0:
        return None, f"timeline read failed: {proc.stderr.decode(errors='replace')[:300]}"
    try:
        epochs = json.loads(proc.stdout.decode(errors="replace"))
    except json.JSONDecodeError as err:
        return None, f"timeline JSON invalid: {err}"
    return {
        "epochs": len(epochs),
        "kinds": [c["kind"] for ep in epochs for c in ep["children"]],
    }, None


def run_task(task, exe, out_dir, verify_timeline):
    tid = task["id"]
    root = out_dir / "ws" / tid
    if root.exists():
        shutil.rmtree(root)
    root.mkdir(parents=True)
    for name, content in task["seed"].items():
        path = root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        write_exact(path, content)

    script = substitute_script(task["script"])
    capture = out_dir / "requests" / f"{tid}.jsonl"
    capture.parent.mkdir(parents=True, exist_ok=True)
    if capture.exists():
        capture.unlink()
    server = ThreadingHTTPServer(("127.0.0.1", 0), make_handler(script, capture))
    threading.Thread(target=server.serve_forever, daemon=True).start()
    gateway = f"http://127.0.0.1:{server.server_address[1]}/v1"
    isolated_home = out_dir / ".empty-home"
    isolated_home.mkdir(parents=True, exist_ok=True)
    env = dict(
        os.environ,
        OPENAI_BASE_URL=gateway,
        OPENAI_API_KEY="corpus",
        OPENAI_MODEL="mock",
        SOURCE_HARNESS_HOME=str(isolated_home),
    )

    log = out_dir / "logs" / f"{tid}.jsonl"
    log.parent.mkdir(parents=True, exist_ok=True)
    # The agent appends to --event-log, so reusing an output directory would
    # concatenate this run's events onto the previous one's.
    if log.exists():
        log.unlink()
    args = [exe, "agent", "--root", str(root), "--session", "s",
            "--prompt", "Execute the requested tool call exactly as specified.",
            "--events", "jsonl", "--event-log", str(log),
            "--max-turns", str(len(task["script"]) + 3)]
    checks = substitute_checks(task["checks"])
    if checks:
        checks_file = out_dir / "logs" / f"{tid}.checks.json"
        checks_file.write_text(json.dumps(checks), encoding="utf-8")
        args += ["--checks", str(checks_file)]

    failures = []
    try:
        proc = subprocess.run(args, env=env, capture_output=True, timeout=180)
        if proc.returncode != 0:
            failures.append(f"agent exited {proc.returncode}: "
                            f"{proc.stderr.decode(errors='replace')[:300]}")
    finally:
        server.shutdown()

    events = read_events(log)
    actual_calls = [e for e in events if e.get("event") == "tool_call"]
    expected_calls = task["expect"]["tool_calls"]
    if len(actual_calls) != len(expected_calls):
        failures.append(f"tool_call count {len(actual_calls)} != {len(expected_calls)}")
    for i, (exp, act) in enumerate(zip(expected_calls, actual_calls)):
        for field in ("name", "status", "error_code", "workspace_changed"):
            if act.get(field) != exp[field]:
                failures.append(f"call[{i}].{field} = {act.get(field)!r}, expected {exp[field]!r}")
        has_cp = act.get("checkpoint_seq") is not None
        if has_cp != exp["checkpoints"]:
            failures.append(f"call[{i}].checkpoint_seq present={has_cp}, expected {exp['checkpoints']}")
    checkpoints = sum(1 for e in events if e.get("event") == "user_checkpoint")
    if checkpoints != task["expect"]["user_checkpoints"]:
        failures.append(f"user_checkpoint count {checkpoints} != {task['expect']['user_checkpoints']}")

    for name, content in task["expect"].get("files", {}).items():
        path = root / name
        if not path.exists():
            failures.append(f"expected file {name} missing")
        else:
            actual = read_exact(path)
            if actual != content:
                failures.append(f"file {name} = {actual!r}, expected {content!r}")

    seen = capture.read_text(encoding="utf-8", errors="replace") if capture.exists() else ""
    for needle in task["expect"].get("result_contains", []):
        if needle not in seen:
            failures.append(f"model never received {needle!r}")
    for needle in task["expect"].get("result_not_contains", []):
        if needle in seen:
            failures.append(f"model unexpectedly received {needle!r}")

    if verify_timeline:
        timeline, err = read_timeline(exe, root, "s", env)
        if err:
            failures.append(err)
        else:
            if timeline["kinds"] != task["expect"]["timeline_kinds"]:
                failures.append(f"timeline {timeline['kinds']} != {task['expect']['timeline_kinds']}")
            if timeline["epochs"] != task["expect"]["epochs"]:
                failures.append(f"epochs {timeline['epochs']} != {task['expect']['epochs']}")

    return {"id": tid, "group": task["group"], "failures": failures}


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--exe", default="target/debug/source_harness")
    ap.add_argument("--corpus", type=Path, default=Path("scripts/harness_tasks.jsonl"))
    ap.add_argument("--out", type=Path, default=Path("tmp-tree"))
    ap.add_argument("--filter", default="")
    ap.add_argument("--limit", type=int, default=0)
    ap.add_argument("--workers", type=int, default=1)
    ap.add_argument("--no-timeline", action="store_true")
    args = ap.parse_args()

    exe = str(Path(args.exe).resolve())
    if not Path(exe).exists() and Path(exe + ".exe").exists():
        exe += ".exe"
    if not Path(exe).exists():
        sys.exit(f"binary not found: {exe}")
    exe = str(stage_exe(exe))

    corpus = [json.loads(line) for line in
              args.corpus.read_text(encoding="utf-8").splitlines() if line.strip()]
    selected = [t for t in corpus if not args.filter or args.filter in t["id"]]
    if args.limit:
        selected = selected[:args.limit]
    if not selected:
        sys.exit("no tasks selected")

    args.out.mkdir(parents=True, exist_ok=True)
    verify_timeline = not args.no_timeline
    results = []
    if args.workers > 1:
        with ThreadPoolExecutor(max_workers=args.workers) as pool:
            futures = [pool.submit(run_task, t, exe, args.out, verify_timeline) for t in selected]
            for fut in futures:
                results.append(fut.result())
    else:
        for t in selected:
            results.append(run_task(t, exe, args.out, verify_timeline))

    failed = [r for r in results if r["failures"]]
    for r in failed:
        print(f"FAIL {r['id']}")
        for f in r["failures"][:4]:
            print(f"     {f}")
    groups = {}
    for r in results:
        g = groups.setdefault(r["group"], [0, 0])
        g[0] += 1
        if r["failures"]:
            g[1] += 1
    print(f"\n{len(results) - len(failed)}/{len(results)} tasks passed")
    for name, (total, bad) in sorted(groups.items()):
        print(f"  {name:18s} {total - bad:5d}/{total:<5d}")
    (args.out / "results.json").write_text(json.dumps(results, indent=2), encoding="utf-8")
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()

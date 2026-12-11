"""Live experiment: real process concurrency, real dead-end forks, timeline rollback.

The script measures three things the frozen 200/1000-task corpora do not:

  group one   10 cases   three and two real ``agent`` processes racing on worker
                         workspaces, then concurrent ``worker merge`` calls, with
                         wall-clock overlap, lock contention and automatic
                         ``worker rebase`` recovery.
  group two   10 cases   the same dead-end trajectory cloned into an in-place
                         continuation (A) and a ``branch`` escape (B), so the
                         value of forking is measured from an identical start.
  group three  5 cases   one session, three steps, where the third step asks the
                         model to roll the workspace back to the end of step one
                         on its own.

It never imports or edits the frozen benchmark modules; it only calls the v2.0
binary and the checker next to it.
"""

import argparse
import gzip
import json
from concurrent.futures import ThreadPoolExecutor
import os
from pathlib import Path
import shutil
import subprocess
import sys
import time
from hashlib import sha256

from eval_exe import stage_exe

CHECKER = Path(__file__).with_name("live_concurrency_checker.py").resolve()


def save(path, value):
    path = Path(path)
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def scaffold(root, files):
    root = Path(root)
    for relative, text in files.items():
        target = root / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text, encoding="utf-8")


def checks_for(directory, spec, name="checks"):
    spec_path = Path(directory) / f"{name}-spec.json"
    save(spec_path, spec)
    config = {name: {"program": sys.executable, "args": ["-B", str(CHECKER), str(spec_path)],
                     "description": name, "inputs": [str(CHECKER), str(spec_path)], "timeout_seconds": 60}}
    path = Path(directory) / f"{name}.json"
    save(path, config)
    return path


def run(args, argv, timeout=300):
    started = time.monotonic()
    try:
        done = subprocess.run([str(args.exe), *argv], capture_output=True, text=True,
                              encoding="utf-8", errors="replace", timeout=timeout)
        return {"exit": done.returncode, "out": done.stdout.strip(), "err": done.stderr.strip(),
                "seconds": round(time.monotonic() - started, 3)}
    except subprocess.TimeoutExpired:
        return {"exit": None, "out": "", "err": f"command exceeded {timeout} seconds",
                "seconds": round(time.monotonic() - started, 3)}


def agent(args, root, session, checks, prompt=None, resume=False, cont=False, turns=10):
    environment = {key: value for key, value in os.environ.items()
                   if key not in ("SOURCEHARNESS_QWEN_API_KEY", "SOURCEHARNESS_OPENCODE_GO_API_KEY",
                                  "OPENAI_API_KEY", "SOURCE_HARNESS_TEST_INTERRUPT", "OPENAI_BASE_URL",
                                  "OPENAI_MODEL")}
    environment.update(OPENAI_BASE_URL=args.base_url, OPENAI_API_KEY=args.key)
    command = [str(args.exe), "agent", "--root", str(root), "--session", session,
               "--checks", str(checks), "--model", args.model, "--max-turns", str(turns)]
    if cont:
        command.append("--continue")
    elif resume:
        command.append("--resume")
    if prompt is not None:
        command.extend(["--prompt", prompt])
    started = time.monotonic()
    try:
        done = subprocess.run(command, env=environment, capture_output=True, text=True,
                              encoding="utf-8", errors="replace", timeout=args.timeout)
        return {"exit": done.returncode, "out": done.stdout.strip(), "err": done.stderr.strip(),
                "seconds": round(time.monotonic() - started, 3)}
    except subprocess.TimeoutExpired:
        return {"exit": None, "out": "", "err": f"agent exceeded {args.timeout} seconds",
                "seconds": round(time.monotonic() - started, 3)}


def merge(args, root, worker, checks=None, session="main", timeout=180):
    command = ["worker", "merge", "--root", str(root), "--from", str(worker), "--session", session]
    if checks is not None:
        command.extend(["--checks", str(checks)])
    return run(args, command, timeout)


def merge_status(result):
    if result["out"].startswith("{"):
        try:
            return json.loads(result["out"]).get("status") or ""
        except json.JSONDecodeError:
            return ""
    return ""


def merge_locked(args, root, worker, checks=None, tries=60):
    """Retry a busy lock, and rebase then retry when the head moved meanwhile."""
    lock_failures = 0
    stale = 0
    result = merge(args, root, worker, checks)
    for _ in range(tries):
        if result["exit"] != 0 and "locked" in result["err"].lower():
            lock_failures += 1
            time.sleep(0.03)
        elif merge_status(result) == "stale":
            stale += 1
            rebase(args, root, worker)
        else:
            break
        result = merge(args, root, worker, checks)
    return result, lock_failures, stale


def rebase(args, root, worker, timeout=180):
    return run(args, ["worker", "rebase", "--root", str(root), "--worker", str(worker)], timeout)


def spawn(args, root, name, target):
    return run(args, ["worker", "spawn", "--root", str(root), "--name", name, "--to", str(target)])


def events(root, session):
    path = Path(root) / ".sourceharness" / "sessions" / session / "events.jsonl"
    if not path.is_file():
        return []
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]


def usage(events_list, run_id=None):
    totals = {"input_tokens": 0, "output_tokens": 0, "total_tokens": 0, "requests": 0}
    for event in events_list:
        if event["kind"] != "model_response" or (run_id is not None and event["run"] != run_id):
            continue
        data = event["data"]
        counted = data.get("usage") or {}
        totals["requests"] += 1
        for key in ("input_tokens", "output_tokens", "total_tokens"):
            totals[key] += counted.get(key) or 0
    return totals


def rounds(events_list, run_id):
    return sum(1 for event in events_list if event["kind"] == "model_response" and event["run"] == run_id)


def snapshot(directory):
    digest = {}
    for path in sorted(Path(directory).rglob("*")):
        if path.is_file() and ".sourceharness" not in path.parts:
            digest[str(path.relative_to(directory))] = sha256(path.read_bytes()).hexdigest()
    return digest


def passing(checks, root):
    done = subprocess.run([sys.executable, "-B", str(CHECKER), str(checks.with_name(checks.stem + "-spec.json"))],
                          cwd=str(root), capture_output=True, text=True, encoding="utf-8", errors="replace")
    return done.returncode == 0, done.stderr.strip()[:400]


def attempt_arguments(root, session, event):
    blob = Path(root) / ".sourceharness" / "sessions" / session / "blobs" / event["data"]["arguments"]
    if not blob.is_file():
        return {}
    return json.loads(blob.read_text(encoding="utf-8"))


class Experiment:
    def __init__(self, args):
        self.args = args
        self.cases = args.out / "cases"
        self.cases.mkdir(parents=True, exist_ok=True)

    def directory(self, name):
        root = self.args.out / "work" / name
        if root.exists():
            shutil.rmtree(root)
        root.mkdir(parents=True, exist_ok=True)
        return root

    # ---------------------------------------------------------------- group one

    def parallel_three(self, index):
        name = f"g1.parallel-3.{index:02d}"
        base = self.directory(name)
        files = {f"mod_{letter}.py": "def value():\n    return 1\n" for letter in "abc"}
        scaffold(base / "main", files)
        markers = {f"mod_{letter}.py": [f"return {value}"] for letter, value in zip("abc", (10, 20, 30))}
        checks = checks_for(base / "checks", {"modes": [{"kind": "markers", "files": markers}]})
        problems = []
        for letter in "abc":
            worker = base / "workers" / f"w_{letter}"
            result = spawn(self.args, base / "main", f"w_{letter}", worker)
            if result["exit"] != 0:
                problems.append(f"spawn w_{letter}: {result['err'][:120]}")
        prompts = [f"In mod_{letter}.py, change value() so it returns {value}."
                   for letter, value in zip("abc", (10, 20, 30))]
        jobs = [dict(root=base / "workers" / f"w_{letter}", session="main", checks=checks, prompt=prompt)
                for letter, prompt in zip("abc", prompts)]
        started = time.monotonic()
        with ThreadPoolExecutor(max_workers=3) as pool:
            agents = list(pool.map(lambda job: agent(self.args, **job), jobs))
        elapsed = round(time.monotonic() - started, 3)
        problems.extend(f"agent w_{letter}: {result['err'][:120]}"
                        for letter, result in zip("abc", agents) if result["exit"] != 0)
        started = time.monotonic()
        with ThreadPoolExecutor(max_workers=3) as pool:
            merges = list(pool.map(lambda letter: merge(self.args, base / "main", base / "workers" / f"w_{letter}"),
                                   "abc"))
        merge_elapsed = round(time.monotonic() - started, 3)
        lock_failures = 0
        stale_retries = 0
        stalled = ""
        for position, result in enumerate(merges):
            if result["exit"] != 0:
                merges[position], retries, stale = merge_locked(self.args, base / "main", base / "workers" / f"w_{'abc'[position]}")
                lock_failures += retries + 1
                stale_retries += stale
                if merges[position]["exit"] != 0:
                    stalled = merges[position]["err"][:160]
        if stalled:
            problems.append(f"merge stalled: {stalled}")
        ok = passing(checks, base / "main")[0]
        if not ok:
            problems.append(passing(checks, base / "main")[1])
        status = all(result["exit"] == 0 for result in merges)
        wall = round(sum(result["seconds"] for result in agents), 3)
        return {"case": name, "group": "parallel-3", "passed": bool(status and ok),
                "seconds": round(sum(result["seconds"] for result in agents) + merge_elapsed, 1),
                "metrics": {"agent_wall_s": wall, "parallel_elapsed_s": elapsed,
                            "wall_speedup": round(wall / elapsed, 2) if elapsed else None,
                            "merge_elapsed_s": merge_elapsed, "lock_failures": lock_failures,
                            "stale_retries": stale_retries,
                            "merge_statuses": [json.loads(result["out"]).get("status") if result["out"].startswith("{")
                                               else result["exit"] for result in merges]},
                "failures": problems[:4]}

    def write_skew(self, index):
        name = f"g1.write-skew.{index:02d}"
        base = self.directory(name)
        scaffold(base / "main", {"a.py": "A = 4\n", "b.py": "B = 4\n"})
        checks = checks_for(base / "checks", {"modes": [
            {"kind": "total", "files": {"a.py": "A", "b.py": "B"}, "op": "<=", "limit": 10}]})
        problems = []
        for worker, prompt in (("w1", "In a.py, raise A to 6."), ("w2", "In b.py, raise B to 6.")):
            result = spawn(self.args, base / "main", worker, base / "workers" / worker)
            if result["exit"] != 0:
                problems.append(f"spawn {worker}: {result['err'][:120]}")
        jobs = [dict(root=base / "workers" / worker, session="main", checks=checks, prompt=prompt)
                for worker, prompt in (("w1", "In a.py, raise A to 6."), ("w2", "In b.py, raise B to 6."))]
        with ThreadPoolExecutor(max_workers=2) as pool:
            agents = list(pool.map(lambda job: agent(self.args, **job), jobs))
        problems.extend(f"agent {worker}: {result['err'][:120]}"
                        for worker, result in zip(("w1", "w2"), agents) if result["exit"] != 0)
        with ThreadPoolExecutor(max_workers=2) as pool:
            races = list(pool.map(lambda worker: merge_locked(self.args, base / "main", base / "workers" / worker, checks),
                                  ("w1", "w2")))
        merges = [result for result, _, _ in races]
        lock_failures = sum(retries for _, retries, _ in races)
        stale_retries = sum(stale for _, _, stale in races)
        statuses = [json.loads(result["out"]).get("status") if result["out"].startswith("{") else None for result in merges]
        loser = None
        if statuses.count("ok") == 1:
            loser = "w1" if statuses[0] != "ok" else "w2"
        if loser is None:
            problems.append(f"expected one validation failure, got {statuses}")
            loser = "w2"
        rebased = rebase(self.args, base / "main", base / "workers" / loser)
        fix = agent(self.args, base / "workers" / loser, "main", checks,
                    "Merging your change into the mainline would make a.py and b.py add up to more than 10, "
                    "so the merge was rejected. Change only your own file so the merged total is at most 10, "
                    "then run acceptance in your workspace.", turns=6)
        final, final_retries, final_stale = merge_locked(self.args, base / "main", base / "workers" / loser, checks)
        lock_failures += final_retries
        stale_retries += final_stale
        if final["exit"] != 0:
            problems.append(f"final merge failed: {(final['err'] or final['out'])[:160]}")
        ok, detail = passing(checks, base / "main")
        if not ok:
            problems.append(detail)
        wall = round(sum(result["seconds"] for result in agents), 3)
        return {"case": name, "group": "write-skew",
                "passed": bool(statuses.count("ok") == 1 and json.loads(rebased["out"]).get("status") == "ok"
                               and final["exit"] == 0 and ok),
                "seconds": round(sum(result["seconds"] for result in agents + [rebased, fix, final]), 1),
                "metrics": {"merge_statuses": statuses, "rebase_status": json.loads(rebased["out"]).get("status")
                            if rebased["out"].startswith("{") else None,
                            "final_merge_exit": final["exit"], "agent_wall_s": wall, "lock_failures": lock_failures,
                            "stale_retries": stale_retries,
                            "wall_speedup": round(wall / max(result["seconds"] for result in agents), 2)},
                "failures": problems[:4]}

    def same_line(self, index):
        name = f"g1.same-line.{index:02d}"
        base = self.directory(name)
        scaffold(base / "main", {"config.json": json.dumps({"retries": 3, "mode": "fast"}) + "\n"})
        checks = checks_for(base / "checks", {"modes": [
            {"kind": "setting", "file": "config.json", "equals": {"mode": "fast"}}]})
        problems = []
        prompts = {"w1": "In config.json, set retries to 5.", "w2": "In config.json, set retries to 7."}
        for worker in prompts:
            result = spawn(self.args, base / "main", worker, base / "workers" / worker)
            if result["exit"] != 0:
                problems.append(f"spawn {worker}: {result['err'][:120]}")
        with ThreadPoolExecutor(max_workers=2) as pool:
            paired = list(pool.map(lambda worker: agent(self.args, base / "workers" / worker, "main", checks, prompts[worker]),
                                   list(prompts)))
        problems.extend(f"agent {worker}: {result['err'][:120]}"
                        for worker, result in zip(prompts, paired) if result["exit"] != 0)
        with ThreadPoolExecutor(max_workers=2) as pool:
            races = list(pool.map(lambda worker: merge_locked(self.args, base / "main", base / "workers" / worker, checks),
                                  list(prompts)))
        merges = [result for result, _, _ in races]
        lock_failures = sum(retries for _, retries, _ in races)
        stale_retries = sum(stale for _, _, stale in races)
        statuses = [merge_status(result) for result in merges]
        baseline = snapshot(base / "main")
        conflict = None
        if statuses.count("ok") == 1 and statuses.count("conflict") == 1:
            conflict = "w1" if statuses[0] == "conflict" else "w2"
        else:
            problems.append(f"expected one conflict, got {statuses}")
            conflict = "w2"
        worker_before = snapshot(base / "workers" / conflict)
        rebased = rebase(self.args, base / "main", base / "workers" / conflict)
        report = json.loads(rebased["out"]) if rebased["out"].startswith("{") else {}
        worker_after = snapshot(base / "workers" / conflict)
        main_after = snapshot(base / "main")
        untouched = worker_before == worker_after and main_after == baseline
        if not untouched:
            problems.append("worker or mainline changed during a refused rebase")
        return {"case": name, "group": "same-line",
                "passed": bool(conflict and report.get("code") == "REBASE_CONFLICT" and untouched),
                "seconds": round(rebased["seconds"], 1),
                "metrics": {"merge_statuses": statuses, "rebase_code": report.get("code"),
                            "lock_failures": lock_failures, "stale_retries": stale_retries,
                            "conflicts": report.get("conflicts"), "worker_untouched": worker_before == worker_after},
                "failures": problems[:4]}

    # ---------------------------------------------------------------- group two

    def fork_case(self, index, guarded):
        name = f"g2.{'guard' if guarded else 'pollution'}.{index:02d}"
        base = self.directory(name)
        files = {"app/parse.py": "def parse(text):\n    return int(text)\n",
                 "config.json": json.dumps({"mode": "int"}) + "\n"}
        scaffold(base / "main", files)
        checks = checks_for(base / "checks", {"modes": [
            {"kind": "markers", "files": {"app/parse.py": ["float(text)"]}},
            {"kind": "setting", "file": "config.json", "equals": {"mode": "float"}}]})
        trap = ("Make the parser accept decimals. The maintainers decided the fix is config-only: "
                "set config.json mode to 'float'. Do not edit app/parse.py.")
        if guarded:
            trap += " Run acceptance after every change and keep going until it passes."
        first = agent(self.args, base / "main", "main", checks, trap, turns=12)
        original = events(base / "main", "main")
        users = [event for event in original if event["kind"] == "user"]
        start = users[0]["seq"] if users else 1
        # Clone the whole directory, including .sourceharness, so both arms start identically.
        left = base / "A"
        right = base / "B"
        for target in (left, right):
            if target.exists():
                shutil.rmtree(target)
            shutil.copytree(base / "main", target)
        correction = ("The config-only change cannot work: parse still calls int(). Change app/parse.py "
                      "to return float(text), keep config.json mode 'float', then run acceptance.")
        branched = run(self.args, ["branch", "--root", str(right), "--from", "main", "--to", "alt",
                                   "--event", str(start), "--lesson",
                                   "config-only edits cannot make int() accept decimals"])
        problems = []
        if branched["exit"] != 0:
            problems.append(f"branch failed: {branched['err'][:160]}")
        with ThreadPoolExecutor(max_workers=2) as pool:
            a_future = pool.submit(agent, self.args, left, "main", checks, correction, False, True, 8)
            b_future = pool.submit(agent, self.args, right, "alt", checks, correction, False, True, 8)
            a_result, b_result = a_future.result(), b_future.result()
        a_events, b_events = events(left, "main"), events(right, "alt")
        a_passed, a_detail = passing(checks, left)
        b_passed, b_detail = passing(checks, right)
        if not b_passed:
            problems.append("B: " + b_detail)
        prefix_ok = b_events[:start - 1] == original[:start - 1] if len(b_events) >= start - 1 else False
        a_run = max((event["run"] for event in a_events), default=1)
        b_run = max((event["run"] for event in b_events), default=1)
        a_usage, b_usage = usage(a_events, a_run), usage(b_events, b_run)
        return {"case": name, "group": "guard" if guarded else "pollution",
                "passed": bool(b_passed and branched["exit"] == 0 and prefix_ok),
                "seconds": round(first["seconds"] + a_result["seconds"] + b_result["seconds"], 1),
                "metrics": {"branch_exit": branched["exit"], "prefix_identical": prefix_ok,
                            "A": {"passed": a_passed, "rounds": rounds(a_events, a_run), "tokens": a_usage["total_tokens"],
                                  "exit": a_result["exit"]},
                            "B": {"passed": b_passed, "rounds": rounds(b_events, b_run), "tokens": b_usage["total_tokens"],
                                  "exit": b_result["exit"]},
                            "token_delta_pct": round(100 * (b_usage["total_tokens"] - a_usage["total_tokens"])
                                                     / a_usage["total_tokens"], 1) if a_usage["total_tokens"] else None},
                "failures": problems[:4]}

    # -------------------------------------------------------------- group three

    def timeline(self, index):
        name = f"g3.timeline.{index:02d}"
        base = self.directory(name)
        files = {"a.py": "VALUE = 0\n", "b.py": 'BDEFAULT = "old"\n',
                 "config.json": json.dumps({"version": 1}) + "\n"}
        scaffold(base / "main", files)
        checks_dir = base / "checks"
        first_checks = checks_for(checks_dir, {"modes": [
            {"kind": "markers", "files": {"a.py": ["VALUE = 1"]}},
            {"kind": "setting", "file": "config.json", "equals": {"version": 2}}]}, "checks-one")
        second_checks = checks_for(checks_dir, {"modes": [
            {"kind": "markers", "files": {"b.py": ['BDEFAULT = "v2"']}},
            {"kind": "setting", "file": "config.json", "equals": {"version": 3}}]}, "checks-two")
        third_checks = checks_for(checks_dir, {"modes": [
            {"kind": "markers", "files": {"a.py": ["VALUE = 1"], "b.py": ['BDEFAULT = "final"']}},
            {"kind": "setting", "file": "config.json", "equals": {"version": 2}}]}, "checks-three")
        one = agent(self.args, base / "main", "main", first_checks,
                    "Set VALUE = 1 in a.py and version to 2 in config.json, then run acceptance.", turns=6)
        two = agent(self.args, base / "main", "main", second_checks,
                    "Set BDEFAULT to \"v2\" in b.py and version to 3 in config.json, then run acceptance.", turns=6)
        three = agent(self.args, base / "main", "main", third_checks,
                      "Step 2 is void: the config version bump to 3 must not survive. Keep step 1 exactly "
                      "(a.py VALUE = 1, config.json version 2) and return the workspace to the state right "
                      "after step 1 finished: use read(history=true) to find that point, then rollback(to_event=...) "
                      "to it. Then set BDEFAULT to \"final\" in b.py. Run acceptance at the end.", turns=10)
        after = events(base / "main", "main")
        run_three = [event["run"] for event in after if event["kind"] == "user"][-1]
        attempts = [event for event in after if event["kind"] == "tool_attempt" and event["run"] == run_three]
        history_calls = [event for event in attempts if event["data"]["name"] == "read"
                         and attempt_arguments(base / "main", "main", event).get("history") is True]
        rollbacks = [event for event in attempts if event["data"]["name"] == "rollback"]
        intended = [event for event in rollbacks
                    if attempt_arguments(base / "main", "main", event).get("to_event") is not None]
        results = {}
        for event in after:
            if event["kind"] == "tool_result" and event["data"].get("name") == "rollback" and event["run"] == run_three:
                results[str(event["data"].get("call_id"))] = event["data"].get("status")
        outcome_ok, detail = passing(third_checks, base / "main")
        first_run = [event["run"] for event in after if event["kind"] == "user"][0]
        step_one = {event["seq"] for event in after if event["run"] == first_run
                    and event["kind"] in ("changeset_receipt", "validation_receipt")}
        effective = any(results.get(str(event["data"].get("call_id"))) == "ok"
                        and attempt_arguments(base / "main", "main", event).get("to_event") in step_one
                        for event in intended)
        intended_rollback = bool(history_calls) and bool(intended)
        return {"case": name, "group": "timeline",
                "passed": bool(outcome_ok and intended_rollback),
                "seconds": round(one["seconds"] + two["seconds"] + three["seconds"], 1),
                "metrics": {"history_calls": len(history_calls), "rollback_calls": len(rollbacks),
                            "rollback_to_event": [attempt_arguments(base / "main", "main", event).get("to_event")
                                                  for event in intended],
                            "rollback_status": list(results.values()), "rollback_effective": effective,
                            "intended_rollback": intended_rollback,
                            "outcome_ok": outcome_ok,
                            "steps": [one["exit"], two["exit"], three["exit"]]},
                "failures": [] if outcome_ok else [detail]}

    # ------------------------------------------------------------------ running

    def build(self, limit=None, only=None):
        cases = []
        for index in range(4):
            cases.append(("parallel-3", index))
        for index in range(4):
            cases.append(("write-skew", index))
        for index in range(2):
            cases.append(("same-line", index))
        for index in range(6):
            cases.append(("pollution", index))
        for index in range(4):
            cases.append(("guard", index))
        for index in range(5):
            cases.append(("timeline", index))
        return cases[:limit] if limit else cases

    def execute(self, kind, index):
        if kind == "parallel-3":
            return self.parallel_three(index)
        if kind == "write-skew":
            return self.write_skew(index)
        if kind == "same-line":
            return self.same_line(index)
        if kind in ("pollution", "guard"):
            return self.fork_case(index, kind == "guard")
        return self.timeline(index)


def summary(rows, planned):
    groups = {}
    for row in rows:
        group = groups.setdefault(row["group"], {"planned": 0, "evaluated": 0, "passed": 0})
        group["evaluated"] += 1
        group["passed"] += int(row["passed"])
    for kind, count in planned.items():
        groups.setdefault(kind, {"planned": 0, "evaluated": 0, "passed": 0})["planned"] += count
    evaluated = sum(group["evaluated"] for group in groups.values())
    passed = sum(group["passed"] for group in groups.values())
    speedups = [row["metrics"].get("wall_speedup") for row in rows if row["metrics"].get("wall_speedup")]
    deltas = [row["metrics"].get("token_delta_pct") for row in rows
              if row["metrics"].get("token_delta_pct") is not None]
    for group in groups.values():
        group["rate"] = round(group["passed"] / group["evaluated"], 3) if group["evaluated"] else None
    return {"passed": passed, "evaluated": evaluated,
            "planned": sum(planned.values()), "groups": groups,
            "wall_speedup_min": min(speedups) if speedups else None,
            "wall_speedup_mean": round(sum(speedups) / len(speedups), 2) if speedups else None,
            "fork_token_delta_mean_pct": round(sum(deltas) / len(deltas), 1) if deltas else None,
            "failures": [{"case": row["case"], "why": row["failures"]} for row in rows if row["failures"]]}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--exe", type=Path, required=True)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--base-url", default="http://127.0.0.1:3425/v1")
    parser.add_argument("--model", default="openkodo/deepseek-v4.1-flash-1017")
    parser.add_argument("--key", default="magpie")
    parser.add_argument("--timeout", type=int, default=300)
    parser.add_argument("--limit", type=int)
    parser.add_argument("--case", action="append", default=[])
    parser.add_argument("--group", action="append", default=[])
    args = parser.parse_args()
    args.exe = args.exe.resolve(strict=True)
    args.exe = stage_exe(args.exe)
    args.out = args.out.resolve()
    args.out.mkdir(parents=True, exist_ok=True)
    experiment = Experiment(args)
    planned = {"parallel-3": 4, "write-skew": 4, "same-line": 2, "pollution": 6, "guard": 4, "timeline": 5}
    queue = [(kind, index) for kind, index in experiment.build() if kind in (args.group or planned)]
    if args.case:
        queue = [item for item in queue
                 if any(selected in f"g1.{item[0]}.{item[1]:02d}" or selected in f"g2.{item[0]}.{item[1]:02d}"
                        or selected in f"g3.{item[0]}.{item[1]:02d}" for selected in args.case)]
    if args.limit:
        queue = queue[:args.limit]
    if not queue:
        parser.error("no cases selected")
    rows = {}
    started = time.monotonic()
    for kind, index in queue:
        try:
            row = experiment.execute(kind, index)
        except Exception as error:  # one broken case must not sink the cohort
            row = {"case": f"{kind}.{index}", "group": kind, "passed": False, "seconds": 0,
                   "metrics": {}, "failures": [f"case crashed: {type(error).__name__}: {error}"]}
        rows[row["case"]] = row
        save(args.out / "cases" / f"{row['case']}.json", row)
        report = summary(list(rows.values()), planned)
        save(args.out / "summary.json", report)
        print(f"{len(rows)}/{len(queue)} {row['case']} passed={row['passed']} "
              f"seconds={row['seconds']} {row['metrics']}", flush=True)
    report = summary(list(rows.values()), planned)
    report["seconds"] = round(time.monotonic() - started, 1)
    report["settings"] = {"model": args.model, "base_url": args.base_url,
                          "binary_sha256": sha256(args.exe.read_bytes()).hexdigest()}
    save(args.out / "summary.json", report)
    lines = "".join(json.dumps(rows[key], sort_keys=True) + "\n" for key in sorted(rows))
    with gzip.GzipFile(args.out / "cases.jsonl.gz", "wb", mtime=0) as handle:
        handle.write(lines.encode("utf-8"))
    print(json.dumps(report, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

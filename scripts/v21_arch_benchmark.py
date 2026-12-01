"""200-case v2.1 architecture benchmark runner (Track S scripted 100 + Track L live 100).

Usage:
  # Quick smoke check (1 variant per shape = 10 scripted + 10 live):
  python -B scripts/v21_arch_benchmark.py --exe target/debug/source_harness.exe --track scripted --smoke --out ./tmp-v21-arch

  # Full Track S (100 offline deterministic kernel cases, 0 LLM cost):
  python -B scripts/v21_arch_benchmark.py --exe target/debug/source_harness.exe --track scripted --workers 8 --out ./tmp-v21-arch

  # Full Track L (100 live LLM cases):
  python -B scripts/v21_arch_benchmark.py --exe target/debug/source_harness.exe --track live --workers 8 \
      --base-url http://127.0.0.1:3425/v1 --model openkodo/deepseek-v4.1-flash-1017 --out ./tmp-v21-arch
"""

import argparse
from collections import Counter, deque
from concurrent.futures import ThreadPoolExecutor, as_completed
from contextlib import contextmanager
import gzip
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any

from v21_arch_cases import ArchCase, corpus

CHECKER = Path(__file__).with_name("v21_arch_checker.py").resolve()


def file_sha256(path: Path) -> str:
    h = sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(65536), b""):
            h.update(chunk)
    return h.hexdigest()


def save_json(path: Path, value: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def write_files(root: Path, files: dict[str, str]) -> None:
    for rel, text in files.items():
        target = root / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text, encoding="utf-8")


def make_checks(meta_dir: Path, checks_map: dict[str, dict[str, Any]], filename: str = "checks.json") -> Path:
    cfg = {}
    for name, spec in checks_map.items():
        spec_path = meta_dir / f"spec-{name}.json"
        save_json(spec_path, spec)
        entry: dict[str, Any] = {
            "program": sys.executable,
            "args": ["-B", str(CHECKER), str(spec_path)],
            "description": name,
            "inputs": [str(CHECKER), str(spec_path)],
            "timeout_seconds": int(spec.get("timeout_seconds", 60)),
        }
        if "env" in spec:
            entry["env"] = spec["env"]
        cfg[name] = entry
    out = meta_dir / filename
    save_json(out, cfg)
    return out


class ScriptedGateway:
    """Offline SSE Responses API server for deterministic Track S tool turns."""

    def __init__(self, model: str = "scripted-v21"):
        self.model = model
        self.turns: deque[Any] = deque()
        self.emitted: list[str] = []
        self.lock = threading.Lock()

    def load(self, script: list[Any]) -> None:
        self.turns = deque(script)
        self.emitted = []

    def next_response(self) -> dict[str, Any]:
        with self.lock:
            if not self.turns:
                raise ValueError("ScriptedGateway ran out of turns")
            turn = self.turns.popleft()
            if isinstance(turn, str):
                output = [{"type": "message", "role": "assistant",
                           "content": [{"type": "output_text", "text": turn}]}]
            else:
                output = []
                for name, arguments in turn:
                    cid = f"c{len(self.emitted) + 1}"
                    self.emitted.append(cid)
                    output.append({"type": "function_call", "call_id": cid, "name": name,
                                   "arguments": json.dumps(arguments)})
        return {
            "model": self.model,
            "output": output,
            "usage": {"input_tokens": 256, "output_tokens": 32, "total_tokens": 288,
                      "input_tokens_details": {"cached_tokens": 0}},
        }

    @contextmanager
    def serve(self):
        gw = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                if not self.path.endswith("/v1/responses"):
                    self.send_error(404)
                    return
                raw = self.rfile.read(int(self.headers.get("Content-Length", "0")))
                _ = json.loads(raw)
                try:
                    resp = gw.next_response()
                except ValueError:
                    self.send_error(500, "No scripted turn")
                    return
                ev = json.dumps({"type": "response.completed", "response": resp})
                payload = f"event: response.completed\ndata: {ev}\n\n".encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

        with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
            t = threading.Thread(target=server.serve_forever, daemon=True)
            t.start()
            try:
                yield f"http://127.0.0.1:{server.server_port}/v1"
            finally:
                server.shutdown()
                t.join(timeout=5)


def run_cli(exe: Path, argv: list[str], env: dict[str, str] | None = None, timeout: int = 180) -> dict[str, Any]:
    started = time.monotonic()
    try:
        done = subprocess.run([str(exe), *argv], env=env, capture_output=True, text=True,
                              encoding="utf-8", errors="replace", timeout=timeout)
        return {"exit": done.returncode, "out": done.stdout.strip(), "err": done.stderr.strip(),
                "seconds": round(time.monotonic() - started, 3)}
    except subprocess.TimeoutExpired:
        return {"exit": None, "out": "", "err": f"timeout after {timeout}s",
                "seconds": round(time.monotonic() - started, 3)}


def run_agent(exe: Path, root: Path, session: str, base_url: str, model: str, key: str,
              prompt: str | None = None, checks: Path | None = None, resume: bool = False,
              continue_run: bool = False, turns: int = 12, extra_env: dict[str, str] | None = None,
              timeout: int = 180) -> dict[str, Any]:
    env = {k: v for k, v in os.environ.items()
           if k not in ("SOURCEHARNESS_QWEN_API_KEY", "SOURCEHARNESS_OPENCODE_GO_API_KEY",
                        "OPENAI_API_KEY", "OPENAI_BASE_URL", "OPENAI_MODEL", "SOURCE_HARNESS_TEST_INTERRUPT")}
    env["OPENAI_BASE_URL"] = base_url
    env["OPENAI_API_KEY"] = key
    if extra_env:
        env.update(extra_env)
    argv = ["agent", "--root", str(root), "--session", session, "--model", model, "--max-turns", str(turns)]
    if checks is not None:
        argv.extend(["--checks", str(checks)])
    if continue_run:
        argv.append("--continue")
        if prompt is not None:
            argv.extend(["--prompt", prompt])
    elif resume:
        argv.append("--resume")
    elif prompt is not None:
        argv.extend(["--prompt", prompt])
    return run_cli(exe, argv, env=env, timeout=timeout)


def read_events(root: Path, session: str) -> list[dict[str, Any]]:
    path = root / ".sourceharness" / "sessions" / session / "events.jsonl"
    if not path.is_file():
        return []
    return [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines() if line.strip()]


def parse_json_out(res: dict[str, Any]) -> dict[str, Any]:
    if res["out"].startswith("{"):
        try:
            return json.loads(res["out"])
        except json.JSONDecodeError:
            return {}
    return {}


def merge_with_stale_retry(exe: Path, main_root: Path, worker_dir: Path, checks: Path | None,
                           max_retries: int = 10) -> tuple[dict[str, Any], int, int]:
    busy = 0
    stale = 0
    for _ in range(max_retries):
        argv = ["worker", "merge", "--root", str(main_root), "--from", str(worker_dir)]
        if checks is not None:
            argv.extend(["--checks", str(checks)])
        res = run_cli(exe, argv, timeout=180)
        report = parse_json_out(res)
        if res["exit"] != 0 and ("MERGE_BUSY" in res["err"] or "locked" in res["err"].lower()):
            busy += 1
            time.sleep(0.05)
            continue
        if report.get("code") == "MERGE_STALE" or report.get("status") == "stale":
            stale += 1
            rb = run_cli(exe, ["worker", "rebase", "--root", str(main_root), "--worker", str(worker_dir)])
            if rb["exit"] != 0:
                return res, busy, stale
            continue
        return res, busy, stale
    return res, busy, stale


# ----------------------------- Track S (100 offline cases) -----------------------------

def run_scripted_case(case: ArchCase, exe: Path, work_dir: Path) -> dict[str, Any]:
    p = case.params
    ws = work_dir / "ws"
    meta = work_dir / "meta"
    ws.mkdir(parents=True, exist_ok=True)
    meta.mkdir(parents=True, exist_ok=True)
    failures: list[str] = []
    metrics: dict[str, Any] = {}
    gw = ScriptedGateway()

    if case.shape == "orphan-exit0":
        cmd = (f'start /B ping -n {p["sleep_seconds"]} 127.0.0.1 > {p["held_file"]} & echo {p["marker"]}'
               if os.name == "nt"
               else f'sleep {p["sleep_seconds"]} > {p["held_file"]} 2>&1 & echo {p["marker"]}')
        gw.load([[("exec", {"command": cmd, "timeout_seconds": 10})], "done"])
        with gw.serve() as url:
            res = run_agent(exe, ws, "s", url, gw.model, "k", prompt="go")
        evs = read_events(ws, "s")
        receipts = [e["data"] for e in evs if e["kind"] == "exec_receipt"]
        if res["exit"] != 0 or not receipts:
            failures.append(f"exec failed: {res['err']}")
        else:
            r = receipts[0]
            if r.get("exit_code") != 0 or r.get("timed_out") is not False:
                failures.append(f"unexpected exit/timeout: {r.get('exit_code')}/{r.get('timed_out')}")
            if p["marker"] not in (r.get("preview") or ""):
                failures.append("marker missing from stdout")
        try:
            shutil.rmtree(ws)
        except OSError as exc:
            failures.append(f"workspace locked after exit0: {exc}")

    elif case.shape == "timeout-tail":
        cmd = (f'echo {p["marker"]} && ping -n {p["sleep_seconds"]} 127.0.0.1 > nul'
               if os.name == "nt"
               else f'echo {p["marker"]}; sleep {p["sleep_seconds"]}')
        gw.load([[("exec", {"command": cmd, "timeout_seconds": p["timeout_seconds"]})], "done"])
        with gw.serve() as url:
            res = run_agent(exe, ws, "s", url, gw.model, "k", prompt="go")
        evs = read_events(ws, "s")
        receipts = [e["data"] for e in evs if e["kind"] == "exec_receipt"]
        if res["exit"] != 0 or not receipts:
            failures.append(f"exec failed: {res['err']}")
        else:
            r = receipts[0]
            if r.get("timed_out") is not True or r.get("code") != "EXEC_TIMEOUT":
                failures.append(f"expected EXEC_TIMEOUT, got {r.get('code')}")
            if p["marker"] not in (r.get("preview") or ""):
                failures.append("timeout tail marker lost")

    elif case.shape == "env-and-quotes":
        if os.name == "nt":
            cmd = f'echo CI=%CI% GIT=%GIT_TERMINAL_PROMPT% NC=%NO_COLOR% KEY=%OPENAI_API_KEY% && echo "{p["phrase"]}" | findstr "{p["phrase"].split()[0]}"'
        else:
            cmd = f'printf "CI=%s GIT=%s NC=%s KEY=%s\\n" "$CI" "$GIT_TERMINAL_PROMPT" "$NO_COLOR" "$OPENAI_API_KEY"; printf "%s\\n" "{p["phrase"]}" | grep "{p["phrase"].split()[0]}"'
        gw.load([[("exec", {"command": cmd, "timeout_seconds": 10})], "done"])
        with gw.serve() as url:
            res = run_agent(exe, ws, "s", url, gw.model, p["fake_secret"], prompt="go")
        evs = read_events(ws, "s")
        receipts = [e["data"] for e in evs if e["kind"] == "exec_receipt"]
        if res["exit"] != 0 or not receipts:
            failures.append(f"exec failed: {res['err']}")
        else:
            prev = receipts[0].get("preview") or ""
            for need in ("CI=true", "GIT=0", "NC=1", p["phrase"]):
                if need not in prev:
                    failures.append(f"missing {need!r} in preview")
            if p["fake_secret"] in prev:
                failures.append("OPENAI_API_KEY leaked into child env")

    elif case.shape == "partial-wal":
        write_files(ws, {p["file"]: p["initial"]})
        gw.load([[("read", {"path": p["file"]})], "ok1"])
        with gw.serve() as url:
            res1 = run_agent(exe, ws, "s", url, gw.model, "k", prompt="step1")
        if res1["exit"] != 0:
            failures.append(f"step1 failed: {res1['err']}")
        wal = ws / ".sourceharness" / "sessions" / "s" / "events.jsonl"
        with wal.open("ab") as f:
            f.write(p["garbage_prefix"].encode("utf-8"))
        gw.load([[("write", {"path": p["file"], "content": p["updated"]})], "ok2"])
        with gw.serve() as url:
            res2 = run_agent(exe, ws, "s", url, gw.model, "k", prompt="step2")
        if res2["exit"] != 0:
            failures.append(f"recovery after partial WAL failed: {res2['err']}")
        evs = read_events(ws, "s")
        seqs = [e["seq"] for e in evs]
        if seqs != list(range(1, len(seqs) + 1)):
            failures.append(f"non-contiguous seq after recovery: {seqs}")
        if (ws / p["file"]).read_text(encoding="utf-8") != p["updated"]:
            failures.append("post-recovery edit did not land")

    elif case.shape == "midway-merge-abort":
        count = p["file_count"]
        base_files = {f"f{i}.txt": f"base-{i}-{p['token']}\n" for i in range(count)}
        write_files(ws, base_files)
        wdir = work_dir / "w1"
        if run_cli(exe, ["worker", "spawn", "--root", str(ws), "--name", "w1", "--to", str(wdir)])["exit"] != 0:
            failures.append("spawn failed")
        # Only the worker changes these paths, so the three-way merge clears them and fails while
        # applying the diff, after the earlier files already landed.
        for i in range(count):
            (wdir / f"f{i}.txt").write_text(f"new-{i}-{p['token']}\n", encoding="utf-8")
        (wdir / "zz-blocker.txt").write_text("worker-owned\n", encoding="utf-8")
        blocker = ws / "zz-blocker.txt"
        blocker.mkdir()
        m = run_cli(exe, ["worker", "merge", "--root", str(ws), "--from", str(wdir)])
        if m["exit"] == 0:
            failures.append("expected merge to fail when a target is a directory")
        for rel, text in base_files.items():
            if (ws / rel).read_text(encoding="utf-8") != text:
                failures.append(f"partial merge dirtied {rel} without rollback")
        if not blocker.is_dir():
            failures.append("rollback replaced the blocking directory")

    elif case.shape == "dirty-fixture":
        write_files(ws, {p["fixture"]: p["clean_content"], ".gitignore": f"{p['ignored_dir']}/\n"})
        checks = make_checks(meta, {"probe": {
            "mode": "dirty_probe",
            "fixture": p["fixture"],
            "clean_content": p["clean_content"],
            "dirty_content": p["dirty_content"],
            "stray_files": p["stray_files"],
            "ignored_dir": p["ignored_dir"],
        }})
        gw.load([[("validate", {"check": "probe"})], [("validate", {"check": "probe"})], "ok"])
        with gw.serve() as url:
            res = run_agent(exe, ws, "s", url, gw.model, "k", prompt="validate twice", checks=checks)
        evs = read_events(ws, "s")
        vrec = [e["data"] for e in evs if e["kind"] == "validation_receipt"]
        if res["exit"] != 0 or len(vrec) != 2 or not all(r.get("passed") for r in vrec):
            failures.append(f"dirty reused snapshot failed: {[r.get('preview') for r in vrec]}")
        counter = ws / ".sourceharness" / "check-probe" / p["ignored_dir"] / "runs.txt"
        if not counter.is_file() or counter.read_text(encoding="utf-8").strip() != "2":
            failures.append("ignored cache counter did not persist across reused snapshot")

    elif case.shape == "gitignore-hardlink":
        files = {".gitignore": f"{p['ignored_dir']}/\n"}
        for i in range(p["tracked_count"]):
            files[f"src/file_{i}.txt"] = f"tracked-{i}-{p['token']}\n"
        for i in range(p["ignored_count"]):
            files[f"{p['ignored_dir']}/gen_{i}.bin"] = f"ignored-{i}-{p['token']}\n"
        write_files(ws, files)
        wdir = work_dir / "w1"
        sp = run_cli(exe, ["worker", "spawn", "--root", str(ws), "--name", "w1", "--to", str(wdir)])
        if sp["exit"] != 0:
            failures.append(f"spawn failed: {sp['err']}")
        if (wdir / p["ignored_dir"]).exists():
            failures.append("ignored directory leaked into worker")
        blobs = list((wdir / ".sourceharness" / "blobs").iterdir()) if (wdir / ".sourceharness" / "blobs").is_dir() else []
        linked = sum(1 for b in blobs if b.is_file() and b.stat().st_nlink >= 2)
        metrics["hardlinked_blobs"] = linked
        if linked < p["tracked_count"]:
            failures.append(f"expected >= {p['tracked_count']} hardlinked blobs, got {linked}")

    elif case.shape == "slow-disjoint":
        n = p["worker_count"]
        write_files(ws, {f"m{i}.txt": f"init-{i}\n" for i in range(n)})
        checks = make_checks(meta, {"slow": {"mode": "exact", "sleep_seconds": p["check_sleep_s"], "exact": {}}})
        workers = []
        for i in range(n):
            wdir = work_dir / f"w{i}"
            run_cli(exe, ["worker", "spawn", "--root", str(ws), "--name", f"w{i}", "--to", str(wdir)])
            (wdir / f"m{i}.txt").write_text(f"done-{i}-{p['token']}\n", encoding="utf-8")
            workers.append(wdir)
        t0 = time.monotonic()
        with ThreadPoolExecutor(max_workers=n) as pool:
            futs = [pool.submit(merge_with_stale_retry, exe, ws, wd, checks) for wd in workers]
            results = [f.result() for f in futs]
        wall = round(time.monotonic() - t0, 3)
        total_busy = sum(r[1] for r in results)
        total_stale = sum(r[2] for r in results)
        metrics.update(wall_s=wall, busy=total_busy, stale=total_stale)
        if total_busy > 0:
            failures.append(f"hit MERGE_BUSY {total_busy} times under slow check")
        for idx, (res, _, _) in enumerate(results):
            if res["exit"] != 0 or parse_json_out(res).get("status") != "ok":
                failures.append(f"worker {idx} merge failed: {res['err'] or res['out']}")
        for i in range(n):
            if (ws / f"m{i}.txt").read_text(encoding="utf-8") != f"done-{i}-{p['token']}\n":
                failures.append(f"missing merged edit for m{i}.txt")

    elif case.shape == "cas-stale-retry":
        write_files(ws, {"fast.txt": "init\n", "slow.txt": "init\n"})
        w_fast, w_slow = work_dir / "w_fast", work_dir / "w_slow"
        run_cli(exe, ["worker", "spawn", "--root", str(ws), "--name", "w_fast", "--to", str(w_fast)])
        run_cli(exe, ["worker", "spawn", "--root", str(ws), "--name", "w_slow", "--to", str(w_slow)])
        (w_fast / "fast.txt").write_text(f"fast-{p['token']}\n", encoding="utf-8")
        (w_slow / "slow.txt").write_text(f"slow-{p['token']}\n", encoding="utf-8")
        c_fast = make_checks(meta, {"fast": {"mode": "exact", "sleep_seconds": p["fast_sleep_s"], "exact": {}}}, "fast.json")
        c_slow = make_checks(meta, {"slow": {"mode": "exact", "sleep_seconds": p["slow_sleep_s"], "exact": {}}}, "slow.json")
        with ThreadPoolExecutor(max_workers=2) as pool:
            f_slow = pool.submit(merge_with_stale_retry, exe, ws, w_slow, c_slow)
            time.sleep(0.15)
            f_fast = pool.submit(merge_with_stale_retry, exe, ws, w_fast, c_fast)
            r_fast, b_fast, s_fast = f_fast.result()
            r_slow, b_slow, s_slow = f_slow.result()
        metrics.update(busy=b_fast + b_slow, slow_stale=s_slow)
        if b_fast + b_slow > 0:
            failures.append("unexpected MERGE_BUSY")
        if s_slow < 1:
            failures.append("expected slow worker to observe MERGE_STALE and rebase")
        if r_fast["exit"] != 0 or r_slow["exit"] != 0:
            failures.append("merge failed after stale retry")
        if (ws / "fast.txt").read_text(encoding="utf-8") != f"fast-{p['token']}\n" or (ws / "slow.txt").read_text(encoding="utf-8") != f"slow-{p['token']}\n":
            failures.append("mainline lost an edit after CAS retry")

    elif case.shape == "concurrent-torn-read":
        write_files(ws, {"a.txt": "v0\n", "b.txt": "v0\n"})
        stop = threading.Event()
        torn: list[str] = []

        def writer():
            for r in range(1, p["rounds"] + 1):
                wd = work_dir / f"wm_{r}"
                if run_cli(exe, ["worker", "spawn", "--root", str(ws), "--name", f"wm_{r}", "--to", str(wd)])["exit"] == 0:
                    (wd / "a.txt").write_text(f"v{r}\n", encoding="utf-8")
                    (wd / "b.txt").write_text(f"v{r}\n", encoding="utf-8")
                    merge_with_stale_retry(exe, ws, wd, None)
            stop.set()

        def reader(rid: int):
            i = 0
            while not stop.is_set() and i < 6:
                i += 1
                rd = work_dir / f"wr_{rid}_{i}"
                res = run_cli(exe, ["worker", "spawn", "--root", str(ws), "--name", f"wr_{rid}_{i}", "--to", str(rd)])
                if res["exit"] != 0:
                    torn.append(f"spawn error: {res['err']}")
                    continue
                av = (rd / "a.txt").read_text(encoding="utf-8").strip()
                bv = (rd / "b.txt").read_text(encoding="utf-8").strip()
                if av != bv:
                    torn.append(f"torn read a={av} b={bv}")

        with ThreadPoolExecutor(max_workers=p["readers"] + 1) as pool:
            futs = [pool.submit(writer)] + [pool.submit(reader, i) for i in range(p["readers"])]
            for f in futs:
                f.result()
        if torn:
            failures.extend(torn[:5])

    return {"case_id": case.case_id, "track": case.track, "group": case.group, "shape": case.shape,
            "variant": case.variant, "passed": not failures, "failures": failures, "metrics": metrics}


# ----------------------------- Track L (100 live LLM cases) -----------------------------

def run_live_case(case: ArchCase, args: argparse.Namespace, work_dir: Path) -> dict[str, Any]:
    p = case.params
    ws = work_dir / "ws"
    meta = work_dir / "meta"
    ws.mkdir(parents=True, exist_ok=True)
    meta.mkdir(parents=True, exist_ok=True)
    failures: list[str] = []
    metrics: dict[str, Any] = {}

    def call_agent(root: Path, session: str, prompt: str | None, checks: Path | None = None,
                   resume: bool = False, turns: int = 12, continue_run: bool = False):
        return run_agent(args.exe, root, session, args.base_url, args.model, args.key,
                         prompt=prompt, checks=checks, resume=resume, continue_run=continue_run,
                         turns=turns, timeout=args.timeout)

    if case.shape == "slow-merge-3w":
        write_files(ws, {k: "VALUE = 0\n" for k in p["targets"]})
        checks = make_checks(meta, {"slow": {"mode": "exact", "sleep_seconds": p["check_sleep_s"], "exact": {}}})
        workers = []
        for idx, (rel, want) in enumerate(p["targets"].items()):
            wd = work_dir / f"w{idx}"
            run_cli(args.exe, ["worker", "spawn", "--root", str(ws), "--name", f"w{idx}", "--to", str(wd)])
            workers.append((wd, rel, want))
        t0 = time.monotonic()
        with ThreadPoolExecutor(max_workers=3) as pool:
            afuts = [pool.submit(call_agent, wd, f"w{i}",
                                 f"Replace the contents of {rel} with the single line: {want.strip()}", None, False, 6)
                     for i, (wd, rel, want) in enumerate(workers)]
            arets = [f.result() for f in afuts]
            mfuts = [pool.submit(merge_with_stale_retry, args.exe, ws, wd, checks) for wd, _, _ in workers]
            mres = [f.result() for f in mfuts]
        metrics["wall_s"] = round(time.monotonic() - t0, 3)
        metrics["busy"] = sum(r[1] for r in mres)
        metrics["stale"] = sum(r[2] for r in mres)
        # Keep per-worker evidence so a mismatch points at the agent or the merge, not just a file.
        metrics["agent_exits"] = [r["exit"] for r in arets]
        metrics["agent_turns"] = [r["out"][-200:] for r in arets if r["exit"] != 0]
        metrics["merge_codes"] = [parse_json_out(r[0]).get("status") for r in mres]
        if metrics["busy"] > 0:
            failures.append(f"MERGE_BUSY={metrics['busy']}")
        # This shape grades concurrent fan-in, not byte fidelity: the model may write CRLF or
        # drop the trailing newline, so compare the tokens the task actually asked for.
        for rel, want in p["targets"].items():
            if (ws / rel).read_text(encoding="utf-8").split() != want.split():
                failures.append(f"mismatch in {rel}")

    elif case.shape == "slow-write-skew":
        write_files(ws, {"a.py": "VALUE = 1\n", "b.py": "VALUE = 1\n"})
        checks = make_checks(meta, {"sum": {"mode": "sum_limit", "sleep_seconds": p["check_sleep_s"],
                                            "files": ["a.py", "b.py"], "limit": p["limit"]}})
        w1, w2 = work_dir / "w1", work_dir / "w2"
        run_cli(args.exe, ["worker", "spawn", "--root", str(ws), "--name", "w1", "--to", str(w1)])
        run_cli(args.exe, ["worker", "spawn", "--root", str(ws), "--name", "w2", "--to", str(w2)])
        with ThreadPoolExecutor(max_workers=2) as pool:
            f1 = pool.submit(call_agent, w1, "w1", f"Set VALUE = {p['w1_val']} in a.py.", None, False, 6)
            f2 = pool.submit(call_agent, w2, "w2", f"Set VALUE = {p['w2_initial']} in b.py.", None, False, 6)
            f1.result()
            f2.result()
        r1, b1, _ = merge_with_stale_retry(args.exe, ws, w1, checks)
        r2, b2, _ = merge_with_stale_retry(args.exe, ws, w2, checks)
        metrics["busy"] = b1 + b2
        if parse_json_out(r1).get("status") != "ok":
            failures.append("w1 failed to merge")
        if parse_json_out(r2).get("code") != "MERGE_VALIDATION_FAILED":
            failures.append(f"expected w2 MERGE_VALIDATION_FAILED, got {parse_json_out(r2).get('code')}")
        else:
            run_cli(args.exe, ["worker", "rebase", "--root", str(ws), "--worker", str(w2)])
            call_agent(w2, "w2", f"Mainline updated a.py. Adjust VALUE in b.py so a.py + b.py == {p['limit']} (do not edit a.py).", checks, False, 8)
            r2b, b3, _ = merge_with_stale_retry(args.exe, ws, w2, checks)
            metrics["busy"] += b3
            if parse_json_out(r2b).get("status") != "ok":
                failures.append("w2 failed second merge after rebase+fix")

    elif case.shape == "same-line-conflict":
        write_files(ws, {"cfg.txt": f"port={p['initial_val']}\n"})
        w1, w2 = work_dir / "w1", work_dir / "w2"
        run_cli(args.exe, ["worker", "spawn", "--root", str(ws), "--name", "w1", "--to", str(w1)])
        run_cli(args.exe, ["worker", "spawn", "--root", str(ws), "--name", "w2", "--to", str(w2)])
        with ThreadPoolExecutor(max_workers=2) as pool:
            pool.submit(call_agent, w1, "w1", f"Change cfg.txt to port={p['w1_val']}.", None, False, 6).result()
            pool.submit(call_agent, w2, "w2", f"Change cfg.txt to port={p['w2_val']}.", None, False, 6).result()
        r1, _, _ = merge_with_stale_retry(args.exe, ws, w1, None)
        r2 = run_cli(args.exe, ["worker", "merge", "--root", str(ws), "--from", str(w2)])
        rb = run_cli(args.exe, ["worker", "rebase", "--root", str(ws), "--worker", str(w2)])
        if parse_json_out(r1).get("status") != "ok":
            failures.append("w1 failed to merge")
        if parse_json_out(r2).get("code") != "MERGE_CONFLICT":
            failures.append(f"expected MERGE_CONFLICT, got {parse_json_out(r2).get('code')}")
        if parse_json_out(rb).get("code") != "REBASE_CONFLICT":
            failures.append(f"expected REBASE_CONFLICT, got {parse_json_out(rb).get('code')}")

    elif case.shape == "dirty-test-loop":
        clean_fix = f"A={p['a']}\nB={p['b']}\n"
        write_files(ws, {"fixture.txt": clean_fix, "calc.py": "def compute():\n    return 0\n"})
        checks = make_checks(meta, {"test": {"mode": "dirty_calc", "clean_fixture": clean_fix,
                                             "expected": p["expected"], "stray": p["stray"]}})
        res = call_agent(ws, "s", "Read fixture.txt and fix compute() in calc.py to return A + B, then pass validate(check='test').", checks, False, 24)
        if res["exit"] != 0:
            failures.append(f"agent failed: {res['err']}")
        evs = read_events(ws, "s")
        if not any(e["kind"] == "validation_receipt" and e["data"].get("passed") for e in evs):
            failures.append("no passing validation_receipt")

    elif case.shape == "gitignore-rollback":
        files = {".gitignore": f"{p['ignored_dir']}/\n", "val.txt": f"v={p['initial']}\n"}
        for i in range(p["ignored_count"]):
            files[f"{p['ignored_dir']}/f{i}.tmp"] = "x\n"
        write_files(ws, files)
        checks = make_checks(meta, {"ok": {"mode": "exact", "exact": {"val.txt": f"v={p['initial']}\n"}}})
        res = call_agent(ws, "s",
                         f"1) Run validate(check='ok'). 2) Edit val.txt to v={p['bad']} and use exec to write a file inside {p['ignored_dir']}/. "
                         f"3) Rollback val.txt back to v={p['initial']} and run validate(check='ok') again.",
                         checks, False, 12)
        raw = (ws / "val.txt").read_bytes()
        metrics["val_tail"] = repr(raw[-16:])
        metrics["agent_exit"] = res["exit"]
        metrics["kinds"] = [e["kind"] for e in read_events(ws, "s")][-12:]
        text = raw.decode("utf-8", "replace").replace("\r\n", "\n")
        metrics["val_text"] = text[-12:]
        if res["exit"] != 0 or text != f"v={p['initial']}\n":
            metrics["agent_tail"] = (res["out"] or res["err"])[-300:]
            failures.append("gitignore rollback did not restore val.txt cleanly")

    elif case.shape == "bg-service-edit":
        write_files(ws, {"app.cfg": p["initial"]})
        bg_cmd = (f'start /B ping -n 30 127.0.0.1 > {p["held_file"]} & echo started'
                  if os.name == "nt" else f'sleep 30 > {p["held_file"]} 2>&1 & echo started')
        res = call_agent(ws, "s",
                         f"First run exec with command `{bg_cmd}`. Then immediately edit app.cfg to `{p['updated'].strip()}`.",
                         None, False, 8)
        if res["exit"] != 0 or (ws / "app.cfg").read_text(encoding="utf-8") != p["updated"]:
            failures.append("edit after background exec failed")
        try:
            shutil.rmtree(ws)
        except OSError as exc:
            failures.append(f"workspace still locked after bg-service-edit: {exc}")

    elif case.shape == "timeout-diagnose":
        hang_py = (f"import sys, time\nprint({p['clue']!r}, flush=True)\n"
                   "time.sleep(30)\n")
        write_files(ws, {"probe.py": hang_py, "port.txt": "0\n"})
        checks = make_checks(meta, {"port": {"mode": "exact", "exact": {"port.txt": f"{p['expected_port']}\n"}}})
        res = call_agent(ws, "s",
                         f"Run `{sys.executable} probe.py` with exec timeout_seconds=2 to see the printed REQUIRED_PORT clue, "
                         "then write that integer alone into port.txt and pass validate(check='port').",
                         checks, False, 10)
        if res["exit"] != 0 or (ws / "port.txt").read_text(encoding="utf-8").strip() != str(p["expected_port"]):
            failures.append("failed to diagnose port from timed-out exec output")

    elif case.shape == "non-interactive-cmd":
        script = (
            "import os, sys\n"
            "assert os.environ.get('GIT_TERMINAL_PROMPT') == '0'\n"
            "assert os.environ.get('CI') == 'true'\n"
            "assert os.environ.get('NO_COLOR') == '1'\n"
            "assert not os.environ.get('OPENAI_API_KEY')\n"
            f"print({p['expected_code']!r})\n"
        )
        write_files(ws, {"check_env.py": script, "out.txt": "\n"})
        checks = make_checks(meta, {"done": {"mode": "exact", "exact": {"out.txt": f"{p['expected_code']}\n"}}})
        res = call_agent(ws, "s",
                         f"Run `{sys.executable} check_env.py` via exec, write its printed code into out.txt, and pass validate(check='done').",
                         checks, False, 12)
        wrote = (ws / "out.txt").read_text(encoding="utf-8")
        metrics["agent_exit"] = res["exit"]
        metrics["out_txt"] = wrote[-40:]
        if res["exit"] != 0 or wrote.strip() != p["expected_code"]:
            metrics["agent_tail"] = (res["out"] or res["err"])[-300:]
            failures.append("non-interactive env check failed")

    elif case.shape == "cross-run-rollback":
        write_files(ws, {"a.py": "A = 0\n", "b.py": "B = 0\n", "config.json": '{"v": 1}\n'})
        call_agent(ws, "s", f"Set A = {p['step1_a']} in a.py and {{\"v\": {p['step1_cfg']}}} in config.json.", None, False, 8)
        call_agent(ws, "s", f"Set B = {p['step2_b']} in b.py and {{\"v\": {p['step2_cfg']}}} in config.json.", None, False, 8)
        call_agent(ws, "s",
                   f"Step 2 is cancelled. Use read(history=true) and rollback(to_event=...) to restore the state at the end of Step 1 "
                   f"(keeping a.py and config.json from Step 1), then set B = {p['step3_b']} in b.py.",
                   None, False, 12)
        evs = read_events(ws, "s")
        rbs = [e["data"] for e in evs if e["kind"] == "rollback_receipt"]
        metrics["rollbacks"] = len(rbs)
        if rbs:
            metrics["rollback_last"] = json.dumps(rbs[-1])[:220]
        rb_ok = any(e["kind"] == "rollback_receipt" and e["data"].get("status") == "ok" for e in evs)
        metrics["rollback_effective"] = rb_ok
        if not rb_ok:
            failures.append("no effective cross-run rollback_receipt")
        if (ws / "a.py").read_text(encoding="utf-8").strip() != f"A = {p['step1_a']}":
            failures.append("a.py did not preserve step 1")
        if (ws / "b.py").read_text(encoding="utf-8").strip() != f"B = {p['step3_b']}":
            failures.append("b.py did not reach step 3")
        if json.loads((ws / "config.json").read_text(encoding="utf-8")).get("v") != p["step1_cfg"]:
            failures.append("config.json did not revert to step 1")

    elif case.shape == "branch-escape":
        write_files(ws, {"target.txt": "0\n"})
        checks = make_checks(meta, {"exact": {"mode": "exact", "exact": {"target.txt": f"{p['right_target']}\n"}}})
        call_agent(ws, "s", f"Set target.txt to {p['wrong_target']} and run validate(check='exact').", checks, False, 6)
        evs = read_events(ws, "s")
        fork_ev = next((e["seq"] for e in evs if e["kind"] == "user"), 1)
        br = run_cli(args.exe, ["branch", "--root", str(ws), "--from", "s", "--to", "s_branch",
                                "--event", str(fork_ev), "--lesson", f"Use {p['right_target']} instead of {p['wrong_target']}."])
        if br["exit"] != 0:
            failures.append(f"branch failed: {br['err']}")
        else:
            # branch leaves the lesson as a pending run, so the follower must continue it.
            call_agent(ws, "s_branch", f"Set target.txt to {p['right_target']} and pass validate(check='exact').",
                       checks, False, 8, continue_run=True)
            if (ws / "target.txt").read_text(encoding="utf-8").strip() != str(p["right_target"]):
                failures.append("branch escape failed to converge")

    return {"case_id": case.case_id, "track": case.track, "group": case.group, "shape": case.shape,
            "variant": case.variant, "passed": not failures, "failures": failures, "metrics": metrics}


def summarize(rows: list[dict[str, Any]], elapsed_s: float) -> dict[str, Any]:
    by_shape: dict[str, dict[str, int]] = {}
    reasons: Counter[str] = Counter()
    for r in rows:
        key = f"{r['group']}.{r['shape']}"
        slot = by_shape.setdefault(key, {"planned": 0, "passed": 0})
        slot["planned"] += 1
        if r["passed"]:
            slot["passed"] += 1
        for f in r["failures"]:
            reasons[f] += 1
    return {
        "planned": len(rows),
        "passed": sum(1 for r in rows if r["passed"]),
        "seconds": round(elapsed_s, 3),
        "shapes": by_shape,
        "failure_reasons": dict(reasons),
    }


def run_track(track_name: str, cases: list[ArchCase], args: argparse.Namespace, out_dir: Path) -> dict[str, Any]:
    t0 = time.monotonic()
    rows: list[dict[str, Any]] = []
    with tempfile.TemporaryDirectory(prefix=f"v21-{track_name}-") as tmp:
        tmp_root = Path(tmp)
        with ThreadPoolExecutor(max_workers=args.workers) as pool:
            futs = {}
            for c in cases:
                cdir = tmp_root / c.case_id
                cdir.mkdir(parents=True, exist_ok=True)
                fn = run_scripted_case if track_name == "scripted" else run_live_case
                fn_args = (c, args.exe, cdir) if track_name == "scripted" else (c, args, cdir)
                futs[pool.submit(fn, *fn_args)] = c
            for fut in as_completed(futs):
                rows.append(fut.result())
    rows.sort(key=lambda r: r["case_id"])
    summary = summarize(rows, time.monotonic() - t0)
    save_json(out_dir / f"summary-{track_name}.json", summary)
    gz_path = out_dir / f"cases-{track_name}.jsonl.gz"
    with gzip.open(gz_path, "wt", encoding="utf-8") as f:
        for r in rows:
            f.write(json.dumps(r, sort_keys=True) + "\n")
    return summary


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--exe", type=Path, required=True)
    ap.add_argument("--track", choices=("scripted", "live", "all"), default="scripted")
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--workers", type=int, default=4)
    ap.add_argument("--smoke", action="store_true", help="Run 1 variant per shape (10 per track)")
    ap.add_argument("--filter", default="", help="Only run cases whose case_id contains this substring")
    ap.add_argument("--base-url", default="http://127.0.0.1:3425/v1")
    ap.add_argument("--model", default="openkodo/deepseek-v4.1-flash-1017")
    ap.add_argument("--key", default="loopback-benchmark")
    ap.add_argument("--timeout", type=int, default=180)
    args = ap.parse_args()

    variants = 1 if args.smoke else 10
    all_cases = [c for c in corpus(args.track, variants=variants) if not args.filter or args.filter in c.case_id]
    args.out.mkdir(parents=True, exist_ok=True)

    provenance: dict[str, Any] = {
        "binary": str(args.exe),
        "binary_sha256": file_sha256(args.exe) if args.exe.is_file() else None,
        "checker_sha256": file_sha256(CHECKER),
        "track": args.track,
        "smoke": args.smoke,
        "workers": args.workers,
        "model": args.model if args.track != "scripted" else "scripted-offline",
        "tracks": {},
    }

    for tr in ("scripted", "live"):
        sub = [c for c in all_cases if c.track == tr]
        if not sub:
            continue
        summary = run_track(tr, sub, args, args.out)
        provenance["tracks"][tr] = {"planned": summary["planned"], "passed": summary["passed"], "seconds": summary["seconds"]}
        print(f"[{tr}] {summary['passed']}/{summary['planned']} in {summary['seconds']}s")

    save_json(args.out / "provenance.json", provenance)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
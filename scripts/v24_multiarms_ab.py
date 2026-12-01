#!/usr/bin/env python3
"""Three-arm v2.4 A/B runner.

Arm A: v2.3 tag binary (no folding, no ledger, no working set, no GC).
Arm B: v2.4 HEAD binary with ``--rot-gc-pct 0`` (Phase 1-3 on, GC shadow only).
Arm C: v2.4 HEAD binary with ``--rot-gc-pct 40`` (everything on).

Every case runs against all three arms from an identical workspace.  Grading is
the case's own data: expected final token, answer file, and file substring
expectations.  Token accounting comes from the session journal.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import subprocess
import sys
import threading
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path

SCRIPT_DIR = Path(__file__).resolve().parent
sys.path.insert(0, str(SCRIPT_DIR))

from v22_long_horizon_ab import analyze_journal  # noqa: E402
from v24_multiarms_cases import QUOTA_SPEC, Case, corpus  # noqa: E402

CHECKER = SCRIPT_DIR / "v24_multi_checker.py"
ARMS = ("A", "B", "C")
ROT_PCT = {"A": None, "B": 0, "C": 40}


def sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def write_files(root: Path, files: dict[str, str]) -> None:
    for rel, text in files.items():
        path = root / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")


def setup_arm(case: Case, arm_dir: Path) -> tuple[Path, Path | None]:
    ws = arm_dir / "ws"
    ws.mkdir(parents=True, exist_ok=True)
    write_files(ws, case.files)
    checks_path: Path | None = None
    if case.quota_check:
        spec_path = arm_dir / "quota-spec.json"
        spec_path.write_text(json.dumps(QUOTA_SPEC), encoding="utf-8")
        checks_path = arm_dir / "checks.json"
        checks = {
            "quota": {
                "program": sys.executable,
                "args": ["-B", str(CHECKER), str(spec_path)],
                "inputs": [str(CHECKER), str(spec_path)],
                "timeout_seconds": 30,
            }
        }
        checks_path.write_text(json.dumps(checks), encoding="utf-8")
    return ws, checks_path


def rot_stats(ws: Path) -> dict:
    wal = ws / ".sourceharness" / "sessions" / "work" / "events.jsonl"
    empty = {
        "rot_gc_triggers": 0,
        "handoff_triggers": {},
        "stale_read_bytes_max": 0,
        "rolled_back_bytes_max": 0,
        "rot_pct_max": 0,
        "handoff_epochs": 0,
    }
    if not wal.is_file():
        return empty
    events = [json.loads(line) for line in wal.read_text(encoding="utf-8").splitlines() if line.strip()]
    handoffs = [event for event in events if event.get("kind") == "handoff"]
    triggers: dict[str, int] = {}
    for event in handoffs:
        trigger = str((event.get("data") or {}).get("trigger"))
        triggers[trigger] = triggers.get(trigger, 0) + 1
    return {
        "rot_gc_triggers": triggers.get("context_rot_gc", 0),
        "handoff_triggers": triggers,
        "stale_read_bytes_max": max(
            (int((event.get("data") or {}).get("stale_read_bytes") or 0) for event in handoffs),
            default=0,
        ),
        "rolled_back_bytes_max": max(
            (int((event.get("data") or {}).get("rolled_back_bytes") or 0) for event in handoffs),
            default=0,
        ),
        "rot_pct_max": max((int((event.get("data") or {}).get("rot_pct") or 0) for event in handoffs), default=0),
        "handoff_epochs": len(handoffs),
    }


def verify(case: Case, ws: Path, returncode: int, stdout: str) -> tuple[bool, list[str]]:
    reasons: list[str] = []
    if returncode != 0:
        reasons.append(f"exit={returncode}")
    if case.expect_stdout not in stdout:
        reasons.append("missing_done")
    if case.answer_file and case.answer_value is not None:
        path = ws / case.answer_file
        got = path.read_text(encoding="utf-8").strip() if path.is_file() else ""
        if got != case.answer_value:
            reasons.append(f"answer:{got[:80]!r}!={case.answer_value!r}")
    for rel, needles in case.file_contains.items():
        path = ws / rel
        text = path.read_text(encoding="utf-8") if path.is_file() else ""
        for needle in needles:
            if needle not in text:
                reasons.append(f"{rel}:missing {needle!r}")
    for rel, needles in case.file_absent.items():
        path = ws / rel
        text = path.read_text(encoding="utf-8") if path.is_file() else ""
        for needle in needles:
            if needle in text:
                reasons.append(f"{rel}:stale {needle!r}")
    return not reasons, reasons


def run_one(case: Case, arm: str, exe: Path, args: argparse.Namespace) -> dict:
    arm_dir = Path(args.out).resolve() / "cases" / case.id / arm
    if arm_dir.exists():
        import shutil

        shutil.rmtree(arm_dir)
    arm_dir.mkdir(parents=True, exist_ok=True)
    ws, checks_path = setup_arm(case, arm_dir)

    cmd = [
        str(exe),
        "agent",
        "--root",
        str(ws),
        "--session",
        "work",
        "--model",
        args.model,
        "--max-turns",
        str(case.max_turns),
        "--context-window",
        str(case.window),
        "--prompt",
        case.prompt,
    ]
    if checks_path is not None:
        cmd += ["--checks", str(checks_path)]
    if ROT_PCT[arm] is not None:
        cmd += ["--rot-gc-pct", str(ROT_PCT[arm])]

    env = os.environ.copy()
    for key in list(env):
        if key.startswith("OPENAI_") or key.startswith("SOURCE_HARNESS_"):
            env.pop(key, None)
    env["OPENAI_BASE_URL"] = args.base_url
    env["OPENAI_API_KEY"] = args.key

    started = time.monotonic()
    try:
        proc = subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=args.timeout,
            env=env,
        )
        returncode = proc.returncode
        stdout = proc.stdout or ""
        stderr = proc.stderr or ""
    except subprocess.TimeoutExpired as exc:
        returncode = -9
        stdout = exc.stdout if isinstance(exc.stdout, str) else ""
        stderr = "timeout"
    wall = round(time.monotonic() - started, 2)

    passed, reasons = verify(case, ws, returncode, stdout)
    base = analyze_journal(ws, "work")
    stats = rot_stats(ws)
    row = {
        "case_id": case.id,
        "shape": case.shape,
        "arm": arm,
        "passed": passed,
        "reasons": reasons,
        "wall_s": wall,
        "exit": returncode,
        "stdout_tail": (stdout or "")[-300:],
        "stderr_tail": (stderr or "")[-300:],
    }
    row.update(base)
    row.update(stats)
    row["input_all"] = int(base.get("input_tokens_with_notes") or base.get("input_tokens") or 0)
    row["cached_all"] = int(base.get("cached_input_tokens_with_notes") or base.get("cached_input_tokens") or 0)
    row["effective_cost"] = round(row["input_all"] - 0.9 * row["cached_all"], 1)
    return row


def summarize(rows: list[dict], exe_paths: dict[str, Path], args: argparse.Namespace) -> dict:
    def aggregate(items: list[dict]) -> dict:
        cases = len(items)
        passed = sum(1 for item in items if item["passed"])
        input_all = sum(item["input_all"] for item in items)
        cached_all = sum(item["cached_all"] for item in items)
        output = sum(int(item.get("output_tokens") or 0) for item in items)
        effective = sum(item["effective_cost"] for item in items)
        triggers: dict[str, int] = {}
        for item in items:
            for name, count in (item.get("handoff_triggers") or {}).items():
                triggers[name] = triggers.get(name, 0) + int(count)
        return {
            "cases": cases,
            "passed": passed,
            "pass_pct": round(passed / cases * 100.0, 2) if cases else 0.0,
            "input_tokens": input_all,
            "cached_input_tokens": cached_all,
            "output_tokens": output,
            "cache_hit_pct": round(cached_all / input_all * 100.0, 2) if input_all else 0.0,
            "effective_cost": round(effective, 1),
            "effective_cost_per_case": round(effective / cases, 1) if cases else 0.0,
            "peak_input_tokens_max": max((int(item.get("peak_input_tokens") or 0) for item in items), default=0),
            "requests_mean": round(sum(int(item.get("requests") or 0) for item in items) / cases, 2) if cases else 0.0,
            "handoffs": sum(int(item.get("handoff_count") or 0) for item in items),
            "handoff_triggers": triggers,
            "rot_gc_triggers": sum(int(item.get("rot_gc_triggers") or 0) for item in items),
            "degraded": sum(int(item.get("handoff_degraded") or 0) for item in items),
            "stale_read_bytes_max": max((int(item.get("stale_read_bytes_max") or 0) for item in items), default=0),
            "rot_pct_max": max((int(item.get("rot_pct_max") or 0) for item in items), default=0),
            "wall_mean_s": round(sum(item["wall_s"] for item in items) / cases, 2) if cases else 0.0,
            "wall_total_s": round(sum(item["wall_s"] for item in items), 1),
            "epoch_prefix_pairs": sum(int(item.get("epoch_prefix_pairs") or 0) for item in items),
            "epoch_prefix_exact_pairs": sum(int(item.get("epoch_prefix_exact_pairs") or 0) for item in items),
        }

    summary: dict = {
        "model": args.model,
        "base_url": args.base_url,
        "workers": args.workers,
        "binaries": {arm: {"path": str(path), "sha256": sha256(path)} for arm, path in exe_paths.items()},
        "arms": {},
        "by_shape": {},
    }
    for arm in ARMS:
        arm_rows = [row for row in rows if row["arm"] == arm]
        summary["arms"][arm] = aggregate(arm_rows)
        summary["by_shape"][arm] = {
            shape: aggregate([row for row in arm_rows if row["shape"] == shape])
            for shape in sorted({row["shape"] for row in arm_rows})
        }

    def saving(low: str, high: str) -> dict:
        a = summary["arms"][low]
        b = summary["arms"][high]
        return {
            "pass_pct_delta": round(b["pass_pct"] - a["pass_pct"], 2),
            "input_saving_pct": round((a["input_tokens"] - b["input_tokens"]) / a["input_tokens"] * 100.0, 2)
            if a["input_tokens"]
            else 0.0,
            "effective_cost_delta_pct": round((b["effective_cost"] - a["effective_cost"]) / a["effective_cost"] * 100.0, 2)
            if a["effective_cost"]
            else 0.0,
        }

    summary["b_vs_a"] = saving("A", "B")
    summary["c_vs_a"] = saving("A", "C")
    summary["c_vs_b"] = saving("B", "C")
    summary["failures"] = [
        {"case_id": row["case_id"], "arm": row["arm"], "reasons": row["reasons"]}
        for row in rows
        if not row["passed"]
    ]
    return summary


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--exe-v24", required=True)
    parser.add_argument("--exe-v23", required=True)
    parser.add_argument("--out", required=True)
    parser.add_argument("--workers", type=int, default=50)
    parser.add_argument("--model", default="openkodo/deepseek-v4.1-flash-1017")
    parser.add_argument("--base-url", default="http://127.0.0.1:3425/v1")
    parser.add_argument("--key", default="loopback-benchmark")
    parser.add_argument("--timeout", type=int, default=300)
    parser.add_argument("--smoke", action="store_true")
    parser.add_argument("--limit", type=int, default=0)
    parser.add_argument("--filter", default="")
    parser.add_argument("--resume", action="store_true")
    args = parser.parse_args()

    cases = corpus()
    if args.filter:
        cases = [case for case in cases if args.filter in case.id]
    if args.smoke:
        cases = [case for case in cases if case.id.endswith(".00")]
    if args.limit:
        cases = cases[: args.limit]
    if not cases:
        print("no cases selected", file=sys.stderr)
        return 2

    out = Path(args.out).resolve()
    out.mkdir(parents=True, exist_ok=True)
    exe_paths = {"A": Path(args.exe_v23).resolve(), "B": Path(args.exe_v24).resolve(), "C": Path(args.exe_v24).resolve()}

    rows: list[dict] = []
    seen: set[tuple[str, str]] = set()
    cases_path = out / "cases.jsonl"
    if args.resume and cases_path.is_file():
        for line in cases_path.read_text(encoding="utf-8").splitlines():
            if line.strip():
                row = json.loads(line)
                rows.append(row)
                seen.add((row["case_id"], row["arm"]))

    lock = threading.Lock()
    started = time.monotonic()
    handle = cases_path.open("a", encoding="utf-8")
    pending = [(case, arm) for case in cases for arm in ARMS if (case.id, arm) not in seen]
    print(f"{len(cases)} cases x 3 arms, {len(pending)} runs, {args.workers} workers", flush=True)

    def worker(case: Case, arm: str) -> dict:
        return run_one(case, arm, exe_paths[arm], args)

    try:
        with ThreadPoolExecutor(max_workers=args.workers) as pool:
            futures = {pool.submit(worker, case, arm): (case, arm) for case, arm in pending}
            done = 0
            for future in as_completed(futures):
                row = future.result()
                with lock:
                    rows.append(row)
                    handle.write(json.dumps(row) + "\n")
                    handle.flush()
                    done += 1
                    if done % 20 == 0 or done == len(pending):
                        print(f"  {done}/{len(pending)}", flush=True)
    finally:
        handle.close()

    elapsed = round(time.monotonic() - started, 1)
    summary = summarize(rows, exe_paths, args)
    summary["elapsed_s"] = elapsed
    summary["started_at"] = time.strftime("%Y-%m-%dT%H:%M:%S%z")
    (out / "summary.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")
    (out / "provenance.json").write_text(
        json.dumps(
            {
                "cases": len(cases),
                "runs": len(rows),
                "workers": args.workers,
                "model": args.model,
                "base_url": args.base_url,
                "elapsed_s": elapsed,
                "binaries": summary["binaries"],
            },
            indent=2,
        ),
        encoding="utf-8",
    )

    for arm in ARMS:
        agg = summary["arms"][arm]
        print(
            f"arm {arm}: pass {agg['passed']}/{agg['cases']} ({agg['pass_pct']}%) "
            f"input {agg['input_tokens']} cache {agg['cache_hit_pct']}% "
            f"effective {agg['effective_cost']} handoffs {agg['handoffs']} "
            f"rot_gc {agg['rot_gc_triggers']} wall {agg['wall_total_s']}s"
        )
    print("c_vs_b", json.dumps(summary["c_vs_b"]))
    print("failures", len(summary["failures"]))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

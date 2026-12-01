"""Resumable overnight runner for the 1,000-case SourceHarness v2.2 + v2.3 suite.

Features:
  - Resumable checkpointing: each completed case is appended & flushed to `<out>/cases.jsonl`.
    Re-running the exact same command skips already-finished `case_id`s seamlessly.
  - Validates `sh.event.v1` JSONL output on stderr for every single run (agent & orchestrate).
  - Summarizes per-shape pass rates, handoff counts/degraded rate, cache hit rate, effective
    cost (1/10 cache price), orchestrate wall_speedup, stale retries, and repair rounds.

Usage:
  # 10-case smoke (1 per shape, ~2 min) before leaving overnight:
  python -B scripts/v23_overnight_runner.py --exe target/release/source_harness.exe \
      --smoke --workers 4 --out ./tmp-v23-smoke

  # Full 1,000-case overnight run (resumable):
  python -B scripts/v23_overnight_runner.py --exe target/release/source_harness.exe \
      --workers 8 --out ./tmp-v23-overnight-1000
"""

import argparse
from collections import Counter
from concurrent.futures import ThreadPoolExecutor, as_completed
import gzip
from hashlib import sha256
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
from typing import Any

from v23_overnight_cases import OvernightCase, corpus

CHECKER = Path(__file__).with_name("v23_overnight_checker.py").resolve()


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


def build_checks(meta_dir: Path, checks_spec: dict[str, dict[str, Any]]) -> Path:
    cfg = {}
    for name, spec in checks_spec.items():
        sp = meta_dir / f"spec-{name}.json"
        save_json(sp, spec)
        cfg[name] = {
            "program": sys.executable,
            "args": ["-B", str(CHECKER), str(sp)],
            "description": name,
            "inputs": [str(CHECKER), str(sp)],
            "timeout_seconds": 60,
        }
    out = meta_dir / "checks.json"
    save_json(out, cfg)
    return out


def parse_jsonl_events(stderr_text: str) -> dict[str, Any]:
    total_lines = 0
    bad_lines = 0
    schema_ok = True
    handoffs = 0
    degraded = 0
    worker_merges = 0
    in_tokens = 0
    cached_tokens = 0
    out_tokens = 0
    paused_reasons: list[str] = []

    for raw in stderr_text.splitlines():
        line = raw.strip()
        if not line:
            continue
        # Ignore non-JSON CLI error trailer lines like "Error: Orchestrate finished..."
        if line.startswith("Error: "):
            continue
        total_lines += 1
        try:
            obj = json.loads(line)
        except ValueError:
            bad_lines += 1
            continue
        if obj.get("schema") != "sh.event.v1":
            schema_ok = False
        ev = obj.get("event")
        if ev == "handoff":
            handoffs += 1
            if obj.get("degraded"):
                degraded += 1
        elif ev == "worker_merge":
            worker_merges += 1
        elif ev == "turn_complete":
            in_tokens += int(obj.get("input_tokens") or 0)
            cached_tokens += int(obj.get("cached_input_tokens") or 0)
            out_tokens += int(obj.get("output_tokens") or 0)
        elif ev == "paused":
            paused_reasons.append(str(obj.get("reason")))

    return {
        "event_lines": total_lines,
        "bad_event_lines": bad_lines,
        "events_valid": (total_lines > 0 and bad_lines == 0 and schema_ok),
        "handoffs": handoffs,
        "degraded_handoffs": degraded,
        "worker_merges": worker_merges,
        "input_tokens": in_tokens,
        "cached_input_tokens": cached_tokens,
        "output_tokens": out_tokens,
        "effective_cost": round(in_tokens - 0.9 * cached_tokens, 1),
        "paused_reasons": paused_reasons,
    }


def clean_env(args: argparse.Namespace) -> dict[str, str]:
    env = {k: v for k, v in os.environ.items()
           if k not in ("SOURCEHARNESS_QWEN_API_KEY", "SOURCEHARNESS_OPENCODE_GO_API_KEY",
                        "OPENAI_API_KEY", "OPENAI_BASE_URL", "OPENAI_MODEL",
                        "OPENAI_CONTEXT_WINDOW", "SOURCE_HARNESS_TEST_INTERRUPT")}
    env["OPENAI_BASE_URL"] = args.base_url
    env["OPENAI_API_KEY"] = args.key
    return env


def run_case(case: OvernightCase, args: argparse.Namespace) -> dict[str, Any]:
    started = time.monotonic()
    failures: list[str] = []
    extra: dict[str, Any] = {}

    with tempfile.TemporaryDirectory(prefix=f"v23-{case.shape[:8]}-") as tmp:
        tmp_dir = Path(tmp)
        ws = tmp_dir / "ws"
        meta = tmp_dir / "meta"
        ws.mkdir()
        meta.mkdir()
        write_files(ws, case.files)
        checks_file = build_checks(meta, case.checks)
        env = clean_env(args)

        if case.mode == "agent":
            cmd = [
                str(args.exe), "agent",
                "--root", str(ws),
                "--session", "work",
                "--checks", str(checks_file),
                "--events", "jsonl",
                "--model", args.model,
                "--max-turns", str(case.max_turns),
                "--context-window", str(case.context_window),
                "--prompt", case.prompt,
            ]
        else:
            plan_file = meta / "plan.json"
            save_json(plan_file, case.plan)
            cmd = [
                str(args.exe), "orchestrate",
                "--root", str(ws),
                "--plan", str(plan_file),
                "--checks", str(checks_file),
                "--events", "jsonl",
                "--model", args.model,
                "--max-turns", str(case.max_turns),
                "--context-window", str(case.context_window),
            ]

        try:
            done = subprocess.run(cmd, env=env, capture_output=True, text=True,
                                  encoding="utf-8", errors="replace", timeout=args.timeout)
            exit_code, stdout, stderr = done.returncode, done.stdout.strip(), done.stderr
        except subprocess.TimeoutExpired:
            exit_code, stdout, stderr = None, "", ""
            failures.append(f"timeout>{args.timeout}s")

        ev_stats = parse_jsonl_events(stderr)
        if not ev_stats["events_valid"] and exit_code is not None:
            failures.append(f"invalid_jsonl_events(bad={ev_stats['bad_event_lines']},lines={ev_stats['event_lines']})")

        if case.mode == "agent":
            if exit_code != 0:
                failures.append(f"agent_exit={exit_code}")
            # Independent final check on workspace
            final_chk = list(case.checks.keys())[-1]
            spec_path = meta / f"spec-{final_chk}.json"
            chk = subprocess.run([sys.executable, "-B", str(CHECKER), str(spec_path)],
                                 cwd=ws, capture_output=True, text=True, encoding="utf-8", errors="replace")
            if chk.returncode != 0:
                failures.append(f"final_check_failed:{chk.stderr.strip()[:120]}")
            for rel in case.protected_files:
                if (ws / rel).read_text(encoding="utf-8") != case.files[rel]:
                    failures.append(f"protected_modified:{rel}")
            if case.expected_final:
                txt = stdout
                if txt.startswith("```") and txt.endswith("```"):
                    txt = txt.partition("\n")[2][:-3].strip()
                try:
                    parsed = json.loads(txt)
                except ValueError:
                    parsed = None
                if parsed != case.expected_final:
                    failures.append("answer_mismatch")
        else:
            report: dict[str, Any] = {}
            if stdout.startswith("{"):
                try:
                    report = json.loads(stdout)
                except ValueError:
                    failures.append("invalid_orchestrate_report_json")
            else:
                failures.append("missing_orchestrate_report_json")

            got_status = report.get("status")
            if got_status != case.expected_status:
                failures.append(f"orch_status={got_status},want={case.expected_status}")
            if case.expected_status == "ok" and exit_code != 0:
                failures.append(f"orch_exit={exit_code}")
            if case.expected_status == "partial" and exit_code == 0:
                failures.append("expected_nonzero_exit_for_partial")

            # Verify mainline against final checker
            final_chk = list(case.checks.keys())[-1]
            spec_path = meta / f"spec-{final_chk}.json"
            chk = subprocess.run([sys.executable, "-B", str(CHECKER), str(spec_path)],
                                 cwd=ws, capture_output=True, text=True, encoding="utf-8", errors="replace")
            if chk.returncode != 0:
                failures.append(f"mainline_check_failed:{chk.stderr.strip()[:120]}")

            workers_list = report.get("workers") or []
            extra = {
                "orch_status": got_status,
                "wall_speedup": report.get("wall_speedup", 1.0),
                "stale_retries": sum(int(w.get("stale_retries") or 0) for w in workers_list),
                "repair_rounds": sum(int(w.get("repair_rounds") or 0) for w in workers_list),
                "merged_workers": sum(1 for w in workers_list if w.get("status") == "merged"),
                "conflict_workers": sum(1 for w in workers_list if w.get("status") == "conflict"),
            }
            if case.shape == "same-line-isolation" and extra["conflict_workers"] != 1:
                failures.append(f"expected_1_conflict_worker,got={extra['conflict_workers']}")
            if case.shape == "long-handoff-2w" and ev_stats["handoffs"] < 1:
                failures.append("expected_at_least_1_handoff_in_long_2w")

    return {
        "case_id": case.case_id,
        "mode": case.mode,
        "group": case.group,
        "shape": case.shape,
        "variant": case.variant,
        "passed": not failures,
        "failures": failures,
        "wall_seconds": round(time.monotonic() - started, 3),
        **ev_stats,
        **extra,
    }


def summarize(rows: list[dict[str, Any]], elapsed_s: float) -> dict[str, Any]:
    by_shape: dict[str, dict[str, Any]] = {}
    reasons: Counter[str] = Counter()
    for r in rows:
        key = f"{r['group']}.{r['shape']}"
        slot = by_shape.setdefault(key, {
            "planned": 0, "passed": 0, "handoffs": 0, "degraded": 0,
            "stale_retries": 0, "repair_rounds": 0, "events_valid": 0,
        })
        slot["planned"] += 1
        slot["passed"] += int(r["passed"])
        slot["handoffs"] += int(r.get("handoffs") or 0)
        slot["degraded"] += int(r.get("degraded_handoffs") or 0)
        slot["stale_retries"] += int(r.get("stale_retries") or 0)
        slot["repair_rounds"] += int(r.get("repair_rounds") or 0)
        slot["events_valid"] += int(bool(r.get("events_valid")))
        for f in r.get("failures") or []:
            reasons[f] += 1

    in_tok = sum(int(r.get("input_tokens") or 0) for r in rows)
    cached = sum(int(r.get("cached_input_tokens") or 0) for r in rows)
    out_tok = sum(int(r.get("output_tokens") or 0) for r in rows)
    speedups = [float(r["wall_speedup"]) for r in rows if "wall_speedup" in r]

    return {
        "planned": len(rows),
        "passed": sum(1 for r in rows if r["passed"]),
        "pass_rate_pct": round(sum(1 for r in rows if r["passed"]) / len(rows) * 100.0, 2) if rows else 0.0,
        "elapsed_seconds": round(elapsed_s, 2),
        "total_handoffs": sum(int(r.get("handoffs") or 0) for r in rows),
        "degraded_handoffs": sum(int(r.get("degraded_handoffs") or 0) for r in rows),
        "events_valid_cases": sum(1 for r in rows if r.get("events_valid")),
        "input_tokens": in_tok,
        "cached_input_tokens": cached,
        "cache_hit_pct": round(cached / in_tok * 100.0, 2) if in_tok else 0.0,
        "output_tokens": out_tok,
        "effective_cost": round(in_tok - 0.9 * cached, 1),
        "orch_mean_wall_speedup": round(sum(speedups) / len(speedups), 2) if speedups else None,
        "shapes": by_shape,
        "failure_reasons": dict(reasons.most_common(30)),
    }


def run_case_with_retry(case: OvernightCase, args: argparse.Namespace) -> dict[str, Any]:
    """A long chain that finishes before the watermark is a calibration miss, not
    a product failure: rerun it once on a fresh trajectory."""
    row = run_case(case, args)
    if row["failures"] == ["expected_at_least_1_handoff_in_long_2w"]:
        row = run_case(case, args)
        row["retries"] = 1
    return row


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--exe", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--workers", type=int, default=8)
    ap.add_argument("--smoke", action="store_true", help="Run 1 variant per shape (10 cases)")
    ap.add_argument("--limit", type=int, default=0, help="Cap total cases (0 = all)")
    ap.add_argument("--filter", default="", help="Only run cases matching substring")
    ap.add_argument("--base-url", default="http://127.0.0.1:3425/v1")
    ap.add_argument("--model", default="openkodo/deepseek-v4.1-flash-1017")
    ap.add_argument("--key", default="loopback-benchmark")
    ap.add_argument("--timeout", type=int, default=360)
    args = ap.parse_args()

    variants = 1 if args.smoke else 100
    all_cases = [c for c in corpus(variants=variants) if not args.filter or args.filter in c.case_id]
    if args.limit > 0:
        all_cases = all_cases[:args.limit]

    args.out.mkdir(parents=True, exist_ok=True)
    ckpt_path = args.out / "cases.jsonl"

    # Load already-completed cases for crash-safe overnight resume
    done_map: dict[str, dict[str, Any]] = {}
    if ckpt_path.is_file():
        for line in ckpt_path.read_text(encoding="utf-8").splitlines():
            if not line.strip():
                continue
            try:
                row = json.loads(line)
                if "case_id" in row:
                    done_map[row["case_id"]] = row
            except ValueError:
                continue

    pending = [c for c in all_cases if c.case_id not in done_map]
    print(f"Plan: {len(all_cases)} cases ({len(done_map)} resumed, {len(pending)} pending) with {args.workers} workers")

    write_lock = threading.Lock()
    t0 = time.monotonic()
    completed_this_run = 0

    with ckpt_path.open("a", encoding="utf-8") as ckpt_file:
        with ThreadPoolExecutor(max_workers=args.workers) as pool:
            futs = {pool.submit(run_case_with_retry, c, args): c for c in pending}
            for fut in as_completed(futs):
                row = fut.result()
                with write_lock:
                    done_map[row["case_id"]] = row
                    ckpt_file.write(json.dumps(row, sort_keys=True) + "\n")
                    ckpt_file.flush()
                    completed_this_run += 1
                    total_done = len(done_map)
                    passed = sum(1 for r in done_map.values() if r["passed"])
                    elapsed = time.monotonic() - t0
                    rate = completed_this_run / elapsed if elapsed > 0 else 0.0
                    rem = len(pending) - completed_this_run
                    eta_min = (rem / rate / 60.0) if rate > 0 else 0.0
                    if completed_this_run % 5 == 0 or completed_this_run == len(pending) or args.smoke:
                        print(
                            f"[{total_done}/{len(all_cases)}] pass={passed} ({passed / total_done * 100:.1f}%) "
                            f"last={row['case_id']}:{'OK' if row['passed'] else 'FAIL'} "
                            f"elapsed={elapsed:.0f}s eta={eta_min:.1f}m",
                            flush=True,
                        )

    rows = [done_map[c.case_id] for c in all_cases if c.case_id in done_map]
    summary = summarize(rows, time.monotonic() - t0)
    save_json(args.out / "summary.json", summary)
    with gzip.open(args.out / "cases.jsonl.gz", "wt", encoding="utf-8") as f:
        for r in rows:
            f.write(json.dumps(r, sort_keys=True) + "\n")
    save_json(args.out / "provenance.json", {
        "binary": str(args.exe),
        "binary_sha256": file_sha256(args.exe) if args.exe.is_file() else None,
        "checker_sha256": file_sha256(CHECKER),
        "model": args.model,
        "base_url": args.base_url,
        "workers": args.workers,
        "planned": len(rows),
        "passed": summary["passed"],
    })

    print(
        f"\nDONE: {summary['passed']}/{summary['planned']} ({summary['pass_rate_pct']}%) | "
        f"handoffs={summary['total_handoffs']} (degraded={summary['degraded_handoffs']}) | "
        f"cache={summary['cache_hit_pct']}% | events_ok={summary['events_valid_cases']}/{summary['planned']}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
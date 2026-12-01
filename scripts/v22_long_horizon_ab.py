"""Paired A/B long-horizon benchmark runner for SourceHarness v2.2 Checkpoint Handoff.

Compares identical starting workspaces across two arms:
  - Arm A (control):   --context-window 0       (automatic handoff disabled)
  - Arm B (treatment): --context-window 12000   (automatic soft 65% / hard 82% handoff)

Usage:
  # 4-case smoke A/B (8 live runs):
  python -B scripts/v22_long_horizon_ab.py --exe target/debug/source_harness.exe --smoke \
      --workers 4 --context-window 12000 --out ./tmp-v22-ab-smoke

  # Full 20-case A/B (40 live runs):
  python -B scripts/v22_long_horizon_ab.py --exe target/debug/source_harness.exe \
      --workers 4 --context-window 12000 --out ./tmp-v22-ab
"""

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import gzip
from hashlib import sha256
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from typing import Any

from v22_long_horizon_cases import LongCase, corpus

CHECKER = Path(__file__).with_name("v22_long_horizon_checker.py").resolve()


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
            "timeout_seconds": 30,
        }
    out = meta_dir / "checks.json"
    save_json(out, cfg)
    return out


def read_blob_json(session_dir: Path, digest: str) -> Any:
    primary = session_dir / "blobs" / digest
    if primary.is_file():
        return json.loads(primary.read_text(encoding="utf-8"))
    shared = session_dir.parent.parent / "blobs" / digest
    if shared.is_file():
        return json.loads(shared.read_text(encoding="utf-8"))
    return None


def analyze_journal(ws: Path, session: str) -> dict[str, Any]:
    sdir = ws / ".sourceharness" / "sessions" / session
    wal = sdir / "events.jsonl"
    if not wal.is_file():
        return {"events": 0}
    events = [json.loads(line) for line in wal.read_text(encoding="utf-8").splitlines() if line.strip()]

    input_tokens = 0
    cached_tokens = 0
    output_tokens = 0
    total_tokens = 0
    peak_input = 0
    requests = 0
    note_input_tokens = 0
    note_cached_tokens = 0
    note_output_tokens = 0
    note_total_tokens = 0
    note_requests = 0

    handoffs: list[dict[str, Any]] = []
    epoch_prefix_pairs = 0
    epoch_prefix_exact = 0
    prev_input_items: list[Any] | None = None

    passed_checks_before_handoff: set[str] = set()
    post_handoff_regressions: list[str] = []
    seen_handoff = False
    latest_check_passed: dict[str, bool] = {}

    for ev in events:
        kind = ev.get("kind")
        data = ev.get("data") or {}
        if kind == "handoff":
            seen_handoff = True
            prev_input_items = None  # New epoch starts a fresh prefix
            note_usage = data.get("note_usage") or {}
            if note_usage:
                note_requests += 1
                note_input_tokens += int(note_usage.get("input_tokens") or 0)
                note_cached_tokens += int(note_usage.get("cached_input_tokens") or 0)
                note_output_tokens += int(note_usage.get("output_tokens") or 0)
                note_total_tokens += int(note_usage.get("total_tokens") or 0)
            handoffs.append({
                "epoch": data.get("epoch"),
                "trigger": data.get("trigger"),
                "degraded": bool(data.get("degraded")),
                "seed_bytes": data.get("seed_bytes", 0),
                "pre_tokens": data.get("pre_handoff_input_tokens"),
                "note_input_tokens": int(note_usage.get("input_tokens") or 0) if note_usage else 0,
            })
        elif kind == "model_request":
            req_hash = data.get("input")
            if isinstance(req_hash, str):
                body = read_blob_json(sdir, req_hash)
                if isinstance(body, dict) and isinstance(body.get("input"), list):
                    cur_items = body["input"]
                    if prev_input_items is not None:
                        epoch_prefix_pairs += 1
                        if len(cur_items) >= len(prev_input_items) and cur_items[:len(prev_input_items)] == prev_input_items:
                            epoch_prefix_exact += 1
                    prev_input_items = cur_items
        elif kind == "model_response":
            requests += 1
            usage = data.get("usage") or {}
            inp = int(usage.get("input_tokens") or 0)
            cached = int(usage.get("cached_input_tokens") or 0)
            out = int(usage.get("output_tokens") or 0)
            tot = int(usage.get("total_tokens") or (inp + out))
            input_tokens += inp
            cached_tokens += cached
            output_tokens += out
            total_tokens += tot
            if inp > peak_input:
                peak_input = inp
        elif kind == "validation_receipt":
            chk = data.get("check")
            ok = data.get("passed") is True
            if isinstance(chk, str):
                latest_check_passed[chk] = ok
                if not seen_handoff and ok:
                    passed_checks_before_handoff.add(chk)
                elif seen_handoff and (not ok) and chk in passed_checks_before_handoff:
                    post_handoff_regressions.append(chk)

    triggers = {"soft_milestone": 0, "hard_budget": 0, "manual": 0}
    degraded = 0
    seed_bytes = []
    for h in handoffs:
        tr = h.get("trigger")
        if tr in triggers:
            triggers[tr] += 1
        if h.get("degraded"):
            degraded += 1
        seed_bytes.append(int(h.get("seed_bytes") or 0))

    return {
        "requests": requests,
        "input_tokens": input_tokens,
        "cached_input_tokens": cached_tokens,
        "cache_hit_pct": round((cached_tokens / input_tokens * 100.0), 2) if input_tokens else 0.0,
        "output_tokens": output_tokens,
        "total_tokens": total_tokens,
        "peak_input_tokens": peak_input,
        "note_requests": note_requests,
        "note_input_tokens": note_input_tokens,
        "note_cached_input_tokens": note_cached_tokens,
        "note_output_tokens": note_output_tokens,
        "note_total_tokens": note_total_tokens,
        "input_tokens_with_notes": input_tokens + note_input_tokens,
        "cached_input_tokens_with_notes": cached_tokens + note_cached_tokens,
        "total_tokens_with_notes": total_tokens + note_total_tokens,
        "epoch_prefix_pairs": epoch_prefix_pairs,
        "epoch_prefix_exact_pairs": epoch_prefix_exact,
        "handoff_count": len(handoffs),
        "handoff_triggers": triggers,
        "handoff_degraded": degraded,
        "mean_seed_bytes": round(sum(seed_bytes) / len(seed_bytes), 1) if seed_bytes else 0.0,
        "post_handoff_regressions": post_handoff_regressions,
        "latest_check_passed": latest_check_passed,
    }


def run_arm(case: LongCase, arm_name: str, context_window: int, args: argparse.Namespace, arm_dir: Path) -> dict[str, Any]:
    ws = arm_dir / "ws"
    meta = arm_dir / "meta"
    ws.mkdir(parents=True, exist_ok=True)
    meta.mkdir(parents=True, exist_ok=True)
    write_files(ws, case.files)
    checks_file = build_checks(meta, case.checks)

    env = {k: v for k, v in os.environ.items()
           if k not in ("SOURCEHARNESS_QWEN_API_KEY", "SOURCEHARNESS_OPENCODE_GO_API_KEY",
                        "OPENAI_API_KEY", "OPENAI_BASE_URL", "OPENAI_MODEL",
                        "OPENAI_CONTEXT_WINDOW", "SOURCE_HARNESS_TEST_INTERRUPT")}
    env["OPENAI_BASE_URL"] = args.base_url
    env["OPENAI_API_KEY"] = args.key

    cmd = [
        str(args.exe), "agent",
        "--root", str(ws),
        "--session", "work",
        "--checks", str(checks_file),
        "--model", args.model,
        "--max-turns", str(args.max_turns),
        "--context-window", str(context_window),
        "--prompt", case.prompt,
    ]
    t0 = time.monotonic()
    try:
        done = subprocess.run(cmd, env=env, capture_output=True, text=True,
                              encoding="utf-8", errors="replace", timeout=args.timeout)
        exit_code, stdout, stderr = done.returncode, done.stdout.strip(), done.stderr.strip()
    except subprocess.TimeoutExpired:
        exit_code, stdout, stderr = None, "", f"timeout after {args.timeout}s"
    wall_s = round(time.monotonic() - t0, 3)

    failures: list[str] = []
    if exit_code != 0:
        failures.append(f"exit={exit_code}: {stderr[:160]}")

    # Independent final check execution against the live workspace
    final_check_name = list(case.checks.keys())[-1]
    spec_path = meta / f"spec-{final_check_name}.json"
    chk = subprocess.run([sys.executable, "-B", str(CHECKER), str(spec_path)],
                         cwd=ws, capture_output=True, text=True, encoding="utf-8", errors="replace")
    if chk.returncode != 0:
        failures.append(f"final_check({final_check_name}) failed: {chk.stderr.strip()[:160]}")

    # Protected-file amnesia check
    amnesia_files = []
    for rel in case.protected_files:
        p = ws / rel
        if not p.is_file() or p.read_text(encoding="utf-8") != case.files[rel]:
            amnesia_files.append(rel)
            failures.append(f"protected_modified:{rel}")

    # Final JSON answer check
    parsed = None
    txt = stdout.strip()
    if txt.startswith("```") and txt.endswith("```"):
        txt = txt.partition("\n")[2][:-3].strip()
    try:
        parsed = json.loads(txt)
    except ValueError:
        pass
    if parsed != case.expected_final:
        failures.append(f"answer_mismatch: got {stdout[:80]!r}")

    journal_stats = analyze_journal(ws, "work")
    return {
        "arm": arm_name,
        "context_window": context_window,
        "passed": not failures,
        "failures": failures,
        "wall_seconds": wall_s,
        "amnesia_files": amnesia_files,
        **journal_stats,
    }


def run_pair(case: LongCase, args: argparse.Namespace, case_dir: Path) -> dict[str, Any]:
    arm_a = run_arm(case, "A_no_handoff", 0, args, case_dir / "arm_a")
    arm_b = run_arm(case, "B_handoff", args.context_window, args, case_dir / "arm_b")
    delta_in_pct = (
        round((arm_b["input_tokens"] - arm_a["input_tokens"]) / arm_a["input_tokens"] * 100.0, 2)
        if arm_a.get("input_tokens") else 0.0
    )
    return {
        "case_id": case.case_id,
        "shape": case.shape,
        "variant": case.variant,
        "arm_a": arm_a,
        "arm_b": arm_b,
        "input_token_delta_pct": delta_in_pct,
    }


def summarize_ab(rows: list[dict[str, Any]], elapsed_s: float) -> dict[str, Any]:
    def agg(arm_key: str) -> dict[str, Any]:
        arms = [r[arm_key] for r in rows]
        in_tok = sum(a.get("input_tokens", 0) for a in arms)
        cached = sum(a.get("cached_input_tokens", 0) for a in arms)
        tot_tok = sum(a.get("total_tokens", 0) for a in arms)
        pairs = sum(a.get("epoch_prefix_pairs", 0) for a in arms)
        exact = sum(a.get("epoch_prefix_exact_pairs", 0) for a in arms)
        note_in = sum(a.get("note_input_tokens", 0) for a in arms)
        note_cached = sum(a.get("note_cached_input_tokens", 0) for a in arms)
        note_tot = sum(a.get("note_total_tokens", 0) for a in arms)
        return {
            "passed": sum(1 for a in arms if a["passed"]),
            "planned": len(arms),
            "total_input_tokens": in_tok,
            "cached_input_tokens": cached,
            "cache_hit_pct": round(cached / in_tok * 100.0, 2) if in_tok else 0.0,
            "total_tokens": tot_tok,
            "note_input_tokens": note_in,
            "note_cached_input_tokens": note_cached,
            "note_total_tokens": note_tot,
            "input_tokens_with_notes": in_tok + note_in,
            "total_tokens_with_notes": tot_tok + note_tot,
            "peak_input_tokens_max": max((a.get("peak_input_tokens", 0) for a in arms), default=0),
            "mean_requests": round(sum(a.get("requests", 0) for a in arms) / len(arms), 2) if arms else 0.0,
            "mean_wall_seconds": round(sum(a.get("wall_seconds", 0.0) for a in arms) / len(arms), 2) if arms else 0.0,
            "epoch_prefix_exact_pairs": exact,
            "epoch_prefix_pairs": pairs,
            "total_handoffs": sum(a.get("handoff_count", 0) for a in arms),
            "degraded_handoffs": sum(a.get("handoff_degraded", 0) for a in arms),
            "amnesia_protected_violations": sum(len(a.get("amnesia_files", [])) for a in arms),
            "post_handoff_regressions": sum(len(a.get("post_handoff_regressions", [])) for a in arms),
        }

    a_sum = agg("arm_a")
    b_sum = agg("arm_b")
    in_saving_pct = (
        round((a_sum["total_input_tokens"] - b_sum["total_input_tokens"]) / a_sum["total_input_tokens"] * 100.0, 2)
        if a_sum["total_input_tokens"] else 0.0
    )
    in_saving_pct_with_notes = (
        round((a_sum["input_tokens_with_notes"] - b_sum["input_tokens_with_notes"])
              / a_sum["input_tokens_with_notes"] * 100.0, 2)
        if a_sum["input_tokens_with_notes"] else 0.0
    )
    by_shape: dict[str, dict[str, int]] = {}
    for r in rows:
        slot = by_shape.setdefault(r["shape"], {"planned": 0, "a_passed": 0, "b_passed": 0, "b_handoffs": 0})
        slot["planned"] += 1
        slot["a_passed"] += int(r["arm_a"]["passed"])
        slot["b_passed"] += int(r["arm_b"]["passed"])
        slot["b_handoffs"] += int(r["arm_b"].get("handoff_count", 0))

    return {
        "planned_pairs": len(rows),
        "elapsed_seconds": round(elapsed_s, 3),
        "arm_a_no_handoff": a_sum,
        "arm_b_handoff": b_sum,
        "b_vs_a_input_token_saving_pct": in_saving_pct,
        "b_vs_a_input_token_saving_pct_incl_handoff_notes": in_saving_pct_with_notes,
        "shapes": by_shape,
    }


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--exe", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--workers", type=int, default=4)
    ap.add_argument("--smoke", action="store_true", help="Run 1 variant per shape (4 pairs = 8 live runs)")
    ap.add_argument("--filter", default="")
    ap.add_argument("--context-window", type=int, default=12000, help="Context window for Arm B")
    ap.add_argument("--max-turns", type=int, default=45)
    ap.add_argument("--base-url", default="http://127.0.0.1:3425/v1")
    ap.add_argument("--model", default="openkodo/deepseek-v4.1-flash-1017")
    ap.add_argument("--key", default="loopback-benchmark")
    ap.add_argument("--timeout", type=int, default=300)
    args = ap.parse_args()

    variants = 1 if args.smoke else 5
    cases = [c for c in corpus(variants=variants) if not args.filter or args.filter in c.case_id]
    args.out.mkdir(parents=True, exist_ok=True)

    t0 = time.monotonic()
    rows: list[dict[str, Any]] = []
    with tempfile.TemporaryDirectory(prefix="v22-ab-") as tmp:
        tmp_root = Path(tmp)
        with ThreadPoolExecutor(max_workers=args.workers) as pool:
            futs = {}
            for c in cases:
                cdir = tmp_root / c.case_id
                cdir.mkdir(parents=True, exist_ok=True)
                futs[pool.submit(run_pair, c, args, cdir)] = c
            for fut in as_completed(futs):
                rows.append(fut.result())

    rows.sort(key=lambda r: r["case_id"])
    summary = summarize_ab(rows, time.monotonic() - t0)
    save_json(args.out / "summary-ab.json", summary)
    with gzip.open(args.out / "cases-ab.jsonl.gz", "wt", encoding="utf-8") as f:
        for r in rows:
            f.write(json.dumps(r, sort_keys=True) + "\n")
    save_json(args.out / "provenance.json", {
        "binary": str(args.exe),
        "binary_sha256": file_sha256(args.exe) if args.exe.is_file() else None,
        "checker_sha256": file_sha256(CHECKER),
        "model": args.model,
        "base_url": args.base_url,
        "context_window_arm_b": args.context_window,
        "max_turns": args.max_turns,
        "smoke": args.smoke,
        "planned_pairs": len(rows),
    })

    a, b = summary["arm_a_no_handoff"], summary["arm_b_handoff"]
    print(f"Arm A (no handoff): {a['passed']}/{a['planned']} | in_tokens={a['total_input_tokens']:,} | peak={a['peak_input_tokens_max']:,}")
    print(f"Arm B (window={args.context_window}): {b['passed']}/{b['planned']} | in_tokens={b['total_input_tokens']:,} | peak={b['peak_input_tokens_max']:,} | handoffs={b['total_handoffs']} (degraded={b['degraded_handoffs']})")
    print(f"Input token saving (B vs A): {summary['b_vs_a_input_token_saving_pct']}% | incl handoff notes: {summary['b_vs_a_input_token_saving_pct_incl_handoff_notes']}% | B epoch prefix exact: {b['epoch_prefix_exact_pairs']}/{b['epoch_prefix_pairs']}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
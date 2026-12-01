"""Run the v2.2 endurance case as one A/B pair at a large context window.

Arm A never hands off; arm B uses the configured watermark window. The case is
the 44-module chain from v22_endurance_case, sized so arm A reaches roughly
90 K input tokens and crosses a 64 K watermark about halfway through.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import sys
import time
from datetime import datetime, timezone
from pathlib import Path

from v22_endurance_case import build_case
from v22_long_horizon_ab import run_pair, summarize_ab


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def exec_calls(ws: Path) -> int:
    events = ws / ".sourceharness" / "sessions" / "work" / "events.jsonl"
    if not events.is_file():
        return 0
    count = 0
    with events.open("r", encoding="utf-8", errors="replace") as handle:
        for line in handle:
            try:
                event = json.loads(line)
            except ValueError:
                continue
            if event.get("kind") == "tool_result" and event.get("data", {}).get("name") == "exec":
                count += 1
    return count


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--exe", type=Path, required=True)
    ap.add_argument("--out", type=Path, required=True)
    ap.add_argument("--context-window", type=int, default=64000)
    ap.add_argument("--max-turns", type=int, default=90)
    ap.add_argument("--base-url", default="http://127.0.0.1:3425/v1")
    ap.add_argument("--model", default="openkodo/deepseek-v4.1-flash-1017")
    ap.add_argument("--key", default="loopback-benchmark")
    ap.add_argument("--timeout", type=int, default=1800)
    args = ap.parse_args()
    args.out = args.out.resolve()
    args.exe = args.exe.resolve()

    case = build_case()
    args.out.mkdir(parents=True, exist_ok=True)
    t0 = time.monotonic()
    row = run_pair(case, args, args.out / case.case_id)
    elapsed = time.monotonic() - t0
    summary = summarize_ab([row], elapsed)
    (args.out / "summary-ab.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")
    (args.out / "cases-ab.jsonl").write_text(json.dumps(row) + "\n", encoding="utf-8")

    arm_dirs = args.out / case.case_id
    provenance = {
        "generated_at": datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "case_id": case.case_id,
        "modules": sum(1 for name in case.files if name.startswith("mod_")),
        "context_window": args.context_window,
        "max_turns": args.max_turns,
        "model": args.model,
        "base_url": args.base_url,
        "exe": str(args.exe),
        "exe_sha256": sha256_file(args.exe),
        "exec_calls": {
            "a": exec_calls(arm_dirs / "arm_a" / "ws"),
            "b": exec_calls(arm_dirs / "arm_b" / "ws"),
        },
    }
    (args.out / "provenance.json").write_text(json.dumps(provenance, indent=2), encoding="utf-8")

    a, b = summary["arm_a_no_handoff"], summary["arm_b_handoff"]
    print(
        f"A: pass={a['passed']} in={a['total_input_tokens']} peak={a['peak_input_tokens_max']} "
        f"wall={a['mean_wall_seconds']}s | B: pass={b['passed']} in={b['total_input_tokens']} "
        f"peak={b['peak_input_tokens_max']} handoffs={b['total_handoffs']} "
        f"degraded={b['degraded_handoffs']} wall={b['mean_wall_seconds']}s | "
        f"saving={summary['b_vs_a_input_token_saving_pct']}% "
        f"incl_notes={summary['b_vs_a_input_token_saving_pct_incl_handoff_notes']}% "
        f"prefix={b['epoch_prefix_exact_pairs']}/{b['epoch_prefix_pairs']} exec={provenance['exec_calls']}"
    )
    if not a["passed"]:
        print("arm A failures:", row["arm_a"]["failures"])
    if not b["passed"]:
        print("arm B failures:", row["arm_b"]["failures"])
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

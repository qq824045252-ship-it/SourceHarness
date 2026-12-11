"""Paired live A/B for the Phase 3 model-visible description change.

Runs the same task twice, baseline binary then candidate binary, in adjacent
worker slots so both arms see the same corpus and gateway. Metrics come from
the emitted event log:

* pass rate (workspace + timeline assertions in ``eval_live_tasks``)
* turns (``turn_complete`` events)
* read / exec tool-call counts
* effective cost = input_tokens - 0.9 * cached_input_tokens
* wall time for the agent run (including any retry)

Gate: keep the candidate only when pass rate drops by at most 0.5 percentage
points and effective cost rises by at most 2%. Otherwise exit 2 so the caller
can revert the Phase 3 commit.

Usage:
  python -B scripts/eval_prefix_ab.py \
    --baseline-exe target/ab/baseline.exe \
    --candidate-exe target/ab/candidate.exe \
    --out tmp-ab
"""

import argparse
import hashlib
import json
import sys
import time
from concurrent.futures import ThreadPoolExecutor, as_completed
from datetime import datetime, timezone
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import eval_live_tasks as live  # noqa: E402
from eval_exe import stage_exe  # noqa: E402


def file_sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def select_tasks(corpus, limit, stride):
    selected = corpus[::max(1, stride)]
    return selected[:limit] if limit else selected


def load_events(path):
    return live.read_events(path)


def metrics_from_log(log_path, result, wall_ms):
    events = load_events(log_path)
    turns = [e for e in events if e.get("event") == "turn_complete"]
    input_tokens = sum(int(e.get("input_tokens") or 0) for e in turns)
    cached_tokens = sum(int(e.get("cached_input_tokens") or 0) for e in turns)
    output_tokens = sum(int(e.get("output_tokens") or 0) for e in turns)
    tools = [e for e in events if e.get("event") == "tool_call"]
    counts = {}
    for event in tools:
        name = event.get("name") or "?"
        counts[name] = counts.get(name, 0) + 1
    return {
        "pass": not result["failures"],
        "failures": result["failures"],
        "attempts": result.get("attempts", 1),
        "turns": len(turns),
        "input_tokens": input_tokens,
        "cached_input_tokens": cached_tokens,
        "output_tokens": output_tokens,
        "effective_cost": max(0, input_tokens - 0.9 * cached_tokens),
        "tool_calls": counts,
        "reads": counts.get("read", 0),
        "execs": counts.get("exec", 0),
        "wall_ms": wall_ms,
        "family": result.get("family"),
    }


def run_arm(task, exe, arm_dir, base_url, model, retries):
    started = time.monotonic()
    result = live.run_with_retries(task, exe, arm_dir, base_url, model, retries)
    wall_ms = int((time.monotonic() - started) * 1000)
    log = arm_dir / "logs" / f"{task['id']}.jsonl"
    metrics = metrics_from_log(log, result, wall_ms)
    return metrics


def run_pair(task, baseline_exe, candidate_exe, out, base_url, model, retries):
    arm_a = run_arm(task, baseline_exe, out / "baseline", base_url, model, retries)
    arm_b = run_arm(task, candidate_exe, out / "candidate", base_url, model, retries)
    return {"id": task["id"], "family": task.get("family", "curated"),
            "baseline": arm_a, "candidate": arm_b}


def aggregate(rows, arm):
    runs = [row[arm] for row in rows]
    passed = sum(1 for run in runs if run["pass"])
    count = len(runs)
    total_cost = sum(run["effective_cost"] for run in runs)
    total_wall = sum(run["wall_ms"] for run in runs)
    reads = sum(run["reads"] for run in runs)
    execs = sum(run["execs"] for run in runs)
    return {
        "runs": count,
        "passed": passed,
        "pass_rate": passed / count if count else 0.0,
        "mean_turns": sum(run["turns"] for run in runs) / count if count else 0.0,
        "total_effective_cost": total_cost,
        "mean_effective_cost": total_cost / count if count else 0.0,
        "reads": reads,
        "execs": execs,
        "read_exec_ratio": (reads / execs) if execs else None,
        "total_wall_ms": total_wall,
        "mean_wall_ms": total_wall / count if count else 0.0,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline-exe", required=True)
    parser.add_argument("--candidate-exe", required=True)
    parser.add_argument("--corpus", type=Path, default=Path("scripts/live_tasks.jsonl"))
    parser.add_argument("--out", type=Path, default=Path("tmp-ab"))
    parser.add_argument("--base-url", default="http://127.0.0.1:3425/v1")
    parser.add_argument("--model", default="auto/deepseek-v4.1-flash-1017")
    parser.add_argument("--limit", type=int, default=100)
    parser.add_argument("--stride", type=int, default=10,
                        help="take every Nth corpus task before limiting (covers families)")
    parser.add_argument("--workers", type=int, default=6)
    parser.add_argument("--retries", type=int, default=1)
    parser.add_argument("--filter", default="")
    args = parser.parse_args()

    baseline_exe = str(Path(args.baseline_exe).resolve())
    candidate_exe = str(Path(args.candidate_exe).resolve())
    for exe in (baseline_exe, candidate_exe):
        if not Path(exe).is_file():
            sys.exit(f"binary not found: {exe}")
    # Launch byte-identical staged copies so a concurrent cargo relink of the
    # originals cannot fail with os error 32; provenance keeps the original paths.
    baseline_run = str(stage_exe(baseline_exe))
    candidate_run = str(stage_exe(candidate_exe))

    corpus = [json.loads(line) for line in
              args.corpus.read_text(encoding="utf-8").splitlines() if line.strip()]
    if args.filter:
        corpus = [task for task in corpus if args.filter in task["id"]]
    selected = select_tasks(corpus, args.limit, args.stride)
    if not selected:
        sys.exit("no tasks selected")

    args.out.mkdir(parents=True, exist_ok=True)
    (args.out / "selected.json").write_text(
        json.dumps([task["id"] for task in selected], indent=2), encoding="utf-8")

    rows = []
    with ThreadPoolExecutor(max_workers=max(1, args.workers)) as pool:
        futures = {
            pool.submit(run_pair, task, baseline_run, candidate_run, args.out,
                        args.base_url, args.model, args.retries): task
            for task in selected
        }
        for future in as_completed(futures):
            task = futures[future]
            try:
                row = future.result()
            except Exception as error:  # keep the pair visible as a harness failure
                row = {"id": task["id"], "family": task.get("family", "curated"),
                       "baseline": {"pass": False, "failures": [f"harness: {error}"],
                                    "attempts": 0, "turns": 0, "input_tokens": 0,
                                    "cached_input_tokens": 0, "output_tokens": 0,
                                    "effective_cost": 0, "tool_calls": {}, "reads": 0,
                                    "execs": 0, "wall_ms": 0},
                       "candidate": {"pass": False, "failures": [f"harness: {error}"],
                                     "attempts": 0, "turns": 0, "input_tokens": 0,
                                     "cached_input_tokens": 0, "output_tokens": 0,
                                     "effective_cost": 0, "tool_calls": {}, "reads": 0,
                                     "execs": 0, "wall_ms": 0}}
            rows.append(row)
            mark = "=" if row["baseline"]["pass"] == row["candidate"]["pass"] else "!"
            print(f"[{len(rows):4d}/{len(selected)}] {mark} {row['id']:24s} "
                  f"baseline={'ok' if row['baseline']['pass'] else 'FAIL'} "
                  f"candidate={'ok' if row['candidate']['pass'] else 'FAIL'}",
                  flush=True)

    rows.sort(key=lambda row: row["id"])
    base = aggregate(rows, "baseline")
    cand = aggregate(rows, "candidate")
    pass_delta_pp = (cand["pass_rate"] - base["pass_rate"]) * 100
    cost_delta_pct = ((cand["total_effective_cost"] - base["total_effective_cost"])
                      / base["total_effective_cost"] * 100) if base["total_effective_cost"] else 0.0
    keep = pass_delta_pp >= -0.5 and cost_delta_pct <= 2.0
    summary = {
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "model": args.model,
        "base_url": args.base_url,
        "corpus": str(args.corpus),
        "selected": len(selected),
        "workers": args.workers,
        "retries": args.retries,
        "baseline": {"exe": baseline_exe, "sha256": file_sha256(baseline_exe), **base},
        "candidate": {"exe": candidate_exe, "sha256": file_sha256(candidate_exe), **cand},
        "delta": {"pass_rate_pp": pass_delta_pp, "effective_cost_pct": cost_delta_pct},
        "gate": {"keep": keep, "pass_floor_pp": -0.5, "cost_ceiling_pct": 2.0},
        "rows": rows,
    }
    (args.out / "summary.json").write_text(json.dumps(summary, indent=2), encoding="utf-8")

    def fmt(value):
        return "n/a" if value is None else f"{value:.2f}"

    lines = [
        "# Phase 3 paired A/B",
        "",
        f"- model: `{args.model}`",
        f"- tasks: {len(selected)} (stride {args.stride})",
        f"- baseline: `{baseline_exe}`",
        f"- candidate: `{candidate_exe}`",
        "",
        "| metric | baseline | candidate | delta |",
        "| --- | ---: | ---: | ---: |",
        f"| pass rate | {base['passed']}/{base['runs']} ({base['pass_rate']:.1%}) | "
        f"{cand['passed']}/{cand['runs']} ({cand['pass_rate']:.1%}) | {pass_delta_pp:+.2f} pp |",
        f"| mean turns | {fmt(base['mean_turns'])} | {fmt(cand['mean_turns'])} | "
        f"{cand['mean_turns'] - base['mean_turns']:+.2f} |",
        f"| read/exec | {fmt(base['read_exec_ratio'])} | {fmt(cand['read_exec_ratio'])} | - |",
        f"| effective cost | {base['total_effective_cost']:.0f} | "
        f"{cand['total_effective_cost']:.0f} | {cost_delta_pct:+.2f}% |",
        f"| wall time | {base['total_wall_ms'] / 1000:.1f}s | "
        f"{cand['total_wall_ms'] / 1000:.1f}s | - |",
        "",
        f"Gate: pass rate >= -0.5 pp and cost <= +2%. **{'KEEP' if keep else 'REVERT'}**",
    ]
    (args.out / "summary.md").write_text("\n".join(lines) + "\n", encoding="utf-8")
    print("\n".join(lines))
    sys.exit(0 if keep else 2)


if __name__ == "__main__":
    main()

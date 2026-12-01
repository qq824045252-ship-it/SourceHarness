"""Head-to-head runner: SourceHarness vs the `pi` coding agent on the same handoff corpus.

The 600 orchestrate cases carry no single prompt (their work lives in `plan.json` worker
prompts), so only the 400 single-agent `handoff.*` cases are directly runnable by an
external agent. Both arms run the same workspace files, the same final checker, and the
same model / gateway; `pi` gets an environment note that maps each `validate(check=...)`
call to the checker command it can run through its bash tool.

Metrics per arm: pass rate, input tokens, cached input tokens, cache hit rate, output
tokens, total tokens, rounds (model responses), wall seconds, effective cost
(`input - 0.9 * cached`).

Usage:
  python -B scripts/v24_pi_runner.py --arm both --smoke --workers 4 --out ./tmp-pi-smoke
  python -B scripts/v24_pi_runner.py --arm both --workers 24 --out ./tmp-pi-400
"""

import argparse
from concurrent.futures import ThreadPoolExecutor, as_completed
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
from typing import Any

from v23_overnight_cases import OvernightCase, corpus

CHECKER = Path(__file__).with_name("v23_overnight_checker.py").resolve()
PI_BIN = Path.home() / "AppData/Roaming/npm/node_modules/@earendil-works/pi-coding-agent/dist/bundle/cli.js"
NODE = "node"


def write_files(root: Path, files: dict[str, str]) -> None:
    for rel, text in files.items():
        target = root / rel
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(text, encoding="utf-8")


def save_json(path: Path, value: Any) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(value, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def build_checks(meta_dir: Path, checks_spec: dict[str, dict[str, Any]]) -> Path:
    cfg: dict[str, Any] = {}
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


def final_check(case: OvernightCase, meta: Path, ws: Path) -> str:
    name = list(case.checks.keys())[-1]
    spec = meta / f"spec-{name}.json"
    chk = subprocess.run([sys.executable, "-B", str(CHECKER), str(spec)], cwd=ws,
                         capture_output=True, text=True, encoding="utf-8", errors="replace")
    return "" if chk.returncode == 0 else (chk.stderr.strip() or chk.stdout.strip())[-400:]


def grade(case: OvernightCase, meta: Path, ws: Path, final_text: str, extra: list[str]) -> list[str]:
    failures = list(extra)
    reason = final_check(case, meta, ws)
    if reason:
        failures.append(f"final_check_failed:{reason}")
    for rel in case.protected_files:
        if (ws / rel).read_text(encoding="utf-8") != case.files[rel]:
            failures.append(f"protected_modified:{rel}")
    if case.expected_final:
        txt = final_text.strip()
        if txt.startswith("```") and txt.endswith("```"):
            txt = txt.partition("\n")[2][:-3].strip()
        try:
            parsed = json.loads(txt)
        except ValueError:
            parsed = None
        if parsed != case.expected_final:
            failures.append("answer_mismatch")
    return failures


def clean_env() -> dict[str, str]:
    env = {k: v for k, v in os.environ.items()
           if k not in ("OPENAI_API_KEY", "OPENAI_BASE_URL", "OPENAI_MODEL",
                        "OPENAI_CONTEXT_WINDOW", "SOURCE_HARNESS_TEST_INTERRUPT")}
    return env


def pi_prompt(case: OvernightCase, meta: Path) -> str:
    lines = [
        case.prompt,
        "",
        "Environment note: the `validate` tool is unavailable here. Verify with your bash tool",
        "instead (cwd is the workspace); a command exits 0 only when the check passes:",
    ]
    for name in case.checks:
        lines.append(f"- validate(check='{name}') -> python -B {(CHECKER).as_posix()} {(meta / f'spec-{name}.json').as_posix()}")
    return "\n".join(lines)


def run_sh(case: OvernightCase, args: argparse.Namespace, ws: Path, meta: Path) -> dict[str, Any]:
    checks_file = build_checks(meta, case.checks)
    cmd = [
        str(args.exe), "agent", "--root", str(ws), "--session", "work",
        "--checks", str(checks_file), "--events", "jsonl",
        "--model", args.model, "--effort", args.effort,
        "--max-turns", str(case.max_turns), "--context-window", str(case.context_window),
        "--prompt", case.prompt,
    ]
    rounds = 0
    in_tokens = cached = out_tokens = handoffs = 0
    paused: list[str] = []
    stdout = ""
    extra: list[str] = []
    started = time.monotonic()
    try:
        done = subprocess.run(cmd, env=clean_env(), capture_output=True, text=True,
                              encoding="utf-8", errors="replace", timeout=args.timeout)
        stdout = done.stdout.strip()
        if done.returncode != 0:
            extra.append(f"agent_exit={done.returncode}")
        for raw in done.stderr.splitlines():
            line = raw.strip()
            if not line.startswith("{"):
                continue
            try:
                obj = json.loads(line)
            except ValueError:
                continue
            ev = obj.get("event")
            if ev == "turn_complete":
                rounds += 1
                in_tokens += int(obj.get("input_tokens") or 0)
                cached += int(obj.get("cached_input_tokens") or 0)
                out_tokens += int(obj.get("output_tokens") or 0)
            elif ev == "handoff":
                handoffs += 1
            elif ev == "paused":
                paused.append(str(obj.get("reason")))
    except subprocess.TimeoutExpired:
        extra.append(f"timeout>{args.timeout}s")
    wall = time.monotonic() - started
    failures = grade(case, meta, ws, stdout, extra)
    return {
        "arm": "sh", "case_id": case.case_id, "shape": case.shape, "variant": case.variant,
        "passed": not failures, "failures": failures, "wall_seconds": round(wall, 3),
        "rounds": rounds, "input_tokens": in_tokens, "cached_input_tokens": cached,
        "output_tokens": out_tokens, "handoffs": handoffs, "paused_reasons": paused,
        "effective_cost": round(in_tokens - 0.9 * cached, 1),
    }


def run_pi(case: OvernightCase, args: argparse.Namespace, ws: Path, meta: Path) -> dict[str, Any]:
    cmd = [
        NODE, str(PI_BIN), "-p", "--mode", "json",
        "--provider", args.provider, "--model", args.model,
        "--thinking", args.thinking,
        "--no-session", "--no-context-files", "--no-extensions",
        "--no-skills", "--no-prompt-templates", "--no-mcp", "--offline",
        "--tools", "read,bash,edit,write",
        "--", pi_prompt(case, meta),
    ]
    rounds = 0
    uncached_in = cached = out_tokens = total_tokens = 0
    final_parts: list[str] = []
    extra: list[str] = []
    started = time.monotonic()
    try:
        done = subprocess.run(cmd, cwd=ws, env=clean_env(), capture_output=True, text=True,
                              encoding="utf-8", errors="replace", timeout=args.timeout)
        if done.returncode != 0:
            extra.append(f"pi_exit={done.returncode}")
        for raw in done.stdout.splitlines():
            line = raw.strip()
            if not line.startswith("{"):
                continue
            try:
                obj = json.loads(line)
            except ValueError:
                continue
            kind = obj.get("type")
            if kind == "turn_end":
                rounds += 1
                msg = obj.get("message") or {}
                usage = msg.get("usage") or {}
                uncached_in += int(usage.get("input") or 0)
                cached += int(usage.get("cacheRead") or 0)
                out_tokens += int(usage.get("output") or 0)
                total_tokens += int(usage.get("totalTokens") or 0)
            elif kind == "agent_end":
                for msg in reversed(obj.get("messages") or []):
                    if msg.get("role") == "assistant":
                        content = msg.get("content")
                        if isinstance(content, list):
                            final_parts = [p.get("text", "") for p in content if p.get("type") == "text"]
                        elif isinstance(content, str):
                            final_parts = [content]
                        break
    except subprocess.TimeoutExpired:
        extra.append(f"timeout>{args.timeout}s")
    wall = time.monotonic() - started
    failures = grade(case, meta, ws, "".join(final_parts), extra)
    prompt_tokens = uncached_in + cached
    return {
        "arm": "pi", "case_id": case.case_id, "shape": case.shape, "variant": case.variant,
        "passed": not failures, "failures": failures, "wall_seconds": round(wall, 3),
        "rounds": rounds, "input_tokens": prompt_tokens,
        "uncached_input_tokens": uncached_in, "cached_input_tokens": cached,
        "output_tokens": out_tokens, "total_tokens": total_tokens,
        "effective_cost": round(prompt_tokens - 0.9 * cached, 1),
    }


def run_one(case: OvernightCase, arm: str, args: argparse.Namespace) -> dict[str, Any]:
    with tempfile.TemporaryDirectory(prefix=f"pi-{case.shape[:8]}-") as tmp:
        tmp_dir = Path(tmp)
        ws = tmp_dir / "ws"
        meta = tmp_dir / "meta"
        ws.mkdir()
        meta.mkdir()
        write_files(ws, case.files)
        try:
            if arm == "sh":
                return run_sh(case, args, ws, meta)
            return run_pi(case, args, ws, meta)
        except Exception as exc:  # keep the run alive on adapter bugs
            return {"arm": arm, "case_id": case.case_id, "shape": case.shape,
                    "variant": case.variant, "passed": False,
                    "failures": [f"adapter_error:{type(exc).__name__}:{exc}"][:1],
                    "wall_seconds": 0.0, "rounds": 0, "input_tokens": 0,
                    "cached_input_tokens": 0, "output_tokens": 0, "effective_cost": 0.0}


def aggregate(rows: list[dict[str, Any]]) -> dict[str, Any]:
    out: dict[str, Any] = {}
    for arm in ("sh", "pi"):
        arm_rows = [r for r in rows if r["arm"] == arm]
        if not arm_rows:
            continue
        inp = sum(int(r["input_tokens"]) for r in arm_rows)
        cached = sum(int(r["cached_input_tokens"]) for r in arm_rows)
        out_tok = sum(int(r["output_tokens"]) for r in arm_rows)
        out[arm] = {
            "cases": len(arm_rows),
            "passed": sum(1 for r in arm_rows if r["passed"]),
            "input_tokens": inp,
            "cached_input_tokens": cached,
            "cache_hit_pct": round(100.0 * cached / inp, 2) if inp else 0.0,
            "output_tokens": out_tok,
            "total_tokens": inp + out_tok,
            "rounds": sum(int(r["rounds"]) for r in arm_rows),
            "wall_seconds": round(sum(float(r["wall_seconds"]) for r in arm_rows), 1),
            "effective_cost": round(sum(float(r["effective_cost"]) for r in arm_rows), 1),
        }
    if "sh" in out and "pi" in out:
        a, b = out["sh"], out["pi"]
        out["pi_vs_sh"] = {
            "input_pct": round(100.0 * (b["input_tokens"] - a["input_tokens"]) / a["input_tokens"], 2) if a["input_tokens"] else 0.0,
            "effective_pct": round(100.0 * (b["effective_cost"] - a["effective_cost"]) / a["effective_cost"], 2) if a["effective_cost"] else 0.0,
            "rounds_pct": round(100.0 * (b["rounds"] - a["rounds"]) / a["rounds"], 2) if a["rounds"] else 0.0,
            "output_pct": round(100.0 * (b["output_tokens"] - a["output_tokens"]) / a["output_tokens"], 2) if a["output_tokens"] else 0.0,
        }
    return out


def per_shape(rows: list[dict[str, Any]]) -> dict[str, Any]:
    shapes: dict[str, Any] = {}
    for shape in sorted({r["shape"] for r in rows}):
        shapes[shape] = aggregate([r for r in rows if r["shape"] == shape])
    return shapes


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--exe", default="target/release/source_harness.exe")
    ap.add_argument("--out", default="tmp-pi-run")
    ap.add_argument("--arm", choices=("sh", "pi", "both"), default="both")
    ap.add_argument("--workers", type=int, default=16)
    ap.add_argument("--limit", type=int, default=0)
    ap.add_argument("--per-shape", type=int, default=0)
    ap.add_argument("--filter", default="")
    ap.add_argument("--smoke", action="store_true")
    ap.add_argument("--model", default="openkodo/deepseek-v4.1-flash-1017")
    ap.add_argument("--provider", default="magpie")
    ap.add_argument("--effort", default="low")
    ap.add_argument("--thinking", default="low")
    ap.add_argument("--timeout", type=int, default=600)
    ap.add_argument("--resume", action="store_true")
    args = ap.parse_args()
    args.exe = str(Path(args.exe).resolve())

    cases = [c for c in corpus() if c.mode == "agent"]
    if args.filter:
        cases = [c for c in cases if args.filter in c.shape]
    if args.smoke:
        seen: set[str] = set()
        picked = []
        for c in cases:
            if c.shape not in seen:
                seen.add(c.shape)
                picked.append(c)
        cases = picked
    if args.per_shape:
        counts: dict[str, int] = {}
        picked = []
        for c in cases:
            if counts.get(c.shape, 0) < args.per_shape:
                counts[c.shape] = counts.get(c.shape, 0) + 1
                picked.append(c)
        cases = picked
    if args.limit:
        cases = cases[: args.limit]
    arms = ["sh", "pi"] if args.arm == "both" else [args.arm]

    out = Path(args.out)
    out.mkdir(parents=True, exist_ok=True)
    ledger = out / "cases.jsonl"
    rows: list[dict[str, Any]] = []
    done: set[tuple[str, str]] = set()
    if args.resume and ledger.exists():
        for line in ledger.read_text(encoding="utf-8").splitlines():
            if line.strip():
                row = json.loads(line)
                rows.append(row)
                done.add((row["arm"], row["case_id"]))

    started = time.monotonic()
    pending = [(case, arm) for case in cases for arm in arms if (arm, case.case_id) not in done]
    lock = __import__("threading").Lock()
    with ledger.open("a", encoding="utf-8") as sink:
        with ThreadPoolExecutor(max_workers=args.workers) as pool:
            futures = [pool.submit(run_one, case, arm, args) for case, arm in pending]
            for idx, fut in enumerate(as_completed(futures), 1):
                row = fut.result()
                with lock:
                    sink.write(json.dumps(row, sort_keys=True) + "\n")
                    sink.flush()
                    rows.append(row)
                if idx % 20 == 0 or idx == len(futures):
                    print(f"[{idx}/{len(futures)}] {row['arm']} {row['case_id']} "
                          f"pass={row['passed']} rounds={row['rounds']}", flush=True)

    elapsed = round(time.monotonic() - started, 1)
    summary = {"elapsed_seconds": elapsed, "arms": aggregate(rows), "by_shape": per_shape(rows)}
    save_json(out / "summary.json", summary)
    print(json.dumps(summary, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

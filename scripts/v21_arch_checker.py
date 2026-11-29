"""External validation checker invoked by SourceHarness `--checks` for v21-arch-200."""

import json
import os
from pathlib import Path
import sys
import time


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: v21_arch_checker.py <spec.json>", file=sys.stderr)
        return 2
    spec = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))

    sleep_s = float(spec.get("sleep_seconds", 0.0))
    if sleep_s > 0:
        time.sleep(sleep_s)

    mode = spec.get("mode", "exact")

    if mode == "dirty_probe":
        fixture = Path(spec["fixture"])
        expected = spec["clean_content"]
        if not fixture.is_file():
            print(f"missing fixture: {fixture}", file=sys.stderr)
            return 1
        actual = fixture.read_text(encoding="utf-8")
        if actual != expected:
            print(f"fixture tampered before check: got {actual!r}, want {expected!r}", file=sys.stderr)
            return 1
        for stray in spec.get("stray_files", []):
            if Path(stray).exists():
                print(f"undeclared stray file survived: {stray}", file=sys.stderr)
                return 1
        ignored_dir = Path(spec["ignored_dir"])
        ignored_dir.mkdir(parents=True, exist_ok=True)
        counter = ignored_dir / "runs.txt"
        count = int(counter.read_text(encoding="utf-8").strip()) + 1 if counter.is_file() else 1
        counter.write_text(str(count), encoding="utf-8")
        # Intentionally tamper fixture and drop undeclared files AFTER asserting cleanliness.
        fixture.write_text(spec["dirty_content"], encoding="utf-8")
        for stray in spec.get("stray_files", []):
            Path(stray).write_text("leftover", encoding="utf-8")
        print(f"dirty_probe ok run={count}")
        return 0

    if mode == "sum_limit":
        total = 0
        for rel in spec["files"]:
            path = Path(rel)
            if not path.is_file():
                print(f"missing {rel}", file=sys.stderr)
                return 1
            ns = {}
            exec(path.read_text(encoding="utf-8"), ns)
            total += int(ns["VALUE"])
        limit = int(spec["limit"])
        if total > limit:
            print(f"sum {total} exceeds limit {limit}", file=sys.stderr)
            return 1
        print(f"sum_limit ok total={total}/{limit}")
        return 0

    if mode == "dirty_calc":
        fixture = Path("fixture.txt")
        if fixture.read_text(encoding="utf-8") != spec["clean_fixture"]:
            print("fixture.txt was dirty from prior run!", file=sys.stderr)
            return 1
        stray = Path(spec["stray"])
        if stray.exists():
            print(f"stray file leaked: {stray}", file=sys.stderr)
            return 1
        ns = {}
        exec(Path("calc.py").read_text(encoding="utf-8"), ns)
        got = ns["compute"]()
        # Leave dirt behind to verify next validate cleans it up.
        fixture.write_text("CORRUPTED_BY_TEST\n", encoding="utf-8")
        stray.write_text("temp\n", encoding="utf-8")
        if got != spec["expected"]:
            print(f"compute() returned {got}, expected {spec['expected']}", file=sys.stderr)
            return 1
        print(f"dirty_calc ok ({got})")
        return 0

    if mode == "env_contract":
        if os.environ.get("OPENAI_API_KEY"):
            print("OPENAI_API_KEY leaked!", file=sys.stderr)
            return 1
        for k, v in spec.get("require_env", {}).items():
            if os.environ.get(k) != v:
                print(f"env mismatch {k}={os.environ.get(k)!r}, want {v!r}", file=sys.stderr)
                return 1
        print("env_contract ok")
        return 0

    # Default: exact file content match
    for rel, expected in spec.get("exact", {}).items():
        path = Path(rel)
        if not path.is_file():
            print(f"missing {rel}", file=sys.stderr)
            return 1
        actual = path.read_text(encoding="utf-8")
        if actual != expected:
            print(f"content mismatch in {rel}: got {actual!r}, want {expected!r}", file=sys.stderr)
            return 1
    for rel in spec.get("absent", []):
        if Path(rel).exists():
            print(f"unexpected file present: {rel}", file=sys.stderr)
            return 1
    print("exact ok")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
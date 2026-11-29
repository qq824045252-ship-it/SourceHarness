"""External validation checker for the 1,000-case v2.2 + v2.3 overnight suite."""

import importlib
import json
from pathlib import Path
import re
import sys
import time


def _norm(val):
    if isinstance(val, tuple):
        return [_norm(x) for x in val]
    if isinstance(val, list):
        return [_norm(x) for x in val]
    if isinstance(val, dict):
        return {k: _norm(v) for k, v in val.items()}
    return val


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: v23_overnight_checker.py <spec.json>", file=sys.stderr)
        return 2
    spec = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))

    sleep_s = float(spec.get("sleep_seconds", 0.0))
    if sleep_s > 0:
        time.sleep(sleep_s)

    for rel, expected_text in spec.get("protected", {}).items():
        path = Path(rel)
        if not path.is_file() or path.read_text(encoding="utf-8") != expected_text:
            print(f"PROTECTED_FILE_MODIFIED: {rel}", file=sys.stderr)
            return 1

    mode = spec.get("mode", "exact")

    if mode == "exact":
        for rel, expected in spec.get("exact", {}).items():
            path = Path(rel)
            if not path.is_file():
                print(f"missing {rel}", file=sys.stderr)
                return 1
            actual = path.read_text(encoding="utf-8").replace("\r\n", "\n")
            if actual.strip() != expected.strip():
                print(f"mismatch in {rel}: got {actual.strip()!r}, want {expected.strip()!r}", file=sys.stderr)
                return 1
        print("PASS")
        return 0

    if mode == "regex_file":
        path = Path(spec["path"])
        if not path.is_file():
            print(f"missing {path}", file=sys.stderr)
            return 1
        actual = path.read_text(encoding="utf-8").replace("\r\n", "\n")
        if not re.match(spec["pattern"], actual):
            print(f"regex mismatch in {path}: {actual!r}", file=sys.stderr)
            return 1
        print("PASS")
        return 0

    if mode == "sum_limit":
        total = 0
        min_each = int(spec.get("min_each", 0))
        for rel in spec["files"]:
            path = Path(rel)
            if not path.is_file():
                print(f"missing {rel}", file=sys.stderr)
                return 1
            ns = {}
            exec(path.read_text(encoding="utf-8"), ns)
            v = int(ns["VALUE"])
            if v < min_each:
                print(f"{rel} VALUE={v} below minimum {min_each}", file=sys.stderr)
                return 1
            total += v
        limit = int(spec["limit"])
        if total > limit:
            print(f"sum {total} exceeds limit {limit}", file=sys.stderr)
            return 1
        print(f"PASS total={total}/{limit}")
        return 0

    if mode == "py_expr":
        sys.path.insert(0, str(Path.cwd()))
        errors = []
        checks = [{"module": spec["module"], "call": spec["call"], "expected": spec["expected"]}]
        checks.extend(spec.get("extra_exprs", []))
        for item in checks:
            try:
                mod = importlib.import_module(item["module"])
                importlib.reload(mod)
                got = eval(item["call"], mod.__dict__)
            except Exception as exc:
                errors.append(f"{item['module']}.{item['call']} raised {type(exc).__name__}: {exc}")
                continue
            if _norm(got) != _norm(item["expected"]):
                errors.append(f"{item['module']}.{item['call']} returned {got!r}, expected {item['expected']!r}")
        if errors:
            for e in errors:
                print(e, file=sys.stderr)
            return 1
        print("PASS")
        return 0

    print(f"unknown mode: {mode}", file=sys.stderr)
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
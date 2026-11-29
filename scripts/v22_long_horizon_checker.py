"""External validation checker for v2.2 long-horizon A/B evaluation."""

import importlib
import json
from pathlib import Path
import sys


def main() -> int:
    if len(sys.argv) != 2:
        print("usage: v22_long_horizon_checker.py <spec.json>", file=sys.stderr)
        return 2
    spec = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))

    for rel, expected_text in spec.get("protected", {}).items():
        path = Path(rel)
        if not path.is_file() or path.read_text(encoding="utf-8") != expected_text:
            print(f"PROTECTED_FILE_MODIFIED: {rel}", file=sys.stderr)
            return 1

    sys.path.insert(0, str(Path.cwd()))

    def check_one(module_name: str, call_expr: str, expected) -> str | None:
        try:
            mod = importlib.import_module(module_name)
            got = eval(call_expr, mod.__dict__)
        except Exception as exc:
            return f"{module_name}.{call_expr} raised {type(exc).__name__}: {exc}"
        if got != expected:
            return f"{module_name}.{call_expr} returned {got!r}, expected {expected!r}"
        return None

    errors = []
    err = check_one(spec["module"], spec["call"], spec["expected"])
    if err:
        errors.append(err)
    for extra in spec.get("extra_exprs", []):
        e = check_one(extra["module"], extra["call"], extra["expected"])
        if e:
            errors.append(e)

    if errors:
        for e in errors:
            print(e, file=sys.stderr)
        if spec.get("hint"):
            print(f"HINT: {spec['hint']}", file=sys.stderr)
        return 1

    print("PASS")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
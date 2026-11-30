#!/usr/bin/env python3
"""Generic workspace checker for the v2.4 multi-arm A/B suite.

Usage: python -B v24_multi_checker.py <spec.json>

The spec is a JSON object::

    {"checks": [{"name": "quota", "expr": "sum(...)", "hint": "..."}],
     "protected": ["frozen.txt"]}

Every expression is evaluated with the workspace as the current directory.
Exit code 0 means every check passed; 1 prints ``PASS``/``FAIL`` lines and an
optional ``HINT:`` line for the model.
"""

from __future__ import annotations

import json
import sys
from pathlib import Path


def main() -> int:
    spec_path = Path(sys.argv[1]).resolve()
    spec = json.loads(spec_path.read_text(encoding="utf-8"))
    workspace = Path.cwd()
    failures: list[str] = []
    for check in spec.get("checks", []):
        name = str(check.get("name") or "check")
        expr = str(check.get("expr") or "False")
        try:
            ok = bool(eval(expr, {"__builtins__": __builtins__}, {}))
        except Exception as exc:  # noqa: BLE001 - surface the reason to the model
            failures.append(f"{name}: error {exc}")
            continue
        if not ok:
            failures.append(f"{name}: {check.get('hint') or 'check failed'}")
    for rel in spec.get("protected", []):
        path = workspace / rel
        if not path.is_file():
            failures.append(f"protected file missing: {rel}")
    if failures:
        print("FAIL")
        for item in failures:
            print(f"HINT: {item}")
        return 1
    print("PASS")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

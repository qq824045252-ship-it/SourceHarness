"""Workspace checks for the live concurrency / fork experiment.

Run as ``python -B live_concurrency_checker.py <spec.json>`` with the workspace as
the working directory, exactly like ``phase14_checker.py``.  It keeps the same
exit contract: 0 means the workspace passes, 1 means it does not and the reasons
go to stderr.
"""

import ast
import json
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parent))
from check_qwen_benchmark import tree  # noqa: E402


def markers(files, mode):
    errors = []
    for path, needles in mode["files"].items():
        if path not in files:
            errors.append(f"missing file: {path}")
            continue
        text = files[path].decode("utf-8", "replace")
        errors.extend(f"{path}: missing {needle!r}" for needle in needles if needle not in text)
    return errors


def exact(files, mode):
    return [f"file contents differ: {path}" for path, text in mode["files"].items()
            if files.get(path) != text.encode("utf-8")]


def absent(files, mode):
    return [f"unexpected file: {path}" for path in mode["paths"] if path in files]


def constant(files, path, name):
    module = ast.parse(files[path].decode("utf-8"))
    for node in module.body:
        if isinstance(node, ast.Assign) and any(
                isinstance(target, ast.Name) and target.id == name for target in node.targets):
            return ast.literal_eval(node.value)
    raise KeyError(f"{path}: no top-level assignment to {name}")


def total(files, mode):
    values = []
    for path, name in mode["files"].items():
        if path not in files:
            return [f"missing file: {path}"]
        try:
            values.append(constant(files, path, name))
        except (SyntaxError, ValueError, KeyError) as error:
            return [f"{path}: {error}"]
    value = sum(values)
    limit = mode["limit"]
    operator = mode.get("op", "<=")
    if operator == "<=" and not value <= limit:
        return [f"{'+'.join(mode['files'])} is {value}, above the limit of {limit}"]
    if operator == "==" and value != limit:
        return [f"{'+'.join(mode['files'])} is {value}, expected {limit}"]
    return []


def setting(files, mode):
    path = mode["file"]
    if path not in files:
        return [f"missing file: {path}"]
    try:
        document = json.loads(files[path].decode("utf-8"))
    except (UnicodeDecodeError, ValueError) as error:
        return [f"{path}: {error}"]
    expected = mode["equals"]
    errors = []
    for key, value in expected.items():
        if document.get(key) != value:
            errors.append(f"{path}: {key} is {document.get(key)!r}, expected {value!r}")
    return errors


MODES = {"markers": markers, "exact": exact, "absent": absent, "total": total, "setting": setting}


def main():
    config = json.loads(Path(sys.argv[1]).read_bytes())
    files = tree(Path.cwd())
    errors = []
    for mode in config.get("modes", []):
        errors.extend(MODES[mode["kind"]](files, mode))
    if errors:
        for message in errors[:5]:
            print(message, file=sys.stderr)
        return 1
    print("Check passed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

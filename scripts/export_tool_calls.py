"""Export SourceHarness tool-call records from session journals.

Reads `<root>/.sourceharness/sessions/<name>/session.db` (SQLite WAL), joins each
`tool_attempt` with its `tool_result` (by `call_id`) and the matching
`exec_receipt` / `edit_receipt` / `validation_receipt` (by `operation`), then
writes per-session JSONL, a combined JSONL/CSV, and a Markdown summary.

Usage:
  python -B scripts/export_tool_calls.py --root .
  python -B scripts/export_tool_calls.py --root . --session default --out ./reports/tool-calls
  python -B scripts/export_tool_calls.py --root . --since 2026-12-09 --format jsonl

Stdlib only, so it runs next to the corpus scripts without a pip install.
"""

from __future__ import annotations

import argparse
import csv
import json
import sqlite3
import sys
from datetime import datetime, timezone
from pathlib import Path

MAX_ARG_BYTES = 4_000
MAX_PREVIEW_BYTES = 1_000

ERROR_CATEGORIES = (
    "task_exec_failed",
    "guard_path",
    "timeout_or_cancel",
    "edit_arg",
    "infra_error",
)
TASK_EXEC_CODES = {"EXEC_FAILED"}
GUARD_PATH_CODES = {"EXEC_IGNORED_DIRECTORY", "INVALID_PATH", "EXEC_BROAD_SCAN", "EXEC_SUITE_PIPE"}
TIMEOUT_CANCEL_CODES = {"EXEC_TIMEOUT", "EXEC_CANCELLED"}
EDIT_ARG_CODES = {
    "TEXT_NOT_FOUND",
    "INVALID_ARGUMENT",
    "AMBIGUOUS_MATCH",
    "OVERLAPPING_EDITS",
    "NO_OP_EDIT",
}


def error_category(row: dict) -> str | None:
    """Split task test failures from real harness friction in the summary."""
    if row.get("status") != "error":
        return None
    code = row.get("code") or ""
    if code in TASK_EXEC_CODES:
        return "task_exec_failed"
    if code in GUARD_PATH_CODES:
        return "guard_path"
    if code in TIMEOUT_CANCEL_CODES:
        return "timeout_or_cancel"
    if code in EDIT_ARG_CODES:
        return "edit_arg"
    return "infra_error"


def apply_row_summary(summary: dict, rows: list[dict]) -> None:
    summary["calls"] = len(rows)
    summary["errors"] = sum(1 for row in rows if row.get("status") == "error")
    summary["tools"] = {}
    for row in rows:
        tool = row.get("tool") or "?"
        summary["tools"][tool] = summary["tools"].get(tool, 0) + 1
    summary["first_utc"] = iso(rows[0]["ms"]) if rows else ""
    summary["last_utc"] = iso(rows[-1]["ms"]) if rows else ""
    for category in ERROR_CATEGORIES:
        summary[category] = 0
    runs: dict[object, bool] = {}
    for row in rows:
        category = error_category(row)
        if category:
            summary[category] += 1
        if row.get("run") is not None:
            runs[row["run"]] = runs.get(row["run"], False) or category is not None
    summary["runs"] = len(runs)
    summary["clean_runs"] = sum(1 for dirty in runs.values() if not dirty)


def open_session_db(session_dir: Path) -> sqlite3.Connection | None:
    db_path = session_dir / "session.db"
    if not db_path.is_file():
        return None
    uri = db_path.resolve().as_uri() + "?mode=ro"
    conn = sqlite3.connect(uri, uri=True, timeout=5.0)
    return conn


def read_events(conn: sqlite3.Connection) -> list[dict]:
    rows = []
    for seq, run, kind, ts_ms, data_str in conn.execute(
        "SELECT seq, run, kind, ts_ms, data FROM events ORDER BY seq ASC"
    ):
        try:
            data = json.loads(data_str)
        except json.JSONDecodeError:
            data = {}
        rows.append({"seq": seq, "run": run, "kind": kind, "ms": ts_ms, "data": data})
    return rows


def read_blob(conn: sqlite3.Connection | None, ref) -> str | None:
    if conn is None or not isinstance(ref, str) or not ref:
        return None
    row = conn.execute("SELECT bytes FROM blobs WHERE hash = ?", (ref,)).fetchone()
    if row is None or row[0] is None:
        return None
    raw = row[0]
    if isinstance(raw, (bytes, bytearray, memoryview)):
        return bytes(raw).decode("utf-8", errors="replace")
    return str(raw)


def clip(text: str, limit: int) -> tuple[str, bool]:
    if len(text) <= limit:
        return text, False
    return text[:limit], True


def parse_args(conn: sqlite3.Connection | None, ref) -> tuple[object, bool]:
    raw = read_blob(conn, ref)
    if raw is None:
        return {"_unavailable_blob": ref}, False
    try:
        return json.loads(raw), False
    except json.JSONDecodeError:
        return raw, True


def iso(ms: int | None) -> str:
    if not ms:
        return ""
    return datetime.fromtimestamp(ms / 1000, tz=timezone.utc).isoformat(timespec="seconds")


def session_title(meta: dict, events: list[dict]) -> str:
    auto = (meta.get("cache") or {}).get("auto_title")
    if meta.get("title"):
        return str(meta["title"])
    if auto:
        return str(auto)
    for event in events:
        if event.get("kind") == "user":
            text = (event.get("data") or {}).get("text")
            if text:
                return str(text).splitlines()[0][:120]
    return ""


def collect_session(session_dir: Path) -> tuple[list[dict], dict]:
    conn = open_session_db(session_dir)
    events = read_events(conn) if conn is not None else []
    meta_path = session_dir / "meta.json"
    meta = {}
    if meta_path.is_file():
        try:
            meta = json.loads(meta_path.read_text(encoding="utf-8"))
        except json.JSONDecodeError:
            meta = {}

    results: dict[str, dict] = {}
    receipts: dict[str, dict] = {}
    for event in events:
        kind, data = event.get("kind"), event.get("data") or {}
        if kind == "tool_result" and data.get("call_id"):
            results[data["call_id"]] = data
        elif kind.endswith("_receipt") and data.get("operation"):
            receipts.setdefault(data["operation"], {})[kind] = data

    name = session_dir.name
    title = session_title(meta, events)
    rows: list[dict] = []
    for event in events:
        if event.get("kind") != "tool_attempt":
            continue
        data = event.get("data") or {}
        call_id = data.get("call_id")
        result = results.get(call_id, {})
        operation = data.get("operation")
        receipt = receipts.get(operation, {})
        args, args_raw = parse_args(conn, data.get("arguments"))
        model_output = read_blob(conn, result.get("model_output")) or ""
        preview, preview_clipped = clip(model_output, MAX_PREVIEW_BYTES)
        args_text, args_clipped = clip(
            args if isinstance(args, str) else json.dumps(args, ensure_ascii=False, separators=(",", ":")),
            MAX_ARG_BYTES,
        )

        row = {
            "session": name,
            "session_title": title,
            "run": event.get("run"),
            "round": data.get("round"),
            "seq": event.get("seq"),
            "ms": event.get("ms"),
            "time_utc": iso(event.get("ms")),
            "tool": data.get("name"),
            "operation": operation,
            "call_id": call_id,
            "args": args,
            "args_clipped": args_clipped,
            "args_raw": args_raw,
            "status": result.get("status"),
            "code": result.get("code"),
            "elapsed_ms": result.get("elapsed_ms"),
            "result_ref": result.get("result_ref"),
            "revision": result.get("revision"),
            "source": result.get("source"),
            "guard": (result.get("guard") or {}).get("kind") if isinstance(result.get("guard"), dict) else None,
            "preview": preview,
            "preview_clipped": preview_clipped,
            "model_output_blob": result.get("model_output"),
        }
        for receipt_kind in ("exec_receipt", "edit_receipt", "validation_receipt", "rollback_receipt"):
            receipt_data = receipt.get(receipt_kind)
            if not receipt_data:
                continue
            if receipt_kind == "exec_receipt":
                if receipt_data.get("exit_code") is not None:
                    row["exit_code"] = receipt_data["exit_code"]
                for key in ("backend", "changed", "before_workspace_revision", "workspace_revision", "timed_out", "total_bytes"):
                    if key in receipt_data:
                        row[key] = receipt_data[key]
            elif receipt_kind == "validation_receipt":
                for key in ("check", "passed", "exit_code", "timed_out", "program_revision"):
                    if key in receipt_data:
                        row[key] = receipt_data[key]
            elif receipt_kind == "edit_receipt":
                for key in ("before_revision", "after_revision", "bytes"):
                    if key in receipt_data:
                        row[key] = receipt_data[key]
            elif receipt_kind == "rollback_receipt":
                if "files" in receipt_data:
                    row["changed"] = receipt_data["files"]
        rows.append(row)

    summary = {
        "session": name,
        "title": title,
        "events": len(events),
    }
    apply_row_summary(summary, rows)
    if conn is not None:
        conn.close()
    return rows, summary


def write_jsonl(path: Path, rows: list[dict]) -> int:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", encoding="utf-8", newline="\n") as fh:
        for row in rows:
            fh.write(json.dumps(row, ensure_ascii=False) + "\n")
    return len(rows)


def write_csv(path: Path, rows: list[dict]) -> None:
    columns = [
        "session", "run", "round", "seq", "time_utc", "tool", "operation",
        "status", "code", "exit_code", "elapsed_ms", "result_ref", "args",
    ]
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", encoding="utf-8-sig", newline="") as fh:
        writer = csv.DictWriter(fh, fieldnames=columns, extrasaction="ignore")
        writer.writeheader()
        for row in rows:
            out = dict(row)
            out["args"] = row.get("args") if isinstance(row.get("args"), str) else json.dumps(
                row.get("args"), ensure_ascii=False, separators=(",", ":")
            )
            writer.writerow(out)


def write_summary(path: Path, summaries: list[dict], outputs: list[tuple[str, int]]) -> None:
    total = sum(item["calls"] for item in summaries)
    totals = {category: sum(item.get(category, 0) for item in summaries) for category in ERROR_CATEGORIES}
    lines = [
        "# Tool call export",
        "",
        f"- sessions: {len(summaries)}",
        f"- tool calls: {total}",
        f"- errors: {sum(item['errors'] for item in summaries)}"
        f" (task_exec_failed {totals['task_exec_failed']}, guard_path {totals['guard_path']},"
        f" timeout_or_cancel {totals['timeout_or_cancel']}, edit_arg {totals['edit_arg']},"
        f" infra_error {totals['infra_error']}; EXEC_FAILED is task feedback, not harness friction)",
        "",
        "| session | calls | runs | clean runs | errors | task_exec_failed | guard_path | timeout_or_cancel | edit_arg | infra_error | tools | window (UTC) |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- | --- |",
    ]
    for item in summaries:
        tools = ", ".join(f"{name} {count}" for name, count in sorted(item["tools"].items()))
        window = f"{item['first_utc']} → {item['last_utc']}" if item["calls"] else ""
        lines.append(
            f"| {item['session']} | {item['calls']} | {item['runs']} | {item['clean_runs']} | {item['errors']} |"
            f" {item['task_exec_failed']} | {item['guard_path']} | {item['timeout_or_cancel']} |"
            f" {item['edit_arg']} | {item['infra_error']} | {tools} | {window} |"
        )
    lines += ["", "## Files", ""]
    for name, size in outputs:
        lines.append(f"- `{name}` ({size:,} bytes)")
    lines.append("")
    with open(path, "w", encoding="utf-8", newline="") as fh:
        fh.write("\n".join(lines))


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", default=".", help="workspace root containing .sourceharness/sessions")
    parser.add_argument("--session", action="append", default=[], help="session name to export (repeatable; default all)")
    parser.add_argument("--out", default="reports/tool-calls", help="output directory for this export")
    parser.add_argument("--since", default="", help="include calls at or after this ISO date (UTC, e.g. 2026-12-09)")
    parser.add_argument("--format", choices=["all", "jsonl", "csv"], default="all", help="which combined file to write")
    args = parser.parse_args()

    root = Path(args.root).resolve()
    sessions_root = root / ".sourceharness" / "sessions"
    if not sessions_root.is_dir():
        print(f"No sessions at {sessions_root}", file=sys.stderr)
        return 2

    if args.session:
        session_dirs = [sessions_root / name for name in args.session]
        missing = [str(path) for path in session_dirs if not path.is_dir()]
        if missing:
            print("Unknown session(s): " + ", ".join(missing), file=sys.stderr)
            return 2
    else:
        session_dirs = sorted(path for path in sessions_root.iterdir() if path.is_dir() and (path / "session.db").is_file())

    since_ms = 0
    if args.since:
        try:
            since_ms = int(datetime.fromisoformat(args.since).replace(tzinfo=timezone.utc).timestamp() * 1000)
        except ValueError:
            print(f"Invalid --since date: {args.since}", file=sys.stderr)
            return 2

    all_rows: list[dict] = []
    summaries: list[dict] = []
    for session_dir in session_dirs:
        rows, summary = collect_session(session_dir)
        if since_ms:
            rows = [row for row in rows if (row.get("ms") or 0) >= since_ms]
            apply_row_summary(summary, rows)
        summaries.append(summary)
        all_rows.extend(rows)
        write_jsonl(Path(args.out) / f"{session_dir.name}.jsonl", rows)

    outputs: list[tuple[str, int]] = []
    combined_jsonl = Path(args.out) / "all.jsonl"
    if args.format in ("all", "jsonl"):
        write_jsonl(combined_jsonl, all_rows)
        outputs.append((str(combined_jsonl), combined_jsonl.stat().st_size))
    if args.format in ("all", "csv"):
        combined_csv = Path(args.out) / "all.csv"
        write_csv(combined_csv, all_rows)
        outputs.append((str(combined_csv), combined_csv.stat().st_size))

    summary_path = Path(args.out) / "summary.md"
    write_summary(summary_path, summaries, outputs)
    print(f"Exported {len(all_rows)} tool calls from {len(summaries)} session(s) to {args.out}")
    for path, size in outputs + [(str(summary_path), summary_path.stat().st_size)]:
        print(f"  {path} ({size:,} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

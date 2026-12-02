#!/usr/bin/env python3
"""End-to-end check for the `source_harness-tray` session host.

The tray binary replaced the detached `serve start/stop/restart` loop, so its
lifecycle is now the only way a workspace gets a loopback session host. This
script drives the real binary: it must bind, publish `.sourceharness/server.json`,
answer the TCP `status` command, refuse a second host on the same workspace, and
tear the record down on `shutdown`.

The tray icon and its right-click menu are Windows-only and cannot be exercised
headless; everything the other platforms share is checked here.

    python scripts/verify_tray_host.py --exe target/release/source_harness-tray
"""

import argparse
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time

READY_TIMEOUT = 20.0
EXIT_TIMEOUT = 15.0


def record_path(root):
    return os.path.join(root, ".sourceharness", "server.json")


def wait_for_record(root, deadline):
    path = record_path(root)
    while time.time() < deadline:
        if os.path.exists(path):
            try:
                with open(path, "r", encoding="utf-8") as handle:
                    return json.load(handle)
            except (OSError, ValueError):
                pass
        time.sleep(0.05)
    return None


def send_commands(rec, commands, want=None):
    """Authenticate, send each command, and return the first reply that matches `want`."""
    with socket.create_connection(("127.0.0.1", rec["port"]), timeout=5) as conn:
        conn.settimeout(5)
        stream = conn.makefile("rwb", buffering=0)

        def line(obj):
            return (json.dumps(obj) + "\n").encode("utf-8")

        stream.write(line({"cmd": "auth", "token": rec["token"]}))
        for command in commands:
            stream.write(line(command))
        replies = []
        try:
            while True:
                raw = stream.readline()
                if not raw:
                    break
                parsed = json.loads(raw.decode("utf-8"))
                replies.append(parsed)
                if want is not None and all(parsed.get(k) == v for k, v in want.items()):
                    break
        except (OSError, ValueError):
            pass
        return replies


def spawn(exe, root, extra):
    return subprocess.Popen(
        [exe, "--root", root] + extra,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )


def stop_quietly(proc):
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait(timeout=5)


def check(condition, label, failures):
    print(("  PASS  " if condition else "  FAIL  ") + label)
    if not condition:
        failures.append(label)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", required=True, help="path to source_harness-tray")
    parser.add_argument("--root", help="workspace root (default: a temp dir)")
    parser.add_argument("--keep", action="store_true", help="leave the temp root behind")
    args = parser.parse_args()

    exe = os.path.abspath(args.exe)
    if not os.path.isfile(exe):
        print(f"error: tray binary not found at {exe}", file=sys.stderr)
        return 2

    root = os.path.abspath(args.root or tempfile.mkdtemp(prefix="sh-tray-verify-"))
    os.makedirs(root, exist_ok=True)
    failures = []
    first = second = None
    try:
        print(f"tray: {exe}\nroot: {root}")

        print("\nhost lifecycle")
        first = spawn(exe, root, [])
        rec = wait_for_record(root, time.time() + READY_TIMEOUT)
        if rec is None:
            check(False, "server.json appears", failures)
            return 1
        check(True, "server.json appears", failures)
        check(rec["pid"] == first.pid, f"record pid {rec['pid']} is the tray pid", failures)

        replies = send_commands(rec, [{"cmd": "status"}], want={"status": "running"})
        running = next((r for r in replies if r.get("status") == "running"), None)
        check(running is not None, "TCP status reports running", failures)
        if running:
            check(running.get("pid") == first.pid, "status pid matches the tray", failures)
            check(running.get("busy") is False, "host is idle before any prompt", failures)

        print("\nsecond host on the same workspace")
        second = spawn(exe, root, [])
        try:
            code = second.wait(timeout=EXIT_TIMEOUT)
        except subprocess.TimeoutExpired:
            code = None
        check(code is not None, "second tray exits instead of duplicating the host", failures)
        check(code not in (None, 0), f"second tray reports failure (exit {code})", failures)
        log = os.path.join(root, ".sourceharness", "tray.log")
        logged = ""
        if os.path.exists(log):
            with open(log, "r", encoding="utf-8") as handle:
                logged = handle.read()
        check("already running" in logged, "tray.log explains the refusal", failures)
        check(first.poll() is None, "first host keeps serving", failures)

        print("\nshutdown")
        send_commands(rec, [{"cmd": "shutdown"}], want={"status": "stopping"})
        try:
            code = first.wait(timeout=EXIT_TIMEOUT)
        except subprocess.TimeoutExpired:
            code = None
        check(code == 0, f"host exits cleanly on shutdown (exit {code})", failures)
        check(not os.path.exists(record_path(root)), "server record is removed", failures)
    finally:
        for proc in (first, second):
            if proc is not None:
                stop_quietly(proc)
        if not args.keep:
            shutil.rmtree(root, ignore_errors=True)

    if failures:
        print(f"\n{len(failures)} check(s) failed")
        return 1
    print("\nall checks passed")
    return 0


if __name__ == "__main__":
    sys.exit(main())

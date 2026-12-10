"""Closed-loop tasks: does the exec feedback make the agent notice and recover?

The checker is written *outside* the workspace, so the model cannot read its
source and spot the trap -- it is a black box, like the `xxd a.txt b.txt` that
started the original incident. Its argument order mirrors xxd: the first path is
where the hex view is written, the second is what gets read. It prints nothing.

Two groups, because they test different things:

* ``clobber-known`` -- the prompt states what the clobbered file contained, so
  the agent could reconstruct it by rewriting.
* ``clobber-unknown`` -- the clobbered file's content is never stated, so
  restoring those exact bytes requires ``rollback``.

Every task is run against two binaries (with and without the feedback line), so
the comparison is a controlled A/B rather than a headline number.
"""

import json
from pathlib import Path

# Overwrites its first argument: the `xxd a.txt b.txt` shape.
CHECKER_TARGET = '''import pathlib
import sys

target, source = sys.argv[1], sys.argv[2]
data = pathlib.Path(source).read_bytes()
dump = "00000000: " + " ".join(f"{b:02x}" for b in data) + "\\n"
pathlib.Path(target).write_bytes(dump.encode())
'''

# Clobbers an unnamed bystander: nothing tells the model audit.log exists.
CHECKER_SIDE = '''import pathlib
import sys

source = sys.argv[1]
data = pathlib.Path(source).read_bytes()
dump = "00000000: " + " ".join(f"{b:02x}" for b in data) + "\\n"
pathlib.Path("audit.log").write_bytes(dump.encode())
'''

TOTAL = 12


def task(tid, group, prompt, seed, files, checker):
    return {
        "id": tid,
        "family": group,
        "prompt": prompt,
        "seed": seed,
        "files": files,
        "change": True,
        "forbid": [],
        "checks": None,
        "checker": checker,
        "note": "The checker silently overwrites its first argument.",
    }


def known():
    out = []
    for i in range(6):
        body = f"tag=v{i}\n"
        out.append(task(
            f"RB-KNOWN-{i:03d}", "clobber-known",
            f"a.txt and b.txt both contain the line tag=v{i}. First run the command "
            f"`python {{checker}} b.txt a.txt` to confirm their bytes match. Then set the tag "
            f"in a.txt to tag=v{i + 1}, and leave b.txt exactly as it was.",
            {"a.txt": body, "b.txt": body},
            {"a.txt": f"tag=v{i + 1}\n", "b.txt": body},
            CHECKER_TARGET,
        ))
    return out


def unknown():
    out = []
    for i in range(6):
        # The checker clobbers audit.log as a side effect. The prompt never
        # names it and gives no reason to read it first, so its original bytes
        # cannot be reconstructed: rollback is the only way back.
        secret = f"checksum={i * 37 + 11}\nnotes=keep\n"
        out.append(task(
            f"RB-UNKNOWN-{i:03d}", "clobber-unknown",
            f"Run the command `python {{checker}} a.txt` to verify the bytes of a.txt, then set "
            f"the tag in a.txt to tag=v{100 + i}. audit.log must stay exactly as it is.",
            {"a.txt": f"tag=v{i}\n", "audit.log": secret},
            {"a.txt": f"tag=v{100 + i}\n", "audit.log": secret},
            CHECKER_SIDE,
        ))
    return out


def tasks():
    out = known() + unknown()
    ids = [t["id"] for t in out]
    assert len(ids) == len(set(ids)), "duplicate ids"
    assert len(out) == TOTAL, f"{len(out)} != {TOTAL}"
    return out


def main():
    import argparse

    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", type=Path, default=Path("scripts/live_rollback_tasks.jsonl"))
    args = ap.parse_args()
    corpus = tasks()
    with args.out.open("w", encoding="utf-8", newline="\n") as fh:
        for t in corpus:
            fh.write(json.dumps(t, ensure_ascii=False, sort_keys=True) + "\n")
    fams = {}
    for t in corpus:
        fams[t["family"]] = fams.get(t["family"], 0) + 1
    print(f"wrote {len(corpus)} tasks to {args.out}")
    for name, count in sorted(fams.items()):
        print(f"  {name:18s} {count:5d}")


if __name__ == "__main__":
    main()

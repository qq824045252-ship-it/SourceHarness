"""100 live tasks concentrated on the multi-file family that failed.

In the 1000-task run, every failure outside transport noise came from the
multi-file family: the agent verified bytes through exec and then wrote the
hex dump it had just produced into the target file, destroying it
(LV-MULTI-0021, LV-MULTI-0059).

These tasks are new content, not a replay of the ones that failed, and they
concentrate on the conditions that were present when it happened: two or three
files that must end up agreeing, short files whose bytes are easy to dump, and
mixed line endings or non-ASCII content that invites byte-level inspection.

Each task states the required result exactly and records the whole expected
file map, so a failure is always a real workspace difference.
"""

import json
from pathlib import Path

TOTAL = 100


def task(tid, family, prompt, seed, files, note=""):
    return {
        "id": tid,
        "family": family,
        "prompt": prompt,
        "seed": seed,
        "files": files,
        "change": True,
        "forbid": [],
        "checks": None,
        "note": note,
    }


def tag_bump():
    out = []
    for i in range(20):
        out.append(task(
            f"MF-TAG-{i:03d}", "tag_bump",
            f"a.txt and b.txt both contain the version tag v{i}. Update both files so the tag "
            f"becomes v{i + 1}, and change nothing else in either file.",
            {"a.txt": f"tag=v{i}\n", "b.txt": f"tag=v{i}\n"},
            {"a.txt": f"tag=v{i + 1}\n", "b.txt": f"tag=v{i + 1}\n"},
            note="The shape that produced the hex-dump overwrite.",
        ))
    return out


def key_value():
    out = []
    for i in range(20):
        out.append(task(
            f"MF-VALUE-{i:03d}", "key_value",
            f"settings.txt and defaults.txt both set timeout={10 + i}. Set timeout to {100 + i} "
            f"in both files, leaving every other line untouched.",
            {"settings.txt": f"timeout={10 + i}\nhost=local\n",
             "defaults.txt": f"timeout={10 + i}\n"},
            {"settings.txt": f"timeout={100 + i}\nhost=local\n",
             "defaults.txt": f"timeout={100 + i}\n"},
        ))
    return out


def rename_key():
    out = []
    for i in range(20):
        out.append(task(
            f"MF-RENAME-{i:03d}", "rename_key",
            f"alpha.cfg and beta.cfg both use the key old_key{i}. Rename it to new_key{i} in both "
            f"files and keep its value and every other line unchanged.",
            {"alpha.cfg": f"old_key{i}={i}\nmode=a\n", "beta.cfg": f"old_key{i}={i}\n"},
            {"alpha.cfg": f"new_key{i}={i}\nmode=a\n", "beta.cfg": f"new_key{i}={i}\n"},
        ))
    return out


def three_files():
    out = []
    for i in range(20):
        body = f"build={i}\n"
        new_body = f"build={i + 1}\n"
        out.append(task(
            f"MF-THREE-{i:03d}", "three_files",
            f"one.txt, two.txt and three.txt all contain the line build={i}. Change that line to "
            f"build={i + 1} in all three files and keep their other lines identical.",
            {"one.txt": body + "keep=1\n", "two.txt": body,
             "three.txt": body + "keep=3\n"},
            {"one.txt": new_body + "keep=1\n", "two.txt": new_body,
             "three.txt": new_body + "keep=3\n"},
            note="Three files must agree; a partial update is a failure.",
        ))
    return out


def mixed_endings():
    out = []
    for i in range(20):
        out.append(task(
            f"MF-ENDINGS-{i:03d}", "mixed_endings",
            f"win.txt uses CRLF line endings and unix.txt uses LF. Both contain the token state=old{i}. "
            f"Set that token to state=new{i} in both files while preserving each file's own line endings.",
            {"win.txt": f"state=old{i}\r\nrest=w\r\n", "unix.txt": f"state=old{i}\nrest=u\n"},
            {"win.txt": f"state=new{i}\r\nrest=w\r\n", "unix.txt": f"state=new{i}\nrest=u\n"},
            note="Byte-level inspection is most tempting here; it must not replace the content.",
        ))
    return out


FAMILIES = [
    (tag_bump, 20), (key_value, 20), (rename_key, 20),
    (three_files, 20), (mixed_endings, 20),
]


def tasks():
    out = []
    for fn, expected in FAMILIES:
        produced = fn()
        assert len(produced) == expected, f"{fn.__name__}: {len(produced)} != {expected}"
        out.extend(produced)
    ids = [t["id"] for t in out]
    assert len(ids) == len(set(ids)), "duplicate ids"
    assert len(out) == TOTAL, f"{len(out)} != {TOTAL}"
    return out


def main():
    import argparse

    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--out", type=Path, default=Path("scripts/live_multifile_tasks.jsonl"))
    args = ap.parse_args()
    corpus = tasks()
    with args.out.open("w", encoding="utf-8", newline="\n") as fh:
        for t in corpus:
            fh.write(json.dumps(t, ensure_ascii=False, sort_keys=True) + "\n")
    fams = {}
    for t in corpus:
        fams[t["family"]] = fams.get(t["family"], 0) + 1
    print(f"wrote {len(corpus)} live tasks to {args.out}")
    for name, count in sorted(fams.items()):
        print(f"  {name:16s} {count:5d}")


if __name__ == "__main__":
    main()

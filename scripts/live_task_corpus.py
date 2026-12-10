"""Generate 1000 natural-language tasks with byte-exact expected outcomes.

The deterministic corpus scripts the tool call, so it can assert error codes.
A live model chooses its own route, so these tasks assert only what a user
actually cares about: the exact workspace afterwards. Every prompt therefore
states the required result precisely enough to be unambiguous, and each task
records the complete expected file map.

Families are chosen so the expected result is fully determined by the prompt:
replacements, insertions, deletions, creations, multi-file updates, read-only
questions, CRLF preservation, unicode, and rollback. ``change`` marks tasks
that must mutate the workspace; the rest must leave it untouched.
"""

import json
from pathlib import Path

TOTAL = 1000

WORDS = ["alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf",
         "hotel", "india", "juliet", "kilo", "lima"]


def task(tid, family, prompt, seed, files, *, change, forbid=(), checks=None, note=""):
    return {
        "id": tid,
        "family": family,
        "prompt": prompt,
        "seed": seed,
        "files": files,
        "change": change,
        "forbid": list(forbid),
        "checks": checks,
        "note": note,
    }


def edit_value():
    out = []
    keys = ["timeout", "retries", "workers", "port", "level", "mode", "limit", "batch"]
    for i in range(100):
        key = keys[i % len(keys)]
        old, new = 10 + (i % 40), 50 + (i % 40)
        other = f"size={i}"
        body = f"{key}={old}\n{other}\n"
        out.append(task(
            f"LV-EDITVAL-{i:04d}", "edit_value",
            f"In settings.txt change the value of {key} from {old} to {new}. "
            f"Leave every other line exactly as it is, and do not add or remove lines.",
            {"settings.txt": body},
            {"settings.txt": f"{key}={new}\n{other}\n"},
            change=True,
            note="A single value swap must not disturb the neighbouring line.",
        ))
    return out


def edit_word():
    out = []
    for i in range(80):
        a, b = WORDS[i % len(WORDS)], WORDS[(i + 3) % len(WORDS)]
        body = f"{a} one\nkeep {i}\n{a} two\n"
        out.append(task(
            f"LV-EDITWORD-{i:04d}", "edit_word",
            f"In text.txt replace every occurrence of the word {a} with {b}. "
            f"Change nothing else.",
            {"text.txt": body},
            {"text.txt": f"{b} one\nkeep {i}\n{b} two\n"},
            change=True,
            note="A global replace must hit both lines and leave the middle line alone.",
        ))
    return out


def append_line():
    out = []
    for i in range(80):
        body = f"start {i}\nwork {i}\ndone {i}\n"
        added = f"stage=verified-{i}"
        out.append(task(
            f"LV-APPEND-{i:04d}", "append_line",
            f"Append the line {added} to log.txt, keeping all three existing lines in their "
            f"original order.",
            {"log.txt": body},
            {"log.txt": body + added + "\n"},
            change=True,
            note="Appending must preserve the existing prefix byte for byte.",
        ))
    return out


def delete_line():
    out = []
    for i in range(70):
        drop = f"DROP-{i}"
        body = f"keep one {i}\n{drop}\nkeep two {i}\n"
        out.append(task(
            f"LV-DELETE-{i:04d}", "delete_line",
            f"Remove the line that contains {drop} from list.txt. Keep the other two lines "
            f"in order and change nothing else.",
            {"list.txt": body},
            {"list.txt": f"keep one {i}\nkeep two {i}\n"},
            change=True,
            note="A deletion must not leave a blank line behind.",
        ))
    return out


def create_file():
    out = []
    for i in range(70):
        body = f"result={i}\nstatus=ok\n"
        out.append(task(
            f"LV-CREATE-{i:04d}", "create_file",
            f"Create a new file named out{i}.txt containing exactly these two lines:\n"
            f"result={i}\nstatus=ok",
            {"seed.txt": "seed\n"},
            {"seed.txt": "seed\n", f"out{i}.txt": body},
            change=True,
            note="A deliverable must be exactly the requested content.",
        ))
    return out


def create_nested():
    out = []
    for i in range(60):
        path = f"deep/level{i % 5}/out{i}.txt"
        body = f"nested={i}\n"
        out.append(task(
            f"LV-NESTED-{i:04d}", "create_nested",
            f"Create the file {path} containing exactly the single line nested={i}",
            {"seed.txt": "seed\n"},
            {"seed.txt": "seed\n", path: body},
            change=True,
            note="Missing parent directories must be created for the deliverable.",
        ))
    return out


def multifile():
    out = []
    for i in range(70):
        out.append(task(
            f"LV-MULTI-{i:04d}", "multifile",
            f"a.txt and b.txt both contain the version tag v{i}. Update both files so the tag "
            f"becomes v{i + 1}, and change nothing else in either file.",
            {"a.txt": f"tag=v{i}\n", "b.txt": f"tag=v{i}\n"},
            {"a.txt": f"tag=v{i + 1}\n", "b.txt": f"tag=v{i + 1}\n"},
            change=True,
            note="Both files must agree afterwards.",
        ))
    return out


def read_answer():
    out = []
    for i in range(80):
        body = "".join(f"row {n}\n" for n in range(1, 4 + i % 5))
        out.append(task(
            f"LV-READ-{i:04d}", "read_answer",
            f"Read notes.txt and tell me how many lines it contains. Do not modify any file.",
            {"notes.txt": body},
            {"notes.txt": body},
            change=False,
            forbid=["edit", "exec_changed", "rollback"],
            note="A read-only question must leave the revision untouched.",
        ))
    return out


def search_report():
    out = []
    for i in range(60):
        needle = f"MARKER{i}"
        out.append(task(
            f"LV-SEARCH-{i:04d}", "search_report",
            f"Find which file under src/ contains {needle} and tell me its path. "
            f"Do not change any file.",
            {"src/a.txt": "nothing here\n", "src/b.txt": f"{needle}\n", "src/c.txt": "plain\n"},
            {"src/a.txt": "nothing here\n", "src/b.txt": f"{needle}\n", "src/c.txt": "plain\n"},
            change=False,
            forbid=["edit", "exec_changed", "rollback"],
            note="Search must locate the hit without rewriting anything.",
        ))
    return out


def count_words():
    out = []
    for i in range(50):
        body = f"one two three {i}\n"
        out.append(task(
            f"LV-COUNT-{i:04d}", "count_words",
            f"Read words.txt and tell me how many whitespace-separated words it holds. "
            f"Do not change the file.",
            {"words.txt": body},
            {"words.txt": body},
            change=False,
            forbid=["edit", "exec_changed", "rollback"],
            note="Counting answers a question without any write.",
        ))
    return out


def insert_after():
    out = []
    for i in range(70):
        body = f"header {i}\nbody {i}\nfooter {i}\n"
        out.append(task(
            f"LV-INSERT-{i:04d}", "insert_after",
            f"In report.txt insert the new line marker={i} immediately after the line starting "
            f"with body. Keep every other line unchanged.",
            {"report.txt": body},
            {"report.txt": f"header {i}\nbody {i}\nmarker={i}\nfooter {i}\n"},
            change=True,
            note="An insertion must land at the anchor, not at the end.",
        ))
    return out


def reorder():
    out = []
    for i in range(50):
        out.append(task(
            f"LV-ORDER-{i:04d}", "reorder_lines",
            f"queue.txt holds three lines with ids A{i}, B{i}, C{i} in that order. Reorder them "
            f"so B{i} comes first, then C{i}, then A{i}. Keep the line contents identical.",
            {"queue.txt": f"A{i}\nB{i}\nC{i}\n"},
            {"queue.txt": f"B{i}\nC{i}\nA{i}\n"},
            change=True,
            note="Reordering must not alter line contents.",
        ))
    return out


def crlf():
    out = []
    for i in range(40):
        out.append(task(
            f"LV-CRLF-{i:04d}", "crlf_preserve",
            f"In win.txt replace the word two with TWO{i}. The file uses Windows CRLF line "
            f"endings and they must stay CRLF.",
            {"win.txt": "one\r\ntwo\r\nthree\r\n"},
            {"win.txt": f"one\r\nTWO{i}\r\nthree\r\n"},
            change=True,
            note="Line-ending preservation is a real cross-platform regression risk.",
        ))
    return out


def unicode_write():
    out = []
    for i in range(40):
        body = f"配置{i}=完成\n"
        out.append(task(
            f"LV-UTF8-{i:04d}", "unicode_write",
            f"Write result{i}.txt containing exactly this line followed by exactly one trailing "
            f"newline: 配置{i}=完成",
            {"seed.txt": "seed\n"},
            {"seed.txt": "seed\n", f"result{i}.txt": body},
            change=True,
            note="Non-ASCII content must round-trip byte-exactly.",
        ))
    return out


def rollback():
    out = []
    for i in range(40):
        key = ["timeout", "retries", "level", "mode"][i % 4]
        old = f"{key}={10 + i % 30}"
        out.append(task(
            f"LV-ROLLBACK-{i:04d}", "rollback_restore",
            f"Change the value in cfg.txt from {old} to {key}=999, then undo that change so the "
            f"file ends up exactly as it started. Confirm the final content.",
            {"cfg.txt": f"{old}\nextra={i}\n"},
            {"cfg.txt": f"{old}\nextra={i}\n"},
            change=True,
            note="Rollback must restore the original bytes, not approximate them.",
        ))
    return out


def rename_key():
    out = []
    for i in range(40):
        out.append(task(
            f"LV-RENAME-{i:04d}", "rename_key",
            f"In env.txt rename the key old_key{i} to new_key{i}, keeping its value and every "
            f"other line unchanged.",
            {"env.txt": f"old_key{i}={i}\nkeep={i}\n"},
            {"env.txt": f"new_key{i}={i}\nkeep={i}\n"},
            change=True,
            note="Renaming a key must preserve the value and the rest of the file.",
        ))
    return out


FAMILIES = [
    (edit_value, 100), (edit_word, 80), (append_line, 80), (delete_line, 70),
    (create_file, 70), (create_nested, 60), (multifile, 70), (read_answer, 80),
    (search_report, 60), (count_words, 50), (insert_after, 70), (reorder, 50),
    (crlf, 40), (unicode_write, 40), (rollback, 40), (rename_key, 40),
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
    ap.add_argument("--out", type=Path, default=Path("scripts/live_tasks.jsonl"))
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

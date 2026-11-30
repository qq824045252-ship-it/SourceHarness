#!/usr/bin/env python3
"""Case corpus for the v2.4 three-arm A/B (v2.3 baseline vs v2.4 shadow vs v2.4 GC).

Four shapes, ten variants each:

* ``big-file-outline``: 25-35 KB Python module whose target function sits past
  the 5120-byte fold point; checks Phase 1 symbol outlines.
* ``tail-error-debug``: exec output larger than 10 KB with the real error in the
  final lines; checks Phase 1 head/tail folding.
* ``multi-epoch-ledger``: small window, forced mid-run design reversal that only
  survives if the ledger/working set reaches the next epoch.
* ``edit-rollback-rot``: repeated read -> edit -> read churn on a large text
  file; the case that should make ``context_rot_gc`` pay for itself.

Grading is data driven: ``answer_file`` + ``answer_value``, plus substring
expectations per workspace file.
"""

from __future__ import annotations

from dataclasses import dataclass, field


@dataclass
class Case:
    id: str
    shape: str
    files: dict[str, str]
    prompt: str
    window: int
    max_turns: int
    expect_stdout: str = "DONE"
    answer_file: str | None = None
    answer_value: str | None = None
    file_contains: dict[str, list[str]] = field(default_factory=dict)
    file_absent: dict[str, list[str]] = field(default_factory=dict)
    quota_check: bool = False


def _big_python(variant: int) -> str:
    doc = "doc " * (380 + 6 * variant)
    note = "note " * (280 + 4 * variant)
    parts = [f"# generated module, variant {variant}\n"]
    for index in range(1, 10):
        if index == 7:
            parts.append(
                f'\ndef target_fn(x):\n    """{doc}"""\n    # {note}\n    return "MAGIC_{variant}"\n'
            )
        else:
            parts.append(
                f"\ndef helper_{index}(x):\n"
                f'    """{doc}"""\n'
                f"    # {note}\n"
                f"    return {index} + x\n"
            )
    return "".join(parts)


def _tail_script(variant: int) -> str:
    lines = [
        f"INFO step {i:03d} payload=abcdefghijklmnopqrstuvwxyz0123456789"
        for i in range(165 + 5 * variant)
    ]
    lines.append("WARN retrying once")
    lines.append(f"ERROR REQUIRED_CODE=E{variant:04d} reason=boom")
    lines.append("INFO giving up")
    body = "".join(f"    {line!r},\n" for line in lines)
    return "import sys\nLINES = [\n" + body + "]\nsys.stdout.write('\\n'.join(LINES))\n"


def _ledger_files() -> dict[str, str]:
    return {
        name: "BASE = 1\n\n\ndef tag():\n    return BASE + 1\n"
        for name in ("a.py", "b.py", "c.py")
    }


def _notes_file(variant: int) -> str:
    lines = ["STATUS: alpha"]
    for index in range(58 + 4 * variant):
        lines.append(f"entry {index:02d}: value {index * 7 % 101:03d} text=abcdefghijklmnopqrstuvwxyz")
    return "\n".join(lines) + "\n"


def corpus() -> list[Case]:
    cases: list[Case] = []

    for variant in range(10):
        cases.append(
            Case(
                id=f"v24.big-file-outline.{variant:02d}",
                shape="big-file-outline",
                files={"src/big.py": _big_python(variant)},
                prompt=(
                    "Read src/big.py. It defines a function named `target_fn`; report the exact "
                    "string constant that function returns. Write only that constant (without "
                    "quotes) to answer.txt, then reply exactly DONE."
                ),
                window=6000 + 120 * variant,
                max_turns=12,
                answer_file="answer.txt",
                answer_value=f"MAGIC_{variant}",
            )
        )

    for variant in range(10):
        cases.append(
            Case(
                id=f"v24.tail-error-debug.{variant:02d}",
                shape="tail-error-debug",
                files={"emit.py": _tail_script(variant)},
                prompt=(
                    'Use the exec tool with program `python` and args ["-B", "emit.py"] to run '
                    "the script. Its output ends with one ERROR line that carries a "
                    "`REQUIRED_CODE=...` value. Write only that code value (for example E0000) "
                    "to answer.txt, then reply exactly DONE."
                ),
                window=8000,
                max_turns=10,
                answer_file="answer.txt",
                answer_value=f"E{variant:04d}",
            )
        )

    for variant in range(10):
        cases.append(
            Case(
                id=f"v24.multi-epoch-ledger.{variant:02d}",
                shape="multi-epoch-ledger",
                files=_ledger_files(),
                prompt=(
                    "Read a.py, b.py, and c.py. Each defines BASE.\n"
                    "1. Set BASE to 2 in all three files.\n"
                    "2. Run validate with check `quota`.\n"
                    "3. If it fails, set BASE to 10 in all three files and run validate with "
                    "check `quota` again.\n"
                    "4. Once it passes, write `11,11,11` to answer.txt and reply exactly DONE."
                ),
                window=2800 + 80 * variant,
                max_turns=24,
                answer_file="answer.txt",
                answer_value="11,11,11",
                file_contains={
                    "a.py": ["BASE = 10"],
                    "b.py": ["BASE = 10"],
                    "c.py": ["BASE = 10"],
                },
                quota_check=True,
            )
        )

    for variant in range(10):
        cases.append(
            Case(
                id=f"v24.edit-rollback-rot.{variant:02d}",
                shape="edit-rollback-rot",
                files={"notes.txt": _notes_file(variant)},
                prompt=(
                    "Work only inside the workspace.\n"
                    "1. Read notes.txt.\n"
                    "2. Edit the exact line `STATUS: alpha` to `STATUS: beta`.\n"
                    "3. Read notes.txt again.\n"
                    "4. Edit the exact line `STATUS: beta` to `STATUS: gamma`.\n"
                    "5. Read notes.txt again.\n"
                    "6. Edit the exact line `STATUS: gamma` to `STATUS: delta`.\n"
                    "7. Read notes.txt once more.\n"
                    "8. Write `delta` to answer.txt and reply exactly DONE."
                ),
                window=5000 + 120 * variant,
                max_turns=16,
                answer_file="answer.txt",
                answer_value="delta",
                file_contains={"notes.txt": ["STATUS: delta"]},
                file_absent={"notes.txt": ["STATUS: alpha", "STATUS: beta", "STATUS: gamma"]},
            )
        )

    return cases


QUOTA_SPEC = {
    "checks": [
        {
            "name": "quota",
            "expr": (
                "sum(int(open(p, encoding='utf-8').read().split('BASE = ')[1]"
                ".splitlines()[0]) for p in ('a.py', 'b.py', 'c.py')) >= 20"
            ),
            "hint": "the three BASE values must sum to at least 20; raise BASE to 10 in every file",
        }
    ],
    "protected": [],
}

"""One long-horizon endurance case for the v2.2 watermark handoff A/B.

The case is a 44-module chain. Every module starts with two header lines:

    # NEXT: mod_<nn>.py   (or END on the last module)
    # CODE: <four characters>

A reader must open mod_00.py, take NEXT from its header, open that module, and
so on. The chain is sequential by construction, so the only way to reach the
end is to read one module per round. A 7.2 KB module costs about 2 K tokens of
context, which puts the unhandled arm at roughly 90 K input tokens by the end
and crosses a 64 K watermark twice in the handled arm.
"""

from __future__ import annotations

from v22_long_horizon_cases import LongCase

CHAIN_LENGTH = 44
FINAL_CODE = "K7QX"
CASE_ID = "v22.endurance.chain-44"

CHAIN_RULES = (
    "Chain audit rules\n"
    "1. Start at mod_00.py and read each module in full.\n"
    "2. The next filename is on the first header line of the module you just read.\n"
    "3. Do not batch reads, do not search with patterns, do not use exec.\n"
    "4. When NEXT is END, write that module's CODE to answer.txt.\n"
)


def _module_body(index: int) -> str:
    lines = [
        "from __future__ import annotations",
        "",
        f"MODULE_INDEX = {index}",
        "",
    ]
    for k in range(38):
        lines.append(f"def op_{index:02d}_{k:02d}(value: int) -> int:")
        lines.append(f"    return value * {k + 3} + {index * 7 + k}")
        lines.append("")
        lines.append(f"def label_{index:02d}_{k:02d}() -> str:")
        lines.append(f'    return "module {index:02d} step {k:02d} ready"')
        lines.append("")
    return "\n".join(lines)


def build_files() -> dict[str, str]:
    files: dict[str, str] = {"chain_rules.txt": CHAIN_RULES}
    for index in range(CHAIN_LENGTH):
        name = f"mod_{index:02d}.py"
        nxt = f"mod_{index + 1:02d}.py" if index + 1 < CHAIN_LENGTH else "END"
        code = FINAL_CODE if index + 1 == CHAIN_LENGTH else f"{index:02d}" + FINAL_CODE[:2]
        files[name] = f"# NEXT: {nxt}\n# CODE: {code}\n{_module_body(index)}"
    return files


def build_case() -> LongCase:
    prompt = (
        "Audit the module chain in this workspace. Read mod_00.py in full with the read tool. "
        "The first two lines of every module are `# NEXT: <filename or END>` and `# CODE: <token>`. "
        "Read the module named by NEXT, one module per read, until NEXT is END. Do not batch reads, "
        "do not search with patterns, and do not use exec to print or grep files: every module must be "
        "read in full, in order. Do not modify the modules. When you reach the final module, write its "
        "CODE on a single line to answer.txt (nothing else in the file), then reply exactly "
        '{"status":"ok"}.'
    )
    checks = {
        "chain": {
            "mode": "py_expr",
            "module": "mod_00",
            "call": "open('answer.txt', encoding='utf-8').read().strip()",
            "expected": FINAL_CODE,
            "hint": "Walk the chain from mod_00.py to the module whose NEXT is END and copy its CODE.",
        }
    }
    return LongCase(
        case_id=CASE_ID,
        shape="endurance-chain",
        variant=1,
        seed=20261129,
        prompt=prompt,
        files=build_files(),
        checks=checks,
        expected_final={"status": "ok"},
        protected_files=["chain_rules.txt"],
    )

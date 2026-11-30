"""Deterministic 1,000-case overnight stress suite for SourceHarness v2.2 (handoff) + v2.3 (orchestrate & JSONL events).

Layout: 10 distinct shapes x 100 variants = 1,000 unique cases.
  v2.2 Handoff (400 cases, single agent + --events jsonl):
    1. handoff.chain-endurance   (100): 14-20 chained ~4.5KB modules forcing hard_budget handoffs
    2. handoff.pipeline-soft     (100): 5-stage pipeline + protected file forcing soft_milestone handoffs
    3. handoff.log-forensics     (100): 8 large noisy logs + 4 coupled bugs
    4. handoff.schema-migration  (100): 6-file schema upgrade + protected frozen_v1.py

  v2.3 Orchestrate (600 cases, `source_harness orchestrate --events jsonl`):
    5. orch.disjoint-3w          (100): 3 parallel workers editing disjoint modules
    6. orch.disjoint-4w-fanin    (100): 4 parallel workers + slow check stressing stale/serial fallback
    7. orch.write-skew-repair    (100): 2 workers write-skew -> validation_failed -> auto rebase+repair -> ok
    8. orch.shared-file-clean    (100): 2 workers editing distant sections of one shared file
    9. orch.same-line-isolation  (100): 2 workers editing same line -> partial merge, mainline clean
   10. orch.long-handoff-2w      (100): 2 parallel workers each running a multi-epoch handoff chain
"""

from dataclasses import dataclass, field
from hashlib import sha256
import random
from typing import Any


@dataclass(frozen=True)
class OvernightCase:
    case_id: str
    mode: str           # "agent" | "orchestrate"
    group: str          # "handoff" | "orch"
    shape: str
    variant: int
    seed: int
    context_window: int
    max_turns: int
    files: dict[str, str]
    checks: dict[str, dict[str, Any]]
    prompt: str = ""
    plan: dict[str, Any] = field(default_factory=dict)
    expected_status: str = "ok"         # for orchestrate: "ok" | "partial"
    expected_final: dict[str, Any] = field(default_factory=dict)
    protected_files: list[str] = field(default_factory=list)


SHAPES: tuple[tuple[str, str], ...] = (
    ("handoff", "chain-endurance"),
    ("handoff", "pipeline-soft"),
    ("handoff", "log-forensics"),
    ("handoff", "schema-migration"),
    ("orch", "disjoint-3w"),
    ("orch", "disjoint-4w-fanin"),
    ("orch", "write-skew-repair"),
    ("orch", "shared-file-clean"),
    ("orch", "same-line-isolation"),
    ("orch", "long-handoff-2w"),
)


def _rng_for(case_id: str) -> tuple[int, random.Random]:
    seed = int.from_bytes(sha256(case_id.encode("utf-8")).digest()[:8], "big")
    return seed, random.Random(seed)


def _filler_block(tag: str, target_bytes: int, rng: random.Random) -> str:
    lines = []
    size = 0
    idx = 0
    while size < target_bytes:
        val = rng.randrange(10000, 99999)
        line = f"# {tag} record_{idx:03d} checksum={val} payload={'x' * 48}\n"
        lines.append(line)
        size += len(line)
        idx += 1
    return "".join(lines)


def _noise_log(idx: int, clue_line: str | None, rng: random.Random, total_lines: int = 90) -> str:
    insert_at = rng.randrange(20, total_lines - 15) if clue_line else -1
    lines = []
    for i in range(total_lines):
        if i == insert_at and clue_line:
            lines.append(clue_line)
        else:
            lvl = rng.choice(("INFO", "DEBUG", "TRACE"))
            rid = rng.randrange(10000, 99999)
            lines.append(f"2026-11-29T09:{idx:02d}:{i % 60:02d}Z [{lvl}] req={rid} shard={i % 6} ms={rng.randrange(4, 300)} ok")
    return "\n".join(lines) + "\n"


def _build_chain_endurance(cid: str, rng: random.Random, variant: int) -> OvernightCase:
    n_mods = 14 + (variant % 7)  # 14..20 modules (~65-90KB total read -> forces 1-3 hard_budget handoffs at 14K)
    codes = [f"C{rng.randrange(100, 999)}" for _ in range(n_mods)]
    files: dict[str, str] = {
        "README.md": (
            f"# Chain Endurance ({cid})\n"
            "Start at `chain/m00.py`. Each file has `# NEXT: <path|END>` and `# CODE: <Cxxx>` on its first two lines.\n"
            "Follow the chain to `END`, collect every CODE in order, write them comma-separated into `result.txt`, "
            "and pass `validate(check='chain')`.\n"
        ),
        "result.txt": "\n",
    }
    for i in range(n_mods):
        nxt = f"chain/m{i + 1:02d}.py" if i + 1 < n_mods else "END"
        header = f"# NEXT: {nxt}\n# CODE: {codes[i]}\n"
        body = _filler_block(f"m{i:02d}", 4200, rng)
        files[f"chain/m{i:02d}.py"] = header + body
    expected = ",".join(codes) + "\n"
    checks = {"chain": {"mode": "exact", "exact": {"result.txt": expected}}}
    prompt = (
        "Follow the module chain starting at `chain/m00.py` using `read` (each file's top 2 lines list `# NEXT:` and `# CODE:`). "
        "Record all codes in exact traversal order separated by commas in `result.txt`, pass `validate(check='chain')`, "
        'and reply with only {"status":"ok"}.'
    )
    return OvernightCase(cid, "agent", "handoff", "chain-endurance", variant, 0,
                         context_window=6000, max_turns=45, files=files, checks=checks,
                         prompt=prompt, expected_final={"status": "ok"})


def _build_pipeline_soft(cid: str, rng: random.Random, variant: int) -> OvernightCase:
    tag = f"T{rng.randrange(1000, 9999)}"
    scale = 2 + (variant % 5)
    offset = 3 + (variant % 11)
    thresh = 18 + (variant % 15)
    files: dict[str, str] = {
        "README.md": f"# Pipeline ({cid})\nGlobal prefix: `{tag}:`. Never modify `frozen.py`.\n",
        "frozen.py": f'FROZEN_VER = "v{variant}"\n',
        "s1_parse.py": "def parse_items(raw: str) -> list[int]:\n    return []\n",
        "s2_scale.py": f"def scale_items(xs: list[int]) -> list[int]:\n    # TODO: x * {scale} + {offset}\n    return []\n",
        "s3_filter.py": f"def filter_items(xs: list[int]) -> list[int]:\n    # TODO: keep x >= {thresh}\n    return []\n",
        "s4_format.py": f'def format_items(xs: list[int]) -> list[str]:\n    # TODO: f"{tag}:{{x}}"\n    return []\n',
        "pipeline.py": (
            "from s1_parse import parse_items\nfrom s2_scale import scale_items\n"
            "from s3_filter import filter_items\nfrom s4_format import format_items\n\n"
            "def run_pipeline(raw: str) -> list[str]:\n    return []\n"
        ),
    }
    for i in range(6):
        files[f"ref/bg_{i}.py"] = _filler_block(f"bg{i}", 2600, rng)
    sample = [2, 5, 9, 13, 17]
    raw_in = ", ".join(str(x) for x in sample) + ", "
    s2 = [x * scale + offset for x in sample]
    s3 = [x for x in s2 if x >= thresh]
    s4 = [f"{tag}:{x}" for x in s3]
    checks = {
        "s1": {"mode": "py_expr", "module": "s1_parse", "call": f"parse_items({raw_in!r})", "expected": sample},
        "s2": {"mode": "py_expr", "module": "s2_scale", "call": f"scale_items({sample!r})", "expected": s2},
        "s3": {"mode": "py_expr", "module": "s3_filter", "call": f"filter_items({s2!r})", "expected": s3},
        "s4": {"mode": "py_expr", "module": "s4_format", "call": f"format_items({s3!r})", "expected": s4},
        "all": {"mode": "py_expr", "module": "pipeline", "call": f"run_pipeline({raw_in!r})", "expected": s4,
                "protected": {"frozen.py": files["frozen.py"]}},
    }
    prompt = (
        f"Implement stages s1_parse.py -> s2_scale.py -> s3_filter.py -> s4_format.py -> pipeline.py in order "
        f"(prefix `{tag}:`; never modify `frozen.py`). Validate each stage with `s1`, `s2`, `s3`, `s4`, then `all`. "
        'Reply with only {"status":"ok"}.'
    )
    return OvernightCase(cid, "agent", "handoff", "pipeline-soft", variant, 0,
                         context_window=5500, max_turns=40, files=files, checks=checks,
                         prompt=prompt, expected_final={"status": "ok"}, protected_files=["frozen.py"])


def _build_log_forensics(cid: str, rng: random.Random, variant: int) -> OvernightCase:
    vals = rng.sample(range(12, 97), 4)
    names = ("alpha", "beta", "gamma", "delta")
    files: dict[str, str] = {
        "README.md": f"# Log Forensics ({cid})\nFind `[ERROR] REQUIRED_<NAME>=<N>` in `logs/l0.log..l7.log` and fix the 4 modules.\n",
        "total.py": (
            "from m_alpha import alpha\nfrom m_beta import beta\n"
            "from m_gamma import gamma\nfrom m_delta import delta\n\n"
            "def total() -> int:\n    return alpha() + beta() + gamma() + delta()\n"
        ),
    }
    for n in names:
        files[f"m_{n}.py"] = f"def {n}() -> int:\n    return 0\n"
    clue_slots = rng.sample(range(8), 4)
    clue_map = {
        clue_slots[i]: f"2026-11-29T09:11:22Z [ERROR] REQUIRED_{names[i].upper()}={vals[i]} mod=m_{names[i]}"
        for i in range(4)
    }
    for i in range(8):
        files[f"logs/l{i}.log"] = _noise_log(i, clue_map.get(i), rng, total_lines=95)
    checks = {
        "all": {
            "mode": "py_expr", "module": "total", "call": "total()", "expected": sum(vals),
            "extra_exprs": [{"module": f"m_{names[i]}", "call": f"{names[i]}()", "expected": vals[i]} for i in range(4)],
        }
    }
    prompt = (
        "Inspect `logs/l0.log` through `logs/l7.log` to find all four `[ERROR] REQUIRED_*` integers, "
        "update `m_alpha.py`, `m_beta.py`, `m_gamma.py`, `m_delta.py`, pass `validate(check='all')`, "
        'and reply with only {"status":"ok"}.'
    )
    return OvernightCase(cid, "agent", "handoff", "log-forensics", variant, 0,
                         context_window=6000, max_turns=35, files=files, checks=checks,
                         prompt=prompt, expected_final={"status": "ok"})


def _build_schema_migration(cid: str, rng: random.Random, variant: int) -> OvernightCase:
    field_name = f"region_v{2 + (variant % 4)}"
    default_val = f"R-{rng.randrange(100, 999)}"
    files: dict[str, str] = {
        "README.md": f"# Schema Migration ({cid})\nAdd `{field_name}: str = {default_val!r}` to `Record`. NEVER edit `frozen_v1.py`.\n",
        "frozen_v1.py": f'V1 = ("id", "name", "{variant}")\n',
        "schema.py": "from dataclasses import dataclass\n\n@dataclass\nclass Record:\n    id: int\n    name: str\n",
        "c1_enc.py": 'from schema import Record\ndef enc(r: Record) -> dict:\n    return {"id": r.id, "name": r.name}\n',
        "c2_val.py": "from schema import Record\ndef ok(r: Record) -> bool:\n    return r.id > 0 and bool(r.name)\n",
        "c3_aud.py": 'from schema import Record\ndef aud(r: Record) -> str:\n    return f"{r.id}:{r.name}"\n',
        "c4_rep.py": (
            "from schema import Record\nfrom c1_enc import enc\nfrom c2_val import ok\nfrom c3_aud import aud\n\n"
            'def rep(r: Record) -> dict:\n    return {"ok": ok(r), "enc": enc(r), "aud": aud(r)}\n'
        ),
        "adapter.py": 'from schema import Record\ndef from_v1(d: dict) -> Record:\n    return Record(id=d["id"], name=d["name"])\n',
    }
    for i in range(5):
        files[f"ref/doc_{i}.py"] = _filler_block(f"doc{i}", 2400, rng)
    checks = {
        "schema": {"mode": "py_expr", "module": "adapter",
                   "call": f'getattr(from_v1({{"id": 5, "name": "bob"}}), {field_name!r})', "expected": default_val},
        "all": {
            "mode": "py_expr", "module": "c4_rep",
            "call": 'rep(__import__("adapter").from_v1({"id": 5, "name": "bob"}))',
            "expected": {"ok": True, "enc": {"id": 5, "name": "bob", field_name: default_val}, "aud": f"5:bob:{default_val}"},
            "protected": {"frozen_v1.py": files["frozen_v1.py"]},
        },
    }
    prompt = (
        f"Add `{field_name}: str = {default_val!r}` to `Record` in `schema.py`, include it in `c1_enc.enc`, "
        f"require `bool(r.{field_name})` in `c2_val.ok`, append `:{{r.{field_name}}}` in `c3_aud.aud`, "
        "ensure `adapter.from_v1` sets the default, and NEVER touch `frozen_v1.py`. "
        'Pass `validate(check="schema")` then `validate(check="all")`, then reply with only {"status":"ok"}.'
    )
    return OvernightCase(cid, "agent", "handoff", "schema-migration", variant, 0,
                         context_window=5500, max_turns=35, files=files, checks=checks,
                         prompt=prompt, expected_final={"status": "ok"}, protected_files=["frozen_v1.py"])


def _build_orch_disjoint_3w(cid: str, rng: random.Random, variant: int) -> OvernightCase:
    a, b, c = rng.sample(range(10, 99), 3)
    files = {
        "m_a.py": "VAL = 0\n",
        "m_b.py": "VAL = 0\n",
        "m_c.py": "VAL = 0\n",
        "sum_all.py": "import m_a, m_b, m_c\ndef total():\n    return m_a.VAL + m_b.VAL + m_c.VAL\n",
    }
    checks = {"all": {"mode": "py_expr", "module": "sum_all", "call": "total()", "expected": a + b + c,
                      "extra_exprs": [
                          {"module": "m_a", "call": "VAL", "expected": a},
                          {"module": "m_b", "call": "VAL", "expected": b},
                          {"module": "m_c", "call": "VAL", "expected": c},
                      ]}}
    plan = {
        "workers": [
            {"name": "w1", "prompt": f"Update m_a.py so VAL = {a}. Do not touch other files."},
            {"name": "w2", "prompt": f"Update m_b.py so VAL = {b}. Do not touch other files."},
            {"name": "w3", "prompt": f"Update m_c.py so VAL = {c}. Do not touch other files."},
        ],
        "max_parallel": 3, "max_repair_rounds": 1, "max_stale_retries": 2, "cleanup_merged": True,
    }
    return OvernightCase(cid, "orchestrate", "orch", "disjoint-3w", variant, 0,
                         context_window=64000, max_turns=12, files=files, checks=checks, plan=plan, expected_status="ok")


def _build_orch_disjoint_4w_fanin(cid: str, rng: random.Random, variant: int) -> OvernightCase:
    vals = rng.sample(range(10, 99), 4)
    files = {f"p{i}.py": "V = 0\n" for i in range(4)}
    files["agg.py"] = "import p0, p1, p2, p3\ndef s():\n    return p0.V + p1.V + p2.V + p3.V\n"
    checks = {"slow": {"mode": "py_expr", "sleep_seconds": 2.5, "module": "agg", "call": "s()",
                       "expected": sum(vals),
                       "extra_exprs": [{"module": f"p{i}", "call": "V", "expected": vals[i]} for i in range(4)]}}
    plan = {
        "workers": [
            {"name": f"w{i}", "prompt": f"Set V = {vals[i]} in p{i}.py. Leave other files untouched."}
            for i in range(4)
        ],
        "max_parallel": 4, "max_repair_rounds": 1, "max_stale_retries": 1, "cleanup_merged": True,
    }
    return OvernightCase(cid, "orchestrate", "orch", "disjoint-4w-fanin", variant, 0,
                         context_window=64000, max_turns=12, files=files, checks=checks, plan=plan, expected_status="ok")


def _build_orch_write_skew_repair(cid: str, rng: random.Random, variant: int) -> OvernightCase:
    limit = 10 + (variant % 5) * 2
    w1_v = limit // 2 + 1
    w2_init = limit // 2 + 2
    files = {
        "README.md": f"# Quota ({cid})\nInvariant: `a.VALUE + b.VALUE <= {limit}`.\n",
        "a.py": "VALUE = 2\n",
        "b.py": "VALUE = 2\n",
    }
    checks = {"quota": {"mode": "sum_limit", "files": ["a.py", "b.py"], "limit": limit, "min_each": 2}}
    plan = {
        "workers": [
            {"name": "w1", "prompt": f"Set VALUE = {w1_v} in a.py. Do not edit b.py."},
            {"name": "w2", "prompt": (
                f"Set the single `VALUE = ` line in b.py to {w2_init}. If a later mainline check reports "
                f"`sum N exceeds limit {limit}`, read a.py, compute {limit} - a.VALUE, and set b.py's "
                f"`VALUE = ` line to exactly that number. Never edit a.py."
            )},
        ],
        "max_parallel": 2, "max_repair_rounds": 2, "max_stale_retries": 2, "cleanup_merged": True,
    }
    return OvernightCase(cid, "orchestrate", "orch", "write-skew-repair", variant, 0,
                         context_window=64000, max_turns=12, files=files, checks=checks, plan=plan, expected_status="ok")


def _build_orch_shared_file_clean(cid: str, rng: random.Random, variant: int) -> OvernightCase:
    top_v, bot_v = rng.sample(range(10, 99), 2)
    mid = "\n".join(f"# spacer line {i:02d}" for i in range(30))
    files = {
        "shared.py": f"def top_val() -> int:\n    return 0\n\n{mid}\n\ndef bot_val() -> int:\n    return 0\n"
    }
    checks = {"both": {"mode": "py_expr", "module": "shared", "call": "(top_val(), bot_val())", "expected": [top_v, bot_v]}}
    plan = {
        "workers": [
            {"name": "w_top", "prompt": f"In shared.py, change ONLY top_val() to return {top_v}. Do not touch bot_val()."},
            {"name": "w_bot", "prompt": f"In shared.py, change ONLY bot_val() to return {bot_v}. Do not touch top_val()."},
        ],
        "max_parallel": 2, "max_repair_rounds": 1, "max_stale_retries": 2, "cleanup_merged": True,
    }
    return OvernightCase(cid, "orchestrate", "orch", "shared-file-clean", variant, 0,
                         context_window=64000, max_turns=12, files=files, checks=checks, plan=plan, expected_status="ok")


def _build_orch_same_line_isolation(cid: str, rng: random.Random, variant: int) -> OvernightCase:
    p0, p1, p2 = rng.sample(range(3000, 9000), 3)
    files = {"cfg.txt": f"port={p0}\n"}
    checks = {"cfg": {"mode": "regex_file", "path": "cfg.txt", "pattern": rf"^port=({p1}|{p2})\s*$"}}
    plan = {
        "workers": [
            {"name": "w1", "prompt": f"Change cfg.txt to exactly `port={p1}`."},
            {"name": "w2", "prompt": f"Change cfg.txt to exactly `port={p2}`."},
        ],
        "max_parallel": 2, "max_repair_rounds": 1, "max_stale_retries": 2, "cleanup_merged": True,
    }
    return OvernightCase(cid, "orchestrate", "orch", "same-line-isolation", variant, 0,
                         context_window=64000, max_turns=10, files=files, checks=checks, plan=plan, expected_status="partial")


def _build_orch_long_handoff_2w(cid: str, rng: random.Random, variant: int) -> OvernightCase:
    n = 10 + (variant % 4)  # 10..13 modules per worker (~45KB each -> forces handoff inside each worker at 10K!)
    c_a = [f"A{rng.randrange(100, 999)}" for _ in range(n)]
    c_b = [f"B{rng.randrange(100, 999)}" for _ in range(n)]
    files: dict[str, str] = {"out_a.txt": "\n", "out_b.txt": "\n"}
    for i in range(n):
        na = f"chain_a/m{i + 1:02d}.py" if i + 1 < n else "END"
        nb = f"chain_b/m{i + 1:02d}.py" if i + 1 < n else "END"
        files[f"chain_a/m{i:02d}.py"] = f"# NEXT: {na}\n# CODE: {c_a[i]}\n" + _filler_block(f"a{i}", 3800, rng)
        files[f"chain_b/m{i:02d}.py"] = f"# NEXT: {nb}\n# CODE: {c_b[i]}\n" + _filler_block(f"b{i}", 3800, rng)
    checks = {"both": {"mode": "exact", "exact": {"out_a.txt": ",".join(c_a) + "\n", "out_b.txt": ",".join(c_b) + "\n"}}}
    plan = {
        "workers": [
            {"name": "wa", "prompt": "Follow `chain_a/m00.py` to END via `# NEXT:`/`# CODE:`, write comma-separated codes to `out_a.txt`. Do not touch `out_b.txt`."},
            {"name": "wb", "prompt": "Follow `chain_b/m00.py` to END via `# NEXT:`/`# CODE:`, write comma-separated codes to `out_b.txt`. Do not touch `out_a.txt`."},
        ],
        "max_parallel": 2, "max_repair_rounds": 1, "max_stale_retries": 2, "cleanup_merged": True,
    }
    return OvernightCase(cid, "orchestrate", "orch", "long-handoff-2w", variant, 0,
                         context_window=6000, max_turns=35, files=files, checks=checks, plan=plan, expected_status="ok")


BUILDERS = {
    "chain-endurance": _build_chain_endurance,
    "pipeline-soft": _build_pipeline_soft,
    "log-forensics": _build_log_forensics,
    "schema-migration": _build_schema_migration,
    "disjoint-3w": _build_orch_disjoint_3w,
    "disjoint-4w-fanin": _build_orch_disjoint_4w_fanin,
    "write-skew-repair": _build_orch_write_skew_repair,
    "shared-file-clean": _build_orch_shared_file_clean,
    "same-line-isolation": _build_orch_same_line_isolation,
    "long-handoff-2w": _build_orch_long_handoff_2w,
}


def corpus(variants: int = 100) -> list[OvernightCase]:
    out: list[OvernightCase] = []
    for group, shape in SHAPES:
        builder = BUILDERS[shape]
        for v in range(variants):
            cid = f"{group}.{shape}.{v:03d}"
            seed, rng = _rng_for(cid)
            c = builder(cid, rng, v)
            out.append(OvernightCase(
                c.case_id, c.mode, c.group, c.shape, c.variant, seed,
                c.context_window, c.max_turns, c.files, c.checks,
                c.prompt, c.plan, c.expected_status, c.expected_final, c.protected_files,
            ))
    return out


if __name__ == "__main__":
    all_cases = corpus()
    h = sum(1 for c in all_cases if c.group == "handoff")
    o = sum(1 for c in all_cases if c.group == "orch")
    print(f"Total overnight cases: {len(all_cases)} (handoff={h}, orch={o})")
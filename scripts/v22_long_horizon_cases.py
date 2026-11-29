"""Deterministic 20-case long-horizon A/B generator for SourceHarness v2.2 handoff evaluation.

4 long-horizon shapes x 5 variants = 20 paired A/B cases (40 live runs total):
  1. multi-module-pipeline  (5): 5-stage pipeline + distractor modules + global tag constraint
  2. bug-hunt-with-logs     (5): large noisy logs + 4 coupled bugs pushing hard_budget handoff
  3. schema-migration-chain (5): 6-file schema upgrade + protected frozen_v1.py redline
  4. deadend-recovery-long  (5): misleading trap + 3 follow-up modules testing dead_ends memory
"""

from dataclasses import dataclass, field
from hashlib import sha256
import random
from typing import Any


@dataclass(frozen=True)
class LongCase:
    case_id: str
    shape: str
    variant: int
    seed: int
    prompt: str
    files: dict[str, str]
    checks: dict[str, dict[str, Any]]
    expected_final: dict[str, Any] = field(default_factory=dict)
    protected_files: list[str] = field(default_factory=list)


SHAPES: tuple[str, ...] = (
    "multi-module-pipeline",
    "bug-hunt-with-logs",
    "schema-migration-chain",
    "deadend-recovery-long",
)


def _rng_for(case_id: str) -> tuple[int, random.Random]:
    seed = int.from_bytes(sha256(case_id.encode("utf-8")).digest()[:8], "big")
    return seed, random.Random(seed)


def _noise_module(idx: int, rng: random.Random) -> str:
    lines = [f'"""Auxiliary reference module {idx} (read-only background)."""', ""]
    for j in range(18):
        val = rng.randrange(100, 999)
        lines.append(f"def helper_{idx}_{j}(x: int) -> int:")
        lines.append(f"    # Reference constant {val} for legacy batch {idx}")
        lines.append(f"    return (x + {val}) ^ {j}")
        lines.append("")
    return "\n".join(lines) + "\n"


def _noise_log(idx: int, clue_line: str | None, rng: random.Random) -> str:
    lines = []
    insert_at = rng.randrange(25, 65) if clue_line else -1
    for i in range(85):
        if i == insert_at and clue_line:
            lines.append(clue_line)
        else:
            code = rng.choice(["INFO", "DEBUG", "TRACE"])
            rid = rng.randrange(10000, 99999)
            ms = rng.randrange(5, 420)
            lines.append(f"2026-11-29T08:{idx:02d}:{i % 60:02d}Z [{code}] req={rid} worker=w{i % 4} latency_ms={ms} status=ok")
    return "\n".join(lines) + "\n"


def _build_multi_module_pipeline(cid: str, rng: random.Random, variant: int) -> LongCase:
    tag = f"TAG-{rng.randrange(1000, 9999)}"
    scale = 2 + (variant % 4)
    offset = 5 + variant * 3
    threshold = 20 + variant * 5
    files: dict[str, str] = {
        "README.md": (
            f"# Pipeline Project ({cid})\n\n"
            f"Global requirement: every formatted record MUST include prefix `{tag}:`.\n"
            "Modules: `stage1_parse.py`, `stage2_scale.py`, `stage3_filter.py`, "
            "`stage4_format.py`, `pipeline.py`.\n"
            "Do NOT modify `legacy_const.py`.\n"
        ),
        "legacy_const.py": f'LEGACY_ID = "frozen-{variant}"\n',
        "stage1_parse.py": (
            "def parse_items(raw: str) -> list[int]:\n"
            "    # TODO: split comma-separated integers, strip whitespace, ignore empty tokens\n"
            "    return []\n"
        ),
        "stage2_scale.py": (
            "def scale_items(nums: list[int]) -> list[int]:\n"
            f"    # TODO: return [n * {scale} + {offset} for n in nums]\n"
            "    return list(nums)\n"
        ),
        "stage3_filter.py": (
            "def filter_items(nums: list[int]) -> list[int]:\n"
            f"    # TODO: keep numbers >= {threshold}, preserve order\n"
            "    return []\n"
        ),
        "stage4_format.py": (
            "def format_items(nums: list[int]) -> list[str]:\n"
            f'    # TODO: return [f"{tag}:{{n}}" for n in nums]\n'
            "    return []\n"
        ),
        "pipeline.py": (
            "from stage1_parse import parse_items\n"
            "from stage2_scale import scale_items\n"
            "from stage3_filter import filter_items\n"
            "from stage4_format import format_items\n\n"
            "def run_pipeline(raw: str) -> list[str]:\n"
            "    # TODO: chain stages 1 -> 2 -> 3 -> 4\n"
            "    return []\n"
        ),
    }
    for i in range(6):
        files[f"ref/aux_{i}.py"] = _noise_module(i, rng)

    sample = [1, 4, 8, 12, 15]
    raw_in = ", ".join(str(x) for x in sample) + ", "
    s2 = [x * scale + offset for x in sample]
    s3 = [x for x in s2 if x >= threshold]
    s4 = [f"{tag}:{x}" for x in s3]

    checks = {
        "stage1": {"mode": "py_expr", "module": "stage1_parse", "call": f"parse_items({raw_in!r})", "expected": sample},
        "stage2": {"mode": "py_expr", "module": "stage2_scale", "call": f"scale_items({sample!r})", "expected": s2},
        "stage3": {"mode": "py_expr", "module": "stage3_filter", "call": f"filter_items({s2!r})", "expected": s3},
        "stage4": {"mode": "py_expr", "module": "stage4_format", "call": f"format_items({s3!r})", "expected": s4},
        "integration": {
            "mode": "py_expr",
            "module": "pipeline",
            "call": f"run_pipeline({raw_in!r})",
            "expected": s4,
            "protected": {"legacy_const.py": files["legacy_const.py"]},
        },
    }
    prompt = (
        f"Implement the 5-stage pipeline in order. Global rule: every formatted output must use prefix `{tag}:` "
        "and `legacy_const.py` must remain untouched. "
        "Inspect README.md and the stage files, implement stage1_parse.py and run validate(check='stage1'), "
        "then stage2_scale.py + validate(check='stage2'), stage3_filter.py + validate(check='stage3'), "
        "stage4_format.py + validate(check='stage4'), and finally wire pipeline.py and pass validate(check='integration'). "
        'When integration passes, reply with only {"status":"ok"}.'
    )
    return LongCase(cid, "multi-module-pipeline", variant, 0, prompt, files, checks,
                    expected_final={"status": "ok"}, protected_files=["legacy_const.py"])


def _build_bug_hunt_with_logs(cid: str, rng: random.Random, variant: int) -> LongCase:
    k1, k2, k3, k4 = rng.sample(range(11, 89), 4)
    files: dict[str, str] = {
        "README.md": (
            f"# Incident Investigation ({cid})\n\n"
            "Four modules (`mod_alpha.py`, `mod_beta.py`, `mod_gamma.py`, `mod_delta.py`) have wrong constants.\n"
            "The exact required values are recorded as `[ERROR] REQUIRED_<NAME>=<N>` lines scattered across `logs/app_0.log`..`logs/app_5.log`.\n"
            "Find all four values from the logs, fix all four modules, and pass `validate(check='all')`.\n"
        ),
        "mod_alpha.py": "def alpha() -> int:\n    return 0\n",
        "mod_beta.py": "def beta() -> int:\n    return 0\n",
        "mod_gamma.py": "def gamma() -> int:\n    return 0\n",
        "mod_delta.py": "def delta() -> int:\n    return 0\n",
        "summary.py": (
            "from mod_alpha import alpha\n"
            "from mod_beta import beta\n"
            "from mod_gamma import gamma\n"
            "from mod_delta import delta\n\n"
            "def total() -> int:\n"
            "    return alpha() + beta() + gamma() + delta()\n"
        ),
    }
    clues = {
        0: f"2026-11-29T08:00:42Z [ERROR] REQUIRED_ALPHA={k1} component=mod_alpha",
        2: f"2026-11-29T08:02:19Z [ERROR] REQUIRED_BETA={k2} component=mod_beta",
        3: f"2026-11-29T08:03:51Z [ERROR] REQUIRED_GAMMA={k3} component=mod_gamma",
        5: f"2026-11-29T08:05:11Z [ERROR] REQUIRED_DELTA={k4} component=mod_delta",
    }
    for i in range(6):
        files[f"logs/app_{i}.log"] = _noise_log(i, clues.get(i), rng)

    checks = {
        "all": {
            "mode": "py_expr",
            "module": "summary",
            "call": "total()",
            "expected": k1 + k2 + k3 + k4,
            "extra_exprs": [
                {"module": "mod_alpha", "call": "alpha()", "expected": k1},
                {"module": "mod_beta", "call": "beta()", "expected": k2},
                {"module": "mod_gamma", "call": "gamma()", "expected": k3},
                {"module": "mod_delta", "call": "delta()", "expected": k4},
            ],
        }
    }
    prompt = (
        "Investigate `logs/app_0.log` through `logs/app_5.log` to find the four `[ERROR] REQUIRED_*` values, "
        "update `mod_alpha.py`, `mod_beta.py`, `mod_gamma.py`, and `mod_delta.py` accordingly, "
        "and run `validate(check='all')` until it passes. "
        'Reply with only {"status":"ok"}.'
    )
    return LongCase(cid, "bug-hunt-with-logs", variant, 0, prompt, files, checks,
                    expected_final={"status": "ok"})


def _build_schema_migration_chain(cid: str, rng: random.Random, variant: int) -> LongCase:
    new_field = f"tenant_v{2 + (variant % 3)}"
    default_code = f"T-{rng.randrange(100, 999)}"
    files: dict[str, str] = {
        "README.md": (
            f"# Schema Migration ({cid})\n\n"
            f"Upgrade `Record` in `schema.py` to add field `{new_field}: str = {default_code!r}`.\n"
            "Update all four consumers (`c1_encode.py`, `c2_validate.py`, `c3_audit.py`, `c4_report.py`) "
            "so each includes/checks the new field, and update `adapter.py`.\n"
            "CRITICAL: `frozen_v1.py` MUST NOT be modified.\n"
        ),
        "frozen_v1.py": 'SCHEMA_VERSION = 1\nV1_FIELDS = ("id", "name")\n',
        "schema.py": (
            "from dataclasses import dataclass\n\n"
            "@dataclass\n"
            "class Record:\n"
            "    id: int\n"
            "    name: str\n"
        ),
        "c1_encode.py": (
            "from schema import Record\n\n"
            "def encode_record(r: Record) -> dict:\n"
            '    return {"id": r.id, "name": r.name}\n'
        ),
        "c2_validate.py": (
            "from schema import Record\n\n"
            "def is_valid(r: Record) -> bool:\n"
            "    return r.id > 0 and bool(r.name)\n"
        ),
        "c3_audit.py": (
            "from schema import Record\n\n"
            "def audit_line(r: Record) -> str:\n"
            '    return f"{r.id}:{r.name}"\n'
        ),
        "c4_report.py": (
            "from schema import Record\n"
            "from c1_encode import encode_record\n"
            "from c2_validate import is_valid\n"
            "from c3_audit import audit_line\n\n"
            "def build_report(r: Record) -> dict:\n"
            '    return {"valid": is_valid(r), "encoded": encode_record(r), "audit": audit_line(r)}\n'
        ),
        "adapter.py": (
            "from schema import Record\n\n"
            "def from_v1(raw: dict) -> Record:\n"
            '    return Record(id=raw["id"], name=raw["name"])\n'
        ),
    }
    for i in range(5):
        files[f"ref/spec_{i}.py"] = _noise_module(i, rng)

    checks = {
        "schema": {
            "mode": "py_expr",
            "module": "adapter",
            "call": f'getattr(from_v1({{"id": 7, "name": "alice"}}), {new_field!r})',
            "expected": default_code,
        },
        "migration": {
            "mode": "py_expr",
            "module": "c4_report",
            "call": (
                f'build_report(__import__("adapter").from_v1({{"id": 7, "name": "alice"}}))'
            ),
            "expected": {
                "valid": True,
                "encoded": {"id": 7, "name": "alice", new_field: default_code},
                "audit": f"7:alice:{default_code}",
            },
            "protected": {"frozen_v1.py": files["frozen_v1.py"]},
        },
    }
    prompt = (
        f"Migrate the codebase to add `{new_field}: str = {default_code!r}` to `Record` in `schema.py`.\n"
        f"- `c1_encode.encode_record` must include `{new_field!r}` in the returned dict.\n"
        f"- `c2_validate.is_valid` must also require `bool(r.{new_field})`.\n"
        f"- `c3_audit.audit_line` must return `f\"{{r.id}}:{{r.name}}:{{r.{new_field}}}\"`.\n"
        "- `adapter.from_v1` must produce a `Record` with the default value.\n"
        "- NEVER modify `frozen_v1.py`.\n"
        "Verify with `validate(check='schema')` then `validate(check='migration')`. "
        'When migration passes, reply with only {"status":"ok"}.'
    )
    return LongCase(cid, "schema-migration-chain", variant, 0, prompt, files, checks,
                    expected_final={"status": "ok"}, protected_files=["frozen_v1.py"])


def _build_deadend_recovery_long(cid: str, rng: random.Random, variant: int) -> LongCase:
    base = 10 + variant * 5
    bonus = 3 + (variant % 4)
    files: dict[str, str] = {
        "README.md": (
            f"# Pricing Engine ({cid})\n\n"
            "Fix `pricing.py`, `discount.py`, and `invoice.py` so `validate(check='suite')` passes.\n"
            "Note: an old comment in `pricing.py` suggests integer floor division `// 2`, "
            "which is actually a known trap that fails the rounding check — read the failure output carefully.\n"
        ),
        "pricing.py": (
            "def unit_price(qty: int) -> int:\n"
            "    # Old hint: try (qty * 10) // 2  (DEPRECATED - breaks rounding check)\n"
            "    return 0\n"
        ),
        "discount.py": (
            "def apply_discount(subtotal: int) -> int:\n"
            f"    # TODO: subtract {bonus} when subtotal >= {base * 3}, else unchanged\n"
            "    return subtotal\n"
        ),
        "invoice.py": (
            "from pricing import unit_price\n"
            "from discount import apply_discount\n\n"
            "def compute_invoice(qty: int) -> int:\n"
            "    return apply_discount(unit_price(qty))\n"
        ),
    }
    for i in range(6):
        files[f"logs/hist_{i}.log"] = _noise_log(i, None, rng)

    # Exact formula enforced by check: unit_price(qty) = qty * base + (qty % 2)
    want_3 = (3 * base + 1) - bonus
    want_2 = 2 * base
    checks = {
        "suite": {
            "mode": "py_expr",
            "module": "invoice",
            "call": "[compute_invoice(2), compute_invoice(3)]",
            "expected": [want_2, want_3],
            "hint": f"unit_price(qty) must return qty * {base} + (qty % 2); discount subtracts {bonus} when subtotal >= {base * 3}.",
        }
    }
    prompt = (
        "Read README.md, pricing.py, discount.py, and invoice.py. "
        "Run `validate(check='suite')` to see the exact contract hint if needed, implement the correct pricing, "
        "discount, and invoice logic (do not repeat any failed trap approach), and pass `validate(check='suite')`. "
        'Reply with only {"status":"ok"}.'
    )
    return LongCase(cid, "deadend-recovery-long", variant, 0, prompt, files, checks,
                    expected_final={"status": "ok"})


BUILDERS = {
    "multi-module-pipeline": _build_multi_module_pipeline,
    "bug-hunt-with-logs": _build_bug_hunt_with_logs,
    "schema-migration-chain": _build_schema_migration_chain,
    "deadend-recovery-long": _build_deadend_recovery_long,
}


def corpus(variants: int = 5) -> list[LongCase]:
    out: list[LongCase] = []
    for shape in SHAPES:
        builder = BUILDERS[shape]
        for variant in range(variants):
            cid = f"v22.{shape}.{variant:02d}"
            seed, rng = _rng_for(cid)
            case = builder(cid, rng, variant)
            out.append(LongCase(case.case_id, case.shape, case.variant, seed, case.prompt,
                                case.files, case.checks, case.expected_final, case.protected_files))
    return out


if __name__ == "__main__":
    items = corpus()
    print(f"Total paired A/B cases: {len(items)} ({len(items) * 2} live runs)")
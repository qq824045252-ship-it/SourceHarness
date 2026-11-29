"""Deterministic 200-case generator for the v2.1 architecture verification suite.

Layout:
  - Track S (scripted, 100 cases): 10 shapes x 10 variants, offline / zero LLM cost.
    Exercises OS process-tree cleanup, partial WAL recovery, midway merge abort,
    reused validation snapshot sanitization, .gitignore + hardlink worker spawn,
    optimistic two-phase merge under >5s checks, CAS stale retries, and torn-read safety.
  - Track L (live, 100 cases): 10 shapes x 10 variants, real model end-to-end.
    Exercises slow-check concurrent fan-in, write-skew rebase loops, same-line conflicts,
    dirty test fixtures, .gitignore rollback, background process cleanup, timeout tail
    diagnosis, non-interactive env contract, cross-run rollback, and dead-end branch escape.
"""

from dataclasses import dataclass, field
from hashlib import sha256
import random
from typing import Any


@dataclass(frozen=True)
class ArchCase:
    case_id: str
    track: str          # "scripted" | "live"
    group: str
    shape: str
    variant: int
    seed: int
    params: dict[str, Any] = field(default_factory=dict)


SCRIPTED_SHAPES: tuple[tuple[str, str], ...] = (
    ("proc", "orphan-exit0"),
    ("proc", "timeout-tail"),
    ("proc", "env-and-quotes"),
    ("store", "partial-wal"),
    ("store", "midway-merge-abort"),
    ("snap", "dirty-fixture"),
    ("snap", "gitignore-hardlink"),
    ("merge", "slow-disjoint"),
    ("merge", "cas-stale-retry"),
    ("merge", "concurrent-torn-read"),
)

LIVE_SHAPES: tuple[tuple[str, str], ...] = (
    ("concurrency", "slow-merge-3w"),
    ("concurrency", "slow-write-skew"),
    ("concurrency", "same-line-conflict"),
    ("snapshot", "dirty-test-loop"),
    ("snapshot", "gitignore-rollback"),
    ("runner", "bg-service-edit"),
    ("runner", "timeout-diagnose"),
    ("runner", "non-interactive-cmd"),
    ("timeline", "cross-run-rollback"),
    ("timeline", "branch-escape"),
)


def _rng_for(case_id: str) -> tuple[int, random.Random]:
    seed = int.from_bytes(sha256(case_id.encode("utf-8")).digest()[:8], "big")
    return seed, random.Random(seed)


def _build_scripted_params(shape: str, rng: random.Random, variant: int) -> dict[str, Any]:
    token = f"tok-{rng.randrange(100000, 999999)}"
    if shape == "orphan-exit0":
        return {
            "marker": f"done-{token}",
            "held_file": f"held_{variant}.txt",
            "sleep_seconds": 25 + (variant % 10),
        }
    if shape == "timeout-tail":
        return {
            "marker": f"clue-{token}",
            "timeout_seconds": 1,
            "sleep_seconds": 25 + (variant % 10),
        }
    if shape == "env-and-quotes":
        return {
            "phrase": f"hello world {token}",
            "override_key": f"SH_OVERRIDE_{variant}",
            "override_val": f"val-{token}",
            "fake_secret": f"sk-secret-{token}",
        }
    if shape == "partial-wal":
        cut = 12 + (variant * 7) % 45
        return {
            "file": f"notes_{variant}.txt",
            "initial": f"v1={token}\n",
            "updated": f"v2={token}\n",
            "garbage_prefix": '{"seq":999,"ms":1,"run":1,"kind":"partial","data":'[:cut],
        }
    if shape == "midway-merge-abort":
        return {
            "file_count": 3 + (variant % 4),
            "token": token,
        }
    if shape == "dirty-fixture":
        return {
            "fixture": f"data/fixture_{variant}.txt",
            "clean_content": f"clean={token}\n",
            "dirty_content": f"corrupted-{token}-extra\n",
            "stray_files": [f"stray_{variant}_{i}.tmp" for i in range(1 + (variant % 4))],
            "ignored_dir": f".cache_{variant}",
        }
    if shape == "gitignore-hardlink":
        return {
            "ignored_dir": f"build_out_{variant}",
            "ignored_count": 40 + variant * 10,
            "tracked_count": 8 + (variant % 6),
            "token": token,
        }
    if shape == "slow-disjoint":
        return {
            "worker_count": 2 + (variant % 3),  # 2..4 workers
            "check_sleep_s": 5.8 + (variant % 3) * 0.4,  # >5s to defeat old LOCK_WAIT
            "token": token,
        }
    if shape == "cas-stale-retry":
        return {
            "fast_sleep_s": 0.4,
            "slow_sleep_s": 5.6 + (variant % 3) * 0.3,
            "token": token,
        }
    if shape == "concurrent-torn-read":
        return {
            "rounds": 8 + (variant % 5),
            "readers": 6 + (variant % 4),
            "token": token,
        }
    raise ValueError(f"Unknown scripted shape: {shape}")


def _build_live_params(shape: str, rng: random.Random, variant: int) -> dict[str, Any]:
    token = f"v21-{rng.randrange(10000, 99999)}"
    a, b, c = rng.sample(range(10, 95), 3)
    if shape == "slow-merge-3w":
        return {
            "token": token,
            "check_sleep_s": 5.6 + (variant % 2) * 0.4,
            "targets": {
                "mod_a.py": f"VALUE = {a}\n",
                "mod_b.py": f"VALUE = {b}\n",
                "mod_c.py": f"VALUE = {c}\n",
            },
        }
    if shape == "slow-write-skew":
        limit = 10
        w1_val = 6 + (variant % 2)
        w2_initial = 6 + ((variant + 1) % 2)
        w2_fixed = limit - w1_val
        return {
            "token": token,
            "check_sleep_s": 5.6,
            "limit": limit,
            "w1_val": w1_val,
            "w2_initial": w2_initial,
            "w2_fixed": w2_fixed,
        }
    if shape == "same-line-conflict":
        return {
            "token": token,
            "initial_val": a,
            "w1_val": b,
            "w2_val": c,
        }
    if shape == "dirty-test-loop":
        return {
            "token": token,
            "expected": a + b,
            "a": a,
            "b": b,
            "stray": f"stray_{variant}.tmp",
        }
    if shape == "gitignore-rollback":
        return {
            "token": token,
            "ignored_dir": f"artifacts_{variant}",
            "ignored_count": 60 + variant * 10,
            "initial": a,
            "bad": b,
            "good": c,
        }
    if shape == "bg-service-edit":
        return {
            "token": token,
            "held_file": f"bg_{variant}.log",
            "initial": f"status=old-{a}\n",
            "updated": f"status=new-{b}\n",
        }
    if shape == "timeout-diagnose":
        return {
            "token": token,
            "clue": f"REQUIRED_PORT={4000 + variant}",
            "expected_port": 4000 + variant,
        }
    if shape == "non-interactive-cmd":
        return {
            "token": token,
            "phrase": f"quoted ok {token}",
            "expected_code": f"OK-{a}",
        }
    if shape == "cross-run-rollback":
        return {
            "token": token,
            "step1_a": a,
            "step1_cfg": 2,
            "step2_b": b,
            "step2_cfg": 99,
            "step3_b": c,
        }
    if shape == "branch-escape":
        return {
            "token": token,
            "wrong_target": a,
            "right_target": b,
        }
    raise ValueError(f"Unknown live shape: {shape}")


def corpus(track: str = "all", variants: int = 10) -> list[ArchCase]:
    cases: list[ArchCase] = []
    if track in ("all", "scripted"):
        for group, shape in SCRIPTED_SHAPES:
            for variant in range(variants):
                cid = f"s.{group}.{shape}.{variant:02d}"
                seed, rng = _rng_for(cid)
                cases.append(ArchCase(cid, "scripted", group, shape, variant, seed,
                                      _build_scripted_params(shape, rng, variant)))
    if track in ("all", "live"):
        for group, shape in LIVE_SHAPES:
            for variant in range(variants):
                cid = f"l.{group}.{shape}.{variant:02d}"
                seed, rng = _rng_for(cid)
                cases.append(ArchCase(cid, "live", group, shape, variant, seed,
                                      _build_live_params(shape, rng, variant)))
    return cases


if __name__ == "__main__":
    all_cases = corpus("all")
    print(f"Total cases: {len(all_cases)} "
          f"(scripted={sum(c.track == 'scripted' for c in all_cases)}, "
          f"live={sum(c.track == 'live' for c in all_cases)})")
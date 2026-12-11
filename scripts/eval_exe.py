"""Shared exe-staging helper for evaluation scripts.

Windows keeps a running executable locked: an evaluation that launches
``target/debug/source_harness.exe`` while a concurrent ``cargo build`` /
``cargo test`` relinks the same file makes the build fail with os error 32
(file in use). Staging a byte-identical copy into a private temp directory
before launching decouples evaluations from live build artifacts, so a
build and an evaluation can run in parallel.

The copy preserves the file bytes, so every ``exe_sha256`` / ``binary_sha256``
provenance hash is unchanged. The temp directory is removed at interpreter
exit (best effort: a still-running child may keep its copy on Windows).
"""

import atexit
import shutil
import tempfile
from pathlib import Path


def stage_exe(exe):
    """Copy ``exe`` into a fresh temp directory and return the staged path."""
    source = Path(exe).resolve(strict=True)
    dest_dir = Path(tempfile.mkdtemp(prefix="sh-eval-exe-"))
    staged = dest_dir / source.name
    shutil.copy2(source, staged)
    atexit.register(shutil.rmtree, dest_dir, ignore_errors=True)
    return staged

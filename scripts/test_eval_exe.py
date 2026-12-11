"""Regression tests for the shared exe-staging helper."""

import hashlib
import tempfile
import unittest
from pathlib import Path

from eval_exe import stage_exe


class StageExeTests(unittest.TestCase):
    def test_staged_copy_is_byte_identical_and_detached(self):
        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp) / "source_harness.exe"
            payload = b"MZ-fake-binary" + bytes(range(256)) * 8
            source.write_bytes(payload)
            staged = stage_exe(source)
            self.assertNotEqual(staged, source)
            self.assertNotEqual(staged.parent, source.parent)
            self.assertEqual(staged.name, source.name)
            self.assertEqual(staged.read_bytes(), payload)
            self.assertEqual(
                hashlib.sha256(staged.read_bytes()).hexdigest(),
                hashlib.sha256(payload).hexdigest(),
            )
            # Relinking/replacing the original must not touch the staged copy.
            source.write_bytes(b"rebuilt")
            self.assertEqual(staged.read_bytes(), payload)

    def test_missing_binary_fails_before_any_copy(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(FileNotFoundError):
                stage_exe(Path(tmp) / "absent.exe")


if __name__ == "__main__":
    unittest.main()

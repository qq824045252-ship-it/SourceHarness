import ast
import sys
import tempfile
import unittest
from pathlib import Path

from eval_tool_event_tree import read_exact, write_exact

SCRIPTS = Path(__file__).resolve().parent


class ExactNewlineIoTests(unittest.TestCase):
    """The corpus compares files byte-for-byte, so newlines must survive verbatim."""

    def test_read_and_write_preserve_crlf_and_trailing_newline(self):
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "f.txt"
            write_exact(path, "a\r\nb\n")
            self.assertEqual(path.read_bytes(), b"a\r\nb\n")
            self.assertEqual(read_exact(path), "a\r\nb\n")

    def test_a_dropped_trailing_newline_is_visible(self):
        # The failure this guard exists for: `path.read_text()` would translate
        # CRLF to LF and make a genuine mismatch look like a pass.
        with tempfile.TemporaryDirectory() as directory:
            path = Path(directory) / "f.txt"
            path.write_bytes(b"a\r\nb")
            self.assertEqual(read_exact(path), "a\r\nb")
            self.assertNotEqual(read_exact(path), "a\nb")

    def test_helpers_do_not_use_keywords_newer_than_the_pinned_python(self):
        """CI pins 3.12; `Path.read_text(newline=...)` is 3.13+ and raised TypeError.

        Asserted structurally instead of by running on 3.12, because the local
        interpreter may be newer -- exactly the drift that let this reach CI.
        """
        offenders = []
        for path in sorted(SCRIPTS.glob("*.py")):
            tree = ast.parse(path.read_text(encoding="utf-8"), filename=str(path))
            for node in ast.walk(tree):
                if not isinstance(node, ast.Call) or not isinstance(node.func, ast.Attribute):
                    continue
                if node.func.attr not in {"read_text", "write_text"}:
                    continue
                if any(kw.arg == "newline" for kw in node.keywords):
                    offenders.append(f"{path.name}:{node.lineno} {node.func.attr}(newline=)")
        self.assertEqual(offenders, [], "use read_exact/write_exact instead: " + ", ".join(offenders))

    def test_every_script_parses_as_the_pinned_python(self):
        """Syntax from a newer grammar would fail at import on CI's 3.12."""
        version = tuple(int(part) for part in "3.12".split("."))
        offenders = []
        for path in sorted(SCRIPTS.glob("*.py")):
            try:
                ast.parse(path.read_text(encoding="utf-8"), filename=str(path), feature_version=version)
            except SyntaxError as err:
                offenders.append(f"{path.name}:{err.lineno} {err.msg}")
        self.assertEqual(offenders, [])


if __name__ == "__main__":
    unittest.main()

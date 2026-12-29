import os
import sys
import tempfile
import unittest
from pathlib import Path
import subprocess

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from check_repo_invariants import check_repo, check_tracked_artifacts


class RepoInvariantsTests(unittest.TestCase):
    def _make_tree(self, files: dict[str, str]) -> Path:
        td = tempfile.TemporaryDirectory()
        self.addCleanup(td.cleanup)
        root = Path(td.name)
        for rel, body in files.items():
            target = root / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_text(body, encoding="utf-8")
        return root

    def test_clean_tree_passes_including_comments_and_tests(self):
        root = self._make_tree(
            {
                "Cargo.toml": '[package]\nname = "demo"\n',
                "src/session/compact.rs": (
                    "// Comment mentioning bwrap, deny_unknown_fields, TcpListener is allowed.\n"
                    "pub fn ok() {}\n"
                    "#[cfg(test)]\n"
                    "mod tests {\n"
                    "    fn test_only() { let _ = \"TcpListener bwrap history_mode\"; }\n"
                    "}\n"
                ),
                "src/session/validation.rs": (
                    "#[serde(deny_unknown_fields)]\n"
                    "pub struct Validation {}\n"
                ),
            }
        )
        self.assertEqual(check_repo(root), [])

    def test_catches_sandbox_dual_arch_deny_unknown_and_daemon_violations(self):
        root = self._make_tree(
            {
                "Cargo.toml": '[workspace]\nmembers = ["daemon"]\n[dependencies]\nrlimit = "0.10"\n',
                "src/session/compact.rs": (
                    "#[serde(deny_unknown_fields)]\n"
                    "struct BadArgs { history_mode: bool }\n"
                ),
                "src/session/runner.rs": "fn run() { let _ = \"bwrap\"; }\n",
                "tui/src/main.rs": "use std::net::TcpListener;\n",
            }
        )
        violations = check_repo(root)
        tags = {v.split("]", 1)[0] for v in violations}
        self.assertIn("[no-os-sandbox", tags)
        self.assertIn("[single-arch", tags)
        self.assertIn("[permissive-input", tags)
        self.assertIn("[no-daemon", tags)

    def test_tracked_artifacts_reject_large_files_and_new_report_traces(self):
        td = tempfile.TemporaryDirectory()
        self.addCleanup(td.cleanup)
        root = Path(td.name)
        subprocess.run(["git", "-C", str(root), "init", "-q"], check=True)
        trace = root / "reports" / "live-new" / "results.jsonl"
        trace.parent.mkdir(parents=True)
        trace.write_text("{}\n", encoding="utf-8")
        subprocess.run(["git", "-C", str(root), "add", "."], check=True)

        tags = {v.split("]", 1)[0] for v in check_tracked_artifacts(root)}
        self.assertNotIn("[repo-size", tags)
        self.assertIn("[raw-trace", tags)


if __name__ == "__main__":
    unittest.main()

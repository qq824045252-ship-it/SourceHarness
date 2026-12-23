import unittest

from export_tool_calls import apply_row_summary, iso


class SinceSummaryTests(unittest.TestCase):
    def test_recomputes_tools_and_window_after_filtering(self):
        rows = [
            {"tool": "exec", "ms": 1_700_000_000_000, "run": 1, "status": "ok"},
            {"tool": "read", "ms": 1_700_000_060_000, "run": 1, "status": "error", "code": "INVALID_ARGUMENT"},
        ]
        summary = {}
        apply_row_summary(summary, rows)
        self.assertEqual(summary["tools"], {"exec": 1, "read": 1})
        self.assertEqual(summary["first_utc"], iso(rows[0]["ms"]))
        self.assertEqual(summary["last_utc"], iso(rows[-1]["ms"]))

        filtered = rows[1:]
        apply_row_summary(summary, filtered)
        self.assertEqual(summary["calls"], 1)
        self.assertEqual(summary["tools"], {"read": 1})
        self.assertEqual(summary["first_utc"], iso(filtered[0]["ms"]))
        self.assertEqual(summary["last_utc"], iso(filtered[-1]["ms"]))
        self.assertEqual(summary["edit_arg"], 1)
        self.assertEqual(summary["runs"], 1)
        self.assertEqual(summary["clean_runs"], 0)

        apply_row_summary(summary, [])
        self.assertEqual(summary["calls"], 0)
        self.assertEqual(summary["tools"], {})
        self.assertEqual(summary["first_utc"], "")
        self.assertEqual(summary["last_utc"], "")


if __name__ == "__main__":
    unittest.main()

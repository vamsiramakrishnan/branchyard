"""Local feedback must never turn broken analysis into evidence of progress."""

import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tools"))
import analysis_feedback

A, B, C = (char * 64 for char in "abc")


def report(*keys):
    return {
        "version": 1,
        "project": "branchyard",
        "revision": "c" * 40,
        "checks": [{"name": "contract", "count": len(keys), "status": "findings" if keys else "pass"}],
        "findings": [
            {
                "check": "contract",
                "fingerprint": key,
                "rule": "WIRE001" if key != C else "WIRE002",
                "path": "src/wire.rs",
                "line": line,
                "column": 1,
                "message": "private context",
                "guidance": "return an error",
                "evidence": "static",
            }
            for line, key in enumerate(keys, 1)
        ],
    }


class AnalysisFeedback(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        root = Path(folder.name)
        self.before, self.after, self.directory = root / "before", root / "after", root / "votes"
        self.before.write_text(json.dumps(report(A, A, C)))
        self.after.write_text(json.dumps(report(B, A, B)))

    def run_cli(self, *args, error=False):
        output = io.StringIO()
        with contextlib.redirect_stdout(output), contextlib.redirect_stderr(output):
            if error:
                with self.assertRaises(SystemExit) as raised:
                    analysis_feedback.main([str(self.before), str(self.after), *args])
                self.assertEqual(2, raised.exception.code)
                self.assertNotIn("Traceback", output.getvalue())
                return None
            analysis_feedback.main([str(self.before), str(self.after), *args])
        self.assertNotIn("private context", output.getvalue())
        return json.loads(output.getvalue())["rules"]

    def test_duplicates_are_counted_and_line_motion_is_ignored(self):
        rules = self.run_cli()
        self.assertEqual((2, 1, 1), tuple(rules["WIRE001"][k] for k in ("new", "persistent", "cleared")))
        self.assertEqual(rules["WIRE002"]["cleared"], 1)
        self.assertIsNone(rules["WIRE001"]["observed_useful_fraction"])
        self.after.write_text(json.dumps(report()))
        self.assertEqual(2, self.run_cli()["WIRE001"]["cleared"])
        self.before.write_text(json.dumps(report()))
        self.assertEqual({}, self.run_cli())

    def test_one_vote_per_fingerprint_does_not_suppress_findings(self):
        args = ["--votes", str(self.directory)]
        self.run_cli(*args, "--vote", A, "useful", "caught-bug")
        self.run_cli(*args, "--vote", B, "not-useful", "unclear")
        self.run_cli(*args, "--vote", A, "not-useful", "false-positive", error=True)
        row = self.run_cli(*args)["WIRE001"]
        self.assertEqual(0.5, row["observed_useful_fraction"])
        self.assertEqual((1, 1, 2), (row["useful"], row["not_useful"], row["new"]))
        self.assertEqual({"caught-bug": 1, "unclear": 1}, row["reasons"])
        stored = self.directory / "branchyard" / f"{A}.json"
        self.assertEqual(["useful", "caught-bug"], json.loads(stored.read_text()))
        stored.write_text('["useful", "false-positive"]')
        self.run_cli(*args, error=True)

    def test_unknown_or_invalid_votes_leave_no_file(self):
        self.run_cli("--vote", A, "useful", "actionable", error=True)
        for key, reason in [("0" * 64, "actionable"), (A, "arbitrary text"), (A, "unclear")]:
            self.run_cli("--votes", str(self.directory), "--vote", key, "useful", reason, error=True)
        self.assertFalse(self.directory.exists())

    def test_rejects_mismatched_incomplete_or_ambiguous_reports(self):
        check = report(A)["checks"][0]
        case = report(A)["findings"][0]
        for invalid in [
            {"version": True},
            {"project": "aiplex"},
            {"revision": None},
            {"checks": []},
            {"checks": [check, check]},
            {"checks": [dict(check, count=2)]},
            {"checks": [dict(check, status="error")]},
            {"findings": [dict(case, rule="WIRE002")]},
            {"findings": [dict(case, fingerprint="../file")]},
            {"findings": [dict(case, line=0)]},
            {"findings": [None]},
            dict(report(), checks=[{"name": "other", "count": 0, "status": "pass"}]),
        ]:
            with self.subTest(invalid=invalid):
                self.after.write_text(json.dumps(report(A) | invalid))
                self.run_cli(error=True)

    def test_rejects_invalid_json(self):
        for raw in ["", '{"count":NaN}', '{"version":1,"version":1}']:
            self.before.write_text(raw)
            self.run_cli(error=True)


if __name__ == "__main__":
    unittest.main()

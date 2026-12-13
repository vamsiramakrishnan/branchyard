#!/usr/bin/env python3
"""Verify that the console qualification runner cannot report missing browser coverage as a pass."""

import contextlib
import io
import os
import signal
import subprocess
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))
import qualify_console as q  # noqa: E402

PASS = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 1.0s\n"


class ConsoleQualification(unittest.TestCase):
    def test_each_target_must_have_executed(self):
        q.require_executed(PASS * 2, 2)
        for output in (
            PASS,
            PASS + PASS.replace("1 passed", "0 passed"),
            PASS + PASS.replace("0 ignored", "1 ignored"),
            "skipped: no Playwright module\n" + PASS * 2,
            "test page ... skipped: cannot run node\n" + PASS * 2,
        ):
            with self.subTest(output=output), self.assertRaises(RuntimeError):
                q.require_executed(output, 2)

    def test_no_ambient_branchyard_credentials_or_prebuilt_overrides(self):
        with patch.dict(
            os.environ,
            {"AIPLEX_TOKEN": "fixture", "BRANCHYARD_TOKEN": "fixture", "BY_TEST_PREBUILT_BIN_DIR": "elsewhere"},
            clear=True,
        ):
            with self.assertRaisesRegex(RuntimeError, "BY_TEST_PLAYWRIGHT"):
                q.environment()
            os.environ["BY_TEST_PLAYWRIGHT"] = str(ROOT)
            self.assertEqual(
                q.environment(),
                {"BY_TEST_PLAYWRIGHT": str(ROOT), "BY_TEST_PREBUILT_BINS": "1", "CARGO_NET_OFFLINE": "true"},
            )

    def test_nonzero_exit_and_silent_skip_are_failures(self):
        for code in ("raise SystemExit(3)", "print('skipped: missing browser')"):
            with self.subTest(code=code), contextlib.redirect_stdout(io.StringIO()), self.assertRaises(RuntimeError):
                q.run(dict(os.environ), sys.executable, "-c", code, targets=1)

    def test_timeout_cleans_up_the_stage_process_group(self):
        with (
            patch.object(subprocess, "Popen") as popen,
            patch.object(os, "killpg", create=True) as kill,
            contextlib.redirect_stdout(io.StringIO()),
        ):
            proc = popen.return_value.__enter__.return_value
            proc.communicate.side_effect = [subprocess.TimeoutExpired("cargo", 1800), ("logs", None)]
            with self.assertRaises(subprocess.TimeoutExpired):
                q.run({}, "cargo", "test")
            self.assertTrue(popen.call_args.kwargs["start_new_session"])
            kill.assert_called_once_with(proc.pid, signal.SIGKILL)

    def test_one_failed_group_does_not_hide_the_other_group(self):
        with (
            patch.object(sys, "argv", ["qualify_console.py"]),
            patch.object(q, "environment", return_value={}),
            patch.object(q, "run", side_effect=[None, None, None, RuntimeError("failed"), None]) as run,
            self.assertRaisesRegex(RuntimeError, "companion"),
        ):
            q.main()
        self.assertIn("console_trajectory_browser", run.call_args.args)

    def test_every_browser_target_runs_offline(self):
        with (
            patch.object(sys, "argv", ["qualify_console.py"]),
            patch.object(q, "environment", return_value={}),
            patch.object(q, "run") as run,
            contextlib.redirect_stdout(io.StringIO()),
        ):
            q.main()
        suites = {path.stem for path in q.TESTS.glob("console_*_browser.rs")}
        self.assertIn("console_guided_browser", suites)
        self.assertIn("console_workspace_browser", suites)
        runs = [call for call in run.call_args_list if call.args[1] == "cargo"]
        self.assertTrue(all("--locked" in call.args and "--offline" in call.args for call in runs))
        self.assertIn("companion_browser::", runs[-2].args)
        self.assertTrue(suites.issubset(runs[-1].args[1:]))
        self.assertEqual(runs[-1].kwargs["targets"], len(suites))


if __name__ == "__main__":
    unittest.main()

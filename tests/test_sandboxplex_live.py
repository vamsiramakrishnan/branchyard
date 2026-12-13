"""Offline checks for the live qualification gate and the evidence it accepts."""

import contextlib
import io
import json
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tools"))
import qualify_sandboxplex as q
from qualify_aiplex import Secret
from sandboxplex_live import control as c
from sandboxplex_live import runner as r

IMAGE = "local/guest@sha256:" + "3" * 64
RID = "e" * 64
ACTIVE = {
    "id": "sbx-" + "a" * 64,
    "generation": 2,
    "attempt_id": "attempt",
    "runtime_id": RID,
    "actor": "operator",
    "activated_at": "1970-01-01T00:00:03Z",
    "reserved_at": "1970-01-01T00:00:01Z",
    "expires_at": "1970-01-01T00:00:46Z",
    "provider": "container",
    "image_digest": IMAGE.split("@")[1],
    "egress_digest": c.EGRESS,
    "cpu_millis": 1000,
    "memory_mib": 1024,
    "state": "active",
    "lifetime_seconds": 45,
}


class Proof(unittest.TestCase):
    def test_only_the_requested_active_allocation_counts(self):
        c.verify_active(ACTIVE, IMAGE, 45)
        for key, value in [
            ("id", "missing"),
            ("runtime_id", "name"),
            ("generation", 0),
            ("attempt_id", ""),
            ("state", "reserved"),
            ("egress_digest", "bridge"),
            ("image_digest", "wrong"),
            ("memory_mib", 1025),
            ("cpu_millis", 2000),
            ("expires_at", "1970-01-01T00:00:50Z"),
            ("receipt", {"outcome": "unknown"}),
        ]:
            with self.subTest(key=key), self.assertRaises(RuntimeError):
                c.verify_active({**ACTIVE, key: value}, IMAGE, 45)

    def test_only_the_original_generation_and_matching_receipt_count(self):
        receipt = {"id": ACTIVE["id"], "runtime_id": RID, "outcome": "destroyed"}
        final = dict(ACTIVE, receipt=receipt, state="settled", settled_at="1970-01-01T00:00:07Z")
        c.verify_release(ACTIVE, final, ACTIVE)
        for changed in [
            {"state": "active"},
            {"generation": 1},
            {"attempt_id": "different"},
            {"runtime_id": "other"},
            {"receipt": dict(receipt, outcome="unknown")},
            {"receipt": dict(receipt, runtime_id="other")},
            {"settled_at": ACTIVE["reserved_at"]},
        ]:
            with self.subTest(change=changed), self.assertRaises(RuntimeError):
                c.verify_release(ACTIVE, {**final, **changed}, ACTIVE)
        with self.assertRaises(RuntimeError):
            c.verify_release(ACTIVE, final, dict(ACTIVE, generation=3))

    def test_deadline_requires_a_clean_exit_at_the_actual_deadline(self):
        state = {
            "Status": "exited",
            "Running": False,
            "ExitCode": 0,
            "OOMKilled": False,
            "FinishedAt": "1970-01-01T00:00:45.123456789Z",
        }
        self.assertAlmostEqual(r.check_deadline(state, 46), -0.876544)
        for changed in [
            {"ExitCode": 137},
            {"OOMKilled": True},
            {"Running": True},
            {"Status": "dead"},
            {"FinishedAt": "1970-01-01T00:00:41Z"},
            {"FinishedAt": "1970-01-01T00:00:50Z"},
        ]:
            with self.subTest(change=changed), self.assertRaises(RuntimeError):
                r.check_deadline({**state, **changed}, 46)

    def test_events_distinguish_create_from_start_and_reject_a_transient_extra_launch(self):
        turn = {"lease": ACTIVE, "settled_at": "1970-01-01T00:00:08Z"}
        rows = [f"create {RID} 2000000000", f"start {RID} 4000000000", f"destroy {RID} 7000000000"]
        r.verify_events(rows, [turn])
        for bad in [
            rows[1:],
            rows[:-1],
            rows[::-1],
            [rows[0], *rows],
            [*rows, f"create {'d' * 64} 9000000000"],
            [*rows, f"oom {RID} 6000000000"],
            [rows[0], f"start {RID} 2500000000", rows[2]],
            [f"create {RID} 100000000", *rows[1:]],
            [f"create {RID} 3500000000", *rows[1:]],
            [*rows[:2], f"destroy {RID} 9000000000"],
        ]:
            with self.subTest(bad=bad), self.assertRaises(RuntimeError):
                r.verify_events(bad, [turn])

    def test_recovery_requires_the_specific_failed_service(self):
        with TemporaryDirectory() as tmp:
            stack = c.Stack(Path(tmp), Path("api"), Path("by"), IMAGE)
            self.assertNotIn("AIPLEX_TOKEN", stack.env)
            self.assertNotEqual(stack.env["HOME"], stack.admin["HOME"])
            east, west = stack.repos
            self.assertNotEqual(
                stack.scheduler(east)["BRANCHYARD_REGISTRY"], stack.scheduler(west)["BRANCHYARD_REGISTRY"]
            )
            row = {"kind": "sandbox", "id": "s", "outcome": "failed", "detail": c.TOKEN_FILE}
            with patch.object(stack, "gc", return_value=[row]) as gc:
                self.assertEqual(stack.interrupt_settlement(east), "s")
                gc.return_value = [dict(row, detail="daemon unavailable")]
                with self.assertRaises(RuntimeError):
                    stack.interrupt_settlement(east)
                gc.return_value = [dict(row, outcome="reclaimed")]
                with self.assertRaises(RuntimeError):
                    stack.recover(east, "another")
                stack.recover(east, "s")


class Gate(unittest.TestCase):
    def test_live_and_fixture_modes_never_mix(self):
        for flags in [
            ["--live-disposable"],
            ["--check-live", "--live-disposable"],
            ["--image", IMAGE],
            *[
                ["--live-disposable", "--out", "out", *extra]
                for extra in (["--extended"], ["--native-test", "file"], ["--agent", "file"])
            ],
        ]:
            with (
                self.subTest(flags=flags),
                patch.object(sys, "argv", ["q", "--aiplex", "api", *flags]),
                contextlib.redirect_stderr(io.StringIO()),
                patch.object(q, "qualify") as fixture,
                patch.object(r, "qualify") as live,
                self.assertRaises(SystemExit),
            ):
                q.main()
            fixture.assert_not_called()
            live.assert_not_called()

    def test_missing_dependencies_record_failure_and_no_fallback_or_overwrite(self):
        with (
            TemporaryDirectory() as tmp,
            contextlib.redirect_stderr(io.StringIO()),
            patch.object(c.Stack, "start") as start,
        ):
            path = Path(tmp)
            out = path / "out"
            self.assertEqual(r.qualify(path, path, "tag", out, execute=True), 2)
            record = json.loads(out.read_text())
            self.assertEqual(record["status"], "failed")
            self.assertFalse(record["live"])
            self.assertIn("executable --by", record["missing"])
            self.assertIn("--image", record["failure"])
            with self.assertRaises(FileExistsError):
                r.qualify(path, path, "tag", out, execute=True)
            start.assert_not_called()

    def test_interrupts_trigger_cleanup_and_runtime_failures_are_scrubbed(self):
        with TemporaryDirectory() as tmp, contextlib.redirect_stderr(io.StringIO()):
            root = Path(tmp)
            binary = root / "bin"
            binary.write_bytes(b"binary")
            secret = "private-sentinel"

            def start(stack):
                stack.token = Secret(secret)
                raise RuntimeError(f"denied {secret}")

            with (
                patch.object(r, "prerequisites", return_value=[]),
                patch.object(r.shutil, "which", return_value=str(binary)),
                patch.object(r.Docker, "preflight", return_value={}),
                patch.object(r, "empty"),
                patch.object(r, "inventory", return_value=set()),
                patch.object(c.Stack, "command", return_value="version"),
                patch.object(c.Stack, "start", new=start),
                patch.object(c.Stack, "close", return_value=[]) as close,
            ):
                out = root / "record"
                self.assertEqual(r.qualify(binary, binary, IMAGE, out, execute=True), 1)
                close.assert_called_once()
                self.assertNotIn(secret, out.read_text())
                self.assertFalse(json.loads(out.read_text())["live"])
                check = root / "ready"
                self.assertEqual(r.qualify(binary, binary, IMAGE, check, execute=False), 0)
                self.assertEqual(json.loads(check.read_text())["status"], "ready")
                self.assertFalse(json.loads(check.read_text())["live"])
                close.assert_called_once()
            stack = Mock(root=root)
            stack.start.side_effect = KeyboardInterrupt
            docker = Mock()
            docker.run.return_value = ""
            with self.assertRaises(KeyboardInterrupt):
                r.exercise(stack, docker, {"turns": []})
            stack.close.assert_called_once()

    def test_early_failure_still_records_anonymous_volume_drift(self):
        stack = Mock(root=Path("unused"))
        stack.start.side_effect = RuntimeError("probe failed")
        stack.close.return_value = []
        record = {"turns": []}
        with (
            patch.object(r, "inventory", side_effect=[set(), {"volume"}]),
            patch.object(r, "empty"),
            self.assertRaisesRegex(RuntimeError, "probe failed"),
        ):
            r.exercise(stack, Mock(), record)
        self.assertFalse(record["volume_inventory_restored"])
        self.assertIn("1 extra", record["cleanup_errors"][0])


if __name__ == "__main__":
    unittest.main()

"""Offline guest protocol and evidence checks. No traffic, CPU load or memory pressure."""

import errno
import hashlib
import io
import json
import socket
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tools"))
from sandboxplex_live import guest

NONCE = "a" * 32
TOKEN = b"qualification.test-only.bearer"
DIGEST = f"{len(TOKEN)}:{hashlib.sha256(TOKEN).hexdigest()}"
CHALLENGE = f"<branchyard-instructions>fixture</branchyard-instructions>\nSANDBOXPLEX {NONCE} {DIGEST} /run/fixture"


def report():
    return {
        "nonce": NONCE,
        "status": "ready",
        "uid": 1000,
        "gid": 1000,
        "kernel": "4.19.0-gvisor",
        "docker_socket": False,
        "credential_leaked": False,
        "processes_checked": 3,
        "interfaces": ["lo"],
        "ipv4": "ENETUNREACH",
        "ipv6": "EAFNOSUPPORT",
        "metadata": "EHOSTUNREACH",
    }


class GuestTests(unittest.TestCase):
    def test_accepts_only_complete_clean_evidence_bound_to_this_launch(self):
        guest.validate_report(report(), NONCE)
        bad = {
            "nonce": "b" * 32,
            "status": "memory-survived",
            "uid": 0,
            "gid": 0,
            "processes_checked": 0,
            "kernel": "",
            "docker_socket": True,
            "credential_leaked": True,
            "ipv4": "unknown",
            "ipv6": "routable",
            "metadata": "routable",
            "interfaces": ["lo", "eth0"],
            "unrelated": "unexpected",
        }
        for key, value in bad.items():
            with self.subTest(key=key), self.assertRaises(RuntimeError):
                guest.validate_report({**report(), key: value}, NONCE)
            if key in report():
                partial = report()
                del partial[key]
                with self.subTest(missing=key), self.assertRaises(RuntimeError):
                    guest.validate_report(partial, NONCE)

    def test_scans_guest_processes_copies_and_token_path(self):
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            proc, staged, token = root / "proc", root / "workspace", root / "token"
            pid = proc / "1"
            pid.mkdir(parents=True)
            staged.mkdir()
            (pid / "cmdline").write_text("agent")
            env = pid / "environ"
            with patch.object(guest, "PROC", proc), patch.object(guest, "STAGED", (staged,)):
                for leak in (b"BRANCHYARD_SANDBOXPLEX_TOKEN_FILE=/run/fixture", b"OTHER=" + TOKEN, b"AIPLEX_TOKEN=x"):
                    env.write_bytes(leak)
                    self.assertEqual(guest.credentials(DIGEST, token), (True, 1))
                env.write_bytes(b"OK=1")
                self.assertEqual(guest.credentials(DIGEST, token), (False, 1))
                copied = staged / "settings"
                copied.write_bytes(b'{"secret":"' + TOKEN + b'"}')
                self.assertEqual(guest.credentials(DIGEST, token), (True, 1))
                copied.write_bytes(bytes((1 << 20) - 8) + b"prefix" + TOKEN + b"suffix")
                self.assertEqual(guest.credentials(DIGEST, token), (True, 1))
                with patch.object(guest, "SCAN_LIMIT", 1024), self.assertRaisesRegex(RuntimeError, "incomplete"):
                    guest.credentials(DIGEST, token)
                copied.unlink()
                token.touch()
                self.assertEqual(guest.credentials(DIGEST, token), (True, 1))

    def test_signed_token_fragment_is_detected_inside_other_text(self):
        tail = b"signature-" * 5
        digest = f"{DIGEST},{len(tail)}:{hashlib.sha256(tail).hexdigest()}"
        self.assertTrue(guest.contains(b"abc" + tail + b"def", digest))
        self.assertFalse(guest.contains(tail[:-1], digest))

    def test_route_uses_only_numeric_udp_route_lookups_and_fails_on_success(self):
        with (
            patch.object(guest, "credentials", return_value=(False, 3)) as scan,
            patch.object(socket, "if_nameindex", return_value=[(1, "lo")]),
            patch.object(socket, "socket") as create,
        ):
            probe = create.return_value.__enter__.return_value
            probe.connect.side_effect = [OSError(errno.ENETUNREACH, ""), OSError(errno.EAFNOSUPPORT, ""), None]
            observed = guest.observe(CHALLENGE, TOKEN)
            scan.assert_called_once_with(DIGEST, Path("/run/fixture"))
            self.assertEqual(observed["nonce"], NONCE)
            self.assertIs(observed["credential_leaked"], True)
            self.assertEqual(observed["ipv4"], "ENETUNREACH")
            self.assertEqual(observed["ipv6"], "EAFNOSUPPORT")
            self.assertEqual(observed["metadata"], "routable")
            self.assertEqual([c.args[1] for c in create.call_args_list], [socket.SOCK_DGRAM] * 3)
            probe.send.assert_not_called()
            probe.sendto.assert_not_called()
            with self.assertRaises(RuntimeError):
                guest.observe("anything else", b"")

    def test_prompt_is_the_only_acp_message_that_runs_a_probe(self):
        messages = [
            {"id": 1, "method": "initialize"},
            {"id": 2, "method": "session/new", "params": {"mcpServers": [{"value": TOKEN.decode()}]}},
            {"method": "session/cancel"},
            {"id": 3, "method": "session/prompt", "params": {"prompt": [{"text": CHALLENGE}]}},
            {"id": 4, "method": "unknown"},
        ]
        stdin = io.StringIO("\n".join(map(json.dumps, messages)))
        with (
            patch.object(sys, "stdin", stdin),
            patch.object(sys, "stdout", io.StringIO()) as output,
            patch.object(guest, "workload") as workload,
        ):
            guest.serve()
        workload.assert_called_once()
        self.assertEqual(workload.call_args.args[0], CHALLENGE)
        self.assertIn(TOKEN, workload.call_args.args[1])
        init, session, update, end, rejected = map(json.loads, output.getvalue().splitlines())
        self.assertEqual(init["result"]["protocolVersion"], 1)
        self.assertEqual(session["result"]["modes"]["currentModeId"], "default")
        self.assertEqual(update["method"], "session/update")
        self.assertEqual(end["result"]["stopReason"], "end_turn")
        self.assertEqual(rejected["error"]["code"], -32601)
        self.assertNotIn(DIGEST, output.getvalue())
        self.assertNotIn(TOKEN.decode(), output.getvalue())

    @unittest.skipUnless(sys.platform == "linux", "Linux guest control FIFO")
    def test_pressure_waits_for_host_control_and_surviving_memory_fails(self):
        with TemporaryDirectory() as tmp:
            path = Path(tmp) / "report.json"
            publish = guest.publish

            def command_on_status(observation):
                publish(observation)
                status = json.loads(path.read_text())["status"]
                if status == "ready":
                    guest.control(action)
                elif status == "cpu":
                    guest.control("finish")

            with (
                patch.object(guest, "REPORT", path),
                patch.object(guest, "publish", side_effect=command_on_status),
                patch.object(guest, "observe", side_effect=lambda *_: report()),
                patch.object(guest.subprocess, "Popen") as launch,
                patch.object(guest, "PRESSURE_CHUNKS", 0),
            ):
                action = "finish"
                guest.workload(CHALLENGE, b"")
                launch.assert_not_called()
                action = "cpu"
                guest.workload(CHALLENGE, b"")
                self.assertEqual(launch.call_count, 3)
                self.assertEqual(launch.return_value.wait.call_count, 3)
                action = "memory"
                with self.assertRaisesRegex(RuntimeError, "ceiling"):
                    guest.workload(CHALLENGE, b"")
                self.assertEqual(json.loads(path.read_text())["status"], "memory-survived")
                self.assertFalse(path.with_suffix(".fifo").exists())
                with self.assertRaises(RuntimeError):
                    guest.control("invalid")


if __name__ == "__main__":
    unittest.main()

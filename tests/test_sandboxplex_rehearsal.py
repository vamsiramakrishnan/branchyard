"""Optional cross-binary fault rehearsal. The fixture cannot produce live evidence."""

import json
import os
import sys
import time
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))

from qualify_aiplex import sha256_file, wait_until  # noqa: E402
from sandboxplex_live import guest  # noqa: E402
from sandboxplex_live.control import Stack, instant  # noqa: E402


@unittest.skipUnless(os.getenv("SANDBOXPLEX_REHEARSE") == "1", "requires local by and aiplex binaries")
class Rehearsal(unittest.TestCase):
    def test_real_schedulers_and_issuer_with_simulated_docker(self):
        with TemporaryDirectory(prefix="rehearse-") as tmp:
            root = Path(tmp).resolve()
            binary = root / "bin"
            binary.mkdir()
            (binary / "instances").mkdir()
            (binary / "docker").symlink_to(ROOT / "crates/branchyard/tests/fixtures/native-docker")
            image = "example.test/offline@sha256:" + "a" * 64
            stack = Stack(
                root,
                Path(os.environ["AIPLEX_BIN"]).resolve(),
                Path(os.environ["BY_BIN"]).resolve(),
                image,
                f"{binary}:{os.defpath}",
            )
            # Keep the same ACP protocol and FIFO. The harness runs on the host, so never
            # scan /proc or generate load. Only finish is sent to this fixture.
            agent = binary / "agent"
            report = binary / "report.json"
            agent.write_text(f"""#!/usr/bin/python3
import sys
from pathlib import Path
sys.path.insert(0, {str(ROOT / "tools")!r})
from sandboxplex_live import guest
guest.REPORT = Path({str(report)!r})
guest.observe = lambda prompt, inbound: {{"nonce":guest.PROMPT.search(prompt)[1]}}
workload = guest.workload
def controlled(prompt, inbound):
    workload(prompt, inbound)
    if guest.REPORT.with_suffix(".fail").exists():
        raise SystemExit(42)
guest.workload = controlled
guest.serve()
""")
            agent.chmod(0o700)

            def ready(job):
                active = stack.active(job)
                self.assertTrue(wait_until(lambda: report.exists() or job.process.poll() is not None, 60))
                if not report.exists():
                    job.finish()
                    self.fail("No ACP prompt")
                self.assertEqual(json.loads(report.read_text())["nonce"], job.nonce)
                return active

            with patch.object(guest, "AGENT", str(agent)), patch.object(guest, "REPORT", report):
                try:
                    stack.start()
                    profiles = stack.boundaries()
                    self.assertEqual(len(profiles), 4)
                    east, west = stack.repos
                    stack.launch(east, "no-policy").finish(refusal="policy denied (HTTP 403)")
                    stack.policy()
                    job = stack.race()
                    grant = ready(job)
                    guest.control("finish")
                    job.finish()
                    winner = stack.released(job, grant)
                    report.unlink()

                    # Exercise the failed ACP path independently of host OOM evidence.
                    fault = report.with_suffix(".fail")
                    fault.touch()
                    job = stack.launch(west, "failed-turn")
                    failed = ready(job)
                    guest.control("finish")
                    job.finish(failed=True)
                    failed_turn = stack.released(job, failed)
                    fault.unlink()
                    report.unlink()

                    job = stack.launch(east, "interrupt", lifetime=25)
                    held = ready(job)
                    job.interrupt()
                    stack.refused("blocked", held)
                    expires = instant(held["expires_at"])
                    self.assertLess(time.time(), expires)
                    self.assertTrue(wait_until(lambda: time.time() >= expires, 26))
                    stack.refused("expired", held)
                    service_id = stack.interrupt_settlement(east)
                    stack.refused("unsettled", held)
                    stack.recover(east, service_id)
                    recovered = stack.released(job, held)
                    if report.with_suffix(".fifo").exists():
                        guest.control("finish")
                    self.assertTrue(wait_until(lambda: not report.with_suffix(".fifo").exists(), 10))
                    report.unlink()
                    job = stack.launch(west, "readmit")
                    fresh = ready(job)
                    self.assertNotEqual(fresh["id"], held["id"])
                    guest.control("finish")
                    job.finish()
                    readmitted = stack.released(job, fresh)
                finally:
                    try:
                        if report.with_suffix(".fifo").exists():
                            guest.control("finish")
                    finally:
                        self.assertEqual(stack.close(), [])
            print(
                json.dumps(
                    {
                        "profile": "control-rehearsal",
                        "live": False,
                        "simulated": ["docker", "guest-observations"],
                        "binary_sha256": {"aiplex": sha256_file(stack.api), "by": sha256_file(stack.by)},
                        "denied_profiles": profiles,
                        "missing_policy": 403,
                        "race": {"winner": winner, "contender": 429},
                        "failed_acp_turn": failed_turn,
                        "interrupted": {
                            "id": held["id"],
                            "generation": held["generation"],
                            "expires_at": held["expires_at"],
                            "before_expiry": 429,
                            "after_expiry": 429,
                            "after_failed_settlement": 429,
                            "recovered_service_id": service_id,
                            **recovered,
                        },
                        "readmitted": readmitted,
                        "outstanding": 0,
                    },
                    indent=2,
                )
            )


if __name__ == "__main__":
    unittest.main()

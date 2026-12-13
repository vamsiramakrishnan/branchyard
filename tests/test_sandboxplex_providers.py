"""Hermetic checks of the standalone opt-in provider runner."""

import contextlib
import io
import json
import os
import subprocess
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tools"))
from sandboxplex_live import providers as p


class ProviderRunner(unittest.TestCase):
    def setUp(self):
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.binary, self.key = self.root / "test", self.root / "bridge"
        self.binary.write_bytes(b"prebuilt")
        self.binary.chmod(0o700)
        self.key.write_text("PRIVATE-SENTINEL")
        self.key.chmod(0o600)
        self.out = self.root / "evidence.json"
        self.image = "lab/bridge@sha256:" + "b" * 64
        self.enterContext(
            patch.dict(
                os.environ,
                {
                    "BY_SUBSTRATE_ATESPACE": "lab",
                    "BY_SUBSTRATE_TEMPLATE": "bridge",
                    "BY_SUBSTRATE_IMAGE": self.image,
                    "BY_SUBSTRATE_ENDPOINT": "http://127.0.0.1:8001",
                    "BY_SUBSTRATE_ROUTER": "http://127.0.0.1:8002",
                    "BY_SUBSTRATE_KEY": str(self.key),
                    "AIPLEX_TOKEN": "forbidden",
                    "BRANCHYARD_SANDBOXPLEX_TOKEN_FILE": "/bad",
                    "MSB_HOME": "/bad",
                },
            )
        )
        self.enterContext(patch.object(p.shutil, "which", return_value="/grpcurl"))
        self.launches = []
        self.listing = {"actors": [], "nextPageToken": ""}
        self.template = {
            "metadata": {"name": "bridge", "atespace": "lab", "uid": "u1"},
            "containers": [{"image": self.image, "env": [{"name": "BRANCHYARD_BRIDGE_KEY", "value": "public"}]}],
            "sandboxConfig": {"sandboxClass": "SANDBOX_CLASS_GVISOR"},
        }
        self.enterContext(patch.object(p.subprocess, "run", side_effect=self.run_command))

    def run_command(self, argv, *, env, **kwargs):
        for name in ("AIPLEX_TOKEN", "BRANCHYARD_SANDBOXPLEX_TOKEN_FILE"):
            self.assertNotIn(name, env)
        self.assertNotEqual(env.get("MSB_HOME"), "/bad")
        if "--list" in argv:
            output = "".join(f"{case}: test\n" for case in p.CASES[self.provider])
        elif argv[0] == "/grpcurl":
            responses = {"ateapi.Control/ListActors": self.listing, "ateapi.Control/GetActorTemplate": self.template}
            self.assertEqual(argv[-2], "127.0.0.1:8001")
            output = json.dumps(responses[argv[-1]])
        elif argv[1:3] == ("image", "load"):
            self.assertEqual(kwargs["stdin"].read(), b"tar")
            output = "loaded"
        elif argv[1:3] == ("sandbox", "list"):
            output = json.dumps(self.inventories.pop(0))
        elif argv[1:3] == ("sandbox", "remove"):
            self.assertEqual(argv[3:], ("--force", "by-msb-persist"))
            output = ""
        else:
            self.assertEqual(argv[1:3], ("--ignored", "--exact"))
            case = argv[3]
            self.launches.append(case)
            output = f"test {case} ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured"
        return subprocess.CompletedProcess(argv, 0, output, "")

    def check(self, *args, provider="substrate", code=0):
        self.provider = provider
        with contextlib.redirect_stdout(io.StringIO()):
            result = p.main([provider, "--test-binary", str(self.binary), "--out", str(self.out), *args])
        evidence = json.loads(self.out.read_text())
        self.assertEqual(result, code, evidence)
        self.assertFalse(evidence["managed"])
        self.assertNotIn("PRIVATE-SENTINEL", self.out.read_text())
        return evidence

    def test_missing_inputs_are_reported_before_launch(self):
        self.binary.unlink()
        with patch.dict(os.environ, {}, clear=True):
            report = self.check("--run-disposable", code=1)
        self.assertIn("executable --test-binary", report["missing"])
        self.assertIn("BY_SUBSTRATE_ENDPOINT", report["missing"])
        self.assertFalse(self.launches)

    def test_preflight_reads_only_and_does_not_clobber(self):
        report = self.check()
        self.assertEqual(report["status"], "ready")
        self.assertFalse(report["live"])
        with self.assertRaises(FileExistsError):
            self.check("--run-disposable")
        self.assertFalse(self.launches)

    def test_real_cluster_contract_excludes_setup(self):
        report = self.check("--run-disposable")
        self.assertTrue(report["live"])
        self.assertTrue(report["empty_after"])
        self.assertEqual(tuple(self.launches), p.CASES["substrate"])
        self.assertNotIn("create_bridge_template", self.launches)

    def test_refuse_non_local_or_paginated_or_wrong_template(self):
        with patch.dict(os.environ, BY_SUBSTRATE_ENDPOINT="http://example.org:8001"):
            self.assertIn("127.0.0.1", self.check("--run-disposable", code=1)["failure"])
        self.out.unlink()
        self.listing["nextPageToken"] = "more"
        self.assertIn("empty", self.check("--run-disposable", code=1)["failure"])
        self.out.unlink()
        self.listing["nextPageToken"] = ""
        self.template["containers"][0]["image"] = "other"
        self.assertIn("approved image", self.check("--run-disposable", code=1)["failure"])
        self.assertFalse(self.launches)

    def test_failure_and_leak_block_provider_evidence(self):
        with patch.object(p, "exercise", side_effect=lambda *_: self.listing.update(actors=[{}])):
            report = self.check("--run-disposable", code=1)
        self.assertFalse(report["live"])
        self.assertIn("empty", report["failure"])

    def test_skip_and_wrong_binary_never_qualify(self):
        with patch.object(p, "command", return_value="test result: ok. 0 passed;"):
            report = self.check("--run-disposable", code=1)
            self.assertIn("Wrong Cargo", report["failure"])
            with self.assertRaisesRegex(RuntimeError, "exactly once"):
                p.exercise("test", {}, {"provider": "substrate"})

    def test_provider_process_failures_never_copy_raw_output(self):
        with patch.object(
            p.subprocess,
            "run",
            return_value=subprocess.CompletedProcess([], 101, "PRIVATE-SENTINEL", "PRIVATE-SENTINEL"),
        ):
            self.assertIn("exited 101", self.check(code=1)["failure"])
        self.out.unlink()
        with patch.object(p.subprocess, "run", side_effect=subprocess.TimeoutExpired("PRIVATE-SENTINEL", 20)):
            self.assertIn("timed out", self.check(code=1)["failure"])

    def test_microsandbox_checks_the_patched_runtime_local_image_and_rescue_removal(self):
        self.enterContext(patch.object(p.platform, "machine", return_value="x86_64"))
        self.enterContext(patch.object(p.platform, "system", return_value="Linux"))
        self.enterContext(patch.object(p.os, "access", return_value=True))
        self.enterContext(patch.dict(os.environ, MSB_PATH=str(self.binary), MSB_LIBKRUNFW_PATH=str(self.key)))
        provenance = json.loads((p.TOOLS / "microsandbox-runtime-build.json").read_text())
        provenance.update(runtime_sha256=p.sha256_file(self.binary), firmware_sha256=p.sha256_file(self.key))
        (self.root / "runtime-provenance.json").write_text(json.dumps(provenance))
        archive = self.root / "image.tar"
        archive.write_bytes(b"tar")
        args = ["--run-disposable", "--image-tar", str(archive), "--image-sha256", p.sha256_file(archive)]
        self.inventories = [[], []]
        report = self.check(*args, provider="microsandbox")
        self.assertEqual(tuple(report["passed"]), p.CASES["microsandbox"])
        self.assertTrue(report["empty_after"])
        self.out.unlink()
        self.inventories = [[], [{"name": "by-msb-persist"}], []]
        report = self.check(*args, provider="microsandbox", code=1)
        self.assertTrue(report["empty_after"])
        self.assertIn("left VMs", report["failure"])
        self.out.unlink()
        self.inventories = [[], [{"name": "by-msb-unrelated"}]]
        self.assertIn("Unexpected VM", self.check(*args, provider="microsandbox", code=1)["failure"])
        self.out.unlink()
        archive.write_bytes(b"modified")
        self.assertIn("archive", self.check(*args, provider="microsandbox", code=1)["failure"])


if __name__ == "__main__":
    unittest.main()

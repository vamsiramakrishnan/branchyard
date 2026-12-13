"""Exercise the compute qualification runner without starting services."""

import hashlib
import json
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))
sys.path.insert(0, str(ROOT / "crates/branchyard/tests/fixtures"))
import qualify_sandboxplex as q  # noqa: E402
from native_guest import NativeGuest  # noqa: E402


class ComputeQualification(unittest.TestCase):
    def test_guest_translation_preserves_host_paths_under_workspace(self):
        root = Path("/workspace/check.a/bin")
        script = f"cd /workspace && {root}/fake-acp-agent /branchyard/home/config {root}/pod-uid /tools/x"
        untouched = "/workspace-other /tmp/workspace /branchyard/home-local /tmp/tools/agent"
        self.assertEqual(
            NativeGuest(root).translate([script, untouched]),
            [
                f"cd {root}/workspace && {root}/fake-acp-agent {root}/home/config {root}/pod-uid {root}/tools/x",
                untouched,
            ],
        )

    def test_exact_prebuilt_agent_path_stays_on_host(self):
        with TemporaryDirectory() as tmp:
            root = Path(tmp)
            agent = "/workspace/build.1/fake-acp-agent"
            (root / "host-agent").write_text(agent)
            guest = NativeGuest(root)
            self.assertEqual(
                guest.translate([f"exec '{agent}'", agent + ".bak"]),
                [f"exec '{agent}'", str(root) + agent + ".bak"],
            )

    def test_missing_or_duplicate_scenarios_are_not_a_pass(self):
        for extended, expected in ((False, q.COMPATIBILITY), (True, q.EXTENDED)):
            cases = list(expected)
            q.verify_cases(cases, extended=extended)
            for case in cases:
                missing = cases.copy()
                missing.remove(case)
                for partial in (missing, [*cases, case], [*missing, missing[0]]):
                    with self.subTest(completed=partial), self.assertRaises(RuntimeError):
                        q.verify_cases(partial, extended=extended)

    @patch.object(q, "qualify")
    @patch.object(q, "build_native_test")
    def test_prebuilt_delegation_requires_extended_evidence_even_without_build_flag(self, build, qualify):
        with TemporaryDirectory() as tmp:
            path = Path(tmp)
            names = ["aiplex", "by", "agent", "native-test"]
            argv = ["qualify_sandboxplex.py"]
            for name in names:
                (path / name).write_text(name)
                argv.extend([f"--{name}", str(path / name)])
            out = path / "report.json"
            with patch.object(sys, "argv", [*argv, "--out", str(out)]):
                qualify.return_value = list(q.COMPATIBILITY)
                with self.assertRaisesRegex(RuntimeError, "delegation"):
                    q.main()
                self.assertFalse(out.exists())
                qualify.return_value = list(q.EXTENDED)
                q.main()
            build.assert_not_called()
            self.assertEqual(qualify.call_args.kwargs["native_test"], (path / "native-test").resolve())
            record = json.loads(out.read_text())
            self.assertFalse(record["live"])
            self.assertEqual(record["profile"], "extended")
            self.assertEqual(record["simulated"], ["agent", "docker", "kubectl"])
            self.assertEqual(record["binary_sha256"]["native_test"], hashlib.sha256(b"native-test").hexdigest())
            self.assertEqual(record["passed"], [*q.COMPATIBILITY, "kubernetes", "shared-storage", "delegation"])

    def test_changed_binary_invalidates_compute_evidence(self):
        with TemporaryDirectory() as tmp:
            binary = Path(tmp) / "test"
            binary.write_bytes(b"original")
            out = Path(tmp) / "report.json"

            def replace(*args, **kwargs):
                binary.write_bytes(b"changed")
                return list(q.COMPATIBILITY)

            argv = ["qualify", "--aiplex", str(binary), "--by", str(binary), "--agent", str(binary), "--out", str(out)]
            with (
                patch.object(sys, "argv", argv),
                patch.object(q, "qualify", side_effect=replace),
                self.assertRaisesRegex(RuntimeError, "binary changed"),
            ):
                q.main()
            self.assertFalse(out.exists())

    @patch.object(q.subprocess, "run")
    def test_native_binary_must_come_from_this_cargo_test_build(self, run):
        artifact = {
            "reason": "compiler-artifact",
            "target": {"name": "native", "kind": ["lib"]},
            "executable": "/wrong",
        }
        run.return_value.stdout = json.dumps(artifact)
        with self.assertRaises(RuntimeError):
            q.build_native_test()
        artifact.update(target={"name": "native", "kind": ["test"]}, executable="/this-build")
        run.return_value.stdout += "\n" + json.dumps(artifact)
        self.assertEqual(q.build_native_test(), Path("/this-build"))
        self.assertIn("--locked", run.call_args.args[0])
        self.assertIn("--offline", run.call_args.args[0])

    def test_delegation_requires_live_parent_and_independent_receipts(self):
        parent = {
            "id": "p",
            "attempt_id": "parent",
            "actor": "worker",
            "provider": "container",
            "image_digest": "image",
            "egress_digest": "offline",
            "cpu_millis": 1000,
            "memory_mib": 1024,
            "reserved_at": "2026-12-13T00:00:00Z",
            "generation": 4,
            "runtime_id": "one",
            "state": "settled",
            "storage_mib": 128,
            "activated_at": "2026-12-13T00:00:01Z",
            "expires_at": "2026-12-13T00:01:00Z",
            "lifetime_seconds": 60,
            "settled_at": "2026-12-13T00:00:50Z",
            "receipt": {"id": "p", "runtime_id": "one", "outcome": "destroyed"},
        }
        child = dict(
            parent,
            id="c",
            attempt_id="child",
            parent_id="p",
            parent_generation=4,
            generation=9,
            runtime_id="two",
            reserved_at="2026-12-13T00:00:02Z",
            activated_at="2026-12-13T00:00:03Z",
            lifetime_seconds=50,
            expires_at="2026-12-13T00:00:52Z",
            settled_at="2026-12-13T00:00:20Z",
            receipt={"id": "c", "runtime_id": "two", "outcome": "destroyed"},
        )
        q.check_pair(parent, child)
        for change in (
            {"attempt_id": "parent"},
            {"actor": "someone-else"},
            {"provider": "agent-sandbox"},
            {"image_digest": "other"},
            {"egress_digest": "another-policy"},
            {"cpu_millis": 2000},
            {"memory_mib": 512},
            {"parent_id": "different"},
            {"parent_generation": 3},
            {"storage_mib": 0},
            {"receipt": parent["receipt"]},
            {"receipt": {**child["receipt"], "id": "p"}},
            {"receipt": {**child["receipt"], "storage_bytes_seconds": 0}},
            {"activated_at": None},
            {"activated_at": "2026-12-13T00:00:01Z"},
            {"activated_at": "2026-12-13T00:00:21Z"},
            {"state": "canceling"},
            {"expires_at": "2026-12-13T00:01:01Z"},
            {"reserved_at": "2026-12-13T00:00:00Z"},
            {"settled_at": "2026-12-13T00:00:51Z"},
        ):
            with self.subTest(change=change), self.assertRaises(RuntimeError):
                q.check_pair(parent, {**child, **change})


if __name__ == "__main__":
    unittest.main()

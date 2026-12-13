"""Exercise the compute qualification runner without starting services."""

import json
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))
import qualify_sandboxplex as q  # noqa: E402


class ComputeQualification(unittest.TestCase):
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

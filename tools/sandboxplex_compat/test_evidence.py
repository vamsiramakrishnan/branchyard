"""Mutation tests for the evidence and the downloaded package trust boundary."""

import json
import tempfile
import unittest
from pathlib import Path
from zipfile import ZipFile

import artifacts
from lab import check_pair
from run import verified_facts
from scheduler import check_storage


class EvidenceTests(unittest.TestCase):
    def test_incomplete_or_contradictory_replay_cannot_be_published(self):
        raw = (artifacts.LOCK.parent / "evidence/results.json").read_text()
        self.assertTrue(verified_facts(json.loads(raw))["outcomes"])
        for change in (
            lambda r: r["cases"].pop(),
            lambda r: r["cases"].append(r["cases"][0]),
            lambda r: r["cases"][0].update(status="SKIP"),
            lambda r: r["cases"][0]["observed"]["final_database"].update(holds=1),
            lambda r: r.update(scope="Live isolation"),
            lambda r: r["packages"].clear(),
            lambda r: r["summary"]["results"].update(PASS=14),
            lambda r: r["summary"].update(verdict="ALL CLEAR"),
        ):
            report = json.loads(raw)
            change(report)
            with self.assertRaises(ValueError):
                verified_facts(report)

    def test_digest_drift(self):
        with tempfile.TemporaryDirectory() as root:
            data = Path(root) / "client"
            data.write_bytes(b"original")
            asset = {"sha256": artifacts.digest(data)}
            data.write_bytes(b"modified")
            with self.assertRaisesRegex(ValueError, "integrity"):
                artifacts.package(data, "", asset, True)
            data.unlink()
            with self.assertRaises(FileNotFoundError):
                artifacts.package(data, "", asset, True)

    def test_wheel_cache(self):
        with tempfile.TemporaryDirectory() as root:
            path = Path(root) / "wheel.zip"
            with ZipFile(path, "w") as archive:
                archive.writestr("branchyard-0.9.0.dist-info/METADATA", "Name: branchyard\nVersion: 0.9.0\n")
                archive.writestr("branchyard_client.py", "# client")
            artifacts.sdk(path, "0.9.0")
            (Path(root) / "sdk/branchyard_client.py").write_text("# unexpected")
            with self.assertRaisesRegex(ValueError, "integrity"):
                artifacts.sdk(path, "0.9.0")
            with ZipFile(path, "a") as archive:
                archive.writestr("../stray", "reject")
            with self.assertRaisesRegex(ValueError, "Unsafe"):
                artifacts.sdk(path, "0.9.0")

    def test_expected_artifacts(self):
        releases = json.loads(artifacts.LOCK.read_text())
        self.assertEqual(set(releases), {"1.1.0", "1.2.0", "0.8.0", "0.9.0"})
        for ver, release in releases.items():
            want = ["aiplex"] if ver.startswith("1.") else ["branchyard-server", "by", "wheel"]
            self.assertEqual(sorted(a.get("binary", "wheel") for a in release["assets"].values()), want)
            for a in release["assets"].values():
                self.assertRegex(a["sha256"], "^[a-f0-9]{64}$")

    def test_storage_mismatch(self):
        limits = {"ephemeral-storage": "128Mi"}
        pod = {
            "activeDeadlineSeconds": 90,
            "containers": [{"resources": {"limits": dict(limits), "requests": dict(limits)}}],
        }
        check_storage(pod, 128)
        pod["containers"][0]["resources"]["limits"]["ephemeral-storage"] = "129Mi"
        with self.assertRaises(AssertionError):
            check_storage(pod, 128)
        command = ["--shm-size", "1048576"]
        for path in ("/workspace", "/branchyard/home", "/tools", "/tmp"):
            command.extend(["--tmpfs", path + ":rw,size=1048576"])
        check_storage(command, 5)
        command[1] = "1048575"
        with self.assertRaises(AssertionError):
            check_storage(command, 5)

    def test_delegation_evidence(self):
        when = "2026-12-13T03:00:00Z"

        def lease(name):
            return {
                "id": name,
                "attempt_id": name,
                "actor": "a",
                "provider": "container",
                "image_digest": "i",
                "egress_digest": "e",
                "cpu_millis": 100,
                "memory_mib": 64,
                "storage_mib": 128,
                "runtime_id": name,
                "generation": 2,
                "reserved_at": when,
                "activated_at": when,
                "settled_at": when,
                "state": "settled",
                "expires_at": "2026-12-13T03:10:00Z",
                "lifetime_seconds": 600,
                "receipt": {"id": name, "outcome": "destroyed", "runtime_id": name},
            }

        parent, child = (
            lease("parent"),
            dict(
                lease("child"),
                parent_id="parent",
                parent_generation=2,
                lifetime_seconds=300,
                expires_at="2026-12-13T03:05:00Z",
            ),
        )
        check_pair(parent, child)
        for delta in (
            {"parent_generation": 1},
            {"runtime_id": "parent"},
            {"actor": "other"},
            {"storage_mib": 0},
            {"receipt": dict(child["receipt"], storage_bytes_seconds=0)},
        ):
            with self.subTest(delta=delta), self.assertRaises(RuntimeError):
                check_pair(parent, {**child, **delta})


if __name__ == "__main__":
    unittest.main()

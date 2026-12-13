"""Hermetic mutations of the host observations used by the opt-in managed-container suite."""

import hashlib
import json
import subprocess
import sys
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tools"))
from sandboxplex_live import docker as d

ID = "a" * 64
IMAGE = "localhost:5000/qualification@sha256:" + "b" * 64
IMAGE_ID = "sha256:" + "c" * 64
VOLUMES = [n * 64 for n in "123"]


class TestDocker(unittest.TestCase):
    def setUp(self):
        self.cli = d.Docker(Path("/usr/bin/docker"), {"HOME": "/private", "DOCKER_CONTEXT": "other", "KEY": "x"}, IMAGE)
        self.info = {
            "ID": "original",
            "OSType": "linux",
            "NCPU": 2,
            "MemTotal": 4 * d.MEMORY,
            "MemoryLimit": True,
            "CpuCfsQuota": True,
            "CgroupVersion": "2",
            "Runtimes": {"runsc": {"path": "/usr/local/bin/runsc"}},
            "ServerVersion": "28",
        }
        self.image = {
            "Id": IMAGE_ID,
            "RepoDigests": [IMAGE],
            "Config": {"Labels": {"io.branchyard.sandboxplex.guest-sha256": self.cli.guest_sha256}},
        }
        self.lease = {
            "state": "active",
            "provider": "container",
            "runtime_id": ID,
            "attempt_id": "OWNER",
            "image_digest": IMAGE.split("@")[1],
            "egress_digest": "sha256:" + hashlib.sha256(b"none").hexdigest(),
            "cpu_millis": 1000,
            "memory_mib": 1024,
        }
        self.container = {
            "Id": ID,
            "Image": IMAGE_ID,
            "Name": "/branchyard-owner",
            "Config": {
                "Image": IMAGE,
                "User": "1000:1000",
                "WorkingDir": "/workspace",
                "Labels": {"io.branchyard.owner": "OWNER", "io.branchyard.spec": "d" * 64},
            },
            "State": {"Running": True, "Pid": 4321},
            "NetworkSettings": {"Networks": {"none": {}}},
            "HostConfig": {
                "Runtime": "runsc",
                "NetworkMode": "none",
                "Privileged": False,
                "ReadonlyRootfs": True,
                "PidMode": "",
                "IpcMode": "private",
                "CgroupnsMode": "private",
                "CapDrop": ["ALL"],
                "SecurityOpt": ["no-new-privileges:true"],
                "NanoCpus": 1_000_000_000,
                "Memory": d.MEMORY,
                "MemorySwap": d.MEMORY,
                "PidsLimit": 256,
                "Tmpfs": {"/tmp": "rw,nosuid,nodev,noexec,size=67108864,mode=1777"},
                "Mounts": [{"Target": dest, "Type": "volume"} for dest in ("/tools", "/branchyard/home", "/workspace")],
            },
            "Mounts": [
                {"Type": "volume", "Name": name, "Destination": dest, "Driver": "local", "RW": True}
                for name, dest in zip(VOLUMES, ["/tools", "/branchyard/home", "/workspace"], strict=True)
            ],
        }

    @patch.object(subprocess, "run")
    def test_transport_pins_socket_and_omits_context_secrets_and_output(self, run):
        run.return_value.returncode = 1
        run.return_value.stderr = "private credential"
        with self.assertRaises(RuntimeError) as error:
            self.cli.run("container", "inspect", ID)
        self.assertNotIn("private credential", str(error.exception))
        self.assertEqual(run.call_args.args[0][1:3], ["--host", "unix:///var/run/docker.sock"])
        self.assertEqual(run.call_args.kwargs["env"], {"HOME": "/private"})
        with self.assertRaisesRegex(RuntimeError, "immutable"):
            self.cli.inspect(ID[:12])
        run.assert_called_once()

    @patch.object(Path, "is_file", return_value=True)
    @patch.object(Path, "is_socket", return_value=True)
    @patch.object(subprocess, "run")
    def test_preflight_rejects_missing_prerequisites_and_image_drift(self, run, *_):
        run.return_value.returncode = 0
        run.return_value.stdout = "runsc version test\nspec: test"
        with patch.object(
            self.cli, "run", side_effect=lambda *a: json.dumps(self.info if a[0] == "info" else [self.image])
        ):
            self.assertEqual(self.cli.preflight()["image_id"], IMAGE_ID)
            for obj, key, value in [
                (self.info, "Runtimes", {"runc": {"path": "/usr/bin/runc"}}),
                (self.info, "Runtimes", {"runsc": {"path": "/usr/bin/runc"}}),
                (self.info, "CgroupVersion", "1"),
                (self.info, "NCPU", 1),
                (self.info, "MemoryLimit", False),
                (self.image, "RepoDigests", []),
                (self.image["Config"], "Labels", {}),
                (self.image["Config"], "Volumes", {"/host": {}}),
            ]:
                with self.subTest(key=key), patch.dict(obj, {key: value}), self.assertRaises(RuntimeError):
                    self.cli.preflight()
            self.cli.image = "test:latest"
            with self.assertRaisesRegex(RuntimeError, "preloaded"):
                self.cli.preflight()

    @patch.object(d, "Cgroup")
    def test_verified_identity_runtime_mounts_and_credential_boundary(self, group):
        self.cli.daemon_id = self.info["ID"]
        self.cli.image_id = IMAGE_ID
        group.return_value.limits.return_value = {}
        outputs = {"uname": "4.19.0-gvisor", "sha256sum": self.cli.guest_sha256}

        def respond(*args):
            if args[0] == "info":
                return json.dumps(self.info)
            return json.dumps([self.container]) if args[1] == "inspect" else outputs[args[3]]

        with patch.object(self.cli, "run", side_effect=respond):
            record, _ = self.cli.verify(self.lease, ["private credential"])
            self.assertEqual(record["volumes"], VOLUMES)
            group.assert_called_once_with(4321, ID)
            for obj, key, value in [
                (self.info, "ID", "another-daemon"),
                (self.lease, "memory_mib", 2048),
                (self.lease, "attempt_id", "OTHER"),
                (self.lease, "image_digest", IMAGE_ID),
                (self.container, "Id", "f" * 64),
                (self.container["Config"], "Env", ["A=private credential"]),
                (self.container["HostConfig"], "Runtime", "runc"),
                (self.container["HostConfig"], "Tmpfs", {}),
                (self.container["HostConfig"]["Mounts"][0], "Source", VOLUMES[0]),
                (self.container["HostConfig"], "Binds", ["/var/run:/var/run"]),
                (self.container["HostConfig"], "MemorySwap", 0),
                (self.container["HostConfig"], "NanoCpus", 0),
                (self.container["NetworkSettings"], "Networks", {"none": {}, "bridge": {}}),
                (self.container["Mounts"][1], "Name", VOLUMES[0]),
                (self.container["Mounts"][1], "Type", "bind"),
                (outputs, "uname", "6.1.0-generic"),
                (outputs, "sha256sum", ID),
            ]:
                with self.subTest(key=key), patch.dict(obj, {key: value}), self.assertRaises(RuntimeError) as error:
                    self.cli.verify(self.lease, ["private credential"])
                self.assertNotIn("private credential", str(error.exception))

    def test_absence_requires_successful_exact_listings_of_all_four_objects(self):
        self.cli.daemon_id = self.info["ID"]
        results = [json.dumps(self.info), "", "", "", ""]
        with patch.object(self.cli, "run", side_effect=results) as run:
            self.cli.verify_removed(ID, VOLUMES)
            filters = [call.args[-1] for call in run.call_args_list[1:]]
            self.assertEqual(filters, [f"id={ID}", *(f"name=^{name}$" for name in VOLUMES)])
        for i in range(1, len(results)):
            for failure in [ID, RuntimeError("offline")]:
                with (
                    patch.object(self.cli, "run", side_effect=[*results[:i], failure]),
                    self.assertRaises(RuntimeError),
                ):
                    self.cli.verify_removed(ID, VOLUMES)


class TestCgroup(unittest.TestCase):
    def setUp(self):
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        self.pid = root / "4321"
        self.pid.mkdir()
        (self.pid / "cgroup").write_text(f"0::/system.slice/docker-{ID}.scope\n")
        self.enterContext(patch.object(d, "PROC", root))
        self.enterContext(patch.object(d, "CGROUP", root))
        self.group = d.Cgroup(4321, ID)
        self.group.path.mkdir(parents=True)
        for key, value in {
            "cpu.max": "100000 100000",
            "memory.max": str(d.MEMORY),
            "memory.swap.max": "0",
            "pids.max": "256",
        }.items():
            (self.group.path / key).write_text(value)

    def test_foreign_and_unlimited_groups_are_never_loaded(self):
        for path in ("/", f"/../../{ID}", "/docker/" + "f" * 64):
            (self.pid / "cgroup").write_text("0::" + path)
            with self.assertRaises(RuntimeError):
                d.Cgroup(4321, ID)
        for key, value in (("cpu.max", "max 100000"), ("memory.max", "max"), ("memory.swap.max", "1")):
            path = self.group.path / key
            original = path.read_text()
            path.write_text(value)
            with self.assertRaises(RuntimeError):
                self.group.limits()
            path.write_text(original)

    def test_cpu_needs_new_throttles_and_measured_saturation_below_ceiling(self):
        baseline = {"nr_periods": 5, "usage_usec": 100, "nr_throttled": 4, "throttled_usec": 10}
        loaded = {"nr_periods": 35, "usage_usec": 3000100, "nr_throttled": 33, "throttled_usec": 210}
        with (
            patch.object(d.time, "monotonic", side_effect=[0, 3]),
            patch.object(d, "_counters", side_effect=[baseline, loaded]),
        ):
            self.assertEqual(self.group.cpu()["cpu_stat_delta"]["nr_throttled"], 29)
        for change in ({"usage_usec": 500}, {"usage_usec": 4000000}, {"nr_throttled": 4}, {"throttled_usec": 10}):
            with (
                patch.object(d.time, "monotonic", side_effect=[0, 3]),
                patch.object(d, "_counters", side_effect=[baseline, {**loaded, **change}]),
                self.assertRaises(RuntimeError),
            ):
                self.group.cpu()

    def test_oom_needs_limit_pressure_and_new_kernel_kill(self):
        path = self.group.path / "memory.events"
        path.write_text("max 5\noom 1\noom_kill 1\n")

        def pressure():
            replacement = path.with_suffix(".next")
            replacement.write_text("max 15\noom 2\noom_kill 2\n")
            replacement.replace(path)

        self.assertEqual(self.group.oom(pressure), {"max": 10, "oom": 1, "oom_kill": 1})
        with self.assertRaisesRegex(RuntimeError, "Missing cgroup"):
            self.group.oom(path.unlink)
        path.write_text("max 15\noom 2\noom_kill 2\n")
        with self.assertRaisesRegex(RuntimeError, "Missing cgroup"):
            self.group.oom(lambda: None, timeout=0)


if __name__ == "__main__":
    unittest.main()

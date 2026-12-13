"""No Docker daemon is used by these tests."""

import io
import json
import sys
import unittest
from contextlib import redirect_stderr
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import Mock, patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tools"))

from sandboxplex_live import prepare_image as p

BASE = "python@sha256:" + "a" * 64
REGISTRY = "registry@sha256:" + "b" * 64
ID = "f" * 64
REPO = "127.0.0.1:3344/sandboxplex-nonce"
PIN = REPO + "@sha256:" + "c" * 64


class Image(unittest.TestCase):
    def test_requires_opt_in_and_local_pins(self):
        with (
            patch.object(sys, "argv", ["prepare_image", "--base", BASE, "--registry", REGISTRY]),
            redirect_stderr(io.StringIO()),
            self.assertRaises(SystemExit),
        ):
            p.main()
        docker = Mock()
        for value in ["python:latest", "--help", BASE[:-1], " " + BASE, "docker.io@sha256:" + "Z" * 64]:
            with self.assertRaises(RuntimeError):
                p.local_image(docker, value)
        docker.run.assert_not_called()
        docker.run.return_value = json.dumps([{"Id": "sha256:" + ID, "RepoDigests": [REGISTRY]}])
        with self.assertRaises(RuntimeError):
            p.local_image(docker, BASE)

    @patch.object(p.http.client, "HTTPConnection")
    def test_probe_cannot_use_a_remote_host(self, connect):
        docker = Mock()
        binding = {"HostIp": "0.0.0.0", "HostPort": "3344"}
        docker.inspect.return_value = {"NetworkSettings": {"Ports": {"5000/tcp": [binding]}}}
        with self.assertRaises(RuntimeError):
            p.loopback_registry(docker, ID)
        connect.assert_not_called()
        binding["HostIp"] = "127.0.0.1"
        connect.return_value.getresponse.return_value.status = 200
        self.assertEqual(p.loopback_registry(docker, ID), "127.0.0.1:3344")
        connect.assert_called_once_with("127.0.0.1", 3344, timeout=1)

    def test_image_is_local_and_cleanup_is_required(self):
        for fault in ("", "lost-reply", "build", "digest", "cleanup", "volume-leak", "foreign"):
            with self.subTest(fault=fault), TemporaryDirectory() as tmp:
                self.attempt(Path(tmp), fault)

    @patch.object(p.secrets, "token_hex", return_value="nonce")
    @patch.object(p, "loopback_registry", return_value="127.0.0.1:3344")
    def attempt(self, context, fault, _loopback, _nonce):
        calls = []
        removed = False

        def run(*args, **kwargs):
            nonlocal removed
            calls.append(args)
            match args:
                case ["image", "inspect", ref]:
                    pin = ref if ref in (BASE, REGISTRY) else (BASE if fault == "digest" else PIN)
                    return json.dumps([{"Id": "sha256:" + ID, "RepoDigests": [pin]}])
                case ["container", "run", *rest]:
                    self.assertIn("--pull=never", rest)
                    self.assertIn("127.0.0.1::5000", rest)
                    if fault == "lost-reply":
                        raise RuntimeError("lost registry ID")
                    return ID
                case ["container", "ls", *rest]:
                    self.assertIn("label=io.branchyard.qualification.registry=nonce", rest)
                    if fault == "foreign":
                        return "a" * 64
                    return ID if not removed or fault == "cleanup" else ""
                case ["volume", "ls", "--quiet", "--filter", name]:
                    self.assertEqual(name, "name=^" + "e" * 64 + "$")
                    return "e" * 64 if fault == "volume-leak" else ""
                case ["container", "rm", "--force", "--volumes", identity] if identity == ID:
                    removed = True
                case ["build", *rest]:
                    self.assertIn("--network=none", rest)
                    self.assertIn("--pull=false", rest)
                    self.assertIn("BASE=127.0.0.1:3344/base:nonce", rest)
                    self.assertEqual({f.name for f in context.iterdir()}, {"Dockerfile", "guest.py"})
                    if fault == "build":
                        raise RuntimeError("build failed")
                case ["image", "push", ref]:
                    self.assertEqual(ref, REPO + ":offline")
                case ["image", "tag" | "rm", *_]:
                    pass
                case _:
                    raise AssertionError(args)
            return ""

        docker = Mock(run=run)
        docker.inspect.return_value = {"Mounts": [{"Type": "volume", "Name": "e" * 64}]}
        if fault:
            with self.assertRaises(RuntimeError):
                p.build(docker, BASE, REGISTRY, context)
        else:
            self.assertEqual(p.build(docker, BASE, REGISTRY, context), PIN)
        self.assertEqual(removed, fault != "foreign")
        if fault != "lost-reply":
            self.assertIn(("image", "rm", "127.0.0.1:3344/base:nonce"), calls)


if __name__ == "__main__":
    unittest.main()

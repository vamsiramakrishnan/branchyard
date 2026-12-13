"""Run packaged Branchyard schedulers against a local AIPlex and simulated providers."""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
from pathlib import Path

FIXTURES = Path(__file__).resolve().parents[2] / "crates/branchyard/tests/fixtures"
TOOLS = (
    "git",
    "sh",
    "tar",
    "setpriv",
    "setsid",
    "cat",
    "mkdir",
    "rm",
    "chmod",
    "id",
    "date",
    "sleep",
    "env",
    "python3",
    "ps",
    "awk",
    "tr",
    "kill",
    "mv",
    "cp",
    "ln",
    "find",
    "sort",
    "sed",
    "grep",
    "wc",
    "basename",
    "dirname",
    "touch",
    "readlink",
    "head",
    "tail",
)


class Yard:
    """A disposable repo shared by successive scheduler processes and versions."""

    def __init__(self, root: Path, cache: Path, url: str, token: str):
        root = root.resolve()
        root.mkdir(mode=0o700, parents=True, exist_ok=True)
        self.cache = cache.resolve()
        self.repo = root / "repo"
        self.bin = root / "bin"
        self.credential = root / "scheduler"
        self.credential.touch(mode=0o600, exist_ok=False)
        home = root / "home"
        for path in (home, self.repo, self.bin):
            path.mkdir(mode=0o700)

        for name in ("docker", "kubectl"):
            fixture = FIXTURES / f"native-{name}"
            if not os.access(fixture, os.X_OK):
                raise RuntimeError(f"Missing executable fixture {fixture}")
            (self.bin / name).symlink_to(fixture)
        agent = self.bin / "fake-acp-agent"
        shutil.copyfile(Path(__file__).with_name(agent.name), agent)
        agent.chmod(0o700)

        # No fallback PATH containing real container clients or model harnesses.
        for name in TOOLS:
            executable = shutil.which(name, path=os.defpath)
            if executable:
                (self.bin / name).symlink_to(executable)
        self.env = {
            "PATH": str(self.bin),
            "HOME": str(home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "BRANCHYARD_USER_CONFIG": str(home / "user.toml"),
            "BRANCHYARD_REGISTRY": str(self.repo / ".branchyard/registry.db"),
            "BRANCHYARD_SANDBOXPLEX_TOKEN_FILE": str(self.credential),
            "GIT_CEILING_DIRECTORIES": str(root),
            "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_CONFIG_NOSYSTEM": "1",
            "NO_COLOR": "1",
            "PAGER": "cat",
            "NO_PROXY": "127.0.0.1,localhost",
            "no_proxy": "127.0.0.1,localhost",
        }
        self.reconnect(url, token)
        self._run(["git", "init", "-q", "-b", "main"])
        self._run(
            [
                "git",
                "-c",
                "user.email=ci@example.test",
                "-c",
                "user.name=CI",
                "commit",
                "--allow-empty",
                "-qm",
                "start",
            ]
        )

    def reconnect(self, url: str, token: str):
        if not re.fullmatch(r"http://127\.0\.0\.1:[1-9][0-9]{0,4}", url) or not token:
            raise ValueError("A local AIPlex IPv4 origin and private dev token are required")
        self.credential.write_text(token)
        self.env["BRANCHYARD_SANDBOXPLEX_URL"] = url

    def _run(self, args, *, storage=None, deny=None, status_only=False, allowed_refusals=()):
        env = self.env.copy()
        if storage is not None:
            env["BRANCHYARD_SANDBOXPLEX_STORAGE_MIB"] = str(storage)
        result = subprocess.run(args, env=env, cwd=self.repo, text=True, capture_output=True, timeout=180, check=False)
        diagnostic = result.stdout + result.stderr
        calls = self.bin / "calls.jsonl"
        if self.credential.read_text() in diagnostic + (calls.read_text() if calls.exists() else ""):
            raise AssertionError("Scheduler credential appeared in a provider call or CLI output")
        if status_only:
            return result.returncode
        if (
            allowed_refusals
            and result.returncode > 0
            and "SandboxPlex" in diagnostic
            and any(re.search(rf"HTTP {code}\b", diagnostic) for code in allowed_refusals)
        ):
            return None
        if deny is None:
            if result.returncode:
                raise RuntimeError(f"{args[:2]} exited {result.returncode}: {diagnostic[-1000:]}")
        else:
            reason = f"HTTP {deny}" if isinstance(deny, int) else deny
            if result.returncode <= 0 or "SandboxPlex" not in diagnostic or reason not in diagnostic:
                raise AssertionError(
                    f"Expected SandboxPlex {reason}, got exit {result.returncode}: {diagnostic[-800:]}"
                )
        return result.stdout

    def fault(self, enabled: bool):
        path = self.bin / "fail-destroy"
        if enabled:
            path.touch()
        else:
            path.unlink(missing_ok=True)

    def _creations(self):
        calls = self.bin / "calls.jsonl"
        if calls.exists():
            for line in calls.read_text().splitlines():
                entry = json.loads(line)
                if isinstance(entry, list):
                    if entry[2:4] == ["container", "create"]:
                        yield entry
                elif entry["operation"] == "create" and entry["body"]["kind"] == "Sandbox":
                    yield entry["body"]["spec"]["podTemplate"]["spec"]

    def created(self) -> int:
        return sum(1 for _ in self._creations())

    def try_gc(self, version: str) -> int:
        before = self.created()
        status = self._run([self.cache / version / "by", "services", "gc"], status_only=True)
        if self.created() != before:
            raise AssertionError("Recovery repeated a launch")
        return status

    def gc(self, version: str):
        status = self.try_gc(version)
        if status != 0:
            raise RuntimeError(
                f"by {version} services gc exited {status}. Inspect the outstanding lease before retrying."
            )

    def task(
        self,
        version: str,
        name: str,
        storage: int | None = None,
        *,
        kube=False,
        deny: int | str | None = None,
    ):
        """Return a lease reference or verify a specific HTTP or local configuration refusal."""
        return self._task(version, name, storage, kube, deny, expected_storage=storage)

    def probe_legacy_storage(self, name: str, storage: int):
        """Return the unmetered legacy lease, or None on a verified accounting refusal."""
        return self._task("0.8.0", name, storage, False, None, expected_storage=None, allowed_refusals=(400, 403))

    def compete(self, version: str, name: str):
        """Accept exactly one of a real launch or an HTTP 429 without creation."""
        return self._task(version, name, None, False, None, expected_storage=None, allowed_refusals=(429,))

    def _task(self, version, name, storage, kube, deny, *, expected_storage, allowed_refusals=()):
        by = self.cache / version / "by"
        provider = (
            ["agent-sandbox", "--kube-context", "test-context", "--kube-namespace", "branchyard-gvisor"]
            if kube
            else ["container"]
        )
        before = self.created()
        output = self._run(
            [
                by,
                "run",
                "--provider",
                *provider,
                "--image",
                "example.test/runtime@sha256:" + "a" * 64,
                "--harness",
                "gemini-cli",
                "--command",
                self.bin / "fake-acp-agent",
                "--name",
                name,
                "--yes",
                "--",
                "WRITE result.txt=ok",
            ],
            storage=storage,
            deny=deny,
            allowed_refusals=allowed_refusals,
        )
        delta = list(self._creations())[before:]
        if deny is not None or output is None:
            if delta:
                raise AssertionError(f"{version} created a runtime despite an accounting refusal")
            return None
        if len(delta) != 1 or isinstance(delta[0], dict) != kube:
            raise AssertionError(f"{version} expected exactly one {provider[0]} create")
        check_storage(delta[0], expected_storage)
        explanation = json.loads(self._run([by, "explain", name, "--json"]))
        lease = explanation["launches"][0]["lease"]
        if not lease["id"] or lease["generation"] <= 0:
            raise AssertionError("Missing scheduler grant")
        return lease


def check_storage(create: list | dict, storage: int | None):
    """Compare the actual launch request with the accounting mode and reserved amount."""
    if isinstance(create, dict):
        resources = create["containers"][0]["resources"]
        if (
            not storage
            or not 0 < create["activeDeadlineSeconds"] <= 900
            or any(resources[key]["ephemeral-storage"] != f"{storage}Mi" for key in ("requests", "limits"))
        ):
            raise AssertionError("Missing Kubernetes storage request, limit or deadline")
    elif storage is None:
        if create.count("--mount") != 3 or "--shm-size" in create:
            raise AssertionError("Legacy Docker profile lost anonymous volumes")
    else:
        mounts = [create[i + 1] for i, flag in enumerate(create) if flag == "--tmpfs"]
        paths = {entry.split(":", 1)[0] for entry in mounts}
        if "--mount" in create or len(mounts) != 4 or paths != {"/workspace", "/branchyard/home", "/tools", "/tmp"}:
            raise AssertionError("Unexpected mounts under storage accounting")
        total = int(create[create.index("--shm-size") + 1])
        total += sum(int(entry.split("size=")[1].split(",")[0]) for entry in mounts)
        if total != storage * 1024 * 1024:
            raise AssertionError(f"Docker requested {total} bytes against {storage} MiB")

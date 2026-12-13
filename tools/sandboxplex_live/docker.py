"""Observe the managed container through Docker and its host cgroup, independently of the scheduler."""

from __future__ import annotations

import hashlib
import json
import re
import subprocess
import time
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from threading import Event
from typing import Any

HOST = "unix:///var/run/docker.sock"
CGROUP = Path("/sys/fs/cgroup")
PROC = Path("/proc")
GUEST = Path(__file__).with_name("guest.py")
HEX = r"[0-9a-f]{64}"
VOLUMES = {"/workspace", "/branchyard/home", "/tools"}
MEMORY = 1024 * 1024 * 1024


def _identity(value: str) -> None:
    if not re.fullmatch(HEX, value):
        raise RuntimeError("Expected a full immutable Docker ID")


def _require(obj: dict[str, Any], fields: dict[str, Any], source: str) -> None:
    for key, expected in fields.items():
        if obj.get(key) != expected:
            raise RuntimeError(f"{source}.{key} differs from the managed profile")


def _counters(path: Path) -> dict[str, int]:
    return {key: int(value) for key, value in (line.split() for line in path.read_text().splitlines())}


class Cgroup:
    """Use only the cgroup associated with the running container's host PID and immutable ID."""

    def __init__(self, pid: int, identity: str):
        _identity(identity)
        if not isinstance(pid, int) or pid <= 1:
            raise RuntimeError("Docker did not return a live host PID")
        lines = (PROC / str(pid) / "cgroup").read_text().splitlines()
        groups = [Path(line[3:]) for line in lines if line.startswith("0::/")]
        if len(groups) != 1 or ".." in groups[0].parts or groups[0].name not in (identity, f"docker-{identity}.scope"):
            raise RuntimeError("Host PID cgroup does not identify this Docker allocation")
        self.path = CGROUP.joinpath(*groups[0].parts[1:])

    def limits(self) -> dict[str, str]:
        """Reject unlimited, swapped or mismatched allocations before generating load."""
        names = ("cpu.max", "memory.max", "memory.swap.max", "pids.max")
        limits = {name: (self.path / name).read_text().strip() for name in names}
        _require(limits, {"memory.max": str(MEMORY), "memory.swap.max": "0", "pids.max": "256"}, "cgroup")
        quota, period = limits["cpu.max"].split()
        if quota != period or not period.isdecimal() or int(period) <= 0:
            raise RuntimeError("cgroup cpu.max must allow exactly one core")
        return limits

    def cpu(self) -> dict[str, Any]:
        """Measure sustained saturation and actual throttling across multiple CFS periods."""
        self.limits()
        path = self.path / "cpu.stat"
        first = _counters(path)
        started = time.monotonic()
        tick = Event()
        while True:
            last = _counters(path)
            elapsed = time.monotonic() - started
            periods = last["nr_periods"] - first["nr_periods"]
            if (elapsed >= 3 and periods >= 20) or elapsed >= 6:
                break
            tick.wait(0.1)
        delta = {key: last[key] - first[key] for key in ("usage_usec", "nr_periods", "nr_throttled", "throttled_usec")}
        used = delta["usage_usec"] / 1_000_000
        if not (
            periods >= 20
            and periods >= delta["nr_throttled"] >= periods / 4
            and delta["throttled_usec"] > 0
            and 0.65 * elapsed <= used <= 1.10 * elapsed
        ):
            raise RuntimeError(
                f"Expected sustained one-core saturation and throttling over {elapsed:.3f}s, got {delta}"
            )
        self.limits()
        return {"wall_seconds": elapsed, "cpu_stat_delta": delta}

    def oom(self, trigger: Callable[[], None], timeout: float = 30) -> dict[str, int]:
        """Sample during the exec as Docker can remove the cgroup before the command returns."""
        self.limits()
        path = self.path / "memory.events"
        first = _counters(path)
        deadline = time.monotonic() + timeout
        tick = Event()
        delta: dict[str, int] = {}
        with ThreadPoolExecutor(max_workers=1) as worker:
            action = worker.submit(trigger)
            while time.monotonic() < deadline:
                if action.done():
                    action.result()
                try:
                    last = _counters(path)
                except FileNotFoundError:
                    break
                delta = {key: last[key] - first[key] for key in ("max", "oom", "oom_kill")}
                if min(delta.values()) > 0:
                    action.result()
                    return delta
                tick.wait(0.01)
        action.result()
        raise RuntimeError(f"Missing cgroup memory limit, OOM or kill event under pressure, deltas={delta}")


class Docker:
    """Address the same local socket as Branchyard. Never forward credentials or Docker context settings."""

    def __init__(self, binary: Path, env: dict[str, str], image: str):
        self.binary = binary
        self.env: dict[str, str] = {key: env[key] for key in ("PATH", "HOME", "LANG", "TMPDIR") if key in env}
        self.image = image
        self.image_id = ""
        self.daemon_id = ""
        self.guest_sha256 = hashlib.sha256(GUEST.read_bytes()).hexdigest()

    def run(self, *args: str, timeout: float = 10) -> str:
        """Avoid exposing registry, environment or guest output on transport failures."""
        operation = " ".join(args[:2]) if args[0] in ("container", "image", "volume") else args[0]
        try:
            result = subprocess.run(
                [self.binary, "--host", HOST, *args], env=self.env, text=True, capture_output=True, timeout=timeout
            )
        except (OSError, subprocess.TimeoutExpired) as error:
            raise RuntimeError(f"Docker {operation} failed on {HOST} ({type(error).__name__})") from None
        if result.returncode:
            raise RuntimeError(f"Docker {operation} exited {result.returncode} on {HOST}")
        return result.stdout.strip()

    def _info(self) -> dict[str, Any]:
        info = json.loads(self.run("info", "--format", "{{json .}}"))
        if not info.get("ID") or (self.daemon_id and self.daemon_id != info["ID"]):
            raise RuntimeError("Local daemon identity is missing or changed")
        return info

    def preflight(self) -> dict[str, Any]:
        """Check host and image prerequisites without creating a container or pulling an image."""
        if not re.fullmatch(r"[a-z0-9][a-z0-9_./:-]*@sha256:" + HEX, self.image):
            raise RuntimeError("Supply a preloaded repository@sha256:<64 lowercase hex> image")
        if not Path("/var/run/docker.sock").is_socket() or not (CGROUP / "cgroup.controllers").is_file():
            raise RuntimeError("Run on a Linux host with /var/run/docker.sock and a mounted cgroup v2 hierarchy")
        info = self._info()
        _require(info, {"OSType": "linux", "CgroupVersion": "2", "MemoryLimit": True, "CpuCfsQuota": True}, "Docker")
        if info.get("NCPU", 0) < 2 or info.get("MemTotal", 0) < 2 * MEMORY:
            raise RuntimeError("Use a disposable host with at least two CPUs and 2 GiB RAM")
        runtime = Path(info.get("Runtimes", {}).get("runsc", {}).get("path", ""))
        if not runtime.is_absolute() or runtime.name != "runsc" or not runtime.is_file():
            raise RuntimeError("Register gVisor as runsc with an absolute local path to the runsc binary")
        version = subprocess.run([runtime, "--version"], env=self.env, capture_output=True, text=True, timeout=10)
        if version.returncode or not version.stdout.startswith("runsc version "):
            raise RuntimeError("Docker's registered runtime did not identify itself as runsc")
        try:
            image = self._inspect("image", self.image)
        except RuntimeError as error:
            raise RuntimeError("Preload the pinned image on the local Docker daemon before qualification") from error
        if self.image not in (image.get("RepoDigests") or []) or not re.fullmatch("sha256:" + HEX, image["Id"]):
            raise RuntimeError("Local Docker image does not match the requested registry digest")
        config = image["Config"]
        if (
            config.get("Volumes")
            or (config.get("Labels") or {}).get("io.branchyard.sandboxplex.guest-sha256") != self.guest_sha256
        ):
            raise RuntimeError("Rebuild the guest image with the current offline harness and no declared VOLUME")
        self.image_id = image["Id"]
        self.daemon_id = info["ID"]
        return {
            "image": self.image,
            "image_id": self.image_id,
            "guest_sha256": self.guest_sha256,
            "daemon_id": self.daemon_id,
            "docker_version": info["ServerVersion"],
            "runsc_version": version.stdout.splitlines()[0],
            "cgroup_version": info["CgroupVersion"],
        }

    def _inspect(self, kind: str, name: str) -> dict[str, Any]:
        items = json.loads(self.run(kind, "inspect", name))
        if not isinstance(items, list) or len(items) != 1 or not isinstance(items[0], dict):
            raise RuntimeError(f"Expected exactly one inspected Docker {kind}")
        return items[0]

    def inspect(self, runtime_id: str) -> dict[str, Any]:
        """Return private inspection data for internal use only."""
        _identity(runtime_id)
        value = self._inspect("container", runtime_id)
        _require(value, {"Id": runtime_id}, "container")
        return value

    def verify(self, lease: dict[str, Any], secrets: list[str]) -> tuple[dict[str, Any], Cgroup]:
        """Bind live guest and host observations to a single active SandboxPlex reservation."""
        if not self.daemon_id:
            raise RuntimeError("Docker preflight required")
        self._info()
        _require(
            lease,
            {
                "state": "active",
                "provider": "container",
                "image_digest": self.image.split("@")[1],
                "egress_digest": "sha256:" + hashlib.sha256(b"none").hexdigest(),
                "cpu_millis": 1000,
                "memory_mib": 1024,
            },
            "lease",
        )
        identity = lease["runtime_id"]
        value = self.inspect(identity)
        config, host, state = value["Config"], value["HostConfig"], value["State"]
        raw = json.dumps(value)
        if any(secret in raw for secret in [*secrets, "BRANCHYARD_SANDBOXPLEX_TOKEN_FILE", "AIPLEX_TOKEN"]):
            raise RuntimeError("Scheduler credential or reference appeared in Docker inspection")
        _require(value, {"Image": self.image_id}, "container")
        _require(config, {"Image": self.image, "User": "1000:1000", "WorkingDir": "/workspace"}, "Config")
        owner = config["Labels"]["io.branchyard.owner"]
        _identity(config["Labels"]["io.branchyard.spec"])
        if not owner or owner != lease.get("attempt_id") or value["Name"] != f"/branchyard-{owner.lower()}":
            raise RuntimeError("Container name, ownership label and lease attempt disagree")
        if state["Running"] is not True or set(value["NetworkSettings"]["Networks"]) != {"none"}:
            raise RuntimeError("Expected a live allocation attached only to Docker's none network")
        _require(
            host,
            {
                "Runtime": "runsc",
                "NetworkMode": "none",
                "Privileged": False,
                "ReadonlyRootfs": True,
                "PidMode": "",
                "IpcMode": "private",
                "CgroupnsMode": "private",
                "CapDrop": ["ALL"],
                "NanoCpus": 1_000_000_000,
                "Memory": MEMORY,
                "MemorySwap": MEMORY,
                "PidsLimit": 256,
                "Tmpfs": {"/tmp": "rw,nosuid,nodev,noexec,size=67108864,mode=1777"},
            },
            "HostConfig",
        )
        if host.get("SecurityOpt") not in (["no-new-privileges:true"], ["no-new-privileges=true"]):
            raise RuntimeError("Missing no-new-privileges")
        if any(host.get(key) for key in ("Binds", "CapAdd", "Devices", "DeviceRequests", "VolumesFrom")):
            raise RuntimeError("Unexpected host access")
        volumes = _volumes(host["Mounts"], value["Mounts"])
        group = Cgroup(state["Pid"], identity)
        limits = group.limits()
        kernel = self.run("container", "exec", identity, "uname", "-r")
        if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+-gvisor(?:[-.+][a-zA-Z0-9_]+)*", kernel, re.IGNORECASE):
            raise RuntimeError("Guest kernel release lacks the gVisor signature, verify the registered runtime")
        agent = self.run("container", "exec", identity, "sha256sum", "/usr/local/bin/sandboxplex-agent")
        if agent.split()[:1] != [self.guest_sha256]:
            raise RuntimeError("Guest agent bytes do not match the local offline harness")
        return {
            "runtime_id": identity,
            "image_id": self.image_id,
            "guest_sha256": self.guest_sha256,
            "kernel": kernel,
            "runtime": host["Runtime"],
            "network": host["NetworkMode"],
            "user": config["User"],
            "volumes": volumes,
            "limits": limits,
        }, group

    def verify_removed(self, runtime_id: str, volumes: list[str]) -> None:
        """A failed Docker command is never evidence of absence."""
        _identity(runtime_id)
        if not self.daemon_id or len(volumes) != 3 or len(set(volumes)) != 3:
            raise RuntimeError("Expected the original daemon and three distinct volume identities")
        self._info()
        if self.run("container", "ls", "--all", "--quiet", "--no-trunc", "--filter", f"id={runtime_id}"):
            raise RuntimeError(f"Container {runtime_id} still exists after cleanup")
        for volume in volumes:
            _identity(volume)
            if self.run("volume", "ls", "--quiet", "--filter", f"name=^{volume}$"):
                raise RuntimeError(f"Anonymous volume {volume} still exists after cleanup")


def _volumes(requested: list[dict[str, Any]], mounts: list[dict[str, Any]]) -> list[str]:
    """Reject all host binds, devices and undeclared mount points."""
    if len(requested) != 3 or {entry["Target"] for entry in requested} != VOLUMES:
        raise RuntimeError("Unexpected volume request")
    for entry in requested:
        if entry["Type"] != "volume" or entry.get("Source") or entry.get("ReadOnly"):
            raise RuntimeError("Docker did not allocate a private writable volume")
    volumes: dict[str, str] = {}
    for mount in mounts:
        destination = mount["Destination"]
        if mount["Type"] == "tmpfs" and destination == "/tmp":
            continue
        _require(mount, {"Type": "volume", "Driver": "local", "RW": True}, "mount")
        _identity(mount["Name"])
        if destination in volumes:
            raise RuntimeError("Duplicate Docker mount")
        volumes[destination] = mount["Name"]
    if set(volumes) != VOLUMES or len(set(volumes.values())) != 3:
        raise RuntimeError("Expected three distinct private Docker volumes")
    return sorted(volumes.values())

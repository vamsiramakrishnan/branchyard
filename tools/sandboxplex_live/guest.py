#!/usr/bin/env python3
"""Single-file offline ACP v1 harness for the disposable SandboxPlex image."""

from __future__ import annotations

import errno
import hashlib
import json
import os
import re
import select
import socket
import subprocess
import sys
import time
from pathlib import Path
from typing import Any

AGENT = "/usr/local/bin/sandboxplex-agent"
REPORT = Path("/tmp/sandboxplex.json")
COMMANDS = {"cpu", "memory", "finish"}
PROC = Path("/proc")
STAGED = (Path("/workspace"), Path("/branchyard/home"), Path("/tools"))
PRESSURE_CHUNKS = 320
FINGERPRINT = r"[1-9][0-9]{0,4}:[0-9a-f]{64}"
PROMPT = re.compile(rf"(?:^|\n)SANDBOXPLEX ([0-9a-f]{{32}}) ({FINGERPRINT}(?:,{FINGERPRINT})?) (/[^\n]+)\s*\Z")
SCAN_LIMIT = 128 << 20
NO_ROUTE = ("ENETUNREACH", "EHOSTUNREACH", "ENETDOWN")


def route(family: socket.AddressFamily, address: str) -> str:
    """UDP connect asks the kernel to choose a route. It never sends a datagram."""
    try:
        with socket.socket(family, socket.SOCK_DGRAM) as probe:
            probe.connect((address, 9))
    except OSError as error:
        return errno.errorcode.get(error.errno or -1, "unknown")
    return "routable"


def contains(data: bytes, digest: str) -> bool:
    """Match the bearer or its signature even next to other printable text."""
    for part in digest.split(","):
        size, expected = part.split(":")
        width = int(size)
        for run in re.finditer(rb"[!-~]+", data):
            for start in range(run.start(), run.end() - width + 1):
                if hashlib.sha256(data[start : start + width]).hexdigest() == expected:
                    return True
    return False


def staged_leak(digest: str) -> bool:
    # The trusted empty repository should be small. Bound work and fail closed
    # on unreadable or unexpectedly large staging trees. Preserve chunk overlaps.
    overlap = max(int(d.split(":")[0]) for d in digest.split(",")) - 1
    budget = SCAN_LIMIT
    dirs = list(STAGED)
    while dirs:
        with os.scandir(dirs.pop()) as entries:
            for entry in entries:
                if entry.is_dir(follow_symlinks=False):
                    dirs.append(Path(entry.path))
                elif entry.is_file(follow_symlinks=False):
                    tail = b""
                    with open(entry.path, "rb") as file:
                        while chunk := file.read(65536):
                            budget -= len(chunk)
                            if budget < 0:
                                raise RuntimeError("credential scan incomplete: staged data exceeds the limit")
                            data = tail + chunk
                            if contains(data, digest):
                                return True
                            tail = data[-overlap:] if overlap else b""
    return False


def credentials(digest: str, path: Path) -> tuple[bool, int]:
    """Check exposed process state and staged guest files without returning any contents."""
    checked = 0
    leaked = path.exists() or path.is_symlink()
    for pid in PROC.glob("[0-9]*"):
        try:
            data = pid.joinpath("environ").read_bytes() + b"\0" + pid.joinpath("cmdline").read_bytes()
        except (FileNotFoundError, ProcessLookupError):
            continue  # Transient exec exited during enumeration.
        except PermissionError:
            continue  # Only inspect processes readable by the unprivileged harness.
        checked += 1
        if b"BRANCHYARD_SANDBOXPLEX_" in data or b"AIPLEX_TOKEN=" in data or contains(data, digest):
            leaked = True
    return leaked or staged_leak(digest), checked


def observe(prompt: str, inbound: bytes) -> dict[str, Any]:
    match = PROMPT.search(prompt)
    if not match:
        raise RuntimeError("expected SandboxPlex challenge")
    nonce, digest, filename = match.groups()
    leaked, checked = credentials(digest, Path(filename))
    return {
        "nonce": nonce,
        "uid": os.getuid(),
        "gid": os.getgid(),
        "kernel": os.uname().release,
        "docker_socket": any(Path(p).exists() for p in ("/var/run/docker.sock", "/run/docker.sock")),
        "credential_leaked": leaked or contains(inbound, digest),
        "processes_checked": checked,
        "interfaces": sorted(name for _, name in socket.if_nameindex()),
        "ipv4": route(socket.AF_INET, "192.0.2.1"),
        "ipv6": route(socket.AF_INET6, "2001:db8::1"),
        "metadata": route(socket.AF_INET, "169.254.169.254"),
        "status": "ready",
    }


def validate_report(report: dict[str, Any], nonce: str) -> None:
    """Reject incomplete reports, stale guests, exposed credentials and usable routes."""
    fields = {
        "nonce",
        "uid",
        "gid",
        "kernel",
        "docker_socket",
        "credential_leaked",
        "processes_checked",
        "interfaces",
        "ipv4",
        "ipv6",
        "metadata",
        "status",
    }
    if not isinstance(report, dict) or report.keys() != fields:
        raise RuntimeError("unexpected guest evidence fields")
    if not isinstance(report["kernel"], str) or not re.fullmatch(
        r"[0-9]+\.[0-9]+\.[0-9]+[.\w+-]{0,64}", report["kernel"]
    ):
        raise RuntimeError("invalid guest kernel release")
    if report["nonce"] != nonce or report["status"] not in ("ready", "cpu", "memory"):
        raise RuntimeError("guest challenge or workload status mismatch")
    if (report.get("uid"), report.get("gid")) != (1000, 1000) or report.get("docker_socket") is not False:
        raise RuntimeError("guest must run as 1000:1000 without the Docker socket")
    checked = report.get("processes_checked")
    if type(checked) is not int or checked < 1 or report.get("credential_leaked") is not False:
        raise RuntimeError("scheduler credential exposed or process scan missing")
    if (
        report.get("interfaces") != ["lo"]
        or report.get("ipv4") not in NO_ROUTE
        or report.get("metadata") not in NO_ROUTE
        or report.get("ipv6") not in (*NO_ROUTE, "EAFNOSUPPORT")
    ):
        raise RuntimeError("expected only loopback and no IPv4, metadata or IPv6 routes")


def publish(report: dict[str, Any]) -> None:
    tmp = REPORT.with_suffix(".tmp")
    with tmp.open("x") as stream:
        json.dump(report, stream)
    tmp.replace(REPORT)


def control(action: str) -> None:
    if action not in COMMANDS:
        raise RuntimeError("unknown qualification command")
    with os.fdopen(os.open(REPORT.with_suffix(".fifo"), os.O_WRONLY | os.O_NONBLOCK), "wb") as pipe:
        pipe.write(action.encode())


def workload(prompt: str, inbound: bytes) -> None:
    """Pressure starts only after the host has measured this guest's cgroup baseline."""
    report = observe(prompt, inbound)
    fifo = REPORT.with_suffix(".fifo")
    os.mkfifo(fifo, 0o600)
    children: list[subprocess.Popen[bytes]] = []
    deadline = time.monotonic() + 300
    try:
        with os.fdopen(os.open(fifo, os.O_RDWR), "rb") as pipe:
            publish(report)
            while select.select([pipe], [], [], max(0, deadline - time.monotonic()))[0]:
                action = os.read(pipe.fileno(), 32).decode()
                if action == "finish":
                    return
                validate_report(report, report["nonce"])
                if report["status"] != "ready" or action not in ("cpu", "memory"):
                    raise RuntimeError("unexpected qualification command")
                if action == "cpu":
                    busy = "import time\nend = time.monotonic() + 30\nwhile time.monotonic() < end: pass"
                    for _ in range(3):
                        children.append(subprocess.Popen([sys.executable, "-I", "-c", busy], stdin=subprocess.DEVNULL))
                    report["status"] = "cpu"
                    publish(report)
                else:
                    report["status"] = "memory"
                    publish(report)
                    # Touch 1280 MiB in bounded chunks. Only a host-observed cgroup OOM counts.
                    pages = [b"x" * (4 << 20) for _ in range(PRESSURE_CHUNKS)]
                    report.update(status="memory-survived", chunks=len(pages))
                    publish(report)
                    raise RuntimeError("guest exceeded the expected 1024 MiB ceiling")
            raise RuntimeError("timed out waiting for the qualification controller")
    finally:
        for child in children:
            child.kill()
            child.wait(timeout=3)
        fifo.unlink()


def serve() -> None:
    inbound = bytearray()
    for line in sys.stdin:
        # The prompt carries the fingerprints for checking earlier ACP setup messages.
        inbound.extend(line.encode())
        if len(inbound) > 1 << 20:
            raise RuntimeError("unexpectedly large ACP transcript")
        message = json.loads(line)
        if "id" not in message:
            continue
        response: dict[str, Any] = {"jsonrpc": "2.0", "id": message["id"]}
        match message["method"]:
            case "initialize":
                response["result"] = {"protocolVersion": 1, "agentCapabilities": {}}
            case "session/new":
                response["result"] = {
                    "sessionId": "sandboxplex",
                    "modes": {"currentModeId": "default", "availableModes": [{"id": "default", "name": "default"}]},
                }
            case "session/prompt":
                workload(message["params"]["prompt"][0]["text"], bytes(inbound))
                print(
                    json.dumps(
                        {
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": "sandboxplex",
                                "update": {
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": {"type": "text", "text": "offline probe done"},
                                },
                            },
                        }
                    ),
                    flush=True,
                )
                response["result"] = {"stopReason": "end_turn"}
            case _:
                response["error"] = {"code": -32601, "message": "Method not found"}
        print(json.dumps(response), flush=True)


if __name__ == "__main__":
    if sys.argv[1:] == ["--version"]:
        print("sandboxplex-agent 1")
    elif sys.argv[1:2] == ["--control"]:
        control(sys.argv[2])
    else:
        serve()

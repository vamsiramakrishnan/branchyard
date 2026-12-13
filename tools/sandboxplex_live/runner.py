"""Opt-in managed Docker acceptance through the unmodified Branchyard scheduler."""

from __future__ import annotations

import json
import os
import platform
import re
import shutil
import signal
import subprocess
import sys
import time
from contextlib import contextmanager
from datetime import UTC, datetime
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Any

from qualify_aiplex import leaks, redact, sha256_file, wait_until

from . import guest
from .control import IDENTITY, Job, Stack, instant
from .docker import HEX, HOST, Cgroup, Docker

CASES = (
    "policy-and-provider-refusals",
    "concurrent-admission",
    "network-and-credentials",
    "cpu-throttling",
    "memory-oom",
    "orphan-deadline",
    "interrupted-cleanup",
    "restart-recovery",
    "capacity-reuse",
)
DEADLINE = 45


def empty(docker: Docker) -> None:
    # Require an exclusive disposable daemon. Never prune it or delete by mutable name.
    if docker.run("container", "ls", "--all", "--quiet", "--no-trunc"):
        raise RuntimeError("Expected an empty disposable daemon. Inspect docker ps -a on the local worker.")


def inventory(docker: Docker) -> set[str]:
    return set(docker.run("volume", "ls", "--quiet").splitlines())


def check_deadline(state: dict[str, Any], expires: float) -> float:
    if (
        state.get("Status") != "exited"
        or state.get("Running") is not False
        or state.get("OOMKilled") is not False
        or state.get("ExitCode") != 0
        or state.get("Error")
    ):
        raise RuntimeError("Expected PID 1 to exit cleanly without OOM or an external kill")
    delta = instant(state["FinishedAt"]) - expires
    if not -2.01 <= delta <= 2:
        raise RuntimeError(f"PID 1 exit differed from the absolute AIPlex deadline by {delta:.3f}s")
    return delta


@contextmanager
def watch(docker: Docker, path: Path):
    # Stream continuously. A retrospective query can lose early events to the daemon's rolling history.
    args = [
        str(docker.binary),
        "--host",
        HOST,
        "events",
        "--since",
        f"{time.time():.9f}",
        "--filter",
        "type=container",
        "--filter",
        "event=create",
        "--filter",
        "event=start",
        "--filter",
        "event=destroy",
        "--filter",
        "event=oom",
        "--format",
        "{{.Action}} {{.Actor.ID}} {{.TimeNano}}",
    ]
    with path.open("xb") as output:
        proc = subprocess.Popen(args, env=docker.env, stdout=output, stderr=subprocess.DEVNULL)
        try:
            yield proc
        finally:
            proc.terminate()
            try:
                proc.wait(timeout=5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait(timeout=5)


def verify_events(rows: list[str], turns: list[dict[str, Any]]) -> None:
    events = []
    for row in rows:
        action, rid, ns = row.split()
        if not re.fullmatch(HEX, rid) or not ns.isdecimal():
            raise RuntimeError("invalid Docker event identity or timestamp")
        events.append((action, rid, int(ns)))
    expected: list[tuple[str, str]] = []
    for turn in turns:
        rid = turn["lease"]["runtime_id"]
        expected.extend((action, rid) for action in ("create", "start", "destroy"))
        times = {action: ns for action, runtime, ns in events if runtime == rid}
        if (
            not times.get("create", 0) < times.get("start", 0) < times.get("destroy", 0)
            or times.get("create", 0) / 1e9 < instant(turn["lease"]["reserved_at"])
            or times.get("create", 0) / 1e9 > instant(turn["lease"]["activated_at"]) + 0.000001
            or times.get("start", 0) / 1e9 < instant(turn["lease"]["activated_at"])
            or times.get("destroy", 0) / 1e9 > instant(turn["settled_at"]) + 0.000001
            or ("oom" in times and "memory_events_delta" not in turn)
        ):
            raise RuntimeError(f"{rid}: expected reserve, create, activate, start, destroy, settle in that order")
        turn["docker_events_ns"] = times
    if [(action, rid) for action, rid, _ in events if action != "oom"] != expected:
        raise RuntimeError(
            "missing, duplicate or unexpected Docker lifecycle events, including a possible denied launch"
        )


def report(docker: Docker, job: Job, rid: str, status: str) -> dict[str, Any]:
    def read() -> dict[str, Any] | None:
        if job.process.poll() is not None:
            job.finish()
            raise RuntimeError(f"{job.name} ended before the guest acknowledged {status}")
        if not docker.inspect(rid)["State"]["Running"]:
            return None  # AIPlex activation precedes container start.
        text = docker.run(
            "container", "exec", rid, "sh", "-c", 'if test -f "$1"; then cat "$1"; fi', "probe", str(guest.REPORT)
        )
        if not text:
            return None
        data = json.loads(text)
        guest.validate_report(data, job.nonce)
        return data if data["status"] == status else None

    data = wait_until(read, min(60, job.lifetime), interval=0.5)
    if not data:
        raise RuntimeError(f"{job.name}: no guest {status} acknowledgement from {rid}. Check image tools and ACP.")
    return data


def action(docker: Docker, rid: str, command: str) -> None:
    docker.run("container", "exec", rid, guest.AGENT, "--control", command)


def observe(stack: Stack, docker: Docker, record: dict[str, Any], job: Job) -> tuple[dict[str, Any], Cgroup]:
    lease = stack.active(job)
    if any(earlier["lease"][k] == lease[k] for earlier in record["turns"] for k in ("id", "runtime_id", "attempt_id")):
        raise RuntimeError("new launch reused a previous attempt, reservation or container")
    turn = {
        "name": job.name,
        "lease": {
            k: lease[k]
            for k in (
                *IDENTITY,
                "reserved_at",
                "cpu_millis",
                "memory_mib",
                "image_digest",
                "egress_digest",
                "lifetime_seconds",
            )
        },
    }
    record["turns"].append(turn)
    rid = lease["runtime_id"]
    observed = report(docker, job, rid, "ready")
    info, group = docker.verify(lease, [stack.token.reveal(), str(stack.credential)])
    if observed["kernel"] != info["kernel"] or info["runtime_id"] != rid:
        raise RuntimeError("Docker observer and ACP guest disagree on runtime")
    turn.update(guest=observed, docker=info)
    stack.held(lease)
    return turn, group


def settled(stack: Stack, docker: Docker, job: Job, turn: dict[str, Any]) -> None:
    docker.verify_removed(turn["lease"]["runtime_id"], turn["docker"]["volumes"])
    turn.update(stack.released(job, turn["lease"]), container_absent=True, volumes_absent=True)
    empty(docker)


def fault(stack: Stack, docker: Docker, record: dict[str, Any]) -> None:
    owner = stack.repos[0]
    job = stack.launch(owner, "orphan", lifetime=DEADLINE)
    turn, _ = observe(stack, docker, record, job)
    lease = turn["lease"]
    rid = lease["runtime_id"]
    expires = instant(lease["expires_at"])
    if expires - time.time() < 10:
        raise RuntimeError("too little time left to distinguish scheduler death from the allocation deadline")
    job.interrupt()
    if not docker.inspect(rid)["State"]["Running"]:
        raise RuntimeError("container exited with the scheduler before testing its independent deadline")
    turn["scheduler_killed_at"] = datetime.now(UTC).isoformat()
    stack.refused("owner-gone", lease)

    def exited() -> dict[str, Any] | None:
        state = docker.inspect(rid)["State"]
        return None if state["Running"] else state

    state = wait_until(exited, max(0, expires - time.time()) + 5, interval=0.4)
    if not state:
        raise RuntimeError(f"{rid}: runtime still running after AIPlex deadline")
    turn.update(exit_delta_seconds=check_deadline(state, expires), finished_at=state["FinishedAt"])
    if not wait_until(lambda: time.time() >= expires, 4):
        raise RuntimeError("host clock did not reach the recorded deadline")
    stack.refused("elapsed", lease)
    record["passed"].append("orphan-deadline")

    # A fresh Yard automatically reaps. Withhold only its credential so the real
    # provider can remove the allocation but cannot report destruction to AIPlex.
    record["stage"] = "interrupted-cleanup"
    service_id = stack.interrupt_settlement(owner)
    docker.verify_removed(rid, turn["docker"]["volumes"])
    stack.refused("unsettled", lease)
    turn["refusals_http_429"] = ["scheduler-dead", "expired", "removed-but-unsettled"]
    record["passed"].append("interrupted-cleanup")
    record["stage"] = "restart-recovery"
    stack.recover(owner, service_id)
    turn["recovered_service_id"] = service_id
    settled(stack, docker, job, turn)
    record["passed"].append("restart-recovery")


def scenarios(stack: Stack, docker: Docker, record: dict[str, Any]) -> None:
    east, west = stack.repos
    passed = record["passed"]
    record["stage"] = "policy-and-provider-refusals"
    record["denied_profiles"] = stack.boundaries()
    stack.launch(east, "no-policy").finish(refusal="policy denied (HTTP 403)")
    empty(docker)
    record["policy"] = stack.policy()
    passed.append("policy-and-provider-refusals")
    record["stage"] = "concurrent-admission"
    job = stack.race()
    turn, group = observe(stack, docker, record, job)
    turn["contender_http_status"] = 429
    passed.extend(["concurrent-admission", "network-and-credentials"])
    rid = turn["lease"]["runtime_id"]
    record["stage"] = "cpu-throttling"
    action(docker, rid, "cpu")
    report(docker, job, rid, "cpu")
    turn["cpu"] = group.cpu()
    action(docker, rid, "finish")
    job.finish()
    settled(stack, docker, job, turn)
    passed.append("cpu-throttling")

    record["stage"] = "memory-oom"
    job = stack.launch(west, "memory")
    turn, group = observe(stack, docker, record, job)
    turn["memory_events_delta"] = group.oom(lambda: action(docker, turn["lease"]["runtime_id"], "memory"))
    job.finish(failed=True)
    settled(stack, docker, job, turn)
    passed.append("memory-oom")
    record["stage"] = "orphan-deadline"
    fault(stack, docker, record)

    record["stage"] = "capacity-reuse"
    job = stack.launch(west, "readmit")
    turn, _ = observe(stack, docker, record, job)
    action(docker, turn["lease"]["runtime_id"], "finish")
    job.finish()
    settled(stack, docker, job, turn)
    passed.append("capacity-reuse")


def exercise(stack: Stack, docker: Docker, record: dict[str, Any]) -> None:
    record["stage"] = "start-local-issuer"
    events = stack.root / "events"
    volumes = inventory(docker)
    try:
        stack.start()
        with watch(docker, events) as monitor:
            scenarios(stack, docker, record)
            record["stage"] = "verify-docker-events"
            if not wait_until(lambda: events.read_text().count("destroy ") >= 4, 5) or monitor.poll() is not None:
                raise RuntimeError("missing Docker event stream or incomplete destruction history")
            verify_events(events.read_text().splitlines(), record["turns"])
            if tuple(record["passed"]) != CASES or len(record["turns"]) != 4:
                raise RuntimeError("incomplete or duplicate live qualification")
    finally:
        record["cleanup_errors"] = stack.close()
        try:
            # Compare the whole inventory even when a failed first probe never captured mount IDs.
            current = inventory(docker)
            record["volume_inventory_restored"] = current == volumes
            if current != volumes:
                record["cleanup_errors"].append(
                    f"volume inventory drift: {len(current - volumes)} extra, {len(volumes - current)} missing"
                )
            empty(docker)
            for turn in record["turns"]:
                if "docker" in turn:
                    docker.verify_removed(turn["lease"]["runtime_id"], turn["docker"]["volumes"])
        except Exception as error:
            record["cleanup_errors"].append(str(error))
    if record["cleanup_errors"]:
        raise RuntimeError("cleanup verification failed, inspect cleanup_errors and discard the disposable worker")


def prerequisites(api: Path, by: Path, image: str) -> list[str]:
    missing = []
    if platform.system() != "Linux":
        missing.append("Linux")
    for label, path in (("--aiplex", api), ("--by", by)):
        if not path.is_file() or not os.access(path, os.X_OK):
            missing.append(f"executable {label}")
    for name in ("git", "tar", "docker"):
        if not shutil.which(name, path=os.defpath):
            missing.append(f"{name} on the system PATH")
    if not Path("/var/run/docker.sock").is_socket():
        missing.append("/var/run/docker.sock with Docker and runsc")
    if not Path("/sys/fs/cgroup/cgroup.controllers").is_file():
        missing.append("cgroup v2")
    if not re.fullmatch(r"[a-z0-9][a-z0-9_./:-]*@sha256:" + HEX, image):
        missing.append("--image repository@sha256:<64 lowercase hex>")
    return missing


def interrupted(signum: int, frame: object) -> None:
    raise KeyboardInterrupt


def qualify(api: Path, by: Path, image: str, out: Path, *, execute: bool) -> int:
    """A preflight or partial result can never stand in for a successful runtime qualification."""
    record: dict[str, Any] = {
        "profile": "managed-docker-runsc",
        "requested": "run" if execute else "preflight",
        "status": "failed",
        "live": False,
        "stage": "prerequisites",
        "started_at": datetime.now(UTC).isoformat(),
        "host_kernel": platform.release(),
        "passed": [],
        "turns": [],
        "harness": "offline-acp",
    }
    stack = None
    code = 2
    with out.open("x") as stream:
        previous = signal.signal(signal.SIGTERM, interrupted)
        try:
            record["missing"] = prerequisites(api, by, image)
            if record["missing"]:
                raise RuntimeError("missing " + ", ".join(record["missing"]))
            binaries = {"aiplex": api, "by": by, "docker": Path(shutil.which("docker", path=os.defpath) or "")}
            record["binary_sha256"] = {key: sha256_file(path) for key, path in binaries.items()}
            with TemporaryDirectory(prefix="sandboxplex-live-") as tmp:
                stack = Stack(Path(tmp).resolve(), api, by, image)
                docker = Docker(binaries["docker"], stack.env, image)
                record["host"] = docker.preflight()
                empty(docker)
                record["versions"] = {
                    name: stack.command(binaries[name], flag).splitlines()[0]
                    for name, flag in (("aiplex", "version"), ("by", "--version"))
                }
                if execute:
                    code = 1
                    exercise(stack, docker, record)
                    if docker.preflight() != record["host"]:
                        raise RuntimeError("runtime or image changed during qualification")
            if any(sha256_file(path) != record["binary_sha256"][key] for key, path in binaries.items()):
                raise RuntimeError("a binary changed during qualification")
            record.update(status="passed" if execute else "ready", live=execute, stage="complete")
            code = 0
        except KeyboardInterrupt:
            code = 130
            record["failure"] = "interrupted, verify worker disposal"
        except Exception as exc:
            record["failure"] = f"{type(exc).__name__}: {exc}"
        finally:
            signal.signal(signal.SIGTERM, previous)
        record["finished_at"] = datetime.now(UTC).isoformat()
        tokens = [stack.token] if stack else []
        data = json.dumps(record, indent=2)
        if leaks(data, tokens):
            code = 1
            record.update(live=False, status="failed", failure="credential detected in evidence")
            data = redact(json.dumps(record, indent=2), tokens)
        stream.write(data + "\n")
        print(
            redact(f"{record['stage']}: {record.get('failure', record['status'])}", tokens),
            file=sys.stderr if code else sys.stdout,
        )
    return code

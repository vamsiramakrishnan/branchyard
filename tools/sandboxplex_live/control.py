"""Two independent local schedulers, one disposable AIPlex development tenant."""

from __future__ import annotations

import hashlib
import json
import os
import re
import secrets
import signal
import subprocess
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path
from typing import Any

from qualify_aiplex import Secret, hermetic_env, leaks, parse_dev_env, redact, token_digests, wait_until

from . import guest

EGRESS = "sha256:" + hashlib.sha256(b"none").hexdigest()
TOKEN_FILE = "BRANCHYARD_SANDBOXPLEX_TOKEN_FILE"
TTL = 180
DENIED = "SandboxPlex requires a network-denied gVisor"
IDENTITY = ("id", "generation", "attempt_id", "runtime_id", "actor", "activated_at", "expires_at")


def instant(stamp: str) -> float:
    value = datetime.fromisoformat(stamp)
    if value.tzinfo is None:
        raise RuntimeError("timestamp missing UTC offset")
    return value.timestamp()


def verify_active(lease: dict[str, Any], image: str, lifetime: int) -> None:
    required = {
        "provider": "container",
        "image_digest": image.split("@")[1],
        "egress_digest": EGRESS,
        "cpu_millis": 1000,
        "memory_mib": 1024,
        "lifetime_seconds": lifetime,
        "state": "active",
    }
    if (
        any(lease.get(k) != v for k, v in required.items())
        or any(not lease.get(k) for k in IDENTITY)
        or not re.fullmatch("sbx-[0-9a-f]{64}", lease["id"])
        or not re.fullmatch("[0-9a-f]{64}", lease["runtime_id"])
        or type(lease["generation"]) is not int
        or lease["generation"] < 1
        or lease.get("receipt")
        or lease.get("settled_at")
        or not instant(lease["reserved_at"]) <= instant(lease["activated_at"]) < instant(lease["expires_at"])
        or abs(instant(lease["expires_at"]) - instant(lease["reserved_at"]) - lifetime) > 0.01
    ):
        raise RuntimeError("active grant differs from requested runtime, limits, image, network or lifetime")


def verify_release(active: dict[str, Any], final: dict[str, Any], reference: dict[str, Any]) -> None:
    receipt = {"id": active["id"], "outcome": "destroyed", "runtime_id": active["runtime_id"]}
    if (
        final.get("state") != "settled"
        or final.get("receipt") != receipt
        or any(final.get(k) != active[k] for k in IDENTITY)
        or any(reference.get(k) != active[k] for k in ("id", "generation"))
        or not final.get("settled_at")
        or instant(final["settled_at"]) < instant(active["activated_at"])
    ):
        raise RuntimeError("branch, original grant and final destruction receipt do not agree")


@dataclass
class Job:
    repo: Path
    name: str
    nonce: str
    lifetime: int
    process: subprocess.Popen[bytes]
    log: Path
    token: Secret

    def finish(self, *, refusal: str = "", failed: bool = False, timeout: int = 90) -> None:
        try:
            status = self.process.wait(timeout=timeout)
        except subprocess.TimeoutExpired:
            raise RuntimeError(f"{self.name}: scheduler did not exit in {timeout}s") from None
        output = self.log.read_text(errors="replace")
        if leaks(output, [self.token]):
            raise RuntimeError(f"{self.name}: credential in scheduler output")
        if status < 0 or (status != 0) != bool(refusal or failed) or refusal not in output:
            want = refusal or ("a failed turn" if failed else "success")
            raise RuntimeError(f"{self.name}: expected {want}, got exit {status}: {output[-700:]}")

    def interrupt(self) -> None:
        if self.process.poll() is not None:
            raise RuntimeError(f"{self.name}: scheduler exited before fault injection")
        self.process.kill()
        if self.process.wait(timeout=10) != -signal.SIGKILL:
            raise RuntimeError(f"{self.name}: did not observe scheduler SIGKILL")


class Stack:
    def __init__(self, root: Path, api: Path, by: Path, image: str, path: str = os.defpath):
        self.root, self.api, self.by, self.image = root, api, by, image
        self.repos = [root / "east", root / "west"]
        self.jobs: list[Job] = []
        self.configured = False
        self.token = Secret("")
        self.credential = root / "scheduler-token"
        self.home = root / "admin"
        self.home.mkdir()
        self.admin = hermetic_env({"PATH": os.defpath}, self.home, self.home / "config", root)
        home = root / "scheduler"
        home.mkdir()
        self.env = hermetic_env({"PATH": path}, home, home / "user.toml", root)

    def scheduler(self, repo: Path) -> dict[str, str]:
        return dict(self.env, BRANCHYARD_REGISTRY=str(repo / ".branchyard/registry.db"))

    def command(self, *args: str | Path, repo: Path | None = None, missing: bool = False) -> str:
        env = self.scheduler(repo) if repo else self.admin
        if missing:
            env[TOKEN_FILE] = str(self.root / "absent")
        try:
            result = subprocess.run(
                args,
                cwd=repo or self.root,
                env=env,
                stdin=subprocess.DEVNULL,
                text=True,
                capture_output=True,
                timeout=90,
            )
        except subprocess.TimeoutExpired:
            raise RuntimeError(f"{args[:2]} exceeded 90s") from None
        dev = args[:2] == (self.api, "dev")
        output = result.stdout + result.stderr
        if not dev and leaks(output, [self.token]):
            raise RuntimeError(f"{args[:2]}: credential in command output")
        if result.returncode:
            detail = "check local AIPlex dev prerequisites" if dev else redact(output, [self.token])[-600:]
            raise RuntimeError(f"{args[:2]} exited {result.returncode}: {detail}")
        return result.stdout

    def start(self) -> None:
        for repo in self.repos:
            repo.mkdir()
            self.command("git", "init", "-q", "-b", "main", repo=repo)
            self.command(
                "git",
                "-c",
                "user.email=ci@example.test",
                "-c",
                "user.name=CI",
                "commit",
                "--allow-empty",
                "-qm",
                "start",
                repo=repo,
            )
        self.command(self.api, "dev", "--detach", "--no-console", "--port", "0")
        dev = parse_dev_env(self.command(self.api, "dev", "env"))
        if not dev.get("AIPLEX_TOKEN") or not re.fullmatch(r"http://127\.0\.0\.1:\d+", dev.get("AIPLEX_URL", "")):
            raise RuntimeError("expected loopback dev origin and local credential")
        self.token = Secret(dev["AIPLEX_TOKEN"])
        self.credential.touch(mode=0o600, exist_ok=False)
        self.credential.write_text(self.token.reveal())
        self.env.update(
            BRANCHYARD_SANDBOXPLEX_URL=dev["AIPLEX_URL"], BRANCHYARD_SANDBOXPLEX_TOKEN_FILE=str(self.credential)
        )

    def policy(self) -> dict[str, Any]:
        # Enough CPU and memory for both. Only the slot count can cause the 429.
        spec = {
            "providers": ["container"],
            "max_concurrent": 1,
            "max_cpu_millis": 4000,
            "max_memory_mib": 4096,
            "max_lifetime_seconds": TTL,
            "image_digests": [self.image.split("@")[1]],
            "egress_digests": [EGRESS],
        }
        policy = self.root / "policy.json"
        policy.write_text(json.dumps(spec))
        self.command(self.api, "sandboxes", "policy", "apply", "-f", policy, "--expected-revision", "0")
        self.configured = True
        self.idle()
        return spec

    def leases(self) -> list[dict[str, Any]]:
        return json.loads(self.command(self.api, "sandboxes", "list", "-o", "json"))["leases"]

    def idle(self) -> None:
        if self.leases() != []:
            raise RuntimeError("outstanding reservations in the disposable tenant")

    def launch(self, repo: Path, name: str, *, lifetime: int = TTL, provider: list[str] | None = None) -> Job:
        nonce = secrets.token_hex(16)
        digest = token_digests(self.token.reveal())
        profile = provider or ["container", "--image", self.image, "--cpus", "1", "--memory", "1024"]
        args = [
            str(self.by),
            "run",
            "--provider",
            *profile,
            "--harness",
            "gemini-cli",
            "--command",
            guest.AGENT,
            "--name",
            name,
            "--yes",
            "--",
            f"SANDBOXPLEX {nonce} {digest} {self.credential}",
        ]
        env = dict(self.scheduler(repo), BRANCHYARD_SANDBOXPLEX_LIFETIME_SECONDS=str(lifetime))
        log = self.root / f"{name}.log"
        with log.open("xb") as output:
            proc = subprocess.Popen(
                args,
                cwd=repo,
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=output,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            )
        job = Job(repo, name, nonce, lifetime, proc, log, self.token)
        self.jobs.append(job)
        return job

    def boundaries(self) -> list[str]:
        profiles = {
            "runc": ["container", "--image", self.image, "--sandbox-runtime", "runc"],
            "unrestricted": ["container", "--image", self.image, "--sandbox-network", "unrestricted"],
            "microsandbox": ["microsandbox", "--image", self.image],
            "substrate": [
                "substrate",
                "--substrate-endpoint",
                "https://127.0.0.1:1",
                "--substrate-router",
                "https://127.0.0.1:1",
                "--substrate-template",
                "offline",
                "--substrate-key",
                "/dev/null",
                "--substrate-api-token-file",
                "/dev/null",
            ],
        }
        for name, args in profiles.items():
            self.launch(self.repos[0], f"deny-{name}", provider=args).finish(refusal=DENIED)
        return list(profiles)

    def race(self) -> Job:
        # No polling or lease observation between starting the two independent schedulers.
        jobs = [self.launch(repo, f"race-{repo.name}") for repo in self.repos]
        loser = wait_until(lambda: next((j for j in jobs if j.process.poll() is not None), None), 60)
        if not loser:
            raise RuntimeError("neither competing scheduler was denied within 60s")
        loser.finish(refusal="capacity exhausted (HTTP 429)")
        return next(j for j in jobs if j is not loser)

    def active(self, job: Job) -> dict[str, Any]:
        def probe() -> dict[str, Any] | None:
            if job.process.poll() is not None:
                job.finish()
                raise RuntimeError(f"{job.name}: exited without a running guest")
            rows = self.leases()
            if len(rows) > 1:
                raise RuntimeError("two concurrent leases against a single slot")
            return rows[0] if rows and rows[0]["state"] == "active" else None

        lease = wait_until(probe, 60)
        if not lease:
            raise RuntimeError(f"{job.name}: no active reservation within 60s")
        verify_active(lease, self.image, job.lifetime)
        return lease

    def held(self, active: dict[str, Any]) -> None:
        rows = self.leases()
        if len(rows) != 1 or rows[0]["state"] != "active" or any(rows[0][k] != active[k] for k in IDENTITY):
            raise RuntimeError("original active lease lost or replaced before verified settlement")

    def refused(self, name: str, active: dict[str, Any]) -> None:
        self.held(active)
        self.launch(self.repos[1], name).finish(refusal="capacity exhausted (HTTP 429)")
        self.held(active)

    def gc(self, repo: Path, *, missing: bool = False) -> list[dict[str, Any]]:
        return json.loads(self.command(self.by, "services", "gc", "--json", repo=repo, missing=missing))["reaped"]

    def interrupt_settlement(self, repo: Path) -> str:
        rows = self.gc(repo, missing=True)
        failed = [r for r in rows if r["kind"] == "sandbox" and r["outcome"] == "failed"]
        if len(failed) != 1 or TOKEN_FILE not in failed[0]["detail"]:
            raise RuntimeError("expected a failed sandbox reclaim caused by the missing scheduler credential")
        return failed[0]["id"]

    def recover(self, repo: Path, service_id: str) -> None:
        rows = self.gc(repo)
        if not any(r["id"] == service_id and r["kind"] == "sandbox" and r["outcome"] == "reclaimed" for r in rows):
            raise RuntimeError("fresh scheduler failed to reclaim the original service with the restored credential")

    def released(self, job: Job, active: dict[str, Any]) -> dict[str, Any]:
        self.idle()  # Opening the yard for explain can itself recover a crashed service.
        final = json.loads(self.command(self.api, "sandboxes", "get", active["id"], "-o", "json"))
        branch = json.loads(self.command(self.by, "explain", job.name, "--json", repo=job.repo))
        verify_release(active, final, branch["launches"][0]["lease"])
        return {"receipt": final["receipt"], "settled_at": final["settled_at"]}

    def close(self) -> list[str]:
        errors = []
        for job in self.jobs:
            try:
                if job.process.poll() is None:
                    job.interrupt()
                if leaks(job.log.read_text(errors="replace"), [self.token]):
                    errors.append(f"{job.name}: credential in captured output")
            except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
                errors.append(str(exc))
        if self.token.reveal():
            for repo in self.repos:
                try:
                    self.gc(repo)
                except Exception as exc:
                    errors.append(f"gc {repo.name}: {exc}")
            try:
                if self.configured:
                    self.idle()
            except Exception as exc:
                errors.append(str(exc))
        try:
            self.command(self.api, "dev", "stop")
        except Exception as exc:
            errors.append(str(exc))
        return errors

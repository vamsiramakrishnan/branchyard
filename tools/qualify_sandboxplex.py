"""Exercise Branchyard and a real local AIPlex with a simulated container and harness."""

from __future__ import annotations

import argparse
import json
import os
import shutil
import subprocess
from pathlib import Path
from tempfile import TemporaryDirectory

from qualify_aiplex import hermetic_env, parse_dev_env

ROOT = Path(__file__).resolve().parents[1]


def qualify(root: Path, api: Path, by: Path, agent: Path) -> None:
    home, repo, bin_dir = root / "home", root / "repo", root / "bin"
    for directory in (home, repo, bin_dir):
        directory.mkdir()
    env = hermetic_env({"PATH": os.defpath}, home, home / "user.toml", root)
    docker = bin_dir / "docker"
    docker.symlink_to(ROOT / "crates/branchyard/tests/fixtures/native-docker")
    env["PATH"] = f"{bin_dir}:{os.defpath}"
    if shutil.which("docker", path=env["PATH"]) != str(docker):
        raise RuntimeError("Docker fixture unavailable")
    harness = bin_dir / "fake-acp-agent"
    shutil.copyfile(agent, harness)
    harness.chmod(0o700)
    token = ""

    def run(*args: str | Path, refuse: bool = False) -> str:
        result = subprocess.run(args, env=env, cwd=repo, text=True, capture_output=True, timeout=90)
        if (result.returncode == 0) == refuse:
            error = result.stderr + result.stdout
            if args[:2] == (api, "dev"):
                error = "See the local AIPlex development server status"
            elif token:
                error = error.replace(token, "[redacted]")
            raise RuntimeError(f"{args[:2]} exited {result.returncode}: {error[-1200:]}")
        return result.stderr + result.stdout if refuse else result.stdout

    run("git", "init", "-q", "-b", "main")
    run("git", "-c", "user.email=ci@example.test", "-c", "user.name=CI", "commit", "--allow-empty", "-qm", "start")
    try:
        run(api, "dev", "--detach", "--no-console", "--port", "0")
        dev = parse_dev_env(run(api, "dev", "env"))
        token = dev["AIPLEX_TOKEN"]
        credential = root / "scheduler"
        credential.touch(mode=0o600)
        credential.write_text(token)
        env.update(
            BRANCHYARD_REGISTRY=str(repo / ".branchyard/registry.db"),
            BRANCHYARD_SANDBOXPLEX_TOKEN_FILE=str(credential),
            BRANCHYARD_SANDBOXPLEX_URL=dev["AIPLEX_URL"],
        )
        image = "example.test/runtime@sha256:" + "a" * 64

        def task(name: str, refuse: bool) -> str:
            return run(
                by,
                "run",
                "--provider",
                "container",
                "--image",
                image,
                "--harness",
                "gemini-cli",
                "--command",
                harness,
                "--name",
                name,
                "--yes",
                "--",
                "WRITE result.txt=ok",
                refuse=refuse,
            )

        denied = task("no-policy", True)
        calls = bin_dir / "calls.jsonl"

        def creation_count() -> int:
            if not calls.exists():
                return 0
            return sum(json.loads(line)[2:4] == ["container", "create"] for line in calls.read_text().splitlines())

        if "SandboxPlex" not in denied or "HTTP 403" not in denied or creation_count() != 0:
            raise RuntimeError("Expected a refusal before creation: " + denied.replace(token, "[redacted]")[-600:])
        print("PASS  missing policy prevented creation")
        policy = root / "policy.json"
        policy.write_text(
            json.dumps(
                {
                    "providers": ["container"],
                    "max_concurrent": 1,
                    "max_cpu_millis": 4000,
                    "max_memory_mib": 8192,
                    "max_lifetime_seconds": 900,
                }
            )
        )
        run(api, "sandboxes", "policy", "apply", "-f", policy, "--expected-revision", "0")
        task("managed", False)
        result = json.loads(run(by, "explain", "managed", "--json"))
        lease = result["launches"][0]["lease"]
        final = json.loads(run(api, "sandboxes", "get", lease["id"], "-o", "json"))
        if final["state"] != "settled" or final["receipt"]["outcome"] != "destroyed" or not final["activated_at"]:
            raise RuntimeError("Expected activation and a destruction receipt")
        if final["generation"] != lease["generation"] or final["runtime_id"] != final["receipt"]["runtime_id"]:
            raise RuntimeError("Branch and reservation identify different executions")
        if json.loads(run(api, "sandboxes", "list", "-o", "json"))["leases"]:
            raise RuntimeError("Slot not returned")
        if token in calls.read_text() + json.dumps(result):
            raise RuntimeError("Credential appeared in runtime arguments or branch explanation")
        print("PASS  simulated Docker launch, activation, branch lookup, verified removal and capacity return")

        fault = bin_dir / "fail-destroy"
        fault.touch()
        task("interrupted", False)
        held = json.loads(run(api, "sandboxes", "list", "-o", "json"))["leases"]
        if len(held) != 1 or held[0]["id"] == lease["id"] or not held[0]["runtime_id"]:
            raise RuntimeError("Failed cleanup must retain the new allocation")
        rejected = task("occupied", True)
        if "HTTP 429" not in rejected or creation_count() != 2:
            raise RuntimeError("Another container could start despite the unresolved reservation")
        fault.unlink()
        run(by, "services", "gc")
        recovered = json.loads(run(api, "sandboxes", "get", held[0]["id"], "-o", "json"))
        if recovered["state"] != "settled" or recovered["receipt"]["outcome"] != "destroyed":
            raise RuntimeError("A fresh process did not reclaim the interrupted allocation")
        if json.loads(run(api, "sandboxes", "list", "-o", "json"))["leases"] or creation_count() != 2:
            raise RuntimeError("Recovery left a reservation or repeated a launch")
        print("PASS  failed cleanup kept the slot occupied until a fresh process confirmed removal")
    finally:
        run(api, "dev", "stop")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--aiplex", type=Path, required=True)
    parser.add_argument("--by", type=Path, default=ROOT / "target/debug/by")
    parser.add_argument("--agent", type=Path, default=ROOT / "target/debug/fake-acp-agent")
    args = parser.parse_args()
    with TemporaryDirectory(prefix="sandboxplex-") as tmp:
        qualify(Path(tmp), args.aiplex.resolve(), args.by.resolve(), args.agent.resolve())


if __name__ == "__main__":
    main()

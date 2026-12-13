"""Exercise Branchyard with local AIPlex. Default to fixtures. Opt in to Docker/gVisor on a disposable worker."""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
from datetime import datetime
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Any

from qualify_aiplex import hermetic_env, parse_dev_env, sha256_file

ROOT = Path(__file__).resolve().parents[1]
COMPATIBILITY = ("deny-without-policy", "managed-turn", "cleanup-recovery")
EXTENDED = (*COMPATIBILITY, "kubernetes", "shared-storage", "delegation")


def verify_cases(completed: list[str], *, extended: bool) -> None:
    """An early return, duplicate check or skipped case must fail the selected profile."""
    expected = EXTENDED if extended else COMPATIBILITY
    if tuple(completed) != expected:
        raise RuntimeError(f"Expected SandboxPlex scenarios {expected}, got {completed}")


def build_native_test() -> Path:
    """Use Cargo's artifact report so a stale test binary can never be selected."""
    result = subprocess.run(
        [
            "cargo",
            "test",
            "--locked",
            "--offline",
            "-p",
            "branchyard",
            "--test",
            "native",
            "--no-run",
            "--message-format=json-render-diagnostics",
        ],
        cwd=ROOT,
        check=True,
        stdout=subprocess.PIPE,
        text=True,
        timeout=1800,
    )
    for line in result.stdout.splitlines():
        artifact = json.loads(line)
        target = artifact.get("target", {})
        if (
            artifact["reason"] == "compiler-artifact"
            and target.get("name") == "native"
            and target.get("kind") == ["test"]
            and artifact.get("executable")
        ):
            return Path(artifact["executable"])
    raise RuntimeError("Cargo did not produce the native integration test")


def check_pair(parent: dict[str, Any], child: dict[str, Any]) -> None:
    """Require both runtime identities, the exact grant and independent teardown evidence."""

    def instant(text: str) -> datetime:
        return datetime.fromisoformat(text.replace("Z", "+00:00"))

    inherited = ("actor", "provider", "image_digest", "egress_digest", "cpu_millis", "memory_mib")
    if (
        child["id"] == parent["id"]
        or child["attempt_id"] == parent["attempt_id"]
        or any(not parent[field] or parent[field] != child[field] for field in inherited)
        or child["parent_id"] != parent["id"]
        or child["parent_generation"] != parent["generation"]
        or child["runtime_id"] == parent["runtime_id"]
        or child["lifetime_seconds"] >= parent["lifetime_seconds"]
        or instant(child["expires_at"]) > instant(parent["expires_at"])
        or instant(child["reserved_at"]) < instant(parent["activated_at"])
        or instant(child["settled_at"]) > instant(parent["settled_at"])
        or any(
            lease["state"] != "settled"
            or not lease["activated_at"]
            or not instant(lease["reserved_at"]) <= instant(lease["activated_at"]) <= instant(lease["settled_at"])
            or lease["storage_mib"] != 128
            # These fixtures never measure storage or CPU usage.
            or lease["receipt"] != {"id": lease["id"], "outcome": "destroyed", "runtime_id": lease["runtime_id"]}
            for lease in (parent, child)
        )
    ):
        raise RuntimeError("Delegated reservations lost their parent, shared budget or destruction evidence")


def qualify(root: Path, api: Path, by: Path, agent: Path, *, native_test: Path | None = None) -> list[str]:
    completed: list[str] = []

    def passed(case: str, description: str) -> None:
        completed.append(case)
        print(f"PASS  {description}")

    home, repo, bin_dir = root / "home", root / "repo", root / "bin"
    for directory in (home, repo, bin_dir):
        directory.mkdir()
    env = hermetic_env({"PATH": os.defpath}, home, home / "user.toml", root)
    docker = bin_dir / "docker"
    docker.symlink_to(ROOT / "crates/branchyard/tests/fixtures/native-docker")
    env["PATH"] = f"{bin_dir}:{os.defpath}"
    if shutil.which("docker", path=env["PATH"]) != str(docker):
        raise RuntimeError("Docker fixture unavailable")
    kubectl = bin_dir / "kubectl"
    kubectl.symlink_to(ROOT / "crates/branchyard/tests/fixtures/native-kubectl")
    if shutil.which("kubectl", path=env["PATH"]) != str(kubectl):
        raise RuntimeError("Kubernetes fixture unavailable")
    harness = bin_dir / "fake-acp-agent"
    shutil.copyfile(agent, harness)
    harness.chmod(0o700)
    token = ""

    def run(*args: str | Path, refuse: bool = False) -> str:
        result = subprocess.run(args, env=env, cwd=repo, text=True, capture_output=True, timeout=180)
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

        def task(name: str, refuse: bool, *, kube: bool = False) -> str:
            provider = (
                ["agent-sandbox", "--kube-context", "test-context", "--kube-namespace", "branchyard-gvisor"]
                if kube
                else ["container"]
            )
            return run(
                by,
                "run",
                "--provider",
                *provider,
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
            commands = (json.loads(line) for line in calls.read_text().splitlines())
            return sum(isinstance(args, list) and args[2:4] == ["container", "create"] for args in commands)

        if "SandboxPlex" not in denied or "HTTP 403" not in denied or creation_count() != 0:
            raise RuntimeError("Expected a refusal before creation: " + denied.replace(token, "[redacted]")[-600:])
        passed("deny-without-policy", "missing policy prevented creation")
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
        passed(
            "managed-turn", "simulated Docker launch, activation, branch lookup, verified removal and capacity return"
        )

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
        passed("cleanup-recovery", "failed cleanup kept the slot occupied until a fresh process confirmed removal")
        if native_test is None:
            return completed

        # Four slots and ample CPU/memory isolate the storage refusal below.
        limits = json.loads(policy.read_text())
        limits.update(providers=["container", "agent-sandbox"], max_concurrent=4, max_storage_mib=256)
        policy.write_text(json.dumps(limits))
        run(api, "sandboxes", "policy", "apply", "-f", policy, "--expected-revision", "1")
        if "HTTP 403" not in task("missing-storage", True) or creation_count() != 2:
            raise RuntimeError("An uncapped worker could launch under a capped policy")
        env["BRANCHYARD_SANDBOXPLEX_STORAGE_MIB"] = "128"
        fault.touch()
        task("kube", False, kube=True)
        branch = json.loads(run(by, "explain", "kube", "--json"))
        reference = branch["launches"][0]["lease"]
        held = json.loads(run(api, "sandboxes", "list", "-o", "json"))["leases"]
        if (
            len(held) != 1
            or held[0]["id"] != reference["id"]
            or held[0]["generation"] != reference["generation"]
            or held[0]["provider"] != "agent-sandbox"
            or held[0]["storage_mib"] != 128
            or held[0]["runtime_id"] != "pod-uid"
            or held[0]["state"] != "active"
        ):
            raise RuntimeError("Lost the Kubernetes storage hold or Pod identity during failed teardown")
        pod = next(
            obj
            for key, obj in json.loads((bin_dir / "state.json").read_text())["objects"].items()
            if key.startswith("pod/")
        )
        spec = pod["spec"]
        resources = spec["containers"][0]["resources"]
        if (
            not 0 < spec["activeDeadlineSeconds"] <= 900
            or any(resources[side]["ephemeral-storage"] != "128Mi" for side in ("requests", "limits"))
            or token in calls.read_text() + json.dumps(branch)
        ):
            raise RuntimeError("Pod limits, lifetime or scheduler credential boundary failed")
        passed("kubernetes", "simulated Kubernetes Pod UID, storage request and limit, deadline and retained hold")

        env["BRANCHYARD_SANDBOXPLEX_STORAGE_MIB"] = "129"
        if "HTTP 429" not in task("over-storage", True) or creation_count() != 2:
            raise RuntimeError("A container could exceed the shared storage budget by one MiB")
        fault.unlink()
        run(by, "services", "gc")
        recovered = json.loads(run(api, "sandboxes", "get", reference["id"], "-o", "json"))
        if (
            recovered["state"] != "settled"
            or recovered["receipt"]["runtime_id"] != "pod-uid"
            or recovered["receipt"]["outcome"] != "destroyed"
            or json.loads((bin_dir / "state.json").read_text())["objects"]
        ):
            raise RuntimeError("Kubernetes recovery did not remove the original runtime and settle its hold")
        task("after-recovery", False)
        reference = json.loads(run(by, "explain", "after-recovery", "--json"))["launches"][0]["lease"]
        settled = json.loads(run(api, "sandboxes", "get", reference["id"], "-o", "json"))
        if settled["storage_mib"] != 129 or settled["state"] != "settled" or creation_count() != 3:
            raise RuntimeError("The rejected container could not run after the storage hold was released")
        passed(
            "shared-storage",
            "missing storage denied, shared cap enforced across providers, capacity recovered by a fresh process",
        )

        env.update(
            BY_TEST_PREBUILT_BINS="1",
            BY_TEST_PREBUILT_BIN_DIR=str(bin_dir),
            BRANCHYARD_TEST_SANDBOXPLEX="1",
            BRANCHYARD_SANDBOXPLEX_STORAGE_MIB="128",
        )
        output = run(native_test, "--ignored", "--exact", "sandboxplex::delegated::local_aiplex", "--nocapture")
        pair = re.search(r"SANDBOXPLEX_LEASES (sbx-[0-9a-f]{64}) (sbx-[0-9a-f]{64})", output)
        if not pair or pair[1] == pair[2]:
            raise RuntimeError("Native delegation did not return two distinct reservation IDs")
        parent, child = [json.loads(run(api, "sandboxes", "get", key, "-o", "json")) for key in pair.groups()]
        check_pair(parent, child)
        if json.loads(run(api, "sandboxes", "list", "-o", "json"))["leases"] or token in calls.read_text():
            raise RuntimeError("Unexpected outstanding reservation or credential exposure after recovery")
        passed(
            "delegation",
            "real scheduler parent and child reservations, two simulated containers and two verified receipts",
        )
        return completed
    finally:
        run(api, "dev", "stop")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("--aiplex", type=Path, required=True)
    parser.add_argument("--by", type=Path, default=ROOT / "target/debug/by")
    parser.add_argument("--agent", type=Path, help="fixture agent (default target/debug/fake-acp-agent)")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--check-live", action="store_true", help="check prerequisites without creating a guest")
    mode.add_argument("--live-disposable", action="store_true", help="run on a disposable local Docker/gVisor worker")
    parser.add_argument("--image", help="preloaded offline guest pinned by registry SHA-256 (live modes only)")
    parser.add_argument("--out", type=Path, help="new evidence path (required for live modes, including failures)")
    parser.add_argument(
        "--extended",
        action="store_true",
        help="build and test cross-provider storage and delegation with a compatible AIPlex",
    )
    parser.add_argument(
        "--native-test", type=Path, help="compiled native integration test for delegated runs (implies --extended)"
    )
    args = parser.parse_args()
    if args.check_live or args.live_disposable:
        if not args.out or args.extended or args.native_test or args.agent:
            parser.error("live modes require --out and cannot use --agent, --extended or --native-test")
        from sandboxplex_live.runner import qualify as qualify_live

        raise SystemExit(
            qualify_live(
                args.aiplex.resolve(), args.by.resolve(), args.image or "", args.out, execute=args.live_disposable
            )
        )
    if args.image:
        parser.error("--image requires --check-live or --live-disposable")
    args.agent = args.agent or ROOT / "target/debug/fake-acp-agent"
    native_test = args.native_test.resolve() if args.native_test else None
    if args.extended and native_test is None:
        native_test = build_native_test()
    extended = args.extended or args.native_test is not None
    binaries = {"aiplex": args.aiplex.resolve(), "by": args.by.resolve(), "agent": args.agent.resolve()}
    if native_test is not None:
        binaries["native_test"] = native_test
    hashes = {name: sha256_file(path) for name, path in binaries.items()} if args.out else {}
    with TemporaryDirectory(prefix="sandboxplex-") as tmp:
        completed = qualify(Path(tmp), binaries["aiplex"], binaries["by"], binaries["agent"], native_test=native_test)
    verify_cases(completed, extended=extended)
    if args.out:
        if any(sha256_file(binaries[name]) != digest for name, digest in hashes.items()):
            raise RuntimeError("A binary changed during qualification")
        record = {
            "profile": "extended" if extended else "compatibility",
            "evidence": "local-mock",
            "live": False,
            "simulated": ["agent", "docker", "kubectl"] if extended else ["agent", "docker"],
            "binary_sha256": hashes,
            "passed": completed,
        }
        with args.out.open("x") as out:
            json.dump(record, out, indent=2)
            out.write("\n")


if __name__ == "__main__":
    main()

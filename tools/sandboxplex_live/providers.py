"""Qualify standalone Branchyard providers on a disposable local host. No SandboxPlex leases."""

from __future__ import annotations

import argparse
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import time
from datetime import UTC, datetime
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Any

TOOLS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(TOOLS))
from qualify_aiplex import hermetic_env, sha256_file  # noqa: E402

PROTO = TOOLS.parent / "vendor/substrate/pkg/proto/ateapipb/ateapi.proto"
# These fixed names come from the selected Rust tests. Never sweep a prefix.
MSB_GUESTS = {
    "by-msb-lifecycle-lifecycle",
    "by-msb-limits",
    "by-msb-private-a",
    "by-msb-private-b",
    "by-msb-kill_reaches_descendants-kill",
    "by-msb-persist",
}
CASES = {
    "microsandbox": (
        "lifecycle",
        "limits_reach_the_guest",
        "root_disk_writes_are_private_to_each_sandbox",
        "kill_reaches_descendants",
        "a_persisted_sandbox_is_resumed_by_another_provider",
    ),
    "substrate": ("cluster_conformance", "cluster_credentials_are_per_attempt", "cluster_worktree_round_trip"),
}


def require(condition: object, message: str) -> None:
    if not condition:
        raise RuntimeError(message)


def command(label: str, env: dict[str, str], *argv: str, timeout: int = 30, source: Path | None = None) -> str:
    """Never persist guest output, credentials, command arguments or service responses."""
    try:
        with (source or Path(os.devnull)).open("rb") as stream:
            result = subprocess.run(
                argv, stdin=stream, env=env, cwd=env["HOME"], capture_output=True, timeout=timeout, errors="replace"
            )
    except subprocess.TimeoutExpired as exc:
        raise RuntimeError(f"{label} timed out after {timeout}s. Inspect the disposable worker.") from exc
    if result.returncode:
        panic = re.search(r"panicked at [^\n:]*?([\w-]+\.rs:\d+:\d+)", result.stdout + result.stderr)
        location = f" at {panic[1]}" if panic else ""
        raise RuntimeError(f"{label} exited {result.returncode}{location}. See PROVIDERS.md for prerequisites.")
    return result.stdout


def exercise(binary: str, env: dict[str, str], record: dict[str, Any]) -> None:
    for case in CASES[record["provider"]]:
        start = time.monotonic()
        output = command(
            case, env, binary, "--ignored", "--exact", case, "--test-threads", "1", "--color", "never", timeout=1200
        )
        require(
            re.findall(r"^test (\S+) \.\.\. ok$", output, re.M) == [case]
            and "test result: ok. 1 passed; 0 failed; 0 ignored;" in output,
            f"{case} did not run exactly once. Check the Rust target and features.",
        )
        record["passed"].append(case)
        record["duration_ms"][case] = round((time.monotonic() - start) * 1000)


def control(grpcurl: str, env: dict[str, str], method: str, request: dict[str, Any]) -> dict[str, Any]:
    """Read-only Control calls on the prepared loopback lab. Never apply a template."""
    result = command(
        method,
        env,
        grpcurl,
        "-plaintext",
        "-emit-defaults",
        "-import-path",
        str(PROTO.parent),
        "-proto",
        PROTO.name,
        "-d",
        json.dumps(request),
        env["BY_SUBSTRATE_ENDPOINT"].removeprefix("http://"),
        f"ateapi.Control/{method}",
    )
    obj = json.loads(result)
    require(isinstance(obj, dict), f"Invalid {method} response")
    return obj


def substrate(binary: str, env: dict[str, str], record: dict[str, Any], execute: bool) -> None:
    grpcurl = shutil.which("grpcurl")
    for suffix in ("ENDPOINT", "ROUTER", "ATESPACE", "TEMPLATE", "KEY"):
        field = "BY_SUBSTRATE_" + suffix
        env[field] = os.getenv(field, "")
    for field in ("BY_SUBSTRATE_ENDPOINT", "BY_SUBSTRATE_ROUTER"):
        port = re.fullmatch(r"http://127\.0\.0\.1:([1-9]\d{0,4})", env[field])
        require(port and int(port[1]) <= 65535, f"{field} must be http://127.0.0.1:PORT")
    space, name = env["BY_SUBSTRATE_ATESPACE"], env["BY_SUBSTRATE_TEMPLATE"]
    for value in (space, name):
        require(re.fullmatch(r"[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?", value), "Use a local DNS label for each name")
    key = Path(env["BY_SUBSTRATE_KEY"])
    require(
        key.is_absolute() and key.is_file() and key.stat().st_mode & 0o077 == 0, "Use a private absolute bridge key"
    )
    env["BY_SUBSTRATE_WORKDIR"] = "/workspace"
    image = os.getenv("BY_SUBSTRATE_IMAGE", "")
    require(re.fullmatch(r"[a-z0-9][a-z0-9./:_-]*@sha256:[0-9a-f]{64}", image), "Pin BY_SUBSTRATE_IMAGE by digest")

    def empty() -> None:
        page = control(str(grpcurl), env, "ListActors", {"atespace": space})
        require(
            page.get("actors") == [] and page.get("nextPageToken") == "",
            "Expected an empty disposable atespace, with no further pages. Inspect ListActors before retrying.",
        )

    def template_uid() -> str:
        ref = {"atespace": space, "name": name}
        template = control(str(grpcurl), env, "GetActorTemplate", {"actorTemplate": ref})
        metadata, containers = template["metadata"], template["containers"]
        require(
            metadata["atespace"] == space
            and metadata["name"] == name
            and metadata["uid"]
            and template["sandboxConfig"]["sandboxClass"] == "SANDBOX_CLASS_GVISOR"
            and len(containers) == 1
            and containers[0]["image"] == image
            and any(var["name"] == "BRANCHYARD_BRIDGE_KEY" and var["value"] for var in containers[0]["env"]),
            "Expected the named gVisor bridge template with exactly the approved image",
        )
        return str(metadata["uid"])

    empty()
    record.update(atespace=space, template=name, template_uid=template_uid(), image_digest=image.split("@")[1])
    if execute:
        try:
            exercise(binary, env, record)
        finally:
            empty()
            record["empty_after"] = True
        require(template_uid() == record["template_uid"], "Actor template changed during qualification")


def microsandbox(binary: str, env: dict[str, str], record: dict[str, Any], args: argparse.Namespace) -> None:
    msb = Path(os.getenv("MSB_PATH", "")).resolve()
    firmware = Path(os.getenv("MSB_LIBKRUNFW_PATH", "")).resolve()
    require(msb.is_file() and os.access(msb, os.X_OK) and firmware.is_file(), "Set MSB_PATH and MSB_LIBKRUNFW_PATH")
    reviewed = json.loads((TOOLS / "microsandbox-runtime-build.json").read_text())
    provenance = msb.with_name("runtime-provenance.json")
    require(provenance.is_file(), "Missing runtime-provenance.json beside MSB_PATH")
    installed = json.loads(provenance.read_text())
    expected = dict(reviewed, runtime_sha256=sha256_file(msb), firmware_sha256=sha256_file(firmware))
    require(all(installed.get(k) == v for k, v in expected.items()), "Runtime or firmware differs from provenance")
    archive = args.image_tar
    require(
        archive and archive.is_file() and sha256_file(archive) == args.image_sha256,
        "Supply a local Docker save archive with matching --image-tar and --image-sha256",
    )
    record.update(
        runtime_sha256=expected["runtime_sha256"],
        firmware_sha256=expected["firmware_sha256"],
        image_archive_sha256=args.image_sha256,
        runtime_version=expected["runtime_version"],
    )
    private = Path(env["HOME"]) / "msb"
    private.mkdir(mode=0o700)
    env.update(MSB_HOME=str(private), MSB_PATH=str(msb), MSB_LIBKRUNFW_PATH=str(firmware), BY_MSB_IMAGE="by-qual-local")
    if not args.run_disposable:
        return
    command("msb image load", env, str(msb), "image", "load", "--tag", env["BY_MSB_IMAGE"], source=archive, timeout=180)

    def inventory() -> list[Any]:
        rows = json.loads(command("msb sandbox list", env, str(msb), "sandbox", "list", "--format", "json"))
        require(isinstance(rows, list), "Invalid msb sandbox inventory")
        return rows

    require(not inventory(), "Expected an empty private Microsandbox home")
    try:
        exercise(binary, env, record)
    finally:
        remaining = inventory()
        # The provider must clean up itself. A rescue removal still fails the run.
        for item in remaining:
            name = item["name"]
            require(name in MSB_GUESTS, "Unexpected VM in the private Microsandbox home")
            command("msb rescue removal", env, str(msb), "sandbox", "remove", "--force", name, timeout=90)
        record["empty_after"] = not remaining or not inventory()
        require(not remaining, "Microsandbox left VMs behind. Inspect the disposable KVM host.")
    for path, digest in [
        (archive, args.image_sha256),
        (msb, expected["runtime_sha256"]),
        (firmware, expected["firmware_sha256"]),
    ]:
        require(sha256_file(path) == digest, "Image archive, runtime or firmware changed during qualification")


def prerequisites(args: argparse.Namespace) -> list[str]:
    """Report missing host dependencies together, even before the offline Cargo build."""
    needs = []
    if not (args.test_binary and args.test_binary.is_file() and os.access(args.test_binary, os.X_OK)):
        needs.append("executable --test-binary")
    if args.provider == "substrate":
        if not shutil.which("grpcurl"):
            needs.append("grpcurl on PATH")
        if not PROTO.is_file():
            needs.append("vendored ateapi.proto")
        if not shutil.which("git", path=os.defpath):
            needs.append("git on the system PATH")
        variables = ["BY_SUBSTRATE_" + attr for attr in ("ENDPOINT", "ROUTER", "ATESPACE", "TEMPLATE", "KEY", "IMAGE")]
    else:
        if platform.system() != "Linux" or platform.machine() != "x86_64":
            needs.append("Linux x86_64")
        if not os.access("/dev/kvm", os.R_OK | os.W_OK):
            needs.append("read/write access to /dev/kvm")
        if not args.image_tar or not args.image_sha256:
            needs.append("--image-tar and --image-sha256")
        variables = ["MSB_PATH", "MSB_LIBKRUNFW_PATH"]
    return needs + [var for var in variables if not os.getenv(var)]


def qualify(args: argparse.Namespace, root: Path, record: dict[str, Any]) -> None:
    record["missing"] = prerequisites(args)
    require(not record["missing"], "Missing prerequisites: " + ", ".join(record["missing"]))
    env = hermetic_env({"PATH": os.defpath, "TMPDIR": str(root)}, root, root / "user.toml", root)
    path = args.test_binary.resolve()
    record["test_binary_sha256"] = sha256_file(path)
    listing = command("list ignored tests", env, str(path), "--list", "--ignored", "--format", "terse")
    for case in CASES[args.provider]:
        require(listing.splitlines().count(f"{case}: test") == 1, f"Wrong Cargo target or features. Missing {case}.")
    if args.provider == "substrate":
        substrate(str(path), env, record, args.run_disposable)
    else:
        microsandbox(str(path), env, record, args)
    require(sha256_file(path) == record["test_binary_sha256"], "Test binary changed during qualification")
    if args.run_disposable:
        require(tuple(record["passed"]) == CASES[args.provider] and record["empty_after"], "Incomplete qualification")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument("provider", choices=CASES)
    parser.add_argument("--test-binary", type=Path, help="executable Cargo integration test (required to qualify)")
    parser.add_argument("--out", type=Path, required=True, help="new JSON evidence file")
    parser.add_argument("--image-tar", type=Path, help="Microsandbox only, local Docker save archive")
    parser.add_argument("--image-sha256", help="Microsandbox only, approved archive SHA-256 hex")
    parser.add_argument(
        "--run-disposable", action="store_true", help="launch workloads. Default checks prerequisites only"
    )
    args = parser.parse_args(argv)
    record: dict[str, Any] = {
        "provider": args.provider,
        "managed": False,
        "live": False,
        "status": "failed",
        "requested": "run" if args.run_disposable else "preflight",
        "started_at": datetime.now(UTC).isoformat(),
        "kernel": platform.release(),
        "passed": [],
        "duration_ms": {},
    }
    with args.out.open("x") as out:
        try:
            with TemporaryDirectory(prefix="byq-") as tmp:
                qualify(args, Path(tmp), record)
            record.update(status="passed" if args.run_disposable else "ready", live=args.run_disposable)
        except RuntimeError as exc:
            record["failure"] = str(exc)
        except (OSError, KeyError, TypeError, ValueError, AttributeError) as exc:
            record["failure"] = f"{type(exc).__name__}. Check the file paths, provenance and provider response format."
        except KeyboardInterrupt:
            record["failure"] = "Interrupted. Inspect the disposable environment before reuse."
        record["finished_at"] = datetime.now(UTC).isoformat()
        json.dump(record, out, indent=2)
        out.write("\n")
    print(record.get("failure", record["status"]))
    return int(record["status"] == "failed")


if __name__ == "__main__":
    sys.exit(main())

"""Build the offline guest using two preloaded pins on a disposable Docker host."""

import argparse
import hashlib
import http.client
import json
import os
import re
import secrets
import shutil
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
from sandboxplex_live.docker import HEX, Docker  # noqa: E402


def local_image(docker: Docker, pin: str) -> str:
    if not re.fullmatch(r"[a-z0-9][a-z0-9._:/-]*@sha256:" + HEX, pin):
        raise RuntimeError("expected a preloaded repository@sha256:<64 lowercase hex> reference")
    (image,) = json.loads(docker.run("image", "inspect", pin))
    if pin not in (image.get("RepoDigests") or []) or not re.fullmatch("sha256:" + HEX, image["Id"]):
        raise RuntimeError("local image does not match its registry digest")
    return str(image["Id"])


def loopback_registry(docker: Docker, identity: str) -> str:
    (binding,) = docker.inspect(identity)["NetworkSettings"]["Ports"]["5000/tcp"]
    port = int(binding["HostPort"])
    if binding["HostIp"] != "127.0.0.1" or not 1 <= port <= 65535:
        raise RuntimeError("registry port is not bound to IPv4 loopback")
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=1)
        try:
            conn.request("GET", "/v2/")
            if conn.getresponse().status == 200:
                return f"127.0.0.1:{port}"
        except (OSError, http.client.HTTPException):
            pass  # Docker can publish the port before the registry accepts requests.
        finally:
            conn.close()
        time.sleep(0.1)
    raise RuntimeError("disposable registry did not answer GET /v2/ on loopback")


def build(docker: Docker, base: str, registry: str, context: Path) -> str:
    base_id = local_image(docker, base)
    local_image(docker, registry)
    nonce = secrets.token_hex(16)
    owner = f"io.branchyard.qualification.registry={nonce}"
    for name in ("Dockerfile", "guest.py"):
        shutil.copyfile(HERE / name, context / name)
        os.utime(context / name, (0, 0))
    digest = hashlib.sha256((context / "guest.py").read_bytes()).hexdigest()
    identity = ""
    try:
        identity = docker.run(
            "container",
            "run",
            "--detach",
            "--pull=never",
            "--label",
            owner,
            "--publish",
            "127.0.0.1::5000",
            "--read-only",
            "--cap-drop=ALL",
            "--security-opt=no-new-privileges:true",
            "--pids-limit=64",
            "--cpus=1",
            "--memory=512m",
            "--memory-swap=512m",
            "--tmpfs",
            "/tmp:rw,nosuid,nodev,noexec,size=16777216",
            "--mount",
            "type=volume,destination=/var/lib/registry",
            registry,
            timeout=45,
        )
        if not re.fullmatch(HEX, identity):
            raise RuntimeError("missing immutable registry container ID")
        address = loopback_registry(docker, identity)
        # A builder that cannot see the local image can only look on loopback.
        alias = f"{address}/base:{nonce}"
        repo = f"{address}/sandboxplex-{nonce}"
        tag = f"{repo}:offline"
        docker.run("image", "tag", base_id, alias)
        try:
            docker.run(
                "build",
                "--pull=false",
                "--network=none",
                "--build-arg",
                f"BASE={alias}",
                "--build-arg",
                "SOURCE_DATE_EPOCH=0",
                "--label",
                f"io.branchyard.sandboxplex.guest-sha256={digest}",
                "--label",
                f"org.opencontainers.image.base.name={base}",
                "--tag",
                tag,
                str(context),
                timeout=300,
            )
        finally:
            docker.run("image", "rm", alias)
        # The managed provider requires a RepoDigest, not a tag or image ID.
        docker.run("image", "push", tag, timeout=300)
        (image,) = json.loads(docker.run("image", "inspect", tag))
        matches = [ref for ref in image.get("RepoDigests") or [] if ref.startswith(repo + "@sha256:")]
        if len(matches) != 1 or local_image(docker, matches[0]) != image["Id"]:
            raise RuntimeError("Docker did not retain exactly one usable loopback repository digest")
        return str(matches[0])
    finally:
        # A timeout may have lost the create reply. Only reclaim this run's registry.
        search = ("container", "ls", "--all", "--quiet", "--no-trunc", "--filter", "label=" + owner)
        ids = docker.run(*search).split()
        if (identity and ids != [identity]) or len(ids) > 1 or (ids and not re.fullmatch(HEX, ids[0])):
            raise RuntimeError(f"ambiguous registry ownership, inspect label {owner}")
        if ids:
            volumes = [m["Name"] for m in docker.inspect(ids[0])["Mounts"] if m["Type"] == "volume"]
            docker.run("container", "rm", "--force", "--volumes", ids[0], timeout=60)
            if docker.run(*search):
                raise RuntimeError(f"failed to reclaim registry, inspect label {owner}")
            if len(volumes) != 1 or not re.fullmatch(HEX, volumes[0]):
                raise RuntimeError("registry did not have exactly one anonymous data volume")
            if docker.run("volume", "ls", "--quiet", "--filter", f"name=^{volumes[0]}$"):
                raise RuntimeError(f"registry volume {volumes[0]} remains after cleanup")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__, allow_abbrev=False)
    parser.add_argument(
        "--run-disposable", action="store_true", required=True, help="use only on a disposable local VM"
    )
    parser.add_argument("--base", required=True, help="preloaded full Python Bookworm image by repository digest")
    parser.add_argument("--registry", required=True, help="preloaded Distribution registry image by repository digest")
    args = parser.parse_args()
    binary = shutil.which("docker", path=os.defpath)
    if not binary:
        parser.error("Docker CLI missing from the system PATH")
    try:
        with tempfile.TemporaryDirectory(prefix="sandboxplex-image-") as tmp:
            context = Path(tmp) / "context"
            context.mkdir()
            docker = Docker(Path(binary), {"HOME": tmp, "PATH": os.defpath}, "")
            print(build(docker, args.base, args.registry, context))
    except (OSError, KeyError, ValueError, RuntimeError, TypeError) as error:
        parser.error(f"guest preparation failed: {error}")


if __name__ == "__main__":
    main()

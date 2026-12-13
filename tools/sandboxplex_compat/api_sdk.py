"""Optional SandboxPlex checks with each AIPlex tag's Python client.

Both source trees declare 0.1.0. Git archive selects the SDK by the release
commit, ignoring working tree changes. Each worker imports one SDK only.
Use only with disposable replicas on the same freshly created database.
"""

from __future__ import annotations

import json
import os
import re
import subprocess
import sys
import tempfile
from dataclasses import replace
from pathlib import Path


def run(sources: Path, old, new) -> dict:
    """Run the two pinned SDKs with httpx in the current isolated interpreter."""
    lock = json.loads(Path(__file__).with_name("releases.json").read_text())
    hosts = [(server.url, server.token) for server in (old, new)]
    if not all(re.fullmatch(r"http://127[.]0[.]0[.]1:[0-9]+", url) and token for url, token in hosts):
        raise ValueError("Expected two authenticated, disposable loopback replicas")
    steps = (("1.1.0", "legacy"), ("1.2.0", "upgrade"), ("1.1.0", "rewrite"), ("1.2.0", "verify"))
    observations: dict = {"unsafe": [], "commits": {}}
    with tempfile.TemporaryDirectory(prefix="aiplex-sdk-") as tmp:
        env = {"HOME": tmp, "PATH": os.defpath, "GIT_CONFIG_NOSYSTEM": "1", "GIT_NO_REPLACE_OBJECTS": "1"}
        previous: dict = {}
        for version, step in steps:
            archive = Path(tmp) / f"{version}.zip"
            if not archive.exists():
                commit = lock[version]["commit"]
                observations["commits"][version] = commit
                subprocess.run(
                    [
                        "git",
                        "-C",
                        sources / f"aiplex-{version}",
                        "archive",
                        "--format=zip",
                        "-o",
                        archive,
                        f"{commit}:sdk/python/src",
                    ],
                    check=True,
                    env=env,
                    timeout=30,
                )
            result = subprocess.run(
                [sys.executable, "-I", "-B", Path(__file__).resolve(), archive, step],
                input=json.dumps([hosts, previous]),
                capture_output=True,
                text=True,
                check=False,
                cwd=tmp,
                env=env,
                timeout=45,
            )
            if result.returncode:
                message = " ".join(result.stderr.strip().splitlines()[-2:]) or "worker failed"
                for _, token in hosts:
                    message = message.replace(token, "[redacted]")
                raise RuntimeError(f"AIPlex SDK {version} / {step}: {message[:300]}")
            previous = json.loads(result.stdout)
            observations["unsafe"].extend(previous.pop("unsafe", []))
            observations[step] = previous
    return observations


def _test(step, old, new, prior):
    from aiplex import AiplexError, SandboxPolicy, SandboxReceipt, SandboxRequest

    def denied(fn, status, code):
        try:
            fn()
        except AiplexError as exc:
            assert (exc.status_code, exc.code) == (status, code), (exc.status_code, exc.code)
            return status
        raise AssertionError(f"Expected {status} {code}")

    def settle(client, lease, runtime=None):
        receipt = SandboxReceipt(lease.id, "destroyed" if runtime else "not_started", runtime)
        request = SandboxRequest(id=lease.id, generation=lease.generation, receipt=receipt)
        final = client.settle_sandbox(request)
        assert final.state == "settled" and final.receipt == receipt
        assert client.settle_sandbox(request) == final

    spec = SandboxRequest(
        attempt_id="sdk-root",
        provider="container",
        lifetime_seconds=300,
        cpu_millis=500,
        memory_mib=512,
        image_digest="sha256:" + "a" * 64,
        egress_digest="sha256:" + "b" * 64,
    )
    if step == "legacy":
        policy = old.put_sandbox_policy(SandboxPolicy(4, 4000, 4096, 900, ["container"]), 0)
        assert policy.revision == 1 and policy == new.get_sandbox_policy()
        hold = old.reserve_sandbox(spec)
        assert hold.state == "reserved" and new.list_sandbox_leases() == [hold]
        return {"id": hold.id, "generation": hold.generation, "revision": policy.revision}

    if step == "upgrade":
        hold = new.get_sandbox_lease(prior["id"])
        assert hold.generation == prior["generation"] and hold.storage_mib is None
        settle(new, hold)
        assert old.list_sandbox_leases() == []
        metered = replace(spec, attempt_id="sdk-parent", storage_mib=128)
        strict = denied(lambda: old.reserve_sandbox(metered), 400, "SANDBOX_INVALID")
        policy = new.get_sandbox_policy()
        capped = new.put_sandbox_policy(replace(policy, max_storage_mib=256), policy.revision)
        assert capped.max_storage_mib == 256 and capped.revision == 2
        fenced = denied(old.get_sandbox_policy, 503, "SANDBOX_UNAVAILABLE")
        revised = new.put_sandbox_policy(replace(new.get_sandbox_policy(), max_concurrent=3), 2)
        assert revised.max_storage_mib == 256 and revised.revision == 3
        denied(lambda: new.put_sandbox_policy(capped, 2), 409, "REVISION_CONFLICT")
        parent = new.reserve_sandbox(metered)
        active = new.activate_sandbox(
            SandboxRequest(id=parent.id, generation=parent.generation, runtime_id="sdk-simulated")
        )
        assert active.state == "active" and active.storage_mib == 128
        child = new.reserve_sandbox(
            replace(
                metered,
                attempt_id="sdk-child",
                lifetime_seconds=120,
                parent_id=active.id,
                parent_generation=active.generation,
            )
        )
        assert child.parent_generation == active.generation and child.storage_mib == 128
        settle(new, child)
        settle(new, active, active.runtime_id)
        archived = new.get_sandbox_lease(child.id)
        assert archived.storage_mib == 128 and archived.parent_generation == active.generation
        assert new.list_sandbox_leases() == []
        return {
            "child_id": child.id,
            "parent_generation": active.generation,
            "cap_mib": revised.max_storage_mib,
            "old_api_field_refusal": strict,
            "old_api_pool_refusal": fenced,
        }

    if step == "rewrite":
        archived = new.get_sandbox_lease(prior["child_id"])
        assert archived.state == "settled" and archived.parent_id
        missing = [k for k in ("storage_mib", "parent_generation") if getattr(archived, k, None) is None]
        blocked = denied(lambda: new.reserve_sandbox(replace(spec, attempt_id="sdk-no-storage")), 403, "SANDBOX_DENIED")
        projected = new.get_sandbox_policy()
        assert projected.revision == 3
        # Typical operator edit, with the correct optimistic concurrency token.
        try:
            written = new.put_sandbox_policy(replace(projected, max_concurrent=4), projected.revision)
            assert written.revision == 4
            outcome = 200
        except AiplexError as exc:
            if exc.status_code not in (400, 403, 409):
                raise
            outcome = exc.status_code
        return {
            "archive_fields_missing": missing,
            "projected_cap_mib": projected.to_wire().get("max_storage_mib"),
            "unmetered_before": blocked,
            "write_http": outcome,
        }

    assert step == "verify"
    current = new.get_sandbox_policy()
    assert current.revision == (4 if prior["write_http"] == 200 else 3)
    assert current.max_storage_mib in (256, None)
    findings = []
    unmetered = replace(spec, attempt_id="sdk-after-rewrite")
    if current.max_storage_mib is None:
        assert prior["write_http"] == 200 and current.max_concurrent == 4
        lease = new.reserve_sandbox(unmetered)
        assert lease.state == "reserved" and lease.storage_mib is None
        settle(new, lease)
        after = 200
        findings.append(
            "AIPlex 1.1 Python SDK editing concurrency via 1.2 removed the 256 MiB cap "
            "at the correct revision. An unmetered reservation succeeded."
        )
        new.put_sandbox_policy(replace(current, max_storage_mib=256), current.revision)
    else:
        after = denied(lambda: new.reserve_sandbox(unmetered), 403, "SANDBOX_DENIED")
    assert new.get_sandbox_policy().max_storage_mib == 256 and not new.list_sandbox_leases()
    # Distinguish a settled retry from a fresh request under the restored cap.
    if after == 200:
        replay = new.reserve_sandbox(unmetered)
        assert replay.id == lease.id and replay.state == "settled" and not new.list_sandbox_leases()
    denied(lambda: new.reserve_sandbox(replace(spec, attempt_id="sdk-fresh")), 403, "SANDBOX_DENIED")
    return {
        "cap_after_edit_mib": current.max_storage_mib,
        "unmetered_after": after,
        "restored_cap_mib": 256,
        "unsafe": findings,
    }


if __name__ == "__main__":
    if len(sys.argv) != 3 or not __debug__:
        raise SystemExit("Internal SDK worker. Select this check through the qualification suite.")
    # Credentials are passed on stdin, never in arguments, the environment or evidence.
    sys.path.insert(0, sys.argv[1])
    import aiplex

    if not aiplex.__file__.startswith(sys.argv[1] + "/"):
        raise RuntimeError("Imported SDK does not match the release archive")
    endpoints, prior = json.load(sys.stdin)
    with aiplex.Client(*endpoints[0], timeout=5) as old, aiplex.Client(*endpoints[1], timeout=5) as new:
        print(json.dumps(_test(sys.argv[2], old, new, prior)))

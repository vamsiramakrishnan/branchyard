#!/usr/bin/env python3
"""Read-only SandboxPlex change check for reviewed versions. Never applies a policy."""

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from pathlib import Path

# These patch releases share the same policy and scheduler contracts.
# Keep the published-package replay pinned separately in releases.json.
AIPLEX_VERSIONS = ("1.2.0", "1.2.1")
BRANCHYARD_VERSIONS = ("0.9.0", "0.9.1")


class Blocked(ValueError):
    """The evidence is incomplete or the change is incompatible."""


def need(ok, detail):
    if not ok:
        raise Blocked(detail)


def read_json(text):
    def pairs(items):
        value = dict(items)
        need(len(items) == len(value), "Duplicate JSON key. Provide unambiguous evidence.")
        return value

    data = json.loads(text, object_pairs_hook=pairs)
    need(isinstance(data, dict), "Expected a JSON object.")
    return data


def check_fleet(fleet, phase, budget):
    need(phase in {"enable", "disable", "rollback", "resume"}, "Unknown phase.")
    need(type(budget) is int and 0 <= budget <= 2**40, "Expected an explicit budget in MiB.")
    need(fleet.get("quiesced") is True, "Pause admission and policy writers. Keep cleanup available.")
    need(bool(fleet.get("tenant")) and isinstance(fleet["tenant"], str), "Name the tenant.")
    for group in ("api_replicas", "policy_writers"):
        members = fleet.get(group)
        need(type(members) is dict and members, f"Missing inventory for {group}.")
        for name, version in members.items():
            need(
                name and version in AIPLEX_VERSIONS,
                f"{group}/{name} needs AIPlex {' or '.join(AIPLEX_VERSIONS)}. An old writer can erase a storage cap.",
            )
    schedulers = fleet.get("schedulers")
    need(type(schedulers) is dict and schedulers, "Missing scheduler inventory.")
    for name, scheduler in schedulers.items():
        need(
            name and isinstance(scheduler, dict) and scheduler.get("version") in BRANCHYARD_VERSIONS,
            f"Set scheduler {name} to {' or '.join(BRANCHYARD_VERSIONS)}. A 0.8 runner ignores the storage setting.",
        )
        need(
            set(scheduler) <= {"version", "managed", "storage_mib"},
            f"Unknown field for scheduler {name}. Use version, managed and optional storage_mib.",
        )
        need(
            scheduler.get("managed") is True,
            f"Verify the SandboxPlex URL and private credential on scheduler {name}.",
        )
        if phase in ("enable", "disable", "rollback") or not budget:
            need(
                "storage_mib" not in scheduler,
                f"Unset the storage variable on paused scheduler {name} for this phase.",
            )
        else:
            amount = scheduler.get("storage_mib")
            need(
                type(amount) is int and 0 < amount <= min(budget, 2**32 - 1),
                f"Scheduler {name} needs a positive storage amount fitting the tenant cap.",
            )
    if phase == "rollback":
        need(
            fleet.get("fresh_rollback_yards") is True,
            "Isolate 0.9 state. An old writer can erase managed_sandbox. Use fresh 0.8 yards.",
        )


def evaluate(fleet, phase, revision, budget, who, policy, leases, candidate=None):
    check_fleet(fleet, phase, budget)
    need(
        isinstance(who.get("roles"), list) and "admin" in who["roles"] and who.get("tenant_id") == fleet["tenant"],
        "Use the intended tenant's administrator for a complete drain.",
    )
    need(
        type(revision) is int
        and revision > 0
        and type(policy.get("revision")) is int
        and policy["revision"] == revision,
        "Policy revision changed or missing. Re-read and review.",
    )
    fields = ("max_cpu_millis", "max_memory_mib", "max_concurrent", "max_lifetime_seconds")
    need(
        all(type(policy.get(k)) is int and policy[k] > 0 for k in fields)
        and isinstance(policy.get("providers"), list)
        and policy["providers"],
        "Incomplete policy evidence. Read the full policy using the current CLI.",
    )
    outstanding = leases.get("leases")
    need(isinstance(outstanding, list), "No authoritative list of holds. Refuse the change.")
    if outstanding:
        first = outstanding[0]
        need(isinstance(first, dict), "Malformed hold. Check the 1.2 API.")
        raise Blocked(
            f"{len(outstanding)} outstanding hold(s). First {first.get('id')} "
            f"({first.get('state')}, generation {first.get('generation')}). "
            "Confirm teardown and read back receipts. Expiry and GC exit alone prove nothing."
        )
    cap = policy.get("max_storage_mib", 0)
    need(type(cap) is int and 0 <= cap <= 2**40, "Invalid current storage limit.")
    if phase == "enable":
        need(cap == 0 and budget > 0, "Enable requires an uncapped pool and a positive target.")
    if phase == "disable":
        need(cap > 0 and budget == 0, "Disable requires a capped pool and a zero target.")
    if phase == "rollback":
        need(budget == cap == 0, "Remove the cap using the 1.2 writer before downgrading.")
        need(policy.get("providers") == ["container"], "Restrict rollback to the legacy container provider.")
    if phase == "resume":
        need(budget == cap, "Policy readback differs from planned storage. Keep admission paused.")
        need(
            cap or policy.get("providers") == ["container"],
            "Uncapped runners require the legacy container profile.",
        )
    if phase in ("enable", "disable"):
        need(
            candidate is not None
            and type(candidate.get("max_storage_mib")) is int
            and json.dumps(candidate, sort_keys=True)
            == json.dumps(dict(policy, max_storage_mib=budget), sort_keys=True),
            "Provide the complete reviewed JSON policy including revision and explicit max_storage_mib. "
            "Change only storage in this step. Omission can silently remove the cap.",
        )
    else:
        need(candidate is None, "No candidate is expected for this phase.")
    return {
        "decision": "READY",
        "phase": phase,
        "tenant": fleet["tenant"],
        "revision": revision,
        "current_mib": cap,
        "target_mib": budget,
        "outstanding": 0,
        "inventory": "operator-supplied",
    }


def inspect(cli, fleet, phase, revision, budget, candidate=None, *, env=None):
    def read(*args):
        p = subprocess.run([cli, *args, "-o", "json"], capture_output=True, timeout=20, env=env, check=False)
        need(
            p.returncode == 0,
            f"Cannot verify {' '.join(args)}. Check the selected context and admin role. "
            "For SANDBOX_UNAVAILABLE on an old replica, restore 1.2 and inspect the pool.",
        )
        return read_json(p.stdout)

    need(
        read("version").get("version") in AIPLEX_VERSIONS,
        f"Use the AIPlex {' or '.join(AIPLEX_VERSIONS)} CLI to see storage and pins.",
    )
    check_fleet(fleet, phase, budget)
    who = read("whoami")
    policy = read("sandboxes", "policy", "get")
    holds = read("sandboxes", "list")
    need(read("sandboxes", "policy", "get") == policy, "Policy changed during the check. Keep traffic paused.")
    return evaluate(fleet, phase, revision, budget, who, policy, holds, candidate)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("phase", choices=["enable", "disable", "rollback", "resume"])
    p.add_argument("--cli", default="aiplex")
    p.add_argument("--fleet", type=Path, required=True)
    p.add_argument("--revision", type=int, required=True)
    p.add_argument("--budget-mib", type=int, required=True, help="Desired cap, 0 to turn accounting off")
    p.add_argument("--candidate", type=Path, help="Full JSON with revision and explicit storage for enable/disable")
    a = p.parse_args()
    try:
        result = inspect(
            a.cli,
            read_json(a.fleet.read_bytes()),
            a.phase,
            a.revision,
            a.budget_mib,
            read_json(a.candidate.read_bytes()) if a.candidate else None,
        )
    except (ValueError, OSError, subprocess.SubprocessError) as exc:
        print(f"BLOCKED  {exc}", file=sys.stderr)
        return 1
    print(json.dumps(result))
    return 0


if __name__ == "__main__":
    sys.exit(main())

"""Published Branchyard scheduler and SDK paths. Only the runtimes and ACP handler are doubles."""

import json
from concurrent.futures import ThreadPoolExecutor
from threading import Barrier

from control import BASE, CAP, attempt, fenced, key, settled
from lab import CURRENT, LEGACY, NEW, OLD, check_pair, pool, require, snapshot
from scheduler import Yard

import sdk


def readback(api, ref, storage=None, *, state="settled"):
    lease = api.get(ref)
    require(
        lease["id"] == ref["id"]
        and lease["generation"] == ref["generation"]
        and lease.get("storage_mib") == storage
        and lease["state"] == state
        and lease["activated_at"],
        "Scheduled grant disagrees with API identity, generation, state or storage",
    )
    if state == "settled":
        require(
            lease["receipt"] == {"id": ref["id"], "outcome": "destroyed", "runtime_id": lease["runtime_id"]},
            "Missing destruction proof, incorrect runtime ID or fabricated metrics",
        )
    return lease


def matrix(lab, db):
    records, projections, findings = [], [], []
    with lab.replica(OLD, db) as old, lab.replica(NEW, db) as new:
        old.call("policy", BASE, rev=0)
        yard = Yard(lab.root / "matrix", lab.cache, old.url, old.token)
        for api in (old, new):
            yard.reconnect(api.url, api.token)
            for version in (LEGACY, CURRENT):
                name = ("old" if api is old else "new") + ("-legacy" if version == LEGACY else "-current")
                ref = yard.task(version, name)
                lease = readback(api, ref)
                require(api.holds() == [], "A successful legacy turn did not return capacity")
                records.append(
                    {
                        "api": api.version,
                        "by": version,
                        "budget": None,
                        "requested": None,
                        "outcome": "settled",
                    }
                )
                if api is old and version == LEGACY:
                    projections.append(sdk.check_lease(lab.cache, yard.repo, name, lease))
            # Probe the risk of setting the new variable fleet-wide before every scheduler knows it.
            ref = yard.probe_legacy_storage("env-" + api.version.replace(".", ""), 128)
            if ref:
                readback(api, ref)
                findings.append(f"Branchyard 0.8 ignored 128 MiB against uncapped AIPlex {api.version}.")
            records.append(
                {
                    "api": api.version,
                    "by": LEGACY,
                    "budget": None,
                    "requested": 128,
                    "outcome": "unmetered launch" if ref else "refused",
                }
            )
            status = 400 if api is old else 403
            before = snapshot(db)
            yard.task(CURRENT, "incompatible-" + api.version.replace(".", ""), 128, deny=status)
            require(snapshot(db) == before, "Denied task changed capacity")
            records.append({"api": api.version, "by": CURRENT, "budget": None, "requested": 128, "outcome": status})
        new.call("policy", CAP, rev=1)
        for version, storage in [(LEGACY, None), (LEGACY, 128), (CURRENT, None)]:
            before = snapshot(db)
            yard.task(version, "capped-" + str(len(records)), storage, deny=403)
            require(snapshot(db) == before, "Denied task changed capacity")
            records.append({"api": NEW, "by": version, "budget": 256, "requested": storage, "outcome": 403})
        ref = yard.task(CURRENT, "capped-ok", 128)
        lease = readback(new, ref, 128)
        projections.append(sdk.check_lease(lab.cache, yard.repo, "capped-ok", lease))
        records.append({"api": NEW, "by": CURRENT, "budget": 256, "requested": 128, "outcome": "settled"})
        require(not new.holds(), "Scheduler matrix left outstanding reservations")
        return {
            "rows": records,
            "creates": yard.created(),
            "lease_projections": projections,
            "unsafe": findings,
        }


def journey(lab, db):
    """Carry an actual old lease through a restart, then roll back onto a fresh yard."""
    with lab.replica(OLD, db) as old:
        old.call("policy", dict(BASE, max_concurrent=1), rev=0)
        port = old.port
        yard = Yard(lab.root / "upgrade", lab.cache, old.url, old.token)
        yard.fault(True)
        ref = yard.task(LEGACY, "outstanding")
        original = readback(old, ref, state="active")
        require(old.holds() == [original], "No retained old hold")
        old.interrupt()
    with lab.replica(NEW, db, port) as new:
        require(new.holds() == [original], "1.2 failed to recover 1.1 activation")
        yard.task(CURRENT, "still-full", deny=429)
        yard.fault(False)
        yard.gc(CURRENT)
        before_upgrade = readback(new, ref)
        require(new.holds() == [] and yard.created() == 1, "Cross-version GC failed")
        new.cli(NEW, "policy", "apply", "-f", "-", "--expected-revision", "1", body=CAP)
        yard.fault(True)
        ref = yard.task(CURRENT, "metered", 128)
        active = readback(new, ref, 128, state="active")
        require(new.holds() == [active], "Expected only the metered container")
        # The CLI can create a live parent but only a Rust Yard can spawn in-process.
        # Drive the child via the authenticated public API using the parent's exact profile.
        fields = ("provider", "image_digest", "egress_digest", "cpu_millis", "memory_mib")
        request = attempt(
            "delegated",
            128,
            120,
            parent_id=active["id"],
            parent_generation=active["generation"],
            **{field: active[field] for field in fields},
        )
        child = new.call("reserve", request)
        child = new.call("activate", key(child, runtime_id="simulated-child"))
        require(len(new.holds()) == 2, "Parent and child must both hold capacity")
        new.call("reserve", attempt("over-budget", 1), status=429)
        new.interrupt()
    with lab.replica(OLD, db, port) as premature:
        fenced(premature, 2)
    with lab.replica(NEW, db, port) as new:
        yard.fault(False)
        file = yard.bin / "docker.json"
        require(new.get(active) == active and new.get(child) == child, "Interrupted delegation did not recover")
        child_archive = settled(new, child)
        require(new.holds() == [active], "Child settlement also released its parent")
        yard.gc(CURRENT)
        archive = readback(new, ref, 128)
        check_pair(archive, child_archive)
        require(
            new.holds() == [] and "container" not in json.loads(file.read_bytes()),
            "0.9 failed to clean the original Docker fixture",
        )
        with lab.replica(OLD, db) as premature:
            fenced(premature, 2)  # draining alone is insufficient
        new.cli(NEW, "policy", "apply", "-f", "-", "--expected-revision", "2", body=dict(BASE, max_storage_mib=0))
        require(new.call("policy") == dict(BASE, revision=3), "Cap removal failed")
        pool(db, "policy", 0)
    with lab.replica(OLD, db, port) as old:
        # Do not let the legacy writer edit a yard containing new managed-state markers.
        rollback = Yard(lab.root / "rollback", lab.cache, old.url, old.token)
        require(old.holds() == [] and old.get(original) == before_upgrade, "Lost the original settled receipt")
        ref2 = rollback.task(LEGACY, "rollback")
        restored = readback(old, ref2)
        require(rollback.created() == 1 and old.holds() == [], "Legacy canary left a hold")
    with lab.replica(NEW, db, port) as new:
        require(
            new.get(ref) == archive
            and new.get(ref2) == restored
            and new.get(original) == before_upgrade
            and new.get(child) == child_archive,
            "Re-upgrade found damage to a receipt",
        )
        return {
            "versions": ["1.1/0.8", "1.2/0.9", "1.1/0.8 clean yard", "1.2 readback"],
            "old_hold_blocked_new": 429,
            "delegated_mib": [archive["storage_mib"], child_archive["storage_mib"]],
            "generation_preserved": True,
            "after_current_gc": "settled",
            "before_cap_removal": 503,
            "final_holds": len(new.holds()),
            "intact_receipts": 4,
        }


def cross_provider(lab, db):
    cap = dict(CAP, providers=["container", "agent-sandbox"])
    with lab.replica(NEW, db) as new:
        new.call("policy", cap, rev=0)
        yard = Yard(lab.root / "providers", lab.cache, new.url, new.token)
        before = snapshot(db)
        yard.task(CURRENT, "invalid-zero", 0, deny="BRANCHYARD_SANDBOXPLEX_STORAGE_MIB must be a positive integer")
        yard.task(CURRENT, "kube-no-storage", kube=True, deny="requires BRANCHYARD_SANDBOXPLEX_STORAGE_MIB")
        require(before == snapshot(db), "Invalid settings reached the capacity store")
        yard.fault(True)
        ref = yard.task(CURRENT, "kube", 128, kube=True)
        held = readback(new, ref, 128, state="active")
        require(held["provider"] == "agent-sandbox" and held["runtime_id"] == "pod-uid", "Wrong Pod UID")
        yard.task(CURRENT, "over", 129, deny=429)
        require(new.holds() == [held], "Over-budget Docker attempt damaged the Pod hold")
        yard.fault(False)
        before = json.loads((yard.bin / "state.json").read_text())["objects"]
        old_exit = yard.try_gc(LEGACY)
        require(
            before and json.loads((yard.bin / "state.json").read_text())["objects"] == before and new.holds() == [held],
            "Legacy cleanup altered the Pod or its reservation",
        )
        yard.gc(CURRENT)
        readback(new, ref, 128)
        require(
            not new.holds() and json.loads((yard.bin / "state.json").read_text())["objects"] == {},
            "Kubernetes recovery left objects or holds",
        )
        yard.fault(True)
        ref2 = yard.task(CURRENT, "after", 129)
        active = readback(new, ref2, 129, state="active")
        yard.fault(False)
        file = yard.bin / "docker.json"
        saved = file.read_bytes()
        docker_exit = yard.try_gc(LEGACY)
        require(
            file.read_bytes() == saved and "container" in json.loads(saved) and new.holds() == [active],
            "Legacy GC changed a metered runtime or its lease",
        )
        yard.gc(CURRENT)
        readback(new, ref2, 129)
        require(
            not new.holds() and yard.created() == 2 and "container" not in json.loads(file.read_bytes()),
            "Docker retry or cleanup failed after Pod cleanup",
        )
        ignored = [p for p, rc in (("Pod", old_exit), ("Docker", docker_exit)) if rc == 0]
        return {
            "invalid_settings_refused": 2,
            "budget_mib": 256,
            "simulated_pod_mib": 128,
            "simulated_docker_mib": 129,
            "blocked": 429,
            "old_gc_exit": {"Pod": old_exit, "Docker": docker_exit},
            "after_old_gc": "active",
            "after_current_gc": "settled",
            "creates": 2,
            "unsafe": [
                f"Branchyard 0.8 GC exited zero with 0.9 {' and '.join(ignored)} fixtures and holds still active."
            ]
            if ignored
            else [],
        }


def yard_state(lab, db):
    with lab.replica(NEW, db) as new:
        new.call("policy", CAP, rev=0)
        result = sdk.writer_probe(lab.cache, lab.root / "state", new.url, new.token)
        readback(new, result["lease"], 128)
        require(not new.holds() and len(snapshot(db)) == 2, "Unexpected second tracked lease after old write")
        return result


def compete(lab, db):
    """Race two actual scheduler processes. Hold the winner until the loser has returned."""
    with lab.replica(OLD, db) as old, lab.replica(NEW, db) as new:
        old.call("policy", dict(BASE, max_concurrent=1), rev=0)
        clients = {LEGACY: old, CURRENT: new}
        yards = {v: Yard(lab.root / v, lab.cache, api.url, api.token) for v, api in clients.items()}
        start = Barrier(2, timeout=10)

        def run_one(version):
            yard = yards[version]
            yard.fault(True)
            start.wait()
            return yard.compete(version, "turn")

        with ThreadPoolExecutor(2) as workers:
            results = dict(zip(clients, workers.map(run_one, clients), strict=True))
        (winner,) = [v for v, ref in results.items() if ref]
        (loser,) = [v for v, ref in results.items() if not ref]
        require(yards[winner].created() == 1 and yards[loser].created() == 0, "Both schedulers launched")
        held = readback(clients[winner], results[winner], state="active")
        require(old.holds() == new.holds() == [held], "Replicas disagree about winning lease")
        for yard in yards.values():
            yard.fault(False)
        yards[winner].gc(CURRENT)
        readback(new, results[winner])
        require(old.holds() == [], "Fresh GC did not return the slot")
        retry = yards[loser].task(loser, "retry")
        readback(old, retry)
        require(not new.holds() and yards[loser].created() == 1, "Losing runner could not recover")
        return {
            "limit": 1,
            "launched": winner,
            "refused": loser,
            "refusal_http": 429,
            "after_drain": "settled",
        }

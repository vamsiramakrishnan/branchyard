"""Stateful upgrade, downgrade and negative controls on real SandboxPlex HTTP endpoints."""

from __future__ import annotations

import hashlib
import time
from datetime import UTC, datetime

from lab import NEW, OLD, database, pool, require, snapshot

BASE = {
    "providers": ["container"],
    "max_concurrent": 5,
    "max_cpu_millis": 8000,
    "max_memory_mib": 8192,
    "max_lifetime_seconds": 900,
}
CAP = dict(BASE, max_storage_mib=256)
V2 = "policy_v2"
V1 = "policy"


def attempt(name, storage=None, seconds=300, **extras):
    r = {
        "attempt_id": name,
        "provider": "container",
        "lifetime_seconds": seconds,
        "cpu_millis": 1000,
        "memory_mib": 1024,
        "image_digest": "sha256:" + "a" * 64,
        "egress_digest": "sha256:" + hashlib.sha256(b"none").hexdigest(),
    }
    if storage is not None:
        r["storage_mib"] = storage
    return {**r, **extras}


def key(lease, **fields):
    return dict(id=lease["id"], generation=lease["generation"], **fields)


def proof(lease, outcome=None):
    runtime = lease.get("runtime_id")
    receipt = {"id": lease["id"], "outcome": outcome or ("destroyed" if runtime else "not_started")}
    if runtime:
        receipt["runtime_id"] = runtime
    if outcome == "unknown":
        receipt["id"] = "pending-" + lease["id"]
    return key(lease, receipt=receipt)


def settled(current, lease, request=None, action="settle"):
    data = request or proof(lease)
    final = current.call(action, data)
    require(
        final["state"] == "settled"
        and final["receipt"] == data["receipt"]
        and final["id"] == lease["id"]
        and final["generation"] == lease["generation"],
        "Settlement changed the lease or invented usage",
    )
    snap = snapshot(current.db)
    require(
        current.call(action, data) == final and current.get(lease) == final and snapshot(current.db) == snap,
        "Settlement replay rewrote a receipt or touched capacity",
    )
    return final


def fenced(old, rev):
    """An old replica may be healthy, but must not read or overwrite the pool."""
    before = snapshot(old.db)
    old.call("policy", status=503)
    old.call("leases", status=503)
    old.call("policy", BASE, rev=rev, status=503)
    old.call("reserve", attempt("downgrade"), status=503)
    require(before == snapshot(old.db), "Old API modified a fenced pool")


def writers(lab, db):
    with lab.replica(OLD, db) as old, lab.replica(NEW, db) as new:
        current = old.cli(OLD, "policy", "apply", "-f", "-", "--expected-revision", "0", body=BASE)
        require(current == dict(BASE, revision=1), "Old policy creation drift")
        old.call("policy", CAP, rev=1, status=400)
        old.call("reserve", attempt("wrong-api", 128), status=400)
        new.cli(OLD, "policy", "apply", "-f", "-", body=CAP, reject='unknown field "max_storage_mib"')
        require(old.call("policy") == current, "Incompatible request changed the policy")
        cap = new.cli(NEW, "policy", "apply", "-f", "-", "--expected-revision", "1", body=CAP)
        require(cap == dict(CAP, revision=2), "1.2 writer lost storage")
        fenced(old, 2)
        new.call("policy", BASE, rev=1, status=409)
        new.call("reserve", attempt("before"), status=403)
        require(new.cli(NEW, "policy", "get") == cap, "Current CLI cannot read its own cap")
        # Disposable negative control. No real tenant or global CLI context is involved.
        view = new.cli(OLD, "policy", "get")
        require(view == dict(BASE, revision=2), "Legacy policy projection changed. Review this release pair.")
        edited = dict(view, max_concurrent=4)
        new.cli(OLD, "policy", "apply", "-f", "-", body=edited)
        after = new.call("policy")
        require(after == dict(edited, revision=3), "Unexpected result of old CLI policy rewrite")
        lease = new.call("reserve", attempt("after"))
        require("storage_mib" not in lease and lease["state"] == "reserved", "Unexpected unmetered decision")
        settled(new, lease)
        new.call("policy", CAP, rev=3)
        new.call("reserve", attempt("restored"), status=403)
        require(not new.holds(), "Residual writer probe hold")
        return {
            "before_mib": cap["max_storage_mib"],
            "projected_mib": view.get("max_storage_mib"),
            "after_mib": after.get("max_storage_mib"),
            "before_http": 403,
            "after_http": 200,
            "restored_http": 403,
            "unsafe": ["AIPlex 1.1 CLI read/edit/apply through 1.2 removed the cap at the current revision."],
        }


def trigger(db, phase):
    # Both tags use the same SQLite tables. Only disposable per-test DBs are passed here.
    # Abort AFTER the format change or just BEFORE the second statement of settlement.
    if phase == "enable":
        clause = """AFTER UPDATE ON module_resources WHEN NEW.kind='sandboxplex'
                    AND NEW.id='capacity' AND instr(NEW.spec_json, '"policy_v2"') > 0"""
    else:
        clause = """BEFORE INSERT ON module_resources WHEN NEW.kind='sandboxplex'
                    AND NEW.id LIKE 'sbx-%' AND EXISTS (SELECT 1 FROM module_resources
                    WHERE tenant_id=NEW.tenant_id AND kind='sandboxplex' AND id='capacity'
                    AND instr(spec_json, '"policy_v2"')=0)"""
    with database(db) as conn:
        conn.execute(
            "CREATE TRIGGER interrupt_write "
            + clause
            + " BEGIN SELECT RAISE(ABORT,'compatibility test interruption'); END"
        )


def unarm(db):
    with database(db) as conn:
        conn.execute("DROP TRIGGER interrupt_write")


def interruption(lab, db):
    with lab.replica(OLD, db) as old:
        old.call("policy", BASE, rev=0)
        before = snapshot(db)
    with lab.replica(NEW, db) as new:
        trigger(db, "enable")
        new.call("policy", CAP, rev=1, status=503)
        new.interrupt()
    require(snapshot(db) == before, "Failed V2 promotion changed bytes or revision")
    unarm(db)
    with lab.replica(OLD, db) as old, lab.replica(NEW, db) as new:
        require(
            old.call("policy") == new.call("policy") == dict(BASE, revision=1),
            "Both versions must read the original record after rollback",
        )
        new.call("policy", CAP, rev=1)
        pool(db, V2, 0)
        new.interrupt()
        fenced(old, 2)
    with lab.replica(NEW, db) as new:
        require(new.call("policy") == dict(CAP, revision=2), "Committed cap vanished on crash")
        new.call("policy", CAP, rev=1, status=409)
        lease = new.call("reserve", attempt("interrupted", 128))
        # Force the unsafe order to test the last-hold protection even if the runbook is ignored.
        new.call("policy", BASE, rev=2)
        pool(db, V2, 1)
        before = snapshot(db)
        trigger(db, "archive")
        new.call("settle", proof(lease), status=503)
        new.interrupt()
    require(
        snapshot(db) == before and lease["id"] not in before,
        "Partial settlement freed capacity or archived twice",
    )
    unarm(db)
    with lab.replica(OLD, db) as old, lab.replica(NEW, db) as new:
        fenced(old, 3)
        require(new.holds() == [lease], "Lost the metered hold after interrupted receipt insert")
        new.call("reserve", attempt("too-early"), status=429)
        final = settled(new, lease)
        pool(db, V1, 0)
        require(len(snapshot(db)) == 2 and old.holds() == [], "Expected exactly one receipt after retry")
        with database(db) as conn:
            require(conn.execute("PRAGMA integrity_check").fetchall() == [("ok",)], "SQLite integrity failure")
        return {
            "forward_abort": "unchanged",
            "committed_restart_mib": 256,
            "reverse_abort": "unchanged",
            "retained_mib": final["storage_mib"],
            "receipts": 1,
            "sqlite_integrity": "ok",
        }


def modes(lab, db):
    with lab.replica(OLD, db) as old, lab.replica(NEW, db) as new:
        old.call("policy", BASE, rev=0)
        legacy = old.call("reserve", attempt("unmetered"))
        require(new.call("reserve", attempt("unmetered")) == legacy, "Cross-replica duplicate attempt")
        new.call("policy", CAP, rev=1)
        pool(db, V2, 1)
        fenced(old, 2)
        new.call("reserve", attempt("legacy"), status=403)
        new.call("activate", key(legacy, runtime_id="no"), status=403)
        for op in ("admit", "reserve"):
            new.call(op, attempt("metered", 128), status=429)
        require(new.holds() == [legacy], "Unknown legacy storage cannot be counted as zero")
        settled(new, legacy)
        a = new.call("reserve", attempt("metered", 128))
        a = new.call("activate", key(a, runtime_id="runtime-a"))
        b = new.call("reserve", attempt("second", 128))
        new.call("policy", dict(CAP, max_storage_mib=255), rev=2)
        new.call("activate", key(b, runtime_id="runtime-b"), status=429)
        new.call("renew", key(a, lifetime_seconds=500), status=429)
        require(new.get(a) == a and new.get(b) == b, "Failed activation/renewal altered a hold")
        new.call("policy", dict(BASE, max_storage_mib=0), rev=3)
        pool(db, V2, 2)
        new.call("reserve", attempt("premature"), status=429)
        new.call("renew", key(a, lifetime_seconds=500), status=403)
        new.call("reserve", attempt("metered-new", 1), status=403)
        settled(new, b)
        unknown = new.call("settle", proof(a, "unknown"))
        require(unknown["state"] == "unknown" and new.holds() == [unknown], "Uncertain teardown refunded a hold")
        fenced(old, 4)
        new.call("reserve", attempt("no-refund"), status=429)
        new.call("settle", proof(a), status=409)
        final = settled(new, a, action="reconcile")
        require(
            final["unknown_receipt"] == unknown["receipt"] and final["storage_mib"] == 128,
            "Lost uncertain receipt or reserved amount on reconciliation",
        )
        pool(db, V1, 0)
        require(old.holds() == [] and old.call("policy") == dict(BASE, revision=4), "Drain did not restore V1")
        settled(old, old.call("reserve", attempt("rolled-back")))
        require(new.get(a) == final, "Old API changed a historical receipt")
        return {
            "mode_changes_with_live_holds": "accepted",
            "wrong_mode": 403,
            "prior_mode_holds": 429,
            "tightened_cap_mib": 255,
            "accounted_mib": 256,
            "unresolved_after_reconcile": len(new.holds()),
        }


def expiry(lab, db):
    with lab.replica(NEW, db) as new:
        new.call("policy", CAP, rev=0)
        lease = new.call("reserve", attempt("expired", 256, seconds=1))
        expiry_at = datetime.fromisoformat(lease["expires_at"])
        start = time.monotonic()
        while (remaining := (expiry_at - datetime.now(UTC)).total_seconds()) > 0:
            require(time.monotonic() - start < 5, "Clock disagreement with server")
            time.sleep(min(remaining, 0.1))
        new.call("activate", key(lease, runtime_id="late"), status=409)
        new.call("reserve", attempt("fresh", 1), status=429)
        require(new.holds() == [lease], "An expired hold disappeared")
        settled(new, lease)
        settled(new, new.call("reserve", attempt("fresh", 1)))
        return {"expired_mib": 256, "after_expiration": 429, "after_evidence": 200}


def delegation(lab, db):
    """Use a real scheduler protocol. Runtime identifiers and teardown proofs are fixtures."""
    with lab.replica(OLD, db) as old, lab.replica(NEW, db) as new:
        old.call("policy", BASE, rev=0)
        p = old.call("reserve", attempt("legacy-parent"))
        p = old.call("activate", key(p, runtime_id="parent-legacy"))
        child = attempt("pin-only", seconds=90, parent_id=p["id"], parent_generation=p["generation"])
        legacy = old.call("reserve", attempt("legacy-child", seconds=90, parent_id=p["id"]))
        require(
            new.get(legacy) == legacy and "parent_generation" not in legacy,
            "Old unpinned delegation was relabeled or lost",
        )
        pool(db, V1, 2)
        settled(new, legacy)
        old.call("reserve", child, status=400)
        new.call("reserve", dict(child, parent_generation=0), status=400)
        c = new.call("reserve", child)
        pool(db, V2, 2)
        fenced(old, 1)
        new.call("renew", key(p, lifetime_seconds=450), status=409)
        settled(new, c)
        pool(db, V1, 1)
        require(old.holds() == [p], "Removing last pin did not restore legacy pool")
        settled(old, p)
        new.call("policy", CAP, rev=1)
        p = new.call("reserve", attempt("parent", 128))
        p = new.call("activate", key(p, runtime_id="parent"))
        renewed = new.call("renew", key(p, lifetime_seconds=450))
        require(renewed["generation"] == p["generation"] + 1, "Parent generation did not advance")
        child = attempt("child", 128, 120, parent_id=p["id"], parent_generation=p["generation"])
        new.call("reserve", child, status=403)
        child["parent_generation"] = renewed["generation"]
        preview = new.call("admit", child)
        require(
            "id" not in preview and "generation" not in preview and new.holds() == [renewed],
            "Preview allocated capacity",
        )
        c = new.call("reserve", child)
        require(new.call("reserve", child) == c, "Reservation retry duplicated the child")
        new.call("reserve", dict(child, storage_mib=127), status=409)
        new.call("reserve", dict(child, parent_generation=p["generation"]), status=409)
        new.call("renew", key(renewed, lifetime_seconds=600), status=409)
        c = new.call("activate", key(c, runtime_id="child"))
        require(
            c["parent_generation"] == renewed["generation"]
            and c["parent_id"] == renewed["id"]
            and c["id"] != renewed["id"]
            and c["actor"] == renewed["actor"]
            and c["expires_at"] < renewed["expires_at"],
            "Child escaped parent authority or deadline",
        )
        new.call("renew", key(renewed, lifetime_seconds=600), status=409)
        new.call("reserve", attempt("tenant-cap", 1), status=429)
        new.call("policy", dict(CAP, max_storage_mib=512), rev=2)
        # CPU and memory for the additional child fit, only aggregate delegated storage does not.
        # Use a second smaller child after settling the full-size one.
        full = settled(new, c)
        small = dict(child, attempt_id="small", storage_mib=64, cpu_millis=100, memory_mib=128)
        first = new.call("reserve", small)
        new.call("reserve", dict(small, attempt_id="over", storage_mib=65), status=403)
        second = new.call("reserve", dict(small, attempt_id="exact"))
        first = new.call("activate", key(first, runtime_id="first"))
        require(sum(x["storage_mib"] for x in new.holds()) == 256, "Delegated work must also charge the tenant")
        new.interrupt()
        fenced(old, 3)
    with lab.replica(NEW, db) as new:
        require(
            new.get(first) == first and new.get(second) == second and new.get(renewed) == renewed,
            "Restart lost child, pin or parent generation",
        )
        canceled = new.call("cancel", key(renewed))
        require(
            canceled["state"] == "canceling"
            and len(new.holds()) == 3
            and all(x["state"] == "canceling" for x in new.holds()),
            "Cascade did not retain all holds",
        )
        settled(new, renewed)
        require(len(new.holds()) == 2, "Parent destruction refunded child capacity")
        new.call("reserve", attempt("while-canceling", 385), status=429)
        new.call("activate", key(second, runtime_id="revive"), status=409)
        settled(new, second)
        settled(new, first)
        require(not new.holds(), "Children still outstanding after separate receipts")
        new.call("policy", BASE, rev=3)
    with lab.replica(OLD, db) as old:
        view = old.get(full)
        require(
            view["receipt"] == full["receipt"] and "parent_generation" not in view and "storage_mib" not in view,
            "Unexpected old receipt projection",
        )
        settled(old, old.call("reserve", attempt("after-downgrade")))
    with lab.replica(NEW, db) as new:
        require(new.get(full) == full, "Downgrade corrupted the archived pinned storage record")
        return {
            "pin_only_fence": 503,
            "parent_generation": renewed["generation"],
            "parent_mib": 128,
            "children_mib": [64, 64],
            "over_by_one": 403,
            "canceling_holds": 3,
            "archive_fields_hidden_on_old_api": ["parent_generation", "storage_mib"],
            "archive_identical_after_upgrade": True,
        }


def diagnostic(lab, db):
    """Drive the read-only gate with the actual packaged CLI, before and after a drain."""
    import preflight

    fleet = {
        "tenant": "development",
        "quiesced": True,
        "api_replicas": {"local": NEW},
        "policy_writers": {"cli": NEW},
        "schedulers": {"runner": {"version": "0.9.0", "managed": True}},
    }
    with lab.replica(NEW, db) as new:
        policy = new.call("policy", BASE, rev=0)
        env = dict(lab.env, AIPLEX_URL=new.url, AIPLEX_TOKEN=new.token)
        checks = []

        def verify(phase, revision, budget, *, view=fleet, candidate=None, reject=None, cli=NEW):
            before = snapshot(db)
            try:
                result = preflight.inspect(
                    lab.cache / cli / "aiplex", view, phase, revision, budget, candidate, env=env
                )
            except preflight.Blocked as exc:
                require(reject and reject in str(exc), f"Unexpected preflight refusal: {exc}")
                checks.append({"phase": phase, "result": "BLOCKED", "reason": str(exc)})
            else:
                require(not reject and result["decision"] == "READY", f"Missed required gate {reject}")
                checks.append(result)
            require(snapshot(db) == before, "Preflight modified the pool")

        candidate = dict(policy, max_storage_mib=256)
        verify("enable", 1, 256, candidate=candidate, cli=OLD, reject="CLI to see storage and pins")
        verify(
            "enable",
            1,
            256,
            candidate=candidate,
            view=dict(fleet, policy_writers={"old": OLD}),
            reject="old writer",
        )
        verify(
            "enable",
            1,
            256,
            candidate=candidate,
            view=dict(fleet, schedulers={"old": {"version": "0.8.0"}}),
            reject="0.8 runner",
        )
        lease = new.call("reserve", attempt("before"))
        verify("enable", 1, 256, candidate=candidate, reject="outstanding")
        settled(new, lease)
        verify("enable", 1, 256, candidate=candidate)
        applied = new.cli(NEW, "policy", "apply", "-f", "-", "--expected-revision", "1", body=candidate)
        verify("resume", 2, 256, reject="positive storage")
        verify(
            "resume",
            2,
            256,
            view=dict(fleet, schedulers={"runner": {"version": "0.9.0", "managed": True, "storage_mib": 128}}),
        )
        verify("disable", 2, 0, candidate=new.cli(OLD, "policy", "get"), reject="explicit")
        verify("rollback", 2, 0, view=dict(fleet, fresh_rollback_yards=True), reject="Remove the cap")
        zero = dict(applied, max_storage_mib=0)
        verify("disable", 2, 0, candidate=zero)
        new.cli(NEW, "policy", "apply", "-f", "-", "--expected-revision", "2", body=zero)
        verify("rollback", 3, 0, reject="Isolate")
        verify("rollback", 3, 0, view=dict(fleet, fresh_rollback_yards=True))
        return {"checks": checks}

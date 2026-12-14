#!/usr/bin/env python3
"""Qualify published AIPlex and Branchyard releases. Exit 1 blocks unrestricted version mixing."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
from collections import Counter
from concurrent.futures import ThreadPoolExecutor
from datetime import UTC, datetime
from pathlib import Path

import api_sdk
import artifacts
import control
import races
import schedulers
from lab import NEW, OLD, Lab, require, snapshot

import sdk

CACHE = Path(os.environ.get("XDG_CACHE_HOME") or Path.home() / ".cache") / "branchyard/sandboxplex"
CASES = {
    "upgrade-rollback": schedulers.journey,
    "scheduler-matrix": schedulers.matrix,
    "provider-recovery": schedulers.cross_provider,
    "branch-writer": schedulers.yard_state,
    "mixed-schedulers": schedulers.compete,
    "policy-writer": control.writers,
    "policy-modes": control.modes,
    "interrupted-transition": control.interruption,
    "expiry": control.expiry,
    "generation-pins": control.delegation,
    "replica-contention": races.concurrent,
    "operator-checks": control.diagnostic,
    "branchyard-wheels": None,
    "aiplex-tagged-sdk": None,
}


def prerequisite():
    need = ["git", "tar", "setpriv", "setsid", "sh", "ps", "awk", "python3"]
    missing = [name for name in need if not shutil.which(name, path=os.defpath)]
    require(not missing, f"Missing system commands: {missing}")
    require(Path("/usr/bin/python3").is_file(), "The native fixtures require /usr/bin/python3")
    require(sys.version_info >= (3, 11), "Python 3.11+ required")


def run_case(name, cache, sources):
    start = time.monotonic()
    item = {"case": name}
    lab = None
    try:
        with tempfile.TemporaryDirectory(prefix="cross-release-") as path:
            root = Path(path).resolve()
            db = root / "pool.db"
            if name == "branchyard-wheels":
                obs = sdk.run(cache, root)
            elif name == "aiplex-tagged-sdk" and not sources:
                item.update(status="SKIP", reason="Optional SDK sources were not supplied")
                return item
            else:
                with Lab(root, cache) as lab:
                    if name == "aiplex-tagged-sdk":
                        with lab.replica(OLD, db) as old, lab.replica(NEW, db) as new:
                            obs = api_sdk.run(sources, old, new)
                    else:
                        obs = CASES[name](lab, db)
                    stored = snapshot(db)
                    outstanding = json.loads(stored["capacity"][1])["holds"]
                    require(outstanding == {}, f"{len(outstanding)} outstanding holds after recovery")
                    obs["final_database"] = {"holds": 0, "receipts": len(stored) - 1}
                    item["trace"] = lab.events
            item["unsafe"] = obs.pop("unsafe", [])
            item.update(status="UNSAFE" if item["unsafe"] else "PASS", observed=obs)
    except Exception as exc:
        detail = f"{type(exc).__name__}: {exc}"
        if lab and getattr(lab, "token", None):
            detail = detail.replace(lab.token, "[redacted]")
            item["trace"] = lab.events
        item.update(status="ERROR", reason=detail[:1200])
    finally:
        item["seconds"] = round(time.monotonic() - start, 3)
        print(f"{item.get('status', 'ABORT'):7} {name:25} {item['seconds']:7.3f}s", flush=True)
        for line in item.get("unsafe", []) or ([item["reason"]] if "reason" in item else []):
            print("        " + line, flush=True)
    return item


SCOPE = (
    "Published Linux executables + wheels, disposable loopback services, SQLite WAL. "
    "Simulated Docker, Pod, ACP and HTTP scheduler delegation. No live isolation."
)


def verified_facts(report):
    """Bind a full package replay to its release lock before publishing any claims."""
    lock = artifacts.LOCK.read_bytes()
    if report["release_lock_sha256"] != hashlib.sha256(lock).hexdigest() or report["packages"] != json.loads(lock):
        raise ValueError("package evidence differs from releases.json")
    if report["scope"] != SCOPE or report["platform"]["system"] != "Linux":
        raise ValueError("unexpected scope for Linux package qualification")
    cases = report["cases"]
    if "setup_error" in report or Counter(c["case"] for c in cases) != Counter(CASES.keys()):
        raise ValueError("incomplete or repeated package scenarios")
    for case in cases:
        if case["status"] != ("UNSAFE" if case["unsafe"] else "PASS"):
            raise ValueError(f"missing or inconsistent outcome for {case['case']}")
        if case["case"] != "branchyard-wheels" and case["observed"]["final_database"]["holds"] != 0:
            raise ValueError(f"outstanding holds after {case['case']}")
    counts = Counter(c["status"] for c in cases)
    summary = report["summary"]
    code = int(counts["UNSAFE"] > 0)
    if summary["results"] != dict(counts) or summary["exit_code"] != code or summary["verdict"] != VERDICTS[code]:
        raise ValueError("package summary contradicts individual cases")
    return {
        "date": report["started_utc"][:10],
        "platform": report["platform"]["system"] + " " + report["platform"]["arch"],
        "packages": {
            repo: sorted(v for v, p in report["packages"].items() if p["repo"] == repo)
            for repo in ("branchyard", "aiplex")
        },
        "outcomes": {c["case"]: c["status"] for c in cases},
        "scope": report["scope"],
        "verdict": summary["verdict"],
    }


VERDICTS = ("SELECTED CHECKS PASSED", "BLOCK UNRESTRICTED MIXING", "INCOMPLETE")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cache", type=Path, default=CACHE)
    parser.add_argument("--offline", action="store_true", help="Never download missing release archives")
    parser.add_argument(
        "--api-sources",
        type=Path,
        help="Parent of the two AIPlex tag checkouts for the optional Python client test",
    )
    parser.add_argument("--out", type=Path, default=Path("result.json"))
    parser.add_argument("--jobs", type=int, choices=range(1, 5), default=2)
    parser.add_argument("--case", action="append", choices=CASES, help="Repeat to select a subset")
    parser.add_argument("--verify-report", type=Path, help="Verify a full replay offline and emit docs facts")
    args = parser.parse_args()
    if args.verify_report:
        print(json.dumps(verified_facts(json.loads(args.verify_report.read_text()))))
        return 0
    names = list(dict.fromkeys(args.case or CASES))
    cache = args.cache.resolve()
    start = time.monotonic()
    report = {
        "started_utc": datetime.now(UTC).isoformat(timespec="seconds"),
        "platform": {
            "system": platform.system(),
            "arch": platform.machine(),
            "kernel": platform.release(),
            "python": platform.python_version(),
            "sqlite_inspector": sqlite3.sqlite_version,
        },
        "scope": SCOPE,
        "release_lock_sha256": hashlib.sha256(artifacts.LOCK.read_bytes()).hexdigest(),
        "jobs": args.jobs,
        "offline": args.offline,
        "cases": [],
    }
    try:
        prerequisite()
        report["packages"] = artifacts.prepare(cache, offline=args.offline)
        report["setup_seconds"] = round(time.monotonic() - start, 3)
        print(f"Verified eight packages in {report['setup_seconds']}s", flush=True)
        with ThreadPoolExecutor(max_workers=args.jobs) as workers:
            report["cases"] = list(workers.map(lambda case: run_case(case, cache, args.api_sources), names))
    except (ValueError, OSError, AssertionError, RuntimeError, subprocess.SubprocessError) as exc:
        report["setup_error"] = f"{type(exc).__name__}: {exc}"
        print(report["setup_error"], file=sys.stderr)
    counts = Counter(item["status"] for item in report["cases"])
    rc = (
        2 if counts["ERROR"] or "setup_error" in report or (args.case and counts["SKIP"]) else int(counts["UNSAFE"] > 0)
    )
    report["summary"] = {
        "results": dict(counts),
        "exit_code": rc,
        "verdict": VERDICTS[rc],
        "elapsed_seconds": round(time.monotonic() - start, 3),
    }
    args.out.parent.mkdir(parents=True, exist_ok=True)
    args.out.write_text(json.dumps(report, indent=2) + "\n")
    print(json.dumps(report["summary"]))
    return rc


if __name__ == "__main__":
    sys.exit(main())

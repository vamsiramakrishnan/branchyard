"""Bounded contests between separate API processes sharing one SQLite WAL store."""

from concurrent.futures import ThreadPoolExecutor
from threading import Barrier

from control import BASE, CAP, attempt, settled
from lab import NEW, OLD, require, snapshot


def contest(a, b, request_a, request_b):
    ready = Barrier(2, timeout=10)

    def submit(api, request):
        ready.wait()
        return api.call("reserve", request, status=(200, 429))

    with ThreadPoolExecutor(2) as pool:
        left = pool.submit(submit, a, request_a)
        right = pool.submit(submit, b, request_b)
        return left.result(), right.result()


def concurrent(lab, db):
    rounds = 8
    with lab.replica(OLD, db) as old, lab.replica(NEW, db) as new:
        old.call("policy", dict(BASE, max_concurrent=1), rev=0)
        for n in range(rounds):
            outcomes = contest(old, new, attempt(f"legacy-{n}"), attempt(f"current-{n}"))
            (held,) = [x for x in outcomes if x.get("state") == "reserved"]
            require(old.holds() == new.holds() == [held], "Mixed replicas oversubscribed a single slot")
            settled(new, held)
    with lab.replica(NEW, db) as a, lab.replica(NEW, db) as b:
        a.call("policy", CAP, rev=1)
        for n in range(rounds):
            req = attempt(f"same-{n}", 128)
            first, retry = contest(a, b, req, req)
            require(first == retry and a.holds() == [first], "Simultaneous identical attempts double-charged")
            outcomes = contest(a, b, attempt(f"left-{n}", 128), attempt(f"right-{n}", 128))
            (winner,) = [x for x in outcomes if x.get("state") == "reserved"]
            holds = b.holds()
            require(
                holds == a.holds() and len(holds) == 2 and sum(lease["storage_mib"] for lease in holds) == 256,
                "Concurrent requests lost storage or exceeded the 256 MiB budget",
            )
            settled(a, first)
            settled(b, winner)
        require(
            not a.holds() and len(snapshot(db)) == 1 + rounds * 3,
            "Duplicate or missing receipts after contention",
        )
    return {
        "mixed_single_slot_contests": rounds,
        "identical_attempt_contests": rounds,
        "storage_contests": rounds,
        "receipts": 3 * rounds,
        "outstanding": 0,
    }

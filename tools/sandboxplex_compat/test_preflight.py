"""Fast negative controls for the read-only operator check, with no downloads."""

import json
import unittest
from pathlib import Path
from subprocess import CompletedProcess
from unittest.mock import patch

from preflight import Blocked, evaluate, inspect, read_json

FLEET = {
    "tenant": "development",
    "quiesced": True,
    "api_replicas": {"a": "1.2.0"},
    "policy_writers": {"b": "1.2.0"},
    "schedulers": {"c": {"version": "0.9.0", "managed": True}},
}
P = {
    "providers": ["container"],
    "revision": 1,
    "max_concurrent": 2,
    "max_lifetime_seconds": 900,
    "max_cpu_millis": 2000,
    "max_memory_mib": 4096,
    "image_digests": ["sha256:" + "a" * 64],
}
METERED = dict(P, max_storage_mib=256)


class PreflightTests(unittest.TestCase):
    def go(self, **change):
        params = {
            "fleet": FLEET,
            "phase": "enable",
            "revision": 1,
            "budget": 256,
            "who": {"roles": ["admin"], "tenant_id": "development"},
            "policy": P,
            "leases": {"leases": []},
            "candidate": METERED,
        }
        return evaluate(**{**params, **change})

    def test_valid(self):
        self.assertEqual(self.go()["decision"], "READY")
        self.go(phase="disable", policy=METERED, budget=0, candidate=dict(P, max_storage_mib=0))
        self.go(phase="rollback", budget=0, fleet=dict(FLEET, fresh_rollback_yards=True), candidate=None)
        self.go(
            phase="resume",
            policy=METERED,
            candidate=None,
            fleet=dict(FLEET, schedulers={"a": {"version": "0.9.0", "managed": True, "storage_mib": 128}}),
        )

    def test_patch_versions(self):
        fleet = dict(
            FLEET,
            api_replicas={"one": "1.2.0", "two": "1.2.1"},
            policy_writers={"admin": "1.2.1", "automation": "1.2.0"},
            schedulers={"c": FLEET["schedulers"]["c"], "d": {"version": "0.9.1", "managed": True}},
        )
        responses = [
            {"version": "1.2.1"},
            {"roles": ["admin"], "tenant_id": "development"},
            P,
            {"leases": []},
            P,
        ]
        with patch("preflight.subprocess.run", side_effect=[CompletedProcess([], 0, json.dumps(r)) for r in responses]):
            self.assertEqual(inspect("aiplex", fleet, "enable", 1, 256, METERED)["decision"], "READY")
        with self.assertRaisesRegex(Blocked, "outstanding"):
            self.go(fleet=fleet, leases={"leases": [{"state": "active"}]})

    def test_unreviewed_versions(self):
        for version in ("1.1.0", "1.2.1-rc.1", "1.2.2", "1.2.10", None, []):
            value = CompletedProcess([], 0, json.dumps({"version": version}))
            with self.subTest(cli=version), patch("preflight.subprocess.run", return_value=value) as run:
                with self.assertRaisesRegex(Blocked, "CLI"):
                    inspect("aiplex", FLEET, "enable", 1, 256, METERED)
                run.assert_called_once()
            for group in ("api_replicas", "policy_writers"):
                with self.subTest(group=group, version=version), self.assertRaises(Blocked):
                    self.go(fleet={**FLEET, group: {"a": version}})
        for version in ("0.9.1-rc.1", "0.9.2", "0.9.10", None, []):
            with self.subTest(scheduler=version), self.assertRaises(Blocked):
                self.go(fleet=dict(FLEET, schedulers={"c": {"version": version, "managed": True}}))

    def test_unknown_or_stale(self):
        for change in (
            {"leases": {}},
            {"leases": {"leases": None}},
            {"revision": 2},
            {"who": {"roles": ["operator"], "tenant_id": "development"}},
            {"who": {"roles": ["admin"], "tenant_id": "elsewhere"}},
            {"candidate": None},
            {"candidate": dict(METERED, revision=True)},
            {"policy": {"revision": 1}, "candidate": {"revision": 1, "max_storage_mib": 256}},
            {"candidate": P},
            {"candidate": dict(METERED, image_digests=[])},
            {"budget": True},
            {"budget": 2**40 + 1},
            {"policy": dict(P, max_storage_mib=None)},
        ):
            with self.subTest(change=change), self.assertRaises(Blocked):
                self.go(**change)

    def test_inventory(self):
        for change in (
            {"api_replicas": {}},
            {"quiesced": False},
            {"api_replicas": {"a": "1.1.0"}},
            {"policy_writers": {"a": "1.1.0", "b": "1.2.0"}},
            {"schedulers": {}},
            {"schedulers": {"a": {"version": "0.9.0", "managed": True, "storageMiB": 128}}},
            {"schedulers": {"a": {"version": "0.8.0", "managed": True}}},
            {"schedulers": {"a": {"version": "0.9.0", "managed": False}}},
        ):
            with self.subTest(change=change), self.assertRaises(Blocked):
                self.go(fleet=dict(FLEET, **change))

    def test_all_hold_states_block(self):
        for state in ("reserved", "active", "canceling", "unknown", "expired", "future"):
            with self.subTest(state=state), self.assertRaisesRegex(Blocked, "outstanding"):
                self.go(leases={"leases": [{"state": state}]})

    def test_old_projection_cannot_disable(self):
        with self.assertRaisesRegex(Blocked, "explicit"):
            self.go(phase="disable", policy=METERED, candidate=P, budget=0)

    def test_rollback_barriers(self):
        with self.assertRaisesRegex(Blocked, "Isolate"):
            self.go(phase="rollback", budget=0, candidate=None)
        for policy in (METERED, dict(P, providers=["container", "agent-sandbox"])):
            with self.assertRaises(Blocked):
                self.go(
                    fleet=dict(FLEET, fresh_rollback_yards=True),
                    phase="rollback",
                    budget=0,
                    candidate=None,
                    policy=policy,
                )

    def test_bad_storage(self):
        for amount in (None, 0, True, 257, -100, 2**32, "1"):
            with self.subTest(amount=amount), self.assertRaises(Blocked):
                self.go(
                    phase="resume",
                    policy=METERED,
                    candidate=None,
                    fleet=dict(FLEET, schedulers={"a": {"version": "0.9.0", "managed": True, "storage_mib": amount}}),
                )

    def test_parse(self):
        with self.assertRaises(Blocked):
            read_json('{"hosts":{"a":"1.1.0","a":"1.2.0"}}')
        example = read_json(Path(__file__).with_name("fleet.example.json").read_bytes())
        with self.assertRaises(Blocked):
            self.go(fleet=example)

    def test_ambiguous_observation(self):
        responses = [
            '{"version":"1.2.0"}',
            '{"roles":["admin"],"tenant_id":"development"}',
            '{"revision":1}',
            '{"leases":[]}',
            '{"revision":2}',
        ]
        with (
            patch("preflight.subprocess.run", side_effect=[CompletedProcess([], 0, s) for s in responses]),
            self.assertRaisesRegex(Blocked, "changed during"),
        ):
            inspect("aiplex", FLEET, "enable", 1, 256, METERED)


if __name__ == "__main__":
    unittest.main()

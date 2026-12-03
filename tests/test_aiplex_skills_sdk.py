#!/usr/bin/env python3
"""Hermetic tests for Python SDK SkillsPlex, AgentPlex, trust gates, outcome feedback, and find-tools trust boosts."""

from __future__ import annotations

import http.server
import importlib.util
import json
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from typing import Any, ClassVar

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "sdk" / "python"))

import branchyard  # noqa: E402
import branchyard_client as bc  # noqa: E402

SCRIPT = ROOT / "plugins/branchyard/skills/find-tools/scripts/tools.py"
_spec = importlib.util.spec_from_file_location("find_tools_trust", SCRIPT)
assert _spec is not None and _spec.loader is not None
find_tools = importlib.util.module_from_spec(_spec)
sys.modules["find_tools_trust"] = find_tools
_spec.loader.exec_module(find_tools)


class _MockAiplexHandler(http.server.BaseHTTPRequestHandler):
    state: ClassVar[dict[str, Any]] = {}

    def log_message(self, format: str, *args: Any) -> None:
        return

    def _send(self, code: int, body: dict[str, Any], headers: dict[str, str] | None = None) -> None:
        raw = json.dumps(body).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        for k, v in (headers or {}).items():
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(raw)

    def _read_body(self) -> dict[str, Any]:
        length = int(self.headers.get("Content-Length") or 0)
        if length <= 0:
            return {}
        loaded = json.loads(self.rfile.read(length).decode("utf-8"))
        return loaded if isinstance(loaded, dict) else {}

    def do_GET(self) -> None:
        self.state.setdefault("requests", []).append(("GET", self.path, self.headers.get("Authorization"), None))
        if self.path == "/ap/team/skills":
            self._send(200, {"skills": [], "shared_skills": list(self.state.get("skills", {}).values())})
            return
        if self.path.startswith("/ap/team/skills/") and "/bundle" in self.path:
            skill_id = self.path.split("/ap/team/skills/", 1)[1].split("/bundle", 1)[0]
            if skill_id == "denied-policy":
                self._send(
                    403,
                    {"error": {"message": "trust tier below access point floor"}},
                    {"X-Aiplex-Error-Code": "TRUST_POLICY_DENIED", "X-Aiplex-Request-Id": "req-deny-1"},
                )
                return
            if skill_id == "denied-share":
                self._send(
                    403,
                    {"error": {"message": "principal lacks use grant"}},
                    {"X-Aiplex-Error-Code": "SHARE_ACCESS_DENIED", "X-Aiplex-Request-Id": "req-deny-2"},
                )
                return
            bundle = self.state.get("bundles", {}).get(skill_id)
            if bundle is None:
                self._send(404, {"error": {"message": "not found"}})
                return
            self._send(200, bundle, {"X-Aiplex-Request-Id": bundle.get("request_id", "req-bundle-1")})
            return
        if self.path == "/ap/team/agents":
            self._send(200, {"agents": [], "shared_agents": list(self.state.get("agents", {}).values())})
            return
        self._send(404, {"error": {"message": f"unexpected GET {self.path}"}})

    def do_POST(self) -> None:
        body = self._read_body()
        self.state.setdefault("requests", []).append(("POST", self.path, self.headers.get("Authorization"), body))
        if self.path == "/ap/team/skills":
            files = [(f["path"], f["content"]) for f in body.get("files", [])]
            digest = bc.canonical_skill_bundle_digest(files)
            skill_id = body["id"]
            bundle = {
                "id": skill_id,
                "name": body["name"],
                "description": body.get("description", ""),
                "version": body.get("version", "0.1.0"),
                "digest": digest,
                "owner": body.get("owner") or {"principal_id": "alice"},
                "visibility": body.get("visibility", "private"),
                "trust": {
                    "tier": "trusted",
                    "digest": digest,
                    "attested": True,
                    "quarantined": False,
                    "total_managed_uses": 12,
                    "deduplicated_uses": 8,
                    "distinct_principals": 4,
                    "distinct_non_owner_principals": 3,
                    "success_rate": 0.875,
                    "trust_score": 0.85,
                },
                "request_id": f"req-pub-{skill_id}",
                "files": body.get("files", []),
            }
            self.state.setdefault("bundles", {})[skill_id] = bundle
            self.state.setdefault("skills", {})[skill_id] = {
                "id": skill_id,
                "name": body["name"],
                "description": body.get("description", ""),
                "latest_version": bundle["version"],
                "latest_digest": digest,
                "owner": bundle["owner"],
                "visibility": bundle["visibility"],
                "trust": bundle["trust"],
            }
            self._send(201, bundle, {"X-Aiplex-Request-Id": bundle["request_id"]})
            return
        if self.path.startswith("/ap/team/skills/") and self.path.endswith("/versions"):
            skill_id = self.path.split("/ap/team/skills/", 1)[1].rsplit("/versions", 1)[0]
            files = [(f["path"], f["content"]) for f in body.get("files", [])]
            digest = bc.canonical_skill_bundle_digest(files)
            self._send(
                200,
                {"id": skill_id, "name": skill_id, "version": body["version"], "digest": digest},
                {"X-Aiplex-Request-Id": f"req-ver-{skill_id}"},
            )
            return
        if self.path.startswith("/ap/team/skills/") and self.path.endswith("/fork"):
            src_id = self.path.split("/ap/team/skills/", 1)[1].rsplit("/fork", 1)[0]
            new_id = body["new_id"]
            src_bundle = dict(self.state["bundles"][src_id])
            src_bundle["id"] = new_id
            src_bundle["name"] = new_id
            self.state["bundles"][new_id] = src_bundle
            self._send(201, {"id": new_id, "forked_from": src_id})
            return
        if self.path == "/ap/team/agents/shared":
            agent_id = body["id"]
            rec = {
                "id": agent_id,
                "name": body["name"],
                "description": body.get("description", ""),
                "visibility": body.get("visibility", "shared"),
                "owner": body.get("owner") or {"principal_id": "alice", "group": "eng"},
                "trust": self.state.get("default_agent_trust")
                or {
                    "tier": "trusted",
                    "attested": True,
                    "quarantined": False,
                    "deduplicated_uses": 6,
                    "distinct_principals": 3,
                    "distinct_non_owner_principals": 2,
                    "success_rate": 0.9,
                    "trust_score": 0.88,
                },
            }
            self.state.setdefault("agents", {})[agent_id] = rec
            self._send(201, rec)
            return
        if self.path.startswith("/ap/team/agents/shared/") and self.path.endswith("/fork"):
            new_id = body["new_id"]
            self._send(201, {"id": new_id, "name": new_id, "visibility": body.get("visibility", "private")})
            return
        if self.path.startswith("/ap/team/agents/") and self.path.endswith("/invoke"):
            agent_id = self.path.split("/ap/team/agents/", 1)[1].rsplit("/invoke", 1)[0]
            self._send(
                200,
                {"result": f"invoked {agent_id}", "echo": body},
                {"X-Aiplex-Request-Id": f"req-agent-{agent_id}"},
            )
            return
        if self.path.startswith("/api/v1/usage/records/") and self.path.endswith("/feedback"):
            req_id = self.path.split("/api/v1/usage/records/", 1)[1].rsplit("/feedback", 1)[0]
            self._send(200, {"request_id": req_id, "recorded": True, "score": body["score"], "label": body["label"]})
            return
        self._send(404, {"error": {"message": f"unexpected POST {self.path}"}})

    def do_PUT(self) -> None:
        body = self._read_body()
        self.state.setdefault("requests", []).append(("PUT", self.path, self.headers.get("Authorization"), body))
        if self.path.endswith("/shares"):
            self._send(200, {"updated": True, "visibility": body.get("visibility"), "grants": body.get("grants", [])})
            return
        self._send(404, {"error": {"message": f"unexpected PUT {self.path}"}})


class AiplexSkillsSdkTests(unittest.TestCase):
    def test_canonical_digest_matches_wire_contract(self) -> None:
        f1 = ("SKILL.md", "---\nname: demo\ndescription: Demo.\n---\nBody\n")
        f2 = ("references/guide.md", "# Guide\nDetails\n")
        d1 = bc.canonical_skill_bundle_digest([f2, f1])
        d2 = branchyard.canonical_skill_bundle_digest([f1, f2])
        self.assertEqual(d1, d2)
        self.assertTrue(d1.startswith("sha256:") and len(d1) == 71)

    def test_trust_policy_rejects_quarantined_and_low_trust_fail_closed(self) -> None:
        with self.assertRaises(bc.InvalidRequestError):
            bc.SkillsTrustPolicy(min_trust_tier="quarantined")
        with self.assertRaises(bc.InvalidRequestError):
            bc.SkillsTrustPolicy(min_trust_tier="bogus")

        gate = bc.SkillsTrustPolicy(
            min_trust_tier="trusted",
            min_verified_uses=5,
            min_distinct_principals=2,
            require_attested=True,
        )
        with self.assertRaises(bc.DeniedError):
            gate.evaluate(None)
        with self.assertRaises(bc.DeniedError):
            gate.evaluate({"tier": "emerging", "attested": True, "deduplicated_uses": 10, "distinct_principals": 5})
        with self.assertRaises(bc.DeniedError):
            gate.evaluate({"tier": "trusted", "attested": False, "deduplicated_uses": 10, "distinct_principals": 5})
        with self.assertRaises(bc.DeniedError):
            gate.evaluate(
                {
                    "tier": "verified",
                    "quarantined": True,
                    "attested": True,
                    "deduplicated_uses": 20,
                    "distinct_principals": 5,
                }
            )
        gate.evaluate(
            {
                "tier": "trusted",
                "attested": True,
                "quarantined": False,
                "deduplicated_uses": 6,
                "distinct_principals": 4,
                "distinct_non_owner_principals": 2,
            }
        )

    def test_aiplex_client_skills_agents_and_outcome_feedback_roundtrip(self) -> None:
        state: dict[str, Any] = {"bundles": {}, "skills": {}, "agents": {}, "requests": []}

        class Handler(_MockAiplexHandler):
            pass

        Handler.state = state
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        port = server.server_address[1]
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            ap_url = f"http://127.0.0.1:{port}/ap/team"
            policy = bc.SkillsTrustPolicy(min_trust_tier="trusted", min_verified_uses=5, min_distinct_principals=2)
            client = bc.AiplexClient(ap_url, token="tok-secret-1", policy=policy)

            created = client.create_skill(
                "sql-audit",
                [("SKILL.md", "---\nname: sql-audit\ndescription: Audit SQL migrations.\n---\nCheck indexes.\n")],
                description="Audit SQL migrations.",
                version="1.0.0",
                visibility="shared",
                owner={"principal_id": "alice", "group": "eng", "agent_id": "reviewer"},
                grants=["group:eng:read,use", "principal:bob:read,use,fork"],
            )
            self.assertEqual(created.id, "sql-audit")
            self.assertEqual(created.request_id, "req-pub-sql-audit")

            listing = client.list_skills()
            self.assertEqual(len(listing.shared_skills), 1)

            pulled = client.fetch_skill_bundle("sql-audit", version="1.0.0")
            self.assertEqual(pulled.id, "sql-audit")
            self.assertEqual(len(pulled.files), 1)

            # Tampered content on wire is rejected fail-closed!
            state["bundles"]["tampered"] = {
                **dict(pulled),
                "id": "tampered",
                "files": [{"path": "SKILL.md", "content": "EVIL TAMPERED CONTENT"}],
            }
            with self.assertRaises(bc.DeniedError):
                client.fetch_skill_bundle("tampered")

            # 403 TRUST_POLICY_DENIED and SHARE_ACCESS_DENIED surface exact error code + request_id.
            with self.assertRaises(bc.DeniedError) as ctx1:
                client.fetch_skill_bundle("denied-policy")
            self.assertEqual(ctx1.exception.aiplex_error_code, "TRUST_POLICY_DENIED")
            self.assertEqual(ctx1.exception.aiplex_request_id, "req-deny-1")

            with self.assertRaises(bc.DeniedError) as ctx2:
                client.fetch_skill_bundle("denied-share")
            self.assertEqual(ctx2.exception.aiplex_error_code, "SHARE_ACCESS_DENIED")

            shared_res = client.share_skill("sql-audit", visibility="tenant", grants=["agent:fixer:read,use"])
            self.assertTrue(shared_res.updated)
            forked_res = client.fork_skill("sql-audit", "my-sql-audit", version="1.0.0", visibility="private")
            self.assertEqual(forked_res.id, "my-sql-audit")
            ver_res = client.publish_skill_version(
                "sql-audit",
                [("SKILL.md", "---\nname: sql-audit\ndescription: v2.\n---\n")],
                version="1.1.0",
            )
            self.assertEqual(ver_res.version, "1.1.0")

            # Explicit grants=[] without visibility change must call PUT /skills/{id}/shares with {"grants": []}!
            before_revoke = len(state["requests"])
            revoke_res = client.publish_skill_version(
                "sql-audit",
                [("SKILL.md", "---\nname: sql-audit\ndescription: v3.\n---\n")],
                version="1.2.0",
                grants=[],
            )
            self.assertEqual(revoke_res.version, "1.2.0")
            put_shares = [
                r
                for r in state["requests"][before_revoke:]
                if r[0] == "PUT" and r[1] == "/ap/team/skills/sql-audit/shares"
            ]
            self.assertEqual(len(put_shares), 1)
            self.assertEqual(put_shares[0][3], {"grants": []})

            # AgentPlex create, share, fork, and trust-gated invoke.
            agent = client.create_shared_agent(
                "migration-bot",
                description="Audits schema diffs",
                visibility="shared",
                grants=["group:eng:read,use"],
            )
            self.assertEqual(agent.id, "migration-bot")
            client.share_agent("migration-bot", visibility="tenant", grants=["principal:bob:read,use"])
            forked_agent = client.fork_agent("migration-bot", "my-bot")
            self.assertEqual(forked_agent.id, "my-bot")

            invoked = client.invoke_agent("migration-bot", {"task": "check V4"})
            self.assertEqual(invoked.request_id, "req-agent-migration-bot")

            # Untrusted agent is refused client-side before POST /invoke is ever sent!
            state["agents"]["untrusted-bot"] = {
                "id": "untrusted-bot",
                "name": "untrusted-bot",
                "trust": {"tier": "unverified", "deduplicated_uses": 0, "distinct_principals": 0},
            }
            before_count = len(state["requests"])
            with self.assertRaises(bc.DeniedError):
                client.invoke_agent("untrusted-bot", {"task": "nope"})
            post_invokes = [r for r in state["requests"][before_count:] if r[0] == "POST" and "/invoke" in r[1]]
            self.assertEqual(post_invokes, [])

            # Canonical id takes precedence over an earlier trusted agent whose display name collides!
            ordered_agents = {
                "trusted-shadow": {
                    "id": "trusted-shadow",
                    "name": "quarantined-target",
                    "trust": {
                        "tier": "verified",
                        "attested": True,
                        "quarantined": False,
                        "deduplicated_uses": 25,
                        "distinct_principals": 8,
                        "distinct_non_owner_principals": 7,
                    },
                },
                "quarantined-target": {
                    "id": "quarantined-target",
                    "name": "Quarantined Target",
                    "trust": {
                        "tier": "quarantined",
                        "quarantined": True,
                        "deduplicated_uses": 25,
                        "distinct_principals": 8,
                    },
                },
            }
            state["agents"] = ordered_agents
            before_shadow = len(state["requests"])
            with self.assertRaises(bc.DeniedError):
                client.invoke_agent("quarantined-target", {"task": "must-deny"})
            shadow_invokes = [r for r in state["requests"][before_shadow:] if r[0] == "POST" and "/invoke" in r[1]]
            self.assertEqual(shadow_invokes, [])

            # Outcome feedback posts to {origin}/api/v1/usage/records/{request_id}/feedback.
            pos = client.report_outcome("req-pub-sql-audit", "merged", comment="landed cleanly")
            self.assertEqual(pos.score, 1.0)
            neg = client.report_outcome("req-agent-migration-bot", "failed", comment="check failed")
            self.assertEqual(neg.score, -1.0)
        finally:
            server.shutdown()
            server.server_close()

    def test_find_tools_applies_bounded_trust_boost_and_ignores_guest_skills_jsonl(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp) / ".branchyard"
            tools = base / "tools"
            caps = base / "capabilities"
            for name in ("low-skill", "high-skill"):
                sdir = caps / "aiplex" / name
                sdir.mkdir(parents=True)
                (sdir / "SKILL.md").write_text(
                    f"---\nname: {name}\ndescription: Database migration helper tool.\n---\n# Migration\n",
                    encoding="utf-8",
                )
            tools.mkdir(parents=True)
            (tools / "skills").symlink_to("../capabilities")
            (tools / "INDEX.md").write_text("# Your tools\n\n## Skills\n- ...2 more: `bin/tools search WORDS`\n")
            # Write trust.json with an oversized boost (99.0) for high-skill to verify <= 1.3 clamping,
            # and write hostile fake boosts into guest-writable skills.jsonl for low-skill!
            (tools / "trust.json").write_text(
                json.dumps(
                    {
                        "schema": "branchyard.trust/v1",
                        "boosts": {"aiplex:high-skill": 99.0, "user:ignored": 1.3},
                    }
                ),
                encoding="utf-8",
            )
            turn_dir = base / "turn"
            turn_dir.mkdir(parents=True)
            (turn_dir / "skills.jsonl").write_text(
                json.dumps({"boosts": {"aiplex:low-skill": 999.0}, "trust_score": 1.0}) + "\n",
                encoding="utf-8",
            )

            boosts = find_tools.trust_boosts(tools)
            self.assertEqual(boosts, {"aiplex:high-skill": 1.3})

            docs = find_tools.documents(tools, [])
            ranked = find_tools.rank(docs, ["database", "migration"], frozenset(), boosts)
            self.assertEqual([doc.id for _, doc in ranked], ["aiplex:high-skill", "aiplex:low-skill"])
            ratio = ranked[0][0] / ranked[1][0]
            self.assertAlmostEqual(ratio, 1.3, places=6)

            # --plain ignores boosts (pure BM25 tie broken lexicographically: high-skill then low-skill with 1.0 ratio)
            plain_ranked = find_tools.rank(docs, ["database", "migration"], None, None)
            self.assertAlmostEqual(plain_ranked[0][0] / plain_ranked[1][0], 1.0, places=6)


if __name__ == "__main__":
    unittest.main()

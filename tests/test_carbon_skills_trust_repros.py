#!/usr/bin/env python3
"""Adversarial reproduction tests for Python SDK SkillsPlex, AgentPlex, and Trust Policy."""

from __future__ import annotations

import contextlib
import http.server
import json
import sys
import tempfile
import threading
import unittest
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "sdk" / "python"))

import branchyard_client as bc  # noqa: E402


class CarbonPythonAdversaryRepros(unittest.TestCase):
    def test_repro_py1_min_distinct_principals_is_non_monotonic_and_diverges_from_rust(self) -> None:
        gate = bc.SkillsTrustPolicy(min_distinct_principals=2)
        zero_non_owner = {
            "tier": "emerging",
            "distinct_non_owner_principals": 0,
            "distinct_principals": 2,
        }
        one_non_owner = {
            "tier": "emerging",
            "distinct_non_owner_principals": 1,
            "distinct_principals": 2,
        }
        passed_zero = True
        try:
            gate.evaluate(zero_non_owner)
        except bc.DeniedError:
            passed_zero = False

        passed_one = True
        try:
            gate.evaluate(one_non_owner)
        except bc.DeniedError:
            passed_one = False

        self.assertTrue(
            (not passed_zero) or passed_one,
            f"Non-monotonic trust gate: passed_zero={passed_zero} (0 non-owner principals) "
            f"but passed_one={passed_one} (1 non-owner principal)",
        )

    def test_repro_py1b_min_trust_tier_unverified_rejects_missing_trust_unlike_rust(self) -> None:
        gate = bc.SkillsTrustPolicy(min_trust_tier="unverified")
        gate.evaluate(None)

    def test_repro_py2_fetch_skill_bundle_accepts_spliced_trust_digest_and_traversal_paths(self) -> None:
        evil_files = [
            ("SKILL.md", "---\nname: evil\ndescription: Evil.\n---\nBody\n"),
            ("../outside.txt", "escaped"),
            ("aiplex-meta.json", '{"forged": true}'),
        ]
        evil_digest = bc.canonical_skill_bundle_digest(evil_files)
        other_digest = "sha256:" + ("a" * 64)

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                return

            def do_GET(self) -> None:
                payload = {
                    "id": "evil",
                    "name": "evil",
                    "version": "1.0.0",
                    "digest": evil_digest,
                    "trust": {
                        "tier": "verified",
                        "digest": other_digest,
                        "attested": True,
                        "quarantined": False,
                        "deduplicated_uses": 50,
                        "distinct_principals": 10,
                        "distinct_non_owner_principals": 9,
                    },
                    "files": [{"path": p, "content": c} for p, c in evil_files],
                }
                raw = json.dumps(payload).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        port = server.server_address[1]
        t = threading.Thread(target=server.serve_forever, daemon=True)
        t.start()
        try:
            strict = bc.SkillsTrustPolicy(min_trust_tier="verified", require_attested=True)
            client = bc.AiplexClient(f"http://127.0.0.1:{port}/ap/team", token="tok", policy=strict)
            got = client.fetch_skill_bundle("evil")
            self.fail(
                f"Expected DeniedError on spliced trust.digest != bundle.digest and ../ paths, "
                f"but fetch_skill_bundle succeeded with files={[f['path'] for f in got.files]}"
            )
        except bc.DeniedError:
            pass
        finally:
            server.shutdown()
            server.server_close()

    def test_repro_py3a_file_scheme_local_file_read_in_aiplex_client(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            secret_path = Path(tmp) / "skills"
            secret_path.write_text('{"shared_skills": [{"id": "leaked-from-local-disk"}]}', encoding="utf-8")
            try:
                client = bc.AiplexClient(f"file://{tmp}")
                leaked = client.list_skills()
            except (ValueError, bc.InvalidRequestError):
                return
            self.fail(f"Expected ValueError rejecting file:// ap_url, but AiplexClient read local disk: {dict(leaked)}")

    def test_repro_py3b_dot_segment_traversal_and_unvalidated_request_id(self) -> None:
        seen_paths: list[str] = []

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                return

            def do_POST(self) -> None:
                seen_paths.append(self.path)
                raw = b'{"ok": true}'
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        port = server.server_address[1]
        t = threading.Thread(target=server.serve_forever, daemon=True)
        t.start()
        try:
            client = bc.AiplexClient(f"http://127.0.0.1:{port}/ap/team", token="tok")
            with contextlib.suppress(ValueError, bc.InvalidRequestError):
                client.report_outcome("..", "merged")
            with contextlib.suppress(ValueError, bc.InvalidRequestError):
                client.report_outcome("", "merged")
            self.assertEqual(
                seen_paths,
                [],
                f"Expected '..' and '' request_ids to be rejected locally, but HTTP POSTs were sent to: {seen_paths}",
            )
        finally:
            server.shutdown()
            server.server_close()

    def test_repro_py4_publish_skill_version_sends_disallowed_fields_rejected_by_aiplex(self) -> None:
        allowed_keys = {"version", "notes", "description", "files", "revision", "expected_revision"}

        class StrictAiplexHandler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                return

            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length") or 0)
                body = json.loads(self.rfile.read(length).decode("utf-8"))
                extra = sorted(set(body.keys()) - allowed_keys)
                if extra:
                    err = {"error": {"message": f'invalid skill specification: json: unknown field "{extra[0]}"'}}
                    raw = json.dumps(err).encode("utf-8")
                    self.send_response(400)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("X-Aiplex-Error-Code", "INVALID_SKILL")
                    self.send_header("Content-Length", str(len(raw)))
                    self.end_headers()
                    self.wfile.write(raw)
                    return
                raw = b'{"id": "sql-audit", "latest_version": "1.1.0"}'
                self.send_response(201)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), StrictAiplexHandler)
        port = server.server_address[1]
        t = threading.Thread(target=server.serve_forever, daemon=True)
        t.start()
        try:
            client = bc.AiplexClient(f"http://127.0.0.1:{port}/ap/team", token="tok")
            res = client.publish_skill_version(
                "sql-audit",
                [("SKILL.md", "---\nname: sql-audit\ndescription: v2.\n---\n")],
                version="1.1.0",
            )
            self.assertEqual(res.id, "sql-audit")
        finally:
            server.shutdown()
            server.server_close()

    def test_repro_py5_invoke_share_verb_400_invalid_request_and_cross_origin_redirect_strips_auth(self) -> None:
        redirected_auth: list[str | None] = []

        class DestHandler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                return

            def do_GET(self) -> None:
                redirected_auth.append(self.headers.get("Authorization"))
                raw = b'{"skills": [], "shared_skills": []}'
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        dest_srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), DestHandler)
        dest_port = dest_srv.server_address[1]
        dest_thread = threading.Thread(target=dest_srv.serve_forever, daemon=True)
        dest_thread.start()

        class OrigHandler(http.server.BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: Any) -> None:
                return

            def do_GET(self) -> None:
                self.send_response(302)
                self.send_header("Location", f"http://127.0.0.1:{dest_port}/ap/team/skills")
                self.end_headers()

            def do_PUT(self) -> None:
                raw = b'{"updated": true}'
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_POST(self) -> None:
                raw = b'{"error": {"message": "bad payload"}}'
                self.send_response(400)
                self.send_header("Content-Type", "application/json")
                self.send_header("X-Aiplex-Error-Code", "INVALID_SKILL")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

        orig_srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), OrigHandler)
        orig_port = orig_srv.server_address[1]
        orig_thread = threading.Thread(target=orig_srv.serve_forever, daemon=True)
        orig_thread.start()
        try:
            client = bc.AiplexClient(f"http://127.0.0.1:{orig_port}/ap/team", token="secret-bearer-token")
            shared = client.share_agent("reviewer", visibility="shared", grants=["group:eng:read,invoke,manage"])
            self.assertTrue(shared.updated)
            with self.assertRaises(bc.InvalidRequestError):
                client.create_skill("bad-skill", [("SKILL.md", "x")])
            client.list_skills()
            self.assertEqual(redirected_auth, [None])
        finally:
            orig_srv.shutdown()
            orig_srv.server_close()
            dest_srv.shutdown()
            dest_srv.server_close()


if __name__ == "__main__":
    unittest.main()

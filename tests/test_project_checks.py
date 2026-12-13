"""Replay Rust regressions through the same scanners as the standalone checks."""

import json
import sys
import tempfile
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "tools"))
import analysis_core
import project_checks as project

SOURCE = "crates/demo/src/lib.rs"
BAN = """[[ban]]
id = "test-codec"
pattern = "fn old_codec"
use = "the shared codec"
"""


class ProjectChecks(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.write(project.BANLIST, BAN)
        self.write(project.check_wire.RATCHET, "{}")
        self.write(project.silent.RATCHET, '{"reads": {}}')

    def write(self, path, data):
        target = self.root / path
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(data, encoding="utf-8")

    def test_chunks_headers_and_framing_include_the_actual_line(self):
        manifest = "crates/demo/Cargo.toml"
        self.write(manifest, '[dependencies]\nhttparse = "1"')
        self.write(SOURCE, 'fn read_head() {\nlet v = "HTTP/1.1";\nf("Content-Length", "Transfer-Encoding");\n}')
        self.write("crates/demo/tests/http.rs", "fn chunk(s: &str) {\nu32::from_str_radix(s, 16);\n}")
        expected = [
            ("WIRE001", "crates/demo/tests/http.rs", 2),
            ("WIRE002", manifest, 2),
            ("WIRE003", SOURCE, 1),
            ("WIRE003", SOURCE, 3),
        ]
        self.assertCountEqual([(x.rule, x.path, x.line) for x in project.wire(self.root)], expected)

    def test_headers_split_over_lines_still_count(self):
        self.write(SOURCE, 'const PROTOCOL: &str = "HTTP/1.1";\nfn\nread_head() {}')
        (hit,) = project.wire(self.root)
        self.assertEqual((hit.rule, hit.line), ("WIRE003", 2))

    def test_report_distinguishes_a_lost_read_from_a_poisoned_lock_without_leaking_source(self):
        self.write(
            SOURCE,
            "fn f() {\nlet x = fs::read(private_value).ok();\n"
            "m.lock().unwrap_or_else(\n|err| err.into_inner());\n}\n"
            "#[cfg(test)]\nfn fixture() { let test = fs::read(p).ok(); }",
        )
        result = project.silent_failures(self.root)
        self.assertCountEqual([(x.rule, x.line) for x in result], [("SILENT001", 2), ("SILENT002", 4)])
        self.assertNotIn("private_value", repr(result))

    def test_use_the_replacement_from_the_banlist(self):
        self.write(SOURCE, "// fn old_codec\nfn old_codec() {}")
        (hit,) = project.handrolled(self.root)
        self.assertEqual((hit.rule, hit.path, hit.line), ("CODEC001", SOURCE, 2))
        self.assertIn("the shared codec", hit.guidance)

    def test_allowance_equality_then_removal(self):
        checks = project.checks()
        self.assertEqual(set(checks), {"wire", "silent", "handrolled"})
        self.write(SOURCE, 'fn old_codec() {\nfs::read(p).ok();\nheader("content-length");\n}')
        self.write(project.check_wire.RATCHET, json.dumps({"framing_literals": {SOURCE: 1}}))
        self.write(project.silent.RATCHET, json.dumps({"reads": {SOURCE: {"count": 1, "why": "legacy"}}}))
        self.write(project.BANLIST, BAN + f'[[allow]]\nban="test-codec"\npath="{SOURCE}"\ncount=1\nreason="legacy"\n')
        for check in checks.values():
            self.assertEqual(check(self.root), [])
        (self.root / SOURCE).unlink()
        for check in checks.values():
            (stale,) = check(self.root)
            self.assertEqual(stale.rule, "RATCHET001")
            self.assertIn(SOURCE, (self.root / stale.path).read_text().splitlines()[stale.line - 1])

    def test_adding_an_occurrence_does_not_change_the_existing_fingerprint(self):
        self.write(SOURCE, "fs::read(existing).ok();")
        (first,) = project.silent_failures(self.root)
        before = analysis_core.record(self.root.resolve(), "silent", first, {})
        self.write(SOURCE, "fs::read(other).ok();\nfs::read(existing).ok();")
        new, existing = project.silent_failures(self.root)
        after = analysis_core.record(self.root.resolve(), "silent", existing, {})
        self.assertEqual(before["fingerprint"], after["fingerprint"])
        self.assertNotEqual(
            before["fingerprint"], analysis_core.record(self.root.resolve(), "silent", new, {})["fingerprint"]
        )

    def test_missing_fallback_reason(self):
        self.write(SOURCE, "fn f() { fs::read(p).ok(); }")
        self.write(project.silent.RATCHET, json.dumps({"reads": {SOURCE: {"count": 1}}}))
        (hit,) = project.silent_failures(self.root)
        self.assertEqual((hit.rule, hit.path), ("RATCHET001", project.silent.RATCHET))

    def test_invalid_policy_is_an_analysis_error(self):
        self.write(project.BANLIST, '[[ban]]\nid="no_pattern"')
        with self.assertRaises(ValueError):
            project.handrolled(self.root)
        (self.root / project.check_wire.RATCHET).unlink()
        with self.assertRaises(FileNotFoundError):
            project.wire(self.root)


if __name__ == "__main__":
    unittest.main()

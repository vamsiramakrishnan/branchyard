#!/usr/bin/env python3
"""tools/docs_facts.py and the date rule of tools/check_docs.py on a copy of the
tree: a fact derived from the code cannot be hand-edited or go stale, a new
route needs documenting, the allowlist only shrinks, and an opening date line
cannot be older than a dated section below it."""

import json
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(REPO / "tools"))
import check_docs  # noqa: E402

KEEP = shutil.ignore_patterns("target", "node_modules", "__pycache__", ".git")


def copy_tree(root):
    for name in ("Cargo.toml", "vendor.lock.json", "vendor.patches.json", "README.md", "CONTRIBUTING.md"):
        shutil.copy(REPO / name, root / name)
    for name in ("docs", "tools", "patches"):
        shutil.copytree(REPO / name, root / name, ignore=KEEP)
    shutil.copytree(REPO / "evals/skills/scenarios", root / "evals/skills/scenarios", ignore=KEEP)
    (root / "plugins/branchyard").mkdir(parents=True)
    shutil.copy(REPO / "plugins/branchyard/capabilities.json", root / "plugins/branchyard/capabilities.json")
    for crate in (REPO / "crates").iterdir():
        for part in ("Cargo.toml", "src", "tests"):
            source = crate / part
            target = root / "crates" / crate.name / part
            if source.is_dir():
                shutil.copytree(source, target, ignore=shutil.ignore_patterns("fixtures", "*.js"))
            elif source.exists():
                target.parent.mkdir(parents=True, exist_ok=True)
                shutil.copy(source, target)

    asset = Path("crates/branchyard-server/src/companion/assets/artifact-preview.js")
    shutil.copy(REPO / asset, root / asset)


class Tree(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)
        copy_tree(self.root)

    def tearDown(self):
        self.tmp.cleanup()

    def run_tool(self, *args):
        return subprocess.run(
            [sys.executable, str(self.root / "tools" / args[0]), *args[1:]], capture_output=True, text=True
        )

    def facts(self, *args):
        return self.run_tool("docs_facts.py", *args)

    def edit(self, rel, old, new):
        path = self.root / rel
        text = path.read_text()
        self.assertIn(old, text)
        path.write_text(text.replace(old, new, 1))


class DocsFacts(Tree):
    def test_preview_bounds_follow_the_service_and_component(self):
        self.edit("crates/branchyard-server/src/preview/mod.rs", "1..=64", "1..=32")
        self.edit(
            "crates/branchyard-server/src/companion/assets/artifact-preview.js",
            "var limit = viewer ? 200 : 100",
            "var limit = viewer ? 150 : 100",
        )
        self.assertNotEqual(self.facts("--check").returncode, 0)
        self.assertEqual(self.facts("--write").returncode, 0)
        data = json.loads((self.root / "docs/facts.json").read_text())
        self.assertEqual(data["artifact_preview"], {"page_cap": 32, "row_page": 150})
        self.assertIn(
            "<!-- fact:artifact_preview.page_cap -->32<!-- /fact -->",
            (self.root / "docs/artifact-previews.md").read_text(),
        )
        self.assertEqual(self.facts("--check").returncode, 0)

    def test_document_skill_metadata_is_generated_from_the_catalog(self):
        path = self.root / "plugins/branchyard/capabilities.json"
        catalog = json.loads(path.read_text())
        catalog["skills"][0]["description"] = "Updated capability description."
        path.write_text(json.dumps(catalog))
        self.assertNotEqual(self.facts("--check").returncode, 0)
        self.assertEqual(self.facts("--write").returncode, 0)
        text = (self.root / "docs/artifact-toolkit.md").read_text()
        self.assertIn("Updated capability description.", text)
        self.assertEqual(self.facts("--check").returncode, 0)

    def test_the_repository_is_current(self):
        done = subprocess.run(
            [sys.executable, str(REPO / "tools" / "docs_facts.py"), "--check"], capture_output=True, text=True
        )
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)

    def test_a_vendored_file_added_without_write_fails(self):
        lock = self.root / "vendor.lock.json"
        data = json.loads(lock.read_text())
        extra = dict(data["files"][0], path="vendor/scion/EXTRA.md")
        data["files"].append(extra)
        lock.write_text(json.dumps(data, indent=2) + "\n")
        done = self.facts("--check")
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("stale", done.stderr)
        self.assertEqual(self.facts("--write").returncode, 0)
        self.assertEqual(self.facts("--check").returncode, 0)
        validation = (self.root / "docs" / "validation.md").read_text()
        count = len(data["files"])
        self.assertIn(f"<!-- fact:vendor.files -->{count}<!-- /fact -->", validation)

    def test_a_hand_edited_fact_fails(self):
        self.edit("docs/status.md", "<!-- fact:vendor.files -->", "<!-- fact:vendor.files -->1")
        done = self.facts("--check")
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("docs/status.md", done.stderr)
        self.assertEqual(self.facts("--write").returncode, 0)
        self.assertEqual(self.facts("--check").returncode, 0)

    def test_an_unknown_region_fails(self):
        self.edit("docs/status.md", "<!-- fact:vendor.files -->", "<!-- fact:no.such.fact -->")
        done = self.facts("--check")
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("unknown fact region", done.stderr)

    def test_a_marker_quoted_in_code_is_documentation_not_a_region(self):
        with (self.root / "CONTRIBUTING.md").open("a") as page:
            page.write("\nWrite `<!-- fact:made.up -->x<!-- /fact -->` around it.\n")
        self.assertEqual(self.facts("--check").returncode, 0)

    def test_a_changed_runtime_prefix_list_reaches_the_docs(self):
        self.edit("crates/branchyard-runtime/src/lib.rs", '    "AIPLEX",\n];', '    "AIPLEX",\n    "MISTRAL",\n];')
        self.edit("crates/branchyard-runtime/src/lib.rs", "[&str; 8]", "[&str; 9]")
        self.assertNotEqual(self.facts("--check").returncode, 0)
        self.assertEqual(self.facts("--write").returncode, 0)
        self.assertIn("`MISTRAL*`", (self.root / "docs" / "provisioning.md").read_text())

    def test_a_changed_stage_row_reaches_the_concepts_page(self):
        stage = "crates/branchyard/src/stage.rs"
        self.edit(stage, '"Its turn failed."', '"Its turn failed for good."')
        self.assertNotEqual(self.facts("--check").returncode, 0)
        self.assertEqual(self.facts("--write").returncode, 0)
        concepts = (self.root / "docs" / "concepts.md").read_text()
        self.assertIn("| `failed` | `needs_you` | Its turn failed for good. |", concepts)
        self.edit(stage, '"Its turn failed for good."', "FAILED")
        done = self.facts("--check")
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("a row of STAGES", done.stderr)

    def test_derivative_counts_come_from_the_manifests(self):
        ports = json.loads((self.root / "patches" / "ports.json").read_text())
        validation = (self.root / "docs" / "validation.md").read_text()
        count = len(ports["derivatives"])
        self.assertIn(f"<!-- fact:derivatives.ports -->{count}<!-- /fact -->", validation)
        sources = sum(len(s) for d in ports["derivatives"] for s in d["from"].values())
        self.assertIn(f"<!-- fact:derivatives.ports_sources -->{sources}<!-- /fact -->", validation)
        ports["derivatives"].pop()
        (self.root / "patches" / "ports.json").write_text(json.dumps(ports, indent=2) + "\n")
        done = self.facts("--check")
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("docs/validation.md", done.stderr)
        self.assertEqual(self.facts("--write").returncode, 0)
        validation = (self.root / "docs" / "validation.md").read_text()
        self.assertIn(f"<!-- fact:derivatives.ports -->{count - 1}<!-- /fact -->", validation)

    def test_the_qualification_page_takes_the_prefix_list_from_the_runtime(self):
        self.edit("crates/branchyard-runtime/src/lib.rs", '    "AIPLEX",\n];', '    "AIPLEX",\n    "MISTRAL",\n];')
        self.edit("crates/branchyard-runtime/src/lib.rs", "[&str; 8]", "[&str; 9]")
        self.assertEqual(self.facts("--write").returncode, 0)
        self.assertIn("`MISTRAL*`", (self.root / "docs" / "qualification" / "README.md").read_text())

    def test_the_harness_table_follows_the_compatibility_page(self):
        status = self.root / "docs" / "status.md"
        before = status.read_text()
        self.assertIn("| DeepSeek Harness | `deepseek-harness-acp` (default) | live-qualified | 9 of 9 pass,", before)
        self.assertIn("| Aider | none | not built |", before)
        self.assertIn("| Goose | `goose-acp` (default) | unqualified | not run |", before)
        self.edit(
            "docs/compatibility.md",
            "[9 of 9 pass](qualification/deepseek-harness-acp.json)",
            "[8 of 9 pass](qualification/deepseek-harness-acp.json)",
        )
        done = self.facts("--check")
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("docs/status.md", done.stderr)
        self.assertEqual(self.facts("--write").returncode, 0)
        after = status.read_text()
        self.assertIn("| DeepSeek Harness | `deepseek-harness-acp` (default) | partial | 8 of 9 pass,", after)
        counts = re.search(
            r"cover (\d+) of (\d+) harness targets: (\d+) live-qualified, (\d+) partial and (\d+) unqualified", after
        )
        self.assertIsNotNone(counts)
        live, partial = int(counts.group(3)), int(counts.group(4))
        self.assertEqual(live, int(re.search(r"(\d+) live-qualified", before).group(1)) - 1)
        self.assertEqual(partial, int(re.search(r"(\d+) partial", before).group(1)) + 1)

    def test_the_test_count_is_printed_not_committed(self):
        # A committed count changed in almost every pull request, so any two open ones conflicted on it.
        crate = self.root / "crates/branchyard-wire/src/lib.rs"
        before = self.facts("--tests").stdout
        crate.write_text(crate.read_text() + "\n#[test]\nfn counted() {}\n")
        after = self.facts("--tests")
        self.assertEqual(after.returncode, 0)
        total = re.compile(r"^\s*(\d+)\s+\d+ ignored  total$", re.M)
        self.assertEqual(int(total.search(after.stdout)[1]), int(total.search(before)[1]) + 1)
        self.assertEqual(self.facts("--check").returncode, 0, "a new test changes no committed file")
        self.assertNotIn("tests", json.loads((self.root / "docs/facts.json").read_text()))

    def test_a_test_count_region_is_refused(self):
        self.edit(
            "docs/validation.md",
            "`python3 tools/docs_facts.py --tests` counts",
            "<!-- fact:tests.total -->1<!-- /fact --> `python3 tools/docs_facts.py --tests` counts",
        )
        done = self.facts("--check")
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("unknown fact region 'tests.total'", done.stderr)

    def test_a_new_route_must_be_documented(self):
        api = self.root / "crates/branchyard-server/src/api.rs"
        api.write_text(api.read_text() + '\nfn extra() { r.route("/v1/repos/{repo}/frobnicate", get(f)); }\n')
        self.assertEqual(self.facts("--write").returncode, 0)
        done = self.facts("--check")
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("/v1/repos/{repo}/frobnicate", done.stderr)
        with (self.root / "docs" / "server.md").open("a") as server:
            server.write("\n| `GET /v1/repos/{repo}/frobnicate` | Frobnicate | `Frob` |\n")
        self.assertEqual(self.facts("--check").returncode, 0)

    def test_the_allowlist_only_shrinks(self):
        with (self.root / "tools" / "docs_facts_allow.txt").open("a") as allow:
            allow.write("/v1/repos/{repo}/branches\n")
        done = self.facts("--check")
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("remove it", done.stderr)

    def test_an_allowed_undocumented_route_passes(self):
        api = self.root / "crates/branchyard-server/src/api.rs"
        api.write_text(api.read_text() + '\nfn extra() { r.route("/v1/frobnicate", get(f)); }\n')
        self.assertEqual(self.facts("--write").returncode, 0)
        self.assertNotEqual(self.facts("--check").returncode, 0)
        with (self.root / "tools" / "docs_facts_allow.txt").open("a") as allow:
            allow.write("/v1/frobnicate\n")
        self.assertEqual(self.facts("--check").returncode, 0)

    def test_skill_eval_scenario_counts_follow_the_scenario_files(self):
        before = json.loads((self.root / "docs/facts.json").read_text())["skill_eval"]
        total = before["scenarios"]
        helpers = before["by_area"]["helpers"]
        self.assertEqual(total, sum(before["by_area"].values()))

        # Add one scenario to helpers.toml: --check fails until --write updates
        # facts.json and all three current-count docs without touching dated history.
        helpers_toml = self.root / "evals/skills/scenarios/helpers.toml"
        helpers_toml.write_text(
            helpers_toml.read_text()
            + '\n[[scenario]]\nid = "helper-extra-check"\narea = "helpers"\n'
            + 'prompt = "Delegate a quick check."\nhelpers = true\nexpect_helpers = ["own"]\n'
        )
        done = self.facts("--check")
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("stale", done.stderr)

        self.assertEqual(self.facts("--write").returncode, 0)
        after = json.loads((self.root / "docs/facts.json").read_text())["skill_eval"]
        self.assertEqual(after["scenarios"], total + 1)
        self.assertEqual(after["by_area"]["helpers"], helpers + 1)

        for rel in ("docs/README.md", "docs/tools-model.md", "docs/skill-eval.md"):
            self.assertIn(
                f"<!-- fact:skill_eval.scenarios -->{total + 1}<!-- /fact -->",
                (self.root / rel).read_text(),
                rel,
            )
        skill_eval_doc = (self.root / "docs/skill-eval.md").read_text()
        self.assertIn(f"<!-- fact:skill_eval.area.helpers -->{helpers + 1}<!-- /fact -->", skill_eval_doc)
        # Historical dated result rows stay untouched.
        self.assertIn("| Measure (72 scenarios, 70 ids) |", skill_eval_doc)
        self.assertEqual(self.facts("--check").returncode, 0)


class DateOrder(unittest.TestCase):
    def problems(self, text):
        return check_docs.date_problems(REPO / "docs" / "dated.md", text)

    def test_the_repository_dates_run_forwards(self):
        done = subprocess.run([sys.executable, str(REPO / "tools" / "check_docs.py")], capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stdout + done.stderr)

    def test_an_opening_date_older_than_a_status_paragraph_fails(self):
        found = self.problems(
            "# Dated\n\nWritten 30 September 2026 from studies.\n\n**Status, 3 October 2026.** Done.\n"
        )
        self.assertEqual(len(found), 1)
        self.assertIn("docs/dated.md:5", found[0])

    def test_a_table_row_dated_after_the_opening_line_fails(self):
        self.assertEqual(
            len(
                self.problems(
                    "# Dated\n\nPrepared 1 October 2026.\n\n| Check | Result |\n|---|---|\n"
                    "| Sync | 3 October 2026, hermetic |\n"
                )
            ),
            1,
        )

    def test_an_updated_opening_line_passes(self):
        self.assertEqual(
            self.problems(
                "# Dated\n\nWritten 30 September 2026 and updated 3 October 2026.\n\n"
                "**Status, 3 October 2026.** Done.\n"
            ),
            [],
        )

    def test_a_page_without_an_opening_date_is_not_checked(self):
        self.assertEqual(self.problems("# Dated\n\nNothing here.\n\n**Status, 3 October 2026.** Done.\n"), [])


if __name__ == "__main__":
    unittest.main()

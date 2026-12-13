#!/usr/bin/env python3
"""tools/check.py: step selection, --fast and --fix, the verdict and exit code, and the
step table against .github/workflows/check.yml (and what that workflow promises: one run per
change, no job that repeats another, a cache on every job that compiles, actions pinned to a
commit, the cargo gates in parallel jobs that test every crate once, still run every step
the single `controls` job ran, and leave `controls` green only when all of them pass, and the
tests run by nextest's `ci` profile with their doctests beside them). A fake step table runs
the runner; no cargo."""

import ast
import contextlib
import importlib.util
import io
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("check", ROOT / "tools" / "check.py")
assert spec is not None and spec.loader is not None
check = importlib.util.module_from_spec(spec)
spec.loader.exec_module(check)

WORKFLOW = (ROOT / ".github/workflows/check.yml").read_text()
NIGHTLY = (ROOT / ".github/workflows/nightly.yml").read_text()
NEXTEST = (ROOT / ".config/nextest.toml").read_text()


def fake(name, code=0, *, job="controls", cargo=False, fix=False, lines=("ok",)):
    """A step that prints `lines` and exits with `code`."""
    script = "import sys; " + "".join(f"print({line!r}); " for line in lines) + f"sys.exit({code})"
    return check.Step(name, job, (sys.executable, "-c", script), cargo=cargo, fix=fix)


def run(steps, *argv):
    """main() over a fake table: (exit code, output lines)."""
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        code = check.main(list(argv), steps=steps)
    return code, out.getvalue().splitlines()


class Verdict(unittest.TestCase):
    def test_passing_steps_print_ok_and_pass(self):
        code, lines = run((fake("a"), fake("b")))
        self.assertEqual(code, 0)
        self.assertEqual(lines, ["ok      a", "ok      b", "check: PASSED"])

    def test_a_failing_step_prints_its_last_lines_and_fails(self):
        output = [f"line {number}" for number in range(30)]
        code, lines = run((fake("a", code=1, lines=output),))
        self.assertEqual(code, 1)
        self.assertEqual(lines[0], "FAILED  a")
        self.assertIn("    line 29", lines)
        self.assertIn("    line 10", lines)
        self.assertNotIn("    line 9", lines)
        self.assertEqual(lines[-1], "check: FAILED (1 step)")

    def test_without_keep_going_the_run_stops_at_the_first_failure(self):
        code, lines = run((fake("a", code=1), fake("b")))
        self.assertEqual(code, 1)
        self.assertFalse(any(line.endswith(" b") for line in lines), lines)
        self.assertEqual(lines[-1], "check: FAILED (1 step)")

    def test_keep_going_runs_every_step_and_counts_each_failure(self):
        code, lines = run((fake("a", code=1), fake("b", code=1), fake("c")), "--keep-going")
        self.assertEqual(code, 1)
        self.assertIn("ok      c", lines)
        self.assertEqual(lines[-1], "check: FAILED (2 steps)")

    def test_parallel_steps_print_in_table_order_whatever_order_they_finish(self):
        # `slow` finishes only once `last` has run (it waits for the marker `last` writes),
        # so with three workers the finishing order is the reverse of the table's.
        marker = Path(tempfile.mkdtemp()) / "last-ran"
        self.addCleanup(shutil.rmtree, marker.parent)
        wait = f"import os, time\nwhile not os.path.exists({str(marker)!r}): time.sleep(0.01)\nprint('z')"
        slow = check.Step("slow", "controls", (sys.executable, "-c", wait))
        last = check.Step("last", "controls", (sys.executable, "-c", f"open({str(marker)!r}, 'w').close()"))
        code, lines = run((slow, fake("quick"), last), "--jobs", "3")
        self.assertEqual(code, 0)
        self.assertEqual(lines, ["ok      slow", "ok      quick", "ok      last", "check: PASSED"])

    def test_one_job_is_the_serial_run(self):
        code, lines = run((fake("a"), fake("b", code=1), fake("c")), "--jobs", "1")
        self.assertEqual(code, 1)
        self.assertEqual(lines[:2], ["ok      a", "FAILED  b"])
        self.assertFalse(any(line.endswith(" c") for line in lines), lines)

    def test_a_failed_rewrite_still_stops_before_any_parallel_check(self):
        code, lines = run((fake("fix", code=1, fix=True), fake("a"), fake("b")), "--fix", "--jobs", "4")
        self.assertEqual(code, 1)
        self.assertEqual([line for line in lines if line.startswith(("ok", "FAILED"))], ["FAILED  fix"])

    def test_zero_jobs_is_a_usage_error(self):
        with self.assertRaises(SystemExit):
            run((fake("a"),), "--jobs", "0")

    def test_a_command_that_cannot_start_is_a_failed_step(self):
        missing = check.Step("missing", "controls", ("no-such-command-for-check-py",))
        code, lines = run((missing,))
        self.assertEqual(code, 1)
        self.assertEqual(lines[0], "FAILED  missing")
        self.assertEqual(lines[-1], "check: FAILED (1 step)")


class Selection(unittest.TestCase):
    def test_fast_skips_cargo_steps_and_says_so(self):
        code, lines = run((fake("python_gate"), fake("cargo_gate", code=1, cargo=True)), "--fast")
        self.assertEqual(code, 0)
        self.assertEqual(lines, ["ok      python_gate", "skip    cargo_gate", "check: PASSED"])

    def test_only_runs_the_named_steps_in_table_order(self):
        code, lines = run((fake("a"), fake("b"), fake("c")), "--only", "c,a")
        self.assertEqual(code, 0)
        self.assertEqual(lines, ["ok      a", "ok      c", "check: PASSED"])

    def test_an_unknown_name_is_a_usage_error(self):
        with contextlib.redirect_stderr(io.StringIO()) as err, self.assertRaises(SystemExit) as raised:
            run((fake("a"),), "--only", "nope")
        self.assertEqual(raised.exception.code, 2)
        self.assertIn("unknown step: nope", err.getvalue())

    def test_only_refuses_a_cargo_step_under_fast(self):
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit) as raised:
            run((fake("cargo_gate", cargo=True),), "--fast", "--only", "cargo_gate")
        self.assertEqual(raised.exception.code, 2)

    def test_a_rewriting_step_runs_only_with_fix(self):
        steps = (fake("fix_it", fix=True), fake("check_it"))
        self.assertEqual(run(steps)[1], ["ok      check_it", "check: PASSED"])
        with contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
            run(steps, "--only", "fix_it")


class Fix(unittest.TestCase):
    def test_rewrites_run_before_the_checks(self):
        steps = (fake("check_one"), fake("fix_one", fix=True), fake("check_two"))
        _, lines = run(steps, "--fix")
        self.assertEqual(lines, ["ok      fix_one", "ok      check_one", "ok      check_two", "check: PASSED"])

    def test_a_failed_rewrite_stops_the_checks(self):
        steps = (fake("fix_one", code=1, fix=True), fake("check_one"))
        code, lines = run(steps, "--fix")
        self.assertEqual(code, 1)
        self.assertFalse(any("check_one" in line for line in lines), lines)

    def test_fix_with_fast_skips_the_cargo_rewrites(self):
        steps = (fake("fix_cargo", code=1, cargo=True, fix=True), fake("check_one"))
        code, lines = run(steps, "--fix", "--fast")
        self.assertEqual(code, 0)
        self.assertEqual(lines, ["skip    fix_cargo", "ok      check_one", "check: PASSED"])


class Environment(unittest.TestCase):
    PROBE = "import os, sys\nsys.exit(1 if {'BY_UPDATE_SCHEMA', 'BRANCHYARD_BLESS'} & set(os.environ) else 0)\n"

    def test_a_check_never_inherits_a_rewrite_switch(self):
        probe = check.Step("probe", "controls", (sys.executable, "-c", self.PROBE))
        with mock.patch.dict(os.environ, {"BY_UPDATE_SCHEMA": "1", "BRANCHYARD_BLESS": "1"}):
            self.assertEqual(run((probe,))[0], 0)

    def test_a_step_sets_its_own_variable(self):
        script = "import os, sys\nsys.exit(0 if os.environ.get('BY_UPDATE_SCHEMA') == '1' else 1)\n"
        probe = check.Step("probe", "controls", (sys.executable, "-c", script), env=(("BY_UPDATE_SCHEMA", "1"),))
        with mock.patch.dict(os.environ, {"BY_UPDATE_SCHEMA": "0"}):
            self.assertEqual(run((probe,))[0], 0)


class Interpreter(unittest.TestCase):
    def test_it_runs_under_isolated_mode(self):
        done = subprocess.run(
            [sys.executable, "-I", str(ROOT / "tools/check.py"), "--help"], capture_output=True, text=True
        )
        self.assertEqual(done.returncode, 0, done.stderr)

    def test_it_parses_as_python_39(self):
        source = (ROOT / "tools/check.py").read_text()
        ast.parse(source, feature_version=(3, 9))


class RealTable(unittest.TestCase):
    def test_names_are_unique_and_every_job_is_known(self):
        names = [step.name for step in check.STEPS]
        self.assertEqual(len(names), len(set(names)))
        known = {
            "fast",
            "docs",
            "controls",
            "lint",
            "schemas",
            "build-tests",
            "test-engine",
            "test-cli",
            "test-server",
            "walkthrough",
        }
        self.assertTrue({step.job for step in check.STEPS} <= known)
        self.assertTrue(
            {step.job for step in check.STEPS} <= set(controls_jobs()), "a step names a job check.yml lacks"
        )

    def test_each_cargo_step_is_labelled_with_the_job_that_runs_it(self):
        # Not the schema steps: each runs one test file here, where CI runs the crate's whole suite
        # with the feature (and branchyard-setup's schema test is part of test-engine's run).
        # `build_by` is covered in CI by `cargo nextest archive --workspace`, which builds `by` and
        # `fake-acp-agent` directly into target/debug.
        for step in check.STEPS:
            if not step.cargo or step.fix or step.name.startswith("schema_") or step.name == "build_by":
                continue
            command = " ".join(step.argv[1:] if step.argv[0] == check.PY else step.argv)
            self.assertIn(command, job_text(step.job), f"{step.name} is labelled {step.job}")

    def test_rewriting_steps_are_the_fix_steps(self):
        for step in check.STEPS:
            self.assertEqual(step.fix, step.name.startswith("fix_"), step.name)

    def test_every_command_names_a_file_that_exists(self):
        for step in check.STEPS:
            for arg in step.argv:
                if isinstance(arg, str) and arg.endswith(".py"):
                    self.assertTrue((ROOT / arg).is_file(), f"{step.name}: {arg}")

    def test_the_cargo_gates_are_the_workflow_commands(self):
        for name in ("cargo_doc", "cargo_fmt", "cargo_clippy"):
            step = next(step for step in check.STEPS if step.name == name)
            self.assertIn(" ".join(step.argv), WORKFLOW, name)

    def test_the_python_gates_run_once_in_the_fast_job(self):
        runs = [
            name
            for name, lines in controls_jobs().items()
            for line in lines
            if line.lstrip().startswith("- run:") and "tools/check.py" in line
        ]
        self.assertEqual(runs, ["fast"])
        self.assertIn("python3 tools/check.py --fast --keep-going", job_text("fast"))
        self.assertIn("cargo fmt --all -- --check", job_text("fast"))

    def test_every_python_script_check_yml_runs_is_a_step(self):
        scripts = set()
        # The jobs whose gates tools/check.py also runs; coverage, deny and unused-deps run
        # tools only CI uses (check_coverage.py, install_ci_tool.py), and the test/build jobs
        # install cargo-nextest with install_ci_tool.py.
        for job in controls_jobs():
            if job in ("coverage", "deny", "unused-deps"):
                continue
            invoked = set(re.findall(r"\bpython3?\s+((?:tools|tests)/[\w./-]+\.py)", job_text(job)))
            if job == "aiplex":
                # This job uses a pinned external binary unavailable to the offline checks.
                self.assertEqual(
                    invoked,
                    {
                        "tools/install_ci_tool.py",
                        "tools/qualify_aiplex.py",
                        "tools/qualify_sandboxplex.py",
                        "tools/analyze.py",
                    },
                )
            else:
                scripts |= invoked
        steps = {arg for step in check.STEPS for arg in step.argv if isinstance(arg, str)}
        self.assertEqual(sorted(scripts - steps - {"tools/check.py", "tools/install_ci_tool.py"}), [])


class Workflow(unittest.TestCase):
    """What .github/workflows/check.yml promises beyond running the steps."""

    def test_a_change_gets_one_run_not_two(self):
        header = WORKFLOW.split("\njobs:", 1)[0]
        self.assertNotIn("[push, pull_request]", header)
        self.assertRegex(header, r"(?m)^on:\n  push:\n    branches: \[main\]\n  pull_request:\n")

    def test_the_python_job_is_gone_and_the_fast_job_is_first(self):
        jobs = list(controls_jobs())
        self.assertNotIn("python", jobs)
        self.assertEqual(jobs[0], "fast")

    def test_no_job_reruns_a_filtered_part_of_the_workspace_tests(self):
        self.assertEqual(len(re.findall(r"- run: cargo nextest archive --workspace", WORKFLOW)), 1)
        self.assertIn("- run: cargo nextest archive --workspace", job_text("build-tests"))
        self.assertEqual(len(re.findall(r"- run: cargo test --doc --workspace", WORKFLOW)), 1)
        self.assertIn("- run: cargo test --doc --workspace", job_text("build-tests"))
        self.assertNotIn("- run: cargo test --workspace", WORKFLOW)
        self.assertNotIn("branchyard-controls --locked --offline catalog", WORKFLOW)
        self.assertNotIn("--test compatibility", WORKFLOW)

    def test_every_crate_of_the_workspace_is_tested_by_exactly_one_job(self):
        # test-engine takes the archived workspace less what it excludes; the excluded crates are
        # exactly the ones test-cli and test-server select, and no crate is in both.
        engine_cmd = test_command("test-engine")
        excluded = set(re.findall(r"package\(=([\w-]+)\)", engine_cmd))
        named = {
            job: set(re.findall(r"package\(=([\w-]+)\)", test_command(job))) for job in ("test-cli", "test-server")
        }
        self.assertEqual(named["test-cli"] & named["test-server"], set())
        self.assertEqual(excluded, named["test-cli"] | named["test-server"])
        self.assertTrue(excluded < workspace_members(), excluded - workspace_members())

    def test_every_step_the_single_cargo_job_ran_still_runs(self):
        # What `controls` ran until October 2026, one step at a time, besides `cargo test --workspace`
        # (the tests above hold that one via `build-tests` archive + fanout).
        for command in (
            'test -z "${BRANCHYARD_BLESS+x}" && test -z "${BY_UPDATE_SCHEMA+x}"',
            "tar -cf helper-bins.tar -C target/debug by fake-acp-agent "
            "branchyard-bridge branchyard-mcp branchyard-server branchyard-herdr",
            "REQUIRE_BINARIES=1 python3 tests/test_getting_started.py",
            "python tools/check_missing_docs.py",
            "cargo clippy --workspace --all-targets --locked --offline -- -D warnings",
            "cargo test -p branchyard-client --locked --offline --features schema --test contract",
            "cargo test -p branchyard-server --locked --offline --features schema --test server_config_schema",
            "cargo test -p branchyard-cli --locked --offline --features schema --bin by rig_json",
            "cargo clippy -p branchyard-client -p branchyard-server -p branchyard-cli --all-targets --locked "
            "--offline --features branchyard-client/schema,branchyard-server/schema,branchyard-cli/schema "
            "-- -D warnings",
        ):
            self.assertIn(command, WORKFLOW)

    def test_controls_is_green_only_when_every_cargo_gate_is(self):
        text = job_text("controls")
        # Every job split from it, which is every job but the ones that ran beside it before.
        beside = {
            "fast",
            "controls",
            "build-postgres",
            "postgres",
            "postgres-lint",
            "microsandbox",
            "docs",
            "all-features",
            "unused-deps",
            "deny",
            "build-coverage",
            "coverage-shard",
            "coverage-unit",
            "coverage",
        }
        needs = re.search(r"(?m)^    needs: \[([^\]]*)\]$", text)
        assert needs is not None, text
        self.assertEqual({name.strip() for name in needs.group(1).split(",")}, set(controls_jobs()) - beside)
        # Run after a needed job failed (skipped, it would count as passed), and fail unless all passed.
        self.assertIn("if: ${{ !cancelled() }}", text)
        self.assertIn("RESULTS: ${{ join(needs.*.result, ' ') }}", text)
        self.assertIn('test "$result" = success || exit 1', text)

    def test_both_aiplex_profiles_run_with_the_built_helpers_and_pinned_cli(self):
        text = job_text("aiplex")
        for required in (
            "needs: [build-tests]",
            "mode: [standard, federated]",
            "fail-fast: false",
            "name: helper-bins",
            "tools/install_ci_tool.py aiplex --dest helper-bins",
            'if [[ "$MODE" == federated ]]; then args+=(--federated); fi',
            "tools/qualify_aiplex.py --by helper-bins/by --fake-agent helper-bins/fake-acp-agent",
            "--aiplex helper-bins/aiplex",
            '--out "aiplex-$MODE.json" "${args[@]}"',
            "if: matrix.mode == 'standard'",
            "tools/install_ci_tool.py aiplex-compute --dest helper-bins/compute",
            "tools/qualify_sandboxplex.py --by helper-bins/by --agent helper-bins/fake-acp-agent",
            "--aiplex helper-bins/compute/aiplex",
            "if-no-files-found: error",
        ):
            self.assertIn(required, text)
        self.assertNotIn("continue-on-error", text)
        self.assertNotIn("secrets.", text)

    def test_sandboxplex_extended_uses_current_archive(self):
        build = job_text("build-tests")
        for required in (
            "workspace-tests.tar.zst target/nextest/binaries-metadata.json",
            '"branchyard::native" | select(.kind == "test")',
            'cp "$native" native-test',
            "name: sandboxplex-native",
            "path: native-test",
        ):
            self.assertIn(required, build)
        text = job_text("aiplex")
        self.assertIn("name: sandboxplex-native", text)
        self.assertIn("chmod +x helper-bins/native-test", text)
        self.assertIn("tools/install_ci_tool.py aiplex-extended --dest helper-bins/extended", text)
        self.assertIn("--aiplex helper-bins/extended/aiplex --native-test helper-bins/native-test", text)
        self.assertIn("--out sandboxplex-extended.json", text)
        self.assertIn("--out sandboxplex-compatibility.json", text)
        self.assertNotIn("cargo ", text)

    def test_every_job_has_a_timeout(self):
        for name in controls_jobs():
            self.assertIn("timeout-minutes:", job_text(name), name)

    def test_every_job_that_compiles_restores_a_cache(self):
        compiling = re.compile(r"cargo (?:test|clippy|doc|check|build|nextest archive|llvm-cov nextest-archive)\b")
        replay_jobs = (
            "test-engine",
            "test-server",
            "test-cli",
            "walkthrough",
            "postgres",
            "coverage-shard",
            "coverage-unit",
        )
        for name in controls_jobs():
            text = job_text(name)
            commands = "\n".join(
                line for line in text.splitlines() if not line.lstrip().startswith("#") and "--archive-file" not in line
            )
            archive_builds = "\n".join(line for line in text.splitlines() if not line.lstrip().startswith("#"))
            if compiling.search(commands) or re.search(r"cargo (?:llvm-cov )?nextest(?:-| )archive\b", archive_builds):
                self.assertIn("Swatinem/rust-cache@", text, f"the {name} job compiles without a cache")
            if name in replay_jobs:
                self.assertNotIn(
                    "Swatinem/rust-cache@",
                    text,
                    f"zero-compile replay job {name} should not restore a cache",
                )
                self.assertNotRegex(
                    commands,
                    compiling,
                    f"zero-compile replay job {name} must not invoke cargo compilation",
                )

    def test_the_cache_is_written_only_on_main_and_bounded(self):
        saved_keys = set()
        for name in controls_jobs():
            text = job_text(name)
            if "Swatinem/rust-cache@" in text:
                save_if = re.search(r"save-if:\s*(.+)", text)
                self.assertIsNotNone(save_if, name)
                assert save_if is not None
                val = save_if.group(1).strip()
                self.assertIn(val, ("${{ github.ref == 'refs/heads/main' }}", "'false'"), name)
                if val == "${{ github.ref == 'refs/heads/main' }}":
                    key = re.search(r"shared-key:\s*(\S+)", text)
                    self.assertIsNotNone(key, name)
                    assert key is not None
                    saved_keys.add(key.group(1))
        self.assertLessEqual(len(saved_keys), 6, sorted(saved_keys))

    def test_every_action_is_pinned_to_a_full_commit(self):
        for text in (WORKFLOW, NIGHTLY):
            uses = re.findall(r"(?m)^\s*(?:- )?uses:\s*(\S+)", text)
            self.assertTrue(uses)
            for use in uses:
                self.assertRegex(use, r"^[\w./-]+@[0-9a-f]{40}$", use)

    def test_the_tests_run_under_the_ci_profile_without_retries(self):
        # Every nextest replay run uses the `ci` profile; it reports every failure, kills and names
        # a hung test, writes a JUnit report, and never retries: a test that passes on a second try
        # is a flake to fix (AGENTS.md).
        runs = [
            line
            for line in WORKFLOW.splitlines()
            if re.search(r"cargo (?:llvm-cov )?nextest(?:\s+run)?\b", line)
            and not re.search(r"nextest(?:-| )archive\b", line)
        ]
        self.assertTrue(runs)
        for line in runs:
            self.assertIn("--profile ci", line)
        for text in (WORKFLOW, NEXTEST):
            self.assertNotRegex(text, r"--retries|retries = [1-9]|--no-fail-fast")
        profile = NEXTEST.split("[profile.ci]\n", 1)[1].split("\n[", 1)[0]
        self.assertIn("retries = 0", profile)
        self.assertIn("fail-fast = false", profile)
        self.assertRegex(profile, r"slow-timeout = \{ period = \"\d+s\", terminate-after = \d+ \}")
        self.assertRegex(NEXTEST, r'\[profile\.ci\.junit\]\n(?:#.*\n)*path = "junit.xml"')

    def test_every_job_that_runs_nextest_installs_the_pinned_binary(self):
        for name in controls_jobs():
            text = job_text(name)
            if re.search(r"cargo (?:llvm-cov )?nextest\b", text):
                self.assertRegex(text, r"python3? tools/install_ci_tool.py cargo-nextest", name)

    def test_the_doctests_still_run_beside_nextest(self):
        # nextest archives do not include doctests; build-tests runs workspace doctests while
        # compiled library crates are hot, and build-postgres runs doctests with $FEATURES.
        self.assertIn("cargo test --doc --workspace --locked --offline", job_text("build-tests"))
        self.assertIn(
            "cargo test --doc -p branchyard -p branchyard-server -p branchyard-cli "
            '--locked --offline --features "$FEATURES"',
            job_text("build-postgres"),
        )

    def test_the_postgres_partitions_cover_every_test(self):
        build_pg = job_text("build-postgres")
        self.assertIn(
            "cargo nextest archive -p branchyard -p branchyard-server -p branchyard-cli "
            '--locked --offline --features "$FEATURES" --archive-file postgres-tests.tar.zst',
            build_pg,
        )
        text = job_text("postgres")
        self.assertIn("needs: [build-postgres]", text)
        partitions = re.search(r"partition: \[([\d, ]+)\]", text)
        assert partitions is not None, text
        numbers = [int(n) for n in partitions.group(1).split(",")]
        count = len(numbers)
        self.assertEqual(numbers, list(range(1, count + 1)))
        self.assertIn("--archive-file postgres-tests.tar.zst --workspace-remap . --profile ci", text)
        self.assertIn(f'--partition "slice:${{{{ matrix.partition }}}}/{count}"', text)
        self.assertIn(f"name: postgres ${{{{ matrix.partition }}}}/{count}", text)
        # The Clippy pass with PostgreSQL features.
        self.assertIn(
            'cargo clippy --workspace --all-targets --locked --offline --features "$FEATURES" -- -D warnings',
            job_text("postgres-lint"),
        )

    def test_postgres_reclaims_space_before_cache_restore_and_preserves_build_inputs(self):
        text = job_text("build-postgres")
        name = "Reclaim space for the PostgreSQL build"
        cleanup = re.search(rf"- name: {name}\n(?:        #.*\n)*        run: \|\n((?:          .*\n)+)", text)
        self.assertIsNotNone(cleanup)
        assert cleanup is not None
        self.assertLess(text.index(name), text.index("uses: Swatinem/rust-cache@"))
        script = "\n".join(line[10:] for line in cleanup.group(1).splitlines())
        unused = (
            "usr/share/dotnet",
            "usr/local/lib/android",
            "opt/ghc",
            "usr/local/.ghcup",
            "usr/share/swift",
            "opt/hostedtoolcache/CodeQL",
        )
        retained = (
            "var/lib/docker/volumes/postgres",
            "home/runner/.cargo/registry",
            "home/runner/.rustup/toolchains",
            "home/runner/work/branchyard/branchyard/target",
            "opt/hostedtoolcache/Python",
        )
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            fixture = root / "runner"
            for path in (*unused, *retained):
                directory = fixture / path
                directory.mkdir(parents=True)
                (directory / "keep").write_text("payload")
            binaries = root / "bin"
            binaries.mkdir()
            fake = (
                f"#!{sys.executable}\n"
                "import os, pathlib, shutil, sys\n"
                "name = pathlib.Path(sys.argv[0]).name\n"
                "if name == 'sudo':\n"
                "    assert sys.argv[1] == 'rm', sys.argv\n"
                "    os.execvp(sys.argv[1], sys.argv[1:])\n"
                "elif name == 'df' and os.environ.get('FAKE_AVAIL'):\n"
                "    print('Avail')\n"
                "    print('  ' + os.environ['FAKE_AVAIL'])\n"
                "elif name == 'rm':\n"
                "    assert sys.argv[1:3] == ['-rf', '--'], sys.argv\n"
                "    for path in sys.argv[3:]:\n"
                "        root = pathlib.Path(os.environ['RUNNER_FIXTURE'])\n"
                "        target = (root / path.lstrip('/')).resolve()\n"
                "        assert target.is_relative_to(root), target\n"
                "        shutil.rmtree(target, ignore_errors=True)\n"
            )
            for command in ("sudo", "rm", "df"):
                executable = binaries / command
                executable.write_text(fake)
                executable.chmod(0o755)
            # No real command is on PATH; removals affect only the disposable fixture.
            env = {"PATH": str(binaries), "RUNNER_FIXTURE": str(fixture)}
            # With room to spare, nothing is deleted: the step costs nothing.
            done = subprocess.run(
                ["/bin/bash", "-eu", "-c", script], env={**env, "FAKE_AVAIL": "87G"}, capture_output=True, text=True
            )
            self.assertEqual(done.returncode, 0, done.stderr)
            for path in (*unused, *retained):
                self.assertEqual((fixture / path / "keep").read_text(), "payload", path)
            # Short of space (or when df says nothing), it reclaims, and a second run is a no-op.
            for avail in ("12G", None):
                run_env = env if avail is None else {**env, "FAKE_AVAIL": avail}
                done = subprocess.run(["/bin/bash", "-eu", "-c", script], env=run_env, capture_output=True, text=True)
                self.assertEqual(done.returncode, 0, done.stderr)
            for path in unused:
                self.assertFalse((fixture / path).exists(), path)
            for path in retained:
                self.assertEqual((fixture / path / "keep").read_text(), "payload", path)

    def test_the_engine_partitions_cover_every_test(self):
        text = job_text("test-engine")
        self.assertIn("needs: [build-tests]", text)
        partitions = re.search(r"partition: \[([\d, ]+)\]", text)
        assert partitions is not None, text
        numbers = [int(n) for n in partitions.group(1).split(",")]
        count = len(numbers)
        self.assertEqual(numbers, list(range(1, count + 1)))
        self.assertIn("--archive-file workspace-tests.tar.zst --workspace-remap . --profile ci", text)
        self.assertIn(f'--partition "slice:${{{{ matrix.partition }}}}/{count}"', text)
        self.assertIn(f"name: test-engine ${{{{ matrix.partition }}}}/{count}", text)

    def test_the_coverage_shards_cover_every_test_and_are_joined_whole(self):
        # Each shard replays a slice of the workspace's archived instrumented tests, while
        # `coverage-unit` replays the unit filterset in parallel; `coverage` joins all reports and
        # holds the floors.
        build = job_text("build-coverage")
        self.assertIn(
            "cargo llvm-cov nextest-archive --workspace --locked --offline --archive-file coverage-tests.tar.zst",
            build,
        )
        shard = job_text("coverage-shard")
        unit = job_text("coverage-unit")
        self.assertIn("needs: [build-coverage]", shard)
        self.assertIn("needs: [build-coverage]", unit)
        shards = re.search(r"shard: \[([\d, ]+)\]", shard)
        assert shards is not None, shard
        numbers = [int(n) for n in shards.group(1).split(",")]
        count = len(numbers)
        self.assertEqual(numbers, list(range(1, count + 1)))
        self.assertIn(f'--partition "slice:${{{{ matrix.shard }}}}/{count}"', shard)
        self.assertIn(
            "--no-clean --archive-file coverage-tests.tar.zst --extract-overwrite --workspace-remap . "
            "--failure-mode all --profile ci",
            shard,
        )
        # A process a test kills mid-write leaves a corrupt .profraw; the merge must
        # survive it, in both the shard report and the unit report.
        commands = [line for text in (shard, unit) for line in text.splitlines() if "cargo llvm-cov nextest" in line]
        self.assertGreaterEqual(len(commands), 2)
        self.assertTrue(all("--failure-mode all" in line for line in commands), commands)
        self.assertTrue(all("--no-clean" in line for line in commands), commands)
        self.assertIn(
            "--no-clean --archive-file coverage-tests.tar.zst --extract-overwrite --workspace-remap . "
            "--failure-mode all --profile ci "
            "-E '(package(=branchyard) | package(=branchyard-provision) | package(=branchyard-substrate)) "
            "& kind(lib)' --lcov --output-path unit.lcov",
            unit,
        )
        join = job_text("coverage")
        self.assertIn("needs: [coverage-shard, coverage-unit]", join)
        self.assertIn("if: ${{ !cancelled() }}", join)
        self.assertIn("RESULTS: ${{ join(needs.*.result, ' ') }}", join)
        self.assertIn('test "$result" = success || exit 1', join)
        reports = " ".join(f"lcov-{n}.info" for n in numbers)
        self.assertIn(f'for report in {reports}; do cat "$report"; echo; done > lcov.info', join)
        self.assertIn("python tools/check_coverage.py lcov.info --unit unit.lcov", join)

    def test_the_nightly_workflow_runs_on_a_schedule_and_on_request(self):
        header = NIGHTLY.split("\njobs:", 1)[0]
        self.assertIn("schedule:", header)
        self.assertIn("workflow_dispatch:", header)
        self.assertNotIn("pull_request", header)
        self.assertNotIn("push:", header)
        self.assertIn("permissions:\n  contents: read", header)

    def test_the_nightly_workflow_skips_what_a_stock_runner_cannot_run(self):
        # Each skip is explained where it is made; none of the KVM, cluster and Anvil tests runs.
        # Not the doctests: `--ignored` would compile the examples marked `ignore`.
        self.assertIn("--tests -- --ignored", NIGHTLY)
        self.assertIn("--skip cluster_", NIGHTLY)
        self.assertIn("--skip create_bridge_template", NIGHTLY)
        self.assertNotIn("--features microsandbox", NIGHTLY)


def job_text(name):
    """The text of one job in check.yml."""
    return "\n".join(controls_jobs()[name])


def test_command(job):
    """The one `cargo nextest run` line of a job in check.yml."""
    found = [line for line in controls_jobs()[job] if line.lstrip().startswith("- run: cargo nextest run")]
    assert len(found) == 1, (job, found)
    return found[0]


def workspace_members():
    """The package names of the workspace's members (each member's directory is its name)."""
    manifest = (ROOT / "Cargo.toml").read_text()
    members = re.search(r"(?ms)^members = \[(.*?)^\]", manifest)
    assert members is not None
    return {path.rsplit("/", 1)[-1] for path in re.findall(r'"([^"]+)"', members.group(1))}


def controls_jobs():
    """{job name: its lines} for the jobs of check.yml, in file order."""
    jobs, current = {}, None
    lines = WORKFLOW.splitlines()
    for line in lines[lines.index("jobs:") + 1 :]:
        match = re.match(r"^  (\w[\w-]*):\s*$", line)
        if match:
            current = jobs.setdefault(match.group(1), [])
        elif current is not None:
            current.append(line)
    return jobs


if __name__ == "__main__":
    unittest.main(argv=[sys.argv[0]])

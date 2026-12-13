#!/usr/bin/env python3
"""Run the console's Chromium journeys against disposable local servers and fake agents."""

import argparse
import contextlib
import os
import re
import signal
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
TESTS = ROOT / "crates" / "branchyard-server" / "tests"
CARGO_FLAGS = ("--locked", "--offline")
SUMMARY = re.compile(r"^test result: ok\. [1-9][0-9]* passed; 0 failed; 0 ignored;", re.MULTILINE)


def environment() -> dict[str, str]:
    """Use this checkout's binaries and fixtures, even on a configured developer workstation."""
    env = {k: v for k, v in os.environ.items() if not k.startswith(("AIPLEX_", "BRANCHYARD_", "BY_TEST_PREBUILT"))}
    module = env.get("BY_TEST_PLAYWRIGHT")
    if not module or not Path(module).is_dir():
        raise RuntimeError("Set BY_TEST_PLAYWRIGHT to the installed playwright module directory.")
    env.update(BY_TEST_PLAYWRIGHT=str(Path(module).resolve()), BY_TEST_PREBUILT_BINS="1", CARGO_NET_OFFLINE="true")
    return env


def require_executed(output: str, targets: int) -> None:
    """Reject a successful cargo exit when any requested browser target did no work."""
    if not targets or len(SUMMARY.findall(output)) != targets or "skipped:" in output.lower():
        raise RuntimeError(f"Expected {targets} browser test targets with no skips. Check the test output.")


def run(env: dict[str, str], *args: str, targets: int = 0) -> None:
    """Bound a stage and its subprocesses, including the browser started by the test."""
    print("+", *args, flush=True)
    with subprocess.Popen(
        args, cwd=ROOT, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, start_new_session=True
    ) as proc:
        try:
            output, _ = proc.communicate(timeout=1800)
        except (subprocess.TimeoutExpired, KeyboardInterrupt):
            with contextlib.suppress(ProcessLookupError):
                os.killpg(proc.pid, signal.SIGKILL)
            print(proc.communicate()[0], flush=True)
            raise
        print(output, flush=True)
        if proc.returncode:
            raise RuntimeError(f"{args[0]} exited with status {proc.returncode}")
        if targets:
            require_executed(output, targets)


def main() -> None:
    """Run standalone previews, the companion, then every console browser test."""
    argparse.ArgumentParser(description=__doc__).parse_args()
    env = environment()
    run(env, "node", str(TESTS / "artifact_preview_browser.js"))
    run(env, "python3", "-I", "-c", "import docx, openpyxl, pptx")
    run(
        env,
        "cargo",
        "build",
        *CARGO_FLAGS,
        "-p",
        "branchyard-cli",
        "-p",
        "branchyard-runtime",
        "--bin",
        "by",
        "--bin",
        "fake-acp-agent",
    )
    cargo = ("cargo", "test", *CARGO_FLAGS, "-p", "branchyard-server", "--no-fail-fast")
    suites = sorted(TESTS.glob("console_*_browser.rs"))
    if not suites:
        raise RuntimeError("No console browser test targets found.")
    failures = []
    for name, targets, selection in (
        ("companion", 1, ("--test", "it", "companion_browser::")),
        ("console", len(suites), tuple(arg for suite in suites for arg in ("--test", suite.stem))),
    ):
        try:
            run(env, *cargo, *selection, "--", "--nocapture", "--color", "never", targets=targets)
        except RuntimeError as error:
            failures.append(f"{name} ({error})")
    if failures:
        raise RuntimeError("Browser tests failed in " + ", ".join(failures))
    print("PASS  standalone previews and Chromium journeys with loopback servers and fake agents.")


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, subprocess.TimeoutExpired) as error:
        sys.exit(f"FAIL  {error}")

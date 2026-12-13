"""Review Rust source and optionally replay sandbox failures with local doubles."""

import os
import subprocess
from functools import cache
from pathlib import Path

from analysis_core import ROOT, Finding, parser, review
from project_checks import checks

RECOVERY = "sandboxplex::crashed_storage_turn_recovers_guest_edits_before_cleanup"
DELEGATION = "sandboxplex::delegated::child_needs_a_live_parent_and_exact_binding"


def replay(binary: Path, name: str) -> list[Finding]:
    # Never inherit a live issuer override from a developer's previous qualification run.
    env = {key: value for key, value in os.environ.items() if not key.startswith(("BRANCHYARD_SANDBOXPLEX", "AIPLEX_"))}
    env.pop("BRANCHYARD_TEST_SANDBOXPLEX", None)
    result = subprocess.run(
        [str(binary.resolve()), "--exact", name, "--color", "never", "--format", "pretty"],
        cwd=ROOT,
        env=env,
        capture_output=True,
        text=True,
        timeout=180,
    )
    lines = result.stdout.splitlines()
    if result.returncode == 0 and f"test {name} ... ok" in lines:
        return []
    if result.returncode != 101 or f"test {name} ... FAILED" not in lines:
        raise RuntimeError(f"Missing or incomplete native test {name}")
    if name == RECOVERY:
        issue = "A storage-limited turn failed the crash recovery test."
        path = "crates/branchyard/src/providers/container.rs"
        rule = "RECOVERY003"
    else:
        issue = "The scheduler failed the delegated lease contract."
        path = "crates/branchyard/src/sandboxplex.rs"
        rule = "CONTRACT002"
    return [
        Finding(
            rule,
            path,
            1,
            issue,
            f"Reproduce with cargo test --locked --offline -p branchyard --test native -- --exact {name}",
            evidence="simulated-runtime",
        )
    ]


def main() -> int:
    cli = parser()
    cli.add_argument("--native-test", type=Path, help="use a prebuilt native test executable, implies --extended")
    args = cli.parse_args()
    selected = checks()
    if args.extended or args.native_test:
        from qualify_sandboxplex import build_native_test

        @cache
        def binary():
            # A broken build must appear as an incomplete analyzer in both reports.
            if args.native_test:
                return args.native_test
            try:
                return build_native_test()
            except (OSError, subprocess.SubprocessError, ValueError, RuntimeError) as error:
                return error

        def run(name: str) -> list[Finding]:
            executable = binary()
            if isinstance(executable, Exception):
                raise executable
            return replay(executable, name)

        selected["recovery"] = lambda: run(RECOVERY)
        selected["delegation"] = lambda: run(DELEGATION)
    return review("branchyard", args, selected)


if __name__ == "__main__":
    raise SystemExit(main())

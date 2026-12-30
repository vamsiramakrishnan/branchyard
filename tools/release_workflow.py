#!/usr/bin/env python3
"""Regenerate dist's workflow and require package smoke tests before publication."""

import argparse
import re
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PYTHON_SETUP = "actions/setup-python@a26af69be951a213d495a4c3e4e4022e16d87065"


def require_smoke(text: str) -> str:
    """Gate dist's host job on the custom smoke job, including its result."""
    start = text.index("\n  host:\n")
    end = text.index("\n  custom-release-smoke:\n", start)
    host = text[start:end]
    dependency = "      - custom-release-extras\n"
    if "      - custom-release-smoke\n" not in host:
        host = host.replace(dependency, dependency + "      - custom-release-smoke\n", 1)
    condition = "needs.plan.result == 'success'"
    guarded = condition + " && needs.custom-release-smoke.result == 'success'"
    result = "needs.custom-release-smoke.result == 'success'"
    if result not in host:
        host = host.replace(condition, guarded, 1)
    if "      - custom-release-smoke\n" not in host or result not in host:
        raise ValueError("dist host job changed; review the release smoke dependency")
    return text[:start] + host + text[end:]


# What a release build reads beyond the crates: a pull request that changes one runs `dist plan`,
# and a push of one to main runs every build, the image and the smoke tests as a rehearsal.
RELEASE_INPUTS = (
    ".github/workflows/release*.yml",
    ".github/workflows/agy-image.yml",
    ".github/dist-build-setup.yml",
    "Cargo.lock",
    "Cargo.toml",
    "rust-toolchain.toml",
    "deploy/Dockerfile.agy",
    "deploy/agy-release.json",
    "dist-workspace.toml",
    "install.sh",
    "packaging/**",
    "sdk/python/pyproject.toml",
    "tools/fetch_agy.py",
    "tools/package.py",
    "tools/release*.py",
    "tools/homebrew_formula.py",
    "tools/build_microsandbox_runtime.py",
    "tools/install_microsandbox_runtime.py",
    "tools/microsandbox-*",
    "vendor/msb-krun-arch/**",
    "patches/msb-krun-arch-memory.patch",
    "patches/zstd-0.13/**",
)
# dist builds on every event but a pull request (and on one only in its "upload" mode); `publishing`
# no longer means "not a pull request" here, so the build jobs say so themselves.
UPLOAD_MODE = "fromJson(needs.plan.outputs.val).ci.github.pr_run_mode == 'upload'"
DIST_BUILDS = f"needs.plan.outputs.publishing == 'true' || {UPLOAD_MODE}"
BUILDS = f"github.event_name != 'pull_request' || {UPLOAD_MODE}"


def triggers(text: str) -> str:
    """Run on a version tag, on a pull request or a push to main that changes a release input,
    and on request; path filters do not apply to a pushed tag."""
    paths = "".join(f"      - {path}\n" for path in RELEASE_INPUTS)
    block = (
        "on:\n"
        f"  pull_request:\n    paths:\n{paths}"
        "  push:\n    branches: [main]\n    tags:\n      - 'v[0-9]+.[0-9]+.[0-9]+*'\n"
        f"    paths:\n{paths}"
        "\n"
        "  workflow_dispatch:\n"
        "    inputs:\n"
        "      draft:\n"
        "        description: Draft a release only when running on a version tag\n"
        "        type: boolean\n"
        "        default: false\n"
    )
    start = text.index("\non:\n") + 1
    end = text.index("\njobs:\n", start)
    return text[:start] + block + text[end:]


def rehearsals(text: str) -> str:
    """Preserve tag drafts and complete branch/PR rehearsals without external writes."""
    text = text.replace('  "contents": "write"', '  "contents": "read"', 1)
    text = triggers(text)
    text = text.replace(
        "${{ !github.event.pull_request && github.ref_name || '' }}",
        "${{ github.ref_type == 'tag' && github.ref_name || '' }}",
    )
    text = text.replace(
        "${{ !github.event.pull_request && format('--tag={0}', github.ref_name) || '' }}",
        "${{ github.ref_type == 'tag' && format('--tag={0}', github.ref_name) || '' }}",
    )
    text = text.replace(
        "publishing: ${{ !github.event.pull_request }}",
        "publishing: ${{ github.ref_type == 'tag' && (github.event_name == 'push' || inputs.draft == true) }}",
    )
    text = text.replace(DIST_BUILDS, BUILDS)
    lines = text.splitlines(keepends=True)
    for index, line in enumerate(lines):
        if line.startswith("          dist ${{") and "> plan-dist-manifest.json" in line:
            lines[index] = """          if [ "$GITHUB_REF_TYPE" = tag ]; then
            python3 tools/release_version.py --tag "$GITHUB_REF_NAME"
            dist plan --tag "$GITHUB_REF_NAME" --output-format=json > plan-dist-manifest.json
          else
            python3 tools/release_version.py
            dist plan --output-format=json > plan-dist-manifest.json
          fi
"""
    text = "".join(lines)
    text = text.replace("  host:\n    needs:", "  host:\n    permissions:\n      contents: write\n    needs:", 1)
    attest = "      - name: Attest\n"
    if attest + "        if:" not in text and "        id: attest\n" not in text:
        text = text.replace(attest, attest + "        if: needs.plan.outputs.publishing == 'true'\n", 1)
    if "      - name: Retry attestation\n" not in text:
        start = text.index("      - name: Attest\n")
        end = text.index("      - id: cargo-dist\n", start)
        original = text[start:end]
        first = original.replace(
            "      - name: Attest\n",
            "      - name: Attest\n        id: attest\n        continue-on-error: true\n",
            1,
        )
        retry = original.replace("name: Attest", "name: Retry attestation", 1).replace(
            "if: needs.plan.outputs.publishing == 'true'",
            "if: needs.plan.outputs.publishing == 'true' && steps.attest.outcome == 'failure'",
            1,
        )
        text = text[:start] + first + retry + text[end:]
    if "--steps=create --steps=upload --steps=release" not in text:
        text = text.replace("--steps=upload --steps=release", "--steps=create --steps=upload --steps=release")
    image_start = text.index("\n  custom-agy-image:\n")
    image_end = text.index("\n  # Build and package", image_start)
    image = text[image_start:image_end]
    if "      publish:" not in image:
        image = image.replace(
            "    with:\n", "    with:\n      publish: ${{ needs.plan.outputs.publishing == 'true' }}\n", 1
        )
    text = text[:image_start] + image + text[image_end:]
    extras_start = text.index("\n  custom-release-extras:\n")
    extras_end = text.index("\n  # Determines if we should publish", extras_start)
    extras = text[extras_start:extras_end]
    if "      publish:" not in extras:
        extras = extras.replace(
            "    with:\n", "    with:\n      publish: ${{ needs.plan.outputs.publishing == 'true' }}\n", 1
        )
    if "    permissions:\n" not in extras:
        extras = extras.replace(
            "    secrets: inherit\n",
            "    secrets: inherit\n"
            "    permissions:\n"
            "      contents: read\n"
            "      attestations: write\n"
            "      id-token: write\n",
            1,
        )
    text = text[:extras_start] + extras + text[extras_end:]
    text = text.replace(
        'gh release create "${{ needs.plan.outputs.tag }}" --target',
        'gh release create "${{ needs.plan.outputs.tag }}" --draft --verify-tag --target',
    )
    if "\n  rehearsal:\n" not in text:
        text += """

  rehearsal:
    needs:
      - plan
      - build-local-artifacts
      - custom-agy-image
      - build-global-artifacts
      - custom-release-extras
      - custom-release-smoke
    if: needs.plan.outputs.publishing != 'true'
    runs-on: ubuntu-24.04
    permissions:
      contents: read
    steps:
      - uses: actions/download-artifact@9000827ccba6bdab643e8b6fd33ac0654aef8333
        with:
          pattern: artifacts-*
          path: release
          merge-multiple: true
      - name: Remove granular build manifests
        run: rm -f release/*-dist-manifest.json
      - uses: actions/upload-artifact@cf430e030ddbb5b0abf93d22962f4752f3646cd9
        with:
          name: release
          path: release/*
          if-no-files-found: error
"""
    return text


def python_runtime(text: str) -> str:
    """Select Python with tomllib before running release tools on Ubuntu 22.04."""
    jobs = list(re.finditer(r"^  [\w-]+:\n", text, re.M))
    step = (
        "      - name: Set up Python 3.12\n"
        f"        uses: {PYTHON_SETUP}\n"
        "        with:\n"
        '          python-version: "3.12"\n'
    )
    for index in reversed(range(len(jobs))):
        start = jobs[index].start()
        end = jobs[index + 1].start() if index + 1 < len(jobs) else len(text)
        job = text[start:end]
        if '    runs-on: "ubuntu-22.04"\n' not in job:
            continue
        if "actions/setup-python@" in job:
            if step not in job:
                raise ValueError("review the generated job's Python setup; release tools require Python 3.12")
            continue
        if "    steps:\n" not in job:
            raise ValueError("generated Ubuntu release job has no steps")
        job = job.replace("    steps:\n", "    steps:\n" + step, 1)
        text = text[:start] + job + text[end:]
    return text


def runtime_artifacts(text: str) -> str:
    """Build the patched runner before checksums, smoke tests or publication."""
    job = (
        "\n  custom-microsandbox-runtime:\n"
        "    needs:\n      - plan\n"
        f"    if: ${{{{ {BUILDS} }}}}\n"
        "    uses: ./.github/workflows/release-microsandbox.yml\n"
        "    with:\n"
        "      publish: ${{ needs.plan.outputs.publishing == 'true' }}\n"
        "    permissions:\n"
        "      contents: read\n      attestations: write\n      id-token: write\n"
    )
    existing = re.search(r"\n  custom-microsandbox-runtime:\n.*?(?=\n  [\w-]+:\n|\Z)", text, re.S)
    if existing:
        text = text[: existing.start()] + job + text[existing.end() :]
    else:
        start = text.index("\n  custom-agy-image:\n")
        text = text[:start] + job + text[start:]
    jobs = list(re.finditer(r"^  ([\w-]+):\n", text, re.M))
    consumers = {"build-global-artifacts", "custom-release-extras", "host", "custom-release-smoke", "rehearsal"}
    for index in reversed(range(len(jobs))):
        if jobs[index][1] not in consumers:
            continue
        start = jobs[index].start()
        end = jobs[index + 1].start() if index + 1 < len(jobs) else len(text)
        job = text[start:end]
        dependency = "      - custom-microsandbox-runtime\n"
        if dependency not in job:
            job = job.replace("    needs:\n", "    needs:\n" + dependency, 1)
        if jobs[index][1] == "host":
            condition = "needs.custom-release-smoke.result == 'success'"
            guarded = condition + " && needs.custom-microsandbox-runtime.result == 'success'"
            job = job.replace(" && needs.custom-microsandbox-runtime.result == 'success'", "", 1)
            job = job.replace(condition, guarded, 1)
        text = text[:start] + job + text[end:]
    return text


CHECK_GATE_STEP = """      - name: Require green Verify foundation run on tagged commit
        if: github.ref_type == 'tag' && (github.event_name == 'push' || inputs.draft == true)
        shell: bash
        run: |
          set -euo pipefail
          runs=$(gh run list --repo "$GITHUB_REPOSITORY" --workflow check.yml \
            --commit "$GITHUB_SHA" --json conclusion,event)
          RUNS="$runs" python3 - "$GITHUB_SHA" <<'PY'
          import json
          import os
          import sys

          sha = sys.argv[1]
          runs = json.loads(os.environ["RUNS"])
          if any(r.get("event") == "push" and r.get("conclusion") == "success" for r in runs):
              print(f"Verified green push run of check.yml for {sha}.")
              sys.exit(0)
          if runs and all(r.get("event") == "pull_request" for r in runs):
              sys.exit(
                  f"Refusing tag release for {sha}: check.yml has only pull_request runs "
                  f"for this commit, no successful push run."
              )
          events = sorted({r.get("event") or "unknown" for r in runs})
          sys.exit(
              f"Refusing tag release for {sha}: no successful push run of check.yml "
              f"for this commit (saw events: {events or ['none']})."
          )
          PY
"""


def require_green_check(text: str) -> str:
    """Gate tag publication on a green push run of check.yml for the tagged commit."""
    start = text.index("\n  plan:\n")
    end = text.index("\n  build-local-artifacts:\n", start)
    plan = text[start:end]
    perms = "    permissions:\n      contents: read\n      actions: read\n"
    if perms not in plan:
        if "    permissions:\n" in plan:
            raise ValueError("dist plan job permissions changed; review actions: read")
        marker = '    runs-on: "ubuntu-22.04"\n'
        if marker not in plan:
            raise ValueError("dist plan job changed; review the check.yml gate permissions")
        plan = plan.replace(marker, marker + perms, 1)
    if CHECK_GATE_STEP not in plan:
        pattern = (
            r"^      - name: Require green Verify foundation run on tagged commit\n"
            r".*?(?=^      - uses: actions/checkout@)"
        )
        existing = re.search(pattern, plan, re.M | re.S)
        if existing is not None:
            plan = plan[: existing.start()] + CHECK_GATE_STEP + plan[existing.end() :]
        else:
            checkout = re.search(r"^      - uses: actions/checkout@", plan, re.M)
            if checkout is None:
                raise ValueError("dist plan job has no checkout step; review the check.yml gate")
            plan = plan[: checkout.start()] + CHECK_GATE_STEP + plan[checkout.start() :]
    return text[:start] + plan + text[end:]


RETRY_JOB = """  retry-dropped-macs:
    needs:
      - plan
      - build-local-artifacts
      - custom-microsandbox-runtime
      - custom-agy-image
      - build-global-artifacts
      - custom-release-extras
      - custom-release-smoke
      - host
      - announce
    # A draft that did not come out: retry-macos.yml waits for this run to end and re-runs it when
    # missing Macs are all that stopped it. It needs every job, so a re-run of any brings it back.
    if: ${{ always() && needs.plan.outputs.publishing == 'true' && needs.host.result != 'success' }}
    runs-on: ubuntu-24.04
    timeout-minutes: 5
    permissions:
      actions: write
    steps:
      - name: Ask for a retry if GitHub dropped a Mac job
        run: gh workflow run retry-macos.yml --repo "$GITHUB_REPOSITORY" --ref main -f run="$GITHUB_RUN_ID"
        env:
          GH_TOKEN: ${{ secrets.GITHUB_TOKEN }}
"""


def retry_dropped_macs(text: str) -> str:
    """End a release that produced no draft by asking for a retry of its dropped Mac jobs."""
    existing = re.search(r"\n  retry-dropped-macs:\n.*?(?=\n  [\w-]+:\n|\Z)", text, re.S)
    if existing:
        text = text[: existing.start()] + text[existing.end() :]
    return text.rstrip("\n") + "\n\n" + RETRY_JOB


def main() -> None:
    """Generate pinned dist configuration and apply the publication guard."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--dist", default="dist", help="pinned dist executable")
    parser.add_argument("--check", action="store_true", help="check the publication guard without generating")
    parser.add_argument("--apply", action="store_true", help="re-apply the publication guards without running dist")
    args = parser.parse_args()
    path = ROOT / ".github/workflows/release.yml"
    if not args.check and not args.apply:
        config = ROOT / "dist-workspace.toml"
        original = config.read_text()
        try:
            config.write_text(original.replace('allow-dirty = ["ci"]', "allow-dirty = []"))
            subprocess.run([args.dist, "generate", "--mode", "ci"], cwd=ROOT, check=True)
        finally:
            config.write_text(original)
    text = path.read_text()
    guarded = require_green_check(python_runtime(runtime_artifacts(rehearsals(require_smoke(text)))))
    guarded = retry_dropped_macs(guarded)
    if args.check:
        if guarded != text:
            raise SystemExit("release workflow guards are stale; run tools/release_workflow.py")
    else:
        path.write_text(guarded)


if __name__ == "__main__":
    main()

"""tools/retry_macos_jobs.py against a fake `gh`: only a release that waits for a Mac is re-run."""

import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from datetime import UTC, datetime, timedelta
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "tools"))
import retry_macos_jobs  # noqa: E402

REPO = "owner/repo"
# Recorded from Release run 52478449090, attempt 4 (v0.11.0, 29 December 2026).
DROPPED = {
    "id": 162398316462,
    "name": "custom-release-smoke / smoke (macos-15, aarch64-apple-darwin, false)",
    "status": "completed",
    "conclusion": "cancelled",
    "runner_id": 0,
    "labels": ["macos-15"],
    "steps": [],
}
NOTES = [
    {
        "annotation_level": "failure",
        "message": "The job was not acquired by Runner of type hosted even after multiple attempts",
    },
    {
        "annotation_level": "notice",
        "message": "Due to capacity constraints, jobs targeting macOS arm64 runners may experience longer queue times.",
    },
]
PASSED = {**DROPPED, "id": 1, "name": "plan", "conclusion": "success", "runner_id": 7, "labels": ["ubuntu-24.04"]}
SKIPPED = {**DROPPED, "id": 2, "name": "host", "conclusion": "skipped", "labels": []}
FAKE_GH = """#!/usr/bin/env python3
import json, os, sys
answers = json.load(open(os.environ["FAKE_GH_ANSWERS"]))
key = " ".join(sys.argv[2:])
with open(os.environ["FAKE_GH_LOG"], "a") as log:
    log.write(key + "\\n")
if key not in answers:
    sys.exit(f"HTTP 404: {key}")
answer = answers[key]
if isinstance(answer, list) and "/annotations" not in key:
    # A run asked for again and again: one answer for each look, and the last one from then on.
    looks = open(os.environ["FAKE_GH_LOG"]).read().splitlines().count(key)
    answer = answer[min(looks, len(answer)) - 1]
print(json.dumps(answer))
"""


def release(**changes: Any) -> dict[str, Any]:
    """A failed Release run on a tag, an hour old."""
    return {
        "id": 9,
        "path": ".github/workflows/release.yml",
        "event": "workflow_dispatch",
        "head_branch": "v0.11.0",
        "status": "completed",
        "conclusion": "failure",
        "run_attempt": 4,
        "created_at": (datetime.now(UTC) - timedelta(hours=1)).isoformat(),
        **changes,
    }


class RetryMacosJobs(unittest.TestCase):
    def sweep(self, runs, jobs, notes=NOTES, total=None, refuse=False, args=(), looks=()):
        """Run the tool; its exit status, its output and the runs it re-ran."""
        answers = {
            f"repos/{REPO}/actions/workflows/release.yml/runs?status=failure&per_page=50": {"workflow_runs": runs},
        }
        if looks:
            answers = {f"repos/{REPO}/actions/runs/9": list(looks)}
        for run in runs:
            path = f"repos/{REPO}/actions/runs/{run['id']}"
            count = len(jobs) if total is None else total
            answers[f"{path}/jobs?filter=latest&per_page=100"] = {"total_count": count, "jobs": jobs}
            if not refuse:
                answers[f"-X POST {path}/rerun-failed-jobs"] = {}
        for job in jobs:
            answers[f"repos/{REPO}/check-runs/{job['id']}/annotations"] = notes
        with tempfile.TemporaryDirectory() as tmp:
            fake, log = Path(tmp, "gh"), Path(tmp, "log")
            fake.write_text(FAKE_GH)
            fake.chmod(0o755)
            Path(tmp, "answers").write_text(json.dumps(answers))
            done = subprocess.run(
                [sys.executable, str(ROOT / "tools/retry_macos_jobs.py"), "--repo", REPO, *args],
                capture_output=True,
                text=True,
                env={
                    **os.environ,
                    "PATH": f"{tmp}:{os.environ['PATH']}",
                    "FAKE_GH_ANSWERS": str(Path(tmp, "answers")),
                    "FAKE_GH_LOG": str(log),
                },
            )
            reruns = re.findall(r"^-X POST \S+/runs/(\d+)/rerun-failed-jobs$", log.read_text(), re.M)
        return done.returncode, done.stdout + done.stderr, reruns

    def test_a_release_that_only_waits_for_macs_is_re_run_once(self):
        intel = {**DROPPED, "id": 3, "name": "smoke (macos-15-intel)", "labels": ["macos-15-intel"]}
        status, output, reruns = self.sweep([release()], [PASSED, DROPPED, intel, SKIPPED])
        self.assertEqual((status, reruns), (0, ["9"]), output)
        self.assertIn("re-ran: v0.11.0 (run 9, attempt 4): no Mac was free", output)

    def test_any_other_cause_beside_a_dropped_mac_job_stops_the_retry(self):
        ran = [{"name": "Run tests", "conclusion": "failure"}]
        for change in [
            {"conclusion": "failure", "runner_id": 7, "steps": ran},
            {"conclusion": "timed_out", "runner_id": 7, "steps": ran},
            {"conclusion": "cancelled", "runner_id": 7, "steps": ran},
            {"conclusion": "failure"},
            {"labels": ["ubuntu-24.04"]},
        ]:
            with self.subTest(change=change):
                other = {**DROPPED, "id": 4, "name": "other", **change}
                status, output, reruns = self.sweep([release()], [DROPPED, other])
                self.assertEqual((status, reruns), (0, []), output)
                self.assertIn("left alone: v0.11.0", output)
                self.assertIn("other ended as", output)

    def test_a_cancelled_job_without_githubs_note_is_left_alone(self):
        for notes in [[], [{"message": "The run was canceled by @someone."}], NOTES[1:]]:
            with self.subTest(notes=notes):
                status, output, reruns = self.sweep([release()], [DROPPED], notes=notes)
                self.assertEqual((status, reruns), (0, []), output)
                self.assertIn("does not say that no runner took it", output)

    def test_attempts_are_capped(self):
        limit = retry_macos_jobs.MAX_ATTEMPTS
        self.assertEqual(self.sweep([release(run_attempt=limit - 1)], [DROPPED])[2], ["9"])
        status, output, reruns = self.sweep([release(run_attempt=limit)], [DROPPED])
        self.assertEqual((status, reruns), (0, []), output)
        self.assertIn(f"{limit} attempts, and the limit is {limit}", output)

    def test_only_a_recent_failed_run_on_a_version_tag_counts(self):
        old = (datetime.now(UTC) - retry_macos_jobs.MAX_AGE - timedelta(minutes=5)).isoformat()
        for change in [
            {"head_branch": "main"},
            {"head_branch": "vamsi-topic"},
            {"head_branch": None},
            {"event": "pull_request"},
            {"conclusion": "cancelled"},
            {"status": "queued", "conclusion": None},
            {"created_at": old},
        ]:
            with self.subTest(change=change):
                status, output, reruns = self.sweep([release(**change)], [DROPPED])
                self.assertEqual((status, reruns), (0, []), output)
                self.assertIn("no failed release", output)
        self.assertEqual(self.sweep([release(event="push", head_branch="v1.0.0-rc.1")], [DROPPED])[2], ["9"])

    def test_a_job_list_that_is_cut_short_is_not_trusted(self):
        status, output, reruns = self.sweep([release()], [DROPPED], total=101)
        self.assertEqual((status, reruns), (0, []), output)
        self.assertIn("only 1 could be read", output)

    def test_a_named_run_is_waited_for_and_then_re_run_alone(self):
        # The job that starts the retry is still part of the run when the first look comes.
        going = release(status="in_progress", conclusion=None)
        args = ["--run", "9", "--every", "0"]
        status, output, reruns = self.sweep([release()], [DROPPED], args=args, looks=[going, going, release()])
        self.assertEqual((status, reruns), (0, ["9"]), output)
        self.assertEqual(output.count("re-ran: "), 1, output)

    def test_a_named_run_that_a_person_cancelled_or_that_failed_is_left_alone(self):
        args = ["--run", "9", "--every", "0"]
        broken = {**DROPPED, "id": 4, "name": "build", "conclusion": "failure", "runner_id": 7}
        for run, jobs in [(release(conclusion="cancelled"), [DROPPED]), (release(), [DROPPED, broken])]:
            with self.subTest(run=run["conclusion"]):
                status, output, reruns = self.sweep([run], jobs, args=args, looks=[run])
                self.assertEqual((status, reruns), (0, []), output)

    def test_a_named_run_that_never_ends_or_is_no_release_fails_the_job(self):
        args = ["--run", "9", "--every", "0"]
        for run, said in [
            (release(status="in_progress", conclusion=None), "had not ended"),
            (release(path=".github/workflows/check.yml"), "not .github/workflows/release.yml"),
        ]:
            with self.subTest(said=said):
                status, output, reruns = self.sweep([run], [DROPPED], args=args, looks=[run])
                self.assertEqual((status, reruns), (1, []), output)
                self.assertIn(said, output)

    def test_a_dry_run_changes_nothing(self):
        status, output, reruns = self.sweep([release()], [DROPPED], args=["--dry-run"])
        self.assertEqual((status, reruns), (0, []), output)
        self.assertIn("would re-run: v0.11.0", output)

    def test_a_refusal_from_github_fails_the_job_with_its_words(self):
        status, output, _ = self.sweep([release()], [DROPPED], refuse=True)
        self.assertEqual(status, 1)
        self.assertIn("HTTP 404", output)
        self.assertNotIn("Traceback", output)

    def test_the_workflow_runs_the_tool_from_main_with_the_least_it_needs(self):
        text = (ROOT / ".github/workflows/retry-macos.yml").read_text()
        self.assertIn("permissions: {}\n", text)
        self.assertIn(
            "    permissions:\n      contents: read\n      actions: write\n      checks: read\n    steps:\n", text
        )
        self.assertIn("    if: github.ref == 'refs/heads/main'\n", text)
        self.assertIn('--repo "$GITHUB_REPOSITORY" ${RUN:+--run "$RUN"}\n', text)
        self.assertIn("          RUN: ${{ inputs.run }}\n", text)
        # GitHub starts this repository's schedules hours late: the release starts the retry.
        self.assertNotIn("schedule:", text)
        for use in re.findall(r"uses:\s*(\S+)", text):
            self.assertRegex(use, r"^[\w.-]+/[\w.-]+@[0-9a-f]{40}$")

    def test_a_release_without_a_draft_starts_the_retry_after_every_other_job(self):
        text = (ROOT / ".github/workflows/release.yml").read_text().split("\njobs:\n", 1)[1]
        jobs = dict(re.findall(r"^  ([\w-]+):\n(.*?)(?=^  [\w-]+:\n|\Z)", text, re.M | re.S))
        retry = jobs.pop("retry-dropped-macs")
        needs = re.findall(r"^      - ([\w-]+)$", retry.split("    needs:\n", 1)[1].split("    #", 1)[0], re.M)
        # Only a rehearsal has no draft to make.
        self.assertEqual(set(needs), set(jobs) - {"rehearsal"})
        self.assertIn(
            "if: ${{ always() && needs.plan.outputs.publishing == 'true' && needs.host.result != 'success' }}", retry
        )
        self.assertIn("    permissions:\n      actions: write\n    steps:\n", retry)
        self.assertIn('gh workflow run retry-macos.yml --repo "$GITHUB_REPOSITORY" --ref main', retry)
        self.assertIn('-f run="$GITHUB_RUN_ID"', retry)


if __name__ == "__main__":
    unittest.main()

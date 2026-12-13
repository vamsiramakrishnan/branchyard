"""Shared local and pull request diagnostics. Only the project adapters run checks."""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import subprocess
import sys
import time
import traceback
from collections.abc import Callable
from dataclasses import asdict, dataclass
from pathlib import Path
from tempfile import TemporaryDirectory
from typing import Any
from urllib.parse import quote

ROOT = Path(__file__).resolve().parents[1]


@dataclass(frozen=True)
class Finding:
    rule: str
    path: str
    line: int
    message: str
    guidance: str
    column: int = 1
    evidence: str = "static"


Check = Callable[[], list[Finding]]
Report = dict[str, Any]


def record(root: Path, name: str, issue: Finding, sources: dict[str, list[bytes]]) -> Report:
    """Identify an occurrence by its line content, never publish the line itself."""
    path = (root / issue.path).resolve(strict=True)
    if path.relative_to(root).as_posix() != issue.path or not path.is_file():
        raise ValueError("invalid finding location")
    if not re.fullmatch(r"[A-Z]+[0-9]{3}", issue.rule) or issue.line < 1 or issue.column < 1:
        raise ValueError("invalid rule or position")
    if not all(t.strip() and t.isprintable() for t in (issue.message, issue.guidance, issue.evidence, issue.path)):
        raise ValueError("missing or multiline finding")
    if issue.path not in sources:
        sources[issue.path] = path.read_bytes().splitlines()
    line = sources[issue.path][issue.line - 1].strip()
    key = json.dumps([name, issue.rule, issue.path, issue.message]).encode()
    fingerprint = hashlib.sha256(key + b"\0" + line).hexdigest()
    return dict(asdict(issue), check=name, fingerprint=fingerprint)


def analyze(project: str, checks: dict[str, Check], root: Path = ROOT, *, debug: bool = False) -> Report:
    if not checks:
        raise ValueError("no checks selected")
    revision = subprocess.check_output(
        ["git", "rev-parse", "--verify", "HEAD"], cwd=root, text=True, stderr=subprocess.PIPE, timeout=10
    ).strip()
    if not re.fullmatch("[a-f0-9]{40}", revision):
        raise ValueError("invalid commit ID")
    details: list[Report] = []
    results: list[Report] = []
    sources: dict[str, list[bytes]] = {}
    for name, run in checks.items():
        start = time.monotonic()
        detail: Report = {"name": name, "count": 0}
        try:
            rows = [record(root, name, finding, sources) for finding in run()]
            results.extend(rows)
            detail.update(status="findings" if rows else "pass", count=len(rows))
        except (Exception, SystemExit) as exc:
            # Analyzer failure must never count as a clean result. Never copy arbitrary process output into CI.
            detail.update(status="error", error=type(exc).__name__)
            if debug:
                traceback.print_exc()
        detail["elapsed_ms"] = round(1000 * (time.monotonic() - start))
        details.append(detail)
    results.sort(key=lambda row: (row["path"], row["line"], row["column"], row["rule"], row["fingerprint"]))
    return {
        "version": 1,
        "project": project,
        "revision": revision,
        "checks": details,
        "findings": results,
        "live": False,
        "evidence": "local-mock"
        if any(name in checks for name in ("contract", "recovery", "delegation"))
        else "static",
    }


def status(report: Report) -> int:
    if any(c["status"] == "error" for c in report["checks"]):
        return 2
    return 1 if report["findings"] else 0


def sarif(report: Report) -> Report:
    results = []
    for item in report["findings"]:
        location = {
            "artifactLocation": {"uri": quote(item["path"])},
            "region": {"startLine": item["line"], "startColumn": item["column"]},
        }
        results.append(
            {
                "ruleId": item["rule"],
                "level": "error",
                "message": {"text": f"{item['message']} {item['guidance']}"},
                "locations": [{"physicalLocation": location}],
                "partialFingerprints": {"occurrence/v1": item["fingerprint"]},
                "properties": {"evidence": item["evidence"], "check": item["check"]},
            }
        )
    failed = [
        {"level": "error", "message": {"text": f"{c['name']} failed ({c['error']})"}}
        for c in report["checks"]
        if c["status"] == "error"
    ]
    return {
        "version": "2.1.0",
        "runs": [
            {
                "tool": {"driver": {"name": report["project"]}},
                "results": results,
                "invocations": [{"executionSuccessful": not failed, "toolExecutionNotifications": failed}],
                "properties": {k: report[k] for k in ("revision", "checks", "live", "evidence")},
            }
        ],
    }


def escape(value: str) -> str:
    return value.replace("%", "%25").replace("\r", "%0D").replace("\n", "%0A").replace(":", "%3A").replace(",", "%2C")


def render(report: Report, github: bool) -> None:
    for check in report["checks"]:
        message = f"{check['name']} {check['status']} ({check['elapsed_ms']} ms)"
        if check["status"] == "error":
            message += f" {check['error']}. Repeat locally with --debug."
            if github:
                message = "::error::" + escape(message)
        print(message)
    for f in report["findings"]:
        path, line, column = f["path"], f["line"], f["column"]
        message = f"{f['rule']} {f['message']} {f['guidance']}"
        if github:
            print(f"::error file={escape(path)},line={line},col={column},title={f['rule']}::{escape(message)}")
        else:
            print(f"{path}:{line}:{column}: {message}")


def parity(root: Path, fixture: str, peer: Path, other: str) -> list[Finding]:
    if (root / fixture).read_bytes() == (peer / other).read_bytes():
        return []
    return [
        Finding(
            "CONTRACT001",
            fixture,
            1,
            "The two projects disagree on the sandbox request fixture.",
            "Reconcile the wire format and run both contract tests before updating the fixture.",
            evidence="fixture-comparison",
        )
    ]


def parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description="Run repository checks and report actionable diagnostics.")
    p.add_argument(
        "--peer", type=Path, help="also compare the sandbox fixture with a local checkout of the other project"
    )
    p.add_argument("--extended", action="store_true", help="include behavioral tests with local doubles")
    p.add_argument("--report-dir", type=Path, help="write analysis.json and analysis.sarif")
    p.add_argument("--debug", action="store_true", help="print analyzer tracebacks locally on failure")
    output = p.add_mutually_exclusive_group()
    output.add_argument("--github", action="store_true", help="emit GitHub Actions annotations")
    output.add_argument("--json", action="store_true", help="write a single JSON document to stdout")
    return p


def write_reports(directory: Path, report: Report) -> None:
    """Stage both files before publishing. Comparisons use the JSON file, so publish it last."""
    with TemporaryDirectory(dir=directory) as scratch:
        staged = Path(scratch)
        for name, data in (("analysis.json", report), ("analysis.sarif", sarif(report))):
            (staged / name).write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
        (staged / "analysis.sarif").replace(directory / "analysis.sarif")
        try:
            (staged / "analysis.json").replace(directory / "analysis.json")
        except OSError:
            (directory / "analysis.sarif").unlink(missing_ok=True)
            raise


def review(project: str, args: argparse.Namespace, checks: dict[str, Check]) -> int:
    if args.peer:
        paths = ("tools/qualification/sandbox_contract.json", "tools/sandbox_contract.json")
        local, peer = paths if project == "aiplex" else paths[::-1]
        checks["fixture"] = lambda: parity(ROOT, local, args.peer, peer)
    directory = args.report_dir
    try:
        if directory:
            directory.mkdir(parents=True, exist_ok=True)
            # A failed rerun must not leave the previous successful result at the same path.
            for name in ("analysis.json", "analysis.sarif"):
                (directory / name).unlink(missing_ok=True)
        report = analyze(project, checks, debug=args.debug)
        if directory:
            write_reports(directory, report)
    except (OSError, subprocess.SubprocessError, ValueError) as exc:
        if args.debug:
            traceback.print_exc()
        message = f"Analysis incomplete ({type(exc).__name__}). Check Git HEAD and the report directory."
        print(("::error::" if args.github else "") + message, file=sys.stderr)
        return 2
    if args.json:
        print(json.dumps(report))
    else:
        render(report, args.github)
    return status(report)

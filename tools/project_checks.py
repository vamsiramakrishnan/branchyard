"""Map Branchyard's existing Rust checks to review findings without copying source into reports."""

import json
from bisect import bisect_left, bisect_right
from collections.abc import Callable
from pathlib import Path

import check_handrolled
import check_silent_failures as silent
import check_wire
from analysis_core import Finding

ROOT = Path(__file__).resolve().parents[1]
BANLIST = "tools/handrolled_banlist.toml"


def _ratchet(root: Path, config: str, path: str, problem: str, guidance: str) -> Finding:
    """Point at the allowance even when the corresponding source was deleted."""
    lines = (root / config).read_text(encoding="utf-8").splitlines()
    line = next((n for n, text in enumerate(lines, 1) if json.dumps(path) in text), 1)
    return Finding(rule="RATCHET001", path=config, line=line, message=problem, guidance=guidance)


def wire(root: Path = ROOT) -> list[Finding]:
    allowed = json.loads((root / check_wire.RATCHET).read_text(encoding="utf-8"))
    problems, counts = check_wire.scan(root)
    findings = []
    # The guard supplies a line for chunk parsing and only a file for httparse.
    for problem in problems:
        location, _, reason = problem.rpartition(": ")
        if reason.startswith("parses a chunk size"):
            path, line = location.rsplit(":", 1)
            findings.append(
                Finding(
                    rule="WIRE001",
                    path=path,
                    line=int(line),
                    message="Duplicate HTTP chunk size parser.",
                    guidance="Use branchyard_wire::ChunkedReader or parse_chunk_size.",
                )
            )
        elif "httparse" in reason:
            text = (root / location).read_text(encoding="utf-8")
            match = check_wire.HTTPARSE.search(text)
            if not match:
                raise ValueError("Cannot locate the reported httparse usage")
            findings.append(
                Finding(
                    rule="WIRE002",
                    path=location,
                    line=text.count("\n", 0, match.start()) + 1,
                    message="HTTP headers parsed outside branchyard-wire.",
                    guidance="Use branchyard_wire::read_request_head or read_response_head.",
                )
            )
        else:
            raise ValueError("Unrecognized HTTP wire diagnostic")

    for kind, current in counts.items():
        entries = allowed.get(kind, {})
        for path in sorted(current.keys() | entries.keys()):
            count, limit = current.get(path, 0), entries.get(path, 0)
            if count < limit:
                findings.append(
                    _ratchet(
                        root,
                        check_wire.RATCHET,
                        path,
                        f"{kind} fell from {limit} to {count}.",
                        "Lower the count or remove the obsolete entry.",
                    )
                )
            elif count > limit:
                body = check_wire.strip_tests((root / path).read_text(encoding="utf-8"))
                pattern = check_wire.FRAMING_LITERAL if kind == "framing_literals" else check_wire.LINE_READ
                # The head matcher accepts Rust syntax split across multiple lines.
                ends = [i for i, c in enumerate(body) if c == "\n"]
                lines = {bisect_right(ends, m.start()) + 1 for m in pattern.finditer(body)}
                for line in sorted(lines):
                    findings.append(
                        Finding(
                            rule="WIRE003",
                            path=path,
                            line=line,
                            message=f"HTTP framing exceeds the {kind} allowance.",
                            guidance=f"Found {count}, allowed {limit}. Use branchyard-wire for new HTTP parsing.",
                        )
                    )
    return findings


def silent_failures(root: Path = ROOT) -> list[Finding]:
    entries = json.loads((root / silent.RATCHET).read_text(encoding="utf-8"))["reads"]
    findings = []
    for path in silent.scan(root):
        # Find the first line completing a potentially multi-line expression.
        lines = silent.non_test((root / path).read_text(encoding="utf-8")).splitlines(keepends=True)
        line = bisect_left(range(len(lines)), True, key=lambda i: silent.has_idiom("".join(lines[: i + 1]))) + 1
        findings.append(
            Finding(
                rule="SILENT002",
                path=path,
                line=line,
                message="A poisoned lock is recovered silently.",
                guidance="Use branchyard_support::LockExt::lock_recovering with the lock name.",
            )
        )

    found = silent.scan_reads(root)
    for path in sorted(found.keys() | entries.keys()):
        hits = found.get(path, [])
        limit = entries[path]["count"] if path in entries else 0
        if len(hits) < limit:
            findings.append(
                _ratchet(
                    root,
                    silent.RATCHET,
                    path,
                    f"Silent reads fell from {limit} to {len(hits)}.",
                    "Run python3 tools/check_silent_failures.py --update.",
                )
            )
        elif len(hits) > limit:
            # A count alone cannot tell which occurrence was newly introduced.
            for line, _, _ in hits:
                findings.append(
                    Finding(
                        rule="SILENT001",
                        path=path,
                        line=line,
                        message="Failed reads treated as empty exceed the allowance for this file.",
                        guidance=(
                            f"Found {len(hits)}, allowed {limit}. Return the error or log a justified fallback "
                            "with branchyard_support::best_effort."
                        ),
                    )
                )
        if path in entries and not str(entries[path].get("why", "")).strip():
            findings.append(
                _ratchet(
                    root,
                    silent.RATCHET,
                    path,
                    "A read fallback has no rationale.",
                    "Document why this fallback is tolerated in the why field.",
                )
            )
    return findings


def handrolled(root: Path = ROOT) -> list[Finding]:
    try:
        bans, entries = check_handrolled.load(root / BANLIST)
    except SystemExit:
        # The existing standalone command exits when its configuration is invalid.
        raise ValueError("Invalid handrolled banlist. Run python3 tools/check_handrolled.py for details.") from None
    found = check_handrolled.scan(root, bans)
    findings = []
    for key in sorted(found.keys() | entries.keys()):
        name, path = key
        lines = found.get(key, [])
        limit = entries[key]["count"] if key in entries else 0
        if len(lines) < limit:
            findings.append(
                _ratchet(
                    root,
                    BANLIST,
                    path,
                    f"{name} fell from {limit} to {len(lines)}.",
                    "Lower the count or remove the obsolete allowance.",
                )
            )
        elif len(lines) > limit:
            for line in lines:
                findings.append(
                    Finding(
                        rule="CODEC001",
                        path=path,
                        line=line,
                        message=f"Duplicate implementation exceeds the {name} allowance.",
                        guidance=f"Found {len(lines)}, allowed {limit}. Use {bans[name]['use']}.",
                    )
                )
    return findings


def checks() -> dict[str, Callable[[], list[Finding]]]:
    return {"wire": wire, "silent": silent_failures, "handrolled": handrolled}

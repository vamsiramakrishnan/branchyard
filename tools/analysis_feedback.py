"""Compare two completed analysis runs. Votes describe usefulness and never suppress a finding."""

import argparse
import json
import re
from collections import Counter, defaultdict
from pathlib import Path

Identities = dict[str, tuple[str, str]]

REASONS = {
    "useful": ("caught-bug", "actionable"),
    "not-useful": ("false-positive", "unclear", "not-actionable", "already-handled"),
}


def unique_object(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError("duplicate JSON field")
    return result


def invalid_number(_):
    raise ValueError("invalid JSON number")


def read(path):
    return json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=unique_object, parse_constant=invalid_number)


def report(path: Path, identities: Identities) -> tuple[str, str, set[str], Counter[str]]:
    """Reject partial runs so missing evidence cannot be reported as a fix."""
    data = read(path)
    if (
        not isinstance(data, dict)
        or type(data.get("version")) is not int
        or data["version"] != 1
        or data.get("project") not in ("aiplex", "branchyard")
        or not re.fullmatch("[a-f0-9]{40}", data.get("revision", ""))
        or not isinstance(data.get("findings"), list)
        or not isinstance(data.get("checks"), list)
        or not data["checks"]
    ):
        raise ValueError("expected a version 1 report with a project, commit, checks and findings")
    expected = {}
    for item in data["checks"]:
        name, count = item["name"], item["count"]
        if not isinstance(name, str) or not name.strip() or name in expected:
            raise ValueError("invalid or repeated check")
        if type(count) is not int or count < 0 or item["status"] != ("findings" if count else "pass"):
            raise ValueError("failed or incomplete analysis")
        expected[name] = count
    observed: Counter[str] = Counter()
    occurrences: Counter[str] = Counter()
    for item in data["findings"]:
        key, rule, check = item["fingerprint"], item["rule"], item["check"]
        if (
            not re.fullmatch("[a-f0-9]{64}", key)
            or not re.fullmatch("[A-Z]+[0-9]{3}", rule)
            or any(type(item[k]) is not int or item[k] < 1 for k in ("line", "column"))
            or any(
                not isinstance(item[k], str) or not item[k].strip() for k in ("path", "message", "guidance", "evidence")
            )
            or check not in expected
            or identities.setdefault(key, (rule, check)) != (rule, check)
        ):
            raise ValueError("invalid or inconsistent finding")
        observed[check] += 1
        occurrences[key] += 1
    if observed != Counter(expected):
        raise ValueError("finding counts disagree with checks")
    return data["project"], data["revision"], set(expected), occurrences


def validate_vote(vote: list[str]) -> None:
    if not isinstance(vote, list) or len(vote) != 2 or vote[1] not in REASONS.get(vote[0], ()):
        raise ValueError(f"choose a verdict and a reason from {REASONS}")


def feedback(
    directory: Path | None, project: str, identities: Identities, vote: list[str] | None
) -> dict[str, list[str]]:
    """One vote per project and fingerprint. Store only the verdict and reason codes."""
    if directory is None:
        if vote:
            raise ValueError("--vote requires --votes DIR")
        return {}
    folder = directory / project
    votes = {}
    for key in identities:
        try:
            votes[key] = read(folder / f"{key}.json")
        except FileNotFoundError:
            continue
        validate_vote(votes[key])
    if vote:
        key, *choice = vote
        if key not in identities:
            raise ValueError("choose a fingerprint from either report")
        validate_vote(choice)
        folder.mkdir(parents=True, exist_ok=True)
        with (folder / f"{key}.json").open("x", encoding="utf-8") as target:
            json.dump(choice, target)
        votes[key] = choice
    return votes


def compare(before: Path, after: Path, directory: Path | None, vote: list[str] | None) -> dict[str, object]:
    identities: Identities = {}
    project, base, checks, old = report(before, identities)
    other, head, current, new = report(after, identities)
    if (project, checks) != (other, current):
        raise ValueError("compare reports from the same project with the same checks")
    votes = feedback(directory, project, identities, vote)
    totals: dict[str, Counter[str]] = defaultdict(Counter)
    for key, (rule, _) in identities.items():
        row = totals[rule]
        shared = min(old[key], new[key])
        row["persistent"] += shared
        row["new"] += new[key] - shared
        row["cleared"] += old[key] - shared
        if key in votes:
            _, reason = votes[key]
            row[reason] += 1
    rules = {}
    for rule, row in totals.items():
        useful = sum(row[reason] for reason in REASONS["useful"])
        rejected = sum(row[reason] for reason in REASONS["not-useful"])
        rules[rule] = {
            "new": row["new"],
            "persistent": row["persistent"],
            "cleared": row["cleared"],
            "useful": useful,
            "not_useful": rejected,
            "observed_useful_fraction": useful / (useful + rejected) if useful + rejected else None,
            "reasons": {k: row[k] for reasons in REASONS.values() for k in reasons if row[k]},
        }
    return {"project": project, "base": base, "head": head, "rules": rules}


def main(argv: list[str] | None = None) -> None:
    parser = argparse.ArgumentParser(description=__doc__, epilog=f"Vote options: {REASONS}")
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    parser.add_argument("--votes", type=Path, metavar="DIR", help="read local votes for these findings")
    parser.add_argument("--vote", nargs=3, metavar=("FINGERPRINT", "VERDICT", "REASON"), help="record a new vote")
    args = parser.parse_args(argv)
    try:
        result = compare(args.before, args.after, args.votes, args.vote)
    except FileExistsError:
        parser.error("a vote already exists for this finding")
    except (KeyError, TypeError):
        parser.error("missing or malformed report or vote fields")
    except (OSError, ValueError, RecursionError) as exc:
        parser.error(str(exc))
    print(json.dumps(result, sort_keys=True, indent=2))


if __name__ == "__main__":
    main()

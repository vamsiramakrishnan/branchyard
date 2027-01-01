#!/usr/bin/env python3
"""Undo one named rule of the engine at a time and require its tests to notice.

    python3 tools/check_rules.py --check              every rule still applies; builds nothing
    python3 tools/check_rules.py                      undo every rule, one at a time
    python3 tools/check_rules.py --rule ID            only this one (repeatable)
    python3 tools/check_rules.py --shard 1/3          the first of three parts, for CI

A passing test says the code does something; it does not say the test would fail if the
code stopped. tools/rules.toml names rules that matter, each as a [[rule]]:

  id        a short name, unique
  what      the rule in one sentence, as it is while the code is right
  contract  the rules of docs/durability-contract.md it pins (T1, O1, ...); may be empty
  file      the file that keeps it
  find      text that is in that file exactly once
  replace   the same text with the rule undone (it must still compile)
  package   the crate whose tests must notice
  tests     those tests, by full name (`module::test`), as `cargo nextest list` prints them
  fails     optional: text the failing run must print, when a test could fail for another reason

A run copies the checkout (tracked and new files, uncommitted edits included) to a temporary
directory, builds there and removes it at the end, also after a failure, Ctrl-C or SIGTERM.
The checkout is only read. The named tests must first exist and pass with nothing undone.
Then each rule is undone in the copy, its tests run, and the file is put back:

  caught     a named test failed, as it should
  SURVIVED   every named test passed: nothing pins the rule
  ELSEWHERE  a test failed without printing `fails`
  BROKEN     the undone rule does not compile, so nothing was tested
  ERROR      the run ended some other way (a timeout, a nextest error)

Exit 0: every rule was caught. 1: one survived, or failed elsewhere. 2: something could not be
judged (a stale rule, a test that is missing or already fails, BROKEN, ERROR, wrong usage).
An interrupted run exits 130.
"""

import argparse
import contextlib
import json
import os
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import tomllib
from pathlib import Path
from typing import NamedTuple

ROOT = Path(__file__).resolve().parents[1]
RULES = "tools/rules.toml"
CONTRACT = "docs/durability-contract.md"
FIELDS = {"id", "what", "contract", "file", "find", "replace", "package", "tests", "fails"}
OPTIONAL = {"fails"}

# cargo-nextest's exit codes. Only the first says that a test ran and failed: a filter that is
# not valid exits 94 and one that matches nothing exits 4, and either would look like a catch
# to a script that asks only for "not zero".
TESTS_FAILED = 100
BUILD_FAILED = 101

# A result line of a test that did not pass, as nextest prints it:
#         FAIL [   0.424s] (355/485) branchyard::it durable::a_test
NOT_PASSED = re.compile(
    r"^\s+(?:FAIL|TIMEOUT|ABORT|SIG[A-Z0-9]+|LEAK-FAIL)\s+\[[^\]]*\](?:\s+\([^)]*\))?\s+\S+\s+(\S+)"
)

# How long cargo and the tests it started get to end once asked, before they are killed.
GRACE_SECONDS = 15
SHOWN_LINES = 25


class Problem(Exception):
    """Something that stops the run before a rule can be judged."""


class Rule(NamedTuple):
    id: str
    what: str
    contract: tuple
    file: str
    find: str
    replace: str
    package: str
    tests: tuple
    fails: str = ""


class Ran(NamedTuple):
    """A command that ended: its exit code (None when it was stopped for time) and its output."""

    code: int | None
    out: str
    err: str


# ---- the rules, and whether each still applies ----


def load(path):
    """The rules in `path`. Raises Problem for a file that is not a list of whole rules."""
    try:
        data = tomllib.loads(path.read_text(encoding="utf-8"))
    except (OSError, tomllib.TOMLDecodeError) as error:
        raise Problem(f"{path}: {error}") from error
    if set(data) != {"rule"}:
        raise Problem(f"{path}: expected [[rule]] tables and nothing else, found {sorted(data)}")
    rules = []
    for number, row in enumerate(data["rule"], 1):
        name = row.get("id") or f"rule {number}"
        wrong = sorted((FIELDS - OPTIONAL - set(row)) | (set(row) - FIELDS))
        if wrong:
            raise Problem(f"{path}: {name}: missing or unknown: {', '.join(wrong)}")
        for field in ("contract", "tests"):
            if not isinstance(row[field], list) or not all(isinstance(item, str) for item in row[field]):
                raise Problem(f"{path}: {name}: {field} must be a list of strings")
        for field in sorted(set(row) - {"contract", "tests"}):
            if not isinstance(row[field], str) or not (row[field] or field == "replace"):
                raise Problem(f"{path}: {name}: {field} must be text")
        if not row["tests"]:
            raise Problem(f"{path}: {name}: names no test")
        rules.append(Rule(**{**row, "contract": tuple(row["contract"]), "tests": tuple(row["tests"])}))
    ids = [rule.id for rule in rules]
    for repeated in sorted({name for name in ids if ids.count(name) > 1}):
        raise Problem(f"{path}: {repeated} is there twice")
    return rules


def functions(root, package):
    """The name of every function in the Rust files of `package`."""
    names = set()
    for path in sorted((root / "crates" / package).rglob("*.rs")):
        names.update(re.findall(r"\bfn\s+(\w+)\s*[(<]", path.read_text(encoding="utf-8", errors="replace")))
    return names


def stale(root, rules):
    """One line for each way a rule no longer fits the checkout at `root`; reads files only."""
    problems = []
    contract = root / CONTRACT
    known = set(
        re.findall(r"(?m)^\| ([A-Z]\d+) \|", contract.read_text(encoding="utf-8")) if contract.is_file() else ()
    )
    found: dict[str, set] = {}
    for rule in rules:
        path = root / rule.file
        if path.is_file():
            count = path.read_text(encoding="utf-8").count(rule.find)
            if count != 1:
                problems.append(f"{rule.id}: `find` is in {rule.file} {count} times, not once")
        else:
            problems.append(f"{rule.id}: there is no file {rule.file}")
        if rule.find == rule.replace:
            problems.append(f"{rule.id}: `replace` is the same text as `find`")
        for name in rule.contract:
            if name not in known:
                problems.append(f"{rule.id}: {CONTRACT} has no rule {name}")
        if not (root / "crates" / rule.package / "Cargo.toml").is_file():
            problems.append(f"{rule.id}: there is no crate crates/{rule.package}")
            continue
        if rule.package not in found:
            found[rule.package] = functions(root, rule.package)
        for test in rule.tests:
            if test.rsplit("::", 1)[-1] not in found[rule.package]:
                problems.append(f"{rule.id}: crates/{rule.package} has no test {test}")
    return problems


def select(rules, wanted, shard):
    """The rules this run covers: those `wanted` names (all when empty), then the `shard` of them."""
    ids = {rule.id for rule in rules}
    unknown = [name for name in wanted if name not in ids]
    if unknown:
        raise Problem(f"no such rule: {', '.join(unknown)}")
    chosen = [rule for rule in rules if not wanted or rule.id in wanted]
    if shard:
        index, count = shard
        chosen = chosen[index - 1 :: count]
    return chosen


def shard_argument(text):
    match = re.fullmatch(r"(\d+)/(\d+)", text)
    if not match or not 1 <= int(match.group(1)) <= int(match.group(2)):
        raise argparse.ArgumentTypeError(f"{text!r} is not i/n with i from 1 to n")
    return int(match.group(1)), int(match.group(2))


# ---- the copy, and commands in it ----


def copy_checkout(root, to):
    """Copy the files git tracks or would add from `root` to `to`, as they are on disk now.

    Each copy is written now, not given the original's time: cargo compares times, and a target
    directory that another tree used must not make the copy's crates look built.
    """
    listed = subprocess.run(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"], cwd=root, capture_output=True
    )
    if listed.returncode != 0:
        raise Problem(f"git ls-files: {listed.stderr.decode('utf-8', 'replace').strip()}")
    for name in sorted(set(listed.stdout.decode("utf-8", "surrogateescape").split("\0")) - {""}):
        source, target = root / name, to / name
        if source.is_symlink():
            target.parent.mkdir(parents=True, exist_ok=True)
            target.symlink_to(os.readlink(source))
        elif source.is_file():  # not one deleted but not committed, nor a worktree nested in this one
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(source, target)
            shutil.copymode(source, target)


@contextlib.contextmanager
def copied(root):
    """A temporary directory with a copy of `root` in `tree`, removed however the block ends."""
    base = Path(tempfile.mkdtemp(prefix="branchyard-rules-"))
    try:
        (base / "tree").mkdir()
        copy_checkout(root, base / "tree")
        yield base
    finally:
        # A second Ctrl-C must not leave half of it behind.
        before = {sig: signal.signal(sig, signal.SIG_IGN) for sig in (signal.SIGINT, signal.SIGTERM)}
        try:
            shutil.rmtree(base, ignore_errors=True)
            if base.exists():
                print(f"could not remove {base}; delete it by hand", file=sys.stderr)
        finally:
            for sig, handler in before.items():
                signal.signal(sig, handler)


def stop(process):
    """End `process`, which leads its own process group: asked first, so that nextest stops the
    tests it started (each in a group of its own), then killed."""
    for sig, seconds in ((signal.SIGTERM, GRACE_SECONDS), (signal.SIGKILL, None)):
        with contextlib.suppress(ProcessLookupError):
            os.killpg(process.pid, sig)
        try:
            process.wait(timeout=seconds)
            return
        except subprocess.TimeoutExpired:
            continue


class Bench:
    """The copy of the checkout, and how cargo runs in it."""

    def __init__(self, base, target, timeout):
        self.base = base
        self.tree = base / "tree"
        self.timeout = timeout
        # What the caller's shell says about cargo's target directory is not followed: the last
        # rule undone leaves a library with the rule missing there, newer than any source file.
        self.env = {
            key: value
            for key, value in os.environ.items()
            if key not in ("BRANCHYARD_BLESS", "BY_UPDATE_SCHEMA", "CARGO_BUILD_TARGET_DIR")
            and not key.startswith("NEXTEST")
        }
        self.env["CARGO_TARGET_DIR"] = str(target or base / "target")

    def cargo(self, *argv):
        """Run cargo in the copy; its output goes through files, so that a process a test left
        behind cannot hold this one open."""
        with (self.base / "out").open("w+b") as out, (self.base / "err").open("w+b") as err:
            process = subprocess.Popen(
                ["cargo", *argv],
                cwd=self.tree,
                env=self.env,
                stdin=subprocess.DEVNULL,
                stdout=out,
                stderr=err,
                start_new_session=True,
            )
            code: int | None = None
            try:
                code = process.wait(timeout=self.timeout)
            except subprocess.TimeoutExpired:
                stop(process)
            except BaseException:
                stop(process)
                raise
            texts = []
            for file in (out, err):
                file.seek(0)
                texts.append(file.read().decode("utf-8", "replace"))
        return Ran(code, *texts)

    def find(self, package, tests):
        """{test: the cargo arguments that select its binaries} for the `tests` that exist in
        `package` and are not ignored. Builds the package's tests."""
        listed = self.cargo(
            *("nextest", "list", "--locked", "--offline", "--color", "never", "--message-format", "json"),
            *("-p", package, "-E", filterset(tests)),
        )
        if listed.code != 0:
            raise Problem(f"cargo nextest list -p {package}: {ended(listed)}\n{tail(listed)}")
        found: dict[str, set] = {}
        for suite in json.loads(listed.out)["rust-suites"].values():
            for name, case in suite.get("testcases", {}).items():
                if name in tests and case["filter-match"]["status"] == "matches":
                    found.setdefault(name, set()).add(binary(suite))
        return found

    def run(self, package, tests, binaries, *how):
        """Run `tests` of `package`, building only the binaries they are in. The `ci` profile
        reports every failure and kills a test that hangs."""
        return self.cargo(
            *("nextest", "run", "--locked", "--offline", "--color", "never", "--profile", "ci", *how),
            *("-p", package, *(argument for chosen in sorted(binaries) for argument in chosen)),
            *("-E", filterset(tests)),
        )


def filterset(tests):
    return " | ".join(f"test(={name})" for name in sorted(tests))


def binary(suite):
    kind, name = suite["kind"], suite["binary-name"]
    return ("--lib",) if kind == "lib" else (f"--{kind}", name)


def ended(ran):
    return "stopped for time" if ran.code is None else f"exit {ran.code}"


def tail(ran):
    """The end of what a failed command printed, from the first compiler error when there is one."""
    lines = (ran.err + ran.out).splitlines()
    first = next((i for i, line in enumerate(lines) if line.startswith("error")), None)
    shown = lines[-SHOWN_LINES:] if first is None else lines[first : first + SHOWN_LINES]
    return "\n".join(f"    {line}" for line in shown)


def not_passed(ran, tests):
    """The `tests` that nextest says did not pass, the first to fail first."""
    lines = (ran.err + ran.out).splitlines()
    return list(dict.fromkeys(m.group(1) for line in lines if (m := NOT_PASSED.match(line)) and m.group(1) in tests))


# ---- the run ----


def baseline(bench, rules):
    """Find every named test and run them all with nothing undone: {package: {test: binaries}}.

    Raises Problem when one does not exist, is ignored, or fails: no rule could then be judged.
    """
    named: dict[str, set] = {}
    for rule in rules:
        named.setdefault(rule.package, set()).update(rule.tests)
    found = {}
    for package, tests in sorted(named.items()):
        found[package] = bench.find(package, tests)
        missing = sorted(tests - set(found[package]))
        if missing:
            lines = "\n".join(f"  {rule.id}: {test}" for rule in rules for test in rule.tests if test in missing)
            raise Problem(f"no test of {package} that runs has this name:\n{lines}")
        ran = bench.run(package, tests, set().union(*found[package].values()))
        if ran.code != 0:
            failing = not_passed(ran, tests)
            said = f"already fail: {', '.join(failing)}" if failing else ended(ran)
            raise Problem(f"with nothing undone, the tests of {package} {said}\n{tail(ran)}")
        print(f"baseline   {package}: {len(tests)} named tests pass", flush=True)
    return found


def judge(rule, ran):
    """(outcome, what to say) for the run of a rule's tests with the rule undone."""
    if ran.code == 0:
        return "SURVIVED", ""
    if ran.code == BUILD_FAILED:
        return "BROKEN", tail(ran)
    failing = not_passed(ran, rule.tests)
    if ran.code != TESTS_FAILED or not failing:
        return "ERROR", f"    {ended(ran)}\n{tail(ran)}"
    if rule.fails and rule.fails not in ran.out + ran.err:
        return "ELSEWHERE", f"    {failing[0]} failed without printing: {rule.fails}"
    return "caught", failing[0]


def undo(bench, rule, binaries):
    """Undo `rule` in the copy, run its tests, and put the file back."""
    path = bench.tree / rule.file
    before = path.read_bytes()
    text = before.decode("utf-8")
    line = text[: text.index(rule.find)].count("\n") + 1
    path.write_bytes(text.replace(rule.find, rule.replace).encode("utf-8"))
    try:
        started = time.monotonic()
        # One failure answers the question, and a rule undone can leave the other tests waiting
        # for something that never comes.
        ran = bench.run(rule.package, rule.tests, binaries, "--max-fail", "1:immediate")
        outcome, said = judge(rule, ran)
    finally:
        path.write_bytes(before)
    seconds = time.monotonic() - started
    if outcome == "caught":
        print(f"caught     {rule.id} ({seconds:.0f}s) by {said}", flush=True)
    else:
        pinned = f" [{', '.join(rule.contract)}]" if rule.contract else ""
        print(f"{outcome:<11}{rule.id} ({seconds:.0f}s) {rule.file}:{line}{pinned} {rule.what}", flush=True)
        if said:
            print(said, flush=True)
    return outcome


def run(root, rules, target, timeout):
    """Judge `rules` in a copy of `root`; the exit code."""
    with copied(root) as base:
        bench = Bench(base, target, timeout)
        found = baseline(bench, rules)
        outcomes = [
            undo(bench, rule, set().union(*(found[rule.package][test] for test in rule.tests))) for rule in rules
        ]
    caught = outcomes.count("caught")
    print(f"rules: {caught} of {len(rules)} caught", flush=True)
    if caught == len(rules):
        return 0
    return 1 if {"SURVIVED", "ELSEWHERE"} & set(outcomes) else 2


def interrupted(_signal, _frame):
    raise KeyboardInterrupt


def main(argv=None):
    parser = argparse.ArgumentParser(
        description=__doc__.split("\n")[0],
        epilog=__doc__.split("\n", 2)[2],
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("--check", action="store_true", help="only check that every rule still applies; builds nothing")
    parser.add_argument("--rule", action="append", default=[], metavar="ID", help="undo only this rule (repeatable)")
    parser.add_argument("--shard", type=shard_argument, metavar="I/N", help="undo only the I-th of N equal parts")
    parser.add_argument(
        "--target-dir",
        type=Path,
        metavar="DIR",
        help="build here and keep it, instead of in the temporary directory; nothing else may build here after",
    )
    parser.add_argument(
        "--timeout", type=float, default=40, metavar="MINUTES", help="stop a cargo command after this long (40)"
    )
    parser.add_argument("--root", type=Path, default=ROOT, help=argparse.SUPPRESS)
    args = parser.parse_args(argv)
    root = args.root.resolve()
    if args.target_dir and args.target_dir.resolve() == root / "target":
        parser.error(
            "--target-dir is this checkout's own target: the next cargo run here would use a crate with a rule undone"
        )
    signal.signal(signal.SIGTERM, interrupted)
    try:
        rules = select(load(root / RULES), args.rule, args.shard)
        problems = stale(root, rules)
        if problems:
            raise Problem("these rules no longer fit the code; fix tools/rules.toml:\n  " + "\n  ".join(problems))
        if args.check:
            print(f"rules: {len(rules)} apply (each `find` once in its file, each named test in its crate)")
            return 0
        return run(root, rules, args.target_dir and args.target_dir.resolve(), args.timeout * 60)
    except Problem as problem:
        print(f"check_rules: {problem}", file=sys.stderr)
        return 2
    except KeyboardInterrupt:
        print("check_rules: interrupted", file=sys.stderr)
        return 130


if __name__ == "__main__":
    sys.exit(main())

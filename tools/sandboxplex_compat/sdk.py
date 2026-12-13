"""Probe both published Python wheels with isolated branchyard-server and by processes."""

from __future__ import annotations

import contextlib
import importlib.metadata
import json
import os
import re
import selectors
import shutil
import signal
import sqlite3
import subprocess
import sys
from pathlib import Path
from tempfile import TemporaryDirectory

VERSIONS = ("0.8.0", "0.9.0")
SERVICE = "compat-scheduler"


def _require(condition: bool, message: str) -> None:
    if not condition:
        raise RuntimeError(message)


def _env(home: Path) -> dict[str, str]:
    # Like qualify_aiplex.hermetic_env, start without any operator or model credentials.
    git = home / "bin/git"
    if not git.exists():
        git.parent.mkdir(exist_ok=True)
        executable = shutil.which("git", path=os.defpath)
        if not executable:
            raise RuntimeError("git required on system PATH")
        git.symlink_to(executable)
    return {
        "PATH": str(git.parent),
        "HOME": str(home),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "BRANCHYARD_USER_CONFIG": str(home / "user.toml"),
        "NO_COLOR": "1",
        "GIT_CONFIG_GLOBAL": os.devnull,
        "GIT_CONFIG_NOSYSTEM": "1",
        "NO_PROXY": "127.0.0.1,localhost",
        "no_proxy": "127.0.0.1,localhost",
    }


@contextlib.contextmanager
def _server(binary: Path, home: Path, repo: Path, *, crash: bool = False):
    """Use a persistent registry, the CLI's generated token and an OS-assigned loopback port."""
    command: list[str | Path] = [
        binary,
        "--listen",
        "127.0.0.1:0",
        "--repo",
        f"app={repo}",
        "--data-dir",
        home / "data",
        "--quiet",
        "--no-inventory",
    ]
    with subprocess.Popen(
        command,
        cwd=repo,
        env=_env(home),
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
    ) as proc:
        try:
            if proc.stdout is None:
                raise RuntimeError("Missing server startup stream")
            with selectors.DefaultSelector() as ready:
                ready.register(proc.stdout, selectors.EVENT_READ)
                _require(bool(ready.select(20)), f"{binary} startup timed out")
                line = os.read(proc.stdout.fileno(), 1024).split(b"\n", 1)[0].decode()
            match = re.fullmatch(r"listening on (http://127\.0\.0\.1:[0-9]+)", line)
            if match is None:
                raise RuntimeError(f"{binary} did not announce its loopback endpoint")
            yield match.group(1)
            _require(proc.poll() is None, "Branchyard server exited before shutdown")
        finally:
            if proc.poll() is None:
                if crash:
                    proc.kill()
                else:
                    proc.terminate()
                try:
                    proc.wait(timeout=12)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
                    raise
        _require(proc.returncode == (-signal.SIGKILL if crash else 0), f"{binary} exit {proc.returncode}")


def _client(cache: Path, home: Path, repo: Path, sdk: str, server: str, url: str, operation: str, **kwargs) -> dict:
    # A new interpreter prevents imports from one wheel masking failures in another.
    result = subprocess.run(
        [sys.executable, "-IBS", Path(__file__).resolve(), cache.resolve(), sdk, server, url, operation],
        check=False,
        input=json.dumps(kwargs),
        cwd=repo,
        env=_env(home),
        capture_output=True,
        text=True,
        timeout=45,
    )
    if result.returncode:
        # The worker sends only contract messages, never the token or an HTTP body.
        raise RuntimeError(f"wheel {sdk} with {server} ({operation}): {result.stdout.strip() or 'worker failed'}")
    return json.loads(result.stdout)


def _worker(cache: Path, sdk: str, server: str, url: str, operation: str) -> dict:
    directory = cache / sdk / "sdk"
    sys.path.insert(0, str(directory))
    import branchyard_client as bc

    _require(
        Path(bc.__file__).resolve().parent == directory and importlib.metadata.version("branchyard") == sdk,
        "unexpected wheel import",
    )
    data = json.load(sys.stdin)
    with bc.Client(url, token_file=str(Path.home() / "data/token"), timeout=10) as client:
        _require(client.well_known().version == server, "unexpected server version")
        if operation == "lease":
            name, lease = data["name"], data["lease"]
            rc, doc = bc.Local(by=str(cache / server / "by"), timeout=15).run("explain", name)
            _require(
                rc == 0 and doc["branch"] == name and len(doc["launches"]) == 1,
                "expected exactly one recorded launch",
            )
            launch = doc["launches"][0]
            _require(launch["lease"] == lease, "CLI lost or changed the SandboxPlex lease")
            app = client.repo("app")
            events = app.events(name)
            starts = [
                entry["activity"]["sandbox"]
                for entry in events.events
                if entry["activity"].get("sandbox", {}).get("event") == "started"
            ]
            reason = f"SandboxPlex lease={lease['id']} generation={lease['generation']}"
            _require(
                len(starts) == 1
                and starts[0]["origin"]["reason"] == reason
                and starts[0]["sandbox"] == launch["sandbox"]
                and starts[0]["provider"] == launch["provider"],
                "server events disagree with lease, runtime or provider",
            )
            _require(
                app.branch(name).state == doc["state"] and not app.events(name, events.cursor).events,
                "SDK branch state or event cursor disagrees on replay",
            )
            return {"sdk": sdk, "server_and_cli": server, "events": len(events.events)}
        if operation in ("create", "renew"):
            value = client.register_service(
                "scheduler", id=SERVICE, ttl_seconds=300, capabilities={"storage_mib": data["amount"]}
            )
            _require(value.id == SERVICE, "registration changed service identity")
        elif operation == "remove":
            _require(client.deregister_service(SERVICE).id == SERVICE, "removed wrong record")
        records = [s for s in client.services("scheduler") if s.id == SERVICE]
        live = [s for s in client.well_known().services if s["id"] == SERVICE]
        _require(
            len(records) == 1 and len(live) == (0 if operation == "remove" else 1),
            "service registry lost, duplicated or revived a record",
        )
        if live:
            _require(
                live[0]["capabilities"] == records[0].capabilities,
                "public and private registry projections disagree",
            )
        return records[0].raw


def run(cache: Path, root: Path) -> dict:
    """Exercise registry durability across server upgrades. This lease is a fleet registration only."""
    root.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=root.resolve()) as tmp:
        home = Path(tmp)
        repo = home / "repo"
        repo.mkdir()
        for command in (
            ["git", "init", "-q", "-b", "main"],
            [
                "git",
                "-c",
                "user.name=CI",
                "-c",
                "user.email=ci@example.test",
                "commit",
                "-qm",
                "empty",
                "--allow-empty",
            ],
        ):
            subprocess.run(command, cwd=repo, env=_env(home), timeout=15, check=True)
        previous = None
        steps = []
        for server, operation, amount in [
            ("0.8.0", "create", 128),
            ("0.9.0", "renew", 256),
            ("0.8.0", "remove", 256),
        ]:
            crash = operation == "renew"
            with _server(cache.resolve() / server / "branchyard-server", home, repo, crash=crash) as url:
                if previous:
                    before = _client(cache, home, repo, server, server, url, "read")
                    _require(before == previous, f"registry drift on restart into {server}")
                updated = _client(cache, home, repo, server, server, url, operation, amount=amount)
                _require(
                    updated["capabilities"] == {"storage_mib": amount},
                    "registry changed scheduler-advertised capabilities",
                )
                if operation != "remove":
                    other = next(v for v in VERSIONS if v != server)
                    observed = _client(cache, home, repo, other, server, url, "read")
                    _require(updated == observed, "older and newer wheels disagree on the registered service")
                previous = updated
                steps.append({"server": server, "action": operation, "stop": "SIGKILL" if crash else "SIGTERM"})
        return {
            "registry_steps": steps,
            "wheels": list(VERSIONS),
            "role": "fleet service, no compute allocation",
        }


def _record(repo: Path, name: str) -> dict:
    path = (repo / ".branchyard/state.db").resolve()
    with contextlib.closing(sqlite3.connect(path.as_uri() + "?mode=ro", uri=True)) as db:
        row = db.execute("SELECT record FROM branches WHERE name=?", (name,)).fetchone()
        _require(bool(row and row[0]), "no branch record")
        return json.loads(row[0])


def check_lease(cache: Path, repo: Path, name: str, lease: dict) -> dict:
    """Compare published CLI and HTTP SDK projections to the original AIPlex identity."""
    repo = repo.resolve()
    before = _record(repo, name)
    expected = {key: lease[key] for key in ("id", "generation")}
    _require(
        bool(re.fullmatch("sbx-[0-9a-f]{64}", expected["id"])) and expected["generation"] > 0,
        "invalid expected SandboxPlex grant",
    )
    results = []
    with TemporaryDirectory() as tmp:
        home = Path(tmp)
        for version in VERSIONS:
            with _server(cache.resolve() / version / "branchyard-server", home, repo) as url:
                for sdk in VERSIONS:
                    results.append(_client(cache, home, repo, sdk, version, url, "lease", name=name, lease=expected))
            _require(before == _record(repo, name), f"readback by {version} rewrote the branch")
    _require(len({row["events"] for row in results}) == 1, "event history changed across versions")
    return {"branch": name, "readers": results, "managed_sandbox": before.get("managed_sandbox")}


def writer_probe(cache: Path, root: Path, url: str, token: str) -> dict:
    """Crash a journaled write, recover and check a rollback writer in a throwaway yard."""
    from scheduler import Yard

    cache = cache.resolve()
    root.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=root.resolve()) as temp:
        yard = Yard(Path(temp), cache, url, token)
        name = "managed"
        lease = yard.task("0.9.0", name, 128)
        binary = cache / "0.9.0/by"

        def launch_history():
            return json.loads(yard._run([binary, "explain", name, "--json"]))["launches"]

        def state():
            record = _record(yard.repo, name)
            return record["checkpoint"], record.get("managed_sandbox") is True

        # Use the shipped crash point between the intent and reset. Disable core
        # dumps in the child so no credentials can be left in the test directory.
        _require(state() == (1, True), "expected a managed branch at its first checkpoint")
        crash = subprocess.run(
            [
                sys.executable,
                "-ISc",
                (
                    "import os,resource,sys; resource.setrlimit(resource.RLIMIT_CORE,(0,0)); "
                    "os.execv(sys.argv[1],sys.argv[1:])"
                ),
                binary,
                "rewind",
                name,
                "--to",
                "0",
                "--yes",
            ],
            check=False,
            env=dict(yard.env, BRANCHYARD_FAULT="rewind-after-intent"),
            cwd=yard.repo,
            capture_output=True,
            timeout=30,
        )
        _require(crash.returncode == -signal.SIGABRT and state() == (1, True), "missed Branchyard crash point")
        launches = launch_history()  # first opener replays the durable rewind
        _require(
            state() == (0, True)
            and [row["lease"] for row in launches] == [lease]
            and launch_history() == launches
            and yard.created() == 1,
            "replay lost managed state, launch identity or repeated work",
        )

        # This PATH contains the two simulated providers only. Never send an
        # unconfigured follow-up to a repository outside this disposable test.
        settings_off = {k: v for k, v in yard.env.items() if not k.startswith("BRANCHYARD_SANDBOXPLEX_")}

        def unconfigured_turn():
            before = yard.created()
            turn = subprocess.run(
                [binary, "send", name, "--yes", "--", "WRITE result.txt=ok"],
                check=False,
                cwd=yard.repo,
                env=settings_off,
                capture_output=True,
                timeout=90,
            )
            if yard.created() == before:
                _require(
                    turn.returncode > 0 and b"requires SandboxPlex operator settings" in turn.stdout + turn.stderr,
                    "unexpected reason for refusal without settings",
                )
                return False
            _require(yard.created() == before + 1, "multiple launches for one turn")
            return True

        _require(not unconfigured_turn(), "0.9 failed to require settings before rollback")
        # Both releases report schema 3. Check the JSON record as well.
        yard._run([cache / "0.8.0/by", "rewind", name, "--to", "1", "--yes", "--json"])
        checkpoint, managed = state()
        _require(checkpoint == 1 and yard.created() == 1, "unexpected effect from old writer")
        gaps = []
        if not managed:
            gaps.append("Branchyard 0.8 rewrote a 0.9 managed branch without its managed_sandbox marker.")
        created = unconfigured_turn()
        if created:
            history = launch_history()
            _require(
                len(history) == 2 and history[0]["lease"] == lease and history[1]["lease"] is None,
                "unconfigured simulated launch has an unexpected receipt",
            )
            gaps.append("After the old write, Branchyard 0.9 created a simulated container without a lease.")
        return {
            "unsafe": [" ".join(gaps)] if gaps else [],
            "interruption": "rewind-after-intent",
            "replayed_checkpoint": 0,
            "legacy_write_checkpoint": checkpoint,
            "managed_after_legacy_write": managed,
            "unconfigured_creates": int(created),
            "lease": lease,
        }


if __name__ == "__main__":
    try:
        print(json.dumps(_worker(Path(sys.argv[1]), *sys.argv[2:])))
    except RuntimeError as exc:
        print(str(exc) if type(exc) is RuntimeError else type(exc).__name__)
        sys.exit(1)
    except (ValueError, OSError, KeyError, TypeError, IndexError, ImportError) as exc:
        print(type(exc).__name__)
        sys.exit(1)

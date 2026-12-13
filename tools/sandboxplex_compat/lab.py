"""Disposable, loopback-only AIPlex issuer, mixed API replicas and SQLite fault injection."""

from __future__ import annotations

import contextlib
import http.client
import json
import os
import re
import secrets
import signal
import sqlite3
import subprocess
import sys
import time
from pathlib import Path

# Both the release replay and source qualification use the same CLI parser and
# parent/child assertions. Direct execution adds this directory, not its parent.
sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from qualify_aiplex import parse_dev_env
from qualify_sandboxplex import check_pair as check_pair

OLD, NEW = "1.1.0", "1.2.0"
LEGACY, CURRENT = "0.8.0", "0.9.0"

ERRORS = {
    400: "SANDBOX_INVALID",
    403: "SANDBOX_DENIED",
    404: "SANDBOX_NOT_FOUND",
    409: "SANDBOX_CONFLICT",
    429: "SANDBOX_EXHAUSTED",
    503: "SANDBOX_UNAVAILABLE",
}


def require(ok, message):
    if not ok:
        raise AssertionError(message)


def until(process, ready, subject):
    deadline = time.monotonic() + 25
    while process.poll() is None and time.monotonic() < deadline:
        if ready():
            return
        try:
            process.wait(0.025)
        except subprocess.TimeoutExpired:
            continue
    raise RuntimeError(f"{subject} did not become ready (exit {process.poll()})")


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(8)
        except subprocess.TimeoutExpired as exc:
            os.killpg(process.pid, signal.SIGKILL)
            process.wait()
            raise RuntimeError("Local process did not drain") from exc


class Lab:
    """Keep the test issuer constant when switching control-plane processes."""

    def __init__(self, root: Path, cache: Path):
        self.root, self.cache = root, cache
        self.env = {
            "HOME": str(root),
            "PATH": os.defpath,
            "TMPDIR": str(root),
            "NO_COLOR": "1",
            "XDG_CONFIG_HOME": str(root / ".config"),
            "NO_PROXY": "127.0.0.1,localhost",
        }
        self.events: list[dict] = []

    def __enter__(self):
        # Only the isolated identity server and its role bindings are shared.
        # The seeded in-memory API never receives a qualification request.
        binary = self.cache / NEW / "aiplex"
        self.dev = subprocess.Popen(
            [binary, "dev", "--port", "0", "--no-console"],
            env=self.env,
            cwd=self.root,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
        try:
            state = self.root / ".aiplex/dev.json"
            until(
                self.dev,
                lambda: state.exists() and state.read_bytes().rstrip().endswith(b"}"),
                "ephemeral AIPlex dev issuer",
            )
            data = json.loads(state.read_bytes())
            self.issuer = data["issuer_url"]
            require(
                data["pid"] == self.dev.pid and re.fullmatch(r"http://127\.0\.0\.1:\d+", self.issuer),
                "Expected a private local issuer",
            )
            (self.bindings,) = self.root.glob("aiplex-dev-*/role-bindings.json")
            dev = subprocess.check_output(
                [binary, "dev", "env"],
                env=self.env,
                cwd=self.root,
                text=True,
                timeout=10,
                stderr=subprocess.DEVNULL,
            )
            self.token = parse_dev_env(dev)["AIPLEX_TOKEN"]
            require(bool(self.token), "Missing developer identity")
            return self
        except BaseException:
            stop(self.dev)
            raise

    def __exit__(self, *exc):
        stop(self.dev)

    def replica(self, version, db, port=None):
        return Api(self, version, db, port)


class Api:
    def __init__(self, lab, version, db, port):
        self.lab, self.version, self.db, self.port = lab, version, db, port
        self.token = lab.token
        self.proc = None

    def __enter__(self):
        origin = self.lab.issuer
        for _ in range(8):
            # Bind in the API itself, retry EADDRINUSE, never probe and release a free port.
            port = self.port or (20000 + secrets.randbelow(42000))
            self.url = f"http://127.0.0.1:{port}"
            home = self.lab.root / f"api-{port}"
            home.mkdir(exist_ok=True)
            env = dict(
                self.lab.env,
                HOME=str(home),
                HOST="127.0.0.1",
                PORT=str(port),
                AIPLEX_DEV_MODE="true",
                AIPLEX_TENANT_ID="development",
                AIPLEX_PUBLIC_URL=self.url,
                AIPLEX_EXIT_WITH_PARENT=str(os.getpid()),
                AIPLEX_STORAGE_BACKEND="sqlite",
                AIPLEX_SQLITE_PATH=str(self.db),
                JWT_ISSUER=origin,
                JWT_AUDIENCE="aiplex-local",
                JWT_JWKS_URL=origin + "/.well-known/jwks.json",
                IDENTITY_WORKFORCE="true",
                WORKFORCE_POOL_ID="aiplex-local",
                AIPLEX_ROLE_BINDINGS_FILE=str(self.lab.bindings),
            )
            log = home / "startup.log"
            binary = self.lab.cache / self.version / "aiplex"
            with log.open("wb") as out:
                self.proc = subprocess.Popen(
                    [binary, "serve"], cwd=home, env=env, stdout=out, stderr=out, start_new_session=True
                )
            try:
                until(self.proc, lambda log=log: b"aiplex-api starting" in log.read_bytes(), self.version)
                self.port = port
                self.lab.events.append({"api": self.version, "action": "start", "database": self.db.name})
                return self
            except BaseException as exc:
                stop(self.proc)
                if isinstance(exc, RuntimeError) and not self.port and b"address already in use" in log.read_bytes():
                    continue
                raise
        raise RuntimeError("Could not bind a local AIPlex replica")

    def __exit__(self, *exc):
        stop(self.proc)

    def interrupt(self):
        self.proc.kill()
        self.proc.wait(5)
        require(self.proc.returncode == -signal.SIGKILL, "API interruption failed")
        self.lab.events.append({"api": self.version, "action": "SIGKILL"})

    def call(self, path, body=None, *, rev=None, status=200):
        method = "PUT" if rev is not None else "POST" if body is not None else "GET"
        headers = {"Authorization": "Bearer " + self.token, "Content-Type": "application/json"}
        if rev is not None:
            headers["If-Match"] = str(rev)
        conn = http.client.HTTPConnection("127.0.0.1", self.port, timeout=12)
        try:
            conn.request(method, "/api/v1/sandboxes/" + path, None if body is None else json.dumps(body), headers)
            result = conn.getresponse()
            obj = json.loads(result.read())
        finally:
            conn.close()
        code = obj.get("code")
        event = {"api": self.version, "action": method + " " + path.split("/")[0], "status": result.status}
        if code:
            event["code"] = code
        if path == "policy" and result.status == 200:
            event["max_storage_mib"] = obj.get("max_storage_mib")
        if "revision" in obj:
            event["revision"] = obj["revision"]
        if "leases" in obj:
            event["holds"] = len(obj["leases"])
        if "state" in obj:
            event.update({k: obj[k] for k in ("state", "storage_mib", "generation", "parent_generation") if k in obj})
        self.lab.events.append(event)
        allowed = status if isinstance(status, tuple) else (status,)
        want = "REVISION_CONFLICT" if result.status == 409 and rev is not None else ERRORS.get(result.status)
        require(
            result.status in allowed and code == want,
            f"{self.version} {method} {path}: expected {status}, got {result.status} {code}",
        )
        return obj

    def cli(self, writer, *args, body=None, reject=None):
        env = dict(self.lab.env, AIPLEX_URL=self.url, AIPLEX_TOKEN=self.token)
        p = subprocess.run(
            [self.lab.cache / writer / "aiplex", "sandboxes", *args, "-o", "json"],
            env=env,
            cwd=self.lab.root,
            input=None if body is None else json.dumps(body),
            capture_output=True,
            text=True,
            timeout=15,
            check=False,
        )
        self.lab.events.append(
            {"api": self.version, "writer": writer, "action": " ".join(args[:2]), "exit": p.returncode}
        )
        if reject:
            require(
                p.returncode > 0 and reject in p.stderr + p.stdout,
                f"CLI {writer} expected {reject!r} refusal",
            )
            return None
        require(p.returncode == 0, f"CLI {writer} {args[:2]} exited {p.returncode}")
        return json.loads(p.stdout)

    def holds(self):
        return self.call("leases")["leases"]

    def get(self, lease):
        return self.call("leases/" + lease["id"])


@contextlib.contextmanager
def database(path):
    with contextlib.closing(sqlite3.connect(path.as_uri() + "?mode=rw", uri=True)) as conn, conn:
        yield conn


def snapshot(path):
    """Capture exact CAS revisions and payloads including every immutable archive."""
    with database(path) as conn:
        return {
            i: (r, doc)
            for i, r, doc in conn.execute(
                "SELECT id, revision, spec_json FROM module_resources "
                "WHERE tenant_id='development' AND kind='sandboxplex' AND deleted=0"
            )
        }


def pool(path, field, count):
    data = json.loads(snapshot(path)["capacity"][1])
    require(
        set(data) == {field, "holds"} and len(data["holds"]) == count,
        f"Expected {field} and {count} holds, found {list(data)} and {len(data.get('holds', {}))}",
    )
    return data

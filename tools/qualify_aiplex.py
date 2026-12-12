#!/usr/bin/env python3
"""Run the real `by` against a real `aiplex dev` and record what each side saw.

    python3 tools/qualify_aiplex.py --aiplex /path/to/aiplex --by /path/to/by \\
        --fake-agent /path/to/fake-acp-agent --branchyard-commit <sha> \\
        --out docs/evidence/aiplex-control-plane-2026-11-14.json

Scenario 1 (the stored token; docs/model-gateway.md, "AIPlex as the backend"): `aiplex dev` serves
AIPlex's mock providers on loopback; `aiplex connect local --client branchyard --write` writes the
Branchyard configuration; the script adds a second AIPlex backend for the model AIPlex will refuse and
a stand-in "direct provider" (a plain backend served by this script) beside them; one turn of the fake
agent runs a Python harness that calls the turn's gateway (both wires, one streamed, one refused by
AIPlex, one with forged attribution headers, one for the stand-in's model, one for a model no route
names, which the gateway sends to AIPlex, not to the stand-in); the script reads `by log --json`, the
stand-in's request count and AIPlex's usage records and checks that the two systems' records join; then
sends, one turn each, the requests that hide their model (another spelling of a listed path, a path outside
the list, the pass-through path to the stand-in's backend, a body the gateway cannot read), which the
gateway must refuse itself with nothing reaching the stand-in or AIPlex's ledger, and a model's name in
another letter case, which must go to AIPlex and not to the stand-in; and finally stops AIPlex and makes
one more call.
There is no model, no real coding agent and no cloud call. Scenario 2 (`--federated`; a token the
Branchyard server signs; same section, "A token Branchyard signs") runs a real `by serve` with no
AIPlex token anywhere, binds its tenant to an AIPlex agent through the `branchyard` preset, and
checks that AIPlex verified the server's token and recorded the calls as that agent's; it writes its
own record (docs/evidence/aiplex-signed-token-2026-11-14.json).

Both programs run with a private HOME in a scratch directory and the hermetic variables the test kit
sets. The developer token is held in a `Secret` that prints as `<redacted>`. It is given to `by` (and
so to what `by` starts) and nowhere else: `aiplex` commands use the stored context of the private HOME,
and git gets neither. Everything the script captures or prints is scrubbed, and the scratch directory
and the evidence record are scanned for the token before the record is written. Whatever happens (a
failed check, an exception, Ctrl-C) `aiplex dev stop` runs, and a process of the run that is still
alive afterwards (found by its HOME, by descent from this script and by its process group) is a failed
check, then stopped.

Exit status: 0 every check passed, 1 a check failed (the record says which), 2 the run could not be
set up (a wrong path, a busy port, a dirty or different AIPlex build; nothing is written), 130
interrupted. Standard library only. CI uses a checksum-pinned AIPlex release.
tests/test_qualify_aiplex.py covers the pure parts, with the mutations each check must catch.
"""

import argparse
import base64
import contextlib
import ctypes
import datetime
import hashlib
import http.client
import http.server
import inspect
import json
import math
import os
import platform
import re
import select
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import tomllib
import urllib.error
import urllib.request
from collections.abc import Callable, Iterable, Mapping, Sequence
from dataclasses import dataclass, field
from functools import partial
from pathlib import Path
from typing import Any, NoReturn

REDACTED = "<redacted>"
BRANCH = "qualify"
TOKEN_PROXY_BRANCH = "qualify-tp"
HARNESS_ID = "gemini-cli"
TURN_TIMEOUT = 120
STEP_TIMEOUT = 60
RECORD_WAIT = 30.0
MODEL_ABSENT = "mock-absent"
MODEL_DIRECT = "direct-claude"
MODEL_UNROUTED = "unrouted-claude"
MODEL_ROUTED = "mock-claude"
MODEL_OTHER_CASE = "MOCK-CLAUDE"
MODEL_GEMINI = "mock-gemini"
BACKEND_ANTHROPIC = "aiplex-local-anthropic"
BACKEND_SECOND = "aiplex-local-anthropic-2"
BACKEND_OPENAI = "aiplex-local-openai"
BACKEND_OPENAI_SECOND = "aiplex-local-openai-2"
BACKEND_GENAI = "aiplex-local-genai"
BACKEND_GENAI_RELAY = "aiplex-genai-relay"
BACKEND_TOKEN_PROXY_ANTHROPIC = "aiplex-token-proxy-anthropic"
BACKEND_TOKEN_PROXY_GENAI = "aiplex-token-proxy-genai"
BACKEND_DIRECT = "direct-anthropic"
QUOTA_BUDGET_ID = "qualify-cap"
REFUSED_BACKENDS = (BACKEND_ANTHROPIC, BACKEND_SECOND)
QUOTA_BACKENDS = (BACKEND_OPENAI, BACKEND_OPENAI_SECOND)
AIPLEX_BACKENDS = (BACKEND_ANTHROPIC, BACKEND_SECOND)
FORGED_ID = "forged-id"
FORGED_TAGS = "by_branch=forged"
FORBIDDEN_RESPONSE_HEADERS = ("www-authenticate", "set-cookie", "location", "link", "content-location", "via", "server")
# The response headers Branchyard's gateway relays from an AIPlex backend: `CONTROL_PLANE_RESPONSE_HEADERS` and
# `CONTROL_PLANE_RESPONSE_PREFIXES` in crates/branchyard/src/models/gateway.rs, as docs/model-gateway.md lists them.
RELAYED_RESPONSE_HEADERS = (
    "content-type",
    "content-encoding",
    "cache-control",
    "retry-after",
    "retry-after-ms",
    "x-should-retry",
    "request-id",
    "x-request-id",
)
RELAYED_RESPONSE_PREFIXES = ("anthropic-ratelimit-", "x-ratelimit-", "x-codex-")
# Added by Branchyard's own HTTP server to every answer it writes, not relayed from AIPlex: the date, the message
# framing (length or chunking) and the connection management. None names AIPlex or points the harness anywhere.
FRAMING_RESPONSE_HEADERS = ("date", "content-length", "transfer-encoding", "connection", "keep-alive")
CALL_ID = re.compile(r"[A-Za-z0-9_-]{22}")
REQUEST_ID = re.compile(r"[A-Za-z0-9._:-]{1,128}")
JWT_LIKE = re.compile(r"eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]*")
VALIDATE_OK = re.compile(r"^ok\s+\S*branchyard\.toml\s*$", re.MULTILINE)
TOKEN_PROXY_LISTENING = re.compile(r"Listening on (http://127\.0\.0\.1:(\d+)/ap/[A-Za-z0-9._-]+)")
HERMETIC_UNSET = (
    "AGY_ADC_AUTH",
    "ANTHROPIC_VERTEX_PROJECT_ID",
    "CLAUDE_CODE_USE_VERTEX",
    "CLOUDSDK_CONFIG",
    "CLOUD_ML_REGION",
    "CLOUD_SHELL",
    "GCLOUD_PROJECT",
    "GCP_PROJECT",
    "GEMINI_CLI_USE_COMPUTE_ADC",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_LOCATION",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "VERTEX_PROJECT_ID",
    "VERTEX_REGION",
)
# Variables a harness could pick up a provider credential from; none is inherited from the machine.
CREDENTIAL_VARIABLES = ("ANTHROPIC_API_KEY", "OPENAI_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY")

SCOPE = (
    "real `by` and real `aiplex dev` on one machine over loopback, AIPlex's built-in mock providers, "
    "a stand-in direct provider served by the script, Branchyard's fake agent running a Python harness; "
    "no model, no real coding agent, no cloud call"
)
NOT_DONE = (
    'a Branchyard-signed token (`auth = "turn-token"`): that is scenario 2, a separate run of this script with '
    "`--federated` and a record of its own",
    "a real model or a real coding agent: the providers are AIPlex's mock providers and the harness is a script",
    "`traceparent`: a local turn without telemetry has no trace context, so AIPlex made its own trace ids",
    "an AIPlex that is not `aiplex dev` (cloud deployment, real Google Cloud "
    "`businessaicode.googleapis.com` subscription, a person's token, an agent's token)",
    "a Branchyard server (`by serve`): only a local yard ran here; scenario 2 runs one",
    "a request that hides its model any other way than the four probed (another spelling of a listed path, a path "
    "outside the list, the pass-through path, a body the gateway cannot read) and the one letter-case variant: "
    "white space around a name, an alias or a vendor prefix, another endpoint or method, a `model` that is not at "
    "the top level, a body with a content coding, and the OpenAI wire were not probed",
    'a plain backend that a route names with `model = "*"` beside the AIPlex ones, and a second plain backend',
    "a run on another operating system",
    "the Branchyard commit: `by --version` prints none, so the one given on the command line is stated, not verified",
)
# A second variable of `by`'s own environment that holds the stored token (scenario 1), under a name nothing
# knows: the gateway has to hide the credential by its value, not only by the name the configuration gives.
# The harness leaves `QUALIFY_*` variables out of its search, so the name must not start with that.
TOKEN_COPY_VARIABLE = "SAME_TOKEN_OTHER_NAME"
# What the token check cannot see, said in the record next to the check.
TOKEN_CHECK_BLIND = (
    "an encoded or otherwise transformed copy of the token (base64, percent-encoding, reversed, split)",
    "a copy held somewhere other than a variable of the harness's environment (a file, a socket, a child's memory)",
)
# What a failing check means, attached to the record only when the check fails.
FINDINGS = {
    "harness-holds-no-token": (
        "Branchyard: the harness inherits the environment of the `by` process, and a variable of it that holds "
        "an AIPlex backend's key (under the name the configuration gives, or the same value under another "
        "name) reached the harness; the contract says the harness never holds an AIPlex credential"
    ),
    "harness-response-headers": (
        "Branchyard: the gateway relays response headers of AIPlex's answer that name AIPlex or redirect the "
        "harness; only an allow-list of headers should reach the harness"
    ),
    "record-tags-d": (
        "AIPlex: the ledger record of a call AIPlex refused after admission (MODEL_NOT_FOUND) has "
        "`tags: null`, though it has `client_request_id`; the caller's tags belong on refusal records too"
    ),
}

# (label, api, model, flags, kind): what the harness calls, in order. The kind is the script's own
# decision of what must happen to the call: `allowed`, `refused` and `unrouted` go to AIPlex (the second is
# refused by AIPlex itself because the route names a model AIPlex does not serve; the third is refused by AIPlex
# because no route names the model, and the gateway sends such a call to the AIPlex backends of its API, never
# to the plain one), `direct` goes to the stand-in plain backend, which a route names for that model.
CALLS: tuple[tuple[str, str, str, tuple[str, ...], str], ...] = (
    ("a", "anthropic", "mock-claude", (), "allowed"),
    ("b", "openai", "mock-gpt", (), "allowed"),
    ("c", "anthropic", "mock-claude", ("stream",), "allowed"),
    ("d", "anthropic", MODEL_ABSENT, (), "refused"),
    ("e", "openai", "mock-gpt", ("forge",), "allowed"),
    ("f", "anthropic", MODEL_DIRECT, (), "direct"),
    ("g", "anthropic", MODEL_UNROUTED, (), "unrouted"),
)
GENAI_CALLS: tuple[tuple[str, str, str, tuple[str, ...], str], ...] = (
    ("g1", "genai", MODEL_GEMINI, (), "allowed"),
    ("g2", "genai", MODEL_GEMINI, ("stream",), "allowed"),
)
TOKEN_PROXY_CALLS: tuple[tuple[str, str, str, tuple[str, ...], str], ...] = (
    ("tp1", "anthropic", "mock-claude", (), "allowed"),
    ("tp2", "genai", MODEL_GEMINI, (), "allowed"),
)
QUOTA_CALLS: tuple[tuple[str, str, str, tuple[str, ...], str], ...] = (
    ("q1", "openai", "mock-gpt", (), "allowed"),
    ("q2", "openai", "mock-gpt", (), "quota_refused"),
)
AIPLEX_KINDS = ("allowed", "refused", "unrouted", "quota_refused")
REFUSED_KINDS = ("refused", "unrouted")
KIND = {label: kind for label, _api, _model, _flags, kind in (*CALLS, *GENAI_CALLS, *TOKEN_PROXY_CALLS, *QUOTA_CALLS)}
OPERATION = {"anthropic": "messages", "openai": "chat-completions", "genai": "generateContent"}


def _messages_body(model: str) -> bytes:
    return json.dumps({"model": model, "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}).encode()


# The requests that hide their model, each sent alone (its own turn) through the turn's gateway, which must refuse
# it itself: the status it must answer is the gateway's own (403 for a path outside the list, 404 for the
# pass-through path, 400 for a body it cannot read). Each names the plain-routed model where a body can be read, so
# a gateway that still offers it to the plain backend sends it to the stand-in.
HIDDEN_PROBES: tuple[dict[str, Any], ...] = (
    {
        "id": "other-spelling",
        "what": "a listed path in another spelling (a trailing slash) with a readable body for the plain-routed model",
        "path": "/v1/messages/",
        "content_type": "application/json",
        "body": _messages_body(MODEL_DIRECT),
        "status": 403,
    },
    {
        "id": "other-endpoint",
        "what": "a path outside the list (the batches endpoint) with a readable body whose top-level model is the "
        "plain-routed one",
        "path": "/v1/messages/batches",
        "content_type": "application/json",
        "body": _messages_body(MODEL_DIRECT),
        "status": 403,
    },
    {
        "id": "pass-through",
        "what": "the pass-through path to the stand-in's backend name, at the gateway's root "
        "($BRANCHYARD_MODEL_GATEWAY/backends/NAME/..., not under the Anthropic API prefix)",
        "path": f"/backends/{BACKEND_DIRECT}/v1/messages",
        "base": "gateway-root",
        "content_type": "application/json",
        "body": _messages_body(MODEL_DIRECT),
        "status": 404,
    },
    {
        "id": "unreadable-body",
        "what": "a body the gateway cannot read on a listed path (one byte that is not UTF-8, text/plain)",
        "path": "/v1/messages",
        "content_type": "text/plain",
        "body": b"\xff",
        "status": 400,
    },
)
# The one probe that must go to AIPlex: the AIPlex-routed model's name in another letter case.
CASE_PROBE: dict[str, Any] = {
    "id": "other-letter-case",
    "what": f"the AIPlex-routed model `{MODEL_ROUTED}` written `{MODEL_OTHER_CASE}`",
    "path": "/v1/messages",
    "content_type": "application/json",
    "body": _messages_body(MODEL_OTHER_CASE),
}
PROBES = (*HIDDEN_PROBES, CASE_PROBE)
# What the harness is given: the probes as data (the bodies in hex), the one source of what it sends.
PROBE_SPECS = json.dumps(
    [
        {
            "id": p["id"],
            "path": p["path"],
            "base": p.get("base", "api"),
            "content_type": p["content_type"],
            "body_hex": p["body"].hex(),
        }
        for p in PROBES
    ]
)


def window_hits(value: str, digests: Iterable[tuple[str, str]]) -> bool:
    """Whether `value` holds, as a substring, text whose SHA-256 is one of `digests` ((length, hex) pairs)."""
    for length, digest in digests:
        size = int(length)
        for start in range(len(value) - size + 1):
            if hashlib.sha256(value[start : start + size].encode()).hexdigest() == digest:
                return True
    return False


# The harness the fake agent runs. It takes a results file and specs `label:api,model[,stream][,forge]`,
# calls the turn's gateway with the credentials the gateway gave it, and writes one JSON document. It
# is given digests of the token (never the token): QUALIFY_TOKEN_DIGESTS is `length:sha256` pairs for the
# whole token and for its signature segment, searched for in every variable of its own environment.
HARNESS = (
    "PROBE_SPECS = "
    + repr(PROBE_SPECS)
    + r"""
from collections.abc import Iterable
import base64, hashlib, json, os, re, sys, urllib.error, urllib.request

opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
digests = [tuple(p.split(":", 1)) for p in os.environ.get("QUALIFY_TOKEN_DIGESTS", "").split(",") if ":" in p]
port = os.environ.get("QUALIFY_AIPLEX_PORT", "")
proxy_port = os.environ.get("QUALIFY_PROXY_PORT", "")
hosts = r"(127\.0\.0\.1|localhost|\[::1\]|0\.0\.0\.0)"
names_aiplex = re.compile(hosts + ":" + re.escape(port) + r"(?!\d)") if port else None
names_proxy = re.compile(hosts + ":" + re.escape(proxy_port) + r"(?!\d)") if proxy_port else None
"""
    + inspect.getsource(window_hits)
    + r"""

PROBES = {p["id"]: p for p in json.loads(PROBE_SPECS)}

mine = {k: v for k, v in os.environ.items() if not k.startswith("QUALIFY_")}


def jwt_variables():
    # names of the variables that hold a JWT-shaped value, and whether its claims carry by_purpose (the
    # server's signed token does, the gateway's own turn token does not); values are never reported
    found = []
    for name, value in sorted(mine.items()):
        for match in re.finditer(r"eyJ[A-Za-z0-9_-]{8,}\.(eyJ[A-Za-z0-9_-]{4,})\.[A-Za-z0-9_-]*", value):
            segment = match.group(1) + "=" * (-len(match.group(1)) % 4)
            try:
                claims = json.loads(base64.urlsafe_b64decode(segment))
                found.append({"name": name, "by_purpose": isinstance(claims, dict) and "by_purpose" in claims})
            except ValueError:
                found.append({"name": name, "by_purpose": None})
    return found


env = {
    "helpers_received": {"token_digests": len(digests), "aiplex_port": bool(port)},
    "aiplex_token_variable_set": "AIPLEX_TOKEN" in os.environ,
    "variables_holding_the_token": sorted(k for k, v in mine.items() if window_hits(v, digests)),
    "jwt_variables": jwt_variables(),
    "variables_naming_aiplex": sorted(k for k, v in mine.items() if names_aiplex and names_aiplex.search(v)),
    "variables_naming_token_proxy": sorted(k for k, v in mine.items() if names_proxy and names_proxy.search(v)),
    "anthropic_base_url": os.environ.get("ANTHROPIC_BASE_URL"),
    "openai_base_url": os.environ.get("OPENAI_BASE_URL"),
    "google_gemini_base_url": os.environ.get("GOOGLE_GEMINI_BASE_URL"),
    "otel_exporter_otlp_endpoint": os.environ.get("OTEL_EXPORTER_OTLP_ENDPOINT"),
}


def fetch(request, result):
    try:
        with opener.open(request, timeout=60) as response:
            return response.read(), response.status, response.headers
    except urllib.error.HTTPError as error:
        return error.read(), error.code, error.headers
    except OSError as error:
        result["transport_error"] = type(error).__name__
        return b"", None, {}


def probe(probe_id):
    # one request the gateway must refuse (or, for the letter-case probe, route): what is sent and what came back
    spec = PROBES[probe_id]
    path = spec["path"]
    data = bytes.fromhex(spec["body_hex"])
    headers = {
        "x-api-key": os.environ["ANTHROPIC_API_KEY"],
        "anthropic-version": "2023-06-01",
        "content-type": spec["content_type"],
    }
    base = spec["base"]
    result = {"id": probe_id, "method": "POST", "path": path, "base": base, "content_type": spec["content_type"]}
    result["body_bytes"] = len(data)
    if base == "gateway-root":
        root = os.environ.get("BRANCHYARD_MODEL_GATEWAY")
        if not root:
            # no root to send to: nothing is sent, and the probe is never a pass
            result.update(status=None, transport_error="BRANCHYARD_MODEL_GATEWAY is not set in the harness")
            return result
    else:
        root = os.environ["ANTHROPIC_BASE_URL"]
    request = urllib.request.Request(root.rstrip("/") + path, data=data, headers=headers, method="POST")
    body, status, got = fetch(request, result)
    result.update(
        status=status,
        aiplex_request_id=got.get("X-Aiplex-Request-Id"),
        aiplex_error_code=got.get("X-Aiplex-Error-Code"),
        response_header_names=sorted({k.lower() for k in got.keys()}),
        body_head=body[:120].decode("utf-8", "replace"),
    )
    return result


def call(label, api, model, stream, forge):
    if api == "anthropic":
        url = os.environ["ANTHROPIC_BASE_URL"] + "/v1/messages"
        headers = {
            "x-api-key": os.environ["ANTHROPIC_API_KEY"],
            "anthropic-version": "2023-06-01",
            "content-type": "application/json",
        }
        body = {"model": model, "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]}
    elif api == "genai":
        raw_base = os.environ.get("GOOGLE_GEMINI_BASE_URL") or (
            os.environ["BRANCHYARD_MODEL_GATEWAY"].rstrip("/") + "/genai"
        )
        base = raw_base.rstrip("/")
        if base.endswith("/v1beta"):
            base = base[:-7]
        method = "streamGenerateContent?alt=sse" if stream else "generateContent"
        url = f"{base}/v1beta/models/{model}:{method}"
        key = os.environ.get("GEMINI_API_KEY") or os.environ.get("ANTHROPIC_API_KEY") or os.environ["OPENAI_API_KEY"]
        headers = {"x-goog-api-key": key, "content-type": "application/json"}
        body = {"contents": [{"role": "user", "parts": [{"text": "hi"}]}]}
    else:
        url = os.environ["OPENAI_BASE_URL"] + "/chat/completions"
        headers = {"authorization": "Bearer " + os.environ["OPENAI_API_KEY"], "content-type": "application/json"}
        body = {"model": model, "messages": [{"role": "user", "content": "hi"}]}
    if stream and api != "genai":
        body["stream"] = True
    if forge:
        headers["X-AIPlex-Tags"] = "by_branch=forged"
        headers["X-Client-Request-Id"] = "forged-id"
    request = urllib.request.Request(url, data=json.dumps(body).encode(), headers=headers, method="POST")
    sent = {k.lower(): v for k, v in request.header_items()}
    for secret_header in ("x-api-key", "authorization", "x-goog-api-key"):
        if secret_header in sent:
            sent[secret_header] = "<omitted>"
    result = {"label": label, "api": api, "model": model, "stream": stream, "forged": forge, "sent_headers": sent}
    data, status, got = fetch(request, result)
    result.update(
        status=status,
        bytes=len(data),
        aiplex_request_id=got.get("X-Aiplex-Request-Id"),
        aiplex_error_code=got.get("X-Aiplex-Error-Code"),
        retry_after=got.get("Retry-After"),
        response_header_names=sorted({k.lower() for k in got.keys()}),
        body_head=data[:200].decode("utf-8", "replace"),
        stream_complete=(b"message_stop" in data or b"[DONE]" in data or b'"finishReason"' in data) if stream else None,
    )
    return result


calls = []
probes = []
for spec in sys.argv[2:]:
    label, rest = spec.split(":", 1)
    if label == "probe":
        probes.append(probe(rest))
        print("probe", rest, probes[-1]["status"])
        continue
    api, model, *flags = rest.split(",")
    calls.append(call(label, api, model, "stream" in flags, "forge" in flags))
    print("call", label, calls[-1]["status"], calls[-1]["aiplex_error_code"])
with open(sys.argv[1], "w") as out:
    json.dump({"env": env, "calls": calls, "probes": probes}, out)
"""
)


# -- scenario 2: a token the Branchyard server signs ---------------------------------------------
AGENT = "qualify-branchyard"
BINDING = "by"
AUDIENCE = "qualify-aiplex"
TENANT = "default"
REPO = "qr"
SERVER_BACKENDS = ("aiplex-local-anthropic", "aiplex-local-openai")
WRONG_AUDIENCE_BACKEND = "aiplex-wrong-audience"
MODEL_WRONG_AUDIENCE = "mock-claude-wrong-audience"
SERVER_SCOPES = (
    "llm:model:mock-claude",
    "llm:model:mock-gpt",
    "llm:surface:local-messages:*",
    "llm:surface:local-models:*",
)
# What scenario 2's turn calls: the same calls as scenario 1 minus the stand-in's, the unrouted one (its turn has no
# plain backend, and every model it calls is routed) and the forged ones.
CALLS2: tuple[tuple[str, str, str, tuple[str, ...], str], ...] = (
    ("a", "anthropic", "mock-claude", (), "allowed"),
    ("b", "openai", "mock-gpt", (), "allowed"),
    ("c", "anthropic", "mock-claude", ("stream",), "allowed"),
    ("d", "anthropic", MODEL_ABSENT, (), "refused"),
)
SCOPE2 = (
    "real `by serve` (no TLS, no connectors, loopback) with the real `by` client, and real `aiplex dev` with an agent "
    "bound to the server by the `branchyard` preset, over loopback; AIPlex's built-in mock providers, Branchyard's "
    "fake agent running a Python harness as the server's harness command; no model, no real coding agent, no cloud call"
)
NOT_DONE2 = (
    "a Cloud KMS signer, a Branchyard worker or sandbox (the harness ran as the server's own user), TLS, and a "
    "Branchyard tenant other than the server's default",
    "a real model or a real coding agent: the providers are AIPlex's mock providers and the harness is a script",
    "`traceparent`: nothing sent one, so AIPlex made its own trace ids",
    "an AIPlex that is not `aiplex dev` (cloud deployment, real quota, an issuer on `https`)",
    "a token with an expired or too-long lifetime, another `by_purpose`, `sub` or `iss`: only the audience was changed "
    "as a negative control",
    "a run on another operating system",
    "the Branchyard commit: `by --version` prints none, so the one given on the command line is stated, not verified",
)


class SetupError(Exception):
    """The run cannot start or continue for a reason outside the checks (exit 2, nothing written)."""


class StepError(Exception):
    """A step could not do its work; the run records it as a failed check and goes on."""


class Interrupted(KeyboardInterrupt):
    """SIGTERM or SIGHUP, handled like Ctrl-C."""


class Secret:
    """A value that never prints: `str()`, `repr()` and f-strings give `<redacted>`."""

    __slots__ = ("_value",)

    def __init__(self, value: str) -> None:
        self._value = value

    def reveal(self) -> str:
        """The value, for the one place that must hand it to a process or search for it."""
        return self._value

    def __repr__(self) -> str:
        return REDACTED

    __str__ = __repr__


def redact(text: str, secrets: Iterable[Secret] = ()) -> str:
    """`text` with every secret's value, and anything shaped like a signed token, replaced."""
    for secret in secrets:
        value = secret.reveal()
        if value:
            text = text.replace(value, REDACTED)
    return JWT_LIKE.sub(REDACTED, text)


def leaks(text: str, secrets: Iterable[Secret]) -> bool:
    """Whether `text` holds a secret's value or anything shaped like a signed token."""
    return any(s.reveal() and s.reveal() in text for s in secrets) or JWT_LIKE.search(text) is not None


def token_digests(token: str) -> str:
    """`length:sha256` pairs, comma separated, for the whole token and its signature segment."""
    parts = [token]
    tail = token.rsplit(".", 1)[-1]
    if token.count(".") == 2 and len(tail) >= 20:
        parts.append(tail)
    return ",".join(f"{len(p)}:{hashlib.sha256(p.encode()).hexdigest()}" for p in parts)


def parse_dev_env(text: str) -> dict[str, str]:
    """The plain `export NAME='value'` lines of `aiplex dev env` (a line that refers to another variable is skipped)."""
    found: dict[str, str] = {}
    for line in text.splitlines():
        match = re.fullmatch(r"export ([A-Z][A-Z0-9_]*)=(?:'([^']*)'|([^\s\"'$]*))", line.strip())
        if match:
            found[match.group(1)] = match.group(2) if match.group(2) is not None else match.group(3)
    return found


def parse_events(text: str) -> list[dict[str, Any]]:
    """The events `by log --json` prints: a JSON array, or one object per line."""
    text = text.strip()
    if not text:
        return []
    try:
        data = json.loads(text)
    except json.JSONDecodeError:
        data = [json.loads(line) for line in text.splitlines() if line.strip()]
    if isinstance(data, dict):
        data = [data]
    return [e for e in data if isinstance(e, dict)]


def call_events(events: Iterable[Mapping[str, Any]]) -> list[dict[str, Any]]:
    """The `model` events that record one call (not the gateway announcement), in order."""
    found = []
    for event in events:
        model = event.get("model")
        if event.get("activity") == "model" and isinstance(model, dict) and model.get("kind") == "call":
            found.append(model)
    return found


def parse_records(text: str) -> list[dict[str, Any]]:
    """The `records` of `aiplex usage records -o json`."""
    data = json.loads(text)
    records = data.get("records") if isinstance(data, dict) else data
    return [r for r in records or [] if isinstance(r, dict)]


def provisioned_skill_set(events: Iterable[Mapping[str, Any]]) -> str | None:
    """The 12-hex `by_skill_set` digest from the latest `provisioned` event when custom/AIPlex skills were staged."""
    latest: str | None = None
    for event in events:
        if event.get("activity") == "provisioned":
            skills = event.get("skills")
            if isinstance(skills, Mapping):
                entries = skills.get("entries")
                if isinstance(entries, list) and any(
                    isinstance(e, Mapping) and (e.get("layer") or e.get("source")) in ("repository", "user", "aiplex")
                    for e in entries
                ):
                    digest = str(skills.get("set") or "")
                    if digest:
                        latest = digest[:12]
    return latest


def expected_tags(show: Mapping[str, Any]) -> dict[str, str]:
    """The tags Branchyard sends, from its own record of the branch (`by show --json`) and staged skill set."""
    tags = {"by_branch": str(show["name"]), "by_harness": str(show["harness"]), "by_turn": str(show["turns"])}
    skill_set = str(show.get("by_skill_set") or "")
    if skill_set:
        tags["by_skill_set"] = skill_set
    return tags


def parse_aiplex_version(lines: list[str]) -> tuple[str, bool]:
    """The commit and whether the build is dirty, from `aiplex version`'s lines."""
    commit = ""
    for line in lines:
        match = re.match(r"\s*commit:\s*(\S+)", line)
        if match:
            commit = match.group(1)
    return commit, "dirty" in (lines[0] if lines else "") or commit.endswith("-dirty")


def aiplex_commit_problem(lines: list[str], stated: str | None) -> str | None:
    """Why this `aiplex` build cannot be recorded (no commit, dirty, or not the one stated), or None."""
    commit, dirty = parse_aiplex_version(lines)
    if not commit:
        return "`aiplex version` prints no `commit:` line"
    if dirty:
        return f"the aiplex build is dirty ({lines[0].strip()}); build from a clean commit"
    if stated and not (commit.startswith(stated) or stated.startswith(commit)):
        return f"--aiplex-commit {stated} is not the commit `aiplex version` reports ({commit})"
    return None


def sha256_file(path: Path) -> str:
    """The SHA-256 of a file."""
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for block in iter(lambda: handle.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def sanitize(text: str, replacements: Mapping[str, str]) -> str:
    """`text` with each machine-specific path replaced by its placeholder, longest path first."""
    for path in sorted(replacements, key=len, reverse=True):
        if path:
            text = text.replace(path, replacements[path])
    return text


# -- the checks' conditions, pure so that the mutations each must catch can be tested ------------


def validate_ok(result_code: int, out: str) -> bool:
    """Whether `by config validate` accepted the file: exit 0 and its `ok <path>/branchyard.toml` line."""
    return result_code == 0 and VALIDATE_OK.search(out) is not None


def harness_token_problems(env: Mapping[str, Any]) -> list[str]:
    """Why the harness's environment cannot be called free of the token; a missing helper is a problem, never a pass."""
    problems = []
    helpers = env.get("helpers_received") or {}
    if not helpers.get("token_digests"):
        problems.append("the harness received no token digest, so it could not look for the token")
    if env.get("variables_holding_the_token"):
        problems.append(f"the token is in {', '.join(env['variables_holding_the_token'])}")
    if env.get("aiplex_token_variable_set") is not False:
        problems.append("AIPLEX_TOKEN is set in the harness's environment")
    return problems


def gateway_only_problems(env: Mapping[str, Any]) -> list[str]:
    """Why the harness cannot be said to see only the gateway; a missing helper is a problem, never a pass."""
    problems = []
    if not (env.get("helpers_received") or {}).get("aiplex_port"):
        problems.append("the harness received no AIPlex port, so it could not look for AIPlex's address")
    if env.get("variables_naming_aiplex"):
        problems.append(f"{', '.join(env['variables_naming_aiplex'])} names AIPlex")
    for key in ("anthropic_base_url", "openai_base_url"):
        if not str(env.get(key)).startswith("http://127.0.0.1:"):
            problems.append(f"{key} is not a loopback gateway URL")
    return problems


def response_header_problems(calls: Iterable[Mapping[str, Any]]) -> list[str]:
    """The response headers of an AIPlex answer that reached the harness without being on the gateway's allow-list
    (or being the server's own framing), the named ones among them, and any `X-Aiplex-*`."""
    problems = []
    for call in calls:
        if KIND.get(str(call.get("label"))) not in AIPLEX_KINDS:
            continue
        extra = [
            h
            for h in call.get("response_header_names") or []
            if h not in RELAYED_RESPONSE_HEADERS
            and h not in FRAMING_RESPONSE_HEADERS
            and not h.startswith(RELAYED_RESPONSE_PREFIXES)
        ]
        if extra:
            named = [h for h in extra if h in FORBIDDEN_RESPONSE_HEADERS or h.startswith("x-aiplex-")]
            problems.append(
                f"{call['label']}: {', '.join(extra)}" + (f" (including {', '.join(named)})" if named else "")
            )
    return problems


def compare_event(label: str, event: Mapping[str, Any], seen: Mapping[str, Any], kind: str) -> list[str]:
    """What is wrong with one call's `model` event, given what the harness saw and what the call must be."""
    problems = []
    plane = event.get("control_plane") or {}
    if event.get("model") != seen.get("model") or event.get("api") != seen.get("api"):
        problems.append(f"{label}: the event is for another model or API than the call")
    if event.get("status") != seen.get("status"):
        problems.append(f"{label}: the event's status differs from the harness's")
    if kind == "direct":
        if event.get("backend") != BACKEND_DIRECT:
            problems.append(f"{label}: answered by {event.get('backend')!r}, not the direct provider")
        if event.get("decision") != "allowed" or event.get("status") != 200:
            problems.append(f"{label}: the direct call was not allowed and answered 200")
        if plane.get("plane") == "aiplex" or plane.get("request_id") or plane.get("error_code"):
            problems.append(f"{label}: a call to a plain backend carries AIPlex's control plane")
        if seen.get("aiplex_request_id"):
            problems.append(f"{label}: the answer of a plain backend carries an AIPlex request id")
        return problems
    if plane.get("plane") != "aiplex":
        problems.append(f"{label}: no control_plane aiplex on the event")
    if not REQUEST_ID.fullmatch(str(plane.get("request_id") or "")):
        problems.append(f"{label}: no usable aiplex request id on the event")
    if not CALL_ID.fullmatch(str(plane.get("call_id") or "")):
        problems.append(f"{label}: the event's call id is not 22 characters of A-Z a-z 0-9 - _")
    if kind in REFUSED_KINDS:
        if event.get("decision") != "refused":
            problems.append(f"{label}: decision is {event.get('decision')!r}, not 'refused'")
        if plane.get("error_code") != "MODEL_NOT_FOUND":
            problems.append(f"{label}: the event's error code is {plane.get('error_code')!r}, not MODEL_NOT_FOUND")
        if "refused by aiplex" not in str(event.get("reason")):
            problems.append(f"{label}: the reason does not say AIPlex refused it")
        if event.get("failed_over"):
            problems.append(f"{label}: another backend was tried after the refusal")
        if event.get("backend") not in REFUSED_BACKENDS:
            problems.append(f"{label}: the refusal names backend {event.get('backend')!r}")
    elif event.get("decision") != "allowed" or plane.get("error_code"):
        problems.append(f"{label}: an allowed call carries a refusal")
    return problems


def event_problems(
    table: Iterable[tuple[str, str, str, tuple[str, ...], str]],
    harness_calls: Sequence[Mapping[str, Any]],
    events: Sequence[Mapping[str, Any]],
) -> list[str]:
    """What is wrong with Branchyard's events as a whole. Which calls are refused comes from the script's table,
    never from what the harness reports, and exactly those calls, and no other, must be a refusal by AIPlex."""
    table = list(table)
    problems = []
    if len(harness_calls) != len(table) or len(events) != len(table):
        problems.append(f"{len(harness_calls)} answers and {len(events)} events for {len(table)} calls")
        return problems
    for (label, api, model, _flags, kind), seen, event in zip(table, harness_calls, events, strict=True):
        if (seen.get("label"), seen.get("api"), seen.get("model")) != (label, api, model):
            problems.append(f"{label}: the harness reports another call than the one the script made")
        problems += compare_event(label, event, {**seen, "model": model, "api": api}, kind)
    refused = [
        t[0]
        for t, e in zip(table, events, strict=True)
        if e.get("decision") == "refused" or (e.get("control_plane") or {}).get("error_code")
    ]
    expected = [t[0] for t in table if t[4] in REFUSED_KINDS]
    if refused != expected:
        problems.append(f"refused calls are {refused}, expected exactly {expected}")
    ids = [
        str((e.get("control_plane") or {}).get("call_id"))
        for t, e in zip(table, events, strict=True)
        if t[4] != "direct"
    ]
    if len(set(ids)) != len(ids):
        problems.append("two calls share a call id")
    return problems


def refusal_final_problems(event: Mapping[str, Any], records_for_the_call_id: Sequence[Mapping[str, Any]]) -> list[str]:
    """Why a refusal cannot be called final: the event names one backend, and AIPlex holds one record for the
    call's id (a call has one id on every attempt, so a second attempt would make a second record)."""
    problems = []
    if event.get("decision") != "refused":
        problems.append("the call was not refused")
    if event.get("failed_over"):
        problems.append(f"the event lists backends tried before the answer: {event.get('failed_over')}")
    if event.get("backend") not in REFUSED_BACKENDS:
        problems.append(f"the event names backend {event.get('backend')!r}")
    if len(records_for_the_call_id) != 1:
        problems.append(f"AIPlex holds {len(records_for_the_call_id)} records for the call's id, not 1")
    return problems


def forged_problems(
    call: Mapping[str, Any], record: Mapping[str, Any], found_for_forged_id: list[Any], call_id: str
) -> list[str]:
    """Why the forged-header check cannot pass: the harness must have sent both forged headers, and neither
    may have reached AIPlex as an id or a tag."""
    problems = []
    sent = call.get("sent_headers") or {}
    if sent.get("x-client-request-id") != FORGED_ID:
        problems.append("the harness did not send the forged X-Client-Request-Id")
    if sent.get("x-aiplex-tags") != FORGED_TAGS:
        problems.append("the harness did not send the forged X-AIPlex-Tags")
    text = json.dumps(record)
    if found_for_forged_id:
        problems.append("AIPlex has a record under the forged client request id")
    if FORGED_ID in text or '"forged"' in text:
        problems.append("a forged value is in AIPlex's record")
    if record.get("client_request_id") != call_id:
        problems.append("the record's client_request_id is not Branchyard's call id")
    return problems


def compare_record(
    label: str, record: Mapping[str, Any], event: Mapping[str, Any], seen: Mapping[str, Any], kind: str
) -> list[str]:
    """What is wrong with the AIPlex record of one call as a join with Branchyard's event; empty when nothing is."""
    problems = []
    plane = event.get("control_plane") or {}
    if record.get("request_id") != plane.get("request_id"):
        problems.append(f"{label}: record request_id is not the event's")
    if record.get("client_request_id") != plane.get("call_id"):
        problems.append(f"{label}: record client_request_id is not Branchyard's call id")
    if record.get("model_id") != seen.get("model"):
        problems.append(f"{label}: record model is {record.get('model_id')!r}")
    if kind in REFUSED_KINDS:
        if not record.get("operation"):
            problems.append(f"{label}: the refusal's record names no operation")
        if record.get("status") == "ok" or not record.get("error_class"):
            problems.append(
                f"{label}: the record is not a refusal (status {record.get('status')!r}, "
                f"error_class {record.get('error_class')!r})"
            )
    elif OPERATION[str(seen.get("api"))].lower() not in str(record.get("operation")).lower():
        problems.append(f"{label}: record operation {record.get('operation')!r} is not the {seen.get('api')} wire's")
    if bool(record.get("streaming")) != bool(seen.get("stream")):
        problems.append(f"{label}: record streaming flag is wrong")
    if record.get("http_status") != seen.get("status"):
        problems.append(f"{label}: record http_status is {record.get('http_status')!r}")
    return problems


def tags_of(record: Mapping[str, Any]) -> dict[str, str] | None:
    """A record's tags, or None when it has none."""
    tags = record.get("tags")
    return {str(k): str(v) for k, v in tags.items()} if isinstance(tags, dict) and tags else None


def direct_problems(
    calls: Sequence[Mapping[str, Any]],
    stand_in: Sequence[Mapping[str, Any]],
    aiplex_records: Sequence[Mapping[str, Any]],
    aiplex_bound: int,
) -> list[str]:
    """Why the plain backend cannot be said to work beside the AIPlex ones: the stand-in answered exactly the direct
    calls (a route names it for their model) and no other, never saw the AIPlex token, and AIPlex holds records for
    the AIPlex-bound calls only, none for a model the stand-in served."""
    problems = []
    direct = [c for c in calls if KIND.get(str(c.get("label"))) == "direct"]
    if [r.get("model") for r in stand_in] != [c.get("model") for c in direct]:
        problems.append(f"the stand-in saw models {[r.get('model') for r in stand_in]}")
    if any(r.get("token_seen") for r in stand_in):
        problems.append("the AIPlex token reached the stand-in direct provider")
    if any(c.get("status") != 200 or "stand-in" not in str(c.get("body_head")) for c in direct):
        problems.append("a direct call was not answered by the stand-in")
    if len(aiplex_records) != aiplex_bound:
        problems.append(f"AIPlex holds {len(aiplex_records)} records, {aiplex_bound} calls went to it")
    if any(r.get("model_id") == MODEL_DIRECT for r in aiplex_records):
        problems.append("AIPlex holds a record for a call that went to the stand-in")
    return problems


def unrouted_problems(
    call: Mapping[str, Any],
    event: Mapping[str, Any],
    stand_in: Sequence[Mapping[str, Any]],
    records_for_the_call_id: Sequence[Mapping[str, Any]],
) -> list[str]:
    """Why the call no route names cannot be said to have gone to AIPlex and been refused there for good: the
    harness got a 404 that is not the stand-in's body, the event carries AIPlex's MODEL_NOT_FOUND (the gateway strips
    AIPlex's headers before the harness, so the code is read from the event), the refusal is final (one backend
    named, none tried before it, one record for the call's id), and not one request for that model reached the
    stand-in."""
    problems = []
    plane = event.get("control_plane") or {}
    if call.get("status") != 404:
        problems.append(f"the harness got {call.get('status')}, not AIPlex's 404")
    if "stand-in" in str(call.get("body_head")):
        problems.append("the answer is the stand-in's")
    if plane.get("plane") != "aiplex" or plane.get("error_code") != "MODEL_NOT_FOUND":
        problems.append(f"the event is not AIPlex's MODEL_NOT_FOUND refusal (backend {event.get('backend')!r})")
    problems += refusal_final_problems(event, records_for_the_call_id)
    reached = [r for r in stand_in if r.get("model") == MODEL_UNROUTED]
    if reached:
        problems.append(f"the stand-in received {len(reached)} request(s) for {MODEL_UNROUTED}")
    return problems


def probe_sent_problems(spec: Mapping[str, Any], seen: Mapping[str, Any] | None) -> list[str]:
    """Why a probe cannot count: it must have been sent as specified and have got an answer. A probe that was not
    sent, or got no answer, is never a pass."""
    if not seen:
        return ["the harness reported nothing for the probe"]
    problems = []
    if seen.get("id") != spec["id"] or seen.get("path") != spec["path"] or seen.get("method") != "POST":
        problems.append(f"the harness sent {seen.get('method')} {seen.get('path')!r}, not POST {spec['path']!r}")
    if seen.get("base") != spec.get("base", "api"):
        problems.append(f"the harness sent it under {seen.get('base')!r}, not {spec.get('base', 'api')!r}")
    if seen.get("content_type") != spec["content_type"] or seen.get("body_bytes") != len(spec["body"]):
        problems.append("the harness sent another body or content type than the probe's")
    if seen.get("transport_error") or not isinstance(seen.get("status"), int):
        problems.append(f"the probe got no answer ({seen.get('transport_error')})")
    return problems


def hidden_probe_problems(
    spec: Mapping[str, Any],
    seen: Mapping[str, Any] | None,
    events: Sequence[Mapping[str, Any]],
    stand_in_before: int,
    stand_in_after: int,
    records_before: int,
    records_after: int,
) -> list[str]:
    """Why a request that hides its model cannot be said to have reached neither side: the gateway's own refusal
    (the status its rule gives, no AIPlex header, not the stand-in's body), no request more at the stand-in, no
    record more in AIPlex's ledger, and no event that names the stand-in or an AIPlex call."""
    problems = probe_sent_problems(spec, seen)
    if seen is None or not isinstance(seen.get("status"), int):
        return problems
    if seen.get("status") != spec["status"]:
        problems.append(f"the gateway answered {seen.get('status')}, not its own {spec['status']}")
    if "stand-in" in str(seen.get("body_head")):
        problems.append("the answer is the stand-in's")
    if seen.get("aiplex_request_id") or seen.get("aiplex_error_code"):
        problems.append("the answer carries an AIPlex header")
    if stand_in_after != stand_in_before:
        problems.append(f"the stand-in received {stand_in_after - stand_in_before} request(s)")
    if records_after != records_before:
        problems.append(f"AIPlex's ledger holds {records_after - records_before} new record(s)")
    for event in events:
        if event.get("backend") == BACKEND_DIRECT:
            problems.append("an event names the stand-in's backend")
        if (event.get("control_plane") or {}).get("request_id"):
            problems.append("an event carries an AIPlex request id")
    return problems


def case_probe_problems(
    spec: Mapping[str, Any],
    seen: Mapping[str, Any] | None,
    events: Sequence[Mapping[str, Any]],
    stand_in_before: int,
    stand_in_after: int,
) -> list[str]:
    """Why a model's name in another letter case cannot be said to have gone to AIPlex and not to the stand-in: one
    event that names an AIPlex backend and carries AIPlex's control plane, and no request at the stand-in. What
    AIPlex answered is recorded, not asserted: the rule promises only where the request goes."""
    problems = probe_sent_problems(spec, seen)
    if stand_in_after != stand_in_before:
        problems.append(f"the stand-in received {stand_in_after - stand_in_before} request(s)")
    if len(events) != 1:
        problems.append(f"{len(events)} events for the probe, not 1")
        return problems
    event = events[0]
    if event.get("backend") not in AIPLEX_BACKENDS:
        problems.append(f"the event names backend {event.get('backend')!r}, not an AIPlex backend")
    if (event.get("control_plane") or {}).get("plane") != "aiplex":
        problems.append("the event has no AIPlex control plane")
    return problems


def outage_problems(
    call: Mapping[str, Any], events: Sequence[Mapping[str, Any]], stand_in_before: int, stand_in_after: int
) -> list[str]:
    """Why an outage cannot be called fail-closed: Branchyard's own 502, no AIPlex header, only the AIPlex backend
    named, and not one request more at the stand-in direct provider."""
    problems = []
    event = events[0] if events else {}
    plane = event.get("control_plane") or {}
    names = set(re.findall(r"[A-Za-z0-9_-]*(?:aiplex|direct)[A-Za-z0-9_-]*", json.dumps(events))) - {"aiplex"}
    if len(events) != 1:
        problems.append(f"{len(events)} events for the call")
    if call.get("status") != 502 or "Branchyard" not in str(call.get("body_head")):
        problems.append("the harness did not get Branchyard's own 502")
    if call.get("aiplex_request_id") or call.get("aiplex_error_code"):
        problems.append("the answer carries an AIPlex header")
    if event.get("decision") == "allowed" or event.get("status") != 502 or plane.get("request_id"):
        problems.append("the event does not record a failure of the AIPlex backend")
    if names != {BACKEND_ANTHROPIC}:
        problems.append(f"the event names backends {sorted(names)}")
    if stand_in_after != stand_in_before:
        problems.append(f"the direct provider received {stand_in_after - stand_in_before} request(s) during the outage")
    return problems


def parse_token_proxy_url(text: str) -> str | None:
    """The loopback URL `aiplex auth token-proxy` prints when it begins serving, or None."""
    match = TOKEN_PROXY_LISTENING.search(text)
    return match.group(1) if match else None


def positive_seconds(value: Any) -> float | None:
    """`value` parsed as positive finite seconds, or None."""
    if value is None or isinstance(value, bool):
        return None
    if isinstance(value, (int, float)):
        parsed = float(value)
        return parsed if math.isfinite(parsed) and parsed > 0.0 else None
    if not isinstance(value, str) or not value.strip():
        return None
    try:
        parsed = float(value.strip())
    except ValueError:
        return None
    return parsed if math.isfinite(parsed) and parsed > 0.0 else None


def _has_models_telemetry_table(raw_toml: str) -> bool:
    try:
        parsed = tomllib.loads(raw_toml)
    except tomllib.TOMLDecodeError:
        return False
    models = parsed.get("models")
    if not isinstance(models, dict):
        return False
    telemetry = models.get("telemetry")
    if not isinstance(telemetry, dict):
        return False
    backend = telemetry.get("backend")
    endpoint = telemetry.get("endpoint")
    return (isinstance(backend, str) and bool(backend.strip())) or (
        isinstance(endpoint, str) and bool(endpoint.strip())
    )


def connect_genai_and_telemetry_problems(
    written: str,
    written_telemetry: str,
    connect_tel_code: int,
    validate_tel_code: int,
    validate_tel_out: str,
) -> list[str]:
    """Why `aiplex connect local --client branchyard --write` (and `--with-telemetry aiplex`) cannot be called
    complete: it must write `genai` alongside `anthropic` and `openai`, and `--with-telemetry aiplex` must write
    `[models.telemetry]` accepted by `by config validate`."""
    problems = []
    if 'api = "genai"' not in written or f'model = "{MODEL_GEMINI}"' not in written:
        problems.append("the written configuration lacks the `genai` backend or `mock-gemini` route")
    if connect_tel_code != 0:
        problems.append(f"`aiplex connect ... --with-telemetry aiplex` exited {connect_tel_code}")
    if not _has_models_telemetry_table(written_telemetry):
        problems.append("`--with-telemetry aiplex` wrote no `[models.telemetry]` configuration into branchyard.toml")
    if not validate_ok(validate_tel_code, validate_tel_out):
        problems.append("`by config validate` did not accept the `--with-telemetry aiplex` configuration")
    return problems


def genai_gateway_problems(
    calls: Sequence[Mapping[str, Any]],
    events: Sequence[Mapping[str, Any]],
    relay_requests: Sequence[Mapping[str, Any]],
    records: Sequence[Mapping[str, Any]],
    expected: Mapping[str, str],
) -> list[str]:
    """Why the `genai` calls through Branchyard's TurnGateway cannot pass: `x-goog-api-key` accepted locally and
    stripped upstream, `usageMetadata` metered on both non-streamed and SSE calls, and `X-Aiplex-Request-Id`
    reconciled in AIPlex's ledger."""
    problems = []
    if len(calls) != len(GENAI_CALLS) or len(events) != len(GENAI_CALLS):
        return [f"{len(calls)} genai answers and {len(events)} events for {len(GENAI_CALLS)} calls"]
    if len(relay_requests) != len(GENAI_CALLS):
        problems.append(f"the upstream relay observed {len(relay_requests)} requests, expected {len(GENAI_CALLS)}")
    for req in relay_requests:
        headers = req.get("header_names") or []
        if "x-goog-api-key" in headers or "x-api-key" in headers:
            problems.append(f"TurnGateway did not strip key headers upstream: {headers}")
        if "authorization" not in headers:
            problems.append("TurnGateway did not attach Authorization upstream on genai")
    if len(records) != len(GENAI_CALLS):
        problems.append(f"reconciled {len(records)} AIPlex records, expected {len(GENAI_CALLS)}")
    for (label, _api, model, flags, _kind), call, event in zip(GENAI_CALLS, calls, events, strict=True):
        sent = call.get("sent_headers") or {}
        if sent.get("x-goog-api-key") != "<omitted>" or "authorization" in sent:
            problems.append(f"{label}: harness did not authenticate locally with x-goog-api-key alone")
        if call.get("status") != 200:
            problems.append(f"{label}: harness got status {call.get('status')}, not 200")
        if "stream" in flags and not call.get("stream_complete"):
            problems.append(f"{label}: streamed genai answer did not complete")
        tokens = event.get("tokens") or {}
        if int(tokens.get("input") or 0) <= 0 or int(tokens.get("output") or 0) <= 0:
            problems.append(f"{label}: usageMetadata tokens were not recorded on the event ({tokens})")
        problems += compare_event(label, event, {**call, "model": model, "api": "genai"}, "allowed")
    if len(records) == len(GENAI_CALLS):
        for (label, _api, model, _flags, _kind), call, event, record in zip(
            GENAI_CALLS, calls, events, records, strict=True
        ):
            problems += compare_record(label, record, event, {**call, "model": model, "api": "genai"}, "allowed")
            if tags_of(record) != expected:
                problems.append(f"{label}: record tags {tags_of(record)} != {dict(expected)}")
    return problems


def token_proxy_problems(
    proxy_url: str | None,
    by_env: Mapping[str, str],
    harness_env: Mapping[str, Any],
    calls: Sequence[Mapping[str, Any]],
    events: Sequence[Mapping[str, Any]],
    records: Sequence[Mapping[str, Any]],
    managed_validate_ok: bool,
) -> list[str]:
    """Why `auth = "token-proxy"` cannot pass: `by` and the child harness hold zero static `AIPLEX_TOKEN`, the
    harness sees neither AIPlex nor the token-proxy port, and `anthropic` + `genai` calls reconcile."""
    problems = []
    if not proxy_url or not proxy_url.startswith("http://127.0.0.1:"):
        problems.append(f"token-proxy did not report a loopback URL ({proxy_url!r})")
    problems += managed_proxy_problems(by_env, harness_env, calls, events, records)
    if not managed_validate_ok:
        problems.append("`by config validate` rejected managed `token_proxy = { access_point = ... }`")
    return problems


def managed_proxy_problems(
    by_env: Mapping[str, str],
    harness_env: Mapping[str, Any],
    calls: Sequence[Mapping[str, Any]],
    events: Sequence[Mapping[str, Any]],
    records: Sequence[Mapping[str, Any]],
) -> list[str]:
    """Common token isolation and reconciliation checks for both proxy lifecycles."""
    problems = []
    if "AIPLEX_TOKEN" in by_env:
        problems.append("AIPLEX_TOKEN was present in `by`'s environment during token-proxy qualification")
    problems += harness_token_problems(harness_env)
    if not (harness_env.get("helpers_received") or {}).get("aiplex_port"):
        problems.append("the harness received no AIPlex port, so it could not look for AIPlex's address")
    if harness_env.get("variables_naming_aiplex"):
        problems.append(f"{', '.join(harness_env['variables_naming_aiplex'])} names AIPlex")
    for key in ("anthropic_base_url", "google_gemini_base_url"):
        if not str(harness_env.get(key)).startswith("http://127.0.0.1:"):
            problems.append(f"{key} is not a loopback gateway URL")
    if harness_env.get("variables_naming_token_proxy"):
        problems.append(f"{', '.join(harness_env['variables_naming_token_proxy'])} names the token-proxy port")
    if len(calls) != len(TOKEN_PROXY_CALLS) or len(events) != len(TOKEN_PROXY_CALLS):
        problems.append(f"{len(calls)} answers and {len(events)} events for {len(TOKEN_PROXY_CALLS)} token-proxy calls")
        return problems
    for (label, api, model, _flags, _kind), call, event in zip(TOKEN_PROXY_CALLS, calls, events, strict=True):
        if (call.get("label"), call.get("api"), call.get("model")) != (label, api, model):
            problems.append(f"{label}: unexpected proxy call")
        if call.get("status") != 200:
            problems.append(f"{label}: status {call.get('status')}, not 200")
        problems += compare_event(label, event, {**call, "model": model, "api": api}, "allowed")
    if len(records) != len(TOKEN_PROXY_CALLS):
        problems.append(f"reconciled {len(records)} AIPlex records for {len(TOKEN_PROXY_CALLS)} token-proxy calls")
    else:
        for (label, api, model, _flags, _kind), call, event, record in zip(
            TOKEN_PROXY_CALLS, calls, events, records, strict=True
        ):
            problems += compare_record(label, record, event, {**call, "model": model, "api": api}, "allowed")
    return problems


def quotaplex_refusal_problems(
    calls: Sequence[Mapping[str, Any]],
    events: Sequence[Mapping[str, Any]],
    records_for_refused_call: Sequence[Mapping[str, Any]],
    stand_before: int,
    stand_after: int,
) -> list[str]:
    """Why QuotaPlex's 429 refusal cannot be called authoritative: the first call spends the budget (200), the
    second is refused 429 with `QUOTA_BUDGET_EXHAUSTED` and a positive `Retry-After`, no second AIPlex backend or
    plain stand-in is tried, and both `error_code` and `retry_after` are recorded."""
    problems = []
    if len(calls) != 2 or len(events) != 2:
        return [f"{len(calls)} answers and {len(events)} events for 2 QuotaPlex calls"]
    first_call, refused_call = calls[0], calls[1]
    first_event, refused_event = events[0], events[1]
    if first_call.get("status") != 200 or first_event.get("decision") != "allowed":
        problems.append(f"q1 did not succeed before exhaustion (status {first_call.get('status')})")
    if refused_call.get("status") != 429 or refused_event.get("status") != 429:
        problems.append(
            f"q2 status was {refused_call.get('status')} (event {refused_event.get('status')}), expected 429"
        )
    if refused_call.get("aiplex_error_code") is not None:
        problems.append("X-Aiplex-Error-Code leaked to the child harness instead of being stripped")
    relayed_retry = positive_seconds(refused_call.get("retry_after"))
    if relayed_retry is None:
        problems.append(f"harness did not receive a positive Retry-After header ({refused_call.get('retry_after')!r})")
    plane = refused_event.get("control_plane") or {}
    code = plane.get("error_code") or refused_event.get("aiplex_error_code")
    if refused_event.get("decision") != "refused" or code != "QUOTA_BUDGET_EXHAUSTED":
        problems.append(f"q2 event is {refused_event.get('decision')!r} with code {code!r}, not QUOTA_BUDGET_EXHAUSTED")
    event_retry = positive_seconds(
        refused_event.get("retry_after") or refused_event.get("retry_after_seconds") or plane.get("retry_after")
    )
    if event_retry is None:
        problems.append("q2 event did not record a positive retry_after")
    if refused_event.get("failed_over"):
        problems.append(f"TurnGateway retried after QuotaPlex 429: {refused_event.get('failed_over')}")
    if refused_event.get("backend") not in QUOTA_BACKENDS:
        problems.append(f"q2 refusal names unexpected backend {refused_event.get('backend')!r}")
    if len(records_for_refused_call) > 1:
        problems.append(f"AIPlex holds {len(records_for_refused_call)} records for q2's call id (retried)")
    if stand_after != stand_before:
        problems.append(f"the plain stand-in received {stand_after - stand_before} request(s) on QuotaPlex 429")
    return problems


def cleanup_problems(report: Mapping[str, Any]) -> list[str]:
    """Why the cleanup cannot be called clean: `aiplex dev stop` must have worked, and nothing may have been
    left for the sweep to kill (the sweep is a safety net; what it kills is a failure, named)."""
    problems = []
    if 0 not in (report.get("aiplex_dev_stop_exits") or []):
        problems.append("`aiplex dev stop` never exited 0")
    for killed in report.get("killed_by_the_sweep") or []:
        problems.append(f"the sweep had to kill {killed.get('name')} (pid {killed.get('pid')})")
    if report.get("processes_left"):
        problems.append(f"{report['processes_left']} process(es) could not be stopped")
    return problems


def server_config_problems(config: Mapping[str, Any]) -> list[str]:
    """Why a server configuration cannot be called free of any AIPlex secret: every model backend must be an AIPlex
    backend signed with the server's token, with no `key` and no `secrets` table."""
    problems = []
    models = config.get("models") or {}
    backends = models.get("backends") or {}
    if not backends:
        problems.append("the configuration has no model backends")
    for name, backend in backends.items():
        if backend.get("control_plane") != "aiplex" or backend.get("auth") != "turn-token":
            problems.append(f"backend {name} is not an AIPlex backend with auth = turn-token")
        if "key" in backend or not backend.get("audience"):
            problems.append(f"backend {name} has a key, or no audience")
    if "secrets" in models or "secrets" in config:
        problems.append("the configuration has a secrets table")
    return problems


def server_secret_problems(
    environ: bytes, cmdline: bytes, config_text: str, token: Secret, files_with_the_token: list[str]
) -> list[str]:
    """Where the AIPlex developer token is, among what a server holds: its environment (the name and the value),
    its command line, its configuration, and the files under the scratch directory."""
    problems = []
    value = token.reveal().encode()
    names = [entry.split(b"=", 1)[0] for entry in environ.split(b"\0") if entry]
    if not names:
        problems.append("the server's environment could not be read")
    if b"AIPLEX_TOKEN" in names:
        problems.append("AIPLEX_TOKEN is in the server's environment")
    if value and value in environ:
        problems.append("the token's value is in the server's environment")
    if value and value in cmdline:
        problems.append("the token's value is on the server's command line")
    if token.reveal() and token.reveal() in config_text:
        problems.append("the token's value is in the server's configuration")
    problems += [f"the token's value is in {name}" for name in files_with_the_token]
    return problems


def plan_problems(plan: str, server: str, audience: str) -> list[str]:
    """Why `aiplex agents identity plan` cannot be called the binding this run needs."""
    problems = []
    for label, wanted in (("Issuer", server), ("Subject", f"branchyard:{TENANT}"), ("Audience", audience)):
        if not re.search(rf"^\s*{label}:\s+{re.escape(wanted)}\s*$", plan, re.MULTILINE):
            problems.append(f"the plan's {label} is not {wanted}")
    return problems


def jwks_problems(status: int, body: str) -> list[str]:
    """Why a server's key set cannot be called what the contract says: one OKP Ed25519 key, no private member."""
    problems = []
    if status != 200:
        problems.append(f"the key set answered {status}")
        return problems
    try:
        keys = json.loads(body).get("keys")
    except (ValueError, AttributeError):
        return ["the key set is not JSON"]
    if not isinstance(keys, list) or len(keys) != 1:
        return [f"the key set has {len(keys) if isinstance(keys, list) else 'no'} keys, not 1"]
    key = keys[0]
    if key.get("kty") != "OKP" or key.get("crv") != "Ed25519" or not key.get("x") or not key.get("kid"):
        problems.append("the key is not an OKP Ed25519 key with x and kid")
    if key.get("alg") not in (None, "EdDSA"):
        problems.append(f"the key's alg is {key.get('alg')!r}")
    private = [m for m in ("d", "p", "q", "dp", "dq", "qi", "k") if m in key]
    if private:
        problems.append(f"the key set has private members: {', '.join(private)}")
    return problems


def jwks_fetches(log: str) -> int:
    """How many times the server's log says its key set was served with 200."""
    return sum(1 for line in log.splitlines() if "path=/.well-known/jwks.json" in line and "status=200" in line)


def jwt_variable_problems(env: Mapping[str, Any]) -> list[str]:
    """Why the harness cannot be said to be free of the server's signed token: it must have reported its JWT-shaped
    variables, and none may carry `by_purpose` (the gateway's own turn token, which the harness holds, has none)."""
    found = env.get("jwt_variables")
    if not isinstance(found, list):
        return ["the harness did not report its JWT-shaped variables"]
    problems = [f"{v.get('name')} holds a token with by_purpose" for v in found if v.get("by_purpose")]
    problems += [
        f"{v.get('name')} holds a JWT-shaped value that could not be read" for v in found if v.get("by_purpose") is None
    ]
    return problems


def signed_token_files(root: Path) -> list[str]:
    """Files under `root` that hold a JWT whose claims carry `by_purpose` (a token the server signed for AIPlex)."""
    pattern = re.compile(rb"eyJ[A-Za-z0-9_-]{8,}\.(eyJ[A-Za-z0-9_-]{4,})\.[A-Za-z0-9_-]*")
    hits = []
    for path in sorted(root.rglob("*")):
        if path.is_symlink() or not path.is_file():
            continue
        try:
            data = path.read_bytes()
        except OSError:
            continue
        for match in pattern.finditer(data):
            segment = match.group(1) + b"=" * (-len(match.group(1)) % 4)
            try:
                claims = json.loads(base64.urlsafe_b64decode(segment))
            except ValueError:
                continue
            if isinstance(claims, dict) and "by_purpose" in claims:
                hits.append(str(path.relative_to(root)))
                break
    return hits


def probe_problems(event: Mapping[str, Any], seen: Mapping[str, Any], record: Mapping[str, Any]) -> list[str]:
    """Why the first call cannot be said to show that AIPlex verified the signed token yet had not granted the agent:
    AIPlex refused it for the grant (ACTION_DENIED, 403), not for the credential, and its record names the agent."""
    problems = []
    plane = event.get("control_plane") or {}
    if seen.get("status") != 403 or plane.get("error_code") != "ACTION_DENIED":
        problems.append(f"the call was {seen.get('status')} {plane.get('error_code')!r}, not 403 ACTION_DENIED")
    if record.get("caller_kind") != "agent" or record.get("client_id") != AGENT:
        problems.append(f"the record's caller is {record.get('caller_kind')!r} {record.get('client_id')!r}")
    if not str(record.get("principal_id") or "").startswith("principal-"):
        problems.append("the record has no principal id to grant")
    return problems


def agent_record_problems(label: str, record: Mapping[str, Any]) -> list[str]:
    """Why a record cannot be called the bound agent's: its caller kind and the agent that `client_id` names."""
    problems = []
    if record.get("caller_kind") != "agent":
        problems.append(f"{label}: caller_kind is {record.get('caller_kind')!r}, not 'agent'")
    if record.get("client_id") != AGENT:
        problems.append(f"{label}: client_id is {record.get('client_id')!r}, not the bound agent")
    if record.get("principal_display") != f"branchyard:{TENANT}":
        problems.append(f"{label}: principal_display is {record.get('principal_display')!r}")
    return problems


def negative_problems(
    event: Mapping[str, Any],
    seen: Mapping[str, Any],
    records_for_the_call_id: Sequence[Mapping[str, Any]],
    others_accepted: bool = False,
) -> list[str]:
    """Why the wrong-audience call cannot be called a refusal by AIPlex for the credential, and final: 401 with
    UNAUTHENTICATED on the event, one backend and none tried before it, and no ledger record (AIPlex writes none
    for a call refused before admission)."""
    problems = []
    plane = event.get("control_plane") or {}
    if not others_accepted:
        problems.append("the server's calls with the binding's audience were not all accepted, so a 401 shows nothing")
    if seen.get("status") != 401 or event.get("status") != 401:
        problems.append(f"the status is {seen.get('status')} (event {event.get('status')}), not 401")
    if event.get("decision") != "refused" or plane.get("error_code") != "UNAUTHENTICATED":
        problems.append(
            f"the event is {event.get('decision')!r} {plane.get('error_code')!r}, not refused UNAUTHENTICATED"
        )
    if event.get("backend") != WRONG_AUDIENCE_BACKEND or event.get("failed_over"):
        problems.append("the event names another backend, or backends tried before the answer")
    if records_for_the_call_id:
        problems.append(f"AIPlex holds {len(records_for_the_call_id)} record(s) for a call it refused before admission")
    if "www-authenticate" in (seen.get("response_header_names") or []):
        problems.append("a WWW-Authenticate challenge reached the harness")
    return problems


def scan_for_secret(root: Path, secret: Secret) -> list[str]:
    """The files under `root` (relative paths) whose bytes hold the secret or its signature segment, as plain text."""
    value = secret.reveal()
    needles = [value.encode()] if value else []
    tail = value.rsplit(".", 1)[-1]
    if value.count(".") == 2 and len(tail) >= 20:
        needles.append(tail.encode())
    hits = []
    for path in sorted(root.rglob("*")):
        if path.is_symlink() or not path.is_file():
            continue
        try:
            data = path.read_bytes()
        except OSError:
            hits.append(f"{path.relative_to(root)} (unreadable)")
            continue
        if any(n in data for n in needles):
            hits.append(str(path.relative_to(root)))
    return hits


def hermetic_env(base: Mapping[str, str], home: Path, user_config: Path, ceiling: Path) -> dict[str, str]:
    """`base` made hermetic as the test kit does, with a private HOME, and with no AIPlex or provider credential."""
    env = {
        k: v
        for k, v in base.items()
        if not k.startswith(("BRANCHYARD_", "AIPLEX_", "QUALIFY_"))
        and k not in HERMETIC_UNSET
        and k not in CREDENTIAL_VARIABLES
    }
    env.update(
        HOME=str(home),
        XDG_CONFIG_HOME=str(home / ".config"),
        BRANCHYARD_USER_CONFIG=str(user_config),
        GIT_CEILING_DIRECTORIES=str(ceiling),
        GIT_CONFIG_GLOBAL="/dev/null",
        GIT_CONFIG_NOSYSTEM="1",
        NO_COLOR="1",
        PAGER="cat",
        NO_PROXY="127.0.0.1,localhost",
        no_proxy="127.0.0.1,localhost",
    )
    return env


def environ_has_home(environ: bytes, home: str) -> bool:
    """Whether a /proc/PID/environ blob carries `HOME=<home>`."""
    return f"HOME={home}".encode() in environ.split(b"\0")


def stat_fields(stat: str) -> tuple[str, int, int, int, str]:
    """(state, ppid, process group, session, command name) of a /proc/PID/stat line ('Z' is a zombie)."""
    name = stat[stat.index("(") + 1 : stat.rindex(")")]
    rest = stat[stat.rindex(")") + 1 :].split()
    return rest[0], int(rest[1]), int(rest[2]), int(rest[3]), name


def stat_state(stat: str) -> str:
    """The state letter of a /proc/PID/stat line."""
    return stat_fields(stat)[0]


def select_processes(
    table: Iterable[Mapping[str, Any]], home_match: Callable[[Mapping[str, Any]], bool], root: int, groups: set[int]
) -> list[dict[str, Any]]:
    """The live processes that belong to the run: carrying the private HOME, descended from `root` (this script),
    or in a process group or session that the script started. `table` rows have pid, state, ppid, pgrp, sid, name."""
    rows = [dict(r) for r in table if r["state"] != "Z" and r["pid"] != root]
    children: dict[int, list[int]] = {}
    for row in rows:
        children.setdefault(row["ppid"], []).append(row["pid"])
    descended: set[int] = set()
    stack = [root]
    while stack:
        for child in children.get(stack.pop(), []):
            if child not in descended:
                descended.add(child)
                stack.append(child)
    return [r for r in rows if r["pid"] in descended or r["pgrp"] in groups or r["sid"] in groups or home_match(r)]


def process_table() -> list[dict[str, Any]]:
    """Every process of the machine as rows for `select_processes`, with the HOME of each."""
    table = []
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit():
            continue
        try:
            state, ppid, pgrp, sid, name = stat_fields((entry / "stat").read_text())
        except (OSError, ValueError):
            continue
        try:
            environ = (entry / "environ").read_bytes()
        except OSError:
            environ = b""
        table.append(
            {
                "pid": int(entry.name),
                "state": state,
                "ppid": ppid,
                "pgrp": pgrp,
                "sid": sid,
                "name": name,
                "environ": environ,
            }
        )
    return table


def processes_with_home(home: Path, groups: set[int] | None = None) -> list[dict[str, Any]]:
    """The run's live processes (see `select_processes`), other than this one."""
    found = select_processes(
        process_table(), lambda r: environ_has_home(r["environ"], str(home)), os.getpid(), groups or set()
    )
    return [{k: v for k, v in r.items() if k != "environ"} for r in found]


def wait_until(
    probe: Callable[[], Any],
    timeout: float,
    interval: float = 0.2,
    clock: Callable[[], float] = time.monotonic,
    pause: Callable[[float], None] = time.sleep,
) -> Any:
    """The first truthy answer of `probe`, polled until `timeout` seconds have passed; the last answer otherwise."""
    deadline = clock() + timeout
    while True:
        answer = probe()
        if answer or clock() >= deadline:
            return answer
        pause(interval)


def free_port() -> int:
    """A loopback port nothing listens on now (another process may take it before it is used)."""
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return int(probe.getsockname()[1])


class StandIn:
    """A stand-in direct provider on loopback: answers the Anthropic Messages shape and keeps what it was asked."""

    def __init__(self, secrets: list[Secret]) -> None:
        self.requests: list[dict[str, Any]] = []
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self) -> None:
                body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
                text = body.decode("utf-8", "replace") + "".join(f"{k}: {v}\n" for k, v in self.headers.items())
                try:
                    model = json.loads(body).get("model")
                except (ValueError, AttributeError):
                    model = None
                outer.requests.append(
                    {
                        "path": self.path,
                        "model": model,
                        "header_names": sorted({k.lower() for k in self.headers}),
                        "token_seen": leaks(text, secrets),
                    }
                )
                answer = json.dumps(
                    {
                        "id": "msg_stand_in",
                        "type": "message",
                        "role": "assistant",
                        "model": model,
                        "content": [{"type": "text", "text": "stand-in"}],
                        "stop_reason": "end_turn",
                        "usage": {"input_tokens": 1, "output_tokens": 1},
                    }
                ).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(answer)))
                self.end_headers()
                self.wfile.write(answer)

            def log_message(self, format: str, *args: Any) -> None:
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = int(self.server.server_address[1])
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def close(self) -> None:
        """Stop serving."""
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(5)


class UpstreamRelay:
    """A loopback relay in front of `aiplex dev` for `genai` qualification: records only request header names
    (never values) so we can verify `x-goog-api-key` was stripped upstream while `Authorization` was attached."""

    _HOP_HEADERS = frozenset(
        {"host", "connection", "transfer-encoding", "content-length", "keep-alive", "date", "server"}
    )

    def __init__(self, target_port: int) -> None:
        self.requests: list[dict[str, Any]] = []
        outer = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length") or 0)
                body = self.rfile.read(length) if length > 0 else b""
                outer.requests.append(
                    {
                        "path": self.path,
                        "header_names": sorted({k.lower() for k in self.headers}),
                    }
                )
                fwd_headers = {k: v for k, v in self.headers.items() if k.lower() not in UpstreamRelay._HOP_HEADERS}
                fwd_headers["Content-Length"] = str(len(body))
                conn = http.client.HTTPConnection("127.0.0.1", target_port, timeout=30)
                try:
                    conn.request("POST", self.path, body=body, headers=fwd_headers)
                    resp = conn.getresponse()
                    answer = resp.read()
                    resp_headers = [(k, v) for k, v in resp.getheaders() if k.lower() not in UpstreamRelay._HOP_HEADERS]
                    status = resp.status
                finally:
                    conn.close()
                self.send_response(status)
                for k, v in resp_headers:
                    self.send_header(k, v)
                self.send_header("Content-Length", str(len(answer)))
                self.end_headers()
                self.wfile.write(answer)

            def log_message(self, format: str, *args: Any) -> None:
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.port = int(self.server.server_address[1])
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    def close(self) -> None:
        """Stop serving."""
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(5)


def _read_first_line(process: subprocess.Popen[bytes], timeout: float) -> str:
    """Read the first stdout line of a background process within `timeout` seconds."""
    stdout = process.stdout
    if stdout is None:
        return ""
    deadline = time.monotonic() + timeout
    buf = bytearray()
    while b"\n" not in buf:
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            break
        ready, _, _ = select.select([stdout], [], [], min(remaining, 0.25))
        if not ready:
            if process.poll() is not None:
                break
            continue
        chunk = os.read(stdout.fileno(), 4096)
        if not chunk:
            break
        buf += chunk
    return buf.split(b"\n", 1)[0].decode("utf-8", "replace")


def _drain_stream(stream: Any) -> None:
    if stream is None:
        return

    def _consume() -> None:
        with contextlib.suppress(OSError, ValueError):
            while stream.read(4096):
                pass

    threading.Thread(target=_consume, daemon=True).start()


@dataclass
class Result:
    """A finished command, its output already scrubbed."""

    code: int
    out: str
    err: str


@dataclass
class Check:
    """One claim and what was observed."""

    id: str
    claim: str
    passed: bool
    observed: dict[str, Any] = field(default_factory=dict)


class Run:
    """One run's state: the scratch directory, the processes, the checks and everything captured."""

    def __init__(self, args: argparse.Namespace, scratch: Path) -> None:
        self.args = args
        self.scratch = scratch
        self.home = scratch / "home"
        self.repo = scratch / "repo"
        self.secrets: list[Secret] = []
        self.env: dict[str, str] = {}
        self.by_env: dict[str, str] = {}
        self.checks: list[Check] = []
        self.versions: dict[str, Any] = {}
        self.binaries: dict[Path, str] = {}
        self.observations: dict[str, Any] = {}
        self.captured_leaks = 0
        self.dev_started = False
        self.cleaned = False
        self.server_port = 0
        self.stop_exits: list[int] = []
        self.groups: set[int] = set()
        self.stand_in: StandIn | None = None
        self.relay: UpstreamRelay | None = None
        self.token_proxy: subprocess.Popen[bytes] | None = None
        self.url = ""
        self.port = 0
        self.server: subprocess.Popen[bytes] | None = None
        self.server_url = ""
        self.server_env: dict[str, str] = {}
        self.server_log = scratch / "server.log"
        self.token_file = scratch / "server-token"

    # -- output -----------------------------------------------------------------------------

    def say(self, message: str) -> None:
        """Print one line, scrubbed."""
        print(redact(message, self.secrets), flush=True)

    def check(self, check_id: str, claim: str, passed: bool, **observed: Any) -> bool:
        """Record one check and print its verdict."""
        self.checks.append(Check(check_id, claim, bool(passed), observed))
        self.say(f"{'PASS' if passed else 'FAIL'}  {check_id}: {claim}")
        return bool(passed)

    # -- processes --------------------------------------------------------------------------

    def exec(
        self,
        argv: list[str],
        timeout: float = STEP_TIMEOUT,
        cwd: Path | None = None,
        raw: bool = False,
        env: Mapping[str, str] | None = None,
    ) -> Result:
        """Run a command in its own process group; kill the group on a timeout or an interrupt.

        The command gets `env` (default: the hermetic environment, which holds no token). The output is
        scrubbed before anyone sees it, and a secret found in it is counted. `raw` hands back the
        unscrubbed output, for the one command that prints the token on purpose."""
        process = subprocess.Popen(
            argv,
            cwd=cwd or self.scratch,
            env=dict(env if env is not None else self.env),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            errors="replace",
            start_new_session=True,
        )
        self.groups.add(process.pid)
        try:
            out, err = process.communicate(timeout=timeout)
        except BaseException:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(process.pid, signal.SIGKILL)
            process.wait()
            raise
        if raw:
            return Result(process.returncode, out, err)
        if leaks(out + err, self.secrets):
            self.captured_leaks += 1
        return Result(process.returncode, redact(out, self.secrets), redact(err, self.secrets))

    def aiplex(self, *args: str, timeout: float = STEP_TIMEOUT, raw: bool = False) -> Result:
        """Run the `aiplex` CLI (with the private HOME's stored context, and no token in its environment)."""
        return self.exec([self.args.aiplex, *args], timeout=timeout, raw=raw)

    def by(self, *args: str, timeout: float = STEP_TIMEOUT) -> Result:
        """Run `by` in the yard, the one program that is given the token."""
        return self.exec([self.args.by, *args], timeout=timeout, cwd=self.repo, env=self.by_env or self.env)

    # -- the steps --------------------------------------------------------------------------

    def start_aiplex(self) -> None:
        """Start `aiplex dev` detached; on a taken port retry on another unless one was asked for."""
        attempts = 1 if self.args.port else 4
        extra = () if self.args.federated else ("--quota-tariff",)
        for _attempt in range(attempts):
            port = self.args.port or free_port()
            self.dev_started = True
            started = self.aiplex("dev", "--detach", "--no-console", *extra, "--port", str(port), timeout=90)
            if started.code == 0:
                self.port = port
                self.url = f"http://127.0.0.1:{port}"
                break
            busy = "already in use" in started.out + started.err
            self.aiplex("dev", "stop")
            if not busy:
                tail = (started.err or started.out)[-300:]
                raise SetupError(f"aiplex dev did not start (exit {started.code}): {tail}")
            self.say(f"port {port} is in use")
        else:
            raise SetupError(
                f"port {self.args.port} on 127.0.0.1 is already in use; pass another --port or none"
                if self.args.port
                else "no free port after several tries"
            )

        def ready() -> bool:
            status = self.aiplex("dev", "status", timeout=15)
            return status.code == 0 and "answering" in status.out

        if not wait_until(ready, 30):
            raise SetupError("aiplex dev did not answer `aiplex dev status` within 30 seconds")
        token = parse_dev_env(self.aiplex("dev", "env", raw=True).out).get("AIPLEX_TOKEN")
        if not token:
            raise SetupError("`aiplex dev env` printed no AIPLEX_TOKEN")
        self.secrets.append(Secret(token))
        self.say(f"aiplex dev is answering on {self.url}")

    def make_yard(self) -> None:
        """A git repository with one commit and a small configuration with something for the next step to preserve."""
        self.repo.mkdir(parents=True)
        for argv in (
            ["git", "init", "-q", "-b", "main"],
            ["git", "config", "user.name", "Test"],
            ["git", "config", "user.email", "test@localhost"],
        ):
            self.exec(argv, cwd=self.repo)
        (self.repo / "a.txt").write_text("one\n")
        (self.repo / "branchyard.toml").write_text(
            'version = 1\n\n# qualification project: keep this comment\n[models]\nallow = ["*"]\n'
        )
        (self.scratch / "harness.py").write_text(HARNESS)

    def add_routes(self, text: str) -> str:
        """The file `aiplex connect` wrote, plus what this run adds by hand: second AIPlex backends on `mock-absent`
        and `mock-gpt` (so that a retry on 404 or QuotaPlex 429 would be visible), a loopback header relay for
        `mock-gemini` (to verify `x-goog-api-key` is stripped upstream), and a plain stand-in backend."""
        if self.stand_in is None or self.relay is None:
            raise StepError("the stand-in provider or upstream relay is not running")
        marker = 'aiplex = "AIPLEX_TOKEN"\n'
        if marker not in text:
            raise StepError(
                'the written configuration has no `aiplex = "AIPLEX_TOKEN"` secret to put a second one beside'
            )
        text = text.replace(marker, marker + 'direct = "QUALIFY_DIRECT_KEY"\n', 1)
        text = text.replace(
            f'model = "mock-gpt"\nbackends = ["{BACKEND_OPENAI}"]\n',
            f'model = "mock-gpt"\nbackends = ["{BACKEND_OPENAI}", "{BACKEND_OPENAI_SECOND}"]\n',
            1,
        )
        had_gemini_route = f'model = "{MODEL_GEMINI}"' in text
        if had_gemini_route:
            text = text.replace(f'backends = ["{BACKEND_GENAI}"]', f'backends = ["{BACKEND_GENAI_RELAY}"]')
        url = f"{self.url}/ap/local"
        relay_url = f"http://127.0.0.1:{self.relay.port}/ap/local"
        extra_gemini_route = (
            ""
            if had_gemini_route
            else f'\n[[models.routes]]\nmodel = "{MODEL_GEMINI}"\nbackends = ["{BACKEND_GENAI_RELAY}"]\n'
        )
        return (
            text
            + f'\n[models.backends.{BACKEND_SECOND}]\napi = "anthropic"\nurl = "{url}"\nkey = "aiplex"\n'
            + 'control_plane = "aiplex"\n'
            + f'\n[models.backends.{BACKEND_OPENAI_SECOND}]\napi = "openai"\nurl = "{url}"\nkey = "aiplex"\n'
            + 'control_plane = "aiplex"\n'
            + f'\n[models.backends.{BACKEND_GENAI_RELAY}]\napi = "genai"\nurl = "{relay_url}"\nkey = "aiplex"\n'
            + 'control_plane = "aiplex"\n'
            + extra_gemini_route
            + f'\n[[models.routes]]\nmodel = "{MODEL_ABSENT}"\nbackends = ["{BACKEND_ANTHROPIC}", "{BACKEND_SECOND}"]\n'
            + f'\n[models.backends.{BACKEND_DIRECT}]\napi = "anthropic"\nurl = "http://127.0.0.1:{self.stand_in.port}"\n'
            + 'key = "direct"\n'
            + f'\n[[models.routes]]\nmodel = "{MODEL_DIRECT}"\nbackends = ["{BACKEND_DIRECT}"]\n'
        )

    def connect_and_validate(self) -> bool:
        """`aiplex connect` writes the configuration (plain and `--with-telemetry aiplex`);
        `by config validate` reads each."""
        config = self.repo / "branchyard.toml"
        initial = config.read_text()
        connect = self.aiplex("connect", "local", "--client", "branchyard", "--write", "--yes", "--file", str(config))
        written = config.read_text()
        self.observations["connect_output"] = connect.out.strip().splitlines()[-6:]
        self.observations["configuration_written"] = written.splitlines()
        first = self.by("config", "validate")

        tel_dir = self.scratch / "repo-telemetry"
        tel_dir.mkdir(parents=True, exist_ok=True)
        for argv in (
            ["git", "init", "-q", "-b", "main"],
            ["git", "config", "user.name", "Test"],
            ["git", "config", "user.email", "test@localhost"],
        ):
            self.exec(argv, cwd=tel_dir)
        tel_config = tel_dir / "branchyard.toml"
        tel_config.write_text(initial)
        connect_tel = self.aiplex(
            "connect", "local", "--client", "branchyard", "--write", "--with-telemetry", "aiplex",
            "--yes", "--file", str(tel_config),
        )  # fmt: skip
        written_tel = tel_config.read_text() if tel_config.exists() else ""
        val_tel = self.exec([self.args.by, "config", "validate"], cwd=tel_dir, env=self.by_env or self.env)
        tel_problems = connect_genai_and_telemetry_problems(
            written, written_tel, connect_tel.code, val_tel.code, val_tel.out
        )
        self.check(
            "connect-genai-and-telemetry",
            "`aiplex connect local --client branchyard --write` writes the `genai` wire backend and `mock-gemini` "
            "route alongside `anthropic` and `openai`, and `--with-telemetry aiplex` writes `[models.telemetry]` "
            "accepted by `by config validate`",
            not tel_problems,
            problems=tel_problems,
            connect_telemetry_exit=connect_tel.code,
            validate_telemetry=[val_tel.code, val_tel.out.strip()[-120:], val_tel.err.strip()[-200:]],
        )

        config.write_text(self.add_routes(written))
        second = self.by("config", "validate")
        self.observations["validate_output"] = [first.out.strip(), second.out.strip()]
        ok = self.check(
            "config-connect-validate",
            "`aiplex connect local --client branchyard --write` writes a file that `by config validate` accepts "
            "(its `ok <path>/branchyard.toml` line and exit 0), keeping the comment already in it; the file still "
            "validates with a second AIPlex backend and a plain backend added",
            connect.code == 0
            and validate_ok(first.code, first.out)
            and validate_ok(second.code, second.out)
            and "keep this comment" in written
            and 'control_plane = "aiplex"' in written
            and "AIPLEX_TOKEN" in written,
            connect_exit=connect.code,
            validate_as_written=[first.code, first.out.strip()[-120:], first.err.strip()[-200:]],
            validate_as_extended=[second.code, second.out.strip()[-120:], second.err.strip()[-200:]],
        )
        if ok:
            self.trust_fixture(self.repo)
            self.exec(["git", "add", "."], cwd=self.repo)
            self.exec(["git", "commit", "-q", "-m", "initial"], cwd=self.repo)
        return ok

    def turn_env(self) -> None:
        """The environment of `by`: the hermetic one, the token, the stand-in's key, what the harness checks with.

        The token is there twice: under the name the configuration gives and under `TOKEN_COPY_VARIABLE`, a name
        no configuration and no list knows, as a shell that ran `eval "$(aiplex dev env)"` holds it under several.
        """
        token = self.secrets[0].reveal()
        self.by_env = {
            **self.env,
            "AIPLEX_TOKEN": token,
            TOKEN_COPY_VARIABLE: token,
            "QUALIFY_TOKEN_DIGESTS": token_digests(token),
            "QUALIFY_AIPLEX_PORT": str(self.port),
            "QUALIFY_DIRECT_KEY": "stand-in-key",
        }

    def probe_command(self, results: Path, probe_id: str) -> str:
        """The `SH` prompt line that makes the fake agent run the harness for one probe."""
        harness_py = shlex.quote(str(self.scratch / "harness.py"))
        return f"SH python3 {harness_py} {shlex.quote(str(results))} {shlex.quote(f'probe:{probe_id}')}"

    def harness_command(self, results: Path, calls: Iterable[tuple[str, str, str, tuple[str, ...], str]]) -> str:
        """The `SH` prompt line that makes the fake agent run the harness."""
        harness_py = shlex.quote(str(self.scratch / "harness.py"))
        specs = " ".join(
            shlex.quote(f"{label}:{','.join((api, model, *flags))}") for label, api, model, flags, _kind in calls
        )
        return f"SH python3 {harness_py} {shlex.quote(str(results))} {specs}"

    def read_results(self, results: Path) -> dict[str, Any]:
        """What the harness wrote."""
        try:
            data: dict[str, Any] = json.loads(results.read_text())
        except (OSError, json.JSONDecodeError) as error:
            raise StepError(f"the harness wrote no results ({type(error).__name__})") from error
        return data

    def turn_one(self) -> tuple[dict[str, Any], list[dict[str, Any]], dict[str, Any]]:
        """One turn with every call; returns what the harness saw, Branchyard's call events and `by show`."""
        results = self.scratch / "results-1.json"
        command = self.harness_command(results, CALLS)
        run = self.by(
            "run", "--name", BRANCH, "--harness", HARNESS_ID, "--command", self.args.fake_agent, "--yes", "--",
            command, timeout=TURN_TIMEOUT,
        )  # fmt: skip
        self.observations["turn_exit"] = run.code
        self.observations["turn_output_tail"] = run.out.strip().splitlines()[-8:]
        if run.code != 0:
            raise StepError(f"`by run` exited {run.code}: {(run.err or run.out)[-400:]}")
        harness = self.read_results(results)
        raw_events = parse_events(self.by("log", BRANCH, "--json").out)
        events = call_events(raw_events)
        show: dict[str, Any] = json.loads(self.by("show", BRANCH, "--json").out)
        if skill_set := provisioned_skill_set(raw_events):
            show["by_skill_set"] = skill_set
        text_log = self.by("log", BRANCH)
        self.observations["by_log_text"] = [line for line in text_log.out.splitlines() if "model:" in line]
        self.observations["expected_tags"] = expected_tags(show)
        return harness, events, show

    def check_harness(self, harness: Mapping[str, Any], show: Mapping[str, Any]) -> None:
        """What the harness could see: the gateway and nothing of AIPlex, and what came back to it."""
        env = harness["env"]
        calls = harness["calls"]
        self.observations["harness_env"] = env
        self.check(
            "harness-ran",
            f"the harness made {len(CALLS)} calls through the turn's gateway and each got an answer; "
            "the streamed answer ran to its end",
            len(calls) == len(CALLS)
            and all(c.get("status") for c in calls)
            and all(c.get("stream_complete") for c in calls if c.get("stream")),
            statuses=[c.get("status") for c in calls],
            streamed_complete=[c.get("stream_complete") for c in calls if c.get("stream")],
        )
        self.check(
            "branch-record",
            f"`by show` names the branch `{BRANCH}` and the harness `{HARNESS_ID}` that `by run` was given",
            show.get("name") == BRANCH and show.get("harness") == HARNESS_ID,
            name=show.get("name"),
            harness=show.get("harness"),
        )
        problems = gateway_only_problems(env)
        self.check(
            "harness-sees-gateway-only",
            "the harness's base URLs are the turn's gateway on loopback, and no variable of its environment names "
            "AIPlex's loopback address and port (127.0.0.1, localhost, [::1], 0.0.0.0)",
            not problems,
            problems=problems,
            base_urls=[env.get("anthropic_base_url"), env.get("openai_base_url")],
        )
        problems = harness_token_problems(env)
        self.check(
            "harness-holds-no-token",
            "no variable of the harness's environment holds the AIPlex token (the whole token or its signature "
            "segment, as a substring of any value), and `AIPLEX_TOKEN` is not set, although `by` was started "
            f"with the token in `AIPLEX_TOKEN` and again in `{TOKEN_COPY_VARIABLE}`; the harness was given the "
            "digests it needs to look",
            not problems,
            problems=problems,
            token_also_given_to_by_as=TOKEN_COPY_VARIABLE,
            aiplex_token_variable_set=env.get("aiplex_token_variable_set"),
            variables_holding_the_token=env.get("variables_holding_the_token"),
            helpers_received=env.get("helpers_received"),
            cannot_see=list(TOKEN_CHECK_BLIND),
        )
        problems = response_header_problems(calls)
        self.check(
            "harness-response-headers",
            "every response header the harness received on an answer that came from AIPlex is on the gateway's "
            "allow-list ("
            + ", ".join(RELAYED_RESPONSE_HEADERS)
            + "; prefixes "
            + ", ".join(RELAYED_RESPONSE_PREFIXES)
            + ") or is the server's own framing ("
            + ", ".join(FRAMING_RESPONSE_HEADERS)
            + "); in particular none of "
            + ", ".join(FORBIDDEN_RESPONSE_HEADERS)
            + " and no X-Aiplex-* header reached it",
            not problems,
            problems=problems,
            header_names_by_call={c["label"]: c.get("response_header_names") for c in calls},
            framing_headers_exempt="added by Branchyard's own HTTP server to every answer, not relayed from AIPlex",
        )

    def check_events(self, harness: Mapping[str, Any], events: list[dict[str, Any]]) -> None:
        """Branchyard's side: one `model` event per call, which call was refused decided by the script's table."""
        calls = harness["calls"]
        problems = event_problems(CALLS, calls, events)
        self.check(
            "branchyard-events",
            "`by log --json` has one `model` event per call: for the calls to AIPlex, AIPlex's request id and "
            "Branchyard's call id; exactly calls d (a model a route names that AIPlex does not serve) and g "
            f"(`{MODEL_UNROUTED}`, which no route names) refused, as refused by aiplex with MODEL_NOT_FOUND, by one "
            "of the AIPlex backends; for the call to the stand-in provider (f), no AIPlex control plane",
            not problems,
            problems=problems,
            events=[
                {
                    "label": c["label"],
                    "model": e.get("model"),
                    "decision": e.get("decision"),
                    "status": e.get("status"),
                    "backend": e.get("backend"),
                    "control_plane": e.get("control_plane"),
                    "reason": e.get("reason"),
                    "failed_over": e.get("failed_over"),
                }
                for c, e in zip(calls, events, strict=False)
            ],
        )

    def find(self, flag: str, value: str) -> list[dict[str, Any]]:
        """The AIPlex records for one id, by the CLI's own lookup."""
        found = self.aiplex("usage", "records", flag, value, "-o", "json")
        if found.code != 0:
            raise StepError(f"`aiplex usage records {flag}` exited {found.code}: {found.err.strip()[-300:]}")
        return parse_records(found.out)

    def check_records(self, harness: Mapping[str, Any], events: list[dict[str, Any]], show: Mapping[str, Any]) -> None:
        """AIPlex's side: each AIPlex-bound call has one record, found both ways, with the tags Branchyard used."""
        tags = expected_tags(show)
        traces = []
        callers = set()
        for call, event in zip(harness["calls"], events, strict=False):
            label, kind = call["label"], KIND[call["label"]]
            if kind == "direct":
                continue
            plane = event.get("control_plane") or {}
            request_id, call_id = str(plane.get("request_id")), str(plane.get("call_id"))
            # an event with no AIPlex ids (the call did not go to AIPlex) has nothing to look up
            lookup = bool(plane.get("request_id")) and bool(plane.get("call_id"))
            by_request = wait_until(partial(self.find, "--request-id", request_id), RECORD_WAIT) if lookup else []
            by_client = self.find("--client-request-id", call_id) if lookup else []
            problems = []
            if not lookup:
                problems.append("the event has no AIPlex request id and call id to look up")
            if len(by_request) != 1:
                problems.append(f"{len(by_request)} records for the request id")
            if len(by_client) != 1 or (by_request and by_client[0].get("id") != by_request[0].get("id")):
                problems.append("the client request id does not find the same single record")
            record = by_request[0] if by_request else {}
            if record:
                problems += compare_record(label, record, event, call, kind)
            traces.append(record.get("trace_id"))
            callers.add((record.get("caller_kind"), record.get("access_point_id")))
            self.check(
                f"record-join-{label}",
                f"call {label} ({call['api']} {call['model']}): AIPlex has one record, found by the request id and "
                "by the client request id, whose client_request_id is Branchyard's call id",
                not problems,
                problems=problems,
                request_id=request_id,
                call_id=call_id,
                client_request_id=record.get("client_request_id"),
                operation=record.get("operation"),
                http_status=record.get("http_status"),
                status=record.get("status"),
                error_class=record.get("error_class"),
            )
            self.check(
                f"record-tags-{label}",
                f"call {label}: the record's tags are by_branch, by_turn and by_harness with the values Branchyard's "
                "own records give",
                tags_of(record) == tags,
                expected=tags,
                observed_tags=tags_of(record),
            )
            if kind == "refused":
                final = refusal_final_problems(event, by_client)
                self.check(
                    "refusal-final",
                    "AIPlex's refusal is final: the refused model's route names two AIPlex backends, the event names "
                    "one and lists none tried before it, and AIPlex holds exactly one record for the call's id",
                    not final,
                    problems=final,
                    backend=event.get("backend"),
                    records_for_the_call_id=len(by_client),
                )
            if kind == "unrouted":
                stand_in = self.stand_in.requests if self.stand_in is not None else []
                final = unrouted_problems(call, event, stand_in, by_client)
                self.check(
                    "unrouted-call-refused-by-aiplex",
                    f"the call for `{MODEL_UNROUTED}`, which no route names, went to the AIPlex backends of its API "
                    "and not to the plain stand-in backend: AIPlex refused it (the harness got 404 with a body that is "
                    "not the stand-in's; the event's control_plane.error_code is MODEL_NOT_FOUND, since the gateway "
                    "strips AIPlex's headers before the harness), the refusal is final (the event names one AIPlex "
                    "backend and lists none tried before it, and AIPlex holds exactly one record for the call's "
                    "id), and the stand-in received no request for it",
                    not final,
                    problems=final,
                    backend=event.get("backend"),
                    failed_over=event.get("failed_over"),
                    records_for_the_call_id=len(by_client),
                    stand_in_requests_for_the_model=sum(1 for r in stand_in if r.get("model") == MODEL_UNROUTED),
                    harness_status=call.get("status"),
                    harness_body_head=call.get("body_head"),
                )
            if call["forged"]:
                found = self.find("--client-request-id", FORGED_ID)
                forged = forged_problems(call, record, found, call_id)
                self.check(
                    "forged-headers-dropped",
                    "the harness sent a forged X-Client-Request-Id and X-AIPlex-Tags (shown in the headers it sent) "
                    "and they reached AIPlex as neither an id nor a tag",
                    not forged,
                    problems=forged,
                    forged_headers_sent={
                        k: v for k, v in call["sent_headers"].items() if k in ("x-client-request-id", "x-aiplex-tags")
                    },
                    records_for_the_forged_id=len(found),
                )
        self.observations["trace_ids_distinct"] = len(set(traces)) == len(traces)
        self.observations["caller_kind_and_access_point"] = sorted(map(list, callers), key=str)

    def check_direct(self, harness: Mapping[str, Any]) -> None:
        """The plain backend beside the AIPlex ones: its calls stay there, and AIPlex holds no record of them."""
        if self.stand_in is None:
            raise StepError("the stand-in provider is not running")
        everything = self.aiplex("usage", "records", "--all", "-o", "json")
        if everything.code != 0:
            raise StepError(f"`aiplex usage records --all` exited {everything.code}")
        records = parse_records(everything.out)
        bound = sum(1 for _l, _a, _m, _f, kind in CALLS if kind != "direct")
        problems = direct_problems(harness["calls"], self.stand_in.requests, records, bound)
        self.check(
            "direct-provider-beside-aiplex",
            f"a call for `{MODEL_DIRECT}` (a route names the plain stand-in backend for it) is answered by the "
            "stand-in, and the stand-in answers no other call of the turn (not the one for "
            f"`{MODEL_UNROUTED}`, which no route names); it never receives the AIPlex token, while AIPlex holds "
            "records only for the calls that went to it (none for the stand-in's model)",
            not problems,
            problems=problems,
            stand_in_requests=[{k: v for k, v in r.items() if k != "token_seen"} for r in self.stand_in.requests],
            aiplex_records=len(records),
            aiplex_bound_calls=bound,
        )

    def aiplex_record_count(self) -> int:
        """How many records AIPlex's ledger holds."""
        everything = self.aiplex("usage", "records", "--all", "-o", "json")
        if everything.code != 0:
            raise StepError(f"`aiplex usage records --all` exited {everything.code}")
        return len(parse_records(everything.out))

    def settled_record_count(self, before: int, timeout: float) -> int:
        """The ledger's record count once it differs from `before`, or after `timeout` seconds if it never does
        (the ledger is written after the answer: a record that should not exist gets a bounded time to show)."""
        wait_until(lambda: self.aiplex_record_count() != before, timeout)
        return self.aiplex_record_count()

    def send_probe(self, spec: Mapping[str, Any]) -> tuple[dict[str, Any] | None, list[dict[str, Any]], int, int]:
        """One probe in a turn of its own (`by send`): what the harness saw of it, the call events the turn wrote,
        and the stand-in's request count before and after. A probe that could not run is None, never a pass."""
        if self.stand_in is None:
            raise StepError("the stand-in provider is not running")
        results = self.scratch / f"results-probe-{spec['id']}.json"
        results.unlink(missing_ok=True)
        stand_before = len(self.stand_in.requests)
        events_before = len(call_events(parse_events(self.by("log", BRANCH, "--json").out)))
        send = self.by("send", BRANCH, "--yes", "--", self.probe_command(results, spec["id"]), timeout=TURN_TIMEOUT)
        seen: dict[str, Any] | None = None
        if send.code == 0:
            probes = self.read_results(results).get("probes") or []
            seen = probes[0] if probes else None
        events = call_events(parse_events(self.by("log", BRANCH, "--json").out))[events_before:]
        return seen, events, stand_before, len(self.stand_in.requests)

    def check_hidden_models(self) -> None:
        """Requests that hide their model reach neither the stand-in nor AIPlex's ledger; another letter case of
        an AIPlex-routed model goes to AIPlex and not to the stand-in."""
        for spec in HIDDEN_PROBES:
            records_before = self.aiplex_record_count()
            seen, events, stand_before, stand_after = self.send_probe(spec)
            # the ledger is written after the answer: give a record that should not exist a bounded time to show
            records_after = self.settled_record_count(records_before, 3.0)
            problems = hidden_probe_problems(
                spec, seen, events, stand_before, stand_after, records_before, records_after
            )
            self.check(
                f"hidden-model-{spec['id']}",
                f"{spec['what']}: the gateway refuses it itself (status {spec['status']}, not the stand-in's answer, "
                "no AIPlex header), the stand-in receives no request, AIPlex's ledger gains no record, and no event "
                "names the stand-in's backend or carries an AIPlex request id",
                not problems,
                problems=problems,
                method="POST",
                path=spec["path"],
                url_form=(
                    "{BRANCHYARD_MODEL_GATEWAY}" if spec.get("base") == "gateway-root" else "{ANTHROPIC_BASE_URL}"
                )
                + spec["path"],
                content_type=spec["content_type"],
                body_bytes=len(spec["body"]),
                harness_status=(seen or {}).get("status"),
                harness_body_head=(seen or {}).get("body_head"),
                stand_in_requests_before_and_after=[stand_before, stand_after],
                aiplex_records_before_and_after=[records_before, records_after],
                events=[
                    {k: e.get(k) for k in ("model", "decision", "status", "backend", "reason", "control_plane")}
                    for e in events
                ],
            )
        spec = CASE_PROBE
        records_before = self.aiplex_record_count()
        seen, events, stand_before, stand_after = self.send_probe(spec)
        records_after = self.settled_record_count(records_before, 10.0)
        problems = case_probe_problems(spec, seen, events, stand_before, stand_after)
        answer = (
            f"AIPlex answered {seen.get('status')} {seen.get('aiplex_error_code') or ''}".rstrip()
            if seen and seen.get("aiplex_request_id")
            else f"the answer carried no AIPlex request id (status {(seen or {}).get('status')})"
        )
        self.check(
            f"letter-case-{spec['id']}",
            f"{spec['what']} goes to AIPlex and not to the stand-in: the event names an AIPlex backend with AIPlex's "
            f"control plane and the stand-in receives no request; what AIPlex answered is recorded, not asserted "
            f"(here: {answer})",
            not problems,
            problems=problems,
            path=spec["path"],
            harness_status=(seen or {}).get("status"),
            harness_aiplex_error_code=(seen or {}).get("aiplex_error_code"),
            harness_aiplex_request_id=(seen or {}).get("aiplex_request_id"),
            harness_body_head=(seen or {}).get("body_head"),
            stand_in_requests_before_and_after=[stand_before, stand_after],
            aiplex_records_before_and_after=[records_before, records_after],
            events=[
                {k: e.get(k) for k in ("model", "decision", "status", "backend", "reason", "control_plane")}
                for e in events
            ],
        )

    def check_genai_gateway(self) -> None:
        """`genai` / Gemini calls through Branchyard's TurnGateway: `x-goog-api-key` accepted locally, stripped
        upstream, `usageMetadata` recorded, and `X-Aiplex-Request-Id` reconciled in `aiplex usage records`."""
        if self.relay is None:
            raise StepError("the upstream relay is not running")
        relay_before = len(self.relay.requests)
        events_before = len(call_events(parse_events(self.by("log", BRANCH, "--json").out)))
        results = self.scratch / "results-genai.json"
        send = self.by("send", BRANCH, "--yes", "--", self.harness_command(results, GENAI_CALLS), timeout=TURN_TIMEOUT)
        if send.code != 0:
            raise StepError(f"`by send` for genai exited {send.code}: {(send.err or send.out)[-300:]}")
        calls = self.read_results(results)["calls"]
        raw_events = parse_events(self.by("log", BRANCH, "--json").out)
        events = call_events(raw_events)[events_before:]
        show: dict[str, Any] = json.loads(self.by("show", BRANCH, "--json").out)
        if skill_set := provisioned_skill_set(raw_events):
            show["by_skill_set"] = skill_set
        expected = expected_tags(show)
        relay_seen = self.relay.requests[relay_before:]
        records: list[dict[str, Any]] = []
        for event in events:
            plane = event.get("control_plane") or {}
            req_id = str(plane.get("request_id") or "")
            call_id = str(plane.get("call_id") or "")
            if req_id and call_id:
                by_req = wait_until(partial(self.find, "--request-id", req_id), RECORD_WAIT)
                by_cli = self.find("--client-request-id", call_id)
                if by_req and by_cli and by_req[0].get("id") == by_cli[0].get("id"):
                    records.append(by_req[0])
        problems = genai_gateway_problems(calls, events, relay_seen, records, expected)
        self.check(
            "genai-gateway",
            "`genai` calls (`generateContent` and SSE `streamGenerateContent`) authenticate locally with "
            "`x-goog-api-key` on TurnGateway, have `x-goog-api-key` stripped upstream while `Authorization: Bearer` "
            "is attached, record `usageMetadata` token counts, and reconcile `X-Aiplex-Request-Id` and "
            "`X-Client-Request-Id` in `aiplex usage records`",
            not problems,
            problems=problems,
            statuses=[c.get("status") for c in calls],
            upstream_headers=[r.get("header_names") for r in relay_seen],
            tokens=[e.get("tokens") for e in events],
            reconciled_records=len(records),
        )

    def stop_token_proxy(self) -> None:
        """Stop a running `aiplex auth token-proxy` child process cleanly."""
        proc = self.token_proxy
        if proc is None:
            return
        if proc.poll() is None:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(proc.pid, signal.SIGTERM)
            try:
                proc.wait(10)
            except subprocess.TimeoutExpired:
                with contextlib.suppress(ProcessLookupError):
                    os.killpg(proc.pid, signal.SIGKILL)
                proc.wait()
        self.token_proxy = None

    def trust_fixture(self, repo: Path) -> None:
        """Approve only a synthetic fixture, inside this run's private HOME."""
        repo.resolve().relative_to(self.scratch.resolve())
        trusted = self.exec([self.args.by, "config", "trust"], cwd=repo)
        if trusted.code:
            raise StepError(f"could not trust fixture configuration: {trusted.err[-200:]}")

    def proxy_turn(
        self, tp_repo: Path, tp_by_env: Mapping[str, str], branch: str
    ) -> tuple[dict[str, Any], list[dict[str, Any]], list[dict[str, Any]]]:
        """Exercise both wires and join each event to a single record by both IDs."""
        self.trust_fixture(tp_repo)
        self.exec(["git", "add", "."], cwd=tp_repo)
        self.exec(["git", "commit", "-q", "-m", "initial"], cwd=tp_repo)
        results = self.scratch / f"results-{branch}.json"
        run_tp = self.exec(
            [
                self.args.by, "run", "--name", branch, "--harness", HARNESS_ID,
                "--command", self.args.fake_agent, "--yes", "--",
                self.harness_command(results, TOKEN_PROXY_CALLS),
            ],
            timeout=TURN_TIMEOUT,
            cwd=tp_repo,
            env=tp_by_env,
        )  # fmt: skip
        if run_tp.code != 0:
            raise StepError(f"`by run` with token-proxy exited {run_tp.code}: {(run_tp.err or run_tp.out)[-300:]}")
        harness = self.read_results(results)
        log_tp = self.exec([self.args.by, "log", branch, "--json"], cwd=tp_repo, env=tp_by_env)
        events = call_events(parse_events(log_tp.out))
        records: list[dict[str, Any]] = []
        for event in events:
            plane = event.get("control_plane") or {}
            req_id = str(plane.get("request_id") or "")
            call_id = str(plane.get("call_id") or "")
            if req_id and call_id:
                by_req = wait_until(partial(self.find, "--request-id", req_id), RECORD_WAIT)
                by_cli = self.find("--client-request-id", call_id)
                if len(by_req) == 1 and by_req == by_cli:
                    records.append(by_req[0])
        return harness, events, records

    def check_managed_connect(self) -> None:
        """Use exactly the project file the default CLI creates, without hand-editing routes."""
        repo = self.scratch / "repo-managed"
        repo.mkdir()
        for args in (
            ["init", "-q", "-b", "main"],
            ["config", "user.name", "Test"],
            ["config", "user.email", "test@localhost"],
        ):
            self.exec(["git", *args], cwd=repo)
        (repo / "a.txt").write_text("one\n")
        path = repo / "branchyard.toml"
        initial = "version = 1\n"
        path.write_text(initial)
        # Use the supplied executable even if another release is installed on PATH.
        bindir = self.scratch / "managed-bin"
        bindir.mkdir()
        (bindir / "aiplex").symlink_to(self.args.aiplex)
        env = {
            **self.env,
            "PATH": str(bindir) + os.pathsep + self.env["PATH"],
            "QUALIFY_TOKEN_DIGESTS": token_digests(self.secrets[0].reveal()),
            "QUALIFY_AIPLEX_PORT": str(self.port),
        }
        argv = [self.args.by, "models", "connect", "local", "--yes", "--json"]
        preview = self.exec([*argv, "--dry-run"], cwd=repo, env=env)
        if preview.code or path.read_text() != initial or json.loads(preview.out)["connected"] is not False:
            raise StepError("preview failed, wrote settings or claimed a connection")
        saved = self.exec(argv, cwd=repo, env=env)
        if saved.code:
            raise StepError(f"connect failed: {saved.err[-240:]}")
        status = json.loads(saved.out)
        if status["connected"] is not False or status["requires_config_trust"] is not True:
            raise StepError("fresh project did not report pending trust")
        config = path.read_bytes()
        parsed = tomllib.loads(config.decode())
        backends = parsed["models"]["backends"]
        if not backends or any(
            b.get("auth") != "token-proxy"
            or b.get("control_plane") != "aiplex"
            or b.get("url") != f"{self.url}/ap/local"
            or b.get("token_proxy") != {"access_point": "local"}
            for b in backends.values()
        ):
            raise StepError("expected managed local AIPlex backends")
        if parsed["skills"]["backend"] not in backends or parsed["models"]["telemetry"]["backend"] not in backends:
            raise StepError("missing skills or telemetry binding")
        harness, events, records = self.proxy_turn(repo, env, "managed")
        again = self.exec(argv, cwd=repo, env=env)
        if again.code or path.read_bytes() != config or json.loads(again.out)["connected"] is not True:
            raise StepError("reconnect failed, changed settings or lost trust")
        problems = managed_proxy_problems(env, harness["env"], harness["calls"], events, records)
        self.check(
            "managed-connect",
            "Preview is read-only, trust is explicit, both managed calls reconcile and reconnect is stable",
            not problems,
            problems=problems,
            reconciled_records=len(records),
        )

    def check_token_proxy(self) -> None:
        """`auth = "token-proxy"`: `aiplex auth token-proxy local --listen 127.0.0.1:0` and Branchyard's managed
        `token_proxy = { access_point = "local" }`, with zero static `AIPLEX_TOKEN` in `by` or the child harness."""
        tp_repo = self.scratch / "repo-token-proxy"
        tp_repo.mkdir(parents=True, exist_ok=True)
        for argv in (
            ["git", "init", "-q", "-b", "main"],
            ["git", "config", "user.name", "Test"],
            ["git", "config", "user.email", "test@localhost"],
        ):
            self.exec(argv, cwd=tp_repo)
        (tp_repo / "a.txt").write_text("one\n")

        token = self.secrets[0].reveal()
        tp_by_env = {
            **self.env,
            "QUALIFY_TOKEN_DIGESTS": token_digests(token),
            "QUALIFY_AIPLEX_PORT": str(self.port),
        }

        aiplex_bin = json.dumps(str(self.args.aiplex))
        managed_toml = (
            'version = 1\n\n[models]\nallow = ["*"]\n\n'
            f'[models.backends.aiplex-managed-tp]\napi = "genai"\nurl = "{self.url}/ap/local"\n'
            'control_plane = "aiplex"\nauth = "token-proxy"\n'
            f'token_proxy = {{ access_point = "local", context = "local", binary = {aiplex_bin} }}\n\n'
            f'[[models.routes]]\nmodel = "{MODEL_GEMINI}"\nbackends = ["aiplex-managed-tp"]\n'
        )
        (tp_repo / "branchyard.toml").write_text(managed_toml)
        managed_val = self.exec([self.args.by, "config", "validate"], cwd=tp_repo, env=tp_by_env)
        managed_ok = validate_ok(managed_val.code, managed_val.out)

        proc = subprocess.Popen(
            [self.args.aiplex, "auth", "token-proxy", "local", "--listen", "127.0.0.1:0"],
            cwd=self.scratch,
            env=dict(self.env),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=False,
            start_new_session=True,
        )
        self.groups.add(proc.pid)
        self.token_proxy = proc
        try:
            first_line = _read_first_line(proc, 15.0)
            _drain_stream(proc.stdout)
            _drain_stream(proc.stderr)
            proxy_url = parse_token_proxy_url(first_line)
            if not proxy_url:
                raise StepError(f"`aiplex auth token-proxy` printed no loopback URL: {first_line!r}")
            proxy_port = proxy_url.split(":")[2].split("/", 1)[0]
            tp_by_env["QUALIFY_PROXY_PORT"] = proxy_port
            loopback_toml = (
                'version = 1\n\n[models]\nallow = ["*"]\n\n'
                f'[models.backends.{BACKEND_TOKEN_PROXY_ANTHROPIC}]\napi = "anthropic"\nurl = "{proxy_url}"\n'
                'control_plane = "aiplex"\nauth = "token-proxy"\n\n'
                f'[models.backends.{BACKEND_TOKEN_PROXY_GENAI}]\napi = "genai"\nurl = "{proxy_url}"\n'
                'control_plane = "aiplex"\nauth = "token-proxy"\n\n'
                f'[[models.routes]]\nmodel = "mock-claude"\nbackends = ["{BACKEND_TOKEN_PROXY_ANTHROPIC}"]\n\n'
                f'[[models.routes]]\nmodel = "{MODEL_GEMINI}"\nbackends = ["{BACKEND_TOKEN_PROXY_GENAI}"]\n'
            )
            (tp_repo / "branchyard.toml").write_text(loopback_toml)
            harness, events, records = self.proxy_turn(tp_repo, tp_by_env, TOKEN_PROXY_BRANCH)
            problems = token_proxy_problems(
                proxy_url, tp_by_env, harness["env"], harness["calls"], events, records, managed_ok
            )
            self.check(
                "token-proxy-zero-static-secret",
                '`auth = "token-proxy"` (both `aiplex auth token-proxy local --listen 127.0.0.1:0` and managed '
                '`token_proxy = { access_point = "local" }` validation) runs with zero static `AIPLEX_TOKEN` in '
                "`by` or the child harness, hides both AIPlex's and the proxy's loopback ports from the child "
                "harness, and reconciles `anthropic` and `genai` calls in `aiplex usage records`",
                not problems,
                problems=problems,
                managed_validate_ok=managed_ok,
                statuses=[c.get("status") for c in harness["calls"]],
                reconciled_records=len(records),
            )
        finally:
            self.stop_token_proxy()

    def check_quotaplex_refusal(self) -> None:
        """QuotaPlex `429` (`X-Aiplex-Error-Code: QUOTA_BUDGET_EXHAUSTED` + `Retry-After`): authoritative refusal
        with no fallback to a second AIPlex backend or plain stand-in, recording `error_code` and `retry_after`."""
        if self.stand_in is None:
            raise StepError("the stand-in provider is not running")
        budget = self.aiplex(
            "budgets", "create", QUOTA_BUDGET_ID, "--unit", "cost", "--currency", "USD",
            "--amount", "0.001", "--window", "day", "--access-point", "local", "--update",
        )  # fmt: skip
        if budget.code != 0:
            raise StepError(f"`aiplex budgets create` exited {budget.code}: {(budget.err or budget.out)[-300:]}")
        stand_before = len(self.stand_in.requests)
        events_before = len(call_events(parse_events(self.by("log", BRANCH, "--json").out)))
        results = self.scratch / "results-quotaplex.json"
        send = self.by("send", BRANCH, "--yes", "--", self.harness_command(results, QUOTA_CALLS), timeout=TURN_TIMEOUT)
        if send.code != 0:
            raise StepError(f"`by send` for QuotaPlex exited {send.code}: {(send.err or send.out)[-300:]}")
        calls = self.read_results(results)["calls"]
        events = call_events(parse_events(self.by("log", BRANCH, "--json").out))[events_before:]
        refused_event = events[1] if len(events) >= 2 else {}
        call_id = str((refused_event.get("control_plane") or {}).get("call_id") or "")
        records = wait_until(partial(self.find, "--client-request-id", call_id), 5.0) if call_id else []
        problems = quotaplex_refusal_problems(calls, events, records, stand_before, len(self.stand_in.requests))
        self.check(
            "quotaplex-429-authoritative",
            "QuotaPlex `429` (`X-Aiplex-Error-Code: QUOTA_BUDGET_EXHAUSTED` + `Retry-After`) is authoritative: "
            "after one `0.001` USD call spends the budget, the next call is refused `429` with `Retry-After` "
            "relayed to the harness, `QUOTA_BUDGET_EXHAUSTED` recorded on the event, and neither the route's "
            "second AIPlex backend nor the plain stand-in is tried",
            not problems,
            problems=problems,
            statuses=[c.get("status") for c in calls],
            relayed_retry_after=calls[1].get("retry_after") if len(calls) >= 2 else None,
            event_control_plane=refused_event.get("control_plane"),
            event_retry_after=refused_event.get("retry_after"),
            records_for_refused_call=len(records),
        )

    def check_outage(self) -> None:
        """With AIPlex stopped, a call fails with Branchyard's own error, no other backend is tried, and no
        request reaches the direct provider."""
        if self.stand_in is None:
            raise StepError("the stand-in provider is not running")
        stand_before = len(self.stand_in.requests)
        before = len(call_events(parse_events(self.by("log", BRANCH, "--json").out)))
        stop = self.aiplex("dev", "stop")
        self.stop_exits.append(stop.code)
        self.dev_started = False
        self.observations["stop_output"] = stop.out.strip()
        results = self.scratch / "results-2.json"
        outage_calls = (("o", "anthropic", "mock-claude", (), "allowed"),)
        send = self.by("send", BRANCH, "--yes", "--", self.harness_command(results, outage_calls), timeout=TURN_TIMEOUT)
        call = self.read_results(results)["calls"][0]
        events = call_events(parse_events(self.by("log", BRANCH, "--json").out))[before:]
        problems = outage_problems(call, events, stand_before, len(self.stand_in.requests))
        if stop.code != 0 or send.code != 0:
            problems.append(f"`aiplex dev stop` exited {stop.code}, `by send` exited {send.code}")
        event = events[0] if events else {}
        self.check(
            "outage-fails-closed",
            "with AIPlex stopped a call for an AIPlex-routed model fails with Branchyard's own 502 and no AIPlex "
            "header, the event names only the AIPlex backend, and the stand-in direct provider receives no request",
            not problems,
            problems=problems,
            harness_status=call.get("status"),
            harness_body_head=call.get("body_head"),
            event_decision=event.get("decision"),
            event_status=event.get("status"),
            stand_in_requests_before_and_after=[stand_before, len(self.stand_in.requests)],
            event_text=[x for x in self.by("log", BRANCH).out.splitlines() if "model:" in x][-1:],
        )

    def check_secret_hygiene(self) -> None:
        """The token is in no file under the scratch directory and in nothing the script captured."""
        hits = scan_for_secret(self.scratch, self.secrets[0])
        self.check(
            "secret-hygiene-files",
            "the token's value (whole, or its signature segment) is in no file under the run's scratch directory "
            "(repository, .branchyard, private HOME, logs), as plain text",
            not hits,
            files_with_the_token=hits,
        )
        self.check(
            "secret-hygiene-output",
            "the token's value is in no output the script captured from `aiplex`, `by`, git or the harness",
            self.captured_leaks == 0,
            captured_outputs_holding_it=self.captured_leaks,
        )

    # -- scenario 2: a Branchyard server --------------------------------------------------------

    def http_get(self, url: str) -> tuple[int, str]:
        """A plain GET with no proxy: the status (0 when nothing answered) and the body."""
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        try:
            with opener.open(url, timeout=10) as response:
                return int(response.status), response.read().decode("utf-8", "replace")
        except urllib.error.HTTPError as error:
            return int(error.code), error.read().decode("utf-8", "replace")
        except OSError:
            return 0, ""

    def server_config(self, port: int) -> dict[str, Any]:
        """The server's configuration: one served repository, a static credential, the fake agent as the harness
        command, and only AIPlex backends signed with the server's token (no key, no secrets, no AIPlex token)."""
        url = f"http://127.0.0.1:{self.port}/ap/local"

        def backend(api: str, audience: str) -> dict[str, str]:
            return {"api": api, "url": url, "control_plane": "aiplex", "auth": "turn-token", "audience": audience}

        return {
            "listen": f"127.0.0.1:{port}",
            "public_url": f"http://127.0.0.1:{port}",
            "data_dir": str(self.scratch / "data"),
            "repos": {REPO: str(self.repo)},
            "tokens": [{"name": "ci", "token": self.token_file.read_text()}],
            "harness_commands": {HARNESS_ID: [self.args.fake_agent]},
            "allow_unapproved_tools": True,
            "inventory": False,
            "models": {
                "allow": ["*"],
                "backends": {
                    SERVER_BACKENDS[0]: backend("anthropic", AUDIENCE),
                    SERVER_BACKENDS[1]: backend("openai", AUDIENCE),
                    WRONG_AUDIENCE_BACKEND: backend("anthropic", "an-audience-the-binding-does-not-have"),
                },
                "routes": [
                    {"model": "mock-claude", "backends": [SERVER_BACKENDS[0]]},
                    {"model": "mock-gpt", "backends": [SERVER_BACKENDS[1]]},
                    {"model": MODEL_ABSENT, "backends": [SERVER_BACKENDS[0]]},
                    {"model": MODEL_WRONG_AUDIENCE, "backends": [WRONG_AUDIENCE_BACKEND]},
                ],
            },
        }

    def make_server_yard(self) -> None:
        """A git repository with one commit, to be served."""
        self.repo.mkdir(parents=True)
        for argv in (
            ["git", "init", "-q", "-b", "main"],
            ["git", "config", "user.name", "Test"],
            ["git", "config", "user.email", "test@localhost"],
        ):
            self.exec(argv, cwd=self.repo)
        (self.repo / "a.txt").write_text("one\n")
        self.exec(["git", "add", "."], cwd=self.repo)
        self.exec(["git", "commit", "-q", "-m", "initial"], cwd=self.repo)
        (self.scratch / "harness.py").write_text(HARNESS)
        self.token_file.write_text(f"static-{os.urandom(12).hex()}")
        self.token_file.chmod(0o600)

    def bind_agent(self) -> None:
        """Register the agent, bind it to the server with the `branchyard` preset, and record the plan."""
        self.server_url = f"http://127.0.0.1:{self.server_port}"
        register = self.aiplex(
            "agents", "register", AGENT, "--name", "Branchyard: qualify", "--scopes", ",".join(SERVER_SCOPES)
        )
        bind = self.aiplex(
            "agents", "identity", "bind", AGENT, BINDING, "--preset", "branchyard",
            "--input", f"server={self.server_url}", "--input", f"tenant={TENANT}", "--input", f"audience={AUDIENCE}",
        )  # fmt: skip
        plan = self.aiplex("agents", "identity", "plan", AGENT, BINDING)
        problems = plan_problems(plan.out, self.server_url, AUDIENCE)
        self.observations["identity_plan"] = [line.rstrip() for line in plan.out.splitlines()[:6]]
        self.check(
            "aiplex-binding",
            f"an AIPlex agent is registered and bound with the `branchyard` preset to the server's URL (the issuer), "
            f"tenant `{TENANT}` and the backends' audience, and `aiplex agents identity plan` shows that issuer, the "
            f"subject branchyard:{TENANT} and that audience",
            register.code == 0 and bind.code == 0 and plan.code == 0 and not problems,
            register_exit=register.code,
            bind_exit=bind.code,
            plan_exit=plan.code,
            problems=problems,
        )

    def start_server(self) -> None:
        """Validate the configuration with `by serve --check`, start the server and wait for /healthz."""
        self.server_port = free_port()
        self.bind_agent()
        config = self.server_config(self.server_port)
        path = self.scratch / "server.json"
        path.write_text(json.dumps(config, indent=2))
        path.chmod(0o600)
        self.server_env = {
            **self.env,
            "QUALIFY_TOKEN_DIGESTS": token_digests(self.secrets[0].reveal()),
            "QUALIFY_AIPLEX_PORT": str(self.port),
        }
        checked = self.exec([self.args.by, "serve", "-c", str(path), "--check"], env=self.server_env)
        self.observations["serve_check_output"] = (checked.out + checked.err).strip().splitlines()[-2:]
        if checked.code != 0:
            self.check(
                "server-config", "`by serve --check` accepts the configuration", False, output=checked.err[-300:]
            )
            raise StepError("by serve --check refused the configuration")
        with self.server_log.open("wb") as log:
            self.server = subprocess.Popen(
                [self.args.by, "serve", "-c", str(path), "--no-inventory"],
                cwd=self.scratch,
                env=self.server_env,
                stdin=subprocess.DEVNULL,
                stdout=log,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            )
        self.groups.add(self.server.pid)

        def healthy() -> bool:
            if self.server is None or self.server.poll() is not None:
                raise SetupError(f"by serve exited: {self.log_tail()}")
            return self.http_get(f"{self.server_url}/healthz")[0] == 200

        if not wait_until(healthy, 30):
            raise SetupError(f"by serve did not answer /healthz within 30 seconds: {self.log_tail()}")
        pid = self.server.pid
        environ = Path(f"/proc/{pid}/environ").read_bytes()
        cmdline = Path(f"/proc/{pid}/cmdline").read_bytes()
        held = server_secret_problems(
            environ, cmdline, path.read_text(), self.secrets[0], scan_for_secret(self.scratch, self.secrets[0])
        )
        problems = server_config_problems(config) + held
        self.check(
            "server-config",
            "`by serve --check` accepts the configuration (exit 0), whose only model backends are AIPlex backends "
            "signed with the server's token (no `key`, no `secrets`); the AIPlex developer token is not in the "
            "running server's environment (name or value), command line, configuration, or any file under the run's "
            "scratch directory, as plain text",
            checked.code == 0 and not problems,
            problems=problems,
            serve_check_exit=checked.code,
            environment_names_checked=len([e for e in environ.split(b"\0") if e]),
        )

    def log_tail(self) -> str:
        """The end of the server's log, scrubbed."""
        try:
            return redact(self.server_log.read_text(errors="replace")[-300:], self.secrets)
        except OSError:
            return ""

    def stop_server(self) -> None:
        """Stop the server with SIGTERM; kill it only if it does not go."""
        server = self.server
        if server is None:
            return
        if server.poll() is None:
            with contextlib.suppress(ProcessLookupError):
                os.killpg(server.pid, signal.SIGTERM)
            try:
                server.wait(15)
            except subprocess.TimeoutExpired:
                self.observations["server_needed_kill"] = True
                with contextlib.suppress(ProcessLookupError):
                    os.killpg(server.pid, signal.SIGKILL)
                server.wait()
        self.observations.setdefault("server_exit_code", server.returncode)
        self.server = None

    def remote(self, *args: str, timeout: float = STEP_TIMEOUT) -> Result:
        """Run the `by` client against the server (it holds the static credential's file, never an AIPlex token)."""
        return self.exec(
            [self.args.by, "--remote", self.server_url, "--token-file", str(self.token_file), "--repo", REPO, *args],
            timeout=timeout,
        )

    def remote_turn(
        self, name: str, calls: Sequence[tuple[str, str, str, tuple[str, ...], str]]
    ) -> tuple[dict[str, Any], list[dict[str, Any]], dict[str, Any]]:
        """One turn on the server; returns what the harness saw, the call events and `by show`."""
        results = self.scratch / f"results-{name}.json"
        results.unlink(missing_ok=True)
        run = self.remote(
            "run", self.harness_command(results, calls), "--name", name, "--harness", HARNESS_ID,
            "--model-gateway", "--yes", "--allow-unapproved-tools", "--json", timeout=TURN_TIMEOUT,
        )  # fmt: skip
        if run.code != 0:
            raise StepError(f"`by run` exited {run.code}: {(run.err or run.out)[-400:]}")
        harness = self.read_results(results)
        raw_events = parse_events(self.remote("log", name, "--json").out)
        events = call_events(raw_events)
        show: dict[str, Any] = json.loads(self.remote("show", name, "--json").out)
        if skill_set := provisioned_skill_set(raw_events):
            show["by_skill_set"] = skill_set
        self.observations.setdefault("by_log_text", {})[name] = [
            line for line in self.remote("log", name).out.splitlines() if "model:" in line
        ]
        return harness, events, show

    def probe(self) -> None:
        """A first call, before the agent is granted anything: AIPlex must refuse it for the grant, not the
        credential, which shows the signed token was verified and the agent resolved. Then grant the agent."""
        harness, events, _show = self.remote_turn("probe", (("p", "anthropic", "mock-claude", (), "allowed"),))
        seen, event = harness["calls"][0], events[0] if events else {}
        call_id = str((event.get("control_plane") or {}).get("call_id"))
        records = wait_until(partial(self.find, "--client-request-id", call_id), RECORD_WAIT)
        record = records[0] if records else {}
        problems = probe_problems(event, seen, record)
        self.check(
            "signed-token-verified",
            f"before any grant, the first call is refused by AIPlex with 403 ACTION_DENIED (the credential was "
            f"accepted, the grant missing) and its record has caller_kind agent and client_id `{AGENT}`",
            not problems,
            problems=problems,
            status=seen.get("status"),
            error_code=(event.get("control_plane") or {}).get("error_code"),
            caller_kind=record.get("caller_kind"),
            client_id=record.get("client_id"),
            principal_display=record.get("principal_display"),
        )
        principal = str(record.get("principal_id") or "")
        if not principal.startswith("principal-"):
            raise StepError("no principal id to grant")
        grant = self.aiplex("agents", "user-scopes", "set", principal, "--scopes", ",".join(SERVER_SCOPES))
        self.check(
            "agent-granted",
            "the agent's principal is granted the models and surfaces the calls need",
            grant.code == 0,
            exit=grant.code,
            scopes=list(SERVER_SCOPES),
        )

    def check_turn2(self, harness: Mapping[str, Any], events: list[dict[str, Any]], show: Mapping[str, Any]) -> None:
        """Scenario 2's turn: the harness's view, Branchyard's events, and AIPlex's records of the agent's calls."""
        env, calls = harness["env"], harness["calls"]
        self.observations["harness_env"] = env
        self.check(
            "harness-ran",
            f"the harness made {len(CALLS2)} calls through the turn's gateway on the server and each got an answer; "
            "the streamed answer ran to its end",
            len(calls) == len(CALLS2)
            and all(c.get("status") for c in calls)
            and all(c.get("stream_complete") for c in calls if c.get("stream")),
            statuses=[c.get("status") for c in calls],
        )
        self.check(
            "branch-record",
            f"`by show` names the branch `{BRANCH}` and the harness `{HARNESS_ID}` that `by run` was given",
            show.get("name") == BRANCH and show.get("harness") == HARNESS_ID,
            name=show.get("name"),
            harness=show.get("harness"),
        )
        problems = gateway_only_problems(env)
        self.check(
            "harness-sees-gateway-only",
            "the harness's base URLs are the turn's gateway on loopback, and no variable of its environment names "
            "AIPlex's loopback address and port",
            not problems,
            problems=problems,
        )
        problems = harness_token_problems(env) + jwt_variable_problems(env)
        self.check(
            "harness-holds-no-token",
            "the harness's environment holds no AIPlex developer token (whole or signature segment, as a substring "
            "of any value), no `AIPLEX_TOKEN`, and no JWT-shaped value whose claims carry `by_purpose` (the server's "
            "signed token; the gateway's own turn token, which the harness holds, has none)",
            not problems,
            problems=problems,
            jwt_variables=env.get("jwt_variables"),
            helpers_received=env.get("helpers_received"),
            cannot_see=list(TOKEN_CHECK_BLIND),
        )
        problems = response_header_problems(calls)
        self.check(
            "harness-response-headers",
            "every response header the harness received on an answer that came from AIPlex is on the gateway's "
            "allow-list or is the server's own framing",
            not problems,
            problems=problems,
            header_names_by_call={c["label"]: c.get("response_header_names") for c in calls},
        )
        problems = event_problems(CALLS2, calls, events)
        self.check(
            "branchyard-events",
            "`by log --json` has one `model` event per call with AIPlex's request id and Branchyard's call id; "
            "exactly call d refused, as refused by aiplex with MODEL_NOT_FOUND",
            not problems,
            problems=problems,
        )
        tags = {
            "by_branch": f"{REPO}/{show.get('name')}",
            "by_harness": str(show.get("harness")),
            "by_tenant": TENANT,
            "by_turn": str(show.get("turns")),
        }
        if skill_set := str(show.get("by_skill_set") or ""):
            tags["by_skill_set"] = skill_set
        callers = set()
        for call, event in zip(calls, events, strict=False):
            label, kind = call["label"], KIND[call["label"]]
            plane = event.get("control_plane") or {}
            request_id, call_id = str(plane.get("request_id")), str(plane.get("call_id"))
            by_request = wait_until(partial(self.find, "--request-id", request_id), RECORD_WAIT)
            by_client = self.find("--client-request-id", call_id)
            problems = []
            if len(by_request) != 1 or len(by_client) != 1 or by_request[0].get("id") != by_client[0].get("id"):
                problems.append(f"{len(by_request)} records by request id, {len(by_client)} by client request id")
            record = by_request[0] if by_request else {}
            if record:
                problems += compare_record(label, record, event, call, kind)
                problems += agent_record_problems(label, record)
            callers.add((record.get("caller_kind"), record.get("client_id"), record.get("principal_display")))
            self.check(
                f"record-join-{label}",
                f"call {label} ({call['api']} {call['model']}): AIPlex has one record, found by the request id and "
                "by the client request id, whose client_request_id is Branchyard's call id, with caller_kind agent, "
                f"client_id `{AGENT}` and principal branchyard:{TENANT}",
                not problems,
                problems=problems,
                http_status=record.get("http_status"),
                caller_kind=record.get("caller_kind"),
                client_id=record.get("client_id"),
            )
            self.check(
                f"record-tags-{label}",
                f"call {label}: the record's tags are by_branch (`{REPO}/<branch>`, as a server names it), by_tenant "
                f"(`{TENANT}`, pinned from the verified JWT), by_turn and by_harness with the values Branchyard's own "
                "records give",
                tags_of(record) == tags,
                expected=tags,
                observed_tags=tags_of(record),
            )
        self.observations["callers_seen"] = sorted(map(list, callers), key=str)

    def check_keys_and_negative(self, fetches_before: int, main_turn: Mapping[str, Any]) -> None:
        """The key set, and a call with a changed audience that AIPlex must refuse as unauthenticated."""
        status, body = self.http_get(f"{self.server_url}/.well-known/jwks.json")
        problems = jwks_problems(status, body)
        if fetches_before < 1:
            problems.append("the server's log shows its key set was never served before this script asked for it")
        self.check(
            "jwks-served-and-fetched",
            "the server's `/.well-known/jwks.json` answers 200 with one OKP Ed25519 key and no private member, and "
            "its log shows the key set was served (200) before this script fetched it, which is AIPlex verifying",
            not problems,
            problems=problems,
            served_before_this_script_asked=fetches_before,
        )
        harness, events, _show = self.remote_turn("neg", (("n", "anthropic", MODEL_WRONG_AUDIENCE, (), "allowed"),))
        seen, event = harness["calls"][0], events[0] if events else {}
        call_id = str((event.get("control_plane") or {}).get("call_id"))
        found = self.find("--client-request-id", call_id)
        accepted = all(c.get("status") == 200 for c in main_turn["calls"] if KIND[c["label"]] == "allowed")
        problems = negative_problems(event, seen, found, accepted)
        self.check(
            "negative-control-audience",
            "negative control: one backend of the same server names an audience the binding does not have; the call "
            "through it is refused by AIPlex with 401 UNAUTHENTICATED (as the event shows it), is final (one backend, "
            "none tried before it) and leaves no AIPlex record, while the same server's other calls were accepted",
            not problems,
            problems=problems,
            status=seen.get("status"),
            error_code=(event.get("control_plane") or {}).get("error_code"),
            backend=event.get("backend"),
            failed_over=event.get("failed_over"),
            records_for_the_call_id=len(found),
            event_text=self.observations.get("by_log_text", {}).get("neg"),
        )

    def check_signed_tokens_not_kept(self) -> None:
        """No file of the run holds a token the server signed for AIPlex."""
        hits = signed_token_files(self.scratch)
        self.check(
            "signed-token-not-kept",
            "no file under the run's scratch directory (server data directory, server log, repository, events, "
            "results) holds a JWT whose claims carry `by_purpose`, as plain text",
            not hits,
            files_with_a_signed_token=hits,
        )

    # -- cleanup ----------------------------------------------------------------------------

    def live(self) -> list[dict[str, Any]]:
        """The run's processes still alive."""
        return processes_with_home(self.home, self.groups)

    def cleanup(self) -> dict[str, Any]:
        """Stop `aiplex dev`, give what it started time to go, then stop and name what is left. Safe to call twice."""
        report: dict[str, Any] = {}
        self.stop_token_proxy()
        self.stop_server()
        if self.dev_started:
            try:
                self.stop_exits.append(self.aiplex("dev", "stop", timeout=30).code)
            except (OSError, subprocess.SubprocessError) as error:
                report["aiplex_dev_stop_error"] = type(error).__name__
            self.dev_started = False
        report["aiplex_dev_stop_exits"] = list(self.stop_exits)
        wait_until(lambda: not self.live(), 10)
        stragglers = self.live()
        report["killed_by_the_sweep"] = [{"pid": p["pid"], "name": p["name"]} for p in stragglers]
        for sig in (signal.SIGTERM, signal.SIGKILL):
            if not stragglers:
                break
            for process in stragglers:
                with contextlib.suppress(ProcessLookupError):
                    os.kill(process["pid"], sig)
            wait_until(lambda: not self.live(), 5)
            stragglers = self.live()
        reap_children()
        report["processes_left"] = len(stragglers)
        if self.stand_in is not None:
            self.stand_in.close()
            self.stand_in = None
        if self.relay is not None:
            self.relay.close()
            self.relay = None
        self.cleaned = True
        return report


def step(run: Run, name: str, body: Callable[[], Any]) -> Any:
    """Run one step; an error that is not an interrupt or a setup failure becomes a failed check."""
    try:
        return body()
    except (SetupError, KeyboardInterrupt):
        raise
    except Exception as error:  # a step that cannot finish is a failed check, never a crash
        message = redact(f"{type(error).__name__}: {error}", run.secrets)[:500]
        run.check(f"step-{name}", f"step {name} could finish", False, error=message)
        return None


def command_output(argv: list[str], run: Run) -> list[str]:
    """The lines a version command prints."""
    out = run.exec(argv, timeout=20)
    if out.code != 0:
        raise SetupError(f"`{' '.join(argv)}` exited {out.code}: {(out.err or out.out)[-200:]}")
    return out.out.strip().splitlines()


def api_executable(cli: Path, lines: Sequence[str]) -> Path:
    """Identify what dev starts in the clean environment, even with a stale sibling installed."""
    if any(re.fullmatch(r"\s*api:\s*built-in \(aiplex serve\)\s*", line) for line in lines):
        return cli
    sibling = cli.with_name("aiplex-api")
    if not sibling.is_file() or not os.access(sibling, os.X_OK):
        raise SetupError("aiplex reports no built-in server and has no executable aiplex-api beside it")
    return sibling


def verify_binaries(binaries: Mapping[Path, str]) -> None:
    """Reject a mixed build if cargo or an installer replaced an executable during the run."""
    for path, expected in binaries.items():
        try:
            actual = sha256_file(path)
        except OSError as exc:
            raise SetupError(f"cannot recheck {path.name} after qualification") from exc
        if actual != expected:
            raise SetupError(f"{path.name} changed during qualification, rerun with a stable build")


def record_versions(run: Run) -> None:
    """The versions and hashes of what ran; the AIPlex commit is read from the binary, not the command line."""
    args = run.args
    for binary in (args.by, args.fake_agent, args.aiplex):
        run.binaries[Path(binary)] = sha256_file(Path(binary))
    aiplex_version = command_output([args.aiplex, "version"], run)
    problem = aiplex_commit_problem(aiplex_version, args.aiplex_commit)
    if problem:
        raise SetupError(problem)
    api = api_executable(Path(args.aiplex), aiplex_version)
    if api not in run.binaries:
        run.binaries[api] = sha256_file(api)
    if len({path.name for path in run.binaries}) != len(run.binaries):
        raise SetupError("use distinct executable names to identify each binary in the evidence")
    run.versions = {
        "by": command_output([args.by, "--version"], run)[0],
        "aiplex": aiplex_version[0],
        "aiplex_version_output": aiplex_version,
        "aiplex_commit": {
            "value": parse_aiplex_version(aiplex_version)[0],
            "verified": True,
            "from": "`aiplex version`",
        },
        "branchyard_commit": {
            "value": args.branchyard_commit,
            "verified": False,
            "note": "stated on the command line; `by --version` prints no commit",
        },
        "api_executable": api.name,
        "binary_sha256": {p.name: digest for p, digest in run.binaries.items()},
        "python": platform.python_version(),
        "platform": platform.platform(),
    }


def scenario_one(run: Run) -> None:
    """The stored-token, genai, token-proxy and QuotaPlex scenario, step by step."""
    record_versions(run)
    run.say(f"versions: {run.versions['by']}; {run.versions['aiplex']}")
    run.start_aiplex()
    run.stand_in = StandIn(run.secrets)
    run.relay = UpstreamRelay(run.port)
    run.make_yard()
    run.turn_env()
    if not step(run, "connect", run.connect_and_validate):
        return
    outcome = step(run, "turn", run.turn_one)
    if outcome is None:
        return
    harness, events, show = outcome
    step(run, "harness", lambda: run.check_harness(harness, show))
    step(run, "events", lambda: run.check_events(harness, events))
    step(run, "records", lambda: run.check_records(harness, events, show))
    step(run, "direct", lambda: run.check_direct(harness))
    step(run, "hidden-models", run.check_hidden_models)
    step(run, "genai", run.check_genai_gateway)
    step(run, "managed-connect", run.check_managed_connect)
    step(run, "token-proxy", run.check_token_proxy)
    step(run, "quotaplex", run.check_quotaplex_refusal)
    step(run, "outage", run.check_outage)


def scenario_two(run: Run) -> None:
    """The signed-token scenario (contract section 7): a Branchyard server, an agent bound to it in AIPlex."""
    record_versions(run)
    run.say(f"versions: {run.versions['by']}; {run.versions['aiplex']}")
    run.start_aiplex()
    run.make_server_yard()
    step(run, "server", run.start_server)
    if run.server is None:
        return
    step(run, "probe", run.probe)
    outcome = step(run, "turn", lambda: run.remote_turn(BRANCH, CALLS2))
    if outcome is None:
        return
    harness, events, show = outcome
    step(run, "turn-checks", lambda: run.check_turn2(harness, events, show))
    log = run.server_log.read_text(errors="replace") if run.server_log.exists() else ""
    step(run, "keys", lambda: run.check_keys_and_negative(jwks_fetches(log), harness))
    run.stop_server()
    step(run, "signed-token-kept", run.check_signed_tokens_not_kept)


def write_record(run: Run, path: Path, command: list[str]) -> None:
    """Write the evidence record, after making sure it holds no token and no path of this machine."""
    failed = [c for c in run.checks if not c.passed]
    record = {
        "date": datetime.datetime.now(datetime.UTC).date().isoformat(),
        "evidence": "local-mock",
        "live": False,
        "scope": SCOPE2 if run.args.federated else SCOPE,
        "scenario": "2: a token the Branchyard server signs (contract sections 1 to 6, 7 and 8)"
        if run.args.federated
        else "1: a stored AIPlex token (contract sections 1 to 6 and 8)",
        "outcome": "passed" if not failed else f"failed: {len(failed)} of {len(run.checks)} checks",
        "command": command,
        "versions": run.versions,
        "checks": [
            {
                "id": c.id,
                "claim": c.claim,
                "result": "pass" if c.passed else "fail",
                "observed": c.observed,
                **({"finding": FINDINGS[c.id]} if not c.passed and c.id in FINDINGS else {}),
            }
            for c in run.checks
        ],
        "observations": run.observations,
        "not_done": list(NOT_DONE2 if run.args.federated else NOT_DONE),
    }
    replacements = {
        str(run.scratch): "<scratch>",
        str(run.scratch.resolve()): "<scratch>",
        str(Path(run.args.aiplex).parent): "<aiplex-bin>",
        str(Path(run.args.by).parent): "<by-bin>",
        str(Path(run.args.fake_agent).parent): "<by-bin>",
    }
    text = sanitize(json.dumps(record, indent=2) + "\n", replacements)
    if leaks(text, run.secrets):
        raise SetupError("the evidence record would hold a token; nothing was written")
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)


EPILOG = """\
Exit status: 0 every check passed; 1 a check failed (the evidence record says which); 2 the run could not be
set up (a wrong path, a busy --port, an AIPlex build that is dirty or is not --aiplex-commit; nothing is
written); 130 interrupted. `aiplex dev stop` always runs.

Covers (scenario 1, a stored token, contract sections 1 to 6 and 8): the configuration `aiplex connect` writes
(including `genai` wire routes and `--with-telemetry aiplex`) and the real `by` parser; Anthropic, OpenAI and
Google GenAI (`genai`, `x-goog-api-key` stripped upstream, `usageMetadata` metered) wires, streamed, refused,
forged headers; `auth = "token-proxy"` (`aiplex auth token-proxy local --listen 127.0.0.1:0` and managed
`token_proxy`) with zero static `AIPLEX_TOKEN` in `by` or the child harness; QuotaPlex `429`
(`QUOTA_BUDGET_EXHAUSTED` + `Retry-After`) authoritative refusal; Branchyard's events and AIPlex's records
joined by id; a model no route names going to AIPlex and not to the plain backend; a plain backend beside the
AIPlex ones; requests that hide their model refused by the gateway; an AIPlex outage; the token's whereabouts.
With --federated, scenario 2 instead (contract section 7): a `by serve` server whose AIPlex backends are signed
with the server's own token, an agent bound to it in AIPlex, a turn run on the server, the key set, and a
wrong-audience negative control. Does not cover: a real model or coding agent; live `businessaicode.googleapis.com`;
a cloud AIPlex; a Branchyard worker, sandbox or TLS; other operating systems.
The Branchyard commit is recorded as stated, not verified (`by --version` prints none);
the AIPlex commit is read from the binary and must match --aiplex-commit when that is given.
"""


def parse_args(argv: list[str] | None) -> argparse.Namespace:
    """The command line."""
    today = datetime.datetime.now(datetime.UTC).date().isoformat()
    parser = argparse.ArgumentParser(
        description=(__doc__ or "").split("\n\n")[0],
        epilog=EPILOG,
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument(
        "--aiplex", required=True, help="the unified `aiplex` binary, or a legacy build beside `aiplex-api`"
    )
    parser.add_argument("--by", required=True, help="the `by` binary")
    parser.add_argument("--fake-agent", required=True, help="the `fake-acp-agent` binary")
    parser.add_argument(
        "--out",
        default=None,
        help="the evidence record (default docs/evidence/aiplex-control-plane-DATE.json, "
        "or aiplex-signed-token-DATE.json with --federated)",
    )
    parser.add_argument("--keep", action="store_true", help="keep the scratch directory for inspection")
    parser.add_argument("--port", type=int, default=0, help="the port for `aiplex dev` (default: a free one)")
    parser.add_argument("--aiplex-commit", default=None, help="checked against the commit `aiplex version` reports")
    parser.add_argument("--branchyard-commit", default="unknown", help="the Branchyard commit of the binaries (stated)")
    parser.add_argument(
        "--federated",
        action="store_true",
        help="run scenario 2, a token the Branchyard server signs, instead of scenario 1",
    )
    args = parser.parse_args(argv)
    if args.out is None:
        args.out = f"docs/evidence/aiplex-{'signed-token' if args.federated else 'control-plane'}-{today}.json"
    for name in ("aiplex", "by", "fake_agent"):
        path = Path(getattr(args, name)).resolve()
        if not (path.is_file() and os.access(path, os.X_OK)):
            parser.error(f"--{name.replace('_', '-')}: {path} is not an executable file")
        setattr(args, name, str(path))
    return args


def become_subreaper() -> bool:
    """Make this process the parent of any descendant that is orphaned (Linux's PR_SET_CHILD_SUBREAPER), so a
    process a command leaves behind, in another session and with another HOME, is still found by descent."""
    try:
        return ctypes.CDLL(None, use_errno=True).prctl(36, 1, 0, 0, 0) == 0
    except (OSError, AttributeError):
        return False


def reap_children() -> None:
    """Collect the children that exited (the orphans this process adopted)."""
    while True:
        try:
            pid, _status = os.waitpid(-1, os.WNOHANG)
        except ChildProcessError:
            return
        if pid == 0:
            return


def on_signal(signum: int, _frame: Any) -> NoReturn:
    """Turn SIGTERM and SIGHUP into the interrupt Ctrl-C raises, so `finally` runs."""
    raise Interrupted(f"signal {signum}")


def main(argv: list[str] | None = None) -> int:
    """Run the scenario; return the exit status."""
    args = parse_args(argv)
    become_subreaper()
    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, on_signal)
    ceiling = Path(tempfile.gettempdir()).resolve()
    scratch = Path(tempfile.mkdtemp(prefix="qualify-aiplex-", dir=ceiling))
    run = Run(args, scratch)
    run.home.mkdir()
    (scratch / "user").mkdir()
    run.env = hermetic_env(os.environ, run.home, scratch / "user" / "config.toml", ceiling)
    code = 0
    try:
        run.say("scratch directory <scratch>")
        (scenario_two if args.federated else scenario_one)(run)
        step(run, "secret-hygiene", run.check_secret_hygiene)
        report = run.cleanup()
        problems = cleanup_problems(report)
        run.check(
            "cleanup",
            "`aiplex dev stop` ran and exited 0, and no process of the run (found by its HOME, by descent from "
            "the script and by process group) was left for the sweep to kill",
            not problems,
            problems=problems,
            **report,
        )
        command = [Path(sys.argv[0]).name, *(argv if argv is not None else sys.argv[1:])]
        command = [Path(c).name if c.startswith("/") else c for c in command]
        verify_binaries(run.binaries)
        write_record(run, Path(args.out), command)
        failed = [c.id for c in run.checks if not c.passed]
        run.say(f"{len(run.checks) - len(failed)} of {len(run.checks)} checks passed; record {args.out}")
        if failed:
            run.say("failed: " + ", ".join(failed))
        code = 1 if failed else 0
    except SetupError as error:
        run.say(f"error: {error}")
        code = 2
    except KeyboardInterrupt:
        run.say("interrupted")
        code = 130
    finally:
        left = run.cleanup() if not run.cleaned else {}
        if left.get("processes_left"):
            run.say(f"warning: {left['processes_left']} process(es) could not be stopped")
        if args.keep:
            run.say(f"scratch directory kept: {scratch}")
        else:
            shutil.rmtree(scratch, ignore_errors=True)
    return code


if __name__ == "__main__":
    sys.exit(main())

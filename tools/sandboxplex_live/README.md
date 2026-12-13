# Qualify SandboxPlex on a disposable Docker worker

Run from the Branchyard checkout root. Use an isolated, disposable Linux
worker with outbound Internet access blocked. Save the JSON records outside
the worker before discarding it. The tools create no cloud resources. They
need no model, provider login or API key.

| Command | What a pass establishes |
| --- | --- |
| `tools/qualify_sandboxplex.py` with the normal fixture arguments | Existing fast control-plane checks. Docker, the harness and optionally Kubernetes are simulated. |
| `tests/test_sandboxplex_rehearsal.py` with the explicit opt-in below | Two real scheduler processes, real expiry and two-stage recovery with simulated Docker and guest observations. |
| `tools/qualify_sandboxplex.py --check-live` | Local prerequisites only. No workload starts. |
| `tools/qualify_sandboxplex.py --live-disposable` | Real managed Docker, gVisor, host cgroups, the offline ACP probe and AIPlex receipts. |
| [Standalone provider checks](PROVIDERS.md) | Microsandbox on KVM or Agent Substrate on an existing disposable local lab. Managed admission refuses these providers. |

## Prepare the host

Use an exclusive Linux host with two or more available CPUs, at least 2 GiB
of memory and spare capacity for the Docker daemon, scheduler and issuer.
Use a trusted system Docker CLI, tar and Git on the system path, Python 3.11+
and local Branchyard 0.9.0 and AIPlex 1.2.0 executables. Verify release checksums
before running. Keep all other agents, workloads and credentials off this machine.

Docker must be accessible through `unix:///var/run/docker.sock`. Start with
an empty container inventory, including stopped containers. Use a rootful
Linux daemon with CPU quota and memory accounting enabled. Register gVisor
as `runsc` with an absolute executable path. The runner expects the gVisor
kernel suffix and readable host PID and cgroup v2 files, including CPU,
memory, swap and PID controllers. It accepts Docker cgroupfs or systemd
paths ending in the container ID or `docker-ID.scope`. Run on the host
with a synchronized clock. Docker Desktop and remote daemons cannot provide
these local observations.

Use the system Docker builder with the local image store. Preload the two
reviewed pins for a full Python 3.12 Bookworm image and Distribution registry
2, or bring a prebuilt qualification image. Each pin must already appear in
the corresponding local `RepoDigests`. A tag or image ID alone cannot establish
the registry identity.

## Run the checks

In Bash, put the verified binaries on PATH and create a new evidence directory.

```bash
set -euo pipefail
umask 077
export BY_BIN="$(command -v by)"
export AIPLEX_BIN="$(command -v aiplex)"
test -x "$BY_BIN" && test -x "$AIPLEX_BIN"
evidence="$(mktemp -d "$PWD/sandboxplex-evidence.XXXXXXXX")"
"$BY_BIN" --version
"$AIPLEX_BIN" version
python3 -m unittest discover -s tests -p 'test_sandboxplex_*.py'
```

The optional rehearsal needs Git and `/usr/bin/python3` but no Docker daemon.
It uses the native Docker fixture in a private directory. Ordinary CI leaves
this test skipped. The existing compatibility and extended commands are unchanged.

```bash
SANDBOXPLEX_REHEARSE=1 python3 tests/test_sandboxplex_rehearsal.py -v \
  > "$evidence/rehearsal.json"
```

To prepare the live guest, set `BASE` and `REGISTRY` to the approved preloaded
`repository@sha256:…` references. The helper copies only the Dockerfile and
guest program. It builds with networking off and temporarily serves a private
registry on a random IPv4 loopback port to obtain the guest's registry digest.
It removes that registry, its anonymous volume and the temporary base alias.
The guest image and build cache stay on the disposable worker. If the reviewed
guest already exists locally, set `IMAGE` to its full digest reference and
skip this block.

```bash
: "${BASE:?approved preloaded python:3.12-bookworm digest required}"
: "${REGISTRY:?approved preloaded registry:2 digest required}"
printf '%s\n' "$BASE" "$REGISTRY" > "$evidence/input-pins.txt"
IMAGE=$(python3 tools/sandboxplex_live/prepare_image.py --run-disposable \
  --base "$BASE" --registry "$REGISTRY")
```

The same image, CLI binaries and local daemon must survive both commands.
An existing evidence path fails before any workload starts.

```bash
printf '%s\n' "${IMAGE:?offline guest digest required}" > "$evidence/guest-pin.txt"
args=(--by "$BY_BIN" --aiplex "$AIPLEX_BIN" --image "$IMAGE")
python3 tools/qualify_sandboxplex.py "${args[@]}" --check-live \
  --out "$evidence/ready.json"
python3 tools/qualify_sandboxplex.py "${args[@]}" --live-disposable \
  --out "$evidence/managed.json"
```

## What the live runner measures

The runner starts a private loopback `aiplex dev` on a dynamically assigned
port. Each scheduler gets its own Git repository and service registry.
The scheduler receives a private token file outside both repositories and
the guest. The platform uses the Gemini CLI ACP profile with an explicit
offline command baked into the image. No Gemini executable is involved.

| Check | Required observations |
| --- | --- |
| Denials and concurrent admission | Reject `runc`, unrestricted networking, Microsandbox and Substrate. Require HTTP 403 without policy. Start two schedulers against one slot and enough CPU and memory for two. Require exactly one HTTP 429 and one guest responding to its own random challenge. |
| Isolation | Match the lease, pinned image, installed agent hash, Docker settings and guest kernel. Require UID/GID 1000, private anonymous volumes, no host bind, no privileges, a read-only root and Docker network `none`. Require loopback only and no route to IPv4, IPv6 or metadata. UDP route selection sends no datagram. |
| Credentials | Inspect the scheduler output, branch explanation and Docker configuration. The guest tests for the token file and Docker socket and checks for the full bearer and its signature by length and SHA-256 in ACP messages, readable process arguments and environment, and staged regular files. More than 128 MiB of staged files or 1 MiB of inbound ACP fails the scan. |
| CPU | Require one CPU in `cpu.max`. Run three busy processes for a bounded interval. Over at least three seconds and 20 periods require 0.65–1.10 CPU seconds per second, positive throttled time and throttling in at least one quarter of periods. |
| Memory | Require 1 GiB in `memory.max`, zero swap allowance and 256 PIDs. In a separate turn touch up to 1,280 MiB and require a failed turn plus positive deltas for `max`, `oom` and `oom_kill` in that container's host `memory.events`. An arbitrary crash fails the check. |
| Deadline | Kill and reap the scheduler after the ACP guest is running. Confirm that the orphan stays up, then exits cleanly near the original 45-second absolute deadline. Allow two seconds early for the entry script and two seconds late for observation. Reject OOM or another exit cause. |
| Interrupted cleanup | Verify another scheduler still gets HTTP 429 after owner death and after actual expiry. Run fresh GC with an absent token file. Require failed settlement, independent absence of the container and its three volumes, and another 429 with the same outstanding grant. |
| Restart and release | Restore the credential in a new GC process. Require reclamation of the same service, the original lease ID and generation in the branch, matching destruction receipt, empty outstanding list and a fresh successful allocation. This tests scheduler restart while the issuer stays up. |

A Docker event stream covers the entire run. Its create, start and destroy
events must identify exactly the four admitted containers, in order. Each
creation must follow reservation, each start must follow activation and
each destruction must precede settlement. A successful Docker listing must
also confirm absence after each turn. The final volume inventory must match the original even on failures. The live profile uses default anonymous
volumes. It does not qualify storage budgets, Kubernetes or delegated leases.

## Read the evidence

Require exit zero, `status: passed` and `live: true` together for the managed
run. The host record contains binary and image identities and versions.
The turn records include limits, guest observations, counter deltas,
timestamps, receipts and Docker event times. `ready` means preflight only.
Exit 2 indicates a setup error, 1 a failed run and 130 interruption.
After an error, read `stage`, `failure`, `turns` and `cleanup_errors`.
Use a new output file for each attempt.

- For missing runtime or cgroup data, check the registered binary, host PID
  visibility, mounted controllers and permissions. Never substitute `runc`.
- For an early scheduler exit, check the pinned guest utilities, ownership
  of all three writable directories and the reported scheduler error.
- For absent CPU throttling, repeat on an otherwise idle multi-core worker.
  For missing OOM counters, check that the host exposes the allocation's
  cgroup throughout the pressure test.
- For an interrupted run, inspect the recorded immutable IDs with
  `docker --host unix:///var/run/docker.sock container ls -a --no-trunc`
  and `docker --host unix:///var/run/docker.sock volume ls`. The runner
  retries Branchyard cleanup, stops the private issuer and removes scratch
  state. A failed cleanup invalidates the result. Discard the dedicated
  worker, especially after a hard kill. Do not prune a shared daemon.

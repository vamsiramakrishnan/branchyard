# Share sandbox capacity across runners

AIPlex tracks how many sandboxes a team can run and how much CPU, memory
and ephemeral storage those sandboxes can reserve together. Branchyard
starts each runtime, checks its identity and settings, and reports its
removal. An idle sandbox still consumes capacity.

Use [model access](model-gateway.md#connect-a-repository) separately for
model requests. Both managed profiles below require an offline-capable
harness and a digest-pinned image. A refusal stops the launch.

## Pick a profile

| Profile | What you need | Storage behavior |
| --- | --- | --- |
| [Docker](container-sandbox.md) | Trusted local daemon, gVisor `runsc`, networking disabled | With a storage budget, Branchyard sizes five memory-backed mounts and checks their sizes. |
| [Kubernetes Agent Sandbox](agent-sandbox.md) | Prepared GKE namespace, gVisor, default-deny network policy, operator kubeconfig | A storage budget is required. The Pod requests and limits local ephemeral storage. The kubelet can evict an over-limit Pod. |

Storage budgets, managed Kubernetes and delegated reservations first shipped
in Branchyard 0.9.0 with AIPlex 1.2.0. Verify your exact release pair before rollout.

<!-- fact:sandboxplex.replay -->2026-12-13 · Linux x86_64 · Branchyard 0.8.0 and 0.9.0 with AIPlex 1.1.0 and 1.2.0. 9 passed, 5 unsafe. Staged upgrade and rollback: PASS. **BLOCK UNRESTRICTED MIXING**. Published Linux executables + wheels, disposable loopback services, SQLite WAL. Simulated Docker, Pod, ACP and HTTP scheduler delegation. No live isolation.<!-- /fact -->

Branchyard 0.8.0 with AIPlex 1.1.0 supports the original Docker profile
without storage budgets or generation-pinned delegation.
Keep managed runners separate from standalone hosts.

## Upgrade or roll back a managed fleet

Use the [upgrade and rollback procedure](../tools/sandboxplex_compat/upgrade-rollback.md)
and its read-only preflight for each affected tenant. The
[published-package tests](../tools/sandboxplex_compat/README.md) use local
provider fixtures. They exercise accounting and recovery independently
of container isolation.

- Upgrade every writer, API replica and scheduler to the qualified target
  pair before enabling storage. A 1.1 writer can
  erase a cap by editing another limit. Branchyard 0.8 ignores the new
  storage setting.
- Drain all holds before changing modes. Use the original API origin
  and operator identity for cleanup. Verify each receipt after
  `by services gc`. Branchyard 0.8 can exit successfully while a
  0.9 reservation remains active.
- Before downgrading, remove the storage cap using the 1.2 writer.
  Keep 0.8 writers out of existing 0.9 managed yards. A legacy write
  can erase the requirement for managed execution. Give 0.8 fresh state.

## Configure a team budget

Ask an administrator to set the [SandboxPlex policy](https://github.com/vamsiramakrishnan/aiplex/blob/main/docs/sandboxplex.md)
for the scheduler's tenant. This example lets one scheduler run a pair of
default sandboxes, each with one CPU, 1024 MiB of memory and 256 MiB
of scratch space. A Docker container and a Kubernetes Pod share this budget.

```json
{
  "providers": ["container", "agent-sandbox"],
  "max_concurrent": 2,
  "max_per_actor": 2,
  "max_cpu_millis": 2000,
  "max_memory_mib": 2048,
  "max_storage_mib": 512,
  "max_lifetime_seconds": 900
}
```

Save the policy as `policy.json`. For a new tenant, run
`aiplex sandboxes policy apply -f policy.json --expected-revision 0`.
For an existing tenant, first read `aiplex sandboxes policy get`, preserve
its image and egress restrictions, and use the revision you reviewed.

## Configure the runner

Set these variables in the trusted scheduler process. Use an HTTPS origin
and a private token file readable only by the scheduler account. Keep the
file outside the repository, mounts and guest home. Numeric loopback HTTP
is available for local tests.

```bash
export BRANCHYARD_SANDBOXPLEX_URL=https://aiplex.example.com
export BRANCHYARD_SANDBOXPLEX_TOKEN_FILE=/run/secrets/scheduler-token
export BRANCHYARD_SANDBOXPLEX_LIFETIME_SECONDS=900
export BRANCHYARD_SANDBOXPLEX_STORAGE_MIB=256
```

The storage value applies to each allocation. To keep the original Docker
volumes, omit both the storage variable and the policy's storage limit. If
only one side asks for storage accounting with Branchyard 0.9, the
request fails. Storage here means reserved space. AIPlex leaves measured
usage and charges unknown unless it receives separate evidence.

Synchronize clocks across AIPlex, the scheduler and the execution hosts.
Provide a shell, `date +%s` and `sleep` in the approved image. The entry
process uses the absolute deadline and can stop up to two seconds early.
Allow for scheduling, copying and cleanup in your time and storage limits.

## Run a turn

Set `IMAGE` to an approved registry reference including its SHA-256 digest.
Set `HARNESS` to an offline ACP executable in that image. Run one of these
commands in a Git repository. The harness profile below selects the ACP
protocol. The supplied command must work with networking disabled.

```bash
by run --provider container --image "$IMAGE" --harness gemini-cli \
  --command "$HARNESS" --name review "Review the current diff"
by explain review
```

For Kubernetes, select a prepared context and namespace. The managed
profile uses a fresh Sandbox per turn. Remove warm pool, bucket mount,
credential sidecar, gateway and additional egress settings from this runner.

```bash
by run --provider agent-sandbox --image "$IMAGE" \
  --kube-context "$CONTEXT" --kube-namespace "$NAMESPACE" \
  --harness gemini-cli --command "$HARNESS" --name verify "Check the tests"
by explain verify
```

## Delegate from a running parent

Enable [delegation](delegation.md) on the parent. Use the same scheduler's
Rust `Yard` to spawn a child after the parent runtime starts. Wait for the
child before ending the parent turn. The scheduler supplies the verified
parent ID and generation. A saved branch name, an environment variable or
another scheduler opening the same repository cannot supply that authority.
The guest never needs the AIPlex operator token.

Each child needs a separate slot and an independent destruction receipt.
Its provider and image match the parent. The scheduler shortens the child
deadline to fit the parent's remaining time. AIPlex checks all direct
children together against the parent and counts every allocation against
the tenant. Branchyard currently inherits the full parent resource profile,
so only one equal-sized direct child can run at a time. A second child can
start once the first has settled. Managed forks and reincarnations are
refused.

## Investigate a refusal or interrupted cleanup

| Observation | Check |
| --- | --- |
| HTTP 403 | Check provider, image, network policy, storage mode and live parent authority. |
| HTTP 409 | Compare the attempt and generation with the current lease. Do not reuse an attempt with different limits. |
| HTTP 429 | Run `aiplex sandboxes list`. Check all capacity limits, including holds from other runners. |
| Branch ready, lease still open | Inspect `by services --kind sandbox --all`. On the owning runner, `by services gc` retries cleanup for all eligible services. |

Use `by explain BRANCH` for the reservation ID and
`aiplex sandboxes get LEASE_ID` for its current state. A failed reservation
reply can leave an unclaimed hold. Search the outstanding leases for the
attempt ID in the error. If a Kubernetes create may have succeeded but
the Pod UID is unknown, confirm the actual runtime state and follow
[reconciliation](aiplex-boundary.md). Expiry alone never returns a slot.
Keep the original issuer and credentials available for cleanup.

Use infrastructure permissions to restrict placement to approved runners.
A user who can start arbitrary host processes can bypass a voluntary scheduler.

## Qualify a disposable worker

The default `tools/qualify_sandboxplex.py` run uses real schedulers and an
AIPlex development tenant with runtime fixtures. To test Docker and gVisor
enforcement, follow the [offline worker procedure](../tools/sandboxplex_live/README.md).
The live profile requires a dedicated local daemon, a preloaded offline
image by digest and an explicit `--live-disposable` invocation. It kills
one scheduler and deliberately drives a guest past its memory limit.

[Microsandbox and Agent Substrate](../tools/sandboxplex_live/PROVIDERS.md)
have separate opt-in adapter checks. Managed admission rejects both providers.
Their results carry no SandboxPlex capacity claim.

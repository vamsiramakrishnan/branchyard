# Run a container under an AIPlex compute limit

Use [model access](model-gateway.md#connect-a-repository) to route model calls.
Use the compute settings below to limit concurrent sandbox allocations.
These are independent choices. A disconnected container cannot call a remote
model without an approved path to it.

## Before the first managed run

Use a dedicated scheduler host. You need a trusted Docker daemon, a working
gVisor installation and an approved [container image](container-sandbox.md)
pinned by SHA-256. Have the AIPlex administrator apply a
[SandboxPlex policy](https://github.com/vamsiramakrishnan/aiplex/blob/main/docs/sandboxplex.md)
for this tenant. Confirm that the provider list includes `container`, the
allowed lifetime covers the turn and the CPU and memory limits fit.
Keep the scheduler credential outside the repository, mounts and guest home.
Synchronize clocks on AIPlex, the scheduler and Docker. The image must have
a shell, `date +%s` and `sleep`. Allow a few seconds of margin before the
deadline. The entry process can stop up to two seconds early.

## Scope the settings to the runner

Set these variables in the trusted scheduler process. Use an operator token
file readable only by the scheduler account. Choose the HTTPS origin of
your deployment. Loopback HTTP is for local tests.

```bash
export BRANCHYARD_SANDBOXPLEX_URL=https://aiplex.example.com
export BRANCHYARD_SANDBOXPLEX_TOKEN_FILE=/run/secrets/scheduler-token
export BRANCHYARD_SANDBOXPLEX_LIFETIME_SECONDS=900
```

Select the container provider and supply your approved digest-pinned image.
Use an offline-capable harness for the isolated profile. A policy refusal
must leave the task unstarted. Investigate the refusal rather than falling
back to a host process.

For example, with an offline ACP harness installed in the image, set
`IMAGE` to its full registry reference including the SHA-256 digest and
`HARNESS` to the executable path inside the image. Run this in a Git repository.

```bash
by run --provider container --image "$IMAGE" --harness gemini-cli \
  --command "$HARNESS" --name review "Review the current diff"
by explain review
```

The default container uses one CPU and 1024 MiB. The managed profile
requires gVisor, networking disabled and no child delegation. Remove all
three environment variables to return a standalone runner to its previous
configuration once outstanding work has been cleaned up.

## Inspect the result

Use `by explain BRANCH` to inspect the branch and its recorded activity.
Use `aiplex sandboxes list` to investigate capacity held by the tenant and
`aiplex sandboxes get LEASE_ID` for one reservation. If the runner lost
contact with Docker, confirm the runtime's actual state before asking an
administrator to reconcile. See [ownership and recovery](aiplex-boundary.md).

A candidate may be ready for review while its runtime still needs cleanup.
On the owning runner, inspect `by services --kind sandbox --all` and use
`by services gc` to retry cleanup of expired or abandoned services. This
applies to all eligible services in the registry. Recheck the reservation.

If the reservation reply was lost, search outstanding leases for the attempt
ID from the scheduler error. AIPlex may have reserved capacity even though
the runner never received permission to launch. If only the final settlement
reply was lost, the local ownership receipt allows cleanup to be retried.

Keep standalone runners separate from the managed fleet. Local configuration
is an opt-in mechanism. Enforce the use of approved runners through your
infrastructure permissions. A user who can launch arbitrary host processes
can always bypass a voluntary scheduler.

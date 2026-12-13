# Who owns a sandbox?

Branchyard starts and stops workers. AIPlex decides how much shared capacity a
scheduler may occupy. This keeps Git contents, runtime credentials and terminal
streams on the runner. You can use either system independently.

| Task | Owner | Evidence |
| --- | --- | --- |
| Place work, check the runtime, execute and clean up | Branchyard | Provider receipt, branch events and candidate diff |
| Limit CPU, memory, storage and concurrent sandboxes | AIPlex SandboxPlex | Reservation, generation, runtime ID and final receipt |
| Authorize and account for model calls sent through an access point | AIPlex | Verified principal, request ID, quota and usage ledger |
| Decide whether to promote a change | Branchyard user or automation | Checks, review and merge |

## Choose what to enforce

For a shared model budget, [connect the model gateway](model-gateway.md).
Use signed turns for server deployments. Treat branch labels and tags as
correlation data. Derive authorization from verified claims and server-side
mappings. A gateway only observes calls that reach it. Control direct access
to provider credentials and [network destinations](egress.md).

For shared compute, [configure the scheduler](sandboxplex.md). A single team
can have twelve compute slots and a separate daily token budget. One idle
container still occupies a slot. One busy worker may issue many model calls.
A model refusal leaves cleanup with the scheduler. Releasing a container
never refunds model usage.

## Follow one managed turn

1. Branchyard checks the requested profile and asks AIPlex to reserve
   capacity. AIPlex binds the authenticated scheduler to an attempt, provider,
   image, network policy, CPU, memory, requested storage and deadline. A retry with a different
   specification under the same attempt ID fails.
2. The [container](container-sandbox.md) or [Agent Sandbox](agent-sandbox.md)
   provider persists the grant and verifies the runtime configuration. It
   activates the reservation with the immutable Docker ID or Pod UID. The scheduler rechecks
   authorization before further execution. A refusal cannot switch to host
   execution.
3. The runtime's entry process enforces an absolute deadline. Kubernetes
   also receives a Pod deadline.
   Stopping new commands and terminating running work are separate actions.
   A cancellation recorded in AIPlex alone cannot interrupt an in-flight
   process. Stop it on the runner if it must end immediately.
4. Branchyard checks removal of the owned resources, then submits the
   receipt. AIPlex retains unconfirmed reservations, even past their deadline.
   If the runner dies, inspect the host and compare the attempt and runtime
   IDs before [reconciliation](https://github.com/vamsiramakrishnan/aiplex/blob/main/docs/sandboxplex.md).

Use `by explain BRANCH` for recorded branch activity and the reservation ID.
Use `aiplex sandboxes get LEASE_ID` for its current state. If a launch
failed before a branch recorded the ID, start with `aiplex sandboxes list`.

## Current limits

Managed Docker and GKE Agent Sandbox runs use ephemeral, network-denied
gVisor sandboxes. Use an offline harness. The scheduler can [delegate a
running turn](sandboxplex.md#delegate-from-a-running-parent). Parent and child
each hold capacity until the provider confirms teardown. Branchyard sets a
fixed deadline for each turn. Standalone providers retain their own capabilities.

Keep placement, warm pools, teardown and recovery behind
[SandboxProvider](../crates/branchyard-sandbox/src/provider.rs). Consider
extracting a separate execution service when another scheduler needs these
operations or when operators need a separate trust boundary for runtime
credentials. Measure cold starts, orphan duration and recovery time first.

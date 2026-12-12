# Who owns a sandbox?

**Decision proposal.** Keep the sandbox lifecycle in Branchyard. AIPlex
owns shared model policy and accounting. An organization can eventually
require central approval for compute without giving AIPlex access to its
workspaces, terminal streams or cluster credentials.

## Shipped path

```text
Developer / CI
      |
      v
Branchyard scheduler ------> SandboxProvider ------> isolated worker
      |                      ensure / inspect             |
      |                      destroy / restore            | turn credential
      |                                                   v
      +---- turn scope ---------------------------> model gateway
                                                          |
                                           host proxy or signed turn
                                                          v
                                                   AIPlex access point
                                                    /              \
                                          quota + usage         model provider
```

Branchyard chooses a provider, checks capabilities, binds the image and
mounts, executes the turn and accepts or rejects its result. The
[provider interface](../crates/branchyard-sandbox/src/provider.rs) already
keeps these operations independent of a particular runtime. Branchyard
also limits what a delegated child can do. AIPlex verifies the principal and
controls shared access to models. Use signed turns for server deployments.
Treat branch labels and tags as correlation data. Derive authorization
from verified claims and server-side mappings.

A model gateway alone cannot confine an arbitrary process. For an enforced
deployment require [network enforcement](egress.md), restrict outbound
traffic to approved endpoints and keep provider credentials outside the
guest. Refuse execution when the runtime cannot enforce the policy.
Test this on the selected runtime before admitting customer work.

## Proposed extension for centrally managed compute

Consider a team with 100 agents, 12 simultaneous sandbox slots and a shared
model budget. A sleeping sandbox can consume storage without spending model
tokens. A single sandbox can issue parallel calls. Account for those resources
independently and join them by tenant, run, attempt and allocation.

1. **Reserve before launch.** The trusted scheduler checks local capabilities
   and asks AIPlex for a slot. Bind tenant, actor, parent delegation, attempt,
   approved image digest, isolation class, resource ceiling, egress policy
   digest and maximum lifetime. Store the request digest and idempotency key.
   Exact retries return the same reservation. Reject a changed specification
   under the same key. A child may narrow its parent's scope.
2. **Launch once.** Persist the reservation, provider name, allocation name
   and generation before calling `ensure`. It can return an existing
   allocation without reconciling its spec. Check the receipt and generation
   before granting access. A timeout goes to `inspect` and reconciliation.
   Fence stale owners at the executor. Never fall back to the host.
3. **Enforce expiry locally.** An executor outside the guest must enforce a
   hard deadline even if the scheduler dies. Refuse new managed work and
   extensions during a policy outage. Leave local standalone mode independent.
   Always allow cancellation and destruction.
4. **Settle from evidence.** Revoke access, destroy, verify termination and
   submit an idempotent usage receipt. Count slot occupancy, CPU time and
   retained storage according to provider evidence. Keep unknown outcomes
   reserved for reconciliation. A missed heartbeat or expired lease cannot
   prove the machine stopped. Model charges stay in the AIPlex usage ledger.

Before shipping, test two schedulers competing for the last slot, a crash
after launch before acknowledgement, a stale renewal after reassignment,
a revoked parent with a running child, duplicate receipts and a provider
that cannot confirm destruction. Require one allocation, one settlement,
no cross-tenant access and no silent downgrade.

## When to extract SandboxPlex

Extract a separate execution service only if a second scheduler needs the
same warm pools, placement, teardown and recovery, or operators need an
independent runtime trust boundary. Implement a remote adapter behind
`SandboxProvider` first. Keep Git operations, harness sessions and promotion
in Branchyard. Measure cold-start latency, orphaned allocation time,
recovery time and accounting discrepancies before migrating another runtime.

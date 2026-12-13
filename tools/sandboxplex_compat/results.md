# AIPlex × Branchyard compatibility results

**Block unrestricted version mixing.** The staged upgrade and rollback passed on Linux x86-64. A downgrade onto a yard previously managed by Branchyard 0.9 lost a control that requires SandboxPlex. Keep those yards on 0.9 and give 0.8 fresh state.

On 13 December 2026 UTC, all three full runs returned the same 9 passing and 5 unsafe cases, with zero skips or harness errors. The replay in this checkout took 89.925 seconds with three workers and a verified package cache. Exit 1 records the unsafe findings. All 14 separate unit tests passed.

## Five unsafe cases

| Case | Observation | Operator decision |
| --- | --- | --- |
| `policy-writer` | The 1.1 CLI omitted a 256 MiB cap when reading through 1.2. Editing concurrency and applying the current revision succeeded. Unmetered reservation changed from 403 to 200 and back to 403 after restoration. | Retire old policy writers before enabling storage. A revision check alone cannot detect a missing field. |
| `aiplex-tagged-sdk` | The 1.1 Python client reproduced the cap loss and hid storage and parent generation on archived leases. The 1.2 client preserved the cap. | Pin the SDK by release commit. Avoid reserializing 1.2 records with the old client. |
| `scheduler-matrix` | Branchyard 0.8 ignored a 128 MiB setting against both uncapped APIs. Both runs created the legacy Docker volume layout with no metered grant. | Keep the setting unset until every scheduler is upgraded. |
| `provider-recovery` | 0.8 GC exited 0 while a 0.9 Pod and, separately, a Docker fixture remained present with active leases. 0.9 GC removed each and settled the matching grant. | Verify disappearance and settlement independently. |
| `branch-writer` | 0.9 replayed an interrupted rewind with its marker intact. A 0.8 rewind then removed `managed_sandbox`. Without operator settings, the next 0.9 turn changed from refusal to one simulated launch with no lease. | Isolate 0.9 yards from 0.8 writers even after all holds drain. |

## Scheduler matrix

Each cell is an observed attempt with the published CLI. Both successful and refused attempts were checked against the provider fixture and AIPlex state.

| API and tenant budget | 0.8 unset | 0.8 set to 128 | 0.9 unset | 0.9 set to 128 |
| --- | --- | --- | --- | --- |
| 1.1 uncapped | Settled | **Ignored** | Settled | 400 |
| 1.2 uncapped | Settled | **Ignored** | Settled | 403 |
| 1.2 capped at 256 MiB | 403 | 403 | 403 | Settled, 128 MiB |

## Nine passing cases

| Case | Verified outcome |
| --- | --- |
| `upgrade-rollback` | An old active hold blocked 0.9 until cleanup. A 128 MiB scheduler parent and a 128 MiB HTTP child survived interruption. The old API refused while capped, even after drainage. After cap removal and a clean-yard rollback, all four receipts survived re-upgrade. |
| `mixed-schedulers` | One 0.8 runner on 1.1 and one 0.9 runner on 1.2 contested one slot. Exactly one launched. The loser received 429 and succeeded after cleanup. |
| `policy-modes` | A mode change with live holds committed. A wrong-mode request got 403. A matching request blocked by old holds got 429. Tightening capacity blocked activation and renewal. An unknown outcome required reconciliation. |
| `interrupted-transition` | Injected SQL aborts preserved exact revisions and record bytes in both directions. The last metered hold survived the failed archive insert. Restart and replay produced exactly one receipt. SQLite integrity passed. |
| `expiry` | A one-second 256 MiB lease still blocked 1 MiB after expiry. Evidence of no launch returned capacity. |
| `generation-pins` | A pin alone blocked an old replica. Stale pins and changed retries failed. Two 64 MiB children fit a 128 MiB parent, 64 + 65 failed. Canceling descendants retained separate charges until individual receipts arrived. |
| `replica-contention` | Eight single-slot contests, eight duplicate-attempt races and eight aggregate storage contests yielded 24 receipts and zero outstanding holds. |
| `operator-checks` | The read-only preflight made eight expected refusals and four readiness decisions. No check changed the registry. |
| `branchyard-wheels` | Both published wheels read the fleet registration through upgrade, abrupt restart and rollback. Across two managed launches, eight wheel/CLI/server readbacks agreed on identity and 15 events each. |

## Evidence boundary

The run used the two published AIPlex executables, both Branchyard CLIs, both servers and both Python wheels, plus the AIPlex Python SDKs from pinned release commits. Each control-plane case used an isolated local SQLite store. Across those stores the run ended with 61 archived receipts and zero outstanding holds. A launch without a lease contributes no receipt, so these counts alone cannot prove complete accounting.

The live CLI and API runs used AIPlex 1.1.0 and 1.2.0 with Branchyard 0.8.0 and 0.9.0 on 13 December 2026 UTC. Docker, Kubernetes and the ACP harness were simulated. Delegated child operations used the real HTTP API. See [evidence/results.json](evidence/results.json) for per-case observations, request traces, versions, digests and timing, and [evidence/unit-tests.txt](evidence/unit-tests.txt) for the fast checks. Not done: native Rust child spawning, live isolation, external identity providers, other database backends or a repeat of the development gateway suite.

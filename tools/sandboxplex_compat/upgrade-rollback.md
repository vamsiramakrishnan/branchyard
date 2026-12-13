# SandboxPlex upgrade and rollback

**AIPlex 1.1.0 → 1.2.0 or 1.2.1 · Branchyard 0.8.0 → 0.9.0 or 0.9.1**

The [Linux x86-64 package replay](results.md) used 1.2.0 and 0.9.0. The read-only preflight also accepts 1.2.1 and 0.9.1 because their policy and scheduler behavior is unchanged. Enter the actual version of each component. Other versions block the check.

Run these commands from `tools/sandboxplex_compat` in a Branchyard checkout. Repeat the checks for every tenant on the fleet before replacing any shared replica. Keep storage and generation-pinned delegation off until every component is upgraded. The old CLI and Python SDK can erase a cap at the correct revision. **Keep 0.8 writers out of 0.9 managed yards**, even after all reservations settle.

## Upgrade

1. Pause new admissions, delegation and policy automation. Preserve a consistent registry and yard backup, full policy, active grants and receipts. Keep cleanup available at the original API origin with the same scheduler identity.
2. Upgrade every API replica and policy writer, including CI and SDK clients, to 1.2.0 or 1.2.1. Upgrade schedulers to 0.9.0 or 0.9.1. Keep the managed URL and private token file configured. Leave `BRANCHYARD_SANDBOXPLEX_STORAGE_MIB` unset.
3. As tenant admin, verify `aiplex whoami -o json`. Require an empty `leases` array from `aiplex sandboxes list -o json`. Check teardown and each receipt independently. On the owning 0.9 runner use `by services --kind sandbox --all` and `by services gc`. Neither expiry nor a successful GC exit proves removal.
4. Copy `fleet.example.json` to `fleet.json`. Enter the tenant and every deployed version. Use the matching AIPlex release for SDKs. Confirm `managed` after checking credentials and URL. Set `quiesced` true only while traffic and other writers are paused. The read-only check trusts this inventory and takes no lock.
5. Save `aiplex sandboxes policy get -o json` as `policy.json`. Keep its revision and restrictions. Change only `max_storage_mib` to the chosen cap, here 256. Set `REV` to the reviewed revision. Stop on any error.

```bash
python3 preflight.py enable --fleet fleet.json --revision "$REV" \
  --budget-mib 256 --candidate policy.json &&
aiplex sandboxes policy apply -f policy.json --expected-revision "$REV" &&
aiplex sandboxes policy get -o json
```

6. Verify revision `REV + 1` and the exact cap. Set a positive storage amount on each paused runner, for example 128. Record it as numeric `storage_mib` in the inventory. Run `python3 preflight.py resume --fleet fleet.json --revision "$((REV+1))" --budget-mib 256`. Admit one canary. Match the lease ID and generation in `by explain NAME --json` to `aiplex sandboxes get ID -o json`. Check the provider container ID or Pod UID against the lease and receipt runtime IDs. Verify reserved MiB and a destruction receipt before reopening.

## Roll back

1. Pause admissions and writers. Keep **1.2 and 0.9** available. Drain every child and parent, including expired, canceling and unknown holds. Export 1.2 receipt JSON. Old readers hide storage and pins.
2. Retire Kubernetes placements. Restrict providers to `["container"]` in a separate reviewed 1.2 edit if needed. Unset runner storage and remove `storage_mib` from the inventory. Refresh the policy and `REV`. If the cap is positive, set `max_storage_mib` explicitly to **0** and repeat the command block with `disable` and `--budget-mib 0`. Skip that edit if the cap is already absent or zero. Verify the cap is off and the list empty. Set `REV` to the current revision you just read.
3. Isolate existing yards. Prepare **fresh 0.8 yards** and set `fresh_rollback_yards` true. While the upgraded versions still serve, run `python3 preflight.py rollback --fleet fleet.json --revision "$REV" --budget-mib 0`. Switch to 1.1 and 0.8. Verify one legacy canary and receipt. Without fresh yards, keep 0.9 in legacy mode.

## Recover an interrupted change

- **503 on 1.1** — Return to 1.2 on the same store. Check cap, storage holds and generation pins. Investigate storage if 1.2 also fails. Never rewrite the pool JSON.
- **409 or lost response** — Re-read policy, attempt, generation and receipts. Replay identical requests with the original IDs. A policy edit can commit before a client sees the reply.
- **403 or 429** — Check mode and parent authority, then every outstanding hold. A mode switch can commit before drainage. Reconcile unknown outcomes only with verified teardown evidence.
- **Old writer touched protected state** — Freeze affected work. Compare against the reviewed policy and reconcile unmetered executions. Restore verified yard state under 0.9 before reopening.

[API and reconciliation](https://github.com/vamsiramakrishnan/aiplex/blob/main/docs/sandboxplex.md) · [Runner settings](../../docs/sandboxplex.md)

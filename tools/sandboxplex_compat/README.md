# SandboxPlex cross-release tests

Run the published AIPlex 1.1.0 and 1.2.0 APIs and Branchyard 0.8.0 and 0.9.0 clients, servers and Python wheels on one Linux x86-64 host. The suite exercises a shared SQLite WAL registry, credentialed loopback APIs and persisted Branchyard yards. All test data is disposable.

**Decision** · Use the [staged procedure](upgrade-rollback.md). Unrestricted mixing loses accounting. See the [measured results](results.md) and [JSON evidence](evidence/results.json).

## Reproduce

Use Python 3.11+, a system `/usr/bin/python3`, Git, a POSIX shell, coreutils, GNU tar, awk, ps and util-linux (setpriv and setsid). Allow execution in the temporary directory and cache. Release downloads total about 168 MB and occupy about 580 MiB with extracted files. No Go, Rust, Docker, cloud account, Kubernetes or model key is required.

In a Branchyard checkout, run the quick checks, populate a private cache outside the repository and run the package tests.

```bash
cd tools/sandboxplex_compat
python3 -B -m unittest discover -v
python3 -B artifacts.py --cache "${XDG_CACHE_HOME:-$HOME/.cache}/branchyard/sandboxplex"
python3 -B run.py --offline --jobs 3 --out result.json
```

Branchyard’s fast CI gate runs the offline unit tests. The cross-release replay is opt-in and returns a nonzero status for the known hazards.

The first download uses the four GitHub releases. The lock pins the release commits, package lengths, SHA-256 digests and extracted binary hashes. Digests were checked against GitHub metadata and publisher checksum files. The runner verifies local bytes, executable versions and wheel contents again on each run. To use a different cache, pass the same `--cache` to both commands. The tests never select a developer's installed CLI.

| Exit | Meaning |
| --- | --- |
| 0 | Every selected check passed. A subset cannot certify the other paths. |
| 1 | A measured incompatibility blocks unrestricted mixing. This is the expected full-suite result for these pins. |
| 2 | Setup failed, an assertion failed or a required case could not run. Inspect the case and trace. |

A missing optional AIPlex SDK checkout produces a visible `SKIP` by default. Selecting it explicitly without sources returns 2. To reproduce **all 14 cases**, use a Python environment with `httpx==0.28.1` and add the two Git checkouts below. The AIPlex Python SDK is [distributed in source](https://github.com/vamsiramakrishnan/aiplex/blob/v1.2.0/sdk/python/README.md). Both releases label the SDK 0.1.0. The suite imports a Git archive at each pinned commit in a separate interpreter. Both Branchyard wheels come from their published release assets.

```bash
sources=$(mktemp -d)
for version in 1.1.0 1.2.0; do
  git clone --depth 1 --branch "v$version" \
    https://github.com/vamsiramakrishnan/aiplex.git "$sources/aiplex-$version"
done
python3 -B run.py --offline --api-sources "$sources" --jobs 3 --out result.json
```

For the staged path alone, use `python3 -B run.py --offline --case upgrade-rollback --out journey.json`. Repeat `--case` to select additional tests. Use `--jobs 1` to serialize on a small machine. The winner of a race, IDs, timestamps and durations vary. Assertions check the accounting and state transitions independently of those values.

## Test boundaries

- `lab.py` starts an isolated local 1.2 development issuer and runs each version's actual `aiplex serve` process against the same per-case SQLite database. Issuer, scheduler identity and API origin persist across restarts as needed. The seeded development API receives no qualification traffic. No production credentials are inherited.
- `control.py` checks compare-and-swap policy transitions and immutable receipts. SQLite triggers abort promotion after updating capacity and abort demotion before inserting the final receipt. Separate process kills check restart behavior. The change is in the pool record format. There is no new SQL schema between these releases.
- `scheduler.py` and `schedulers.py` exercise real CLI launches and recovery. They reuse Branchyard's [SandboxPlex qualification](https://github.com/vamsiramakrishnan/branchyard/blob/v0.9.0/tools/qualify_sandboxplex.py), [gateway helpers](https://github.com/vamsiramakrishnan/branchyard/blob/v0.9.0/tools/qualify_aiplex.py), paired-lease assertions and [provider fixtures](../../crates/branchyard/tests/fixtures). The small local `fake-acp-agent` supplies one scripted turn. The child in the journey uses the authenticated API under a real Branchyard parent. In-process Rust `Yard` spawning is outside this binary suite.
- `races.py` checks simultaneous writes to separate API processes. `sdk.py` compares the same managed launch and event history with each published wheel and server/CLI combination. The Branchyard service registry test concerns fleet membership, separate from SandboxPlex capacity.
- `preflight.py` is the only operator command. It uses the selected CLI context for read-only checks, verifies administrator and tenant, and compares the current policy with a candidate. It relies on an accurate paused-fleet inventory and creates no lock. It does not patch a released binary.
- No live container, Pod, isolation, disk enforcement, Postgres, Firestore or external identity provider was qualified. The earlier gateway suite is independent. Simulated provider requests establish intended resource settings and accounting only.

### Verify the recorded run offline

From this directory run `python3 run.py --verify-report evidence/results.json`.
Exit zero means the package lock, full scenario list, final holds and verdict
agree. Read the verdict before upgrading. A consistent report can still block
mixed versions. This command neither launches packages nor tests live isolation.

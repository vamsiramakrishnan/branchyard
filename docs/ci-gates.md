# CI gates

Besides the build, the tests and Clippy (see [validation](validation.md)), `.github/workflows/check.yml` runs gates that keep the workspace's health from decaying quietly. Each is a job of its own, so a failure names what broke, and none of the network ones touches the offline cargo jobs (each resolves crates once with `cargo fetch --locked` and builds with `--offline --locked`).

## Review a change

Run this from the repository root with Git and Python 3.11 or newer.
The default run checks source. Add `--extended` to run the behavioral
tests too. Include `--peer` only when both repositories are checked out. It checks
that the two copies of the sandbox request fixture match byte for byte.

```bash
python3 tools/analyze.py
python3 tools/analyze.py --extended --report-dir /tmp/before
python3 tools/analyze.py --extended --peer ../aiplex --json
```

The default run checks HTTP framing, lost read errors, lock recovery and
duplicate implementations. Where an allowance only records a count, review
the candidate sites in the file. The count cannot tell which site is new.

On Linux, `--extended` uses Cargo's offline test build. It compares the
scheduler's outgoing requests with the shared fixture and exercises a
worker crash after a guest edit. Recovery must copy the edit back under
the original storage grant before removing the runtime. The agent, Docker
and issuer in these two tests are local doubles. The separate integration
job below also checks the scheduler against the released AIPlex binaries.

Exit 0 means every selected check passed. Exit 1 means findings. Exit 2
means analysis was incomplete, even if another check produced findings.
Use a separate `--report-dir` for each run you want to keep. Reusing a
directory clears its previous JSON and SARIF files before analysis.
If Git cannot identify the commit or either report fails to write,
the command exits 2. Use `--debug` locally to see analyzer exceptions.

The JSON report names the checkout's HEAD, so uncommitted edits can give
two reports the same revision. The reports contain locations, rules, guidance and timings.
CI annotates the affected files and retains `analysis.json` and
`analysis.sarif` in `branchyard-analysis` for 14 days.

### Compare results and record feedback

After changing the code, run the same checks again. The comparison counts
new, persistent and cleared occurrences. A line moving within a file keeps
its fingerprint. Editing the line or moving it to another file can change
the fingerprint. A cleared finding alone cannot prove a fix.

```bash
python3 tools/analyze.py --extended --report-dir /tmp/after
python3 tools/analysis_feedback.py /tmp/before/analysis.json /tmp/after/analysis.json
```

For a local vote, append `--votes /tmp/review-votes --vote FINGERPRINT useful caught-bug`
to the comparison command. Replace `FINGERPRINT` with the hash from either
report. Use `--help` for other reason codes. Run with `--votes /tmp/review-votes`
to include saved votes. Each fingerprint gets one vote per project. Votes
measure reviewer opinion and never suppress diagnostics. Failed scans or
different sets of checks cannot be compared.

### Use the checks with a coding agent

With Branchyard already configured, pass
`--check "python3 tools/analyze.py --extended"` and
`--goal "Resolve the reported issue and pass analysis" --goal-rounds 1`
to `by run` for at most one follow-up turn. Use the normal budget and
approval settings for the harness. Running the analyzer on its own makes
no model calls. Keep the full CI suite and review the proposed diff.

## Lanes

A change gets one run. `check.yml` runs on a push to `main` and on a pull request (on every commit pushed to the pull request's branch); a push to a branch with a pull request open is the pull request's run, not a second one. A newer commit cancels the run it replaces.

| Lane | Workflow | Runs | Takes | What it is for |
|---|---|---|---|---|
| 0. Fast | `check.yml`, job `fast` | every change | minutes (nothing compiles) | Every Python gate and `cargo fmt`: the answer a push gets first |
| 1. Gates | `check.yml`, the other jobs | every change, in parallel with lane 0 | the one `controls` job they replaced took about 25 minutes with a warm cache; see [the split](#the-cargo-gates-in-parallel) | The cargo gates below: tests, Clippy, the schemas, PostgreSQL, features, docs, dependencies, coverage |
| 2. Nightly | `nightly.yml` | 03:23 UTC and on request | an hour or more | What a push does not need: the ignored tests a stock runner can run, the timing-sensitive suites under load, [the engine's rules undone one at a time](#undoing-a-rule), and [the engine's tests on macOS](#the-engine-on-macos) |
| Docs site | `docs-site.yml` | a change to `docs/`, `assets/` or `tools/docs_site/`; a push to `main` also publishes | a minute | Builds the [documentation site](#the-documentation-site) and fails on a page link that leads nowhere; `main` deploys it to GitHub Pages |
| Live | `qualify.yml` | Mondays and on request | | Real harnesses with real credentials ([qualification](qualification/README.md)) |
| Release | `release.yml` | a `v*` tag (builds and drafts a release); a push to `main` that changes a release input, and on request (rehearsals: every build, the image and the smoke tests, nothing published); a pull request that changes a release input (`dist plan` alone) | | Prebuilt binaries, the Python wheel and the plugin archives ([distribution](distribution.md#prebuilt-binaries)) |

Lane 0 and lane 1 start together; nothing waits for the fast lane, so a red `fast` says what is wrong within minutes while the long jobs carry on. The Python gates run once, in `fast`: no cargo job repeats them, and there is no separate `python` job.

### The cargo gates in parallel

Until October 2026 one job, `controls`, ran every cargo gate one after another: the workspace's tests (13 of its 25 minutes in a run of 25 October with a warm cache: 4 to compile, 9 to run the test binaries one at a time), then a build for the walkthrough, the undocumented-items count, Clippy, and three schema checks each followed by a Clippy pass with the schema feature (11 minutes more). Today `build-tests` compiles the workspace test archive and prebuilt helper binaries once, runs the workspace doctests, and fans the archived tests out to zero-compile replay jobs (`test-engine`, `test-cli`, `test-server`, `walkthrough`) alongside `lint` and a consolidated `schemas` job; `controls` stays as the check that is green only when all of them are:

| Job | Runs | Cache key |
|---|---|---|
| `build-tests` | compiles `cargo nextest archive --workspace` (building all 6 workspace/helper binaries: `by`, `fake-acp-agent`, `branchyard-bridge`, `branchyard-mcp`, `branchyard-server`, `branchyard-herdr`), runs `cargo test --doc --workspace`, uploads `workspace-tests` and `helper-bins` | `workspace-tests` (the one `nightly.yml` reads) |
| `test-engine 1/2` to `2/2` | zero-compile replay: `cargo nextest run --archive-file workspace-tests.tar.zst --workspace-remap . --profile ci -E 'not (package(=branchyard-cli) \| package(=branchyard-server) \| package(=branchyard-client) \| package(=branchyard-herdr))' --partition slice:N/2` (`BY_TEST_PREBUILT_BINS=1`) | none (no compile) |
| `test-cli` | zero-compile replay: `cargo nextest run --archive-file workspace-tests.tar.zst --workspace-remap . --profile ci -E 'package(=branchyard-cli)'` (`BY_TEST_PREBUILT_BINS=1`) | none (no compile) |
| `test-server` | zero-compile replay: `cargo nextest run --archive-file workspace-tests.tar.zst --workspace-remap . --profile ci -E 'package(=branchyard-server) \| package(=branchyard-client) \| package(=branchyard-herdr)'` (`BY_TEST_PREBUILT_BINS=1`) | none (no compile) |
| `walkthrough` | downloads prebuilt `by` and `fake-acp-agent`, then `REQUIRE_BINARIES=1 python3 tests/test_getting_started.py` and `FakeAgentEndToEnd` (`BY_BIN` / `FAKE_ACP_AGENT`) | none (no compile) |
| `lint` | `python tools/check_missing_docs.py` (reusing Clippy's cache with `-W missing_docs`), then `cargo clippy --workspace --all-targets -- -D warnings` | `lint` |
| `schemas` | single job: for `schema/contract.json`, `schema/server.config.json` and `schema/rig.json`, runs the targeted schema freshness test (`--test contract`, `--test server_config_schema`, or `--bin by rig_json`) with `--features schema`, followed by one unified Clippy pass over all three crates with `--features schema` | `schemas` |
| `controls` | nothing of its own: it needs `build-tests`, `test-engine`, `test-cli`, `test-server`, `walkthrough`, `lint` and `schemas`, runs even when one failed (`if: ${{ !cancelled() }}`; a skipped job would count as passed for a required check), and fails unless every one succeeded | none |

Selecting `-E 'not (package(=branchyard-cli) | ...)'` keeps a crate added later in `test-engine`. A crate under test keeps the features `--workspace` gave it (resolver 2 unifies features over the packages a command selects, and the `testing` and `fake` features the engine group's crates get are the same in both); `branchyard-workspace-hack` (configured in `.config/hakari.toml`) unifies shared third-party features across runtime members so `test-engine`, `test-cli`, `test-server` and `--workspace` jobs share one unified dependency graph instead of duplicating feature combinations. `tests/test_check.py` fails when a crate is tested by two jobs or by none, when a step the single job ran is missing, when a zero-compile replay job invokes cargo compilation or restores a Rust cache, when `controls` does not need every job split from it, when a job has no timeout, and when a job runs nextest without the `ci` profile, without installing the pinned binary, or when workspace/postgres doctests are dropped. Every build in the workflow runs without incremental artifacts and without debug info (`CARGO_INCREMENTAL=0`, `CARGO_PROFILE_DEV_DEBUG=0`, `CARGO_PROFILE_TEST_DEBUG=0`, as the coverage job alone did before), for smaller caches and faster links; a failing test still names its file and line. `nightly.yml` sets the same, so the cache it reads fits its builds.

`build-postgres` reclaims disk space before restoring its build cache, builds the PostgreSQL-featured test archive and helper binaries once, and runs the offline PostgreSQL doctests. The PostgreSQL replay jobs (`postgres 1/3` to `3/3`) download that archive, mount `/var/lib/postgresql/data` on a 2 GiB `tmpfs`, and tune the ephemeral instance (`fsync = off`, `synchronous_commit = off`, `full_page_writes = off`, `checkpoint_timeout = '30min'`) without compiling Rust. The fixed allowlist in `check.yml` removes unused preinstalled SDK payloads while retaining Cargo, Rust, Python and Docker's running database storage. The step prints free space before and after cleanup; it does not prune Docker or discard the dependency cache. In the [3 November 2026 run](https://github.com/vamsiramakrishnan/branchyard/actions/runs/41611769301/job/125835161361), compilation exhausted the runner filesystem before any PostgreSQL test ran, including space needed for runner diagnostics.

Hermetic on 3 November 2026: `tests/test_check.py` verifies cleanup runs before cache restoration and executes the actual workflow script twice against a disposable runner fixture, checking that unused payloads disappear while database and build inputs survive. Not done: the cleanup has not yet run on a GitHub-hosted runner.

### The tests under nextest

The test jobs run [cargo-nextest](https://nexte.st) 0.9.148, a release binary pinned by SHA-256 in `tools/install_ci_tool.py` like the other CI tools, with the `ci` profile of [`.config/nextest.toml`](../.config/nextest.toml). `cargo test` runs a crate's test binaries one after another, so one binary's slowest test held the job while the other cores waited; nextest runs each test as a process of its own, from one pool of threads that every binary shares. Build jobs (`build-tests`, `build-postgres`, `build-coverage`) pack compiled test binaries once with `cargo nextest archive` (or `cargo llvm-cov nextest-archive`) and replay jobs unpack with `--archive-file ... --workspace-remap .` without touching Cargo or the dependency cache. The profile reports every failure (`fail-fast = false`) and retries none (`retries = 0`: a test that passes on a second try is a flake to fix, not a pass). A test still running after 60 seconds is reported as slow, and after 5 minutes it is killed and fails by name, where a hang used to hold the job until its timeout. Each run writes a JUnit report, `target/nextest/ci/junit.xml`, which the job uploads as `junit-<job>`. To cut link time and duplicate test harnesses, `branchyard`, `branchyard-cli` and `branchyard-server` set `autotests = false` and consolidate independent hermetic integration suites into one `it` binary (`tests/it.rs`), keeping named, feature-gated, env-mutating and helper-group targets standalone.

nextest runs no doctests. `build-tests` runs `cargo test --doc --workspace` and `build-postgres` runs `cargo test --doc -p branchyard -p branchyard-server -p branchyard-cli --features "$FEATURES"` right after archiving, while compiled library crates are already in `target/`; `branchyard-cli` and `branchyard-herdr` are binaries and have none.

A process per test shares no memory with another test: a `static`, a `OnceLock` or an in-process lock does not carry from one test to the next, so a test that needs another's state, or a lock across tests, fails here first. The fake agent was one such case: `branchyard_testkit::fake_agent` ran `cargo build` once per process, and a `cargo build` that builds nothing still holds the target directory's lock for about half a second, so under nextest the tests queued on it one by one (the 76 tests of `branchyard-cli`'s `cli.rs` took 111 seconds where `cargo test` took 39, on 29 October 2026, on a loaded 8-core machine). Locally, the first process of a nextest run records the run (`NEXTEST_RUN_ID`) beside the binary it built so the run's other processes take the binary as built; in CI, build jobs prebuild helper binaries once (`cargo build`) and test replay jobs set `BY_TEST_PREBUILT_BINS=1` + `BY_TEST_PREBUILT_BIN_DIR` (and `BY_TEST_PREBUILT_PLAIN_BIN_DIR` for uninstrumented coverage helpers) so test processes resolve prebuilt binaries directly without invoking Cargo. That build also leaves out the variables cargo sets for the package under test (`CARGO_MANIFEST_DIR`, `CARGO_PKG_*`, `OUT_DIR`): ring's build script tracks `CARGO_MANIFEST_DIR`, so a build started from a test, and the next one started from the job's shell, rebuilt ring and every crate above it (19 crates, about 90 seconds here, before the doctests of `test-server`). Locally, `cargo test` runs the same tests; to run a job as CI does, `python3 tools/install_ci_tool.py cargo-nextest`, then `cargo nextest run -p branchyard-cli --locked --offline --profile ci`.

### What runs where, and how to run it

The remote CLI parity test exhausts a turn limit before comparing budget output.
A wall-clock limit can expire during startup on one runner and during a turn on
another, producing different valid histories. The engine's
`a_duration_budget_interrupts_a_hanging_turn` test checks duration interruption
separately.

| Job | Fails when | Run it locally |
|---|---|---|
| `fast` | any step of `tools/check.py --fast` fails (ruff and mypy over `tools/`, `tests/`, the shipped client and `examples/python/`; vendor, catalog, docs, wire, hygiene, silent-failure and lint ratchets; schema validation; the plugin packaging; the tests of these checks; `test_sdk_examples`, which skips here because nothing is built and runs for real inside `cargo test -p branchyard-cli --test sdk_client` in `test-cli`), or `cargo fmt` would change a file | `python3 tools/check.py --fast && cargo fmt --all -- --check` (`pip install ruff==0.15.8 mypy==2.4.0` and `pip install --require-hashes -r tools/docs_site/requirements.lock` first) |
| `build-tests`, `test-engine 1/2` to `2/2`, `test-cli`, `test-server` | a test or doctest of the workspace fails, or a test runs for 5 minutes (the catalog and `docs/compatibility.md` freshness tests are among `test-engine`'s) | `cargo test --workspace --locked --offline` runs all of them; `cargo nextest archive` + `--archive-file` replays one slice as CI does |
| `walkthrough` | a tested block of `docs/getting-started.md`, a `by` command a guide shows, or the fake-agent skill eval fails against the prebuilt programs | `python3 tools/check.py --only build_by,test_getting_started_built,test_skill_eval_built` |
| `lint` | the undocumented-items ratchet rises, or Clippy warns | `python tools/check.py --only check_missing_docs,cargo_clippy` |
| `schemas` | a generated schema is stale, or Clippy warns with the `schema` feature | the job's four commands; `python3 tools/check.py --only schema_contract,schema_server_config,schema_rig` runs the freshness tests alone |
| `controls` | any of the jobs above did not succeed | `python3 tools/check.py` runs the same cargo steps after the Python ones |
| `build-postgres`, `postgres 1/3` to `3/3` | the PostgreSQL store, engine or server fails against a `postgres:16` service (`build-postgres` compiles once and runs doctests; three replay jobs each run a third of the tests under nextest against a tuned `tmpfs` database) | `BY_TEST_POSTGRES_URL=postgres://… cargo test -p branchyard -p branchyard-server -p branchyard-cli --features branchyard/postgres,branchyard-server/postgres,branchyard-cli/postgres --locked --offline` runs all three |
| `postgres-lint` | Clippy warns with the PostgreSQL features (reuses `postgres` cache read-only) | `cargo clippy --workspace --all-targets --locked --offline --features branchyard/postgres,branchyard-server/postgres,branchyard-cli/postgres -- -D warnings` |
| `microsandbox` | the Microsandbox provider no longer builds, lints or passes its unit tests (reuses `all-features` cache read-only; its KVM tests stay ignored) | `cargo test -p branchyard-microsandbox --features microsandbox --locked --offline` (needs `libcap-ng-dev`) |
| `deny` | a dependency has a RustSec advisory, is unmaintained or yanked, carries a license outside `deny.toml`'s allow-list, or comes from anywhere but crates.io | `python3 tools/install_ci_tool.py cargo-deny && cargo deny --locked check` |
| `unused-deps` | a crate declares a dependency no source file names (`cargo machete`) | `python3 tools/install_ci_tool.py cargo-machete && cargo machete` |
| `docs` | `cargo doc --workspace --no-deps` warns (reuses `lint` cache read-only): a broken or private intra-doc link, bad HTML in a doc comment | `RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps --locked --offline` |
| `all-features` | the workspace, with every feature at once, no longer checks | `cargo check --workspace --all-targets --all-features --locked --offline` (needs `libcap-ng-dev` for Microsandbox) |
| `build-coverage`, `coverage 1/3` to `3/3`, `coverage unit`, `coverage` | a test fails under coverage in a shard or unit job, line coverage falls below `tools/coverage_floor.json`, or a new source file has no covered line (`build-coverage` compiles instrumented binaries once; three slices + `coverage unit` replay via `--archive-file`) | see [coverage](#coverage) |
| `fast` (a step) | a dependency version is spelled in more than one crate (`tools/check_workspace_deps.py`) | `python3 tools/check_workspace_deps.py` |
| `fast` (a step) | a rule of `tools/rules.toml` no longer fits the code: its text is not in its file exactly once, or a test it names is gone ([undoing a rule](#undoing-a-rule)) | `python3 tools/check_rules.py --check` |
| `fast` (a step) | the text one agent is given together is over its cap in `tools/model_surface_budget.json`, or a number shipped text states differs from the constant that enforces it (`tools/check_model_surface.py`) | `python3 tools/check_model_surface.py` |

`tools/check.py` is the one table of the Python gates and of the cargo steps the cargo jobs and `docs` run; each cargo step names the job that runs it. The Python steps run up to `--jobs` at a time (four by default), the rewrites first and the cargo steps one at a time, and the results print in table order, so a parallel run reads like a serial one. The ruff and mypy targets are the table's (`TARGETS`), not a list in the workflow: a new directory of Python goes in `tools/check.py` and `ruff.toml`, nowhere in `check.yml`. `tests/test_check.py` fails when `check.yml` runs a script that table lacks, when a job that compiles has no cache, when an action is not pinned to a commit, or when a change would get two runs.

### The cache

Every job that compiles restores `Swatinem/rust-cache`, pinned to a commit like every other action (v2.9.2, `6323deb`, read from that tag in the action's own repository with `git ls-remote`; the test fails on a tag or a branch name). It keeps the registry and the dependencies' build output, not the workspace's own crates, which rebuild each time. Zero-compile replay jobs (`test-engine`, `test-cli`, `test-server`, `walkthrough`, `postgres`, `coverage-shard`, `coverage-unit`) download nextest archives or helper binaries instead of restoring a Rust cache. To keep total active caches well inside GitHub's 10 GB per-repository quota alongside `release.yml`'s `dist-*` entries, `check.yml` saves at most six cache keys on pushes to `main` (`workspace-tests`, `postgres`, `coverage`, `lint`, `schemas`, `all-features`), and `postgres-lint`, `docs`, and `microsandbox` read the closest compatible key (`postgres`, `lint`, and `all-features`) with `save-if: 'false'`. Pull requests read what `main` last wrote and never write caches.

There is no sccache. rust-cache keeps the dependencies, not the workspace's crates, so every job compiles those again, and sccache with GitHub's cache as its store could keep them. It would not pay here. sccache caches library crates only, not the test harnesses, integration tests and binaries that make up most of what these jobs compile. And on 29 October 2026 the repository's caches already held 10.9 GB of the 10 GB GitHub keeps (18 entries; 3.0 GB of them dist's, written by the `v0.3.0` tag, which no other ref can read), so sccache's entries, which pull requests write too, would evict the dependency caches that save the most.

dist's build cache is written by `main` alone (`save-if` in `.github/dist-build-setup.yml`), whose rehearsals keep it warm; a tag reads it, and writes none of its own that no other ref could read.

There is no path filter either: every change runs every cargo job. The Rust tests read docs (`docs/cli-reference.md`, `docs/compatibility.md`, `docs/qualification/*.json`, `docs/harness-hooks.md`, `AGENTS.md`, `README.md`), embed Python (`tools/cloud_setup.py`) and run it (`tests/test_sdk_examples.py`), and the walkthrough reads the guides, so a change to docs or Python alone can fail a cargo job. None of the 33 pull requests merged by 29 October 2026 changed only `docs/`, `tests/`, `tools/` or the top-level Markdown.

To bump the action: list the tags with `git ls-remote --tags https://github.com/Swatinem/rust-cache`, take the commit a tag at least two weeks old points to (the line ending `^{}`), and change every `uses:` line of it in `check.yml` and `nightly.yml` together.

### The nightly lane

The Linux jobs of `nightly.yml` run on a stock runner and read the `workspace-tests` cache (which `build-tests` writes).

- `ignored` runs every `#[ignore]` test a stock runner can run, `cargo test --workspace --tests -- --ignored` (`--tests` leaves out the doctests: a code block marked `ignore` is an example, and `--ignored` would try to compile it), and skips the rest, each skip explained in the workflow. The children of crash and recovery tests run bare and return at once (their parent runs them with `--ignored --exact`). Skipped are the tests that need KVM and the Microsandbox `msb` runtime (`crates/branchyard-microsandbox/tests/microsandbox.rs`, behind the `microsandbox` feature, so not built), an Agent Substrate cluster (`crates/branchyard-substrate/tests/cluster.rs`, [testing live](testing-live.md)), the AIPlex that `tools/qualify_sandboxplex.py` starts, or openpyxl, and one that serves a page and never ends. The three that need a built Anvil (`crates/branchyard-cli/tests/anvil_e2e.rs`, run by hand with `ANVIL_BIN`) skip themselves and pass.
- `repeat` runs the suites the flakes came from (bridge, workspace, the server's signals, sync and webhook, the CLI's connectors, devex and cli, the engine's) five times with 16 test threads on a 4-core runner, so that a test that needs a quiet machine fails at night, with its pass number, and not on a pull request. Nothing is scaled with `BY_TEST_TIMEOUT_SCALE`.
- `rules` undoes each rule of `tools/rules.toml` and requires its tests to notice, a third of them on each of three runners ([below](#undoing-a-rule)).
- `macos` runs the engine's tests on `macos-15` ([below](#the-engine-on-macos)).
- `fuzz` fuzzes the byte parsers, two minutes a target ([below](#fuzzing)).

Run the first two by hand: `cargo test --workspace --locked --offline --no-fail-fast --tests -- --ignored` with the workflow's `--skip` options, and the loop in the `repeat` job.

Measured, read from GitHub's runs with `gh run view`: on 25 October 2026 (run 40194210443, warm cache) the single `controls` job took 24 minutes 34 seconds, `coverage` 13 minutes 23 seconds and `fast` 1 minute 38 seconds; the nightly run of 27 October 2026 (40478758822) passed, `ignored` in 4 minutes 28 seconds and `repeat` in 11 minutes 51 seconds. Not done: the six jobs that replaced `controls` had not run on GitHub's runners when this was written (27 October 2026), so how long they take, and how the per-job caches fit in 10 GB, are not measured. Read the first week of runs before trusting an estimate.

Before nextest, on 29 October 2026 (run 40963883962, a pull request with warm caches, read with `gh api`): `coverage` took 15 minutes 42 seconds (852 s in `cargo llvm-cov --workspace`), `postgres` 14 minutes 48 seconds (150 s of Clippy, then 705 s of tests), `test-engine` 5 minutes 12 seconds, `test-cli` 4 minutes 57 seconds and `test-server` 3 minutes 54 seconds. The tests under nextest, hermetic and local only: from 29 to 31 October 2026, on a shared 8-core machine under other load (load averages from 7 to 28), in an environment stripped to what a runner has, with each job's packages and features, `cargo test` and then nextest ran `test-cli`'s 730 tests in 270 and 140 seconds (398 and 228 in a second run), `test-server`'s 444 tests and its doctest in 206 and 51 seconds (250 and 73), and `test-engine`'s 1860 tests and 5 doctests in 458 and 552 seconds under the heaviest load (695 and 489 in the second run). Both runners ran the same tests. Under that load, tests with budgets of a few seconds failed under either runner: four of `branchyard`'s under nextest in the first run, which passed under nextest in the second, and `fleet`'s `a_failover_keeps_the_entrys_limits` under `cargo test` alone. `branchyard-testkit`'s `hermetic_clears_every_branchyard_variable` failed under both in the stripped environment: with no variable sorting before `BRANCHYARD_`, the child's first line follows libtest's `test ... ` prefix and is not read. Not done: the nextest jobs had not run on GitHub's runners when this was written (31 October 2026); read their first runs before trusting these local ratios.

The `postgres 1/3` to `3/3` partitions and the coverage shards, measured the same way. Against a local PostgreSQL 16.15 (fsync off; CI's is a container on the runner's disk), the three postgres slices of 717 or 718 tests took 464, 287 and 347 seconds on 30 October 2026, and the whole PostgreSQL suite, 2152 tests and a doctest, took 2727 seconds under `cargo test` with 24 timing failures and 1386 under nextest with 2, both of which also failed under `cargo test`, on 31 October. In one slice `graph`'s `a_child_whose_engine_died_after_it_wrote_its_work_recovers_ready` hung and was killed at 5 minutes; it passed in four other runs. For coverage, on `branchyard-provision` and `branchyard-sync` (63 files), `cargo llvm-cov` and `cargo llvm-cov nextest` reported the same lines found and hit in every file, and so did three slices joined line by line, where joined bare one file's lines came out wrong (378 found where there are 77); the unit report of the coverage job gave its 146 files the same lines found, 6 and 4 more lines hit under nextest in two files, and the three watched files the same coverage. A process per test writes a profile per process: about 0.6 MB each, about two per test. Not done: the whole workspace's coverage under nextest was stopped at 896 of 3034 tests after 20 minutes on the loaded machine, and none of this had run on GitHub's runners when this was written (31 October 2026).

### Undoing a rule

A passing test says that the code does something. It does not say that the test would fail if the code stopped. `tools/rules.toml` names rules that matter (an old owner's write is refused, a failed check does not move the target, a parent's limit only narrows), each with the text that keeps it, that text with the rule undone, and the tests that must notice. `tools/check_rules.py` undoes one rule at a time in a temporary copy of the checkout, runs its tests there, and puts the file back.

```sh
python3 tools/check_rules.py --check                  # do the rules still fit the code? builds nothing
python3 tools/check_rules.py --rule a-failed-check-does-not-move-the-target   # undo this one
python3 tools/check_rules.py --shard 1/3              # a third of them, as a nightly job does
```

| Printed | Means | Do |
|---|---|---|
| `caught` | a named test failed with the rule undone | nothing |
| `SURVIVED` | every named test passed: nothing pins the rule | write the test, or name the one that does |
| `ELSEWHERE` | a test failed without printing the rule's `fails` text | look at why; the failure may not be about the rule |
| `BROKEN` | the undone rule does not compile, so nothing was tested | fix its `replace` |
| `ERROR` | a timeout, or a nextest error such as a filter that is not valid | read the output it printed |

The run exits 0 only when every rule was caught, 1 when one survived or failed elsewhere, and 2 when something could not be judged. Before undoing anything it asks nextest for every named test and runs them all: a name that matches no test, an ignored test, or one that already fails ends the run, because a filter that matches nothing reads like a pass to a script that asks only for the exit code.

It copies the files git tracks or would add, as they are on disk, so uncommitted edits count. It only reads the checkout, and it removes the copy after a failure, Ctrl-C or SIGTERM too (a SIGKILL leaves `branchyard-rules-*` in the temporary directory). `CARGO_TARGET_DIR` is not followed: the last crate built has a rule undone and is newer than every source file, so the next build in that directory could link it. `--target-dir DIR` keeps a directory that nothing else builds in, for a second run.

When you move or reword code that a rule names, `check_rules` fails in the fast gates: update `find` and `replace`, and run that rule. Add a rule with the change that adds a guard whose loss would be quiet: a recovery, a fence, a budget, a merge gate. A rule nothing notices is a finding. Write its test first; do not list the rule and leave the night red. A change that alters nothing a test can see is not a rule either; the head of `tools/rules.toml` records two of those.

Run on 28 December 2026 against this repository's own tests, on Linux, hermetic: each of the 24 rules whose tests existed that day was caught, about a minute each for the engine crate on a shared 4-core machine and about five seconds each for `branchyard-workspace`; a rule undone into code that does not compile was reported as `BROKEN`; and a run ended by SIGTERM left no copy behind. Later that day the four rules whose tests came with the fault sweep, and five the sweep added, were undone too. Eight were caught. The ninth, settling a broken turn from its journal, survived, because the sweep accepted `failed` for a turn that had run; with that closed it was caught. Two rules that had survived the first run (git's own compare in the target's `update-ref`, and a prerequisite merged by hand) are in the file with the tests written for them, and the two rules of automatic resume were caught too.

The first nightly run on GitHub's runners (28 December 2026, run 52268728262, started by hand) caught 34 of 35. The one that survived, `a-cut-off-prompt-is-kept`, named a test that no longer noticed it, because a second way to the prompt had been added; it now names the sweep that does. The rules added since, for plans, stale reads, recoveries that fail, and power cuts, were undone on a developer's machine the same day. Three survived at first. Two showed that a sweep accepted too much: it let two decisions stand on one plan, and it let a turn that had completed be run again after a write in its recovery failed. Both sweeps now refuse that. The third named the wrong test: a container is also destroyed through the services registry, so the rule now names the tests in which a sandbox's work is brought back. All 59 rules of that day were then undone in one nightly run (52300270946), and all 59 were caught; so were all 61 in the next (52314554644).

### The engine on macOS

`by` ships for macOS, and `release-smoke.yml` installs and runs it there. The nightly `macos` job runs the tests of the engine and the crates under it (`branchyard`, `branchyard-support`, `branchyard-workspace`, `branchyard-runtime`) on `macos-15` under nextest's `ci` profile, and uploads the report as `junit-macos`. Off Linux those crates take other paths: process start times and groups come from `ps`, no parent-death signal ends a harness with its engine, nothing searches for a spawn marker, there is no Landlock and no network namespace, and an environment is cloned with `clonefile`. `tools/install_ci_tool.py cargo-nextest-macos` installs the same nextest release as the Linux jobs, pinned by its own digest. The job restores no cache: the Linux one does not fit, and another would push out those pull requests read ([the cache](#the-cache)).

Its first run on a macOS runner (28 December 2026, run 52292951317) did not compile: a test of `branchyard-support` made a FIFO with a call `rustix` does not have there. That is fixed, and so are the tests that reading had found to need something macOS lacks: GNU `stat -c` and `sed -i`, `/proc/PID/stat` for whether a process lives, `/proc/self/cmdline`, `/bin/false`, `setsid`, and a file name that is not UTF-8. Two changes are to the engine: recovery names every process of the group it killed, from `ps`, and this boot is told by `kern.bootsessionuuid`, since `kern.boottime` moves when the clock is set and would have read as a restart.

The second (run 52300270946) compiled, and of 1740 tests 1711 passed, 21 failed and 8 ran past the limit of 300 seconds. Most of it was the tests' own Linux: the order `ls` prints in, a temporary directory reached through a link and too long for the line that names a turn's tools, `/proc` in the sandbox conformance checks, `setpriv` in the stand-in for `kubectl`, a Python HTTP server that looks its own address up by name, and messages that say what Linux has. Three of the eight were a test building `branchyard-mcp` within its own limit, so the job now builds what the tests start first; the other five were fault sweeps, now a test for each part, over the same faults. The test of a setup cut short waits until the setup is recorded, because off Linux recovery finds only what was: a process started just before its engine died is left running there.

The third (28 December 2026, run 52314554644 on `24680ca`) passed: 1768 of 1768, in 43 minutes.

What stays Linux only is behind `#[cfg(target_os = "linux")]`: the tests of `/proc/locks`, open descriptors and a parent-death signal, the power cut sweep (a preloaded library), and `durable`'s `a_harness_started_just_before_its_engine_stopped_is_found_by_its_marker`, because the search for a spawn marker reads `/proc/PID/environ` and finds nothing elsewhere, a gap [durability](durability.md) states. The Landlock and network namespace tests ask the host first and say why they skip.

To type-check these crates for macOS on Linux, before a runner does: `rustup target add aarch64-apple-darwin`, then `cargo check --tests --target aarch64-apple-darwin` with `CC_aarch64_apple_darwin` and `AR_aarch64_apple_darwin` naming scripts that write empty files, since nothing is linked. It reproduced the first run's error, and passes now.

Not done: the tests have not run on macOS yet; the next run says which pass.

### Fuzzing

The parsers that read bytes from outside (`crates/branchyard-wire`, and `git worktree list` in `crates/branchyard-workspace`) are held to properties: functions from any bytes to "holds" or the reason it does not. A chunked body, a framed message and a head are compared with readers written from RFC 9112 over the whole message, with none of the crate's code; how the bytes arrive (pieces, interrupted reads, timeouts) must not change the answer; what is written reads back; a URL that is accepted reads back as itself; and no part of a password is in a shown URL or a refusal. The clock's readers have the same in `crates/branchyard-support/tests/time_every_input.rs`. Three things run them:

- **Every change, on stable.** `cargo test -p branchyard-wire --test every_input` runs 40,000 seeded cases a property, the messages of `corpus.rs` and the inputs in `fuzz/corpus/`, in seconds; the tests of `branchyard-workspace` and `branchyard-support` run 20,000 and 30,000. A failure prints its seed and its input.
- **Every night, coverage-guided.** The `fuzz` job of `nightly.yml` runs each target in `fuzz/` (a workspace of its own, because libFuzzer needs a nightly compiler) for two minutes and uploads the input of a failure. By hand: `cargo install cargo-fuzz --version 0.13.2 --locked`, then `cargo +nightly fuzz run chunked -- -max_total_time=120`; `cargo +nightly fuzz run chunked FILE` replays one input. Fix the cause, name a regression test, and add the input to `fuzz/corpus/<target>/`, which every later test run replays.
- **By hand, bounded proof.** `cargo kani --manifest-path fuzz/wire/Cargo.toml` ([Kani](https://model-checking.github.io/kani/), `cargo install kani-verifier --version 0.69.0 --locked`, then `cargo kani setup`) proves `crates/branchyard-wire/src/proofs.rs`: for every input up to 18 hexadecimal digits, 21 decimal digits and a size line of 20 bytes, the numbers that frame a body do not overflow or panic and equal a naive reading. The bounds are past the longest `u64`. It says nothing about longer lines.

What ran, live on one shared 4-core machine on 28 December 2026: each target for two and a half minutes (`chunked` and `message` for five), 21,503,839 executions, no failure left. Before that, the first seeded runs and the reading of RFC 9112 needed to write the oracles had found eight defects in the wire codec, each now a named test, and a property fails when any of them is put back: a limit of `usize::MAX` that wrapped to nothing, a chunk-size line cut in two by a read timeout and then misread, size and trailer lines accepted one byte over their limit, a length or coding padded with a Unicode blank, `chunked` in an HTTP/1.0 request, control bytes written into a header, `[127.0.0.1]` taken for an IPv6 address, and part of a password that holds `://` shown. The inputs reached every line of `worktree_list` and `build.rs`, all but two of `body.rs` and all but one of `head.rs` (the passing over of a `100 Continue`, which the corpus tests cover), and all of `url.rs` but two accessors. Each of 52 guards broken by hand (a check removed, a limit moved by one, a comparison turned round) failed the seeded run, and four broken in the numbers failed the proofs, which take about five minutes. Not done: the `fuzz` job has not run on GitHub's runners; no proof covers a whole body or head, only the numbers in them; nothing else that reads outside bytes (the WebSocket frames of `branchyard-bridge`, the event streams of the model gateway, `git diff` output) has a target.

## The documentation site

`tools/docs_site/build.py` turns `docs/` into a static site. The Markdown stays the source. GitHub renders it as before, and the site renders the same files.

- The shelves and tables of [docs/README.md](README.md) are the sidebar and the documentation list at the foot of the landing page. A page joins the site's navigation when it joins the index. There is no second list.
- A link to another page becomes a link to its HTML, anchor included. Heading ids use the slug `tools/check_docs.py` checks, so one anchor works in both places.
- A link to a file outside `docs/` goes to that file on GitHub. An image is copied into the site.
- Search runs in the browser over `search.json`: each page's title, summary and the first 400 characters of each section. Nothing loads from another host: the two fonts are in `tools/docs_site/fonts/` with their licenses.
- `tools/docs_site/home.html` is the landing page. It says two things first: split a job across agents, or let them compete and choose the best answer. Write it for the person who uses Branchyard, in active voice, with no internal terms. The green track that runs down the page is the mark; it splits where the agents split and joins where their work comes back.
- `tests/test_docs_site.py` holds the landing page to the repository: every link reaches a page and its heading, every command and flag is in [the CLI reference](cli-reference.md), every agent named has a driver in [Compatibility](compatibility.md), and no Copy button holds more than one `by` command, so a pasted block cannot merge a change nobody has looked at.

Build it with `python3 tools/docs_site/build.py` and open `target/docs-site/index.html`. `--check` builds to a temporary directory and fails on a dead link; the `fast` job runs it as the `docs_site` step, and `tests/test_docs_site.py` covers the rendering. The one dependency, markdown-it-py, is hash-pinned in `tools/docs_site/requirements.lock`.

## Dependencies are declared once

Every dependency used by more than one crate lives in the root `Cargo.toml`'s `[workspace.dependencies]`; a crate says `serde = { workspace = true, features = ["derive"] }` and adds only its own features and `optional`. A version in two crates drifts (`serde = "1"` beside `"1.0.229"`), and the hoisted one cannot. `tools/check_workspace_deps.py` fails on a version spelled in two crates, or beside a hoisted entry. Hoisting changes no resolved version: `Cargo.lock` stays as it was.

To add a dependency used in one crate, put it in that crate with its version. When a second crate needs it, move it to `[workspace.dependencies]` in the same change. A hoisted entry may only turn default features off when every user does.

## Supply chain

`deny.toml` is the policy. The licenses allowed are the ones `Cargo.lock` carries today; a new one is a decision, made in the change that brings the dependency in, with the reason in the commit message. Duplicate versions of a crate are a warning (most come from upstream), not a failure. An advisory that does not apply goes in `[advisories] ignore` with the reason, never without one. The job also catches a new advisory against an unchanged lockfile, so a red `deny` on a change that touched no dependency means a crate was reported: update it, or ignore the advisory with the reason.

Current exceptions, each in `deny.toml` with its reason: `RUSTSEC-2025-0141` (bincode 2.0.1 is unmaintained; it reaches the graph only through `microsandbox-filesystem`, behind the optional `microsandbox` feature, and upstream has no fix). Remove the entry when `microsandbox` moves off bincode. `RUSTSEC-2026-0440` (`astral-tokio-tar` 0.6.4 has been unmaintained since 3 November 2026, with no vulnerability reported; it reaches the graph only through `microsandbox-image`, behind the same feature, and no safe upgrade exists). Remove the entry when `microsandbox` moves to a maintained tar crate. `RUSTSEC-2026-0459` (SQLite before 3.54.0, which `libsqlite3-sys` 0.37.0 bundles, can return uninitialized memory when it opens a database beside a write-ahead log with another page size; `sqlx-sqlite`, behind the same feature, holds `libsqlite3-sys` below 0.38, so it cannot be upgraded). This one is mitigated, not inapplicable: Branchyard refuses such a pair before SQLite opens it, and [durability](durability.md#a-log-with-another-page-size-is-refused) says what that covers and what it does not. Remove the entry when `sqlx-sqlite` allows `libsqlite3-sys` 0.39 or later, and raise `rusqlite` to 0.41 or later. `RUSTSEC-2026-0543` (`chrono` 0.4.45 is unmaintained, with no vulnerability reported and no patched version; the advisory entered the database on 17 November 2026. Branchyard's own code does not use `chrono`: `rmcp` requires it, in 3.9.0 and in 3.10.0, the newest release that day, and turns on the `chrono04` feature of `schemars`; behind the `microsandbox` feature, so do `microsandbox` and crates it brings in). A vulnerability in `chrono` would be a separate advisory and would still fail the job. Remove the entry when `chrono` leaves the dependency graph; `cargo deny` then warns that the advisory was not encountered.

**Patched, not ignored: zstd 0.13.** Microsandbox's `msb_krun_vmm` (every release up to 0.1.42) asks for `zstd = "0.13"`, whose `zstd-safe` 7 carries RustSec advisories RUSTSEC-2026-0391 and RUSTSEC-2026-0395 to -0406, and zstd has no fixed 0.13 release. Instead of ignoring them, the root `Cargo.toml`'s `[patch.crates-io]` puts `patches/zstd-0.13` in its place: a zstd 0.13.3 that re-exports zstd 0.14.3, on the fixed `zstd-safe` 8.2. `msb_krun_vmm` calls one function of zstd, `stream::copy_decode` (to unpack an x86_64 kernel image), whose signature 0.14 keeps, and the patch offers every zstd 0.13 feature; no `zstd-safe` 7 is built. The patch is not a workspace member. `tests/test_supply_chain.py` keeps the lockfile on it and off the vulnerable releases. Remove the patch and its `exclude` entry when `msb_krun_vmm` asks for zstd 0.14 (cargo then warns that the patch is unused).

A yanked release is fixed in the lockfile, not ignored: `cargo update -p <crate> --precise <newer version>`, commit `Cargo.lock`, and re-run `cargo deny --locked check`. If the advisory database fetch fails locally (a proxy that blocks libgit2), run the check against a copy of `deny.toml` with `git-fetch-with-cli = true` under `[advisories]`: `cargo deny --locked check --config /path/to/copy.toml`. Do not commit that setting; CI does not need it.

The CI tools are release binaries pinned by SHA-256 in `tools/install_ci_tool.py` rather than `cargo install`, so installing them is fast and a replaced asset fails the job. To bump one, change its version, URL and digest together.

## Coverage

`cargo llvm-cov` measures line coverage over each crate's `src/` files; tests, examples, build scripts and vendored code do not count. `tools/check_coverage.py` compares the report with `tools/coverage_floor.json`:

- `crates`: each crate's floor. Falling more than `tolerance` (1 point, because timing-dependent tests vary a little between runs) below it fails.
- `files`: files watched on their own, because a regression there hides in the crate's total.
- `unit_files`: files whose floor is measured from the unit tests alone (`--lib`), so an integration test cannot stand in for the unit tests a module should have.
- `uncovered`: source files no test reaches. A file with no covered line that is not listed fails (a new module needs a test), and a listed file that gains coverage must leave the list and take a floor under `files`. The list can only shrink.

Run it as the job does:

```sh
rustup component add llvm-tools
python3 tools/install_ci_tool.py cargo-llvm-cov
python3 tools/install_ci_tool.py cargo-nextest
cargo llvm-cov nextest --workspace --locked --offline --profile ci --lcov --output-path lcov.info
cargo llvm-cov nextest -p branchyard -p branchyard-provision -p branchyard-substrate \
    --lib -E 'not test(/^fault_sweep::/)' --locked --offline --profile ci --lcov --output-path unit.lcov
python3 tools/check_coverage.py lcov.info --unit unit.lcov
```

The tests run under nextest with its `ci` profile, as in the test jobs. Coverage counts no doctest, as before: `cargo llvm-cov` runs none without `--doctests`, and `cargo llvm-cov nextest` runs none at all, so the report still compares like with like against `tools/coverage_floor.json`. CI compiles the instrumented tests once in `build-coverage` (`cargo llvm-cov nextest-archive --workspace`) beside prebuilt uninstrumented sandbox helpers (`coverage-plain-bins.tar`) and instrumented helpers (`coverage-bins.tar`), then replays the first command in three zero-compile shards (`coverage 1/3` to `3/3`), each with `--archive-file coverage-tests.tar.zst --workspace-remap . --partition slice:N/3` and its own report (`lcov-N.info`), while `coverage unit` replays the unit filterset (`unit.lcov`) in parallel. The fault sweeps are in the first report and not in the unit one: each runs the whole engine in child processes, so it would count as unit coverage what no unit test covers. The `coverage` job joins the three slice reports one after another into `lcov.info`, ending each report's last line first (cargo llvm-cov leaves it without a newline, and joined bare its last `end_of_record` swallows the next report's first `SF:` line), then runs the floor check against `--unit unit.lcov`. `check_coverage.py` counts a line hit when any record of its file hits it, and every shard reports every file, since nextest loads the archive's binaries to list their tests, so the joined report is the whole run's.

**Floors come from CI, never from a local run.** A local run (as root, with namespaces and `/dev/kvm`) exercises tests the hosted runner skips, so floors measured there fail in CI (runtime and sandbox did, in PR #12). Seed and update floors only from the `lcov` artifact of the `coverage` job (the joined `lcov.info` and `unit.lcov`), which it uploads even when the floor check fails: download it from the run, unpack `lcov.info` and `unit.lcov`, and run `python3 tools/check_coverage.py lcov.info --unit unit.lcov --update --from-ci`. The runner's absolute `SF:` paths (`/home/runner/work/...`) are read from their first `crates/<name>/src/`, so no `--root` is needed, and `--update` and `--seed` refuse a report that contains no crate source file. Without `--from-ci` (or `GITHUB_ACTIONS`), `--update` and `--seed` refuse; `--local` overrides the guard for a throwaway file and warns.

After adding tests, raise the floors with that command: floors only go up, covered files leave `uncovered`, and nothing is ever added to it. Commit the result with the tests. If a floor must go down (a module was deleted, or tests were moved), edit the JSON by hand and say why in the commit message; the diff is the review.

The instrumented build is a second compile of the workspace; on 25 October 2026 the job took 13 minutes 23 seconds with a warm cache.

## Branchyard and AIPlex

The two `aiplex` jobs reuse the same `by` and `fake-acp-agent` binaries as the
other tests. The CI installer checks the pinned Linux archive SHA-256 before
extracting AIPlex. Each job starts a private local stack with mock providers.
The standard path exercises [project setup](model-gateway.md#connect-a-repository),
managed and external token proxies, usage, denial and outage handling. The
federated path uses a local Branchyard server, signed turns and a wrong-audience
control. CI keeps the scrubbed JSON records for 14 days.

To reproduce on Linux x86-64 with the Rust dependencies cached, from the root:

```sh
cargo build --locked --offline -p branchyard-cli -p branchyard-runtime --bin by --bin fake-acp-agent
python3 tools/install_ci_tool.py aiplex --dest target/debug
for mode in standard federated; do
  args=()
  if [[ "$mode" == federated ]]; then args+=(--federated); fi
  python3 tools/qualify_aiplex.py --by target/debug/by --fake-agent target/debug/fake-acp-agent \
    --aiplex target/debug/aiplex --out "target/aiplex-$mode.json" "${args[@]}" || exit 1
done
```

The runner identifies a built-in server from `aiplex version` and hashes the
unified executable as one file. It checks all binary hashes again before
writing evidence and refuses a mixed build. Older split builds require an executable sibling
`aiplex-api`. The evidence describes local interoperability. Cloud IAM, external
billing and sandbox network enforcement need separate tests.

### Check the compute integration locally

The standard job runs the managed Docker scenarios against AIPlex 1.1.0
and repeats them with storage, Kubernetes and delegation against 1.2.0.
Each version has its own pinned archive digest and install directory.
The model compatibility tests still exercise 1.0.1. To repeat the original
compute checks from a Linux checkout, run these commands.

```bash
cargo build --locked --offline -p branchyard-cli -p branchyard-runtime --bin by --bin fake-acp-agent
python3 tools/install_ci_tool.py aiplex-compute --dest target/compute
python3 tools/qualify_sandboxplex.py --aiplex target/compute/aiplex
```

The check starts a private AIPlex server and uses the local Branchyard CLI.
It first attempts a run before creating any policy, then adds a one-slot
policy and correlates the branch with a settled lease. It then interrupts cleanup,
checks that another launch receives HTTP 429, and uses a fresh scheduler
process to recover the slot. Docker and the ACP
agent are test doubles. Use this to check the integration without a Docker
daemon, model credentials or a live cloud account. Verify the isolation
and cleanup of a real runner separately.

### Exercise storage, Kubernetes and delegation together

After building the Branchyard binaries above, repeat the extended CI
checks against the released AIPlex 1.2.0 binary.

```bash
python3 tools/install_ci_tool.py aiplex-extended --dest target/extended
python3 tools/qualify_sandboxplex.py --aiplex target/extended/aiplex --extended
```

CI reads the exact Rust test path from the workspace archive manifest and
passes it with `--native-test` so the replay job never needs Cargo. Both
profiles reject missing or repeated scenarios. The `sandboxplex` artifact
keeps the scenario IDs, simulated components and SHA-256 digests of the
executables for 14 days. To save a record locally, add `--out FILE` with a
new filename. A binary change during the run invalidates the record.

For changes spanning both repositories, test the neighboring AIPlex
checkout instead. Cache both repositories' dependencies first.

```bash
mkdir -p target/paired
(cd ../aiplex && GOPROXY=off go build -o ../branchyard/target/paired/aiplex ./cmd/aiplex-cli)
python3 tools/qualify_sandboxplex.py --aiplex target/paired/aiplex --extended
```

The extended check builds the Rust native integration test offline and starts
a disposable AIPlex development tenant. It holds a simulated 128 MiB Pod
through a failed deletion and refuses a 129 MiB container under a shared
256 MiB cap. After a fresh process reclaims the Pod it retries the container.
The final case starts a parent and child in the same scheduler and checks
the scheduler identity, inherited resource limits, parent generation,
deadlines and both receipts against AIPlex. The check also rejects receipts
that claim measured usage for these simulated runtimes.
The harness, Docker and kubectl are local test doubles. No model,
cluster, Docker socket or cloud account is needed.

For focused regressions run these checks from the same checkout.

```bash
cargo test --locked --offline -p branchyard-agent-sandbox -p branchyard-container
cargo test --locked --offline -p branchyard --lib -- policy::tests:: json_schema::tests:: sandbox_delegation::tests::
BY_TEST_PREBUILT_BINS=1 cargo test --locked --offline -p branchyard --test native
```

The matcher tests compare generated input with a reference implementation,
exercise long near misses and check schema compilation budgets. For browser
workflows, see [console checks](companion.md).

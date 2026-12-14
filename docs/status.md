# Status

## SandboxPlex upgrade and rollback

Branchyard 0.9.1 adds a [read-only preflight and rollback procedure](../tools/sandboxplex_compat/upgrade-rollback.md).

[Published package replay](../tools/sandboxplex_compat/results.md)

<!-- fact:sandboxplex.replay -->2026-12-13 · Linux x86_64 · Branchyard 0.8.0 and 0.9.0 with AIPlex 1.1.0 and 1.2.0. 9 passed, 5 unsafe. Staged upgrade and rollback: PASS. **BLOCK UNRESTRICTED MIXING**. Published Linux executables + wheels, disposable loopback services, SQLite WAL. Simulated Docker, Pod, ACP and HTTP scheduler delegation. No live isolation.<!-- /fact -->

Only the listed builds were measured. Check the
[unsafe transitions](../tools/sandboxplex_compat/results.md#five-unsafe-cases) before mixing releases.
Keep 0.8 writers out of managed 0.9 yards and verify each receipt.
This run did not provision cloud infrastructure.

## Branchyard 0.9.0 and AIPlex 1.2.0

On 13 December 2026 the [local compute suite](ci-gates.md#exercise-storage-kubernetes-and-delegation-together)
ran a Branchyard scheduler against a local AIPlex development tenant. The
extended scenarios used simulated Docker, kubectl and ACP harnesses. An
unconfirmed 128 MiB Pod teardown blocked a 129 MiB container under a
256 MiB team cap. A fresh scheduler verified deletion and the container
could start. A separate parent and child completed with distinct runtime
identities and two destruction receipts.

These checks used local source builds before release packaging. See the
[operator guide](sandboxplex.md) for prerequisites and upgrade order.

On the same day, a hermetic [Chromium test](companion.md) used a local
server, two repositories and a fake agent. Switching repositories or
operators during Undo cancelled the held decision. Delayed sign-in replies
did not replace the new session. Only the new operator's explicit approval
reached the agent. The host refused Unix socket creation, so the Python SDK
delegation example and the Companion and Trajectory delegation journeys
could not finish. These paths use the local delegation broker. The managed
scheduler test above uses the Rust API.

Not done: live gVisor mount sizes, Kubernetes eviction, cluster identity,
model calls or reconciliation with provider invoices.

## Branchyard 0.8.0 and AIPlex 1.1.0

Use the [model gateway](model-gateway.md) for model requests and the
[managed sandbox guide](sandboxplex.md) for compute limits. These features
have different prerequisites and different evidence.

Local qualification uses real Branchyard and AIPlex processes, a disposable
development tenant, simulated model providers and a test harness. On 13 December 2026 the local builds passed 37 of 37 standard checks and
24 of 24 federated checks. The compute test confirmed refusal without a
policy, reservation and settlement, and capacity retention across a failed
cleanup until a fresh process reclaimed it. The container tests use simulated
Docker responses. Warm-pool tests operate on
local Git worktrees. See [CI checks](ci-gates.md) for how to repeat them.

Not done: production identity, real Docker or gVisor isolation, live models,
cloud capacity and billing reconciliation against provider invoices. Confirm
these separately for your deployment.

## Earlier release evidence

Updated 3 December 2026 for [v0.6.0](https://github.com/vamsiramakrishnan/branchyard/releases/tag/v0.6.0), commit `2dd5832e`. Dates below identify the runs that support each claim. Earlier runs retain their original scope and version.

## Release and distribution

The 3 December [release workflow](https://github.com/vamsiramakrishnan/branchyard/actions/runs/47066550078) passed. All six native smoke jobs installed the staged packages on matching runners. The **separate [Verify foundation run](https://github.com/vamsiramakrishnan/branchyard/actions/runs/47066476706) failed** on the same commit. In [coverage shard 2/3](https://github.com/vamsiramakrishnan/branchyard/actions/runs/47066476706/job/144114656536), `branchyard-cli::map::no_more_branches_run_at_once_than_the_concurrency` recorded two timeouts and failed its assertion.

| Published on GitHub Releases | Targets or contents |
|---|---|
| Portable CLI (`by`), server and bridge | Separate archives for macOS and Linux musl, each on x86_64 and arm64 |
| Feature-enabled runtime | Linux GNU x86_64 and arm64 packages with PostgreSQL and Microsandbox support. The patched external Microsandbox 0.7.3 runner ships for Linux x86_64. |
| Python, plugins and installation | Python wheel and sdist, SDK, plugin, skill and setup-skill archives, bootstrap and package installer scripts, Homebrew formula |
| Manifests and integrity | `dist-manifest.json`, `runtime-images.json`, `microsandbox-runtime.json`, runtime provenance and checksums |

The [release assets](https://github.com/vamsiramakrishnan/branchyard/releases/tag/v0.6.0) are the distribution record. The [install guide](distribution.md#prebuilt-binaries) lists host requirements.

## The words

| Evidence level | What it establishes |
|---|---|
| Built | The implementation ships in the named build or Cargo feature. |
| Hermetically tested | A repeatable test exercised the path with controlled dependencies. The record names any fake harness, provider or upstream. |
| Live-qualified | The named binary or service passed the stated checks in the recorded environment. For a harness profile, every scenario must pass against the real local harness. A partial run has at least one failing scenario. |
| Sandbox-qualified | A named provider passed the stated checks, or a named workload ran inside it. The record identifies which. |
| Production-validated | A deployment record covers representative traffic, operating duration, failure and recovery. No cited run establishes this level. |

An **unqualified** profile has no recorded live run. **Design** identifies a proposed implementation.

## How it runs today

`by` runs the local engine as the current user, with a worktree per branch and SQLite state. In server mode, `by serve` and `by worker` dispatch the same engine. Local processes are the default. Operators can enable sandbox providers and use the `postgres` feature for shared queue and state. The separate `branchyard-node` service in the [architecture](design.md#4-deployment-and-ownership) remains a design. See [execution modes](modes.md).

## Subsystems

| Subsystem | Evidence and limits |
|---|---|
| Local engine, delegation and fleet | On 9 October, real Claude Code children passed all 12 delegation scenarios. The run missed its cost and friction targets. On 1 November, `by fan` and `by run` ran Claude Code, Codex and Antigravity attempts on the same task. The console followed the attempts and a judge selected a candidate. Fleet failover has hermetic coverage. [Delegation results](dogfood/round5/README.md#result) · [Round 6](dogfood/round6/README.md) · [Fleet tests](fleet.md#code-and-tests) |
| Server, worker and PostgreSQL | On 27 October, concurrent turns survived server restart on SQLite and a server kill with a worker on PostgreSQL 16.15. On 28 October, the server suite used a remote PostgreSQL 16 instance on GCE over SSH. A multi-host server fleet sharing one database still lacks a qualification record. [Restart runs](server.md#run-live-on-27-october-2026) · [Remote database run](remote-validation-2026-10-28.md#results) |
| Browser console | On 29 October, the GCE console workflow exercised continuation, output acceptance and restart recovery. On GKE, AGY 1.4.9 produced a CSV inside a Substrate gVisor actor and passed preview, download and acceptance. The v0.6.0 Board, Changes, Trajectory and Tools screenshots use a scripted harness. Web Push has a mock-service test. [Console runs](console-validation-2026-10-29.md) · [Screenshot fixtures](../assets/screenshots/README.md) · [Companion](companion.md) |
| Shared skills and agents | Turns can mount built-in, digest-trusted repository, personal and pulled AIPlex skills. Users can publish, share, fork and pull skills or invoke a shared agent. Branchyard verifies the bundle digest and pull receipt, applies the configured trust floor and reports outcomes to the originating access point. On 3 December, the two merged PRs reported a nine-principal SkillsPlex and AgentPlex sharing run against `aiplex dev`, including earned promotion from unverified through emerging to trusted. [Branchyard #83](https://github.com/vamsiramakrishnan/branchyard/pull/83) · [AIPlex #27](https://github.com/vamsiramakrishnan/aiplex/pull/27) |
| Memory | On 7–8 November, tests exercised scrubbed turn-end observations, deterministic consolidation of repeated corrections and failed checks, and human review. Approval writes a personal or repository skill bundle. Fake-agent, SQLite and PostgreSQL tests cover repeat runs and scope isolation. Server-registry publication remains a design. Not done: a live model run that discovers and reuses a consolidated memory. [Memory build record](memory.md#9-build-plan) · [Engine tests](../crates/branchyard/tests/memory.rs) |
| Model budgets | The gateway checks rolling and calendar token or USD limits before dispatch. Windows can apply across the repository or per actor, branch or DAG. Hermetic tests on 2 December covered per-actor enforcement, DAG attribution and daylight-saving boundaries. Calls already in flight can finish above the limit. [Budget rules](model-gateway.md#budgets) · [Integration tests](../crates/branchyard/tests/aiplex_enterprise.rs) |
| AIPlex model gateway | The 2 December reports used real `by` 0.5.0 and `aiplex dev` on loopback, a scripted harness and mock providers. **Standard 36/36** covered token-proxy routing and a QuotaPlex 429 that preserved `Retry-After` and stopped fallback. **Federated 24/24** covered a server-signed Ed25519 turn token and rejection of a wrong audience. Branchyard #83 reported both totals again on 3 December. Not done: cloud WIF/STS exchange or paid model calls through AIPlex. [Standard report](evidence/aiplex-control-plane-2026-12-02.json) · [Federated report](evidence/aiplex-signed-token-2026-12-02.json) |
| Direct model gateway and provisioning | On 16 October, DeepSeek Harness, Claude Code and Codex ran turns against real model endpoints through the gateway. On 27 October, Claude Code and Qwen Code exercised the Z.ai login path. [Model gateway](model-gateway.md) · [Provider login runs](harness-lifecycle.md#through-a-gateway-provider) |
| Connectors, effects and triggers | On 29 October a scripted turn used the real Anvil gateway and GKE workload identity. Bucket IAM allowed the read. A mutation under the read-only grant made no upstream call. External trigger delivery and human connector sign-in still lack live records. [Identity run](atomic-knowledge-validation-2026-10-29.md#live-gke-wif-and-protected-mcp) · [Connector tests](connectors.md#tests) · [Triggers](triggers.md) |
| File guard | On 27 October, Pi 1.4.0 exercised the read-only and edit-worktree presets on Linux. On 28 October, Landlock ABI 8 on GCE refused an out-of-scope write. [File guard](modes.md#the-file-guard) · [Host probes](remote-validation-2026-10-28.md#results) |
| Repository sync | The 3 October suite exercised directory and Git backends and in-process stand-ins for S3, Cloud Storage and Azure. Cloud object-store replication has hermetic coverage. [Validation](validation.md#passed-locally) · [Sync](sync.md) |
| SDKs | Python and Rust clients ship in source. On 25 October, the Python examples ran against Gemini CLI. The release workflow also built and imported the packaged Python SDK. The workspace marks its Rust crates private. A TypeScript client remains unimplemented. [SDKs](sdk.md) · [Workspace manifest](../Cargo.toml) |

## Remote execution

| Path | What ran |
|---|---|
| Named compute presets | The operator's `/admin` page plans GCE or GKE setup. An operator applies the plan. A developer selects the configured preset with `by run --remote --env ID`. Admission checks tenant, harness and provider policy. The claiming worker resolves the preset again. The 8–9 November evidence covers hermetic planning, worker-label matching, direct-task execution and error projection. A `ready` preset means an eligible worker can claim it. The runtime and image are checked at launch. [Admin console](admin-console.md) · [Direct tasks](server.md#direct-tasks-on-a-preset) · [Projection fix #74](https://github.com/vamsiramakrishnan/branchyard/pull/74) |
| SSH, HTTP and recipes | On 28 October, AGY 1.4.8 wrote, checked, diffed and merged on GCE over native SSH, through the remote HTTP server and with directory and SSH recipes. These recipes used private directories on the host. [Remote run](remote-validation-2026-10-28.md#results) |
| Agent Substrate | On 28 October, real AGY 1.4.8 tasks and separate lifecycle checks passed on gVisor and microVM in both GCE-hosted kind and GKE. The model tasks used unrestricted egress. [Runtime matrix](remote-validation-2026-10-28.md#results) |
| Microsandbox | On 28 October, AGY 1.4.8 completed a GCE KVM task. On 2 November, the patched 0.7.3 runner passed all 20 adapter tests on GCE, including guest RAM bounds and snapshot restore. The patched-runtime run used no model. Host RSS and egress confinement remain unqualified. [Model task](remote-validation-2026-10-28.md#results) · [Patched runtime](remote-validation-2026-11-02-gce.md) |
| Native GKE Agent Sandbox | On 2 November, the Rust provider passed exec, transfer, cancellation, network and cleanup checks on managed gVisor and Kata microVM under both network policies. The run covered provider conformance only. The optional Kata OOM probe was inconclusive. [GKE record](evidence/gke-native-2026-11-02/README.md) |
| Native container provider | On 2 November, direct Docker/runsc probes on GCE passed installation, filesystem, resource, network and cleanup checks. The Branchyard adapter has separate fake-Docker tests. An engine turn through that adapter remains unqualified. [GCE record](evidence/gce-container-2026-11-02/README.md) · [Adapter tests](container-sandbox.md) |

## Harness drivers

<!-- fact:profiles.summary -->18 driver profiles cover 15 of 16 harness targets: 12 live-qualified, 0 partial and 6 unqualified.<!-- /fact -->

Each report below covers the local harness protocol. The [remote execution records](#remote-execution) identify the providers and workloads exercised in sandboxes. [Compatibility](compatibility.md) defines the permission and steering columns.

<!-- fact:profiles.table -->

| Harness | Profile | Status | Live run (local process) | Permissions answered | Steer |
|---|---|---|---|---|---|
| Claude Code | `claude-code-stream-json` (default) | live-qualified | 9 of 9 pass, 2026-11-04, 2.1.318 (Claude Code) ([report](qualification/claude-code-stream-json.json)) | live-tested | live-tested |
| Claude Code | `claude-code-acp` (alternate) | live-qualified | 9 of 9 pass, 2026-09-26, 0.81.2 ([report](qualification/claude-code-acp.json)) | live-tested | live-tested |
| Codex | `codex-app-server` (default) | live-qualified | 9 of 9 pass, 2026-11-01, codex-cli 0.166.0 ([report](qualification/codex-app-server.json)) | live-tested | live-tested |
| Codex | `codex-acp` (alternate) | unqualified | not run | contract-only | not verified |
| Antigravity | `antigravity-acp` (default) | live-qualified | 9 of 9 pass, 2026-11-01, 1.4.12 ([report](qualification/antigravity-acp.json)) | live-tested | not verified |
| Antigravity | `antigravity-stream-json` (alternate) | live-qualified | 9 of 9 pass, 2026-11-01, 1.4.12 ([report](qualification/antigravity-stream-json.json)) | — | — |
| Oh My Pi | `oh-my-pi-acp` (default) | live-qualified | 9 of 9 pass, 2026-11-01, omp/18.15.0 ([report](qualification/oh-my-pi-acp.json)) | live-tested | not verified |
| DeepSeek Harness | `deepseek-harness-acp` (default) | live-qualified | 9 of 9 pass, 2026-11-01, 0.2.1-rc.5 ([report](qualification/deepseek-harness-acp.json)) | live-tested | not verified |
| Gemini CLI | `gemini-cli-acp` (default) | live-qualified | 9 of 9 pass, 2026-11-01, 0.66.0 ([report](qualification/gemini-cli-acp.json)) | live-tested | not verified |
| OpenCode | `opencode-acp` (default) | live-qualified | 9 of 9 pass, 2026-11-01, 1.19.5 ([report](qualification/opencode-acp.json)) | live-tested | not verified |
| Pi | `pi-rpc` (default) | live-qualified | 9 of 9 pass, 2026-10-25, 1.4.0 ([report](qualification/pi-rpc.json)) | — | live-tested |
| Goose | `goose-acp` (default) | unqualified | not run | contract-only | not verified |
| Aider | none | not built | — | — | — |
| Cursor CLI | `cursor-acp` (default) | unqualified | not run | contract-only | not verified |
| GitHub Copilot CLI | `github-copilot-acp` (default) | unqualified | not run | contract-only | not verified |
| Amp | `amp-stream-json` (default) | unqualified | not run | — | — |
| Qwen Code | `qwen-code-acp` (default) | live-qualified | 9 of 9 pass, 2026-10-25, 0.26.0 ([report](qualification/qwen-code-acp.json)) | live-tested | not verified |
| Kimi CLI | `kimi-cli-acp` (default) | unqualified | not run | contract-only | not verified |
| Hermes | `hermes-acp` (default) | live-qualified | 9 of 9 pass, 2026-11-02, Hermes Agent v0.19.0 (2026.7.20) ([report](qualification/hermes-acp.json)) | live-tested | not verified |

<!-- /fact -->

## Hooks per harness

On 24–25 October, models in Claude Code, Codex, Gemini CLI, Qwen Code, DeepSeek Harness, Pi, Oh My Pi, OpenCode, Hermes and Antigravity repeated a note delivered by the hook. The 25 October run installed the hooks with `by setup --yes` in private homes. Copilot CLI, Droid, Cursor and Kiro have payloads derived from their documentation. Amp has a fake-host test. Goose exposes no context hook. [Hook versions and results](harness-hooks.md)

## Crates

The [workspace manifest](../Cargo.toml) lists the <!-- fact:workspace.crate_count -->27<!-- /fact --> crates. The [validation record](validation.md#passed-locally) describes their test suites, including the Herdr plugin’s fake-host test.

## Vendored sources

The repository pins <!-- fact:vendor.files -->281<!-- /fact --> vendored files. [Patch records](../vendor.patches.json) identify local changes and their upstream commits. See [vendoring](vendoring.md) and [third-party notices](../THIRD_PARTY.md).

## What has not been run

Not done: sustained production load and recovery across multiple server hosts, a cloud model turn dispatched from a preset produced by the admin planner, a console terminal attached to a retained remote allocation, or a multi-tenant AIPlex deployment under production traffic. The [live testing checklist](testing-live.md) gives the procedures for further qualification.

## Keeping this page honest

Record each new result here with its date, environment and evidence. Run `python3 tools/check_docs.py` for local links and anchors and `python3 tools/docs_facts.py --check` for the generated regions.

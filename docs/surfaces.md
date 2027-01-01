# Surfaces

Every Branchyard operation means the same thing wherever it is reached. This page lists each operation and option against each surface, and says why wherever one is refused.

Surfaces:

- **SDK**: the Rust crate `branchyard` (`Yard`, `Branch`, `TaskBuilder`, `Delegate`), in-process.
- **by**: the `by` command on a local repository.
- **by --remote**: the `by` command against a server: `--remote URL` (or `BRANCHYARD_REMOTE`), with `--token-file`, `--repo` and `--ca-file` (or their `BRANCHYARD_*` variables), before or after the command.
- **HTTP**: the server's API (`by serve`; see [the server reference](server.md)).
- **client**: `branchyard-client`, the typed Rust client of that API.
- **delegation**: a harness acting as its branch through `by` in its shell, the Python module, `Delegate` in Rust, or the MCP tools (`by mcp`). The four reach one set of operations and give the same answers ([delegation](delegation.md)); they work in local mode and on a server that allows delegation.
- **workspace manager MCP**: an external operator agent starts `by mcp manager --url URL --token-file FILE`, with optional `--ca-file FILE`. Its separate HTTP credential reaches the same authorized project, workspace, session, artifact, lifecycle and operation actions as the console. It refuses managed harness turns and never adds account authority to the delegation tools. See [workspace management](workspace-management.md).

The server registers <!-- fact:http.route_count -->162<!-- /fact --> routes; each is documented in [the server reference](server.md) or on this page, and `tools/docs_facts.py --check` fails when one is not.

The external manager bounds each tool's text and structured JSON payload to
32 KiB. Larger responses return an explicit error with small identifiers and
cursors. Artifact previews default to 25 rows. Narrow the preview or request a
focused calculation instead of loading a large document into the lead's context.

The manager's `workspace_action` requires `revision` from `inspect_workspace`,
alongside the workspace, action and idempotency key. A `revision_conflict` is
returned without an automatic retry. Inspect again before explicitly proposing
a new action with a new key.

The manager's `list_execution_presets` tool lists the execution presets offered
to the caller's tenant (optionally scoped to a `workspace_id`). Its
`start_session` takes an optional `preset`, the execution preset ID that
`StartSessionRequest::preset` carries over HTTP, and has no `provider` or
`provision` argument. A server with `require_workspace_execution_presets`
answers a start that omits `preset` with `preset_required`.

The PR gateway exposes `GET /v1/workspaces/{workspace}/sessions/{session}/pr`
for cached PR/check observations. `POST /v1/workspaces/{workspace}/sessions/{session}/pr`
accepts optional `title`, `base` and `draft`; `POST /v1/workspaces/{workspace}/sessions/{session}/pr/refresh`
accepts `{}`. Both POST routes require `Idempotency-Key` and return the existing
durable operation envelope with status 202. The embedding server supplies live
console authorization and queue callbacks. See [workspace management](workspace-management.md).

The standard server now installs the runtime and PR gateways. Session creation
accepts a typed `provider` subject to the ordinary operator allowlist. Resource
actions and PR jobs use native branch locks and the shared durable queue, pinned
to their execution host. Successful operations expose `result.runtime` or
`result.pull_request`. Uncertain publication stays interrupted on same-key retry.
Profiles without routed tool approvals also need explicit `unapproved_tools`
acknowledgment, default false, plus the server operator's permission.

**yes** means supported; **no** gives the reason; a server opt-in is named where the server's operator must allow something first.

## Branch operations

| Operation | SDK | by | by --remote | HTTP | client | delegation |
|---|---|---|---|---|---|---|
| Run a task on one branch | `TaskBuilder::run` | `run [--json]` | yes | `POST …/tasks` | `submit_task` | `spawn` creates a child instead |
| Fan out to several harnesses | `run_on` | `fan [--json]` | yes | `harnesses` in the task | yes | no: a child has one harness; spawn one per harness |
| Check a [rig](rigs.md) and print its plan | no: the planner is the CLI's (`rig::plan`); build `Seats` yourself | `rig check` | the same, locally: nothing is sent | n/a | n/a | n/a |
| Run a rig's root seat | `TaskOptions::seats` with `delegation` | `rig run` | server opt-in `--allow-delegation` | `seats` in the task | yes | no: a child's seats come from its parent's rig |
| Continue a branch | `Branch::send` | `send` | yes, `--retry` too | `POST …/send`, `retry` for `--retry` | `send` | `send`, to a descendant, returning once its turn started |
| `send --json` (`Sent`) | the SDK returns the `Branch` | yes | yes | the operation's `branches` | yes | yes |
| Fork | `Branch::fork` | `fork` | yes | `POST …/fork` | `fork` | no: children start from a revision, not a session |
| Reincarnate ([lifecycle](lifecycle.md#reincarnation)) | `Branch::reincarnate` | `reincarnate` | yes | `POST …/reincarnate` | `reincarnate` | no: not a delegation operation; act as the branch's owner instead |
| List, show | `branches`, `branch` | `ls [--active] [--status STATUS]`, `show` | yes | yes | yes | `children`, `inspect` |
| Diff | `Branch::diff` | `diff [--stat] [--json]` | yes | yes | yes | no: `inspect` reports the candidate |
| Event log | `events`, `events_since` | `log` | yes | `GET …/events?cursor` | `events` | `events` |
| Activity across branches from a cursor | `Yard::events_since`, `wait_for_events` | `watch` | `watch` | SSE stream | `stream` | no |
| Validated merge | `Yard::merge`; `Yard::merge_at` only if the branch still offers the commit you name | `merge [--rm] [--json]` | yes | `POST …/merge` | `merge` | `integrate`, into the acting branch only |
| Remove | `Yard::remove` | `rm [--json]` | yes | `DELETE …` | `remove` | no |
| Cancel a turn and its subtree | `Yard::cancel` | `cancel` | yes, with the server's authority | `POST …/cancel` | `cancel` | `cancel`, descendants only |
| Steer a running turn ([harness support](harness-integration.md#steering-a-running-turn)) | `Branch::steer`, `Yard::steer_as`; `steer_state`, `wait_steer` follow it | `send --steer` | yes, as the server's caller | `POST …/steer` | `steer` | `steer` (`by send --steer`, `branchyard.steer`, `Delegate::steer`, MCP), descendants only |
| Harness profiles | `Yard::harnesses` | `harnesses` | yes, the server's `PATH` | `GET /v1/harnesses` | `harnesses` | no |
| Recover stopped turns | `Yard::recover`, `Yard::open` | on every open | the server, at start and every 30 s | n/a | n/a | n/a |
| List checkpoints ([checkpoints](checkpoints.md)) | `Branch::checkpoints`; `recorded_checkpoints` from events | `show`, `log` | yes, from the event log | the `checkpoint` events | `events` | no: `events` shows them |
| Fork at a checkpoint | `Branch::fork_at` | `fork --at N` | yes, a fork operation; the session line from the new branch's `forked_at` event | `POST …/fork` with `at` (`404 unknown_checkpoint` before anything is queued) | `fork` (`ForkRequest::at`) | no: children start from a revision |
| Rewind to a checkpoint | `Branch::rewind` | `rewind --to N` | yes, the same note, question and output | `POST …/rewind` (`RewindRequest`, `Rewound`), not an operation: it holds the branch while it runs | `rewind` | no: not a delegation operation |
| Try a branch in this checkout | `Yard::try_on`, `try_off`, `try_status`, `try_recover` | `try`, `try --off`, `try --status` | no: the server's checkout is not yours; refused | no | no | no |
| Compare attempts | `Yard::compare`, `fan_branches`, `diff_between`; `compare_attempt`, `mark_unique`, `diff_files` | `compare` | yes, but not `--check` or `--diff` | from branches, events and diffs | the same | no |
| Watch and act from a phone ([companion](companion.md)) | n/a | `serve --app`, `serve token new --link` | n/a | `/app/`, the same API under the caller's scopes | `Client::me`; Python `Client.me`, `push_info`, `subscribe_push`, `unsubscribe_push`, `test_push` | no |

## Task options

Native sandbox defaults live in `[container]` or `[agent_sandbox]`, selected by
`[defaults] provider = "container"` or `provider = "agent_sandbox"`. Both tables
require a registry digest-pinned `image` and accept `cpus`, `memory_mib` or its
`memory` alias, and `pass_env` variable names. Container runtimes are `gvisor`
and `runc`; Agent Sandbox runtimes are `gvisor` and `microvm`. Agent Sandbox also
requires an operator-controlled `context` and `namespace`. Both default to
`gvisor` and `network = "deny"`; `unrestricted` must be selected explicitly.
These tables reject retained allocations, lifecycle scripts and daemon or
kubeconfig executable overrides. Agent Sandbox also accepts `warm_pool` (1 to 100), a count of sandboxes the cluster keeps booted ahead of time ([GKE](agent-sandbox-gke.md#warm-pool)). User and project tables merge key by key.
Guided project setup preserves and can select existing native sections, includes
their private-home credential choices, and leaves workload readiness unverified.

| Option | SDK | by | by --remote | HTTP | client | delegation |
|---|---|---|---|---|---|---|
| Harness, name, base, budget, check | yes | yes | yes | yes | yes | yes, bounded by the envelope |
| Stall detection ([lifecycle](lifecycle.md#stall-detection)) | `Budget::stall_after`/`stall_action` | `--stall-after`, `--stall-action` | yes | `budget.stall_after_seconds`/`stall_action` | yes | the caller's own, not part of the envelope |
| Policy: allow, deny, rules | `Policy` | `--yes`, default deny | yes | `policy` | yes | the parent's, narrowed by `deny` |
| Policy: ask | `Policy::ask` | `--ask` | no: the harness runs on the server, which has no terminal | no, same | no, same | no: a child inherits its parent's policy |
| `isolated` | yes | `--isolated` | yes | yes | yes | inherited |
| `command` | yes | `--command` | server opt-in `--allow-client-commands` | same | same | inherited for the same harness |
| Provider: Microsandbox, Substrate, Container, Agent Sandbox | `TaskOptions::provider` | `--provider` | server admission and operator presets; `pass_env` and connection credentials are the server's | `provider`, or an approved execution `preset` | yes | inherited; a sandboxed turn gets no tools |
| Delegation envelope | `TaskOptions::delegation` | `--delegate [DEPTH]`, with `--helpers ID,ID` for the harnesses children may run (the envelope's `harnesses`; the harness's own profile only without it) | server opt-in `--allow-delegation` | `delegation` (its `harnesses` list is the same) | yes | a child gets a narrower one |
| Rig seats ([rigs](rigs.md)) | `TaskOptions::seats` | `rig run` | server opt-in `--allow-delegation`; each seat's provisioning under the same rules as provisioning below | `seats`, on task requests only | yes | a child gets the seats below its own |
| Allow delegation commands | `Policy::allow_delegation_commands` | `--allow-delegation` | server opt-in `--allow-delegation` | `allow_delegation` | yes | inherited |
| Unapproved tools | `TaskOptions::unapproved_tools` | `--allow-unapproved-tools` | server opt-in `--allow-unapproved-tools` | `unapproved_tools` | yes | inherited |
| Check the harness first ([before a run](harness-lifecycle.md#before-a-run)) | n/a | on by default for `run`, `fan` and `send`; `--no-preflight` skips | no: the server's router and workers decide | n/a | n/a | no |
| Provisioning: secrets ([provisioning](provisioning.md)) | `Provisioning::secrets`, with `isolated` or a sandbox provider | `--secret NAME[=VAR\|=@FILE]`, read from your environment or files | `--secret NAME` only: the server reads each from the source its operator defined with `by serve --secret`; a named source is refused | `provision.secrets`, names only; `403 secret_not_allowed` for one the server does not define | yes | inherited, with the parent's sources |
| Provisioning: MCP servers | `Provisioning::mcp_servers` | `--mcp NAME=COMMAND` | server opt-in `--allow-client-commands`: the server runs them | `provision.mcp_servers`, same opt-in | yes | inherited |
| Provisioning: instructions, model, effort, telemetry, auth method | `Provisioning` | `--instructions FILE`, `--model`, `--effort`, `--telemetry URL\|off`, `--auth` | yes; `by` reads the instructions file and sends its text | `provision` | yes | inherited |

`by run` and `by fan` select native providers with `--provider container` or
`--provider agent-sandbox`. Both reuse `--image`, `--cpus`, `--memory` and
`--pass-env`. Agent Sandbox requires `--kube-context` and `--kube-namespace`.
`--sandbox-runtime gvisor` is the default; `runc` applies only to Container and
`microvm` only to Agent Sandbox. `--sandbox-network deny` is the default;
`unrestricted` permits ordinary networking. Container permits cloud metadata;
Agent Sandbox retains its provider-defined GKE metadata blocks.
These allocation-wide choices do not implement a required per-exec hostname
allowlist. Native providers refuse `--keep-sandbox`, snapshot controls,
`--live-branch` and another provider's connection flags. A Container image must
already be present on the worker. The native image supplies the harness, so
local harness inventory and login checks do not determine its readiness.

## Delegation operations as a person

A person acts with their own authority, or the server's, bounded by the branch's envelope exactly as a harness is.

| Operation | SDK | by | by --remote | HTTP | client |
|---|---|---|---|---|---|
| Spawn a child of a branch | `Branch::delegate`, then `Delegate::spawn` | `spawn --parent` | yes; server opt-in `--allow-delegation` | `POST …/spawn` | `spawn` |
| Fill a rig seat | `Spawn::seat` | `spawn --parent B --seat S` | yes | `seat` in the spawn | yes |
| Inspect | `Delegate::inspect` | `inspect` | yes | `GET …/inspection` | `inspect` |
| Events page from a cursor | `Delegate::events` | `events` | yes | `GET …/event-page` | `event_page` |
| Integrate a child into its parent | `Delegate::integrate` | `integrate` | yes | `POST …/integrate` | `integrate` |
| Run a branch's check on its current work, as integrating it would, integrating nothing ([delegation](delegation.md#the-cli)) | `Delegate::check` → `CheckReport` | `check BRANCH` | no: a check runs on the repository's host | none | none |
| Set a settled child aside, never run again | `Yard::discard`, `Delegate::discard` | `discard [--reason TEXT]` | yes, with the server's authority | `POST …/discard` | `discard` |
| Integrate several children together, checked once, all or none ([delegation](delegation.md#integrating-several-children)) | `Delegate::integrate_all` → `MergedAll` | `integrate a b c` | yes | `POST …/integrate` with `with`; the result's `merged_all` | `integrate_all` |
| Wait for branches to settle, all or the first ([delegation](delegation.md#waiting-on-children)) | `Yard::wait_for`, `Delegate::wait_for` → `Waited` | `wait BRANCH... [--any] [--timeout S]` | yes; each request capped at 30s, asked again past it | `POST /v1/repos/{repo}/wait` | `wait_for` |
| Children | `Branch::descendants`, `Delegate::children` | `children` | yes | `GET …/children` | `children` |
| Advice before choosing a child's harness ([fleet](fleet.md#advice)) | `Delegate::advise`, `Yard::advise` → `Advice` | `fleet advise "<subtask>" [--kind K]` | no: routing is local only | none | none |
| Say why a child's harness was chosen, recorded on it | `Spawn::why` | `spawn --why TEXT` | yes | `why` in the spawn | `why` |
| A branch's graph: children, dependencies, revision ([task graphs](graph.md)) | `Yard::graph`, `Delegate::graph` | `graph show` | yes | `GET …/graph` | `graph` |
| Apply a graph proposal, all or nothing | `Delegate::apply_graph` | `graph apply --parent` | yes; server opt-in `--allow-delegation` for spawns | `POST …/graph`; `409 stale_revision` | `apply_graph` |
| Spawn a child that waits for siblings | `Spawn::depends_on`, `after` | `spawn --depends-on [--after integrated]` | yes | `depends_on`, `after` in the spawn | yes |
| Bind a child to scratch areas | `Spawn::bindings` | `spawn --bind NAME:ACCESS` | yes | `bindings` in the spawn | yes |
| Go on with what a stopped engine left: dependents no engine started, children ready to land, parents to wake | `Yard::resume_graph`, `Yard::wait_here` | `graph resume` | no: every server and `by worker` does it every 30 s, one claim winning | n/a | n/a |
| Ask the branch's parent a question, optionally waiting for an answer | `Delegate::ask` | `ask "<text>" [--wait SECS] [--key KEY]` | yes; capped at 120s | `POST …/ask` | `ask` |
| Report to the branch's parent | `Delegate::report` | `report "<text>"` | yes | `POST …/report` | `report` |
| Escalate to the parent, or further up if a rig seat allows | `Delegate::escalate` | `escalate "<text>"` | yes | `POST …/escalate` | `escalate` |
| Answer a descendant's message | `Delegate::answer` | `answer <message-id> "<text>"` | yes | `POST …/answer` | `answer` |
| The branch's own inbox | `Delegate::inbox` | `inbox [--unread]` | yes | `GET …/inbox` | `inbox` |
| List the message kinds `by message --kind` accepts, built-in and from `[[messaging.kinds]]` ([messaging](messaging.md)) | `Yard::message_kinds` | `kinds [--json]` | no: reads this machine's configuration | no | no |
| Message a sibling, of a registered kind, read at its next turn ([messaging](messaging.md)) | `Delegate::message` | `message TO "<text>" [--kind K] [--payload JSON] [--key KEY] [--deadline DURATION]` | yes | `POST …/message` | `message` |

`by --remote` prints the same JSON as `by` for each, and the same `{"error": {"kind", "message", "next", "detail"}}` for refusals; tests compare them. [The `--json` contract](#the---json-contract) below says what every command does with it. Outside a harness every messaging command needs `--as <branch>`, since there is no other way to say who is asking; see [delegation](delegation.md#inbox). A message to a branch with a running turn is steered into it on every surface (`SteerDelivery`, the default `DeliveryHook` of every `Yard`), and otherwise delivered at its next turn's start; `Activity::MessagesDelivered` (`messages_delivered` in `by log --json`) records which ([delegation](delegation.md#delivery)).

A harness reaches the same waits and integrations: `by wait`, `branchyard.wait_any`/`wait_all`, `Delegate::wait_for` and the MCP `wait` tool; `by integrate a b`, `branchyard.integrate("a", "b")`, `Delegate::integrate_all` and the MCP `propose_integration` with `branches`. A harness whose turn ends while its children run is woken when they settle, on every surface ([delegation](delegation.md#waiting-on-children)); `by run --no-wake` and `Envelope::no_wake` opt out.

A harness reaches the same graph operations: `by graph`, `branchyard.graph`/`apply_graph`, `Delegate::apply_graph` and the MCP `apply_graph` and `graph` tools, with the same `stale_revision`, `denied` and other refusals ([task graphs](graph.md#surfaces)).

A harness in a rig fills a seat with `by spawn --seat`, `branchyard.spawn(seat=...)`, `Spawn::seat` or the MCP `spawn` tool's `seat`; every surface refuses a spawn without a seat in a rig, a seat outside one, and a seat its own seat does not delegate to, with the same `denied` error.

## Artifacts and scratch areas

Knowledge and design skills run through the optional Python artifact toolkit,
not new server routes or delegation permissions. The installed folder index
progressively routes to source capture, tables, cleaning, calculations, claim
checks, layout inspection and design guidance. See [knowledge skills](knowledge-skills.md)
for commands, provenance contracts, runtime requirements and review limits.

See [storage](storage.md). Reads follow the delegation tree: a branch reads what it or its ancestors or descendants published or own; a sibling needs an explicit share. Every surface reaches them now: local mode, delegation (`by`, Python, `Delegate`, MCP, inside or outside a harness with `--branch`), `by --remote` (always `--branch`, since there is no harness to delegate as), the server's HTTP API and `branchyard-client`.

| Operation | SDK | by | by --remote | HTTP | client | delegation |
|---|---|---|---|---|---|---|
| Publish a file as an artifact | `Yard::publish_artifact`, `Branch::publish` | `artifact publish FILE [--name] [--label K=V]` | yes, `--branch` required | `POST …/artifacts` | `Repo::publish_artifact` | `publish_artifact` |
| List readable artifacts | `Yard::artifacts`, `Branch::artifacts` | `artifact list` | yes | `GET …/artifacts` | `Repo::artifacts` | `list_artifacts` |
| Read an artifact's bytes | `Yard::read_artifact`, `Branch::read_artifact` | `artifact get ID --out PATH` | yes | `GET …/artifacts/{id}` (metadata), `.../content` (bytes) | `Repo::read_artifact` | `get_artifact` |
| Share an artifact with another branch | `Yard::share_artifact` | `artifact share ID --to BRANCH` | yes | `POST …/artifacts/{id}/share` | `Repo::share_artifact` | `share_artifact` |
| Create a scratch area | `Yard::create_scratch` | `scratch create NAME` | yes | `POST …/scratch` | `Repo::create_scratch` | `create_scratch` |
| List reachable scratch areas | `Yard::scratch_areas` | `scratch list` | yes | `GET …/scratch` | `Repo::scratch_areas` | `list_scratch` |
| Share a scratch area | `Yard::share_scratch` | `scratch share NAME --to BRANCH` | yes | `POST …/scratch/{name}/share` | `Repo::share_scratch` | `share_scratch` |
| Acquire a scratch area's writer lock | `Yard::lock_scratch` | `scratch lock NAME` | yes | `POST …/scratch/{name}/lock` | `Repo::lock_scratch`; Python `Repo.lock_scratch` | `lock_scratch` |
| Release a scratch area's writer lock | `Yard::unlock_scratch` | `scratch unlock NAME` | yes | `POST …/scratch/{name}/unlock` | `Repo::unlock_scratch`; Python `Repo.unlock_scratch` | `unlock_scratch` |
| A scratch area's lock state | `Yard::scratch_lock_state` | n/a | n/a | `GET /v1/repos/{repo}/scratch/{name}/lock` | `Repo::scratch_lock_state`; Python `Repo.scratch_lock_state` | n/a |
| A turn's authorized scratch areas | n/a: set automatically | `BRANCHYARD_SCRATCH_<NAME>` (local), a mount (Microsandbox); none (Substrate) | n/a: the server has no turn's environment to expose to a remote caller | n/a | n/a | same |

A remote caller reaches the scratch area's directory only through `lock`/`unlock` and whatever harnesses the server runs; there is no route that reads or writes its files directly (see `docs/storage.md`).

## Storage

| Store | SDK | by | server |
|---|---|---|---|
| SQLite, `.branchyard/state.db` | `Yard::open` | yes | the default, with `DATA-DIR/state.db` for operations |
| PostgreSQL | `Yard::open_postgres`, `postgres` feature; appends to one repository take its feed lock (a session advisory lock), and a conflicting write is retried with jittered pauses, at most 50 attempts in 10 s | no: local `by` opens `state.db`; only `by hook` and `by statusline` read it (read-only, `glance::read_postgres`, the database `[serve] config` names, `postgres` feature) | `--database`, `postgres` feature |
| Artifact bytes | `.branchyard/artifacts/` | same | each served repository's own `.branchyard/artifacts/`; served remotely (see [storage](storage.md#remote-mode)) |

## Output types

Every result a surface returns is the SDK's serde form: `BranchInfo`, `RecordedEvent`, `Activity`, `Merged`, `HarnessInfo`, `Inspection`, `Spawned`, `Sent`, `Steer`, `EventPage`, `Children`, `Cancelled`, `Recovery`, `FeedPage`, `ArtifactRef`, `ScratchArea`, `ScratchLock`, `Graph`, `GraphApplied`. `by --json` prints them through serde, except `by log --json`, whose flattened event shape is the CLI's own.

## The `--json` contract

`--json` anywhere on the command line makes `by` print JSON on standard output and nothing else there; activity, warnings and notes go to standard error. That holds for a failure too, whichever layer failed:

```json
{"error": {"kind": "unknown_branch", "message": "no branch named brokn; did you mean broken?",
           "next": ["by ls"], "exit": 2}}
```

`kind` is `Error::kind` for the engine's errors (`unknown_branch`, `running`, `check_failed`, `usage`, ...) and the server's `code` for a server's, as `by --remote` reports it (the server's `git_error` is `git`, and so on). The layers above the engine add `usage` (a command line or an argument `by` refused, including clap's own usage errors, which exit 2), `config` (a configuration file that cannot be applied), `remote_unreachable` (a server that did not answer), `remote_protocol` and `io`. `message` is the text `by` prints after `by: `, with the lines under it (`check:`, `output:`); `next` lists what to run next, each a command or a short sentence around one; `detail` is what the error carries beyond its message (a failed check's `status` and `command`, the `checks` of an integration, a harness that cannot start's `harness` and `cause`, such as `not_on_path`, a profile that routes no approvals as `{"unsupported": "unrouted_approvals", "profile"}`, and a profile that cannot keep a restricting policy as `{"unsupported": "unbound_policy", "profile", "reason", "private_home_binds"}`, whose `next` names `--isolated` when `private_home_binds` is true); `exit` is the status the process ends with, the one the kind maps to: 1 the operation failed, 2 usage, 3 environment, 4 refused ([command line](cli.md#exit-status) has the table).

Every command that takes a branch or prints a result takes `--json`. This round added it to `merge` (the `Merged` fields, `check`: `{"command", "result"}` or `null`, `late_commits`: whether the branch got commits while it was merged, `null` with `--remote`, `left_behind`: what only the branch's worktree has, as `{"uncommitted", "submodules", "not_checked_out", "repositories"}`, each a list of paths (in `not_checked_out`, the Git directories that still have the commits of submodules that are not checked out any more), or `null` when `by` could not look, as with `--remote`, and `removed`: `false` too when `--rm` kept the branch for what the merge left out), `fan` (`branches`, as `ls --json` prints them, and `judgement` with `--judge`), `rm` (`{"removed": NAME}`) and `review` (`send`'s `Sent`, or with `--print` the prompt), and let `run --json` and `fork --json` wait for the turn and print what `show --json` prints; before, `--json` without `--detach` was refused. `crates/branchyard-cli/tests/cli.rs` runs the error path of each of these commands with `--json` and parses standard output.

## Added with steering

| Surface | Before | Now |
|---|---|---|
| A running turn | refused `send` (`running`); only `cancel` reached it | `Branch::steer`, `by send --steer`, `POST …/steer`, `Repo::steer`, and the `steer` delegation tool deliver input into it through the harness's own mid-turn input, from any process; `not_running` without a turn, `unsupported` with the reason for a profile that cannot take it |
| `Activity` | no steering | `steered` (`id`, `by`, `text`) when the engine writes the input; the harness's `steer_accepted` or `steer_rejected` follows |
| `Error` kinds | no `not_running` | `not_running` (HTTP 409); `by send --steer --json` reports a refused steer as `steer_refused` with the `Steer` |

## Added with task graphs

| Surface | Before | Now |
|---|---|---|
| `BranchStatus` | no state for a child that has not started | `waiting` (prerequisites not settled) and `blocked` (`reason`: a prerequisite failed, was interrupted, stopped at a limit, is blocked or was removed) ([task graphs](graph.md#dependencies)) |
| `Delegate::apply_graph`, `Delegate::graph`, `Yard::graph`, `Yard::resume_graph`, `by graph show/apply/resume`, `branchyard.apply_graph`/`graph`, the MCP `apply_graph`/`graph` tools, `GET`/`POST …/graph`, `Repo::graph`/`apply_graph` | none | atomic graph proposals against the parent's graph revision |
| `Spawn`, `by spawn`, `branchyard.spawn`, the MCP `spawn`, `SpawnRequest` | no dependencies | `depends_on`, `after`, `bindings` |
| `Inspection`, `Spawned` | no graph | `graph_revision`, `depends_on`, `bindings` (`Spawned`: `depends_on`), omitted when empty |
| `Seat` (rig `seats.NAME.bindings`) | none | scratch-area bindings for every child in the seat |
| `Error` kinds | no `stale_revision` | `stale_revision` (HTTP 409, `detail` `{expected, actual}`) |
| `Policy::allow_delegation_commands` | seven subcommands | eight, with `graph` |

## Added with rigs

| Surface | Before | Now |
|---|---|---|
| `by rig check`, `by rig run` | none | a TOML spec lowered to one root branch and its seats ([rigs](rigs.md)) |
| `TaskOptions::seats`, `TaskRequest::seats` | none | the seats a rig's root may spawn; needs an envelope, and on a server `--allow-delegation` |
| `Spawn::seat`, `by spawn --seat`, `seat=`, the MCP `seat`, `SpawnRequest::seat` | none | fill a seat; required in a rig, refused outside one |
| `Inspection` | no seat | `seat` and `seats` for a branch in a rig; absent otherwise |

## Added with lifecycle features

| Surface | Before | Now |
|---|---|---|
| `Budget::stall_after`, `Budget::stall_action`, `BranchInfo::stalled`, `Inspection::stalled`, `Activity::Stalled`/`Resumed` | none | stall detection ([lifecycle](lifecycle.md#stall-detection)); `stalled` is serde-default so JSON stays compatible |
| `Branch::reincarnate`, `by reincarnate`, `POST …/reincarnate`, `client::reincarnate`, `BranchInfo::superseded_by` | none | reincarnation ([lifecycle](lifecycle.md#reincarnation)); `superseded_by` is serde-default |
| `by serve --webhook`/`--webhook-secret`/`--webhook-events`/`--webhook-insecure`, `webhooks` in the JSON config | none | operator-configured webhook notifications ([server](server.md#webhooks)); a server-only addition, no SDK, CLI-local or delegation surface |

## Added with the inbox

| Surface | Before | Now |
|---|---|---|
| `Delegate::{ask, report, escalate, answer, inbox, send_and_wait}`, `Branch::send_and_wait`, `by ask/report/escalate/answer/inbox`, `by send --wait`, the MCP tools, `POST …/{ask,report,escalate,answer}`, `GET …/inbox`, the client and Python functions | none | parent/descendant messages ([delegation](delegation.md#inbox)) |
| `Yard::inbox`, `Yard::answer`, `by inbox` and `by answer ID "TEXT"` outside a harness without `--as`, `GET …/inbox` and `POST …/answer` on a repository, `Repo::person_inbox`/`answer_message` in the client and `Repo.person_inbox`/`answer_message` in Python | `--as <branch>` needed; a branch nobody delegated could not ask | the person's inbox: a branch nobody delegated asks and escalates to `@person`, and the person answers ([delegation](delegation.md#the-persons-inbox)) |
| `Activity` | no messages | `message` (the `Message`) on the sender's and recipient's logs; `messages_delivered` (`ids`, `via`: `{"path": "steer", "steer"}` or `{"path": "turn_start"}`) on the recipient's |
| `DeliveryHook`, `Yard::set_delivery_hook`/`clear_delivery_hook`, `SteerDelivery` | none | every `Yard` steers a message into its recipient's running turn by default ([delegation](delegation.md#delivery)) |
| Stall detection | children and permission answers excluded | a turn blocked in `ask --wait` is excluded too ([lifecycle](lifecycle.md#stall-detection)) |

## Added with the messaging layer

| Surface | Before | Now |
|---|---|---|
| `Delegate::message`, `by message TO TEXT [--kind K] [--payload JSON] [--key KEY] [--deadline DURATION]`, the MCP `message` tool (without the deadline), `branchyard.message(to, text, kind=, payload=, key=, deadline=)`, `POST …/branches/{b}/message`, `Repo::message` in the client and `Repo.message` in Python | a branch messaged its parent or its descendants only | a message to a sibling, of a registered kind, delivered at the sibling's next turn ([messaging](messaging.md)) |
| `Message` | `{id, from, to, kind, text, in_reply_to, at_ms, delivered, handoff?, next_turn?}` | the same, plus `kind` `peer` and `meta` (`{kind?, schema_version?, payload?, trace?, deadline_ms?}`) only when the message carries one of them; a message of a legacy kind reads as before |
| `Yard::register_kind`, `message_kinds`, `set_messaging_pipeline`; `branchyard::messaging::{Envelope, Address, Class, Delivery, KindSpec, Registry, Pipeline, Stage}` | none | kinds registered by schema, and the pipeline every message goes through, in the Rust SDK |
| The store | `messages` rows with no payload | the additive columns `meta` and `idempotency_key` on SQLite and PostgreSQL, which an older binary ignores |

## Added with tenants

A server-only addition: identity, scopes and quotas are meaningful only where more than one credential can reach the same process, so there is no SDK, local-CLI or delegation-surface counterpart.

| Surface | Before | Now |
|---|---|---|
| `tokens` entries, `credentials`, `tenants` in the JSON config; `principal`, `tenant`, `scopes`/`repos` fields | one flat list of equal, all-powerful bearer tokens | each credential names a principal: a tenant, a subject, scopes (`read`/`run`/`merge`/`admin`) and an optional repository allowlist ([server](server.md#identity-and-scopes)). A `tokens` entry that gives none of these is unchanged: every scope, every repository, the `default` tenant |
| `branchyard-server token new` / `by serve token new` | none | generates a token and its hashed `credentials` entry; the plaintext is never stored |
| `403 scope_required`, `403 repo_not_allowed`, `429 quota_exceeded` | not distinct from `denied`/`unauthorized` | every endpoint checks the caller's scope and repository allowlist; quotas (`max_running`, `max_branches`, `max_cost_usd`, `max_artifact_bytes`) are enforced per tenant, `max_running` and `max_branches` in the admission's transaction, so across servers sharing a database and across restarts ([server](server.md#quotas)) |
| `GET /v1/operations/{id}` on another tenant's operation | reachable by any token | `404 unknown_operation`, indistinguishable from an ID that never existed |
| `GET /v1/operations?idempotency_key=`, `Idempotency-Key` | scoped to the token name | scoped to the principal within its tenant; another tenant's operation is `404 unknown_operation` |
| `by worker` | needed a token like a server | needs no `tokens` or `credentials`: it runs each operation as the principal recorded when it was admitted |

## Changed with the clap command line

An operator can launch a repository-free console with `by serve --app --knowledge`.
The same `--knowledge` opt-in is available to `branchyard-server` and `by worker`;
workers still need their existing database configuration. Without an explicit
repository or configuration, this mode stores state in the launch directory's
`.branchyard/server` and managed work in its `knowledge/` directory. Configured
roots and quotas retain their values. Managed knowledge remains disabled by default.

Every `by` command, flag and JSON output is unchanged; the parsing around them is stricter and the help is generated. See [command line](cli.md).

| Surface | Before | Now |
|---|---|---|
| Global options (`--remote`, `--token-file`, `--repo`, `--ca-file`) | before the command only | before or after it; variables read by clap's `env`, blank ones still unset |
| `graph`, `rig`, `artifact`, `scratch` actions | one flag set shared by every action | real subcommands, each with only its own flags (`artifact list --out` is refused); `--json`, and `--branch` for `artifact` and `scratch`, may still come before the action, as the Python module passes them |
| Usage errors | `by: MESSAGE` and `Try 'by help CMD'.`, exit 2 | clap's `error: MESSAGE`, a `tip:` where one helps (a similar command or flag, quoting a prompt), the command's usage line, exit 2 |
| `--help` | anywhere on the command line, it won over any other mistake | it wins over missing arguments and everything after it; an unknown flag before it is reported instead |
| `--check`, `--command` and `PAGER` splitting | own POSIX-like splitter | `shlex`, which also drops a `#` comment starting a word |
| `by --help` | every command, in six groups, 112 lines | the commands of a first hour in Start, Work, Look and Clean up, and the names of the rest; `by help all` lists every command, hidden ones included, under the old groups; `by help agents` lists what a harness runs for itself. The commands a harness runs (`ask`, `answer`, `inbox`, `escalate`, `report`, `report-status`, `brief`, `delegate`, `spawn`, `children`, `graph`, `integrate`, `inspect`, `events`, `discard`) and the plumbing (`mcp`, `hook`, `statusline`, `completions`, `man`, `worker`, `serve`) are `hide = true`: they work as before, and `by help NAME` and `NAME --help` still show them |
| `by mcp --list-tools` | `--root` and `--branch` were required | prints the MCP `tools/list` result as JSON with each tool's input schema, with no repository, branch or token |
| Command summaries | up to 227 characters | under 80, with the detail in the second paragraph of `--help`; every argument has help text, numbers say `<DOLLARS>` or `<SECONDS>`, and `--yes` says what it grants or confirms in each command |
| New | none | `by completions <bash\|zsh\|fish\|powershell\|elvish>`, `by man` (`--markdown`: the [command reference](cli-reference.md)), short flags, durations with units, `$` in `--budget-usd` |

## Added with setup

Setup and configuration are the CLI's: they write files for `by` and the server to read, so there is no SDK, HTTP or delegation counterpart. A harness sets Branchyard up through `by init --json` like any other `by` command ([setup](setup.md)).

| Surface | Before | Now |
|---|---|---|
| `by init [TOPIC]` | none: server JSON, rig TOML, token files and secrets tables were written by hand | a terminal wizard (`cliclack`) over one interview per topic: `project`, `server`, `rig`, `deploy`, `plugin`; refuses without a terminal |
| `by init TOPIC --json --next`, `--dry-run`, `--apply [--force]` | none | the same interview as a JSON protocol (`schema/setup.protocol.json`): batches of at most four questions, a plan of files with diffs and validator verdicts, writes only valid plans and replaces a differing file only with `--force`; clap subcommand flags, so two steps at once, `--force` without `--apply`, `--answers` without a step or a step without a topic is a usage error (exit 2), and the topic completes in every shell |
| `by setup [--yes] [--dry-run] [--json] [--harness ID...] [--no-hooks] [--no-config] [--refresh]` | `by init` (the interview), `by init plugin --all-detected` (hooks), `by harnesses login` (logins) and `by workspace trust`, run by hand in that order | one idempotent command over the same engines: detect, `branchyard.toml` from the project defaults (a terminal is asked only what cannot be detected), the `[workspace]` scripts it wrote shown and trusted (asked on a terminal, taken with `--yes`), each detected harness's hooks, commands and skills planned alone, a model-free `by hook` check per harness (`by hook answers` or `silent` with the reason) and whether a session of each was heard running its hooks (`heard 3m ago (session-start)`, `never heard: start a new Codex session`, or heard only before setup rewrote them; `installed[].heard` in `--json`), and the login command for each harness whose login is not verified (never started); a card ending in what only you can do and the next command. Without a terminal and without `--yes` it is `--dry-run`; a second run writes nothing; non-zero only on a real error, with its kind's status (3 outside a repository, 2 for a harness it has no install for, 1 for files it cannot install); `--json` prints `detected`, `written`, `installed`, `todo`, `next`. A CLI command: no SDK, HTTP or delegation counterpart, and refused inside a harness's branch ([setup](setup.md#one-command)); `--refresh` asks the harnesses again instead of reading the inventory `by harnesses` cached |
| `by images build [--provider P] [--harness ID...] [--tag REF] [--push] [--out DIR] [--allow-unpinned] [--json]`, `images list`, `images show REF`, `images pin REF@DIGEST [--provider P]`, `harnesses --image REF` | `docker buildx build` and `docker image inspect` by hand, and a harness install in each sandbox at launch | a build context from the catalog's pinned harness versions, labelled `dev.branchyard.harness.ID`, `dev.branchyard.by`, `dev.branchyard.harness.ID.evidence` (live, hermetic or catalog: where the version came from; a qualified pin wins over the catalog's) and `dev.branchyard.toolchain`; records in `.branchyard/images.json`; `pin` writes a digest-pinned default image the providers fall back to (`[images]`); the router leaves out a harness a labelled image lacks, and a turn whose provider receipt names another digest than its manifest fails `bundle_mismatch: image ...` ([toolchain images](images.md)). A CLI command for the operator: no SDK, HTTP or delegation counterpart |
| `by` with no command / `by status [--json]` | the full help, 60 commands, exit 0 | a status card of under twelve lines: whether the repository is set up (`branchyard.toml`, `.branchyard/`), a `hooks` row (`heard: Codex 3m ago · never heard: Gemini CLI`) when a harness on `PATH` has hooks installed, its branches by state (the counts a status line shows, read-only from `.branchyard/state.db`), gateway and context-sidecar status, and one `Next:` line (`by setup`, `by run …`, `by show BRANCH`, `by ls`); outside a git repository it points at `cd <repo> && by setup`. `by status --json` prints the same summary as JSON. `by --help` is the full list, with a *Start here* group |
| `by init plugin --status [ID...] [--json]` | none: `--dry-run` printing "already installed" was the only way to tell | per harness: install `current`, `stale` or `missing`, detected on `PATH` or not, when a session of it was last heard running the hooks (`HEARD`, `heard` in the JSON), whether `by` is on `PATH` for its hooks, and the install notes still on your list; writes nothing |
| `branchyard.toml`, `~/.config/branchyard/config.toml` | none: every default came from flags and `BRANCHYARD_*` variables | defaults under flags and variables (`schema/branchyard.config.json`): `run` and `fan` take every default, `send`, `fork`, `reincarnate` and `spawn` only `permissions`, `serve` its `--config`, remote commands `[remote]`; not read inside a harness's branch |
| `by config show`, `path`, `validate`, `trust`, `untrust`, `schema` | none | the effective configuration with each value's source, where the files are, a strict check (reporting untrusted ignored project keys in `ignored_keys`), per-user section-digest trust/untrust for sensitive project `branchyard.toml` keys (refused inside a harness branch), the schema; clap subcommands, `--json` before or after the action |
| `by serve --check`, `branchyard-server --check` | none | load and validate a configuration as serving would, without serving or writing anything; a flag of the server's clap parser, which `by serve` forwards like the rest; `branchyard.toml`'s `[serve] config` is added as `--config` only when the server's parser reports no `--config`/`-c` on the command line |
| The `setup` skill and `/branchyard:setup` | the plugin had the `delegate` skill only | `plugins/branchyard/skills/setup` drives `by init --json` with the harness's own question tool; the Claude plugin's `commands/setup.md` starts it; `install_skill.py --skill setup`; `by init plugin` installs both skills |

## Added with checkpoints

| Surface | Before | Now |
|---|---|---|
| `Activity::Checkpoint`, `Rewound`, `ForkedAt`; `Checkpoint`, `SessionContinuity` (`schema/contract.json`) | none | a checkpoint per turn and how a rewound or forked-at branch's session continues ([checkpoints](checkpoints.md)); new variants of the event enum, so a strict reader of older events is unaffected and one of newer events must accept them |
| `by show --json` | the branch | also `checkpoints` (`current`, `base`, the list) |
| `by fork --at N` | none | fork from checkpoint N; conflicts with `--fresh-session` |
| `by rewind`, `by try`, `by compare` | none | new commands in *Work on branches* |
| `Repository::check_commit`, `CheckResult` (`branchyard-workspace`) | none | a check on an exact commit in a private worktree |
| `refs/branchyard/<branch>/<incarnation>/turn-N`, `refs/branchyard-try/*`, `.branchyard/try/` | none | checkpoint refs (deleted by `rm`), and a try's pins and saved state |

## Added with per-turn cost

| Surface | Before | Now |
|---|---|---|
| `Activity::TurnCost` (`schema/contract.json`) | the branch's running `cost_usd` only | `turn_cost` (`cost_usd`): what each turn cost on its own, recorded when its metering settled, none for a turn nothing measured ([budgets](delegation.md#budgets)); in the event page and stream, `by log` (`turn cost $X`, `turn_cost` in `--json`), the console's receipts and Python's `FeedEntry.turn_cost`; a new variant of the event enum |
| `CheckpointEntry::cost_usd` | none | the turn's own cost beside its checkpoint, in `by show`'s checkpoints after the diff counts |

## Added with pull requests

GitHub is reached through the user's `gh`, which runs where the repository and its git remote are ([pull requests](pull-requests.md)). The SDK records and folds the steps; the CLI talks to `gh`.

| Operation | SDK | by | by --remote | HTTP | client | delegation |
|---|---|---|---|---|---|---|
| Start from an issue | no: pass the prompt; `slug` names the branch | `run`, `fan`, `spawn` `--issue URL\|#N\|N`; `issue REF` shows what it would start from | yes: `gh` runs on the client, the server gets the prompt (the link is its header; no `issue_linked` event); or `TaskRequest.issue`, which the server resolves with its own credentials | `POST .../tasks` with `issue`; `GET /v1/repos/{repo}/issue?ref=`; `POST /v1/workspaces/{id}/sessions` with `issue`; `GET /v1/workspaces/{id}/issue?ref=` | `Repo::issue`, `Client::workspace_issue`; Python `task(issue=)`, `issue()`, `start_workspace_session(issue=)`, `workspace_issue()` | `spawn --issue`, with the harness's own `gh` login; the link is the prompt's header |
| Stack a branch on another's candidate | `run`'s `base` is a revision; `Branch::record_pull_request(Stacked)` records it | `run`, `fan` `--base BRANCH` (a branch name stacks) | no: the server's `base` is a revision | n/a | n/a | no |
| Rebase a stacked branch after its parent merged | `Branch::restack` (`branchyard-workspace`'s `Workspace::rebase_onto`) | inside `pr` and `pr --watch` | no: `pr` is local only | no | no | no |
| Check a candidate alone | `Branch::verify_candidate`, given the candidate you read | inside `pr` | no: `pr` is local only | no | no | no |
| Push a candidate | `Branch::push_candidate`, given the one you checked | inside `pr` | no: the server's repository has its own remote and credentials; not built | no | no | no |
| Open or update a pull request | no: the CLI's, through `gh` | `pr` | no, `unsupported` | no | no | no: `by pr` refuses inside a harness, since it pushes with the user's credentials |
| Follow it, feeding CI and reviews back | no | `pr --watch` | no, `unsupported` | no | no | no |
| Merge readiness | `Activity::PullRequest` events; fold them | `show`, `show --json` (`merge_readiness`) | yes, from the branch's events (a server's branches have none yet) | the events | the events | `events` shows them |
| Observe now | no | `show --refresh` | no, `unsupported` | no | no | no |
| Open the worktree in an editor | `BranchInfo::worktree` | `open` | no, `unsupported`: the worktree is on the server | n/a | n/a | n/a |

| Surface | Before | Now |
|---|---|---|
| `Activity` | no pull-request steps | `pull_request` (`PullRequestActivity`, tagged by `kind`: `issue_linked`, `checked`, `pushed`, `opened`, `updated`, `observed`, `feedback_delivered`, `feedback_undelivered`, `watch_stopped`, and for stacks `stacked`, `restacked`, `restack_blocked`); `schema/contract.json` regenerated |
| `by show --json` | the branch | the branch and `merge_readiness` (`null` without pull-request steps), and `stack` for a branch in a stack |
| `by run`, `fan`, `spawn` | a prompt was required | optional with `--issue`; `Usage: by run [OPTIONS] [PROMPT]` |
| `Repository::verify`, `Repository::push` (`branchyard-workspace`) | none | a check on one commit in a temporary worktree; a push of one commit to a remote branch, without hooks or a terminal prompt |

## Added with the cockpit, and at integration

The cockpit branch made `by watch` act on the selected branch; integrating it with the checkpoints and pull-request branches bound the keys it had reserved. Each key runs the `by` command named, with the dashboard's global flags, so remote mode is the command's own.

| Key in `by watch` | Runs | by --remote |
|---|---|---|
| `s`, `S`, `R`, `x`, `m`, `f` | `send`, `send --steer`, `send` (resume), `cancel`, `merge`, `fork` | yes |
| `d`, `l`, `y` | `diff` and `log` panes, copy the name | yes |
| `Y` | copy the worktree's path | no: the worktree is on the server |
| `p`, `P` | `pr` (waited for, output in a pane), `pr --watch` (in the background), each after a yes | no: pushes from this machine with your `gh` login |
| `o` | `open`, in-process through `open::plan`/`launch`; a terminal editor gets the screen until it exits | no: the worktree is on the server |
| `r` | `rewind --to N --yes`, N typed under the checkpoint list, then a yes | yes, the list from the server's events |
| `c` | `compare` of the branch and its siblings, in a pane | yes, from records, events and diffs |
| `t` | `try` after a yes; on the tried branch, `try --off` | no: changes this machine's checkout |

| Surface | Before | Now |
|---|---|---|
| `by watch`'s detail pane | status, cost, inbox, children, prompt, events | also the checkpoint the branch is at, its merge readiness once it has pull-request steps, and whether it is being tried |
| `--no-notify`, `[notify]` in `branchyard.toml` | none | notices from `by watch` and waiting commands ([watching branches](watch.md)); `schema/branchyard.config.json` regenerated |
| `--log-format` (server, `by serve`, `by worker`, `branchyard-herdr`) | human-readable only | `pretty` (the default) or `json`, one object per line |
| `branchyard_workspace::git`, `Git` | private | public: the one place that starts `git` on the host; `Git::stdin` and `Git::run_bytes` added at integration for `by try`'s patches and blobs, and `by pr` uses it too |
| `Yard::try_recorded` | none | the recorded try, read without the try lock (what `by watch` polls) |
| `branchyard::AttemptCheck` | `branchyard::CheckRun` (from checkpoints) | renamed at integration: the pull-request branch's `CheckRun` (a check on one commit, in `schema/contract.json`) keeps the name |
| `by serve`/`branchyard-server` shutdown | connections drained for up to 10 s, then the grace period | both at once, counted from SIGTERM or SIGINT, so the process exits within `--shutdown-grace` (at least 1 s for requests in flight); signal handlers installed before startup ([server](server.md#running-it)) |
| `deploy/compose.yaml`, `by init deploy`'s compose | Docker's 10 s stop timeout | `stop_grace_period: 75s`, above the default 60 s grace |

## Added with the workspace lifecycle

A repository's scripts are a trust decision, so each surface takes it where its owner can: a person through `by`, an operator in the server's configuration, SDK code by passing them. See [workspace](workspace.md).

| Surface | Before | Now |
|---|---|---|
| `[workspace]` in `branchyard.toml`, `[projects."<root>".workspace]` in the user file | none | `copy`, `setup`, `run.NAME`, `teardown`, `shell_setup` (`schema/branchyard.config.json`); `by run`, `fan`, `fork`, `reincarnate` and `rig run` apply it once trusted; `send` and a harness's `by` never read it |
| `TaskOptions::workspace`, `WorkspaceSpec` | none | copy and setup before a new branch's first turn, teardown at removal; stored with the branch and inherited by forks, reincarnations and delegated children without one |
| `BRANCHYARD_WORKTREE`, `BRANCHYARD_PORT` | none | given to a local harness on every turn, and to workspace scripts with `BRANCHYARD_BRANCH` and `BRANCHYARD_ROOT`; the port is reserved in the store per branch |
| `Activity::Workspace` (`workspace` in `by log --json`) | none | each copy, setup, run and teardown, with its commands, exit code and output tail |
| `by workspace show [BRANCH]`, `trust`, `untrust`, `run [BRANCH] [NAME] [--detach]` | none | local only; refused with `--remote` |
| `Yard::workspace`, `workspace_env`, `remove_reporting`, `record_workspace`, `deny_workspace_scripts` | none | a branch's workspace and port, the variables for running in its worktree, removal with its teardown's report |
| `by merge --rm` | none | merge, then remove as `by rm` does (teardown included); with `--remote` too. Locally it keeps a branch whose worktree has something that the merge left out, and names it (`Branch::left_behind`): files that nobody committed, commits in a submodule that nobody pushed, files inside another Git repository. It also keeps one that got a commit while it was merged |
| `allow_workspace_scripts` in the server's JSON config | none | `true` or served repository names; the server reads those repositories' `[workspace]` itself, never a request's (a `workspace` field is an unknown field, `400`), and refuses every other repository's scripts |

## Added with sandbox snapshots

A sandboxed branch can keep its sandbox between turns and branch new sandboxes from provider snapshots under its checkpoints; see [sandbox snapshots](sandbox-snapshots.md). Unqualified on every provider.

| Surface | Before | Now |
|---|---|---|
| `SandboxOptions::keep`, `snapshots`, `max_paused`, `max_kept_secs`, `live_branch`; `SubstrateOptions::keep`, `snapshots`, `max_paused`, `max_kept_secs`; `RecipeOptions::keep`, `max_paused`, `max_kept_secs` | none | `--keep-sandbox pause\|destroy`, `--sandbox-snapshots N`, `--max-paused N`, `--max-kept-minutes N` (with `--provider microsandbox`, `substrate` or `recipe:NAME`), `--live-branch` (Microsandbox); `keep`, `snapshots`, `max_paused`, `max_kept_minutes`, `live_branch` in `[microsandbox]`; in the `provider` object over HTTP and `by --remote`, under the server's `--allow-provider`; inherited by forks and delegated children with the provider |
| `Activity::Sandbox` (`SandboxEvent`, `SandboxOrigin`, `Placed`, `Transfer`) | none | each turn's sandbox and where it came from (fresh with a reason, resumed, branched from a checkpoint, a fan's prepared one), for a copied sandbox how long it took to be ready and the bytes and duration of the worktree and home copies in (`placed`) and of the home coming back (`returned`), kept, not kept, evicted beyond `max_paused`, expired past `max_kept_minutes`, a snapshot released or not taken; `sandbox` in `by log --json`, a `sandbox:` line in `by`'s output, and in every event stream |
| `Checkpoint::sandbox` (`SandboxSnapshot`) | none | the provider snapshot taken with a checkpoint: provider, handle, scope, consistency, method; in `schema/contract.json` |
| `WorkspaceReport::ran_in`, `inherited_from`; `RanIn` | none | where setup or teardown ran (host or sandbox), and the branch whose setup a branched sandbox inherited |
| `by fork --at N`, `Branch::fork`, `fork_at`, `rewind`, a delegated child, a rig seat, a graph dependent, `by fan` | a fresh sandbox, git and setup | the matching provider snapshot first, then the fresh path, saying which; `by fan` runs setup once when its provider can live-branch |
| `Yard::use_sandbox_provider` | none | SDK only: run Microsandbox-provider branches through a given `SandboxProvider` (tests, embedding) |
| `SandboxProvider::pause`, `resume`, `branch_live`, `release_checkpoint`; `Capabilities::pause`, `live_branch`, `has`; `Feature`, `LIVE_BRANCH`, `PAUSE`, `FULL_SNAPSHOT`; `SandboxSpec::persist`; `SandboxState::Paused`; `branchyard_sandbox::fake` | none | the provider contract's sandbox-level branching, defaults `Unsupported` |
| `sandboxes` table (SQLite), `by_sandboxes` (PostgreSQL) | none | kept sandboxes and snapshots per branch, deleted with it ([durability](durability.md)) |

## Added with prepared environments and worker labels

See [prepared environments](environments.md) and [worker labels](server.md#worker-labels). Sandbox environments are unqualified on every real provider.

| Surface | Before | Now |
|---|---|---|
| `[workspace] prepare`, `inputs`, `share`; `WorkspaceSpec::prepare`, `inputs`, `share` | setup in every new worktree | setup once per environment key; later branches restore it (clone, copy, or a link for `share`), or branch their sandbox from its snapshot; the last good build when one fails |
| `.worktreeinclude` | ignored | its ignored literal paths copied into every new worktree with a workspace; `by` gives a branch an empty workspace when the file exists without `[workspace]` |
| `WorkspaceReport::environment` (`EnvironmentUse`), `SandboxOrigin::Environment` | none | how setup related to a prepared environment: `built`, `restored`, `last_good`, `not_kept`, with the key used, method and reason; in `schema/contract.json` |
| `Yard::environments`, `environment_key`, `rebuild_environment`, `prune_environments` | none | SDK only |
| `by env list`, `show [KEY]`, `rebuild`, `prune [KEY...] [--keep N] [--older-than DAYS]` | none | local only; refused with `--remote` (a server's environments are on its host); `rebuild` needs trust and never runs in a harness |
| `require_labels` on task, send, fork, reincarnate and spawn requests; `Operation::requires`, `waiting` | none | only a worker carrying every label claims the operation; `waiting` says why one waits once `unclaimable_after` passes |
| `GET /v1/repos/{repo}/operations?branch=B`, `Repo::operations` (`OperationList`) | none | the caller's tenant's unfinished operations of a repository |
| `--require-label` on `by run`, `fan`, `send`, `fork`, `reincarnate` | none | with `--remote`; refused locally |
| `auto_resume` on a task, send or fork request; `Operation::resumes`; `--auto-resume N` on `by run`, `by fan`, `by send` and `by fork` | none | with `--remote`, refused locally: how many times a worker goes on with an operation whose worker died ([automatic resume](server.md#automatic-resume)); 0, the default, leaves it `interrupted` |
| `Yard::cut_off` (`CutOff`) | none | SDK only: what a branch's last turn left for whoever takes its work over |
| `by serve`/`by worker`/`branchyard-server` `--label`, `--unclaimable-after`; `labels`, `unclaimable_after_seconds` in the configuration | none | the worker's labels; how long before an unclaimable operation says why |
| `by show BRANCH --remote` for a branch not created yet | `unknown_branch` | the queued operation that will create it, with `requires` and `waiting` |
| `workers` (SQLite), `by_workers` (PostgreSQL); `requires` on the queue | none | live workers with their labels; each queue row's required labels |

## Added with scheduling and observability

See [scheduling](server.md#scheduling) and [observability](observability.md). Hermetic tests only: no real Prometheus or OpenTelemetry collector.

| Surface | Before | Now |
|---|---|---|
| `priority` on task, send, fork, reincarnate and spawn requests; `Operation::priority` | none | -10 to 10, default 0 (a spawn: its parent's); capped at the tenant's `max_priority`; in `schema/contract.json` |
| `--priority N` on `by run`, `fan`, `send`, `fork`, `reincarnate`, `spawn` | none | with `--remote`; refused locally |
| Claim order | oldest first | follow-ups (a request's send to an existing branch, a plan decision, a console session send), then highest effective priority (aged), then lowest tenant usage per weight, then oldest; one statement on PostgreSQL |
| `tenants.<name>.weight`, `max_priority`; `aging_seconds`, `fair_share_window_seconds` in the configuration | none | the tenant's fair share and priority ceiling; aging step and usage decay |
| `GET /admin`, `GET /v1/admin/compute`, `POST /v1/admin/compute/plan`; `--admin-listen`, `admin_listen` in the configuration | none | the [admin compute console](admin-console.md), `admin` scope for its data; on the main listener, or only on its own listener with `--admin-listen` |
| `--env ID` on `by run` and `by fan` with `--remote`; `preset` on a task request (`TaskRequest::preset`) | refused locally | runs on the operator's execution preset: provider, secrets, labels and model from the server, checked at admission and execution |
| `branchyard-server token new` without `--scopes` | all four scopes | `read,run,merge`; `admin` only when named |
| `GET /metrics`; `--metrics`, `--metrics-addr`, `--metrics-token-file`; `metrics` in the configuration | none | Prometheus text, for `admin` or the metrics token; off by default |
| `GET /v1/problems` (`ProblemList`, `Problem`, `ProblemKind`); `Client::problems`, Python `Client.problems` | none | what background work could not do that a person can act on (a trigger that paused itself, an operation no live worker can claim), oldest first, for the caller's tenant or, with `admin`, every tenant; in `schema/contract.json` ([problems](server.md#problems)) |
| `OTEL_EXPORTER_OTLP_*`, `OTEL_SERVICE_NAME` in the server's environment | ignored | OTLP traces of admission, claim, operation, turns, tool and connector calls, and OTLP metrics ([OpenTelemetry stack](#added-with-the-opentelemetry-stack)) |
| `traceparent` request header | ignored | the operation's trace continues it |
| `TRACEPARENT` in a server-run turn's environment; `TaskOptions::trace_parent` | none | the operation's span, for the harness and what it calls (a connector SDK's `_meta.traceparent`) |
| `traceparent` on webhook deliveries | none | the trace of the operation that last worked on the branch here |
| `by startup report [--provider P] [--since DUR] [--json]` | none | p50 and p95 of each startup phase per provider and path, from the turns recorded here |
| `by trace BRANCH [--subtree] [--json \| --otlp FILE \| --endpoint URL]` | none | a branch's (and with `--subtree` its delegated branches') turns, tool calls, permission waits, steers, stalls, connector calls and delegations as an OpenTelemetry trace rebuilt from the event log, with ids derived from it; a tree, the OTLP/JSON document, a file of it, or posted to a collector; local only |
| `by stats [--json]` | none | branches, turns, outcomes, durations, tools, connectors and cost locally; branches and the server's queue by priority with `--remote` |

## Added with the OpenTelemetry stack

[Observability](observability.md) rebuilt on `tracing`, `opentelemetry`, `opentelemetry_sdk`, `opentelemetry-otlp` and `tracing-opentelemetry`, in the new `branchyard-telemetry` crate. Hermetic tests only (in-memory exporters and stand-in collectors on loopback): no real collector or Prometheus.

| Surface | Before | Now |
|---|---|---|
| `OTEL_EXPORTER_OTLP_ENDPOINT` (and `_TRACES_`, `_METRICS_` forms), `OTEL_EXPORTER_OTLP_PROTOCOL`, `_HEADERS`, `_TIMEOUT` in the environment of `by serve`, `by worker` or any other `by` command | OTLP/HTTP traces from a server only; `grpc` refused | traces and metrics over OTLP, `http/protobuf`, `http/json` or `grpc`, from a server, a worker or a local command |
| `OTEL_SDK_DISABLED`, `OTEL_TRACES_EXPORTER`, `OTEL_METRICS_EXPORTER` | `OTEL_SDK_DISABLED` and `OTEL_TRACES_EXPORTER=none` | the same, per signal; `none` wins over an endpoint |
| `OTEL_TRACES_SAMPLER`, `OTEL_TRACES_SAMPLER_ARG` | every operation traced | `parentbased_always_on` by default; the ratio samplers and the others |
| `OTEL_RESOURCE_ATTRIBUTES`, `OTEL_METRIC_EXPORT_INTERVAL`, `OTEL_BSP_*` | ignored | read by the SDK; every resource has `service.name`, `service.version`, `host.name` and `by.role` (`server`, `worker`, `cli`) |
| `TRACEPARENT` in the environment of a local `by` command | passed to the harness | also the parent of the command's `by <command>` span when telemetry is on |
| `by <command>` span, `turn`, `tool` and `connector` spans of a local run | none | exported when an endpoint is set; none otherwise |
| `GET /metrics`: `http_server_request_duration_seconds`, `http_server_active_requests`, `branchyard_api_errors_total` | none | requests by route template, method and status class; requests in flight; refusals by error code |
| `GET /metrics`: `branchyard_operation_duration_seconds`, `branchyard_turn_first_event_seconds`, `branchyard_turns_in_flight`, `branchyard_turn_stalls_total` | none | an operation's run time; the prompt to the harness's first event; branches with a turn running; branches left stalled |
| `GET /metrics`: `gen_ai_client_operation_duration_seconds`, `gen_ai_client_token_usage`, `branchyard_usage_cost_usd_total` | none | a turn as an `invoke_agent` operation by harness and outcome; tokens harnesses reported, by type, harness and model; cost by harness and model |
| `GET /metrics`: `branchyard_tool_call_duration_seconds`, `branchyard_connector_call_duration_seconds` | `branchyard_tool_calls_total`, `branchyard_connector_calls_total` only | tool calls by harness and tool (a closed list, else `other`); connector calls by connector and decision |
| `GET /metrics` label order | as written by the encoder | unchanged for every existing family; names and labels are what they were |
| `branchyard_server::metrics`, `telemetry`, `observe`; `Config::observability`; `store::Scheduling`, `check_scheduling` | none | Rust only: the registry and encoder, the tracer with a pluggable `SpanExporter`, and the scheduling conformance |
| `tenant_usage` (SQLite), `by_tenant_usage` (PostgreSQL); `priority`, `tenant`, `enqueued_ms` on the queue | none | each tenant's decayed recent claims; what the claim orders by |

## Added with connectors

A branch's harness calls GitHub, Slack or an internal API through Anvil's gateway with a per-turn token for its grant; see [connectors](connectors.md).

| Surface | Before | Now |
|---|---|---|
| `Provisioning::connectors` (`GrantEntry`, `GrantMode`, `Confirm`) | none | `--connector GRANT` on `run`, `fan`, `send`, `fork`; `[connectors] grants` for new private branches; a seat's `connectors` in a rig; `provision.connectors` over HTTP and `by --remote` (`403 connectors_not_configured` on a server without `connectors`); stored with the branch |
| `Spawn::connectors`, `SpawnSpec::connectors` | none | `by spawn --connector`, the MCP `spawn` tool and graph proposals' `connectors`, `branchyard.spawn(..., connectors=[...])`, `connectors` on the server's spawn request; always narrowed to the parent's grant, an entry with nothing in common refused `denied` |
| `TaskOptions::actor`, `connectors::Actor` | none | who a new branch acts for at the gateway; the server sets it to the request's principal; inherited by forks and children |
| `Yard::use_connectors`, `connectors()`, `ingest_connector_audit`; `connectors::{Gateway, KeyRing, Claims, Packager, AnvilPackager, Bundle}`, `connectors::gateway::{GatewayCommand, Supervisor, Background}` | none | SDK: give a yard its gateway, sign tokens, package connectors, read the audit log, supervise Anvil; `by` sets the gateway from `[connectors]`, a server from its `connectors` configuration |
| `Activity::ConnectorCall` (`ConnectorCall`); `Activity::Provisioned::connectors` | none | each gateway call on its branch's log: `connector_call` in `by log --json` and event streams, a `connector:` line in `by log`, the current call in `by watch`; the provisioned connectors; in `schema/contract.json` |
| `by gateway start [--foreground]\|stop\|status\|rotate-key [--keep N]\|jwks` | none | local only: run Anvil's gateway supervised, inspect it, rotate the yard's signing key; a server runs one with `"run_gateway": true` |
| `by connect CONNECTOR [--account NAME] [--api-key-stdin] [--open]` | none | local only: `anvil connect` as you, with a token naming you and granting nothing |
| `GET /.well-known/jwks.json` | none | the server's public keys, no token; `404` without `connectors` |
| `[connectors]` in `branchyard.toml`, `connectors` in the server configuration | none | in `schema/branchyard.config.json` and `schema/server.config.json`; a rig seat's `connectors` in `schema/rig.json` |

## Added with console connections

A person connects accounts and chooses, per session, its connectors, skills and helpers from the console; see [connecting from the console](server.md#connecting-from-the-console).

| Surface | Before | Now |
|---|---|---|
| `GET /v1/connections`, `POST /v1/connections/{connector}/connect`, `POST /v1/connections/{connector}/key` | `by connect` on the server's host only | the caller's connections and connecting one through the server (`ConnectionList`, `ConnectStart`, `ApiKeyRequest`); the console's Tools page; `Client::connections`, `connect`, `connect_key`; Python `connections()`, `connect()`, `connect_key()` |
| `GET /v1/workspaces/{workspace}/tools` (`SessionTools`) | none | what a session may choose; `Client::session_tools`; Python `session_tools()` |
| `StartSessionRequest::connectors`, `skills`, `helpers` (`Helpers`) | `provision.connectors`, refused beside a preset | per-session connectors beside a preset, checked at admission (`connector_not_connected`, `connector_over_ceiling`, `connector_not_served`, `connectors_conflict`, `reviewer_read_only`); built-in skills; helpers as a one-level envelope; the console's Tools step; Python `start_workspace_session(connectors=, skills=, helpers=, max_helpers=)`; a session's `tools` |
| `GET /v1/tools`, `StartSessionRequest::tools` (`ToolChoice`), `PUT /v1/workspaces/{workspace}/tools` (`PutToolDefaults`, `ToolDefaults`) | connectors, skills and helpers each on their own route and field | one catalogue (`ToolCatalogue`: `state`, `allowed`, `ready`, `default`, `action`), one start field and workspace defaults, stored by revision; the helper limit as the helper entry `*` with `max_children` (`ToolChoice::max_children`), and `ToolEntry::off_by_me`, `installable`, `ToolCatalogue::max_children`, `default_children`; `Client::tools`, `workspace_tool_defaults`; Python `tools()`, `workspace_tool_defaults()`, `start_workspace_session(tools=)`, `helper_limit()`; `tool_not_allowed`, `tools_conflict` |
| `GET/PUT/DELETE /v1/admin/policies[/{key}]` (`ToolPolicy`, `PolicyRecord`), `Principal::groups` | ceilings by principal name in server JSON | policy by tenant, group and person in the store, with `admin` scope ([tool policy](server.md#tool-policy)); `ToolPolicy::max_helpers` and `off`; `Client::policies`, `put_policy`, `delete_policy`; Python `policies()`, `put_policy()`, `delete_policy()` |
| `GET/PUT /v1/me/policy` (`PolicyRecord`, `self:<tenant>:<subject>`) | none | a person narrows their own tools, never beyond the administrator's policy ([tool policy](server.md#tool-policy)); the Tools page's Mine column; `Client::my_policy`, `put_my_policy`; Python `my_policy()`, `put_my_policy()` |
| `POST/GET /v1/tools/helpers/{id}/install` (`HelperInstall`), `harness_install` | `by harnesses install ID` on the machine | an administrator installs a helper's harness on the server's host from the console, closed until `harness_install.allow` ([install a helper's harness](server.md#install-a-helpers-harness)); `Client::install_helper`, `helper_install`; Python `install_helper()`, `helper_install()` |
| `helpers/INDEX.md` in the tool tree | none | a turn with helpers lists the harnesses it may delegate to and its limits; `tools search --kind helper` ([tools-model](tools-model.md#3-context-a-mounted-tool-tree-searched-not-pasted)) |
| `bin/tools search --plain`, `--kind reference`, `bin/tools show SKILL/references/FILE.md` in the tool tree | a skill's `references/` were not searched; `tools show` printed a whole skill | each `references/*.md` of a staged skill is a document of its own, found and shown alone; a chosen tool scores 1.5 times an unchosen one unless `--plain`; frontmatter `keywords` are indexed ([tools-model](tools-model.md#3-context-a-mounted-tool-tree-searched-not-pasted)); `python3 tools/skill_eval.py rank` measures the ranking without a model ([skill-eval](skill-eval.md#ranking-without-a-model)) |
| `Provisioning::skills`, `branchyard_provision::built_in` | every built-in skill staged | only the chosen built-in skills and what they need, with indexes listing only those; `--skill NAME` (repeatable) on `run`, `fan`, `map`, `send`, `fork` and `reincarnate`; `provision.skills` over HTTP and `by --remote`; refused when unknown, with the built-in skills listed |
| `Event::ToolStarted::target` (`ToolTarget`, `TargetKind`) | `tool_started` named the tool and not its input | an optional bounded, scrubbed `target` (`file`, `command`, `mcp` or `skill`) for harnesses that report the call's input ([harness integration](harness-integration.md#tool-call-targets)); in `by log`, `by log --json`, the event pages and stream, and `schema/contract.json`; absent for a harness that reports no input and in older logs; the timeline stays free of it |

## Added with the ports

Ports from emdash and Orca ([roadmap](roadmap.md), Wave 1). The review and catalog commands are the CLI's; thread resolution is the pull-request watch's, and stays local only with it.

| Operation | SDK | by | by --remote | HTTP | client | delegation |
|---|---|---|---|---|---|---|
| Comment on a diff and send the comments as one prompt | no: `Branch::diff` and `send`; the editor and format are the CLI's | `review [--print] [--file F] [--detach]` | yes: the diff comes from the server, the editor runs here, the prompt is a `send` | `GET` the diff, then a send | `diff`, then a send | no: `by review` refuses inside a harness (it needs a person and an editor); send a prompt with `by send` |
| Comment on a diff in the console and send the comments as one prompt, with the code they quote | `Branch::changes`, `Branch::reviews`, `review_prompt`, `check_review` | no: `by review` is the editor's form of the same | yes (the console is a browser page) | `GET …/branches/{b}/changes` (`Changes`), `GET …/branches/{b}/reviews` (`Reviews`), `POST …/branches/{b}/reviews` (`ReviewRequest`, `ReviewSent`) | `Repo::changes`, `reviews`, `review`; Python `Repo.changes`, `reviews`, `review` | no: a person reviews |
| Run a local turn detached from the terminal | no: the CLI starts itself again in its own process group | `run`, `send`, `fork` with `--detach [--json]`: returns once the turn has started, prints the branch, its log under `.branchyard/detached/` and `log -f`/`watch`/`wait`/`cancel` to follow it (`run --json` and `fork --json` without `--detach` wait for the turn, activity on stderr, and print what `show --json` prints); `--ask` is a usage error, and an `ask` from the configuration, `--prompt-file -` and a call inside a harness are refused; `fan` has none | no: refused, since a server's turn already outlives the command | no | no | no: inside a harness, `spawn` and `send` already return |
| Answer and resolve the review threads a push addressed | `PullRequestActivity::ThreadsResolved` records it | inside `pr --watch` (`--no-resolve` to leave them) | no: `pr` is local only | no | no | no |
| Harness CLIs Branchyard knows of | `branchyard_controls::catalog::harnesses` | `harnesses --all [--json]` | yes: the catalog is built in; profiles are listed, `PATH` is not checked | no | no | the `by` command |
| Connector catalog | `branchyard_controls::catalog::connectors` | `connectors catalog [--json]` | yes, built in (no server is contacted) | no | no | the `by` command |
| Import another tool's workspace configuration | `branchyard_setup::import` | inside `init project` | n/a: setup is local | n/a | n/a | n/a |

| Key in `by watch` | Runs | by --remote |
|---|---|---|
| `v` | `review --detach` in the terminal the dashboard leaves to it, for its editor; the dashboard comes back when it exits | yes |

| Surface | Before | Now |
|---|---|---|
| `PullRequestActivity` | ... `watch_stopped` | also `threads_resolved` (`commit`, `threads`: `ResolvedThread` `id`, `path`, `replied`, `resolved`, `error`); `schema/contract.json` regenerated |
| The watch's `reviewThreads` query | `isResolved`, path, line, comments | also each thread's `id` |
| `branchyard_controls::harness::Harness` | Herdr, Scion and integration-target names | also `emdash` and `orca` names; 47 harnesses, 20 of them new from emdash's and Orca's registries |
| `WorkspaceFacts` (setup) | lockfile suggestions | also `notes` (what an import left out), and imported files in `found`; `schema/setup.protocol.json` unchanged |
| `watch::actions::Run` | `Background`, `Wait`, `Pane`, `Copy`, `Toggle`, `Open` | also `Terminal`: a `by` command the dashboard leaves the screen to |

## Changed from 4609ca1

The Before column is the state at that commit (September 2026); the Now column is current.

| Gap | Before | Now |
|---|---|---|
| `by --remote --provider`, `--delegate`, `--allow-delegation`, `--allow-unapproved-tools` | refused by the CLI | sent in the request; the server's operator opts in |
| `by --remote spawn`, `inspect`, `events`, `integrate`, `children`, `send --json` | refused: "does not run with --remote yet" | server endpoints, the same JSON as local; spawn, integrate and the rest of delegation need a server started with `--allow-delegation` |
| Providers on the server | local only | `--allow-provider microsandbox,substrate` |
| Delegation for the server's harnesses | none | `--allow-delegation`, `--by-path` |
| Unapproved tools on the server | refused | `--allow-unapproved-tools` |
| PostgreSQL | design only | `Yard::open_postgres`, `by serve --database` (built behind the `postgres` cargo feature) |
| Several servers, and execute-only workers, on one database | one server per data directory | `by serve --database` on each, `by worker --database`; operations looked up by key with `GET /v1/operations?idempotency_key=` (`Client::operation_by_key`) ([server](server.md#several-servers-on-one-database)) |
| `HarnessInfo` | not `Serialize`; copied field by field | serde |
| `by --remote artifact`/`scratch`, the server's HTTP API, `branchyard-client` for storage | refused: "does not yet reach a server over --remote" | server endpoints, the same JSON as local; `--max-artifact-bytes` |

## Added with the fleet table, routing and the judge

Routing, judging and the outcome store run in local mode; `by --remote` refuses each with a message. See [fleet](fleet.md).

| Surface | Before | Now |
|---|---|---|
| `[fleet.<kind>]`, `[fleet.default]` in `branchyard.toml` (either file) | none | `candidates` (`harness`, `model`, `effort`, `command`), `attempts`, `budget_usd`, `max_turns`, `max_minutes`, `stall_minutes`, `stall_action`, `judge`, `failover`, `exploration`, `environment`, `connectors`; checked strictly; in `schema/branchyard.config.json` |
| `by run` without `--harness` when a `[fleet]` exists | `[defaults] harness`, else claude-code | routed through the table; `[defaults] harness` applies only without a `[fleet]` |
| `by run --auto`, `by fan --auto`, `--kind`, `--seed`; `by fan --attempts`, `--judge`; `by fan` without `--harness` | `fan` required `--harness` | `Yard::route`, `run_routed`, `fan_routed`, `run_with_kind` (`Fleet`, `FleetEntry`, `FleetCandidate`, `RouteOptions`, `Route`, `Routed`, `TaskKind`, `classify`); `--auto` with `--harness` is refused |
| `by judge`, `by fleet stats`, `by fleet route` | none | `Yard::judge` (`JudgeOptions`, `Judge`, `HarnessJudge`, `Judgement`, `parse_verdict`, `deterministic_scores`), `Yard::outcomes`, `fleet_stats` |
| `Activity::Fleet` (`FleetActivity`: `routed`, `failed_over`, `judging`, `judged`) | none | `fleet` in `by log --json`, a line in `by log`; in `schema/contract.json` |
| Failover | none | after a routed run's, fan's or send's turn fails for its harness: `Yard::failover`; `harness_fault` classifies |
| A send naming no model | replaced the branch's provisioning, dropping its model | keeps the branch's model and effort; a different model is refused once a turn has run |
| `by compare --pick --json` | printed the merge line before the JSON | JSON only (locally); `by judge --pick` uses the same code |
| `by compare --fan NAME` | `NAME-<harness>` | also a routed fan's `NAME-<harness>-<n>` |
| `outcomes` table (SQLite), `by_outcomes` (PostgreSQL) | none | one row per created top-level branch, kept after removal ([fleet](fleet.md#outcomes)) |

## Added with Wave 2's developer conveniences

Quota meters, more trackers, listening ports and adopting sessions ([usage](usage.md), [pull requests](pull-requests.md#other-trackers), [workspace](workspace.md#listening-ports)). Everything here reads this machine (its session files, its processes, its environment's tokens), so it is local only except where said.

| Operation | SDK | by | by --remote | HTTP | client | delegation |
|---|---|---|---|---|---|---|
| Usage of each local login's 5-hour and weekly windows | no: the CLI's (`usage.rs`) | `usage [--json]` | runs locally: it reads this machine's files, whatever `--remote` says | no | no | the `by` command, in the harness's own environment |
| Warn or refuse near a limit; skip a routed candidate | `RouteOptions::excluded` (the reasons the CLI computed) | `[usage] guard`, `near_percent`, `skip_over` on `run`, `fan` | no: routing is local, and the guard is not applied | no | no | no |
| An issue from Linear, Jira or GitLab | no: the prompt and `IssueLink` (`tracker`, `key`) are recorded | `run`, `fan`, `spawn --issue linear:KEY\|jira:KEY\|gitlab:PATH#N\|URL` | yes: fetched here with the environment's tokens, the prompt sent; the gateway path is local only | the prompt | the prompt | `spawn --issue`, with the harness's environment |
| Start from a pull request's head | `PullRequestActivity::Started` records it | `run`, `fan --pr N` | no: the head is fetched into this repository | no | no | no |
| Listening ports of a branch | no: the CLI's (`ports.rs`) | `workspace ports\|browse\|kill`, `show` (`listening`), `workspace show BRANCH` | no: the processes are on the server | no | no | `by workspace ports` with `$BRANCHYARD_BRANCH` |
| Several run scripts at once | `Yard::workspace_env` | `workspace run BRANCH A B --detach` | no | no | no | the `by` command |
| Adopt a Claude Code or Codex session | `Yard::adopt(AdoptSpec)`, `Activity::Adopted` (`Adoption`) | `adopt [--list] [SESSION] [--name N] [--harness ID] [--no-diff] [--json]` | no: the session's files and directory are here | no | no | no: refused inside a harness |

| Key in `by watch` | Runs | by --remote |
|---|---|---|
| `b` | `workspace browse` on the selected branch, waited for | no |
| `K` | `workspace kill --yes` after a yes | no |

| Surface | Before | Now |
|---|---|---|
| `IssueLink` | `number`, `url`, `title` | also `tracker` and `key`, omitted for GitHub; `schema/contract.json` regenerated |
| `PullRequestActivity` | ... `threads_resolved` | also `started` (a `PullRequestRef`) |
| `Activity` | ... `connector_call` | also `adopted`; `adopted` in `by log --json` |
| `RouteOptions` | `kind`, `seed`, `attempts`, `failover` | also `excluded` |
| `Gateway` (connectors) | `person_token` (no grant) | `connect_token` (no grant, `by_purpose: "connect"`, at most `CONNECT_TTL`, ten minutes) in its place; also `person_token_granted`. `Claims` gains `by_purpose` (omitted when absent) |
| `branchyard.toml` | ... `[connectors]` | also `[usage]` (`guard`, `near_percent`, `skip_over`, `claude_five_hour_tokens`, `claude_weekly_tokens`, `[usage.accounts.NAME]` with `harness`, `dir`) and `[trackers.linear\|jira\|gitlab]` (`url`, `gateway_tool`); `schema/branchyard.config.json` regenerated |
| `by workspace run` | `[BRANCH] [NAME]` | `[BRANCH] [NAME...]`; several names need `--detach`, each gets its own port, and `BRANCHYARD_BRANCH_PORT` |
| `by watch` header and detail pane | ... | a usage summary (every minute); a `ports` line per listener (every five seconds) |

## Added with triggers

Tasks started on a schedule or by a signed webhook; see [triggers](triggers.md). A trigger fires only where a dispatcher runs: `by serve`, `branchyard-server` or `by worker` on its store.

| Operation | SDK | by | by --remote | HTTP | client | delegation |
|---|---|---|---|---|---|---|
| Create a trigger (cron, interval, GitHub, Slack, Linear or generic events) | no: a server object (`branchyard_server::triggers`) | `trigger add`, on the store `by serve` uses | yes | `POST /v1/triggers` | `create_trigger` | no: a harness has no server credential; the `by` command outside a harness |
| List, show | no | `trigger list`, `show` | yes, the tenant's | `GET /v1/triggers`, `/{t}` | `triggers`, `trigger` | no |
| Test (conditions, precheck, the rendered task; creates nothing) | no | `trigger test [--event FILE] [--precheck]` (the precheck at your terminal) | yes (`--precheck` where the server allows prechecks) | `POST /v1/triggers/{t}/test` | `test_trigger` | no |
| Enable, disable, remove, set the secret | no | `trigger enable`, `disable`, `rm`, `secret` | yes | `POST …/enable`, `…/disable`, `…/secret`, `DELETE /v1/triggers/{t}` | `enable_trigger`, `disable_trigger`, `set_trigger_secret`, `remove_trigger`; Python `enable_trigger`, `set_trigger_secret`, `delete_trigger` | no |
| Runs | no | `trigger runs` | yes | `GET /v1/triggers/{t}/runs` | `trigger_runs` | no |
| Receive a webhook | no | through `by serve`'s listener | n/a | `POST /v1/triggers/{id}/fire`, signed, no bearer token | n/a | n/a |

| Surface | Before | Now |
|---|---|---|
| `triggers`, `trigger_runs` (SQLite, in `DATA-DIR/state.db`), `by_triggers`, `by_trigger_runs` (PostgreSQL) | none | durable triggers and runs; the store's conformance suite runs on both |
| `public_url`, `allow_trigger_prechecks` in the server configuration; `--public-url`, `--allow-trigger-prechecks` | none | the base of webhook URLs; which repositories' triggers may run prechecks; in `schema/server.config.json` |
| `POST /v1/repos/{repo}/tasks` | its handler admitted the task | the same admission (`api::admit_task`) also admits a firing trigger's task, as the trigger's creating principal, with the idempotency key `trigger:<tenant>/<id>` + the run's key |
| `TriggerSpec`, `Trigger`, `TriggerRun`, `TriggerEvent`, `TriggerTest`, `FireAck` and the rest of `branchyard_client::triggers` | none | in `schema/contract.json` |
| Authentication | every route but `/healthz` and `/.well-known/jwks.json` needs a bearer token | also not `POST /v1/triggers/{id}/fire`, which checks the trigger's signature instead |

## Added with ssh remotes, recipes and distribution

`--remote` also takes `ssh://[user@]host[:port]/path/to/repo` ([remote over ssh](remote-ssh.md)) and `unix:/path/to/socket`; [environment recipes](recipes.md) are local-only.

| Operation | SDK | by | by --remote | HTTP | client | delegation |
|---|---|---|---|---|---|---|
| Reach a server over ssh | n/a | `--remote ssh://…` starts or reuses `by serve` there and forwards its socket | every command, as with `http(s)://` | the same API, over a Unix socket | `Client::new("unix:/path", token)` | no: a harness reaches its own server only |
| Its connection and server | n/a | `remote ssh status`, `remote ssh stop` | the same, with `--remote ssh://…` naming it | n/a | n/a | no |
| List, show, trust and untrust recipes | `branchyard_setup::config::RecipeConfig` | `recipe list`, `show`, `trust`, `untrust` | no: a recipe runs on the machine that has the repository; refused | n/a | n/a | no: a harness can never trust |
| Check a recipe (doctor, then create, exec, suspend, resume, destroy) | `branchyard_recipe::{static_checks, run, RecipeProvider}` | `recipe check [--no-smoke]` | no; refused | n/a | n/a | no |
| A sandbox on a recipe's machine | `RecipeProvider` (`SandboxProvider`: exec; pause when the recipe has suspend and resume) | `--provider recipe:NAME` (see [closing gaps](#added-with-closing-gaps)) | no | no | no | no |

| Surface | Before | Now |
|---|---|---|
| `by serve` / `branchyard-server` | TCP only | also `--listen-unix PATH`: plain HTTP on a 0600 socket in a directory only its owner may enter; refuses TLS, `--listen` and `--worker` with it |
| `[remote] url` in `branchyard.toml` | `http://` or `https://` | also `ssh://` and `unix:/` |
| `[recipes.NAME]` in `branchyard.toml` and the user file | none | `create`, `suspend`, `resume`, `destroy`, `doctor`, `description`, `timeout_seconds`; in `schema/branchyard.config.json` |
| Trust file | `[workspace]` digests by repository root | also recipe digests, keyed `<root>#recipe:<name>` |
| Releases | none | `release.yml` on a `v*` tag: static Linux and macOS archives, `SHA256SUMS`, attestations, a draft release, the image with harnesses; `install.sh`; a Homebrew template ([distribution](distribution.md#prebuilt-binaries)) |

## Added with closing gaps

A branch runs on an [environment recipe's](recipes.md#running-a-branch-on-a-recipes-machine) machine, and [email](triggers.md#email) is a trigger source.

| Operation | SDK | by | by --remote | HTTP | client | delegation |
|---|---|---|---|---|---|---|
| Run a branch's turns on a recipe's machine | `Provider::Recipe(RecipeOptions)` | `run`, `fan`, `spawn`, `send`, `fork`, `reincarnate` with `--provider recipe:NAME [--recipe-workdir PATH] [--recipe-home PATH] [--pass-env …] [--keep-sandbox pause] [--max-paused N]`; refused while untrusted | no: refused before connecting; a recipe runs where the repository is | no: `403 provider_not_allowed` for a `recipe` provider in any request | the `Provider` type carries it, and the server refuses it | no: a harness cannot use a recipe |
| Recover or remove a branch on a recipe's machine | `Yard::recover`, `Yard::remove` | any command that opens the branch; `rm` | no | no | no | no |
| Copy a worktree and home to and from any exec-capable sandbox | `branchyard_substrate::transfer::{Guest, Exec}` | n/a | n/a | n/a | n/a | n/a |
| An email trigger | `EventSource::{Postmark, Mailgun, Sendgrid}`; `Conditions::{sender, recipient, subject_contains}`; `TriggerEvent::email` (`EmailMessage`, `EmailAttachment`) | `trigger add --on postmark\|mailgun\|sendgrid --if sender=… [--if to=…] [--if subject=…]`; `trigger test --event FILE` | the same | `POST /v1/triggers` (refused without a sender allowlist) | `create_trigger` | no |
| An inbound-mail delivery | n/a | n/a | n/a | `POST /v1/triggers/{id}/fire` (Basic password or Mailgun's signature) and `POST /v1/triggers/{id}/fire/{token}` (the secret as the last segment, or `json` for Mailgun); no bearer token | n/a | no |

| Surface | Before | Now |
|---|---|---|
| `--provider` | `local`, `microsandbox`, `substrate` | also `recipe:NAME`, with `--recipe-workdir` and `--recipe-home`; `--pass-env`, `--keep-sandbox` and `--max-paused` apply to it |
| `[defaults]` in `branchyard.toml` | `provider = "local" \| "microsandbox"` | also `provider = "recipe"` with `recipe = "NAME"`; in `schema/branchyard.config.json` |
| `Provider` in `schema/contract.json` | `local`, `microsandbox`, `substrate` | also `recipe` (`RecipeOptions`), which a server refuses |
| `allow_providers` in a server's configuration | any provider name it knows | `"recipe"` refused with the reason |
| `EventSource`, `Conditions`, `TriggerEvent` in `schema/contract.json` | four sources; six condition fields | also `postmark`, `mailgun`, `sendgrid`; `sender`, `recipient`, `subject_contains`; `email` |
| Template placeholders | `event.*` of the normalized event | also `event.from`, `to`, `cc`, `subject`, `message_id`, `attachments` |
| Webhook endpoint | `POST /v1/triggers/{id}/fire` | also `…/fire/{token}`; the bearer-token exemption covers both |
| Trigger store | `triggers`, `trigger_runs` (`by_` on PostgreSQL) | also `trigger_nonces` / `by_trigger_nonces`, made like the others (catalog first, each step alone under the advisory lock) |

## Added with warm pools

See [warm pools](pools.md).

| Surface | Before | Now |
|---|---|---|
| `[workspace.pool]` in `branchyard.toml` | none | `size`, `labels`, `max_age_minutes`, `max_behind`, `base`; checked strictly; not part of the trust digest; in `schema/branchyard.config.json` |
| `WorkspaceSpec` | through `share` | adds `pool` (`PoolSpec`: `size`, `labels`, `max_age_secs`, `max_behind`, `base`); in `schema/contract.json` |
| `WorkspaceReport` | through `environment` | adds `pool` (`PoolUse`: `slot`, `reason`, `requested_ms`, `worktree_ms`) on the setup event of a branch whose workspace has a pool; `by log` adds `worktree from warm pool slot …` or `no warm pool slot (…)` |
| SDK | none | `Yard::pool_status`, `pool_slots`, `fill_pool`, `drain_pool`, `keep_pool` (`PoolStatus`, `PoolSlot`, `PoolSlotState`, `PoolFill`, `PoolDrained`, `PoolKeeper`, `pool_recipe`, `POOL_*` defaults); `Repository::adopt_worktree` in `branchyard-workspace` |
| `by env pool status\|fill\|drain` | none | with `--json`; `fill` needs trust and is refused in a harness; `--remote` refused |
| `by run`, `fan`, a server's tasks | always made a worktree | a new top-level host branch takes a ready slot of its pool when one fits |
| `by serve`, `by worker` | | keep each served repository's pool filled when they carry its labels and may run its scripts |
| `by stats` | | adds `pool` and `start` lines, and `pool` in `--json` |
| `/metrics` | | adds `branchyard_pool_slots`, `branchyard_pool_claims_total`, `branchyard_pool_slots_made_total`, `branchyard_pool_fill_seconds`, `branchyard_pool_slots_discarded_total`, `branchyard_start_seconds` |
| Store | | `pool_slots` (SQLite, in the `BEGIN IMMEDIATE` schema transaction) and `by_pool_slots` (PostgreSQL, one catalog-checked step) |

## Added with knowledge, plans and goals

See [knowledge](knowledge.md) and [plans and goals](plans-and-goals.md); each has its own surface table.

| Surface | Before | Now |
|---|---|---|
| Repository knowledge | none | `Yard::knowledge`, `knowledge_entry`, `add_knowledge`, `adopt_knowledge`, `reject_knowledge`, `edit_knowledge`, `remove_knowledge`, `distill`, `use_knowledge` (`KnowledgeEntry`, `KnowledgeScope`, `KnowledgeSource`, `KnowledgeStatus`, `KnowledgeSettings`, `DistillTrigger`, `Distilled`, `export_knowledge`, `parse_distilled`); `by knowledge list\|show\|review\|adopt\|reject\|edit\|add\|rm\|distill\|export`, locally and with `--remote` (a server distills with the extractor only); `/v1/repos/{repo}/knowledge…` and `…/branches/{b}/distill`; the client's `knowledge_api`; no delegation operation |
| `[knowledge]` in `branchyard.toml` | none | `provision`, `budget_tokens`, `distill_on`, `distiller`; checked strictly; in `schema/branchyard.config.json` |
| `Activity::Provisioned` | `auth`, `files`, `env`, `secrets`, `unused_secrets`, `connectors` | adds `knowledge`, the entry ids given (left out when none); `by log` prints `knowledge #3, #1` |
| `Activity::Knowledge`, `Activity::Plan`, `Activity::Goal` | none | `knowledge`, `plan` and `goal` in `by log --json`, a line in `by log`; in `schema/contract.json` |
| `BranchStatus::AwaitingPlanApproval` (`awaiting_plan_approval`) | none | a branch whose plan waits; `by ls`/`show` say `awaiting plan approval`, `by watch` shows `?`; a plain send is refused (`denied`) until it is decided; notifications ask for you |
| Plan first | none | `TaskOptions::plan`, `TaskBuilder::plan`, `Spawn::plan`; `by run\|fan\|spawn --plan`, `[fleet.<kind>] plan`; `plan` in a task request and the MCP `spawn` tool |
| Plan decisions | none | `Yard::plan`, `approve_plan`, `reject_plan`, `plan_from_events`; `by plan show\|approve [--edit\|--file]\|reject [--reason] [--replan]`, locally, remotely and in a harness; `a`, `e`, `X` in `by watch`; `…/plan`, `…/plan/approve`, `…/plan/reject` (operations `approve_plan`, `reject_plan`); `Delegate::approve_plan`, `reject_plan`, the MCP `approve_plan`, `reject_plan` tools, `branchyard.approve_plan`, `reject_plan` |
| Goals | none | `TaskOptions::goal` (`Goal`, `GoalVerdict`, `parse_goal_verdict`), `TaskBuilder::goal`, `Yard::goal`, `goal_from_events`; `by run\|fan --goal [--goal-rounds N] [--goal-judge ID [--goal-judge-command CMD]]`, `[fleet.<kind>] goal_judge`; `goal` in a task request (`GoalRequest`); `by show` adds `plan` and `goal` |
| `FleetEntry` | through `connectors` | adds `plan`, `goal_judge` |
| `Error` | | adds `UnknownKnowledge` (`unknown_knowledge`, HTTP 404) and `NoPlan` (`no_plan`, HTTP 409) |
| The fake ACP agent | `REPLY_FILE` | adds `REPLY_SEQUENCE <dir>`: the first file's contents, removed, for a judge answering a sequence |

## Added with egress policy

A branch's harness reaches only the hosts its policy allows, through an allowlisting proxy, and tool requests can be answered by a named preset; see [egress](egress.md).

| Surface | Before | Now |
|---|---|---|
| `Provisioning::network` (`Network`, `NetworkEnforce`, `NetworkRule`, `network_narrow`) | none | `--network open\|none\|HOSTS` and `--network-enforce` on `run`, `fan`, `send`, `fork`, `reincarnate`; `[network] allow`, `enforce` for new branches; a seat's `network` in a rig; `provision.network` over HTTP and `by --remote`; stored with the branch; narrowed for children, seats and sends (`denied` when wider) |
| Egress proxy and confinement | none | `branchyard_runtime::egress::{Proxy, Verdict, Decision}`; `LocalProvider::spawn_confined`, `confinement`; `Session::start_confined`; `BRANCHYARD_EGRESS_NETNS=off` |
| Inspected hosts (`[METHOD|METHOD ]HOST[:PORT][/PATH]` rules) | rules named hosts and ports only | `HostRule::{methods, path, allows_request, inspects}`, `PathPattern`, `Network::{inspects, rule_for_request, has_inspected_rules}`; `branchyard_runtime::egress::{Authority, Interceptor}`, `Proxy::intercept`, `Verdict::inspect`, `Decision::path`; a certificate authority per branch under `.branchyard/egress/<branch>/` (`Store::egress`), the trust variables `branchyard::egress::TRUST_VARIABLES` on the harness, `ca_bundle` on the `applied` event and `path` on `decision` events; the schemas' rule pattern widened |
| Gateway translation (`[[models.routes]] backend_model`) | a route never sent an Anthropic request to an OpenAI backend | `RouteConfig::backend_model` (`branchyard.toml`, a server's `models`, `by models`); `branchyard::models::translate` (Messages to chat completions and back, streamed or not); `ModelCall::translated` on `model` events, `by log` (`via NAME as MODEL`); usage rows and pricing by the backend's model; direct mode considers translating routes |
| `devcontainer.json` import and `[workspace.env]` | `by init project` imported emdash, Orca, Superset and Conductor files; scripts got only `BRANCHYARD_*` | `branchyard_setup::import::devcontainer` (two locations, JSONC, lifecycle commands, variables rewritten, notes for what needs a container); `Imported::{env, prepare, inputs}`, `WorkspaceFacts::{env, prepare, inputs}`; `[workspace.env]` (`WorkspaceConfig::env`, `WorkspaceSpec::env`, `WorkspaceSpec::expanded_env`, `workspace::expand`) for setup, teardown and run scripts, `by workspace run`, `Yard::workspace_env` and the harness, in the section's digest and the environment recipe; schemas regenerated |
| `SandboxProvider::exec_confined`, `Capabilities::egress`, `Operation::Egress` | none | the local provider declares it where it can confine; Microsandbox, Substrate and recipes do not and refuse; the conformance suite's `egress_confinement` |
| The file guard ([modes](modes.md#the-file-guard)) | a preset decided only the tool calls a harness asked about; unavailable Landlock only warned | `--permissions read-only` and `edit-worktree` hold a local harness's writes with Landlock, with `--guard best-effort\|required` (`best-effort` default, refused inside a harness), `[defaults] guard`, a rig seat's `guard`, `Provisioning::guard` (`GuardEnforce`, `guard_narrow`), and server `require_file_guard` / `require_trigger_file_guard` (both off by default). Under `required`, `run`, `send`, `fork` and `spawn` refuse (`unsupported`, `Error::GuardUnavailable`) when Landlock cannot hold, including `BRANCHYARD_GUARD=off` or a non-isolated `HOME` holding the repository. `Guard::Landlock` and `Guard::Unguarded` carry `enforcement: enforced \| advisory \| refused` (`GuardEnforcement`), recorded per turn as `Activity::Guard` (`guard` in `by log` / `by log --json` and `schema/contract.json`) and on `BranchInfo::guard` / `Inspection::guard` (`by ls --json`, `by show`, `by inspect`). `ExecSpec::writable`, `ExecSpec::refuse_write_scope`, `Operation::WriteScope`, `branchyard_runtime::{Confinement, ENV_GUARD}`, `LocalProvider::write_guard`, `Session::start_local`, `branchyard::guard::{support, check, banner}`, `by doctor`'s `host.landlock` (fails when `[defaults] guard = "required"` and Landlock is unavailable) |
| `Activity::Egress` (`EgressActivity`, `EgressEnforcement`) | none | `egress` in `by log --json` and event streams (`applied` once per turn, `decision` per destination), a line in `by log`, the latest decision in `by watch`, `egress` in `by show` and `by show --json`; in `schema/contract.json` |
| Refusals | | `unsupported` before anything is created when a `required` network policy or `required` file guard cannot be enforced (a sandbox provider or host without confinement, `BRANCHYARD_GUARD=off`, a non-isolated `HOME` holding the repository, or a kernel without Landlock); a turn fails naming the reason when that is found only as it starts |
| `PolicyPreset` (`PresetRules`, `EDIT_TOOLS`, `SHELL_TOOLS`, `WEB_TOOLS`) | none: rigs refused `permission_policy` | `--permissions read-only\|edit-worktree\|full` wherever `--yes` is; `[defaults] permissions` takes the presets; `policy.preset` in a request (`PolicySpec::preset`); a seat's `permission_policy` in a rig (a top-level one is refused); `plan::read_only` is the `read-only` preset |
| `RigPlan`'s `root.policy` | `default`, `deny`, `allow`, `delegation_commands` | adds `preset` when a seat names one; the rules include its expansion |
| `[network]` (`allow`, `enforce`, `mirrors`), `[defaults] permissions` and `[defaults] guard` in `branchyard.toml`; `network`, `guard` and `permission_policy` on a rig seat; `require_file_guard` and `require_trigger_file_guard` in server config | none; `ask` or `yes` | in `schema/branchyard.config.json`, `schema/rig.json`, and `schema/server.config.json` |

## Added with the model gateway

A harness's model calls can go through a gateway of Branchyard's for each turn, on the turn's token, and one token carries every scope; see [model gateway](model-gateway.md).

| Surface | Before | Now |
|---|---|---|
| `Provisioning::models` (`models::ModelAccess`, `models::narrow`) | none | `--model-gateway[=MODELS]` on `run`, `fan`, `send`, `fork`, `reincarnate`; `[models] allow` for new branches; a seat's `models` in a rig; `provision.models` over HTTP and `by --remote`; stored with the branch, kept by sends, narrowed for children, seats and sends (`denied` when wider) |
| `[models]` in `branchyard.toml`; `models` and `ceilings` in a server's configuration file | none | backends (`api` including `genai` and `google-businessaicode`, `url`, `key` by secret name, `key_command`, `auth` / `token_proxy` / `audience`, `allowed_routes`, `header`), routes (`model`, `backends`, `weights`, `fallbacks`, `requests_per_minute`), `budget` (daily and monthly cost and tokens, `alert_at`, `windows`), `telemetry`, `tags`, `prices`, `listen`, `sandbox_host`, `seed`; in `schema/branchyard.config.json` and `schema/server.config.json` |
| `Yard::use_models`, `Yard::models`, `Yard::model_usage`, `Yard::use_ceilings`, `Yard::ceiling` | none | the yard's gateway settings, its stored usage records, and each person's `Ceiling` |
| `branchyard::models` (`Gateway`, `Config`, `Signer`, `KeySource`, `Api`, `UsageRecord`, `Tokens`, `UsageTotals`, `summarize`, `period_starts`, `pricing`) | none | the gateway's settings and records; a turn's gateway is the engine's |
| `Activity::Model` (`ModelActivity`: `gateway`, `direct`, `call`, `alert`; `ModelCall`) and `Activity::Access` (`AccessActivity`) | none | `model` and `access` in `by log --json` and event streams, lines in `by log`, the latest call in `by watch`, `models` in `by show` and `by show --json`; in `schema/contract.json` |
| Token claims | `iss` … `by_grants`, `by_purpose` | adds optional `by_models`, `by_network`, `by_delegation` (`NetworkScope`, `DelegationScope`); without them a token is as before, and Anvil ignores them |
| `by models [--period day\|month\|all] [--json]` | none | routes, backends (key source and whether set), budgets with today's and this month's spending, usage by model |
| `by models list [--refresh] [--harness ID] [--gemini-url URL] [--openai-url URL] [--anthropic-url URL] [--json]` | none | the models each key can call, asked of Gemini's, OpenAI's and Anthropic's APIs and each `[models.backends]` entry with a key (`GEMINI_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `BRANCHYARD_GEMINI_URL`, ...), cached in the live catalog cache with its age (`--refresh` asks again), the models nothing prices marked, a harness's catalog list beside the live one; honors `HTTPS_PROXY`, `NO_PROXY`, `SSL_CERT_FILE` ([model gateway](model-gateway.md#listing-models)) |
| `by stats` | | adds `model_calls`, `model_tokens`, `model_cost_usd` |
| `/metrics` | | adds `branchyard_model_calls_total`, `branchyard_model_tokens_total`, `branchyard_model_cost_usd_total` |
| `BranchInfo::cost_usd` | the harness's own estimate | on the gateway, the metered cost of the branch's calls |
| Store | | a `model_usage` table (SQLite) and `by_model_usage` (PostgreSQL, made on its own when missing) |
| `--budget-usd` | the harness's estimate | also the gateway's metered cost, held before each call |

## Added with the wide map

See [wide map](map.md), which has the full surface table for the server.

| Operation | SDK | by | by --remote | HTTP | client | delegation |
|---|---|---|---|---|---|---|
| Run a map | `Yard::map(MapSpec, &MapOptions)` → `MapReport`; `MapProgress` per item | `map PROMPT --items FILE\|--from-command CMD\|stdin [--schema F] [--out F] ...` | the same; routing refused | `POST /v1/repos/{repo}/maps` (`MapRequest`) → `Operation` of kind `map` | `Repo::submit_map`; Python `Repo.map` | no |
| Resume a map | `Yard::map_spec`, then `Yard::map` | `map resume NAME [--retry-failed]` (the recorded command line and items) | the server's recorded request | `POST .../maps/{name}/resume` (`MapResumeRequest`) | `Repo::resume_map`; Python `Repo.resume_map` | no |
| List, show, forget | `Yard::maps`, `map_report`, `remove_map` | `map ls\|show NAME\|rm NAME`; `ls` adds a `maps` section; `show NAME` shows a map when no branch has the name; `watch`'s header | the same (no `watch` line) | `GET .../maps`, `GET\|DELETE .../maps/{name}` | `Repo::maps`, `map`, `remove_map`; Python `maps`, `map_report`, `remove_map` | no |
| Items, templates, answers, tables | `parse_map_items`, `ItemFormat`, `MapItem`, `map_item_id`, `check_map_template`, `render_map_prompt`, `parse_map_answer`, `JsonSchema`, `map_rows_csv`, `map_rows_jsonl`, `map_item_prompt`, `map_follow_up_prompt`, `map_reduce_prompt`, `check_map_spec`, `map_default_name` | n/a | n/a | n/a | n/a | no |

| Surface | Before | Now |
|---|---|---|
| `.branchyard/maps/<name>/` | none | `map.json`, `results.jsonl`, `reduce.json`, `lock` |
| `OperationKind` | through `reject_plan` | adds `map` |
| `OperationResult` | `branches`, `merged`, `descendants`, `inspection` | adds `map` (`MapReport`), and `merged_all` (`MergedAll`) for an integration with `with` |
| `MapRequest`, `MapResumeRequest`, `MapList`, `MapReport` | none | in `schema/contract.json` |
| `by ls` (text) | branches | then `maps`, when there are any; `--json` unchanged |
| `by explain NAME [--json]` | separate logs and branch details | Show execution, model decisions, request IDs and next steps for one branch. |
| `by show NAME` | a branch | also a map, when no branch has the name |
| `by watch` | header with usage | adds `map NAME x of n done, ...` for running and unfinished maps, locally |
| `judge::message`, `goal::send_options` | private | crate-visible, reused by the map |

## Added with the harness lifecycle

See [harness lifecycle](harness-lifecycle.md).

| Surface | Before | Now |
|---|---|---|
| `by harnesses` | the profiles and whether each is on `PATH` | this machine's inventory: installed harnesses with version (asked all at once, ten seconds each; `slow to start` when one does not answer), login (`logged in`, `key set (VAR)`, `key stored (VAR)`, `credentials found`, `logged out`, `login not verified`, `unknown`), live run (`live 9/9` or `no live run`) and quota, cached a minute, the listing then ending its summary with `(cached 23s ago; --refresh asks again)` (`--refresh`); `--json` prints `Inventory`; the old view is `--profiles`; `--all` unchanged |
| `by harnesses --on TARGET` | none | `ssh://[user@]host[:port]` or `recipe:NAME` (a fresh machine, destroyed after) |
| `by harnesses --remote URL` | the server's profiles | its live workers and their inventories (`GET /v1/inventory`; the profiles are `--profiles`) |
| `by harnesses install\|update ID` | none | the catalog's command, pinned where it can be (`--version`), under `[harnesses] install` and `allow` (`--yes` answers an ask), verified by detecting again (one that does not is `command_failed`, exit 1, the attempt in the `--json` error's `result`); a policy refusal is `denied`, exit 4; here or `--on ssh://`; refused on a recipe and with `--remote` (exit 2) |
| `by harnesses login ID` | none | the harness's own login with the terminal (also over `ssh -t`); without one, the exact command to run and where, and exit 3 (with `--json` the error envelope, kind `manual`, with `status` `manual`, `run` and `exit`; a flow that exits non-zero is `command_failed` with `status` `failed`, exit 1; `done` and `stored` otherwise); `--api-key` stores a key 0600 and names it in `[secrets]`; `--provider zai` (or `gemini`) logs the harness in to that provider with its key, stored once per provider as `ZAI_API_KEY` or `GEMINI_API_KEY`, the choice in `[logins]`, and prints the `export` line for your own home (with `--yes`, also writes Codex's `config.toml` or Antigravity's or OpenCode's setting, shown first); for Antigravity with `GEMINI_API_KEY` set, shows and (with `--yes`, or a yes on a terminal) merges `modelProvider: "gemini"` into its settings |
| `by harnesses update ID --qualify [--version V] [--with-model] [--yes] [--json]` | none | install the release into a private prefix (`npm install --prefix`; a piped installer or `brew` is `unsupported`, exit 4), check it without a model (`install`, `version`, `handshake` through the default profile's driver, `flags`, `plugin`), and pin it in `qualified.toml` beside the user configuration on a pass; the current install is untouched, a failure changes nothing (`command_failed`, exit 1, naming each failed check, the attempt in `result`); `--with-model` also runs `branchyard-qualify` and writes a dated record, the only path that makes a pin `live`; local only (`--on`, `--remote` exit 2) |
| `by harnesses update ID` (no `--version`) | the profile's checked version | the qualified pin when it is newer than the profile's checked version |
| `by harnesses qualified [--json]` | none | the qualified pins with their evidence: `hermetic` (the checks) or `live` (a record path) |
| `branchyard::qualified_pin(id) -> Option<QualifiedPin>` | none | the pin of a harness on this machine, for the toolchain image builder; `branchyard::qualified` has the types, the checks and the file |
| `by harnesses log` | none | every install, update, qualification and login, from `harness-events.jsonl` beside the user configuration |
| `[harnesses]` in `branchyard.toml` | none | `install` (`never`, `ask`, `auto`) and `allow`; a repository may only set `install = "never"`; in `schema/branchyard.config.json` |
| `[logins]` in `branchyard.toml` | `Provisioning::logins` | provider logins by harness ID (`claude-code = "zai"`), with the provider's key from `[secrets]`; applied to branches with a private home, not on the model gateway; `by harnesses login ID --provider NAME` writes it; SDK `branchyard::logins` (`LOGINS`, `PROVIDERS`, `check`, `exports`) |
| SDK | none | `branchyard::inventory`: `Inventory`, `HarnessState`, `Login`, `LoginState`, `Evidence`, `Quota`, `DetectOptions`, `detect_local`, `detect_with`, `script`, `parse`, `InventoryCache`, `InstallPolicy`, `InstallMode`, `Permission`, `InstallPlan`, `plan`, `install`, `Installed`, `HarnessLog`, `HarnessEvent`, `HarnessGate`, `LocalGate`, `harness_of`, `key_variables` |
| `RouteOptions` | `kind`, `seed`, `attempts`, `failover`, `excluded` | adds `harnesses`: the machine's inventory, consulted for candidates run by name |
| Worker labels | `a-z`, `0-9`, `.`, `_`, `-` | also `:`; a worker adds `harness:<id>` for each harness its inventory says can run |
| `workers` / `by_workers` | id, host, pid, labels, repos, seen | adds `inventory` (JSON); `OperationStore::beat` takes it; `LiveWorker::inventory` |
| Task admission on a server | `requires` as requested | adds `harness:<id>` when the task runs harnesses by name and a live worker advertises them ready |
| Server API and client | `GET /v1/harnesses` | adds `GET /v1/inventory` (`InventoryReport`, `WorkerInventory`), `Client::inventory`; in `schema/contract.json` |
| Server configuration | `labels` | adds `inventory` (default true) and `--no-inventory`; `Config::inventory_source`, `ops::InventorySource`, `ops::set_inventory_source` |

## Added with sync

See [sync](sync.md).

| Surface | Before | Now |
|---|---|---|
| `by sync [TASK] [--json]` | none | push and pull one branch (or task ID), or every branch: import what the remote has, fast-forward, record divergence as `refs/heads/conflict/<device>/<n>`, upload what it lacks, swap the manifest |
| `by sync status`, `ls`, `pull TASK` | none | the remote, device, encryption, each task's state and lag, the queue and counters; the remote's tasks; bring a task here |
| `by sync gc [--dry-run]`, `scrub [--sample N] [--seed S]` | none | two-phase collection with grace, retention and holds; read a sample back and check it against its names |
| `by sync hold TASK [--reason R] [--release]`, `rm TASK`, `rotate-key [--to WRAPPER]` | none | legal holds; delete a task from the remote; rotate the tenant key |
| `[sync]` in the user configuration | design only | `remote`, `encrypt`, `passphrase_file`, `algorithm`, `interval`, `bandwidth`, `concurrency`, `retention`, `grace`, `quota`, `device`; refused in a repository's `branchyard.toml`; in `schema/branchyard.config.json` |
| `BRANCHYARD_SYNC_PASSPHRASE`, `BRANCHYARD_SYNC_NEW_PASSPHRASE`, `BRANCHYARD_SYNC_CA_FILE` | none | the passphrase, the new one for `rotate-key --to passphrase`, extra CA certificates for a private endpoint |
| `.branchyard/sync.db` | none | the outbox: queue, task states, resumable uploads, recent outcomes, counters; 0600 |
| Server configuration | none | `sync` (the same keys and `lease_seconds`); operations pull first and run under the task's lease (`sync_lease_held`, `sync_unavailable`, `sync_lease_lost`); `<data_dir>/sync/<repo>.db`; in `schema/server.config.json` |
| `/metrics` | none | `branchyard_sync_bytes_total`, `_objects_total`, `_swaps_total`, `_swap_conflicts_total`, `_retries_total`, `_divergences_total`, `_corrupt_total`, `_errors_total`, `branchyard_sync_pending`, `branchyard_sync_lag_seconds` |
| Service registry | no `sync_lease` | a held task lease, with `task`, `attempt`, `remote` and `epoch` |
| Crate | none | `branchyard-sync`: `ObjectStore` and its backends (`file`, `s3`, `gcs`, `azure`, `git`, `memory`), `store::conformance`, `Remote`, `Settings`, `TaskState`, `SyncReport`, `plan`, `SyncSource`, `BranchSource`, `ChunkId`, `Segment`, `manifest::Manifest`, `seal::{Sealer, Encryption, Algorithm, rotate}`, `kms::{Wrapper, Passphrase, GcpKms, AwsKms, AzureKeyVault}`, `lease::{LeaseKeeper, LeaseRecord}`, `gc::GcReport`, `scrub::ScrubReport`, `outbox::Outbox`, `replicator::{Replicator, SourceProvider, Status}`, `yard::YardTasks`, `SyncConfig`; `testing` (feature) for the stand-ins |
| Engine | a checked-out ref was never moved by sync | (sync only) a clean worktree follows a fast-forward pulled from the remote |

## Added with the ambient registry

See [registry](registry.md).

| Surface | Before | Now |
|---|---|---|
| `by services [--kind K] [--all] [--json]` | none | this repository's registered services with state, health, lease, owner, endpoint and capabilities; with `--remote`, the server's fleet |
| `by services gc [--json]` | none | expire services whose lease ran out or whose owner is gone and reclaim what Branchyard started for them |
| `by catalog refresh [--mcp-registry URL] [--npm-registry URL] [--max-pages N] [--only connectors\|harnesses] [--json]` | none | read the official MCP registry and npm, cache with ETags and checksums (`BRANCHYARD_CATALOG_DIR`, `BRANCHYARD_MCP_REGISTRY`, `BRANCHYARD_NPM_REGISTRY`) |
| `by catalog status [--json]` | none | what is cached, from where, verified against its checksums; refused when they do not match |
| `by connectors catalog` | the static catalog | the static catalog, then the cached MCP registry entries (`"live": true`, `version`, `same_as`) |
| `by harnesses`, `by harnesses update ID` | no upstream versions | a newer npm release noted, from the cache |
| `[connectors] gateway` | required for connectors | optional: an explicit pin; without it `by gateway start` picks a port and registers the gateway, and consumers resolve it |
| `by gateway start` | refused without `gateway`; "running elsewhere" when something listened | picks a port when nothing is pinned; adopts a gateway it did not start at a pinned URL (`adopted`) |
| `by gateway status --json` | URL from the configuration | adds `source` (`pinned` or `registry`) and `service` |
| `GET /.well-known/branchyard` | none | public: `WellKnown` (version, API, `jwks_uri`, repositories, scopes, live services' kinds and capabilities) |
| `GET /v1/services`, `POST /v1/services`, `DELETE /v1/services/{id}`, `POST /v1/services/gc` | none | the fleet's registry: list (`read`), register or renew, deregister, reap (`admin`) |
| `.branchyard/registry.db` | none | the repository's registry, 0600; `BRANCHYARD_REGISTRY` names another file |
| server store | no services | `services` (SQLite), `by_services` and `by_service_seq` (PostgreSQL) |
| Rust client | none | `services`, `register_service`, `deregister_service`, `reclaim_services`, `well_known`; `RegisterServiceRequest`, `ServiceList`, `ServiceSummary`, `WellKnown` in `schema/contract.json` |
| SDK | none | `branchyard::services`: `Service`, `Capability`, `Endpoint`, `ServiceOwner`, `Health`, `ServiceState`, `Reclaim`, `ProcessGroup`, `Query`, `Clock`, `ServiceStore`, `Rows`, `LocalRegistry`, `Registration`, `resolve`, `candidates`, `expire`, `reap`, `reclaim_process`, `watch`, `Outcome`, `Reaped`, `conformance`; `Yard::services`, `register_service`, `resolve_service`, `reclaim_services`, `has_services` |

## Added with task repositories

See [task repositories](task-repos.md).

| Surface | Before | Now |
|---|---|---|
| `by task new "PROMPT" [--folder PATH \| --no-files] [--large-threshold BYTES] [run flags]` | none | in a repository, `by run` as a task; with `--folder`, a task whose repository is `$BRANCHYARD_HOME/tasks/<id>/` and whose folder changes only on accept; with `--no-files`, a task whose results are its repository; then its first attempt |
| `by task ls [--json]`, `by task show TASK [--json]` | none | this repository's tasks, then those with a repository of their own: ID, files, attempts by status, title; one task with what was asked, by whom, its policy, its repository, and each attempt's status, turns, checkpoint and conversation. `TASK` is an ID, a prefix of at least 4 characters, or an attempt |
| `by task open TASK [--attempt A] [--editor E \| --print]` | none | an attempt's worktree, as `by open` |
| `by task rewind TASK [--attempt A] --to N [--yes] [--json]` | none | `by rewind` of the attempt, its files and conversation together |
| `by task fork TASK "PROMPT" [--attempt A] [--at N] [fork flags]` | none | another attempt, from the attempt's candidate or its checkpoint N |
| `by task accept TASK [--attempt A] [--into TARGET] [--json]` | none | in a repository, `by merge`; in a task's own repository, `main` becomes the attempt's record, with the files its branch holds now, and the folder gets exactly its change, refused (nothing written) where the folder changed outside the task |
| `by task rm TASK [--yes] [--json]` | none | the task and its attempts; never the folder |
| `by show` | no task | a `task` line (`<id> (attempt k of n): <title>`); `--json` adds `task` (`id`, `title`, `attempt`, `attempts`) |
| `by watch` | no task | the detail pane's `task` line |
| `by run`, `by fan`, `by map`, `by fork`, `by reincarnate` | branches only | each top-level branch is a task's attempt (a fan's and a map's share one; a fork joins its parent's) |
| `refs/branchyard/<branch>/<incarnation>/record-<N>` | none | the task's record of checkpoint N: its files and `.task/` (`task.toml`, `conversation/<turn>.jsonl`, `effects.jsonl`); deleted with the branch |
| `.branchyard/tasks/`, `.branchyard/task-attempts/` | none | the yard's tasks and which task each attempt belongs to |
| `$BRANCHYARD_HOME` (default `~/.branchyard`) | none | `tasks/<id>/{git,work,accept}` for tasks with a repository of their own, `chunks/<aa>/<blake3>` for large files |
| `branchyard.task`, `branchyard.files`, `branchyard.folder`, `branchyard.home`, `branchyard.largeFileThreshold`, `branchyard.chunks` | none | a task repository's git config |
| `GET /v1/repos/{repo}/task-records`, `GET /v1/repos/{repo}/task-records/{task}` | none | `TaskList` and `TaskView` (`read` scope); `by --remote task ls` and `show` |
| Rust client | none | `Repo::tasks`, `Repo::task`; `TaskList` and `TaskView` in `schema/contract.json` |
| SDK | none | `branchyard::tasks`: `Task`, `TaskFiles`, `TaskView`, `AttemptView`, `NewTask`, `Accepted`, `create`, `list`, `view`, `find`, `task_of`, `pick_attempt`, `accept`, `accept_owned`, `remove`, `remove_home`, `home_tasks`, `open_home`, `home`, `new_id`, `effects_snapshot`, `TaskRepo`, `reachable_chunks`, `ChunkStore`, `Pointer`, `large`; `TaskOptions::join_task`; `Policy::summary` |

## Added with approvals and effects

Every connector call that changes the world is decided, written to a ledger before it is made, and undone where the upstream allows; see [effects](effects.md).

| Operation | SDK | by | by --remote | HTTP | client | delegation |
|---|---|---|---|---|---|---|
| List asks | `Yard::approvals`, `approval` | `approvals [ls [--all]] [--json]` | yes | `GET …/approvals[?all=true]` | `Repo::approvals` | no |
| What waits for a person | `Yard::branches`, `branch` (`BranchInfo::awaiting`, `BranchInfo::stage`), `asking` | `ls` and `watch` show `waiting for approval: …`; bare `by`, `by hook` and `by statusline` read each branch's stage | yes | `GET …/decisions` (`DecisionList`) | `Repo::decisions` | no |
| Which files are in whose hands (the ground plan) | `Yard::branches`, `Branch::diff`, `diff_files` | none | no | `GET …/ground` (`Ground`, `GroundFile`, `GroundBranch`) | `Repo::ground` | no |
| A branch's shape: each turn's span, outcome, cost, tokens and startup, its tool calls by time and name, and the marks inside it (steers, permissions and their answers, stalls, delegations, judge scores), with none of its content ([reading a branch](server.md#reading-a-branch)) | `Timeline::of` over `Branch::events` | none | no | `GET …/branches/{b}/timeline` (`Timeline`, `TimelineTurn`, `TimelineTool`, `TimelineMark`, `MarkKind`) | `Repo::timeline`; Python `Repo.timeline` | no |
| What waits for a person in a project's workspaces (outputs to accept, sessions that stopped) | none: a workspace is a server resource | none | no | `GET /v1/projects/{project}/decisions` (`DecisionList`; `output` and `session` decisions) | `Client::project_decisions` | no |
| Answer an ask | `Yard::answer_approval` | `approvals allow\|deny ID\|--branch B [--reason]`; `A`, `D` in `by watch` | yes | `POST …/approvals/{id}/allow\|deny` (`ApprovalAnswerRequest`) | `Repo::answer_approval` | `Delegate::answer_approval`, the MCP `answer_approval` tool, `by approvals` in its shell; descendants only |
| The ledger | `Yard::effects`, `effect`, `effect_history` | `effects [--branch B] [show ID] [--json]` | yes | `GET …/effects[?branch=]`, `GET …/effects/{id}` | `Repo::effects`, `effect` | no |
| Promote a staged effect | `Yard::promote_effect`, `promote_staged` | `effects promote ID`; `merge --promote-effects` | yes | `POST …/effects/{id}/promote` | `Repo::promote_effect` | no |
| Reconcile | `Yard::reconcile_effects`, `reconcile_effects_at` | `effects reconcile` | yes | `POST …/effects/reconcile` | `Repo::reconcile_effects`; Python `Repo.reconcile_effects` | no |
| Undo | `Yard::undo_plan`, `undo_plan_at`, `undo_effects`, `undo_effects_at`; `effects::undo::render` | `undo BRANCH [--to N] [--plan] [--only ID...] [--yes] [--json]`; `rewind` notes what it leaves upstream | upstream only | `GET\|POST …/branches/{b}/undo` (`UndoRequest`, `UndoReport`) | `Repo::undo_plan`, `undo`; Python the same names | no |

| Surface | Before | Now |
|---|---|---|
| A turn's `ANVIL_GATEWAY_URL` | the gateway | the turn's effect-ledger proxy in front of it; the token and its audience unchanged; the egress rule names the proxy |
| `Provisioning::approvals`; a rig seat's `approvals` | none | the seat's policy (`rules`, `classes`), narrowed for children and kept by sends; in `schema/contract.json` and `schema/rig.json` |
| `[approvals]`; `[connectors] effects_proxy`, `effects_listen`, `effects_sandbox_host` | none | the person's policy and the proxy's settings; in `schema/branchyard.config.json` |
| A server's `approvals` (`admin`, `people`) and `connectors.effects_*` | none | in `schema/server.config.json` |
| `branchyard::effects` | none | `EffectEntry`, `EffectState`, `EffectClass`, `Undo`, `UndoKind`, `Lookup`, `ApprovalRecord`, `Staged`, `EffectMove`, `EffectChange`, `EffectEvent`, `project`, `ApprovalAsk`, `AskAbout`, `AskAnswer`, `EffectActivity`, `ApprovalSettings`, `ApprovalPolicy`, `Approval`, `Layer`, `Layers`, `Resolved`, `Subject`, `resolve`, `narrow_approvals`, `is_deletion_name`, `ulid`, `request_digest`, `short_id`; `mcp` (the gateway's wire), `proxy::EffectProxy`, `reconcile::Reconciled`, `undo` (`UndoPlan`, `UndoItem`, `UndoOutcome`, `render`, `clock`); `Yard::use_approvals`, `approval_settings` |
| `PolicyPreset::approvals`, `Policy::preset`, `Policy::with_preset` | none | a preset's approvals, carried by the policy it makes |
| `connectors::Gateway::effects` (`EffectsProxy`) | none | whether, where and how sandboxes reach each turn's proxy |
| `Activity::Effect` (`EffectActivity`: `proxy`, `asked`, `answered`, `blocked`, `entry`); `DecisionSource::Approval` | none | `effect` in `by log --json` and event streams, lines in `by log`, the latest in `by watch`, `effects` in `by show` and `by show --json`; in `schema/contract.json` |
| `/metrics` | | adds `branchyard_effects{repo,class,state}` and `branchyard_approvals_pending{repo}` |
| The companion page | Branches, Inbox, Triggers, Queue, Settings | adds Approvals (asks and the ledger) and the `approval` notice; push kind `approval` |
| Store | | `effects`, `effect_events`, `approval_asks` (SQLite); `by_effects`, `by_effect_events`, `by_approval_asks` (PostgreSQL, each made on its own when missing) |

## Added with the operations table, leaf capabilities and discard

| Surface | Before | Now |
|---|---|---|
| `branchyard::operations` | none | `OPERATIONS` (each delegation operation's `by` subcommand and flags, MCP tool and arguments, Python function and keyword arguments, `Delegate` method, `Capability`, where it may run, and which flags a harness may not pass and why), `Operation`, `Param`, `Capability`, `Context`, `Contexts`, `tools`, `by_tool`, `by_name`, `is_harness_command`, `limit_text`, `LIMIT_FLAGS`, `SHARED_TASK_FLAGS`; parity tests in `branchyard`, `branchyard-mcp` and `branchyard-cli` check every surface, the skill and `docs/delegation.md` against it |
| A delegated branch whose envelope allows no children (a leaf) | no token, no tools: `by` refused it, so it could not publish, read artifacts, ask, report or read its inbox | a token for its turns scoped to its own branch: itself, its storage and its parent's inbox; spawning and acting on descendants refused `denied` (the engine checks each call's `Capability`); the MCP server; the Python module; a short note ([`plugins/branchyard/leaf.md`](../plugins/branchyard/leaf.md)) instead of the skill |
| `BRANCHYARD_BY`, `by` first on `PATH` | a delegating harness only | every local harness |
| `Policy::allow_delegation_commands`, `--allow-delegation` | eight subcommands | every operation the table allows inside a harness |
| `by discard <child> [--reason TEXT]`, `Yard::discard`, `Delegate::discard`, `branchyard.discard`, the MCP `discard` tool | none | `BranchStatus::Discarded { reason }`; record, worktree and cost kept; no longer counted in `max_children`; its reservation drops to what it spent; dependents blocked |
| `by cancel` on a settled child | "nothing was running" | a success that changes nothing, `Cancelled::already`, and `Cancelled::note`: `had already stopped (...)` and what to use instead (`integrate`, `send`, `discard`) |
| `by rm` | a `release a lease dropped without finish: fenced` warning, its lease deleted with its record before release | no warning: the lease is spent by the delete (`Store::delete_held`) |
| Command logs on stderr | ANSI colors always | colors only on a terminal without `NO_COLOR` (`branchyard_server::logging::ansi`) |
| `by run --deny T,T`, `TaskOptions::deny`, `TaskRequest::deny` | none (`by spawn --deny` only) | denials stored with the branch, ahead of every turn's policy, passed on to its children |
| `by run --mcp NAME=https://URL`, `--mcp-header NAME:HEADER=VAR\|@FILE` | stdio only (`--mcp NAME=COMMAND`) | an HTTP MCP server, its headers secrets read each turn (needs a private home) |
| `by spawn --max-children`, `--harnesses`; `SpawnRequest::max_children`, `harnesses`, `plan`; Python `spawn(max_children=, harnesses=, plan=)` | SDK and MCP only | every surface |
| MCP `spawn`'s `connectors`, `inbox`'s `unread` | not in the schema; `by inbox --unread --json` returned every message | in the schema; `--unread` filters the JSON too |
| `by artifact publish --media-type`, `Delegate::publish_artifact(path, name, media_type, labels)`, Python `publish(media_type=)` | ignored on the CLI (always `application/octet-stream`) | recorded; the printed line names the media type and that the digest is blake3 |
| `by inspect` text | `harnesses: its own` | the harness and profile, as `harnesses: <harness> (<profile>) only (its own)`; `Inspection::allowed_harnesses` lists the same in JSON, and so does the inspection's `envelope.harnesses`, which showed the stored empty list (`[]`, read as "none") |
| A harness's name in `by spawn`, `by inspect`, `by show`, a spawn's event and an envelope refusal | the profile alone (`spawned x on claude-code-stream-json`), though the person typed `--harness claude-code` | one label everywhere, `branchyard_harness::profiles::label`: `claude-code (claude-code-stream-json)`, the harness typed and the profile it resolved to |
| A cost refusal, `over budget:` | `max_usd` | `max_usd (--budget-usd)` |
| `by graph apply --help` | no edit format | the edit JSON with an example |
| `by <command> --help` of a delegation command | | each flag a harness may not pass marked with the reason; `by inspect`, `events`, `children` and `graph show` keep `[BRANCH]` optional in an error's usage |

## Added with a model per child

| Surface | Before | Now |
|---|---|---|
| `by spawn --model M`, `Spawn::model`, `SpawnSpec::model` (the MCP `spawn` tool and graph proposals' `model`), `SpawnRequest::model`, Python `spawn(model=)` | none: a child ran its seat's or parent's model | every surface; stored in the child's provisioning, like `by run --model` |
| `branchyard_harness::Capabilities::model`, `Requirements::model` | none | whether a driver passes `Open::model`; a spawn naming a model for a driver without it (ACP, Amp) is refused `unsupported` with the driver's reason |
| `BranchInfo::model`, `Inspection::model`, `Spawned::model` | none | the model a branch runs, omitted for its harness's default; a `model` line in `by inspect`, `model` in `by ls --json` |
| `BranchInfo::provider`, `BranchInfo::isolated`, `Inspection::provider`, `Inspection::isolated` | none | where a branch's harness ran (`local`, `microsandbox`, `substrate`, `recipe:NAME`) and whether it had a private home on the host; both serde-default, so records and servers from before them read `local` and `false`; a `provider` line in `by show` and `by inspect`, and the same keys in `by ls --json` ([modes](modes.md)) |
| Claude Code stream-json provisioning of a model | `ANTHROPIC_MODEL` only | `ANTHROPIC_MODEL` and `--model` (`Plan::session.model`) |

## Added with by check

| Surface | Before | Now |
|---|---|---|
| `by check [BRANCH]`, `Delegate::check` → `CheckReport`, Python `check(branch=None)`, the MCP `check` tool | none: a child learned whether its work passed its check only when its parent integrated it | the branch's check (its own or inherited) run on its current work, uncommitted files included, merged into its parent's work as integrating would snapshot it (the parent's uncommitted files included, its excluded files not) in a private temporary worktree; nothing is committed or integrated; a leaf may run it on itself; exits 1 when the work would not get past its check |
| `branchyard_workspace::Workspace::working_commit`, `Repository::check_merged`, `Repository::merged_worktree` (`MergedWorktree`) | none | a worktree's files as a commit reachable from nothing; a check on a head merged into a target as integrating it would, moving no ref |
| The delegate skill and the leaf note | | tell a child to run `by check` before it finishes |

## Added with the HTTP client

A third-party surface (a Slack or Discord bot, a web app, a scheduler) drives `by serve` through [`sdk/python/branchyard_client.py`](../sdk/python/branchyard_client.py); see [SDKs](sdk.md). The engine changes that came with it are about connector grants: what a send keeps, what the wire accepts and what inspection shows.

| Surface | Before | Now |
|---|---|---|
| `GrantEntry` on the wire (`provision.connectors`, `Spawn::connectors`, `SpawnSpec::connectors`, `SpawnRequest::connectors`) | the object only; the MCP `spawn` tool's schema promised strings its handler could not read | the object or the `--connector` string (`"github:write:issues.*"`), on every surface; always written back as the object; `schema/contract.json` says so (`anyOf`) |
| A `send` whose provisioning names no `connectors` | the branch's grant was dropped, so a send that only changed the effort or the model took a delegated child's connectors away | the branch's grant is kept; a send that names one replaces it, narrowed for a delegated child |
| `Inspection::grants` (`by inspect --json`, `by inspect`'s `connectors` line, the HTTP inspection, Python `Inspection.grants`) | none: what a child was given had to be inferred from the narrowing rules | the branch's grant as stored, what its turns' tokens carry and the most a child of its can be given; left out when it has none |
| `sdk/python/branchyard_client.py`: `Client`, `Repo`, `Operation`, `EventStream`, `Grant`, `Surface`, `Conversation`, `Reply`, errors by code | the Rust `branchyard-client` crate and raw HTTP | a standard-library Python client over the whole API: idempotent operations, typed errors, the event stream with resumption, one branch per conversation with `queue`, `steer` and `skip` while busy, a reply's text by the operation's cursors, grants given and inspected |
| `ruff.toml`, the `python` CI job | `tools/` and `tests/` | the client module too, at a Python 3.9 target (`per-file-target-version`); `tests/test_sdk_client.py` in the controls job |
| `sdk/python/pyproject.toml` | loose modules, copied or put on `sys.path` | `pip install ./sdk/python` (or from the extracted SDK archive) installs `branchyard` and `branchyard_client`, no dependencies, at the workspace version, which `tools/package.py` enforces ([install](sdk.md#install)) |
| `Repo.rewind(branch, to)` → `Rewound`, `Repo.fork(..., at=N)`, `with repo.stream() as stream` | none; raw `client.request` | the client's `rewind` and `ForkRequest::at`, with `unknown_checkpoint` a `NotFoundError` and `checkpoint_unavailable` a `ConflictError`; the stream closes when the block ends |
| `branchyard.wait(branch, timeout)` (the in-harness module) | took `poll`, ignored since the wait became `by wait` | no `poll`: a call that passes it is a `TypeError` |
| Python errors, `branchyard.py` and `branchyard_client.py` | two hierarchies: the module's classes with `kind`, the client's with `code`, so an `except` written for one missed the other | one hierarchy, the client's, raised by both through one table (`error_for_code`), each with `code` and `kind` (the same value); the module's names are those classes, `CheckTimedOutError` and `CheckNotStartedError` are `CheckFailedError`s and `StaleRevisionError` a `ConflictError`, and `detail` is `{}` rather than `None` when there is none ([errors](sdk.md#errors)) |
| `branchyard_client.connect()` → `Delegator` | inside a harness `branchyard.py`'s functions and dataclasses; outside `Repo` methods returning `Operation`s, with other names, argument orders and types | one object with `branchyard.py`'s calls and argument names, running them through `by --json` inside a turn and over HTTP outside, waiting on operations, returning the same `Record`s and raising the same exceptions; the engine installs `branchyard_client.py` beside `branchyard.py` for a delegating turn ([one API](sdk.md#one-api-inside-and-outside-a-harness)) |
| Which routes the Python client lacks | unchecked | `RouteParity` in `tests/test_sdk_client.py`: every server route (`docs/facts.json`) is reached by a method, checked against a recorder, or excused with its reason ([SDKs](sdk.md#the-rest-of-the-api)) |
| The routes `branchyard-client` had and the Python client did not (maps, task records, knowledge and distilling, undo and reconciling, scratch locks, a trigger's secret, services, inventory, discovery, Web Push) | excused in `RouteParity` as Rust-only; `client.request` | a method each on `Repo` or `Client`, under the Rust names where Python has no clash (`map`, `map_report`, `task_records`, `task_record`, `knowledge`, `add_knowledge`, ..., `undo_plan`, `undo`, `lock_scratch`, `well_known`, `inventory`, `services`, `register_service`, `push_info`, `subscribe_push`, ...); `unknown_knowledge` and `unknown_message` are `NotFoundError`, `service_held` a `ConflictError`; only routes that are not a client's stay excused |

## Added with the borrowed designs

Five designs from Coder's platform, written from its public documentation and Branchyard's own code ([comparison](comparison.md#coder)): the lifecycle of a branch a trigger keeps alive, a harness's self-reported status, interception records on the model gateway, Claude Code's managed settings in sandboxed turns, and a time limit on kept sandboxes. Nothing of Coder's AGPL code is copied.

| Operation | SDK | by | by --remote | HTTP | client | delegation |
|---|---|---|---|---|---|---|
| State the branch's own status beside the protocol's; `blocked` and `failure` also escalate to the parent ([delegation](delegation.md#self-reported-status)) | `Delegate::report_status` → `Reported` | `report-status STATE SUMMARY [--link URL] [--ttl DURATION]` | no: refused as unsupported, there is no server route; a harness run by a server reaches the broker directly | none | yes (`branchyard.report_status`) | `report_status` |

| Surface | Before | Now |
|---|---|---|
| `TriggerSpec::deliver.lifecycle` (`idle_minutes`, `dormant_days`, `delete_days`); `by trigger add --to NAME --idle-after D --dormant-after D --delete-after D` | a delivered-to branch lived until removed by hand | idle releases the branch's kept sandbox, dormant makes the next run start the harness session over in place with a handoff, delete removes the branch and the next run creates it again; thresholds count from the end of the last turn and the server's dispatcher looks every 30 seconds; `by trigger show` and `test` print a `rests:` line; refused by field when a threshold is 0, out of order or given without `--to`; in `schema/contract.json` ([triggers](triggers.md#lifecycle)) |
| `Activity::Lifecycle` (`state`: `idle`, `dormant`, `reincarnated`, `deleted`; `reason`, `idle_since_ms`), the run state `lifecycle` | none | each lifecycle step on the branch's log (`by log`, `--json`, every event stream, a tone in `by watch`); a deletion is a run of the trigger with state `lifecycle`; `Yard::resting`, `Yard::park`, `Yard::retire`, `Branch::reincarnate_in_place` in the SDK |
| `Activity::StatusReport` (`state`: `working`, `idle`, `blocked`, `complete`, `failure`; `summary` of at most 280 characters; `link`; `ttl_seconds`), `Inspection::reported` (`StatusReport` with `at_ms`, `expires_at_ms`, `stale`, `stale_because`), `branchyard::reported` | statuses came from protocols alone | the harness's own claim beside them, never replacing them: `by log` (`status working: …`), `by log --json`, `by show` (a `reported` line and object), `by inspect`, `by watch` (the latest summary while working or blocked, until the next turn or it goes stale), the Herdr pane, both Python modules; a `blocked` or `failure` report from a child is an escalation in the parent's inbox, once per distinct report |
| `ModelCall::interception` (`request_bytes`, `response_bytes`, `prompt_digest`, `messages`, `tools_offered`, `tool_uses`, `stop_reason`) and `audit_file`; `[models] audit = "digests"\|"contents"` | tokens and cost per call only | per forwarded call: sizes, the BLAKE3 digest of the request as the harness sent it, the message count, the tools offered and the tools called in order, the stop reason, in every API the gateway speaks and for translated calls (`by log`: `tools: Read, Edit`, `stop: tool_use`; `by log --json` `interception`; `by show --json` `models.tool_uses`; `by models` shows the mode); `contents` appends request and response as JSON lines under `.branchyard/models/audit/<branch>/<turn>.jsonl` (0700, 0600), never to the event log; `audit` in `schema/branchyard.config.json` and `schema/server.config.json`, `Interception` in `schema/contract.json` ([model gateway](model-gateway.md#interception-records)) |
| `Provisioned::managed` (`path`, `deny`, `bypass_disabled`, `telemetry_off`) | a Claude Code branch's settings lived in its private home, which the harness can edit | written by sandboxed Claude Code turns from 11 October to 3 November 2026, which replaced an image administrator's `/etc/claude-code/managed-settings.json`; no turn writes it now, and the field is kept for those turns' records ([provisioning](provisioning.md#managed-settings), [composing](harness-integration.md#composing-with-a-harnesss-own-permissions)) |
| `max_kept_secs` on the provider options, `--max-kept-minutes N`, `max_kept_minutes` in `[microsandbox]`; `SandboxEvent::Expired` | a kept sandbox was bounded by `max_paused` alone | a kept sandbox unused for longer than its branch's limit is destroyed by the next turn ending on the provider, or by its own next turn instead of resuming it ([sandbox snapshots](sandbox-snapshots.md#keeping-a-branchs-sandbox); the rows above under sandbox snapshots carry the detail) |

## Added with the second round: devex, reliability and debt

Ten changes picked by impact over effort from the repository's own evidence (CI's failure history, the ratchet counts, the docs' not-done lists), built in parallel by one agent each and integrated one commit at a time ([roadmap](roadmap.md)).

| Operation | SDK | by | by --remote | HTTP | client | delegation |
|---|---|---|---|---|---|---|
| Is this machine and repository ready ([doctor](doctor.md)) | `branchyard::doctor` (the engine's part: a read-only schema reader, the Microsandbox check, kept-sandbox rows, the confinement probe, the price lookup) | `doctor [--json] [--path PATH] [--refresh]` (`--refresh` asks the harnesses again instead of reading `by harnesses`' cached inventory) | n/a: local checks; a configured server is asked `GET /v1/repos` once, then `GET /v1/problems` once when that succeeded (`server.problems`) | none | none | none |
| Run a branch's check through a server | `Delegate::check` (unchanged) | `check BRANCH` | yes: waits, exits 1 on a failing report | `POST …/branches/{b}/check`, an operation whose `result.check_report` is the `CheckReport`; `run` scope; no branch lock | `Repo::check`; Python `Repo.check` | `check` (unchanged) |
| State a branch's status through a server | `Delegate::report_status` (unchanged) | `report-status STATE SUMMARY [--link URL] [--ttl DURATION]` | yes, `--as BRANCH` | `POST …/branches/{b}/report-status`; `run` scope; a bad field is `400 invalid_request` with `detail.field` | `Repo::report_status`; Python `Repo.report_status` | `report_status` (unchanged) |
| Ask a child for an answer of a given shape, and read it back as JSON ([result contract](delegation.md#result-contract)) | `Spawn::result`, `Delegate::report_result`, `Inspection::{result_contract, result}` | `spawn --result-schema JSON \| --result-schema-file PATH [--result-required]`; `report --result JSON \| --result-file PATH`; `inspect`, `wait --json` and `log` carry it | yes | `SpawnRequest.result`, `ReportRequest {text, result?}` | `Repo::spawn(..).result`, `Repo::report_result`; Python `spawn(result=…)`, `report(result=…)` | `spawn.result`, `report.result`, `inspect`, `wait`, `apply_graph`'s spawn edit |

| Surface | Before | Now |
|---|---|---|
| `python3 tools/check.py [--fast] [--fix] [--only NAME] [--keep-going]`, `python3 tools/install_hooks.py [--uninstall]`, `.githooks/pre-push` | the gates ran only in CI; the `controls` job went red 5 times in 60 runs for stale facts or schemas a contributor could have caught locally | one command runs CI's gates in CI's order (`--fast` without cargo in about 42 s; `--fix` regenerates facts, the four schemas, fmt and ruff format first), CI's `controls` job runs the same command so the two cannot drift, and a pre-push hook runs `--fast` |
| `.github/workflows/qualify.yml`: the per-profile outcome, the `summary` job, `QUALIFY_ALLOW_SKIPS` | a profile without its credential secret was a notice in a green run, so nothing was qualified and nothing failed | the run writes one table of profile, qualified, harness version and score, and fails when a profile was skipped for a missing secret or failed; `QUALIFY_ALLOW_SKIPS=true` accepts skips only |
| PostgreSQL feed appends (`append`, `finish` with an event, `settle_if`, `commit_graph`) and every store write's retry | concurrent appends to one repository failed the feed-head upsert with serialization errors and retried without jitter for up to 30 s while holding the connection mutex (the `postgres` job's flakiness) | appends to a repository take its feed lock (a session advisory lock around the transaction), so positions stay dense and in commit order and the counter never conflicts; writes retry with full-jitter pauses, at most 50 attempts in 10 s, the connection released between attempts, and an error naming the step when the budget runs out |
| `NewScratch::created_ms`, the scratch-area create response | each backend stamped `created_ms` itself and the response read the clock again, so a create and a later read could differ by a second | stamped once in `storage::create_scratch`; the response is built from the same value; the conformance suite asserts the row reads back equal |
| Cost limits ([delegation](delegation.md#what-a-cost-limit-guarantees)): `Inspection::tree_remaining_usd`, `Inspection::tree_capped_by`; `by show` `subtree cost`/`budget`/`tree budget` lines and `subtree_cost_usd`, `max_usd`, `remaining_usd`, `tree_remaining_usd`, `tree_capped_by` in `by show --json` | a cap was compared after the fact; a child capped at a cent spent five | a cost limit stops a branch at the usage report (or gateway call) that takes it to the limit and bounds its whole subtree: spawns and delegated sends are refused and running turns end `budget_exceeded`, recorded on the child and on the branch holding the cap; the `tree_*` fields are omitted when no ancestor has a limit, so JSON stays compatible |
| `Activity::Result { value }`, `Record.result_contract`, the wake prompt's `result:` line | a parent read a child's answer as prose (`last_message`) | `spawn` takes a `result` contract (a JSON Schema subset of eleven keywords plus `required`), `report` takes a `result` checked against it (a mismatch names the path and the rule; nothing is recorded), and `Inspection.result_contract` / `Inspection.result`, `wait`'s settled inspections, `by log` and the wake prompt carry it as JSON; a required result left out warns the parent's log; tested against the fake ACP agent only |
| `OperationKind` | adds `map` | adds `map` and `check`; `OperationResult.check_report` |
| `clippy::let_underscore_must_use` allows (`tools/lint_ratchet.json`) | about 150 `// ratchet:` allows, 76 files with this lint | zero of this lint in every crate: each discarded fallible value is propagated, handled, or `best_effort` with a name; tests assert; the baseline holds 118 allows of other lints |
| Test suites `bridge`, `services`, `cli` (`gateway_cmd.rs` supervise cadence) | fixed sleeps: an orphan's own `sleep 1`, a 300 ms settle, a one-second gateway health tick, a fixed one-second probe | ended or polled deliberately: the bridge suite 1.4 s from 3.5 s serially, the services suite about 2 s from 2.5 s; a starting gateway's record turns healthy within about 100 ms |
| Delegation from a sandboxed harness ([delegation](delegation.md#sandboxed-harnesses)): `Yard::use_sandbox_host`, `ProviderKind::reaches_host`, the per-turn MCP endpoint | a turn with `--provider microsandbox` and `--delegate` failed: the tools reached the engine over a host socket with the host's `by` | a Microsandbox turn gets the delegation tools as MCP Streamable HTTP from the engine's host on a port and bearer token for that turn only (the connector gateway's token form and the yard's key ring; each session a process of the stdio server, so the broker enforces identity from the token), reached at `[connectors] effects_sandbox_host` and bound at `effects_listen`; Substrate and recipe machines record a warning and run without tools; local turns keep the stdio path; tested against the fake provider on loopback only |

## Added with Antigravity's permission rules

See [provisioning](provisioning.md#antigravity-permission-rules) and [children on other harnesses](delegation.md#children-on-other-harnesses).

| Surface | Before | Now |
|---|---|---|
| `~/.gemini/antigravity-cli/settings.json` of an Antigravity branch's private home | `modelProvider` only: every command and MCP tool soft-denied headless, Branchyard's delegation tools included | `permissions.allow` and `permissions.deny` from the turn's policy: `command(*)` when it allows the shell (`full`, `--yes`), `by` alone as `command(regex:… .*)` rules under `--allow-delegation`, `mcp(<server>/*)` for servers it allows, `write_file(*)` denied when it denies edits, and the policy's own rules in the CLI's form; never wider than the policy, never `--dangerously-skip-permissions` |
| `Activity::Provisioned::permissions` (`path`, `allow`, `deny`) | none | the rules written, in `by log --json` and `schema/contract.json`; `by log`: `permission rules: … (allow: …; deny: …)` |
| Antigravity's `mcp_config.json` | stdio servers; an HTTP server, and so a sandboxed turn's delegation endpoint, refused | an HTTP server as `serverUrl` and `headers` (0600); SSE refused |
| `by spawn --harness antigravity` (and the MCP `spawn` tool, a graph proposal) from a parent without a private home | the child was created and failed its first turn `could not provision` | refused at spawn (`unsupported`), naming `--isolated`; nothing is created |
| `branchyard_provision::Context::permissions`, `Plan::permissions`, `Installed::permissions`, `JsonEdit::Pull`, the `permissions` module | none | the policy as data for a harness that enforces its own rules, and the rules a plan writes, recorded so a later turn removes them |

## Added with the fourth real-harness round

Codex's approval policy, Antigravity's soft-denials and `command(*)`, a stall default for routed branches, DeepSeek Harness on the model gateway, Z.ai's GLM models, and two more qualification legs. See [qualification](qualification/README.md), [fleet](fleet.md#the-fleet-table), [provisioning](provisioning.md) and [the model gateway](model-gateway.md#zai-glm).

| Surface | Before | Now |
|---|---|---|
| `codex-app-server`'s `thread/start`, `thread/resume` and `thread/fork` | `approvalPolicy: "on-request"`: codex-cli 0.157.1 ran workspace writes and most commands without asking, so a denying policy never got to deny them | `approvalPolicy: "untrusted"`: every command outside Codex's own trusted set and every file change reaches Branchyard as an approval request |
| An Antigravity turn whose tool the CLI soft-denied | the turn ended `completed` with nothing said | the same, plus a warning per action from the result's `denied_actions`: `the CLI soft-denied a command (RunCommand): no permissions.allow rule in its settings lets it run; the turn went on without it` |
| Antigravity's `permissions.allow` under a policy that allows the shell (`full`, `--yes`) | `command(regex:git .*)`, `command(regex:by .*)` and `by`'s path | `command(*)`; the `by` rules alone remain for `--allow-delegation` under a denying default |
| `branchyard-qualify` on a profile without tool approvals or cancellation | `permission_denied`, `interrupt_during_permission` and `interrupt_during_tool` failed after a 240-second timeout each | recorded `declared`, without a turn: no tool approvals (the harness's own rules decide), or no cancellation (the driver rejects the interrupt; a signal ends the process) |
| `[fleet.<kind>]` `stall_minutes`, `stall_action` | none; a routed branch had no stall window unless `--stall-after` gave one | the entry's stall window and action; a routed branch that sets neither gets 15 minutes and `interrupt` (`branchyard::DEFAULT_STALL`); `stall_minutes = 0` turns it off |
| Failover after a stall | never: a stall ends `interrupted`, which never failed over | a routed branch interrupted after a stall (the warning `interrupted after a stall`) fails over like a harness that exited (`fleet::stall_fault`); a cancel still does not |
| DeepSeek Harness provisioning (`deepseek-harness-acp`) | the generic path: keys only; the model passed to the ACP driver, which has no parameter for it | its own provisioner: keys as before; `--model` written into `~/.dsh/cordis.patch.yml` for the `agent-default-model` and `acp` plugins, and on the model gateway a `branchyard` provider of its `llm-pi-ai` plugin at the gateway's `/openai/v1` (or `/anthropic`) keyed by the turn's token |
| `branchyard_provision::Context::model_gateway`, `models::ModelGateway` | none | the turn's gateway (URL, APIs served), for a provisioner whose harness takes its endpoint from a file |
| `[models.backends.NAME] compat` | `gemini` or `none` | also `versioned`: the URL names the API's version, a path's leading `/v1` is dropped and nothing else changes; the default for an `openai` backend at `api.z.ai` |
| `[models.backends.NAME] control_plane` (`"models"` on a server) | none | `"aiplex"`: the backend is an AIPlex access point; any other value is refused naming the backend and `"aiplex"`. It must name its `url`, which is where its token is sent: it has no default address, and one without a `url`, or with a `url` that is blank or names no host, is refused when read (its calls would take the token to the provider's public API). Its key goes as `Authorization: Bearer` on both APIs (also in `by models list`), and a key variable is taken out of the harness's environment, with every other variable of the process whose value holds the key (`aiplex dev env` exports it as the SDKs' key variables too): hidden from the harness and every child, not refused, unless it is a variable children need; a secret or a `shell_setup` export that holds it is not given to the harness, a plain backend whose key holds it is not sent the call (and one naming the same secret or source is refused when read), and `by models list` skips such a source; a plain `http://` `url` off loopback is accepted and noted (a server's warning, `models.url` in `by doctor`); of the harness's headers only the content, `Accept`, `User-Agent`, API version, beta and idempotency headers are sent, and the gateway sends its own `X-Client-Request-Id`, `X-AIPlex-Tags`, `traceparent`; with one configured the gateway serves only the integration's routes of the request's API (`POST /v1/messages`, `POST /v1/messages/count_tokens`, `POST /v1/chat/completions`, `POST /v1/responses`, `GET /v1/models`), for both kinds of backend, any other path or method refused `403` (`denied`) before anything is sent, so neither the access point's other wires and tools nor a plain provider's other endpoints are reached; with one configured, a `POST` to a JSON route whose body the gateway did not read as its backend will (not UTF-8, nested past the parser's limit, a lone surrogate, encoded, not an object, a `model` that is not a string, named twice or in another letter case) is refused `400` before routing, and a `GET` with a body is refused `400` whichever backend would get it; the pass-through path is closed, `404` `no backend NAME` for every name; a model the gateway read whose route names AIPlex goes to an AIPlex backend or nowhere, whatever API prefix or pass-through path asked for it (`404`); nothing handed to a harness or a child the engine starts holds the token, whoever set the value (`[workspace.env]`, a secret, `--pass-env`, a `shell_setup` export), by a comparison where the environment is assembled (`branchyard_support::child::{guard, guarded}`); of the answer the harness gets only the headers an SDK reads, never a redirect, and never a non-success body holding the key; an answer with `X-Aiplex-Error-Code` is final; a route naming one names only such backends, and matches a model's name in any letter case and with white space around it (sent as written); a plain backend is sent only what the route the planner chose names it for, and the model list (`GET /v1/models`, which goes to the API's plain backends when it has any); a model no route names, or a request that names none (a `model` that is only white space names none), goes to the API's AIPlex backends, else `404` with the remedy on the event (a route for the model; for a request that names none, a model a route names or an AIPlex backend for the API); one no route names is accepted beside a plain backend of its API and takes those requests; an AIPlex route behind a plain route that covers its pattern for an API both take, a generic backend and a plain backend no route names are noted (a server's warnings, `models.routes` in `by doctor`, `note` lines and `notes` in `by config validate`, and a warning on each local turn's branch); `control_plane` in `schema/branchyard.config.json` and `schema/server.config.json` ([model gateway](model-gateway.md#aiplex-as-the-backend)) |
| `ModelCall::control_plane` (`ControlPlaneCall`: `plane`, `call_id`, `request_id`, `error_code`); decision `refused`; `by models` `control_plane` | none | a call sent to an AIPlex backend carries its own id (its usage record's and the `X-Client-Request-Id` sent), AIPlex's `X-Aiplex-Request-Id` and, on AIPlex's own refusal, its `X-Aiplex-Error-Code`, in `schema/contract.json`; `by log`: `refused via aiplex-anthropic (429, refused by aiplex (QUOTA_BUDGET_EXHAUSTED), …, aiplex request req-17, call AAECAwQFBgcICQoLDA0ODw)` (the call's id last, which AIPlex holds as `client_request_id`); `by log --json` has the fields; `by models` shows `control plane aiplex` and `--json` `control_plane` |
| `branchyard_support::child::{command, scrub, hide, hidden}` | none; every child inherited the process's whole environment | one constructor of child processes, used throughout the engine, `branchyard-workspace` and `branchyard-recipe` (and the runtime's placement environment and `shell_setup` leave the same variables out): a variable `hide` names (an AIPlex backend's key variable, registered when the gateway is built) reaches no child made by `command` or passed through `scrub` ([model gateway](model-gateway.md#the-credential)) |
| `[models.backends.NAME] auth = "turn-token"`, `audience` (`"models"` on a server); `models::{BackendAuth, AIPLEX_PURPOSE, federable_issuer, canonical_issuer, federable_tenant}` | an AIPlex backend took only a stored `key` | on a server, an AIPlex backend is called with a token the server signs per turn and audience (`by_purpose: "aiplex"`, `sub: branchyard:<tenant>`, an hour at most), verified by AIPlex against `GET /.well-known/jwks.json`, which a server now serves without `connectors` when such a backend exists; refused when read for a plain backend, without `audience`, with `key`, a local yard, an issuer AIPlex cannot reach (an unspecified address such as `0.0.0.0` included), an issuer in another spelling than the one Branchyard takes (`canonical_issuer`: a lower-case host, no trailing dot, no default port; the refusal says what to write) or a `listen` port of 0 without `public_url`, each naming the setting that gives the issuer; without `connectors` the issuer is `public_url` for such a configuration only; `by doctor` reports it as signed and compares its audience with its `url` in a `models.audience` row, `by models` names the audience, `by models list` skips it ([model gateway](model-gateway.md#a-token-branchyard-signs)) |
| `models::shared_variable` | none | whether a variable is one children need or Branchyard reads (`PATH`, `HOME`, `LC_*`, `*_PROXY`, `GIT_*`, `BRANCHYARD_*`, …), which an AIPlex backend's token may not be read from: such a configuration is refused naming the backend and the variable ([model gateway](model-gateway.md#the-credential)) |
| `models::Gateway::quiet_after` | none; a backend could go quiet for ten minutes | SDK: how long a backend's answer may go quiet before the call fails `502` (default ten minutes); a call that went quiet after it was sent is not sent to another backend ([model gateway](model-gateway.md#what-a-refusal-looks-like)) |
| `by models list` | Gemini, OpenAI, Anthropic and the configured backends | also Z.ai (`ZAI_API_KEY`, `GET https://api.z.ai/api/coding/paas/v4/models`); a `versioned` backend lists at `/models` |
| `by init project` with `ZAI_API_KEY` set | no backend proposed | a `zai` backend (`openai`, the GLM Coding Plan endpoint, `compat = "versioned"`) and a `glm-*` route |
| Oh My Pi's catalog `auth_env`, `by harnesses`, `by setup` probe variables | `GEMINI_API_KEY`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `OPENROUTER_API_KEY` | also `ZAI_API_KEY`, its `zai` provider's key (`--model zai/glm-5.3`) |
| The gateway's connections to its backends | direct, trusting the Mozilla roots only; `HTTPS_PROXY` and `SSL_CERT_FILE` were read by `by models list` alone | through the operator's proxy and root certificates when the environment names them, as `by models list` does (`upstream::Transport::from_env`, read once when the yard's gateway is built) |
| The gateway's Anthropic-to-OpenAI translation of a message with role `system` among the messages | refused (`a message with role "system" cannot be translated`), which failed Claude Code 2.1.301's first request to an OpenAI backend | a `system` message in its place (text or text blocks); Claude Code on `glm-5.3` through a `zai` backend completed a turn, its `count_tokens` calls answered `502 … not translated` and ignored by it |
| A judge harness whose scratch branch failed | `the judge's branch <name> ended failed`, the reason gone with the branch | `the judge's branch <name> failed: <reason>` |
| The judge harness's scratch branch (`by fan --judge`, `by judge`) | default task options: local mode, no secrets, no provider, whatever the fan ran with (its provisioning failed on every real run) | the task's options (`by judge`: the configuration's defaults), the policy replaced by deny-all, no observer |
| Codex's `config.toml` on the model gateway | nothing: Codex ignored `OPENAI_BASE_URL` and `OPENAI_API_KEY` and called `api.openai.com` with no key | `model_provider = "branchyard"` and `[model_providers.branchyard]` (`base_url` at the gateway's `/openai/v1`, `env_key = "OPENAI_API_KEY"`, `wire_api = "responses"`, the only one codex-cli 0.157.1 accepts) |
| `.github/workflows/qualify.yml` | three legs: the two Claude Code profiles and Codex | five: also `gemini-cli-acp` (`@google/gemini-cli@0.63.0`) and `oh-my-pi-acp` (`bun@1.4.3 @oh-my-pi/pi-coding-agent@18.10.3`), both on `GEMINI_API_KEY`, with `GEMINI_CLI_TRUST_WORKSPACE=true` kept for the runner |

## Added with the SDK-first round

See [up](up.md) and [configuration](setup.md#configuration).

| Operation | SDK | by | by --remote | HTTP | client | delegation |
|---|---|---|---|---|---|---|
| Open a repository with what its configuration files describe | `Yard::open_configured(root)`; `Yard::configuration()`, `Yard::configure(&config)`, `Yard::configured()`; `branchyard::config` (the files) and `branchyard::configure` (what they give a yard) | every command outside a harness | n/a | n/a: a server's own JSON configuration, its model gateway built with the same code | n/a | no: a harness's `by` reads no configuration |
| Bring the configured backends up | `Yard::up_plan`, `Yard::up_apply`, `Yard::up` over `branchyard::up::Machine` (`LocalMachine` is this machine) | `up [--plan] [--yes] [--json]` | refused: a server brings up its own machine | none | Python `Local(root).up()`, `doctor()`, `harnesses()`, `run()` | refused inside a harness |
| A server of the process's own | n/a | `serve` | n/a | n/a | Python `Client.local(root)`: `by serve` on a free loopback port with a fresh token, stopped on `close()` | n/a |

## Added with the credential proxy in the sandbox

Hermetic: mock servers and a fake sandbox provider; not run on a cluster, a VM or a Microsandbox guest.

| Surface | Before | Now |
|---|---|---|
| `by credential-proxy [--config FILE [--wait]] [--listen ADDR] --server URL --upstream URL --manifest DIGEST --branch REPO/BRANCH --turn N [--identity workload\|secret] [--audience AUD]` (hidden plumbing) | none: the proxy that attaches the gateway token ran on the host that ran the turn | runs in a sandbox beside the harness: listens on loopback, prints `listening ADDR` once it holds its first token, fetches the turn's five-minute token from the server and renews it at half its life, and forwards calls to `--upstream` with it; `--identity secret` reads the per-turn secret from `BRANCHYARD_CREDENTIAL_SECRET`, `--identity workload` a Google ID token for `--audience` from the metadata server; `--config` reads the same settings from a file (no secret in it) and `--wait` waits for it and keeps retrying the first token ([connectors](connectors.md#the-credential-proxy-in-the-sandbox)) |
| `POST /v1/turns/token` | none | a running turn's sandbox fetches its gateway token as its workload identity or with the turn's secret; the claims are the turn's recorded grant's ([server](server.md#turn-tokens-for-sandboxes)) |
| `connectors.sandbox_server`, `sandbox_identities`, `sandbox_audience`, `sandbox_jwks_url`, `sandbox_by`, `sandbox_proxy_image` (server configuration) | none | switch on, and configure, the credential proxy in a sandbox; the published schema has them |
| `branchyard::connectors::{CredentialProxy, CredentialSite, Proof, TokenRequest, TokenResponse, TurnCredential, sandbox_proxy::{ProxyConfig, IdentityKind, CredentialProxy::start}}`, `Yard::issue_turn_token`, `Gateway::credential_proxy` | none | the SDK side of the above |
| `branchyard_agent_sandbox::{Config::credential_proxy, CredentialSidecar}` | one container per pod | a `credential-proxy` container beside `runtime` ([the pod](agent-sandbox-gke.md#credential-proxy-sidecar)) |
| `Record::credential` (stored; not on the wire) | none | the hash, turn and manifest of a guest proxy's per-turn secret while its turn runs |

## Added with the Claude Code plugin's hooks, status line and marketplace

See [harness integration](harness-integration.md#claude-code) and [distribution](distribution.md#install-for-claude-code). Both commands are the CLI's alone: they serve a Claude Code session on this machine, read its local store, and have no SDK operation, route, client call or delegation tool beyond `branchyard::glance`.

| Surface | Before | Now |
|---|---|---|
| `by hook session-start\|user-prompt-submit` | none: a Claude Code session a person started learned a branch finished by polling `by ls` or blocking in `by wait` | reads the hook's JSON on stdin and prints `hookSpecificOutput.additionalContext`: with `BRANCHYARD_BRANCH`, that branch's unread messages; otherwise branches that finished, failed, are blocked or ask since the session's last call (`.branchyard/hooks/<session_id>.json`); at most twelve lines, each naming the command that deals with it ([harness hooks](harness-hooks.md)); reads the state, writes the cursor and a note that the harness called it (`hooks-heard/` beside the user configuration: event, harness event name, a digest of the session id, the repository and the time; not with `BRANCHYARD_HOOK_CHECK=1`), two seconds at most, always exit 0; reads the server `[remote]`/`BRANCHYARD_REMOTE` names (600 ms a request), else `state.db`, else the PostgreSQL store `[serve] config` names (`postgres` feature) ([harness integration](harness-integration.md)) |
| `by hook --harness ID <event>` | none: only Claude Code's hook JSON and reply | the same, in another harness's dialect: where its stdin keeps the session id and directory, and its reply's shape (`hookSpecificOutput` for Codex, Gemini CLI's `BeforeAgent`, Qwen Code, Droid and DeepSeek Harness; `additionalContext` for GitHub Copilot; `additional_context` for Cursor; `injectSteps` for Antigravity; plain text for Kiro; `{"context"}` for Hermes and `generic`); nothing at an event the harness drops; an unknown `ID` prints nothing, one stderr line, exit 0 ([harness hooks](harness-hooks.md)) |
| `by statusline [--harness ID]` | none | one line for Claude Code's `statusLine` command, `by: feat-x · 2 running · 1 asking · 3 ready`; nothing outside a repository Branchyard uses; read from the same place as `by hook`; `--harness` reads the directory from that harness's status-line field, else the process's |
| `branchyard::glance` (`read`, `read_postgres` with the `postgres` feature, `find_root`, `state_dir`, `unanswered`, `Glance` with `Glance::from_parts`, `Counts`, `READ_WAIT`, `CONNECT_WAIT`, `QUESTIONS_MAX`) | none; `Yard::open` creates, upgrades and recovers | a read-only look at `.branchyard/state.db`, or at a server's PostgreSQL store in a read-only transaction: branches, unanswered questions from running branches, a branch's unread messages; `from_parts` and `unanswered` build the same `Glance` from a server's answers |
| `plugins/branchyard/hooks/hooks.json` | none | `SessionStart` and `UserPromptSubmit` running `by hook` when `by` is on `PATH`; not in the plugin projected into Branchyard's own Claude Code turns |
| `plugins/branchyard/commands/status.md`, `wait.md` | `/branchyard:setup` only | also `/branchyard:status` (branches and what needs attention) and `/branchyard:wait` (`by wait`, then a summary) |
| `.claude-plugin/marketplace.json` | none: `claude --plugin-dir plugins/branchyard` | the repository is a marketplace: `/plugin marketplace add vamsiramakrishnan/branchyard`, `/plugin install branchyard@branchyard`; `tools/package.py` refuses a marketplace entry not at the workspace version |

## Changed with long-polled operations

See [server](server.md#operations).

| Gap | Before | Now |
|---|---|---|
| `GET /v1/operations/{id}` | answered at once, so every waiter polled it: the Rust client and `by --remote` every 200 to 250 ms, Python every 0.5 s | `?wait=SECONDS` long-polls: the answer comes as the operation finishes, or with it unfinished once that long passes (capped at 30s); a `wait` that is not a number of seconds is `400 invalid_request` with `detail.field` `wait` |
| `Client::wait` | `wait(id, poll)`: slept `poll` between reads, with no timeout | `wait(id)` and `wait_timeout(id, timeout)` over the long poll, asking again past the cap |
| Python `Client.wait`, `Reply.wait` | slept `poll` (0.5 s) between reads | no `poll`; long polls, asked again until `timeout` |
| `by --remote` following an operation | read it every 250 ms, sleeping between reads when the event stream was lost | long polls of 5 s on a thread of their own; the stream and the operation are heard on one channel |
| `Delegate::wait` through the broker (`Delegate::connect`) | inspected the branch every 100 ms | the engine's blocking `wait`, as `Delegate::wait_for` |

## Added with feedback as data

See [knowledge](knowledge.md) and [pull requests](pull-requests.md#the-events).

| Surface | Before | Now |
|---|---|---|
| `Activity::Feedback` (`Feedback`, `FeedbackItem`, `FeedbackKind`, `FeedbackSource`); `Branch::record_feedback`, `prompt_digest` | none | `by review` and `by pr --watch` record their feedback as data beside the prompt, naming it by digest; in `schema/contract.json` |
| `feedback` on send requests | none | the server records it just before the turn; refused with `retry` |
| The knowledge extractor | parsed feedback out of the prompt's prose | reads the `feedback` record; the prose only for older logs |

## Substrate setup and readiness

`by substrate setup --image IMAGE --storage URI --plan` previews the saved
Substrate template setup; `--yes` applies it. `by substrate check --smoke
--harness agy` verifies bridge execution, file transfer and cleanup without a
model call. These are operator commands, run outside a harness session.
`by up` and `by doctor` check the saved connection and remote credential sources,
and report seven readiness checks, each `verified`, `unverified`, `unknown`,
`failed` or `not_applicable` (`checks` in `by up --json`, `readiness` in `by doctor
--json`). `by up --plan --smoke` also lists the Substrate workers: one read-only
`ListWorkers` call that creates no actor and calls no model.
`by setup --guided` selects a repository and compute backend, then checks readiness.
`by setup --up --json` includes readiness in one setup report; `--directory PATH`
selects the repository. Cloud creation is reviewed before resources change.
`by compute gce --project PROJECT --zone ZONE --name NAME --tunnel-through-iap`
prints an offline JSON plan using the packaged helper; `--apply` provisions it.
`--gvisor` installs the pinned gVisor Docker runtime while retaining the worker's
selected provider. Container execution requires permission to use the local Docker socket.
This operator-only command uses `--directory PATH` for a clean source repository.
IAP allows TCP 22 from `35.235.240.0/20` only to the dedicated VM tag.
`--internal-ip` can be combined with IAP to omit an external address.
`--service-account EMAIL` gives the VM that account with the `cloud-platform`
scope, so its IAM roles decide API access; `--scopes LIST` (comma-separated
names or URLs) replaces the default, and `--scopes none` gives no scopes.
`--tools-store gs://BUCKET/PREFIX` pulls the shared tool store onto the worker at
setup and points its server at it ([tools model](tools-model.md#4-one-turn-remotely-lifecycle-and-delivery));
setup also installs Anvil's CLI and SDKs once when `anvil` has an `install` command.
`by run` accepts `--substrate-api-token-file PATH` for Control authentication and verified
forwarded TLS accepts `--substrate-server-name NAME`. Actor egress is explicit:
`--substrate-egress deny`, `--substrate-egress unrestricted`, or repeatable
`--substrate-allow-host HOST`. Saved `[substrate]` configuration avoids repeating
connection flags. See the Substrate setup documentation for image and pool prerequisites.
For GKE, an operator can use `tools/substrate_gke.py --atenet-dataplane=agentgateway`
with the required target options. This pins a compatible gateway before installation
from a private source export; the default Envoy path is unchanged.

## Cooperative native harness teams

| Surface | Before | Now |
|---|---|---|
| `by run`, `fan`, `spawn` result flags; graph spawns | Result contracts were available only on delegated children | `--result-schema JSON` or `--result-schema-file PATH`, `--result-required`, and `--result-deliverable` also cover root runs and fans. `ResultContract.purpose` defaults to `report`; `deliverable` requires a current-turn accepted output and captures native final JSON after successful completion. No Git change is needed for a deliverable. `TaskOptions.result`, `TaskBuilder::result`, HTTP `TaskRequest.result`, SDK `task(result=…)` and MCP `spawn.result.purpose` carry the contract |
| `by fan --no-files` | Only a single no-files run could own a private task yard | Parallel knowledge candidates use one private yard; `by task show ID --json` exposes result evidence. `by task open ID --attempt NAME --print` returns its worktree for later compare, judge and handoff commands |
| `by compare`, `by judge`, `by fan --judge` | A candidate required a Git change | A deliverable with valid current output is eligible without a diff. Declared checks must pass. Git `--pick` refuses deliverables; the selected JSON result and provenance are returned instead. `by judge --require-judge` fails closed if the configured judge cannot return a valid judgment; optional fallback remains the default |
| Rig seats | Scope and result contract were selected by each spawn | Child seats can fix `owns` and `result`; spawns may narrow ownership and must preserve the result contract. The root can have `result`, while root `owns` is refused |
| Frozen handoff | Sharing artifacts and sending context were separate writes | `by handoff SOURCE --to TARGET [--artifact ID] [--note TEXT] [--expected-version JSON] [--json]`, MCP `handoff`, Rust `Yard::handoff`/`Delegate::handoff`, HTTP `POST /v1/repos/{repo}/branches/{source}/handoff`, and Python `handoff` atomically freeze the current settled result, bind its incarnation/turn/event, grant selected artifacts and enqueue one durable message. Retries deduplicate. Delivery waits for the recipient's next turn and never steers or starts one |
| Result and message views | Only explicit delegated reports exposed result data | Attempts and private task views carry result contracts, accepted JSON, event provenance and validation errors. `Message.handoff` carries frozen evidence and `next_turn` marks deferred delivery; absent fields preserve legacy message behavior. SQLite and PostgreSQL migrate to schema 3 |
| File deliverables | A JSON result did not collect its declared files | `--result-artifacts PATH` names a bounded manifest for a required deliverable result. `--result-artifacts-max-files N` and `--result-artifacts-max-bytes N` set bounds. Rust, HTTP, MCP and Python carry `result.capture = {manifest, max_files?, max_bytes?}`. After successful transfer, fenced collection publishes producer-owned artifacts before result acceptance; retries reuse the receipt. See [artifact capture](artifact-capture.md) |
| Operator session edits | A model-only continuation replaced the stored provisioning request | Operator `by send --model MODEL` and `--effort LEVEL` use `SendRequest.session_patch` / `TaskOptions.session_patch`, preserving stored secret sources, auth, MCP servers and instructions. Python operator sends accept `session_patch`. A patch is send-only and mutually exclusive with full provisioning replacement; delegated sends refuse it. Explicit provisioning replacements retain their existing semantics. See [provisioning](provisioning.md#each-turn) |

[Cooperative teams](cooperative-teams.md) describes coding and knowledge examples,
native harness autonomy, check and judge boundaries, and the current remote-check limit.

## Added with repository skills

A repository's `.agents/skills/` are text its writers committed, so they take the trust decision workspace scripts take: a person trusts a set by its digest through `by`, a server's operator allows them with `allow_repository_skills`. See [knowledge and skills](knowledge-skills.md).

| Operation | SDK | by | by --remote | HTTP | client | delegation |
|---|---|---|---|---|---|---|
| List the skills a new branch here runs with: the built-in ones and the repository's at HEAD, each with its label, digest and description, the set digest and its trust state (trusted, not trusted, changed since you trusted it, refused with the reason, or none) | `branchyard::skills::built_in`, `branchyard::skills::read` | `skills ls [--json]` (`built_in`, `repository.state`, `repository.skills`, `uncommitted`); notes on standard error when `.agents/skills` has uncommitted changes, which do not count | no: it reads your own trust decisions; refused | no | no | inside a harness, the same command shows its own branch's set |
| List the set fixed for a branch, staged or withheld and why | `Yard::branch_skills` (`BranchSkills`) | `skills ls BRANCH [--json]` (`repository.state` is `staged`, `withheld` with its `reason`, or `none`) | no; refused | no | no | `by skills ls` with `$BRANCHYARD_BRANCH` |
| Trust the repository's skills at HEAD, or forget that decision | `TaskOptions::repository_skills` (`SkillGate::Trusted` with the set digest) | `skills trust [--json]`, `skills untrust [--json]`; kept in the trust file's `skills` map (`trusted-workspaces.json`, `BRANCHYARD_TRUST_FILE`); `by run`, `fan`, `map` and `rig run` pass the decision to the branches they create | no: a server stages them only when its operator allows them (`allow_repository_skills`); refused | no | no | no: a harness can never trust; refused with `denied` |

| Surface | Before | Now |
|---|---|---|
| `Activity::Provisioned::skills` (`SkillSet`, `WithheldSkills`, `SkillEntry`, `Layer`) | `provisioned` recorded only when something was provisioned | recorded on every turn that reaches provisioning, with `skills`: each staged skill's `layer`, `name` and `digest`, the set's digest `set`, and `withheld` (the repository's skills found and not staged, with the `reason`); `skills` in `by log --json` and `schema/contract.json`; `by log`: `skills 3f2a9c1d0e4b (<n> built-in, repository:style-guide)`, `repository skills withheld: …` |
| `TaskOptions::repository_skills` (`SkillGate::Withheld`, `Trusted`, `Allowed`) | none | read when `run`, a fan or `run_attempts` creates a branch: its repository's `.agents/skills/` at the base commit are staged when allowed, else withheld with the reason; fixed with the branch (`BranchSkills`) and inherited by forks, reincarnations and delegated children; withheld by default |
| `allow_repository_skills` in the server's JSON config | none | `true` or served repository names (`schema/server.config.json`); the server stages those repositories' skills for the branches it creates, and withholds every other's; never from a request or the repository's `branchyard.toml` |
| `by rm`, `Yard::remove` | the branch's skill cache stayed | also delete `.branchyard/capabilities/<blake3 of the branch name>/` |

## Added with observing triggers

A trigger can observe: record each run that would fire, with the task it would have started, and start nothing ([observe before firing](triggers.md#observe-before-firing)).

| Operation | SDK | by | by --remote | HTTP | client | delegation |
|---|---|---|---|---|---|---|
| Create a trigger that observes | no | `trigger add … --observe` | yes | `POST /v1/triggers` with `"mode": "observe"` | `create_trigger` (`TriggerSpec::mode`); Python `create_trigger({"mode": "observe", …})` | no |
| Let it fire, or only observe | no | `trigger mode NAME fire\|observe` | yes | `POST /v1/triggers/{t}/mode` (`TriggerModeRequest`) | `set_trigger_mode`; Python `set_trigger_mode` | no |
| Read runs in one state | no | `trigger runs NAME --state STATE` | yes | `GET /v1/triggers/{t}/runs?state=STATE` | `trigger_runs(name, state, limit)`; Python `trigger_runs(name, limit, state)` | no |

| Surface | Before | Now |
|---|---|---|
| `TriggerSpec`, `Trigger` | no mode | `mode` (`TriggerMode`: `fire`, the default, or `observe`), kept in the trigger's stored spec; no new column |
| `RunState`, `TriggerRun` | `fired`, the skips, `lifecycle`, `failed`, `missed` | also `observed`, with `TriggerRun::task`, the rendered task it would have created |
| `TriggerTest` | `would_fire` when it matches, passes its precheck and is enabled | also not while it observes, with the reason |
| `TriggerStore` | no way to change a spec | `set_mode`; `runs` takes a state; both on SQLite and PostgreSQL, in the conformance suite |
| `Client::trigger_runs` | `(name, limit)` | `(name, state, limit)` |
| The lifecycle of a branch a trigger delivers to | acts while the trigger is enabled | and fires: an observing trigger acts on no branch |
| Console triggers view | an Enabled toggle | also an `observing` tag and an "Observe only" toggle (`POST …/mode`) |

## Added with trigger bots and provenance

An event a bot caused no longer fires a new event trigger unless it allows bots or names the bot, and the task a trigger starts records which trigger, which run and who caused the event ([bots](triggers.md#bots), [what a task records](triggers.md#what-a-task-records-of-its-trigger)).

| Operation | SDK | by | by --remote | HTTP | client | delegation |
|---|---|---|---|---|---|---|
| Let bots' events fire, or not | no | `trigger add … --if bots=allow\|deny` | yes | `POST /v1/triggers` with `conditions.bots` | `create_trigger` (`Conditions::bots`, `Bots`) | no |
| See what a trigger does with bots | no | `trigger list` (`on github (bots deny)`), `trigger show` (`bots:`) | yes | `GET /v1/triggers`, `/{t}`: `conditions.bots`, the value it acts on | `triggers`, `trigger` | no |
| See which trigger started a task | `tasks::Task::trigger` (`TaskTrigger`, `TriggerActor`) | `task show` (`trigger` line), `task show --json` | n/a | `GET /v1/repos/{repo}/task-records/{key}` (`task.trigger`) | `Repo::task` | no |

| Surface | Before | Now |
|---|---|---|
| `TriggerEvent` | `author` only | also `bot`, from each source as [bots](triggers.md#bots) says; a Slack bot's `author` is its `bot_id` |
| `Conditions` | the field matchers | also `bots` (`Bots`: `allow`, `deny`); a new event trigger is stored with `deny` unless given; one stored without it reads `allow` (`Conditions::bots()`) |
| `Task` | `by`, `policy`, `origin` | also `trigger`, set when a trigger's run starts the task; `by` and `policy` unchanged |
| `TaskOptions` | no trigger | `trigger`, read when a branch starts a new task |
| `trigger runs` text | the state, key and what happened | also `by AUTHOR`, marked `(bot)` |

## Added with liveness and obligations

A running branch says whether its engine is still heard from ([durability](durability.md#liveness)), and one projection lists what branches still owe ([obligations](obligations.md)).

| Operation | SDK | by | by --remote | HTTP | client | delegation |
|---|---|---|---|---|---|---|
| Check that each branch's record agrees with its event log (status) | `Yard::drift` (`Drift`) | no | no | no | no | no |
| List what is owed: approvals, unknown and staged effects, lost turns and engines, blocked, ready and waiting children, parked parents, undo windows, each with the commands that deal with it | `Yard::obligations`, `obligations_at` (`Obligation`, `ObligationKind`) | `obligations [BRANCH] [--json]` | no: refused with `usage` | no | no | `by obligations <branch>` in a local harness's shell, as `by effects`; named in the delegate skill |

| Surface | Before | Now |
|---|---|---|
| `Resolved::layer` (`Layer::Unsettleable`, `unsettleable`) | none | the layer an ask carries when a policy allowed an irreversible operation that declares no lookup and it was asked about instead; in `by approvals`, the ledger's `decided`, `schema/contract.json` |
| `BranchInfo::liveness` (`Liveness`, `LivenessState`) | none | `{state: live\|unknown\|lost, heard_ms, known_until_ms, reason?}` for every running branch, with zero timing fields and a lost reason when no held lease exists, read from the lease on every `Yard::branches`/`branch`; in `by ls --json`, the server's `BranchInfo` and `schema/contract.json`; `by ls` and `by watch` print `running (no heartbeat for 14s)` or `running (engine lost: …)` |

## Added with the shared tool store

Skills and connector packages can be published once as a content-addressed store and linked by every turn, not copied into each turn's home ([tools model](tools-model.md#4-one-turn-remotely-lifecycle-and-delivery)). Setup and configuration are the CLI's and the configuration file's, so there is no SDK, HTTP or delegation counterpart; `by tools` is refused inside a harness's branch and with `--remote`.

| Surface | Before | Now |
|---|---|---|
| `by tools publish [--store DIR] [--oci REGISTRY/REPO] [--gcs gs://BUCKET/PREFIX] [--json]` | none: each turn staged the built-in skills and copied Anvil's packages from the yard's cache | builds `skills/NAME@DIGEST` and `connectors/ID@BUNDLE-HASH` under the store and its `store.json` (`id`, `kind`, `digest`, `size`, `path`), running Anvil's packager for the bundles under `[connectors] bundles`; `--gcs` mirrors it with `gcloud storage rsync`, `--oci` pushes each entry and the index with `oras` |
| `by tools pull (--from gs://BUCKET/PREFIX \| --oci REGISTRY/REPO) [--store DIR] [--json]` | none | fills a local store from a bucket or a registry and checks every entry against the index; a mismatch fails naming its path |
| `[tools] store`, `store_bucket` in `branchyard.toml`; `tools.store`, `tools.store_bucket` in server JSON (`schema/branchyard.config.json`, `schema/server.config.json`) | none | the store's root and its Cloud Storage mirror. A turn links the store's entry for its skill or connector when its provider sees the store at the same path: a local harness, Microsandbox (a read-only volume of the root), a GKE Agent Sandbox with `store_bucket` (a Cloud Storage FUSE CSI volume and the `gke-gcsfuse/volumes` annotation). Container, Substrate and recipe sandboxes copy, as before |
| `by compute gce --tools-store gs://BUCKET/PREFIX` | none | the worker pulls the store to `/opt/branchyard/store` at setup and its `server.json` names it |
| `tools/session_setup.sh --tools-only` with `BRANCHYARD_TOOLS_FROM` or `BRANCHYARD_TOOLS_OCI` | none | pulls the store and runs `anvil install --prefix /opt/anvil` once, each skipped with a message when its program is absent |

## Added with memory as a reviewed skill

A memory is a skill a team or a person writes down, found by search instead of prompted ([memory](memory.md), slice M1); a person's own skills are the local `user` source of the [skill registry](skill-registry.md#1-sources). Both are files, so `by --remote` has no counterpart and a server reads neither.

| Operation | SDK | by | by --remote | HTTP | client | delegation |
|---|---|---|---|---|---|---|
| Add a memory: a reference in its topic's bundle under `.agents/skills/memory-<topic>/` of the checkout (commit it and open the pull request), or with `--mine` in your skills folder, approved by you at once; the bundle's `SKILL.md` and `memory.json` are rewritten and a topic over the skill limits is split | `Yard::add_memory` (`NewMemory`, `Memory`, `MemoryKind`); `memory::Library::{team, person}`, `add` | `memory add --title T (--body-file F \| --from DRAFT) [--kind K] [--path GLOB]... [--task-kind K]... [--topic T] [--mine] [--json]` | no: refused with `usage` | no | no | refused with `denied` (advisory locally: a harness proposes nothing) |
| List every memory of the repository's bundles and your own, by topic; show one | `Yard::memories`; `Library::read`, `get` | `memory list [--mine] [--json]`, `memory show SLUG [--mine] [--json]` | no; refused | no | no | allowed: reading |
| Edit a memory's title, body, kind, paths or task kinds (a new approval); remove one (a topic left empty loses its bundle) | `Library::edit` (`MemoryEdit`), `remove` | `memory edit SLUG [--title T] [--body-file F] [--kind K] [--path GLOB]... [--task-kind K]... [--mine]`, `memory remove SLUG [--mine]` | no; refused | no | no | refused with `denied` |
| Export the bundles as the writer produces them from what is stored | `Library::export`, `memory::bundles` (`Bundle`) | `memory export [--out DIR] [--mine] [--json]` | no; refused | no | no | allowed |
| Copy a skill into your own skills folder (`~/.config/branchyard/skills/NAME`), under its frontmatter's name or `--name`; remove one | none (files) | `skills add PATH [--name NAME] [--json]`, `skills remove NAME [--json]`; `skills ls` lists the folder under `user`, with what is withheld by name | no; refused | no | no | refused with `denied`: what a turn may see is decided by people |

## Added with memory observations and consolidation

Slices M2 and M3 of [memory](memory.md): each turn's end derives scrubbed observations from its events, a deterministic consolidation clusters them into proposed memory rows, and a person approves a row into its bundle. Rows have routes; observations are read where they are stored.

| Operation | SDK | by | by --remote | HTTP | client | delegation |
|---|---|---|---|---|---|---|
| Observations of a scope, oldest first (derived at every turn's end; scrubbed of the turn's secret values and the secret shapes; `[memory] capture = false` turns it off) | `Yard::observe_turn(branch, turn, &secrets)`, `observations(&scope, since, limit)`, `memory_scope(tenant)`, `person_memory_scope(tenant, subject)` | `memory observations [--mine] [--since N] [--limit N] [--json]` (hidden) | no: refused with `usage` | n/a | no | allowed: reading |
| List, show the rows consolidation proposed and people decided; a row's evidence (each observation with its branch, turn, kind and author) | `Yard::memory_records(&MemoryFilter)`, `memory_record(id)`, `memory_evidence(id)` | `memory list --status proposed\|approved\|rejected [--mine] [--json]` (`memory list` alone adds the proposed rows under the bundles), `memory show ID [--evidence] [--mine] [--json]` | yes | `GET /v1/repos/{repo}/memory?scope=repo\|mine&status=`, `GET …/memory/{id}`, `GET …/memory/{id}/evidence` | `Repo::memories`, `memory`, `memory_evidence`; Python `memories`, `memory`, `memory_evidence` | allowed: reading |
| Approve (written into its bundle through M1's writer), reject (sticks against new evidence), edit (an approved row's file is rewritten), promote (a person's row offered to the team as a new proposal), forget (the row and the file go; the branches record `MemoryActivity::Forgotten` without the text), merge | `approve_memory(id, by, person_dir)`, `reject_memory`, `edit_memory_record` (`MemoryRecordEdit`), `promote_memory(id, by, repo_scope)`, `forget_memory`, `merge_memory` | `memory approve ID... [--json]`, `reject ID... [--reason T]`, `edit ID [--title] [--body-file] [--kind] [--path]... [--task-kind]...`, `promote ID`, `forget ID`, `review [--mine] [--editor E]` (a, r, e, p, s, q on stdin) | yes, as the token's name; the team's rows need `admin` or a name in the server's `memory.approvers`, and a person's approval is `unsupported` until M4 | `POST …/memory/{id}/approve`, `…/reject`, `…/edit`, `…/promote`; `DELETE …/memory/{id}` | `approve_memory`, `reject_memory`, `edit_memory`, `promote_memory`, `forget_memory`; Python the same | refused with `denied` (advisory locally: a harness proposes nothing) |
| Consolidate now (the deterministic pass: cluster, match evidence, propose verbatim, a short repository-wide candidate to the knowledge store with `KnowledgeSource::Consolidation`); the runs | `consolidate_memory(&scope, by, trigger)` (`Consolidated`), `memory_runs(scope, limit)` (`MemoryRun`), `memory_scopes_due` | `memory consolidate [--mine] [--json]`, `memory runs [--mine] [--limit N] [--json]` | yes | `POST …/memory/consolidate` (`{scope?}`), `GET …/memory/runs?scope=` | `consolidate_memory`, `memory_runs`; Python the same | allowed |
| Settings | `Yard::use_memory(MemorySettings)`, `memory_settings` | `[memory]` in `branchyard.toml`: `capture`, `external_authors`, `members`, `consolidate`, `keep_observations_days`, `max_candidates`, `approvers` | the server's `memory` section (the same keys), applied to every served repository, its principals members | n/a | n/a | n/a |

| Surface | Before | Now |
|---|---|---|
| `branchyard_harness::target` | the tool-call target scrubber alone | also `scrub_values`, `scrub_shapes`, `ScrubKind`, `Scrubbed`, `EMAIL`, `VALUE_MIN`: the same scrubber over free text, exact values first (the caller passes the encodings), then shapes, JWTs, PEM blocks, `Bearer`, secret-named assignments, keyed hex and base64 runs, URL queries and non-member emails, each removal counted by kind |
| `branchyard::memory` | the bundle writer and `Library` (M1) | also `observe`, `scrub`, `store`, `consolidate`, `review`; `MemorySettings`; re-exported `MemoryRecord`, `MemoryFilter`, `MemoryStatus`, `MemoryScope`, `MemoryRun`, `MemoryActivity`, `Consolidated`, `Observation`, `NewObservation`, `ObservationKind`, `MemoryRecordEdit`, `MemoryApproved` |
| `Activity` | `Knowledge` | adds `Memory(MemoryActivity)`: `consolidated` (the run, scope, this branch's observation count, clusters, the ids proposed, merges, who and what started it) and `forgotten` (the memory, its scope, who); `memory` in `by log --json`, a line in `by log`; `schema/contract.json` |
| `KnowledgeSource` | `Person`, `Branch` | adds `Consolidation {run, observations}`: a short repository-wide candidate a memory consolidation proposed; `by knowledge show` says `from memory consolidation run N (M observations)` |
| `Error` | | `UnknownMemory` now also names a row (`#12`); `Denied` (403) for another person's row or a team row without an approver's standing; `Unsupported` (400) for a person's approval on a server |
| Stores | `knowledge` / `by_knowledge` | add `memory_observations`, `memories`, `memory_watermarks`, `memory_runs` (`by_` on PostgreSQL, keyed by `repo`), every row with its tenant; `Backend::incarnation(name)`; conformance cases `memory_observations` and `memory_rows` on both |
| Server configuration | | `memory` (`capture`, `external_authors`, `members`, `consolidate`, `keep_observations_days`, `max_candidates`, `approvers`), checked at load (the cron must parse); `schema/server.config.json` |
| `branchyard.toml` | `[knowledge]` | `[memory]` with the same keys as the server's section; `schema/branchyard.config.json` |

| Surface | Before | Now |
|---|---|---|
| `branchyard::skills::Source` (`repository`, `built_in`, `user`), `SkillEntry::source` | `Layer` with `Repository` and `BuiltIn`; `SkillEntry::layer` | `Source`, with `User` declared after the two that existed (the set digest sorts by declaration order, so recorded digests hold); the field serializes as `layer` still; `Source::precedence` (repository, then user, then built-in), `root`, `skillset::label`, `USER_ROOT` |
| `SkillSet` | `set`, `entries`, `withheld` | also `user_withheld` (`WithheldSkill {name, reason}`): each of the person's own skills found and not staged, by name; `entries` may carry `user:` labels; `by log`: `skills … (<n> built-in, repository:style-guide, user:memory-parser)`, `user skill docx withheld: …`; `schema/contract.json` |
| `TaskOptions::user_skills`, `Record::user_skills` | none | the person's skills folder a new branch's turns read their own skills from (`skills::read_user`, `user_for_turn`), read again each turn and never fixed with the branch; set by `by run`, `fan`, `map` and `rig run` outside any branch, inherited by forks, reincarnations and delegated children, `None` from a harness on a branch, a server or the SDK; staged under `user/<name>/` beside `repository/<name>/` and listed in the Custom topic as `user:<name>`; a staged repository skill shadows a user skill of its name (`shadowed by repository:<name>`), a built-in's name is withheld as reserved |
| `Distilled` | `branch`, `proposed`, `duplicates`, `by`, `trigger` | also `drafts` (`MemoryDraft {slug, title, text, path, branch, turn, via}`): the deterministic extractor's corrections longer than 600 characters, whole; `by knowledge distill` writes each to `.branchyard/memory-drafts/<slug>.md` and prints the `by memory add --from` line (`draft_files` in `--json`); over HTTP the drafts are returned, not written |
| `Error` | | adds `UnknownMemory` (`unknown_memory`, exit 2, HTTP 404, Python `NotFoundError`) and `InvalidMemory` (`invalid_memory`, exit 2, HTTP 400) |
| `tools/skill_eval.py` | `files`, `rank [--tree]` | `home_files` (seeded into the private `HOME`, under `.config/branchyard/skills/` only), a seeded `repository:NAME` or `user:NAME` as an expected skill or reference, the runner's trust step (`by skills trust` before `by run` when `.agents/skills/` is seeded; `repository_skills_trusted`, `home_files_seeded` in the meta), `rank --mount own\|all` (each scenario over the tree its repository would mount, or every seeded skill in one tree), `evals/skills/scenarios/memory.toml` |

## Added with mounted, not chosen (skill registry, R2)

Where linking is free, a turn mounts every ready skill and names only the chosen ones; the rest are counted in `INDEX.md` and found by search ([skill registry, R2](skill-registry.md#8-build-plan)). The registry's commands read files and the local record, so `by --remote` has no counterpart yet (R4).

| Operation | SDK | by | by --remote | HTTP | client | delegation |
|---|---|---|---|---|---|---|
| List every skill a turn started here may see, with its source, digest, state (`ready`, `available` with the reason) and description | `registry::records_with_aiplex` (`SkillRecord`, `SkillState`), `registry::user_skills`, `registry::aiplex_skills` | `skills list [--source built_in\|repository\|user\|aiplex] [--state ready\|available] [--json]` | no; refused | no | no | allowed: reading |
| Rank the skills a turn here could find with the turn's own ranker, over the tree it would mount | `registry::write_index_with_aiplex`, `registry::search` (`Hit`) | `skills search WORDS... [--plain] [--limit N] [--json]`; no hit is `unknown_skill` | no; refused | no | no | allowed: reading |
| One skill's entry, with its `references/*.md` | `registry::records_with_aiplex` | `skills show ID [--references] [--json]`; an unknown id is `unknown_skill` | no; refused | no | no | allowed: reading |
| Write the tree a turn here would mount, without a turn, for `tools/skill_eval.py rank --tree` and `sizes --tree` | `registry::write_index_with_aiplex` (`Index {tree, chosen, mounted}`) | `skills index --out DIR [--skill NAME]... [--json]` (`DIR/.branchyard/tools`; the `--skill`s are named, every built-in without one, the rest counted) | no; refused | no | no | refused with `denied` |
| Searches, opens and script runs by skill, from every branch's `skill` events | `registry::usage` (`Usage`, `SkillUsage`) | `skills usage [--since WINDOW] [--json]` | no; refused | no | no | refused with `denied` |

| Surface | Before | Now |
|---|---|---|
| `TurnManifest` | `skill_digests`: each staged built-in skill's `id` and `digest` | `mounted` (read from `skill_digests` too): every skill the tree stages, chosen or not, as `ManifestSkill {id, digest, source}`, `source` written for a `repository:`, `user:` or `aiplex:` entry only; `mounted_from(source)`, `mounted_skill(id)`, `ManifestSkill::built_in`; `same_tools` counts custom entries and not a built-in's digest; `bundles::verify_custom` fails a turn `bundle_mismatch` when a mounted repository, user or cached AIPlex skill is gone, tampered with, or hashes to another digest |
| `Provisioning` | `skills: Option<Vec<String>>` (the chosen built-ins) | also `allowed_skills: Option<Vec<String>>`: the built-in skills the policy allows, which a turn mounts beside the chosen ones where linking is free; the server sets it from the policy's `skills` part (`tools.allowed_skills` in the session's view), `None` without one allows all; a local rig sets none. Admission records it, and each later turn narrows it to the policy as it then stands (`TaskOptions::allowed_skills`, set by the server when the policy moved since admission; `Provisioning::narrow_allowed_skills` only ever removes), so a policy narrowed after admission mounts fewer skills the next turn, and a manifest whose mounted built-in skills differ is other tools and is resolved again. A seated child's set is its seat's intersected with its parent's, never every built-in skill |
| The tool tree (`tooltree::mount`, `INDEX.md`) | one list of skills, every one named; the overflow line `- ...N more` only when the 4,096-byte budget ran out | `chosen` and `mounted` lists: the chosen skills named, the mounted ones counted in the overflow line with any chosen skill the budget cut (600 chosen and 2,000 mounted render under 4,096 bytes); `link_native` links the chosen skills only; `ProviderKind::mounts_ready_skills` (a local harness, Microsandbox, and any provider that `sees_store`; a container, Substrate and a recipe machine stay chosen-only); `capabilities::Choice {chosen, allowed, mount_ready}`, `Staged {chosen, mounted}` |
| `Activity` | | adds `Skill(SkillActivity)`: `Searched {terms, results, kind, plain}` (the query's term count and the ids ranked, never its words), `Opened {id, digest, source, kind, level, fetched, bytes, fetch_ms}` (digest and source from the manifest, not the guest) and `Invoked {id, path}` (from a `tool_started` target under a staged skill's `scripts/`); ingested from `.branchyard/turn/skills.jsonl` in the home once the harness exits (`skill_activity::ingest`, `LOG_FILE`, `MAX_LINES`); `by log`: `skill search (2 terms) → docx`, `skill opened pptx (level 2, 4,120 bytes)`, `skill script pptx/scripts/run.py ran`; `by log --json` `"activity": "skill"`; `schema/contract.json` |
| `Activity` | | adds `Traced { traceparent }`, recorded right after a `Prompt` by the process that traces the turn live (`LiveTrace`); a reader in any process (the server's after-the-fact span pass) skips a turn so marked; `by log` prints nothing for it, `by log --json` `"activity": "traced"`; replaces the process-local `live_trace::was_live` set; `schema/contract.json` |
| Metrics | 54 families | `branchyard_skill_searches_total{kind}`, `branchyard_skill_opens_total{source, level}`, `branchyard_skill_search_unopened_total` ([observability](observability.md#metrics)) |
| `Error` kinds | | adds `unknown_skill` (exit 2) |
| `tools/skill_eval.py` | `rank --mount own\|all` | `rank --chosen NAME,NAME` (the built-in skills `INDEX.md` names; the rest counted as mounted), a scenario's `mounted = "ready"` (only `find-tools` chosen; the runner passes `--skill find-tools`), `rank --tree` and `sizes --tree` over a tree `by skills index` wrote |

## Added with CLI, MCP and SDK polish

| Surface | Before | Now |
|---|---|---|
| `by status [--json]` | bare `by` only, text-only | `by status` prints the status card (including model gateway and context sidecar); `--json` prints the structured summary |
| `by ls [--active] [--status STATUS]` | unfiltered branch list | `--active` shows only non-settled branches; `--status STATUS` filters by state |
| `by diff [--stat] [--json]` | unified diff text only | `--stat` prints diffstat; `--json` prints `{"branch", "base", "commit", "files", "diff"}` |
| `by show` | did not render delegation ownership, dependencies, landing, review or result contract; labelled children `"forked from"` | renders `owns`, `depends on`, `land`, `review`, `contract`, `result` (text and `--json`) and labels delegated children `"parent"` |
| `by delegate --review HARNESS` | reviewer override in plan JSON only | `--review HARNESS` overrides the plan's default reviewer from the command line |
| `by doctor` | no context sidecar check; `models.keys` hid gateway plane | adds informational `context.sidecar` check and notes `(control_plane = aiplex)` on `models.keys` |
| Manager MCP `list_execution_presets` | no tool to discover presets | lists operator execution presets (`workspace_id` optional) backed by `GET /v1/execution-presets` |
| Delegation MCP tool errors | text error only | populates `structured_content: {"error": {"kind", "message", "detail"?}}` |
| Python SDK (`branchyard`, `branchyard_client`) | `handoff`, `Decision`, `Ground` omitted from `__all__`; `CheckReport.passed` ignored `outside_scope`; `Delegator` lacked 13 methods | exports all public symbols, enforces `outside_scope` in `CheckReport.passed`, aligns `Inspection.settled`, attaches `BranchyardError.next`, passes `send`/`steer` prompts over stdin, adds `obligations()` and `answer_approval()`, and expands `Delegator` parity |

## Added with AIPlex enterprise gateway, GenAI wire and multi-window budgets

First-class Google Generative Language (`genai`) and Business AI Code (`google-businessaicode`) wires, short-lived WIF/STS credentials (`auth = "token-proxy"` and `key_command`), loopback OpenTelemetry forwarding (`[models.telemetry]`), multi-interval rolling and calendar budget windows (`[[models.budget.windows]]`), enriched federated `turn-token` claims, and QuotaPlex refusal fields ([model gateway](model-gateway.md#aiplex-as-the-backend)).

| Surface | Before | Now |
|---|---|---|
| `[models.backends.NAME] api` | `anthropic`, `openai`, `generic` | adds `genai` (`/genai/v1beta/models/{model}:generateContent`, `:streamGenerateContent`, `:countTokens`, `/genai/v1beta/models`; `x-goog-api-key` accepted locally and stripped upstream) and `google-businessaicode` (`/google-businessaicode/v1beta/projects/{project}/locations/{location}:generateContent`, `:streamGenerateContent`, `:countTokens`), metered from `usageMetadata` ([model gateway](model-gateway.md#google-genai-and-business-ai-code)) |
| `[models.backends.NAME] auth = "token-proxy"`, `token_proxy`, `key_command`, `allowed_routes` | `key` or `auth = "turn-token"` only; fixed `LISTED_ROUTES` | `auth = "token-proxy"` (loopback `url` at `aiplex auth token-proxy <ap>` or managed `token_proxy = { access_point, context?, binary? }`), `key_command = ["aiplex", "auth", "print-token"]` for short-lived WIF/STS tokens with zero static `AIPLEX_TOKEN` in `by` or child harnesses, and `allowed_routes = [...]` per-backend route narrowing ([model gateway](model-gateway.md#short-lived-credentials-key_command-and-auth--token-proxy)) |
| `[models] tags`, `[models.telemetry]` | fixed `by_branch`, `by_turn`, `by_harness` tags; no `/otlp` proxy | `[models] tags` merged into `X-AIPlex-Tags` alongside `by_branch`, `by_turn`, `by_harness`, `by_dag` and `sj_run`; `[models.telemetry]` (`backend`, `endpoint?`, `protocol = "http/protobuf"\|"http/json"`) exposes loopback `/otlp/v1/{traces,metrics,logs}` on `TurnGateway` and mints per-turn `TRACEPARENT` so child harnesses export correlated telemetry without holding `AIPLEX_TOKEN` ([model gateway](model-gateway.md#what-is-sent)) |
| `[[models.budget.windows]]` | `daily_usd`, `monthly_usd`, `daily_tokens`, `monthly_tokens` only | multi-interval `rolling` (`hours = 5\|24\|168`, such as 7-day Gemini Enterprise seat pools) and `calendar` (`unit = "hour"\|"day"\|"week"\|"month"`, `reset_hour`, `weekday`, `day_of_month`, `timezone`) windows with `partition = "shared"\|"per_actor"\|"per_branch"\|"per_dag"`, `models`, `backends`, `limit_usd`, `limit_tokens`, and `alert_at` ([model gateway](model-gateway.md#budgets)) |
| Federated `auth = "turn-token"` claims | `iss`, `aud`, `sub`, `by_purpose`, `by_tenant`, `by_branch`, `by_turn`, `by_grants` | adds `by_dag` and `by_actor` / RFC 8693 `act = {"sub": "<subject>"}` for QuotaPlex `per_principal` / `per_actor` and `per_dag` quota partitions ([model gateway](model-gateway.md#a-token-branchyard-signs)) |
| Harness gateway provisioning (`gemini-cli`, `antigravity`, `antigravity-acp`) | `claude-code`, `codex` and OpenAI-compatible harnesses only | `gemini-cli` receives `GOOGLE_GEMINI_BASE_URL` and `GEMINI_API_KEY`; `antigravity` and `antigravity-acp` receive `AGY_LLM_GATEWAY_URL`, `AGY_LLM_GATEWAY_API_KEY` and gateway `settings.json` |
| QuotaPlex refusal fields and Python SDK (`branchyard_client`, `branchyard`) | `QuotaExceededError` matched `quota_exceeded` only; `Retry-After` parsed `isdigit()` integers only | maps `QUOTA_BUDGET_EXHAUSTED` / `quota_budget_exhausted` / `aiplex_quota_exhausted` to `QuotaExceededError`; parses integer, float (`"1.5"`), `Retry-After-Ms`, HTTP-date and JSON `retry_after` / `retry_after_seconds`; exposes `aiplex_error_code`, `aiplex_request_id` and `retry_after` on `BranchyardError`, `QuotaExceededError`, `OperationFailedError`, `BranchFailedError`, `ModelCall`, `Status` and `Inspection` (`FeedEntry.model_call`, `BranchEvents.model_calls`, `EventPage.model_calls`) |
| `tools/qualify_aiplex.py` | `anthropic` and `openai` stored-token and `--federated` scenarios | also qualifies `aiplex connect local --client branchyard --write --with-telemetry aiplex`, `genai` `generateContent` and SSE `streamGenerateContent` (`x-goog-api-key` stripped upstream, `usageMetadata` metered, `X-Aiplex-Request-Id` reconciled), `auth = "token-proxy"` zero-`AIPLEX_TOKEN` isolation, and authoritative QuotaPlex `429` (`QUOTA_BUDGET_EXHAUSTED` + `Retry-After`) refusal |

## Added with AIPlex SkillsPlex, AgentPlex, trust gates and outcome feedback

Shared skills (`Source::Aiplex`, `aiplex:<name>`), `[skills]` fail-closed trust policy gates, dual SHA-256 and `BLAKE3` bundle integrity, bounded (`1.0..=1.3`) server-verified discovery ranking boosts, `AgentPlex` shared agent invocation and informed `BetaPrior` cold-start fleet routing, and verified branch outcome feedback ([skill registry](skill-registry.md)).

| Surface | Before | Now |
|---|---|---|
| `Source::Aiplex`, `.branchyard/aiplex-skills/`, `SkillSet::aiplex_withheld` | `Repository`, `BuiltIn` and `User` sources only | appends `Source::Aiplex` (`aiplex:<name>`, precedence `Repository > User > Aiplex > BuiltIn`, built-in names reserved); caches pulled bundles under `.branchyard/aiplex-skills/<name>/` with `aiplex-meta.json` and a user-scoped pull receipt under `~/.config/branchyard/aiplex-skill-receipts/` (withholding git-tracked or receiptless worktree entries), stages under `.branchyard/capabilities/aiplex/<name>/` (trimming excess skills gracefully to `DETAIL_INDEX_BUDGET = 8,192` B), verifies canonical `"sha256:<64hex>"` (`aiplex-skill-bundle-v1\0`), `trust.digest`, and `BLAKE3` (`TurnManifest` / `bundles::verify_custom`) before every turn (`bundle_mismatch` on local tampering), and writes bounded `1.0..=1.3` server-verified boosts to `.branchyard/tools/trust.json` for `bin/tools search` |
| `[skills]` configuration (`SkillsConfig`, `SkillsTrustPolicy`) | no `[skills]` section | `backend`, `min_trust_tier` (`unverified\|emerging\|trusted\|verified`, rejecting `quarantined` and unknown tiers), `min_verified_uses`, `min_distinct_principals`, and `require_attested`, merged monotonically across config layers so a project `branchyard.toml` can only tighten the user's `[skills]` floor; enforced fail-closed both on `by skills pull` / `fork` and before staging cached `Source::Aiplex` skills onto any turn (`SkillSet::aiplex_withheld`), while honoring `commands_trusted` on `key_command` and `token_proxy` |
| `by skills pull\|publish\|share\|fork`, `ls`, `list`, `show` | local `trust`, `untrust`, `add`, `remove`, `list`, `search`, `show`, `usage`, `index` only | adds `by skills pull NAME [--version VER] [--digest DIGEST] [--backend NAME] [--json]`, `by skills publish PATH [--name NAME] [--version VER] [--visibility private\|shared\|tenant] [--group GROUP] [--agent AGENT] [--share GRANT]... [--backend NAME] [--json]`, `by skills share NAME [--visibility VIS] [--grant GRANT]... [--backend NAME] [--json]` (grant verbs `read`, `use`, `fork`, `invoke`, `manage`), and `by skills fork NAME NEW_NAME [--version VER] [--visibility VIS] [--backend NAME] [--json]`; `ls`, `list --source aiplex`, and `show` report `trust.tier`, `deduplicated_uses`, `distinct_principals`, and `owner` |
| `X-AIPlex-Tags` (`by_skill_set`, `by_skills`) and outcome feedback (`report_aiplex_skill_outcomes`) | `by_branch`, `by_turn`, `by_harness`, `by_dag`, `sj_run` only | `TurnGateway` attaches `by_skill_set=<12hex>` and whole-token `by_skills=aiplex:<name>+...` within AIPlex's 8-tag, 64-byte-value, 512-byte `X-AIPlex-Tags` budget; `Yard::report_aiplex_skill_outcomes` (`POST /api/v1/usage/records/{request_id}/feedback` or `/ap/{id}/usage/records/{request_id}/feedback` via `token-proxy`) submits version-matched `+1.0` (`merged`, `judged_best`, `ready`) or `-1.0` (`failed`) |
| `AgentPlex` (`aiplex_sync::AiplexClient`), `fleet::BetaPrior` and Python SDK (`AiplexClient`, `SkillsTrustPolicy`, `Local.skills_*`) | uniform `(1, 1)` fleet priors only; no `SkillsPlex` or `AgentPlex` client | Rust `aiplex_sync::AiplexClient` (`PublishSkillRequest`, `PublishSkillVersionRequest`) and Python `AiplexClient` / `SkillsTrustPolicy` / `canonical_skill_bundle_digest` / `Local.skills_*` support `SkillsPlex` (`GET /skills`, `GET /skills/{id}/bundle`, `POST /skills`, `POST /skills/{id}/versions`, `PUT /skills/{id}/shares`, `POST /skills/{id}/fork`), `AgentPlex` (`GET /agents`, `POST /agents/shared`, `PUT /agents/shared/{id}/shares`, `POST /agents/shared/{id}/fork`, `POST /agents/{agent}/invoke` with fail-closed trust gating), outcome feedback, and `Yard::sync_aiplex_fleet_priors` / `BetaPrior::from_aiplex_trust` (`MAX_TRUST_PRIOR_WEIGHT = 10.0`, shape-clamped `[1e-3, 1e6]`) for cold-start `fleet::route` and `Yard::advise` |
| `by models connect <ap>`, `by agents list\|invoke\|sync-priors`, default AIPlex routing, and per-tenant server `models`/`skills` | `by models` had `list` only; `AgentPlex` had no CLI; `[models] allow` had to be set manually even with AIPlex; server `models` was server-wide only and `skills` had no server config | adds `by models connect <ap> [--scope project\|user] [--auth token-proxy\|key\|turn-token] [--audience URL] [--context NAME] [--no-telemetry] [--no-skills] [--dry-run] [--yes]`, `by agents list\|invoke\|sync-priors`; `ModelsConfig::access` defaults to `allow = ["*"]` when a `control_plane = "aiplex"` backend is configured and `allow` is omitted (explicit `allow = []` opts out); `server.json` accepts top-level `skills` and per-tenant `tenants.<name>.models` / `tenants.<name>.skills` (matching `aiplex org render-branchyard` and `by init server` AIPlex federation setup) |

## Added with packaging, installer and first-run onboarding polish

| Surface | Before | Now |
|---|---|---|
| `install.sh` | installed directly into `--prefix/bin` without verifying `*-installer.sh` against `SHA256SUMS`; no `--no-modify-path`, `--verify-attestation`, `--completions` or `--uninstall` | strips trailing `/` from `--base-url`, runs a Linux x86_64/aarch64 pre-flight check for `--runtime`, verifies downloaded `*-installer.sh` scripts against `SHA256SUMS` (fail-closed), stages and verifies all three binaries in `$work/stage` before atomically moving them into `$prefix/bin`, adds `--no-modify-path`, `--verify-attestation`, `--completions` (bash/zsh/fish + `by.1` manpage) and `--uninstall`, prints target/mode/prefix and Homebrew shadowing notices on `--dry-run`, and prints `export PATH=...` and macOS quarantine hints after install ([distribution](distribution.md#installer-behavior)) |
| `by setup --force` (`SetupFlags::force`) | refused differing packaged hook/skill files without a one-command refresh flag | replaces differing packaged hook, command and skill files in one command while leaving existing `branchyard.toml` untouched |
| `branchyard_setup::probe::{KNOWN_VARIABLES, KNOWN_TOOLS}`, `by setup` hints | did not probe `aiplex`, `AIPLEX_URL` or `AIPLEX_TOKEN`; only checked `by` on `PATH` when hooks ran; no shell-completion hint | probes `aiplex`, `AIPLEX_URL` and `AIPLEX_TOKEN` and suggests `aiplex connect <ap> --client branchyard --write` until an AIPlex model backend is configured; proactively checks `by` on `PATH` (even with `--no-hooks` or `--dry-run`) with an `export PATH=...` remedy; surfaces a shell-completion hint (`by completions bash|zsh|fish`) when completions are not detected |
| `by doctor` `host.path` check | `by` on `PATH` was checked only on installed hook rows | adds `host.path` warning when `by` is missing from `PATH` with an `export PATH=...` fix ([doctor](doctor.md)) |
| Release publishing (`branchyard.rb.in`, `release-extras.yml`, `publish-homebrew.yml`, `publish-pypi.yml`) | manual tap updates and no PyPI workflow; `release-extras.yml` had no `actions/attest` step | Homebrew formula adds `livecheck` (`github_latest`), tests all three binaries' `--version` and adds `caveats`; `release-extras.yml` attests `SHA256SUMS`, `install.sh` and Python SDK wheel/sdist when publishing; `publish-homebrew.yml` updates `vamsiramakrishnan/homebrew-tap` when `HOMEBREW_TAP_TOKEN` is configured; `publish-pypi.yml` publishes to PyPI via OIDC when `vars.PUBLISH_PYPI == 'true'` or dispatched ([distribution](distribution.md#homebrew-and-pypi)) |

## Added with split and combine

| Surface | Before | Now |
| --- | --- | --- |
| `by split TASK [--helpers ID,...] [--pieces N] [--piece TEXT]... [-n NAME] [-b REV] [--harness ID] [run's limits, permissions, launch and provisioning flags] [--json]` | none | plans the task into pieces, shows the plan, asks, runs each piece on its own branch, joins them, runs the check and has the lead fix what fails; exit 1 when the result is not ready. Local only ([split](split.md)) |
| `by split resume NAME [--yes] [--json]` | none | starts a plan that was kept, or carries on a split that was cut off, with the options it started with |
| `by combine FAN\|BRANCH... [--note TEXT] [--harness ID] [-n NAME] [run's limits, permissions, launch and provisioning flags] [--json]` | none | runs each attempt's check, then builds one answer from them on `<fan>-combined`; the attempts stay. Local only ([fleet](fleet.md#combine-attempts)) |
| `Yard::plan_split`, `Yard::run_split`, `Yard::split`, `Yard::split_name`, `Yard::combine` | none | the same from Rust: `SplitSpec`, `SplitPlan`, `SplitPiece`, `SplitReport`, `SplitPieceReport`, `CombineReport` |
| `.branchyard/splits/<name>/split.json` | none | the split's plan, options and progress |

## Changed since split: work that was cut off

| Surface | Before | Now |
| --- | --- | --- |
| `by split`, its closing table | `done by the lead`, or the piece's status | also `finished by the lead: its agent ran out of money (--budget-usd)` and `not finished: its agent ...; what it wrote is joined` |
| `by split resume NAME [--budget-usd USD] [--max-turns N]` | the limits that the split started with, so one whose money or turns were spent could not go on | goes on with more: in all, what was spent before included. The closing lines name the option when the lead ran out |
| `SplitPieceReport::stopped`, `pieces[].stopped` in `--json` | none | why the piece's agent stopped before it finished, when what it wrote was kept for the lead |
| `Landing::unfinished` (`Unfinished`: `why`, `turn`), `landing.unfinished` on a branch | none | its agent stopped before it finished, and its parent joins and finishes that work; what waits for it stays `blocked` meanwhile |
| `operations::stop_text(status)` | none | how a branch's agent stopped, in words that follow it: `ran out of money (--budget-usd)` |
| the end of a turn whose worktree a killed `git` left locked | `failed: snapshot failed: ...` | the work is committed, with a warning |

## Changed since split: landing in groups

| Surface | Before | Now |
| --- | --- | --- |
| landing (`--land`), children that are ready at once ([delegation](delegation.md#landing)) | merged and checked one after another | merged together, checked once, and the parent's branch moves once. When the check fails, fewer at a time, until the one that breaks it is found; it gets its turn to fix it and the others land |
| landing, siblings whose shared check fails on all of them | all left for the parent | the one that breaks it is found and the others land, if the check passes on the parent's branch without them. Otherwise left, with the names of those whose files its output names |
| landing, who may be reviewed at once | every child that is due | four |
| `by integrate`, `by check` and landing, a child that has merged a sibling's branch ([ownership](delegation.md#ownership)) | the sibling's files counted as the child's changes outside the paths it owns, unless the sibling was integrated or named before it | they are the sibling's. The child goes in with the sibling or after it, and is refused without it; `by check` does not list them in `outside_scope`. Putting them back as they were is the child's own change |
| `Landing::waits` (`Waits`: `on`, `candidate`), `landing.waits` on a branch | none | the siblings whose work it has merged, which land before it or with it. It gets no turn for a check that fails with their work |
| recovery of a parent whose engine stopped while children landed in it, outside a turn of its own | its candidate stayed as it was, so merging it left out what had landed | its candidate is its branch's head |
| `by merge`, `by integrate` and a landing, while their check runs | no other branch of the process could start, commit or merge | the others go on |
| `by graph resume` | waited only for the parents of the branches it started: it cut off the turn of a parent it woke, and that of a child it sent a turn to | waits until no turn runs in it, and names every branch that ran one. It says `no branch had a turn to start` when none did |
| `Yard::resume_graph`, children ready to land in a parent that waits for nobody | left | land |
| `Yard::wait_here` | none | waits until this process runs no turn, nor one that such a turn led to, and returns the branches that ran one |
| `branchyard_workspace`: `Repository::stage`, `Staged`, `Repository::worktree_at`, `IntegrationError::alone` | none | an integration in its steps: merge each candidate, check, promote |

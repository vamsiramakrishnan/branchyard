# Changelog

## Unreleased

**New**

- Give a split more money when it runs out, and it goes on where it stopped: `by split resume csv-export --budget-usd 40`. The amount is for the whole split, with what it spent before.

**Changed**

- Finished work lands in groups. When you leave the merging to Branchyard (`--land`), it now merges every piece that is ready, runs your check once and moves your branch once. It used to do that for one piece at a time. 16 finished pieces with a five-second check took 84 seconds; now they take 8. [How landing works](docs/delegation.md#landing).
- One bad piece no longer holds up the others. When your check fails on a group, Branchyard finds the piece that broke it, lands the rest and sends that one back to its agent. With one bad piece among those 16, the other 15 are in after 15 seconds instead of 85. If they all share their lead's check, none of them landed before.
- Your other agents keep going while a check runs. Their commits and merges used to wait until `by merge`, `by integrate` or a landing had finished its check.

**Fixed**

- `by merge` takes everything the branch holds. When you merged one agent's branch into another (`by merge kid --into by/lead`), or committed something in a branch's folder yourself, `by merge lead` said "merged lead into main" and left that work out of `main`. `by diff`, `by fork`, `by pr` and `by task accept` left it out too. Work that went missing this way comes back: `by ls` shows the branch `ready` again, as does a `by watch` that you left open, and `by merge` brings the rest. [What a branch offers](docs/durability.md#what-a-branch-offers).
- You can merge a branch again after you undo the merge, with `git reset` or by rewinding the branch it went into. `by merge` used to refuse with "already contained in main", or it said "merged" and merged nothing. When a merged agent takes its own work back, `by merge` now takes it out of `main` too; it used to say that the branch has no candidate.
- `by merge --rm` no longer deletes work that nobody else has. A merge takes only commits, so `by merge` now names what it left out and says how to bring it in, and `--rm` keeps the branch: files that nobody committed, commits in a submodule that nobody pushed, and files inside another git repository. When your agent ran `git init` in a folder of its own, for example, `main` got an empty folder, and `--rm` deleted the files. `--rm` also keeps a branch that got a commit while the merge ran.
- `by judge --pick` and `by compare --pick` merge the work that was compared, or nothing. When the winner finished another turn during the comparison, they merged that turn unseen, and `--discard-others` deleted the runner-up.
- `by split` keeps what an agent wrote before it ran out of money, time or turns. It used to tell the lead that nothing was done, and the lead started that piece over. Now Branchyard joins the work, and the lead finishes it from there. A piece that waits for it starts once it is whole. [When a piece goes wrong](docs/split.md#when-a-piece-goes-wrong).
- When `by task accept` was cut off and the agent went on working, the next accept brings the newer work too. It used to answer "already contained in main".
- When `git` fails right after it commits an agent's work, Branchyard still offers that commit. It used to say that the agent left nothing, and the lead of a `by split` did the piece again.
- `by split resume` finishes the job wherever it stopped. After a crash or a failed write it could end at "not finished" with finished work left on a branch, or start one piece from half of another.
- A crash in the middle of a merge no longer undoes the merge. Git moves the branch first and the files after it. In between, the folder still has the old files, and the next commit there took the merged work out again. Now whatever uses that folder next brings its files along first, and keeps the changes you made since.
- An agent that is stopped while it runs `git` keeps its work. Git left its lock behind, so the commit at the end of the turn failed and the branch ended `failed` with nothing saved. Branchyard now removes such a lock from the agent's folder, never from yours.
- A branch is free again as soon as its last write has failed. It used to count as busy for up to 30 seconds, and a retry in that time gave up on it.
- `--land` no longer lands work whose agent died halfway. The parent hears that it was cut off and which branch it is on, and it lands once the agent has finished it.
- An agent that merges another agent's branch, to resolve a conflict, no longer gets the blame for the other's files and mistakes. Its work goes in with the other's, or after it.
- A crash right after a piece landed could leave that piece out when you merged its parent. Now recovery takes it in.
- `by graph resume` finishes the job after a crash. It used to wake the lead and exit at once, which cut the lead off. Now it lands what is finished, wakes the lead and stays until the agents are done.
- A release now starts the retry of its dropped Mac jobs itself. The 0.12.1 notes say GitHub does that every 15 minutes, but GitHub first ran that schedule four and a half hours late, so we started the retry by hand. [When no Mac is free](docs/distribution.md#when-no-mac-is-free).

Evidence: tests with a fake agent, which cut off a split, a landing, and a merge into a branch that has no turn, at every one of their commits and `git` calls. We also finished a real job of 112 modules and 16 agents, 11 of which had run out of money ([the record](docs/dogfood/round9/README.md)), and landed the work of six real agents in groups, also with `by` killed in the middle of the check ([the record](docs/dogfood/round10/README.md)). The landing times are from 0.12.1 and this version on one machine with four cores and fake agents, 31 December 2026. Not done: a crash in a split of 16 real agents, groups of more than three with real agents, and the names of uncommitted files when you merge on a server (`--remote`).

## 0.12.1 - 2026-12-29

This release makes releases themselves more dependable. It adds no commands and changes none, so you can stay on 0.12.0.

If you come from 0.10.0, you also get everything in 0.11.0, which we never published: runs that survive crashes, full disks and power cuts, and a warning to agents before their time runs out.

**Changed**

- A release no longer stops when GitHub has no Mac free. Every 15 minutes GitHub re-runs the Mac jobs it dropped, up to 20 attempts. A job that failed for any other reason still stops the release. [When no Mac is free](https://github.com/vamsiramakrishnan/branchyard/blob/v0.12.1/docs/distribution.md#when-no-mac-is-free).

**Fixed**

- One of our crash tests could fail on a busy machine and hide the reason. It now runs reliably and shows the engine's own error.

Evidence: tests with a stand-in for GitHub, all 72 crash tests, and the retry's rule read against our past releases. Not done: a retry of a real dropped Mac job on GitHub.

## 0.12.0 - 2026-12-29

This release lets several agents share one job, and lets you build one answer from several attempts.

**New**

- `by split "TASK"` shares one task among several agents. One agent plans the pieces and you see the plan before anything starts. Each piece runs on its own branch at the same time. Branchyard joins them, runs your check on the joined result and has the lead fix what fails. You get one branch to merge. `by split resume NAME` carries on after a crash. [How to split a task](https://github.com/vamsiramakrishnan/branchyard/blob/v0.12.0/docs/split.md).
- `by combine` builds one answer from the best parts of several attempts, on a new branch. Give it a fan's name or the branches.

**Changed**

- The website, the help and the examples show Antigravity where they showed Gemini CLI. Gemini CLI still works.

Evidence: tests with a fake agent, which include killing `by split` in the middle and resuming it. We also ran both commands with real Claude Code and Antigravity on a small project on 29 December 2026; [the record](https://github.com/vamsiramakrishnan/branchyard/blob/v0.12.0/docs/dogfood/round8/README.md) says what happened. Not done: a large repository, and more than two pieces with real agents.

## 0.11.0 - 2026-12-29

This release makes long and unattended work survive crashes, full disks and power cuts, and gives agents a warning before their time runs out.

**New**

- `--auto-resume N` with `--remote` on `by run`, `by fan`, `by send` and `by fork` (`auto_resume` on their requests) has another worker go on with the operation when the one running it dies, at most N times. A fan keeps the branches that had ended, and a send is submitted again only when the turn cut off is its own. Without it the operation ends `interrupted`, as before. [What it does for each](https://github.com/vamsiramakrishnan/branchyard/blob/v0.11.0/docs/server.md#automatic-resume), and what stays with a person: maps, plan decisions and a lead's children.
- Tell the agent when its `--max-minutes` limit is near, so it can finish what it has instead of being cut off mid-edit. The notice comes a fifth of the limit before the end, at most 10 minutes, for limits of 5 minutes or more, on harnesses that take input during a turn.
- `by judge` can pick an attempt that was stopped at a limit when its check passed on its candidate. It used to score 0 whatever its check said. It ranks on the check alone, so an unfinished patch gains nothing by being small. The router now credits its harness for the pick instead of recording a failure.
- The website has a new front page and a new look on every page. It opens with what you can do: split a job across your agents, or let them compete and choose the best answer. Each step has its own Copy button, and the page works on a phone and in dark mode. Its documentation list opens the four entries that are files of the repository, such as Contributing, on GitHub; those links led nowhere.

**Fixed**

- The server keeps a connection open when a small request body arrives after its head. It could answer first and close the connection without saying so, and the client's next request then failed with "Remote end closed connection without response".
- `by send --retry` runs the prompt that was cut off. After a crash early in a second or later turn it ran the branch's first prompt again.
- A branch whose engine stopped while its worktree was being made can be retried. It ended `failed`, and neither `--retry` nor a new prompt could start it; only `by rm` helped. A checkout cut short is made again instead of being taken for work that deletes files.
- A full disk or another failed write during a turn no longer leaves the branch `failed` with `--retry` refused. The turn is settled from its journal, and one that had finished keeps its result.
- A branch keeps its budget, result contract, plan and goal when its engine stops right after creating it, so a retry runs under them.
- One `by/*` worktree without a recorded base no longer fails the turns of every other branch.
- A crash while a plan is approved, rejected or sent back no longer loses the decision or leaves it half made. The decision, its log entry and the turn it starts are written together, and of two decisions on one plan the second is refused.
- An engine that read a branch just before another merged it or ran a turn on it no longer writes its old copy back over that.
- After a power cut a branch's commits, its worktree and the branch it was merged to are all there. git left them to the operating system, so a merge could leave `main` empty. Files of a worktree that had not reached the disk are written again.
- `by send --retry` works on a turn that failed before its harness had the prompt, such as one whose container could not be made.
- A recovery that a full disk interrupts is made again the next time, instead of ending the branch `failed`.
- `--stall-after` no longer counts the engine's own time, such as writing to a slow disk before the prompt is sent, as the harness's silence. With `--stall-action interrupt` that could stop a healthy turn.
- On macOS, setting the clock no longer makes recovery take the machine for restarted and leave a dead engine's harness running, and recovery names every process of the group it kills, not only the first. What a harness leaves running is named by its program, as on Linux, not by its path.
- `by run` starts 52 `git` processes however many branches there are. It started one more for each branch: 61 with ten.
- Refuse a request whose body length another recipient could read differently: a `Content-Length` or `Transfer-Encoding` padded with a no-break space or another Unicode blank, `chunked` with a parameter, and `Transfer-Encoding` in HTTP/1.0.
- Hide the whole password of a URL in `by doctor`, `by setup` and error messages when the password holds a `/` or a `://`.
- List worktrees when one of them, made outside Branchyard, is at a path that is not UTF-8. Listing the branches' workspaces, and merging into a branch, used to fail.
- Read RFC 3339 times as documented: an offset without its colon (`+0530`), a decimal comma and the last instant before 1970 are errors. `4.35m` and other fractional durations are no longer a millisecond short.

Evidence: tests with a fake agent, on Linux and macOS. We also killed `by` in the middle of real Claude Code and Gemini CLI turns, and the server in the middle of a Claude Code turn, on 28 December 2026; [the record](https://github.com/vamsiramakrishnan/branchyard/blob/v0.11.0/docs/dogfood/round7/README.md) says what recovered. Not done: measuring whether real agents make good use of the time-limit warning, and a real power cut.

## 0.10.0 - 2026-12-18

- Keep each Anvil connector’s CLI and SDK defaults tied to its own ID, even when two connectors serve identical bundles.
- Use the configured bundle directory as a single connector when it contains `air.yaml` or `air.json`. Rename paths such as `team/orders` and `team_orders` if they produce the same connector ID.
- Branchyard rejects malformed or mislabelled connector manifests in shared tool stores. If an older store reused another connector’s package, run `by tools publish --store NEW_DIR` and point new turns at the rebuilt store. The old entries stay untouched.

## 0.9.2 - 2026-12-14

- Reject invalid token proxy context names before launch. Names must fit in 64 bytes.
- Match gateway and CLI pricing for reasoning tiers. Unknown parenthesized tiers have no catalog price.
- Verify the recorded SandboxPlex package results before rendering upgrade guidance. The existing restrictions on mixed versions remain in effect.

## 0.9.1 - 2026-12-13

- Check the fleet before changing SandboxPlex storage limits or rolling back. The [read-only preflight](https://github.com/vamsiramakrishnan/branchyard/blob/v0.9.1/tools/sandboxplex_compat/upgrade-rollback.md) runs from the source checkout. It checks versions, policy revision and outstanding reservations.
- Upgrade all writers, API replicas and schedulers before enabling storage. Drain every hold before changing modes. Verify teardown and receipts even when cleanup exits successfully. Give Branchyard 0.8 fresh yards on rollback.
- Run the [CI checks](https://github.com/vamsiramakrishnan/branchyard/blob/v0.9.1/docs/ci-gates.md#review-a-change) to catch scheduler contract drift and interrupted recovery. [Live isolation tests](https://github.com/vamsiramakrishnan/branchyard/blob/v0.9.1/docs/sandboxplex.md#qualify-a-disposable-worker) require a separate, explicit run.

The [13 December Linux replay](https://github.com/vamsiramakrishnan/branchyard/blob/v0.9.1/tools/sandboxplex_compat/results.md) used Branchyard 0.8.0 and 0.9.0 with AIPlex 1.1.0 and 1.2.0 and simulated providers. The staged rollback passed. Five unsafe cases remain. This patch leaves runtime accounting unchanged. Not done: live isolation or a package replay with 0.9.1.

## 0.9.0 - 2026-12-13

- Share CPU, memory and ephemeral storage across [Docker and GKE Agent Sandbox runners](docs/sandboxplex.md) with AIPlex 1.2.0. A failed cleanup keeps capacity reserved. Run `by services gc` on the owning runner to retry removal.
- [Delegate from the Rust scheduler](docs/sandboxplex.md#delegate-from-a-running-parent). Each child needs a separate slot, inherits the running parent's limits and must finish by the parent's deadline.
- Switching repositories or accounts during Undo cancels unsent console approvals. A delayed sign-in or pairing reply can no longer replace the current session.
- Replace recursive permission matching and preserve consecutive parent directories in relative paths. Check the [new schema limits](docs/map.md#schemas) if your workflows use large or numerous regular expressions.

Upgrade policy writers, API replicas and schedulers before enabling storage. Drain existing reservations first. The original managed Docker profile remains compatible with AIPlex 1.1.0.

The [local suite](docs/status.md) used real Branchyard and AIPlex processes with simulated Docker, Kubernetes and agent responses. Not done: live gVisor or cluster enforcement, model calls or provider invoice checks.

## 0.8.0 - 2026-12-12

- Connect to AIPlex with `by models connect`. The CLI explains when a saved repository route still needs a trust decision. Use `by explain BRANCH` for the recorded provider, model decisions, usage and the next action.
- Limit concurrent gVisor containers across runners with AIPlex 1.1.0. The optional [SandboxPlex integration](https://github.com/vamsiramakrishnan/branchyard/blob/v0.8.0/docs/sandboxplex.md) reserves capacity before launch and confirms cleanup before returning a slot. Unconfigured runners keep their existing behavior.
- Warm worktrees check for unexpected files, changed links and changed setup inputs before reuse. Rebuild environments when external dependencies change.
- CI checks the AIPlex connection against a pinned release. The release workflow verifies the tested main commit before tagging.

Hermetic: local Git worktrees, simulated Docker and harnesses, and local AIPlex development providers. Not done: live Docker or gVisor qualification, cloud deployments, paid model calls or invoice checks.

## 0.7.1 - 2026-12-06

OpenWorker audit hardening across turn envelopes, token budgeting, project-config trust, file guard enforcement, host git/filesystem safety, release gating, and doc facts (`docs/delegation.md`, `docs/model-gateway.md`, `docs/setup.md`, `docs/modes.md`, `docs/distribution.md`, `docs/skill-eval.md`). Peer and child messages, payloads, handoff results, wake bodies, and review envelopes are now fenced in nonce-tagged `<untrusted-evidence>` blocks that neutralize forged engine tags and message lines (`branchyard::untrusted`). Absent token usage is recorded with `usage_state = "absent"` (`model_usage` / `by_model_usage`), surfaced via `unknown_calls` and `usage_gaps`, and charged conservatively against token limits via `max_tokens` or `[models] unknown_usage_tokens` while keeping unpriced-model cost limits on `free_to_limit`. Sensitive project `branchyard.toml` keys (`[models.backends]`, `[[models.routes]]`, `[models.telemetry]`, non-user `[skills]` backend, user-secret references, and permission/network loosenings) are ignored until approved by section digest (`by config trust` / `by config untrust`, `config.project_trust` in `by doctor`). Added `--guard best-effort|required` (`[defaults] guard`, rig/server provisioning keys, and per-turn `enforcement` state) refusing unguarded turns under `required`. Consolidated host-side git invocations behind inert config (`-c core.fsmonitor=false -c core.pager=cat -c protocol.ext.allow=never`), consolidated atomic file writes into `branchyard_support::fs::write_atomically` with `tools/handrolled_banlist.toml` ratchets, gated tag pushes in `release.yml` on a green `push` run of `Verify foundation` (`check.yml`) for the tagged commit, generated skill-eval scenario counts in `docs/facts.json` from `tools/skill_eval.py`, and added unit tests for `by agents`. Hermetic: full GitHub Actions `Verify foundation` (27/27 jobs including `fast`, `lint`, `docs`, `controls`, `coverage`, `test-cli`, `test-engine`, `test-server`, `microsandbox`, all 3 `postgres` shards, and all 3 `schema/*` checks). Not done: live harness turns, a Linux kernel with Landlock enabled, live model runs of `tools/skill_eval.py`, Windows or non-ext4 filesystem testing, gitdir-pointer verification, and AIPlex client wire updates.

## 0.7.0 - 2026-12-06

AIPlex-default org integration, per-tenant server `models` and `skills` policies, `by models connect`, `by agents`, and Anvil/ecosystem cross-referencing (`docs/model-gateway.md`, `docs/server.md`, `docs/surfaces.md`, `docs/anvil-contract-v2.md`). `ModelsConfig::access()` now defaults new branches to `allow = ["*"]` whenever any configured backend sets `control_plane = "aiplex"` and `[models] allow` is omitted (setting `allow = []` explicitly opts out). `server.json` (`schema/server.config.json`) now accepts server-wide `skills` and per-tenant `tenants.<name>.models` and `tenants.<name>.skills` policies, wired into `effective_models_for`, `skills_policy_for`, and automatic JWKS signing verification (`signs_for_aiplex` / `check_signed`) so multi-tenant configurations emitted by `aiplex org render-branchyard` and `by init server` load directly. Added `by models connect <access-point>` (`--scope project|user`, `--auth token-proxy|key|turn-token`, `--audience`, `--context`, enabling `token-proxy`, `[skills]`, and AIPlex OTLP telemetry by default) and `by agents list|invoke|sync-priors` (`AgentPlex`), added optional AIPlex federation setup to `by init server`, surfaced `by models connect` in `by init project` and `by doctor`, detected `anvil` alongside `aiplex` in `branchyard-setup`, regenerated `docs/cli-reference.md` and `schema/server.config.json`, and cross-referenced AIPlex and Anvil across `README.md` and `docs/`. Hermetic: `branchyard-config` (43/43), `branchyard-setup` (60/60), `branchyard-server` (`models::tests` + `server_config_schema`), `branchyard-cli` (`operations`, `args::tests`, `models_cmd::tests`, `doctor_cmd::tests`, 85/85), cross-repo validation of real `aiplex org render-branchyard` output through `by config validate` and `by serve --config ... --insecure-bind --check`, `cargo fmt --check`, `rustdoc` (`-D warnings`), and docs/model-surface/ratchet checks. Not done: live cloud or model calls against a running AIPlex deployment or live Anvil gateway, and `ruff`/`mypy` (not installed in the build VM).

## 0.6.3 - 2026-12-06

Exhaustive Stateright formal verification suites and three concurrency/lifecycle fixes (`docs/sync.md`, `docs/durability.md`, `docs/graph.md`, `docs/obligations.md`). Added BFS model checks over real production primitives using `stateright = "0.31"`: `LeaseModel` (9,586 states) and `GcWriterModel` (36,447 states) in `branchyard-sync` (`MemoryStore` and manual skewed clocks), plus `LeaseEffectsModel` (556 states) and `DagModel` (1,708 states) in `branchyard` (in-memory SQLite, `Yard`, and `MockHttp` gateway). Fixed three bugs uncovered by model checking: `crates/branchyard-sync/src/gc.rs` now renews `locks/sweep` at half-TTL and aborts with deferral before deleting manifests, sweeping objects, or writing `gc/candidates` and `gc/usage` if the sweep lock expires or is taken over; `crates/branchyard/src/effects/reconcile.rs` and `recover.rs` decouple `reconcile::turn_running` from `leases.turn` generation bumps after recovery takeover and invoke `reconcile::orphans_of` in `recover::lease` and `recover::unowned` so prior-turn `Begun` effects settle to `Unknown` before the next turn starts; `crates/branchyard/src/graph.rs` clears `seen` for re-queued dependents in `advance_with` when an upstream node transitions `Blocked` ↔ `Waiting`, converging multi-hop diamond DAGs in one pass regardless of queue order. Also includes the post-0.6.2 fix in `install.sh` tolerating archive-only `SHA256SUMS` when dist installers are built in parallel. Hermetic: `cargo test -p branchyard-sync --locked --offline` (73 passed, 1 ignored), `cargo test -p branchyard --lib` (802 passed), `durable`/`effects`/`graph`/`delegation` integration suites, `cargo clippy` (`-D warnings`), `rustdoc` (`-D warnings`), and repository hygiene/docs gates. Not done: running the interactive Stateright Explorer UI (`#[ignore]`) or verifying the models against PostgreSQL, real S3/GCS/Azure endpoints, or live model harnesses.

## 0.6.2 - 2026-12-05

Modernized packaging, installer, and first-run setup UX (`docs/distribution.md`, `docs/getting-started.md`, `docs/doctor.md`). `install.sh` now strips trailing slashes on `--base-url`, pre-flights `--runtime` platform support, verifies downloaded `*-installer.sh` scripts against `SHA256SUMS` when present, installs into a staging directory and verifies `--version` on all three binaries before atomically moving them into `$prefix/bin`, and adds `--no-modify-path`, `--verify-attestation`, `--completions` (bash/zsh/fish completions + `by.1` manpage), and `--uninstall` alongside richer `--dry-run`, Homebrew shadowing, and macOS quarantine hints. `by setup` adds `--force` to refresh differing packaged hook/command/skill files in one pass, detects `aiplex` / `AIPLEX_URL` / `AIPLEX_TOKEN` to suggest `aiplex connect <ap> --client branchyard --write`, checks whether `by` is on `PATH` (also added as `host.path` in `by doctor`), and surfaces shell-completion instructions when absent. Release packaging updates `packaging/homebrew/branchyard.rb.in` (`livecheck`, `caveats`, all-three-binary smoke tests), fixes `packaging/release-notes.md.in` archive names, attests `release-extras` artifacts (`SHA256SUMS`, `install.sh`, Python wheel/sdist) on published tags, and adds `.github/workflows/publish-homebrew.yml` (pushing `Formula/branchyard.rb` to `vamsiramakrishnan/homebrew-tap` when `HOMEBREW_TAP_TOKEN` is set) and `.github/workflows/publish-pypi.yml` (OIDC trusted publishing gated on `vars.PUBLISH_PYPI`). Hermetic: `python3 tools/check.py --fast` (76/76 steps), `tests/test_distribution.py` (60/60), `cargo clippy --locked --offline -p branchyard-setup -p branchyard-cli --all-targets -- -D warnings`, `branchyard-setup` (94/94), and `branchyard-cli` (`operations`, `args`, `setup`, `setup_cmd`, `doctor`). Not done: live Homebrew tap or PyPI token upload from GitHub Actions (`HOMEBREW_TAP_TOKEN` and `PUBLISH_PYPI` are unset).

## 0.6.1 - 2026-12-04

The `by map` concurrency test now records each branch arrival in a separate file.
It checks that two branches overlap, that peak concurrency stays at two, and
that all four items complete. A timeout names the item and the condition it
waited for.

`docs/status.md` now records the v0.6.0 release artifacts, the December 3
verification result and the scope of the Branchyard–AIPlex checks.

## 0.6.0 - 2026-12-02

Shared skills, shared agents and graduated trust with AIPlex (`docs/model-gateway.md`,
`docs/skill-registry.md`). A new `aiplex` skill source (`Source::Aiplex`) stages
shared bundles pulled into `.branchyard/aiplex-skills/<name>/` beside built-in,
repository and personal skills, verifying both the control plane's canonical
SHA-256 bundle digest and the engine's BLAKE3 content digest and sealing the
admitted `AiplexSkillMeta` summary in a user-scoped HMAC receipt so worktree edits
cannot forge trust tiers or clear quarantine flags. `[skills]` in `branchyard.toml`
configures `min_trust_tier` (`unverified`, `emerging`, `trusted`, `verified`),
`require_attested` and `allow_unverified_from_owner`. Outside a branch, `by skills
pull`, `publish`, `share` and `fork` manage shared skills across personal, group
and tenant scopes; `by skills list` and `ls` show each skill's trust tier and
withheld reason, `bin/tools search` applies a bounded control-plane trust boost
(at most `1.3x`) to ready `aiplex:` skills, model requests carry `by_skills` and
custom `by_skill_set` tags in `X-AIPlex-Tags`, and turn settlements report
admitted per-turn skill and agent outcomes back to each pull's originating AIPlex
deployment. `AiplexClient` in Rust (`crates/branchyard/src/aiplex_sync.rs`) and
Python (`sdk/python/branchyard_client.py`) adds SkillsPlex and AgentPlex create,
version, share, fork, trust and invoke calls (resolving canonical agent IDs before
connected-agent display names), and `fleet_priors_from_agents` seeds `BetaPriors`
from verified agent trust summaries while pinning quarantined agents to a
pessimistic prior. Hermetic: `crates/branchyard/tests/aiplex_skills_trust.rs`,
`carbon_skills_trust_repros.rs`, `tests/test_aiplex_skills_sdk.py` and
`tools/qualify_aiplex.py` against local mock and `aiplex dev` stacks. Not done:
a live multi-tenant cloud AIPlex deployment with real OIDC/WIF tokens.

AIPlex enterprise model surfaces, multi-window budgets and credential brokering
(`docs/model-gateway.md`). `[models.backends]` supports `api = "genai"` and
`api = "google-businessaicode"` alongside `anthropic` and `openai`, `auth =
"token-proxy"` (loopback `aiplex auth token-proxy` lifecycle) and `key_command`
(deferred until workspace trust is verified), enriched federated turn tokens
carrying `by_dag` and `act.sub`, multi-interval rolling and calendar
`[[models.budget.windows]]` with Partition/precedence enforcement and deduplicated
rolling alerts, OTLP/HTTP telemetry export, and catalog-driven provider and
harness defaults (`catalog/harnesses.toml`). Hermetic and local live qualification:
`crates/branchyard/tests/aiplex_enterprise.rs`, `carbon_adversarial.rs`,
`tests/test_carbon_adversarial.py` and `tools/qualify_aiplex.py` scenarios 1 and 2
against built `by` and `aiplex`. Not done: live cloud calls against Google
Business AI Code, Vertex AI, AWS Bedrock or Azure AI Foundry.

Multi-worktree orchestration, lossless context sidecar and CLI ergonomics. Fixed
diamond and grandchild DAG wakeups, three-sibling `ConflictBetween` scope checks,
`by rig --land --review` parallel review budgets, zero-byte ACP resume prompts,
and process-group cleanup on context offload timeouts. Provisioned turns wire
Straitjacket (`ctx`) with shared git-commondir CAS, worktree-private ledgers
(`CTX_PRIVATE_LEDGERS_ALL=1`), `CTX_WINDOW_FILE` context-pressure telemetry and
`by_dag` ledger tags. Added `by status [--json]`, `by diff --stat [--json]`,
`by ls --active [--status]`, `by delegate --review`, `by doctor` sidecar and
AIPlex checks, and drove `tools/failure_message_ratchet.json` to zero bare
messages. Refreshed the README and `assets/screenshots/` with the console's
Changes, Trajectory and Tools views. Hermetic: crate integration suites and
`tools/readme_screenshots/generate.py` in headless Chromium. Not done: live cloud
model turns across proprietary harness CLIs.

Clients that verify certificates strictly, such as Python 3.13 and later
(`ssl.create_default_context()` sets `VERIFY_X509_STRICT`), now accept the
certificate the egress proxy presents for an inspected host (`docs/egress.md`,
"Inspected hosts"). They refused it with `Missing Authority Key Identifier`:
the certificates the branch's authority signs did not name its key. They now
carry an Authority Key Identifier: the Subject Key Identifier read from the
authority's certificate, which every authority Branchyard makes has. An
authority already kept under `.branchyard/egress/<branch>/` is read as before
and used as it is. Unless its `ca.pem` holds exactly one PEM block and that
block is a certificate of the authority's key with a Subject Key Identifier, as
in the file Branchyard writes, the certificates it signs carry no Authority Key
Identifier, as before.

A database whose write-ahead log has another page size is refused before SQLite
opens the pair (RUSTSEC-2026-0459: SQLite before 3.54.0 can return
uninitialized memory then; the bundled SQLite cannot be upgraded yet because
`sqlx-sqlite`, through the optional `microsandbox` dependency, caps
`libsqlite3-sys`). `branchyard_support::check_wal_pair` runs at every open of
`.branchyard/state.db` (every `by` command, `by doctor`, the hooks' reader),
`.branchyard/sync.db`, the service registry (and the file `BRANCHYARD_REGISTRY`
names) and the server's `state.db` and `sync/*.db`. The check resolves the path
itself, with the system (each directory with `canonicalize`, a link at the
last name by reading it, at most 40), into a plain name (absolute, no `.` or
`..`, no link), checks the log beside that name, and returns it; every open
gives SQLite that name, because SQLite resolves a path differently (it drops
`nope/..` from the text and opens `real.db`, where the system cannot get
through the missing `nope`). Only SQLite, and a file operation beside the
open, is given that name: a store keeps, returns and prints the
path it was given, so a repository whose `.branchyard` or `state.db` is a link
keeps its label and its team memory. A path whose name, as SQLite builds it
element by element, passes its buffer of about 512 bytes while the resolved
name is short (or that needs more than about 200 links in all for SQLite) now
opens, where it failed before the check. A `-wal` of 32 bytes or more whose page size
differs from the database's, or that sits beside a database shorter than 100
bytes, is an error naming both files (where they are, and the path given when
that differs); the remedy is to move both files away or restore a copy you
trust, not to delete the log of a database that has content. A log beside a
missing or empty database is refused too, saying that a log cannot be used
without its database (move the log away to start a new store): it may hold
committed changes. Also
refused: a directory that cannot be resolved or is a file (with advice that
follows the cause, naming the link and its target when the directory came from
a link; a store that creates its directory makes it first, and fails there, as
before, when it cannot), a path that begins with `file:` (SQLite reads it as a URI, not as a path, and
Branchyard gives SQLite paths only; write `./file:x` or an absolute path), the
exact name `:memory:` (SQLite opens an in-memory database for it, not a file;
`BRANCHYARD_REGISTRY=:memory:` fails again, as it did before) and the empty
path, a chain of more than 40 symbolic links or a
loop (SQLite follows about 200), a log that is a symbolic link, and a log, or a
database beside a log, that is not a regular file (a FIFO, a socket, a
directory, a device). The type of a file is read without opening
it, so a FIFO is not opened. A path a refusal shows has
its control characters written as escapes. A file that cannot be read is
reported with its path. A server refuses to start on such a data directory.
Nothing else about the log or database is judged. On Unix the database and
its log are each read through a read-only descriptor the process keeps (up to
two per database; more than one on a file when its name was swapped during the
check or two threads opened it at once), because closing any descriptor on a
file releases every POSIX lock the process holds on it, SQLite's among them,
and the log's name may be a hard link to a database. A later check of a file on
the same device (`st_dev`) releases a descriptor once its file has no name
left, which also releases any lock the process still held on that deleted file.
The advisory is in `deny.toml`'s `ignore` with the reason. Still exposed: the
check and the open are two steps, so whoever can change the files, or a
directory above them, between the two is not stopped; the `microsandbox` SDK
opens a database of its own through the same bundled SQLite, which the check
does not cover; and the check is this advisory's precondition only, not a
validation of the database. Hermetic, and only Unix is built and tested. Not
done: a run against a real SQLite 3.54 or the advisory's published exploit.

Beside an AIPlex backend, a plain backend is sent only what a route names for
it (amendment 1.1 of the AIPlex integration contract; `docs/model-gateway.md`,
"The route rule"). In a configuration with a backend that has
`control_plane = "aiplex"`, on either API: the gateway serves only the listed
routes (`POST /v1/messages`, `POST /v1/messages/count_tokens`, `GET /v1/models`;
`POST /v1/chat/completions`, `POST /v1/responses`, `GET /v1/models`) for both
kinds of backend, any other path or method `403`; a model no route takes, and a
request on those routes that names no model, go to the request's API's AIPlex
backends, else `404`, never to a plain backend; `GET /v1/models` is answered as
before, and a `GET` with a body is `400`; a route that names AIPlex backends
matches a model's name in any letter case and with white space around it, and a
`model` that is only white space names no model; the pass-through path
`/backends/NAME/...` answers `404` for every name. An AIPlex backend no route
names is no longer refused beside a plain backend of its API. A server's
warnings, `by doctor`'s new `models.routes` row, `by config validate` (`note`
lines, `notes` in `--json`, exit status unchanged) and a warning on each local
turn's branch note an AIPlex route behind a plain route that covers its pattern
for an API both take, a generic backend and a plain backend no route names. Who
is affected: a configuration with both kinds of backend that relied on a plain
backend taking what no route named. The remedy is one route, written last:
`model = "*"` naming the plain backend. A configuration without an AIPlex
backend is unchanged. Hermetic. Not done: a live run of the new rule.

Admin compute console (`docs/admin-console.md`). The server serves `/admin`, a
page for operators, with `GET /v1/admin/compute` (`admin`) reading each execution
preset as compute (platform, isolation, network, image, the live workers whose
labels can claim it, and `ready`, `no_worker` or `provider_not_allowed`) and
`POST /v1/admin/compute/plan` (`admin`) returning, for a GCE VM (process, gVisor
or Microsandbox) or a GKE Agent Sandbox pool (gVisor or Kata), the setup helper's
plan and apply commands, the `compute:ID` worker label and the preset to add. The
routes run no helper and contact no cloud. `--admin-listen ADDR` (`admin_listen`)
serves the console on its own listener and takes it off the main one. Each
provider describes its own compute through the public `Provider::compute()`
(`RunsOn`, `Isolation`, network, namespace). `branchyard-server token new` without
`--scopes` now gives `read,run,merge`: ask for `admin` by name. Credentials
already in a configuration are unchanged. `by run --remote --env ID` (and `by fan`)
runs a task on an execution preset: a task request's new `preset` field, resolved
for the caller at admission and again when the worker runs it, with the preset's
provider, secrets, labels and model; `provider`, `provision` and `command` beside it
are refused. Hermetic. Not done: a plan applied
from the console's output, and choosing a native preset from `by run --remote`.

Observability phase 2 (`docs/observability.md`). A turn is traced live: the
engine's recorder opens a `turn` span at the prompt and closes it at the turn's
end, with the OpenTelemetry GenAI attributes (`gen_ai.operation.name`,
`gen_ai.agent.name`, `gen_ai.request.model`, `gen_ai.usage.input_tokens` and
`output_tokens`, `error.type`), and under it `tool` spans carrying the bounded,
scrubbed tool target (never an input), `permission wait`, `steer` and `stall`
spans; a branch's `spawn`, `apply_graph` and `delegate` are `delegation` spans
that the children's turns run under, whichever thread they run on. The
after-the-fact spans from the event log stay as the fallback for a turn the
engine did not trace live, and a turn is never traced by both. `by trace BRANCH
[--subtree] [--json | --otlp FILE | --endpoint URL]` rebuilds a branch's
trajectory from its log as an OTLP trace, with ids derived from the log (the
same log, the same trace), for Jaeger or Tempo. The engine's own work has spans
too: sandbox provider actions with the provider kind, hot git operations
(`worktree_add`, `commit`, `merge`, `rebase`, `push`), connector token requests,
the messaging pipeline's observe stage under the message's `traceparent`, and,
with `BRANCHYARD_TRACE_STORE=1`, one span per store call inside a trace. Two
metric families, `branchyard_sandbox_action_duration_seconds` and
`branchyard_git_operation_duration_seconds`; no existing name moved. With
telemetry off no span is built (tested with a counting subscriber). A delegated
child's harness now gets the `TRACEPARENT` of its delegation when spans are
exported. Hermetic: the fake ACP agent, `FakeProvider`, in-memory capture and a
loopback collector. Not done: a real collector, Jaeger or Tempo; spans for the
Substrate provider's actions; a live span for a connector call ingested after
its turn ended; `by trace --remote`.

Mounted, not chosen (skill registry, slice R2): where the harness reads the
tool tree where the engine writes it (a local harness, Microsandbox) or links
the shared tool store, a turn stages every ready skill, chosen or not: every
built-in skill the policy allows (`Provisioning::allowed_skills`, set by the
server from the policy), the repository's trusted set and the person's own
folder. `INDEX.md` names only the chosen skills and counts the rest in its
overflow line (`- ...N more: bin/tools search WORDS`), so an unchosen skill
costs a directory entry and one number and `tools search` finds it; the
harness's own skills directory links the chosen skills only. A container,
Substrate and a recipe machine, which copy the home in, stay chosen-only. The
manifest's `skill_digests` became `mounted` (read under either name): every
mounted skill with its digest and, for a `repository:` or `user:` entry, its
source; a mounted repository or user skill that is gone or hashes to another
digest fails the turn `bundle_mismatch` by name. What a turn did with its
skills is recorded: `tools search` and `tools show` note one JSON line each in
the home's `.branchyard/turn/skills.jsonl` (the term count and the ids found,
never the query's words), the engine ingests it when the harness exits as
`skill` events with the manifest's digests, and a script run under a staged
skill's `scripts/` is an event of its own; `by log` shows them, and three
metrics count them (`branchyard_skill_searches_total`,
`branchyard_skill_opens_total`, `branchyard_skill_search_unopened_total`). New
commands: `by skills list [--source S] [--state S]`, `by skills search
WORDS... [--plain] [--limit N]` (the turn's own ranker over the tree a turn
here would mount), `by skills show ID [--references]`, `by skills index --out
DIR [--skill NAME]...` (that tree, for `tools/skill_eval.py rank --tree`) and
`by skills usage [--since WINDOW]`; an unknown id is `unknown_skill` (exit 2).
See [skill registry](docs/skill-registry.md) and [tools model, section
3](docs/tools-model.md#3-context-a-mounted-tool-tree-searched-not-pasted).

The ranker in a turn's tool tree (`bin/tools search`) indexes a reference by
what it says: the words of its name without English function words (the slug
`cut-a-release-with-the-release-script-then-tag` no longer matches a prompt's
`a`, `with`, `the` and `then` four times each), and its provenance lines
(`Source:`, `License:`, a memory's `Approved by` and `Evidence:`) are not
indexed. The 1.5 factor is now on every tool over a reference of equal match
(`TOOL`), with the factor on a chosen tool over a mounted one (`CHOSEN`) at
1.0 as measured; a tool the index's overflow line only counts is mounted, not
chosen. Hermetic result, 7 November 2026 (`tools/skill_eval.py rank`, no
model): every scenario ranks exactly as before over its own tree; with every
memory bundle in one tree, top-3 95.7% to 98.6% and MRR 0.798 to 0.825, five of
the six scenarios M1 found lower are back where they were; with only
`find-tools` chosen and everything else mounted the ranks are the all-chosen
tree's. `rank --chosen NAME,NAME` and a scenario's `mounted = "ready"` measure
that tree. See [ranking without a model](docs/skill-eval.md#ranking-without-a-model).

Memory observations and deterministic consolidation (`docs/memory.md`, slices
M2 and M3). At every turn's end the engine that ran it derives small typed
observations from the turn's events alone (a correction sent after the task, a
review or pull-request comment with its author and whether they are a member,
a failed check with the tail of its output, a denied tool, a goal's missing
items, a judge's reasons, a rejected plan, an escalation, the branch's outcome,
a shell command repeated in one turn), scrubs them with the harness log's
scrubber extended to free text (every exact secret value the turn was given,
in its base64 and URL-encoded forms too, then the secret shapes, URL queries
and non-member emails; one that is more than a quarter secrets is dropped with
a warning) and stores them once per turn under a key that holds the tenant,
the private subject, the branch, its incarnation, the turn and the text
(`memory_observations`; `by_` on PostgreSQL). `by memory consolidate` (and a
server's dispatcher on the `memory.consolidate` cron) clusters a scope's unread
observations by normalized text and overlap, records a cluster that matches an
existing row as evidence (a rejected row stays rejected), proposes a cluster of
two or more corrections, failed checks or repeated commands verbatim as a
`proposed` memory row, sends a short repository-wide one to the knowledge store
as `Proposed` with the new source `consolidation`, and commits everything with a
compare-and-swap on the scope's watermark in one transaction, so two
consolidations of one scope never duplicate a row (the loser records
`lost_race`); each branch read records `memory consolidated`. `by memory list
--status`, `show ID [--evidence]`, `review`, `approve`, `reject`, `edit ID`,
`promote`, `forget` and `runs` work on the rows locally and with `--remote`;
`approve` writes the row into its bundle through the M1 writer (the team's under
`.agents/skills/`, yours in your skills folder), a person's row is theirs alone,
and on a server the team's decisions need `admin` or a name in the server's
`memory.approvers`. `[memory]` in `branchyard.toml` and `memory` in the server's
configuration carry `capture`, `external_authors`, `members`, `consolidate`,
`keep_observations_days`, `max_candidates` and `approvers`. New routes under
`/v1/repos/{repo}/memory`, `branchyard_client::memory_api`, the Python `Repo`'s
`memories`, `memory`, `memory_evidence`, `approve_memory`, `reject_memory`,
`edit_memory`, `promote_memory`, `forget_memory`, `consolidate_memory` and
`memory_runs`, `Activity::Memory`, `Yard::observe_turn`, `observations`,
`memory_records`, `memory_record`, `memory_evidence`, `approve_memory`,
`reject_memory`, `edit_memory_record`, `promote_memory`, `forget_memory`,
`merge_memory`, `consolidate_memory`, `memory_runs`, `memory_scopes_due`,
`use_memory`. Hermetic, 8 November 2026: the fake ACP agent, SQLite, and the
PostgreSQL conformance cases `memory_observations` and `memory_rows`, run on a
local PostgreSQL 16 and in CI's postgres job. Not done: a live run; the
model-driven distiller (M5);
publication through the server registry (M4), so a person's row is approved
locally only; `branchyard::rank`, for which clustering uses a token-overlap
stand-in; the console's Memory section.

Four workflow skills for a session that runs Branchyard as the person or
meta-harness (not for a spawned leaf), in the `workflows` topic: `fan-judge`
(when to fan out, harness choice, a result contract, `by fan`, `by compare`,
`by judge`, picking and merging, per-attempt budgets), `pr-feedback-loop`
(candidate, `by review`, `by pr`, `by pr --watch`, stacks with `--base`, merge
readiness), `budgeted-explore` (budget, turn and time limits, read-only
access, `by map --total-usd`, stop rules, reading cost, usage and telemetry) and
`issue-pr` (`by issue`, `by run --issue`, tracker credentials, the link in the
pull request). Each `SKILL.md` is a short loop with the detail in `references/`.
`capabilities.json` entries may carry `keywords`, which `tools/artifact_assets.py`
writes into the `SKILL.md` frontmatter (single words, refused otherwise) and the
search weights three times. The `by` commands and flags the skills and their
references name are scanned by `cargo test -p branchyard-cli --bin by
operations`; each `SKILL.md` has a `skill:NAME` cap in the model-surface budget
(no existing cap changed). `evals/skills/scenarios/workflows.toml` adds 17
scenarios and `distractors.toml` three. Hermetic result, 7 November 2026
(`tools/skill_eval.py rank`, no model): top-3 100% (65 of 65 expected ids) and MRR
0.833, against 98% (47 of 48) and 0.800 at the parent; the 17 new scenarios are
17 of 17 in the top three; no existing scenario ranks lower, with `claim-verify`
given two keywords so that its miss (`claim-verify-numbers`) is rank 1 and not 12.
Not done: a live run.

Memory as a reviewed skill (`docs/memory.md`, slice M1). `by memory add --title
T --body-file F [--kind rule|procedure|fact|pitfall] [--path GLOB]... [--topic T]`
writes one memory as `references/<slug>.md` in the bundle `memory-<topic>/`
under `.agents/skills/` of the checkout, with a `SKILL.md` (one line per
memory, grouped by kind, under 4,096 characters) and a `memory.json` the writer
rewrites deterministically: the same approved set gives the same bytes and the
same digest, and a topic over the skill limits is split into `memory-<topic>-2`
and on, the first bundle saying so. Commit the bundle and open the pull
request; turns find it, as any repository skill, after `by skills trust`. With
`--mine` the memory goes to your own skills folder, approved by you at once.
`by memory list | show | edit | remove | export` read and rewrite the same
files; `add`, `edit` and `remove` are refused inside a harness (`denied`;
advisory locally), and `--remote` is refused. `by knowledge distill` now
writes each correction longer than an entry's 600 characters, whole, as a
draft under `.branchyard/memory-drafts/<slug>.md` (`Distilled::drafts`,
`draft_files`), and `by memory add --from DRAFT` adds it. New engine errors
`unknown_memory` and `invalid_memory` (exit 2). `Yard::memories`,
`Yard::add_memory`, `branchyard::memory`.

Your own skills: the local `user` source of the skill registry
(`docs/skill-registry.md`). `by skills add PATH [--name N]` copies a skill
directory into `~/.config/branchyard/skills/`, `by skills remove NAME` deletes
one, and `by skills ls` lists the folder with any directory withheld by name.
A branch `by run`, `fan`, `map` or `rig run` creates outside any branch reads
the folder again each turn (`TaskOptions::user_skills`, inherited by forks,
reincarnations and children), stages it under `user/<name>/` beside the
repository's skills, lists it in the Custom topic as `user:<name>` and records
each digest in `provisioned.skills`, with `user_withheld` naming what the
folder holds and the turn did not stage. A staged repository skill shadows a
user skill of its name; a built-in's name stays reserved. The skill record's
`Layer` is now `Source` (`repository`, `built_in`, `user`); the field still
serializes as `layer`, and recorded set digests are unchanged. The eval gains
`evals/skills/scenarios/memory.toml` (five scenarios), `home_files`, the
runner's trust step and `rank --mount own|all`; hermetic result, 7 November
2026: the memory scenarios in the top three 5 of 5 times over the trees their
repositories would mount, and no existing scenario moved. See
[memory](docs/memory.md), [your own skills](docs/knowledge-skills.md#your-own-skills)
and [skill-eval](docs/skill-eval.md#ranking-without-a-model).

A skill's references are searchable. In a turn's tool tree, `bin/tools search`
ranks each `references/*.md` of a staged skill as a document of its own
(`SKILL/references/FILE.md`: the skill's and the file's name, the first heading
and the content words of the body), so a search lands on one paragraph of a
skill without the model reading the skill, and `bin/tools show
pptx/references/layouts.md` prints that file alone. A reference adds nothing to
the corpus statistics, so the tools keep their order among themselves. A tool
`INDEX.md` lists (chosen for the turn) scores 1.5 times one it does not, and a
reference is scored on its words alone; `--plain` ranks by BM25 alone and
`--kind reference` narrows to references. Frontmatter `keywords` are indexed.
Ids are `[kind:][source:]name[/references/FILE.md]`. `python3
tools/skill_eval.py rank` ranks every eval scenario's prompt through the script
over a tool tree without a model (top-1, top-3, mean reciprocal rank), and
`expect_skills` may name a reference; seven reference scenarios were added.
Hermetic result, 7 November 2026: top-3 98% and MRR 0.800 over 48 expected
ids, against 98% and 0.779 over 41 at the commit before; the references rank
in the top three 7 of 7 times.

The delegate skill is now a small core plus reference files. `SKILL.md` fell
from 38,969 to about 7,500 bytes, and a spawning branch's instructions from
42,875 to 11,682 characters (`spawning-branch` cap 44,500 to 12,500). The rest of
the guidance moved word for word into 14 files under
`plugins/branchyard/skills/delegate/references/`, each opening with a
`Read when:` line, and a table in the core names the file for each need. They
are installed beside the skill (plugin directory, `by init plugin`, the
standalone zip), and a turn with helpers finds them in its tool tree at
`helpers/delegate/references/`.

The console reviews a branch's diff. A **Changes** page (`#/changes/<repo>/<branch>`,
linked from the board row, the branch page and the Trajectory page) shows the
candidate against its base file by file, with a path filter, line numbers on
both sides, viewed boxes, and `j`/`k` for files, `n`/`p` for hunks and `c` to
comment. Select lines (click, drag, Shift-click or the arrow keys), write a
multiline comment, collect comments in a tray and send them as one review,
as the next turn or steered into the running turn: the branch receives one
prompt in `by review`'s format that names each file and line and quotes the
code, and the comments are recorded on its log like `by review`'s. Sent
comments show inline and are marked addressed when a later candidate changes
their lines. New routes `GET …/branches/{b}/changes`, `GET …/branches/{b}/reviews`
and `POST …/branches/{b}/reviews` (read, read and run scope; `409
stale_candidate` when the branch moved), `Branch::changes` and `Branch::reviews`
in the SDK, `Repo::changes`, `reviews` and `review` in the Rust client and
`Repo.changes`, `reviews` and `review` in the Python one. See
[Changes and review](docs/companion.md#changes-and-review).

Stacked pull requests. `by run --base BRANCH` (and `by fan --base BRANCH`) with the name of a branch starts the new branch on that branch's candidate and records the stack. `by pr` on it opens its pull request against the parent's pull request head and lists the stack in the body; once the parent's pull request has merged, `by pr` and `by pr --watch` rebase the child onto the branch it merged into (only its own commits are replayed, so a squash merge works), push it over its old head if the remote branch is still where `by pr` left it, and retarget its pull request with `gh pr edit --base`. A conflict is recorded (`restack_blocked`) and reported, never forced. `by show` shows the stack. New events `stacked`, `restacked` and `restack_blocked`; see [stacked pull requests](docs/pull-requests.md#stacked-pull-requests). Tested with a fake `gh` and real repositories; not run against GitHub.

Starting from an issue on a server. `by issue REF` shows what `by run --issue REF` would start from. `TaskRequest.issue` and `StartSessionRequest.issue` take the same references; the server resolves them by running `by issue --json` with its own `gh` login and tracker credentials, and refuses an unreachable one with `issue_unavailable` and a `next:` step. `GET /v1/repos/{repo}/issue` and `GET /v1/workspaces/{id}/issue` preview it, the console's new-session form gets "Start from an issue" (look up, see the title, start), and the Rust and Python clients gain `issue` calls. See [starting from an issue on a server](docs/pull-requests.md#by-issue-and-starting-from-an-issue-on-a-server).

A tool call in a branch's event log now says what it acted on. `tool_started` carries an optional `target`: the file a call read or changed (relative to the worktree, `tools/...` for the mounted tool tree, and only the last component of any other absolute path), the first 120 characters of a shell command with secrets replaced by `[redacted]`, the server and tool of an MCP call, or the skill a harness's own skill tool opened. Never a file's content or a call's full arguments. Claude Code, Codex, ACP agents (Gemini CLI, Qwen Code, OpenCode, Antigravity over ACP and the others, where the call's input or location names it), Amp and Pi report it; a harness that reports no input leaves it out, as do older logs, and the timeline stays content-free. `by log` prints it after the tool name, and `by log --json` and `schema/contract.json` carry it. See [tool call targets](docs/harness-integration.md#tool-call-targets).

`by run`, `fan`, `map`, `send`, `fork` and `reincarnate` take `--skill NAME` (repeatable) to stage only the chosen built-in skills and the skills they need; an unknown name is refused with the built-in skills listed. `by run --delegate` takes `--helpers ID,ID` for the harnesses its children may run, where before only the harness's own profile could be allowed to a branch you started.

The skill-discovery eval (`tools/skill_eval.py`) uses all of it: it reads targets, passes each scenario's skills and helpers, and generates the binary input files 13 scenarios name (docx, xlsx, pptx, pdf, deterministic, with the artifact toolkit's libraries) so 8 of them have file checks. The fake ACP agent reports `SH` lines as tool calls and has a `READ` directive. See [skill-eval](docs/skill-eval.md).

## 0.5.0 - 2026-11-07

A harness's own permissions and Branchyard's policy now compose: a Branchyard
approval never overrides a native denial, and a native approval never bypasses
a restriction of the branch's policy. A run whose policy restricts anything
starts only on a profile that keeps both rules where it runs, and is refused
with `unsupported` (detail `unbound_policy`, 422 from the server) otherwise.
`by` names `--isolated` when a home Branchyard prepares would keep the policy,
`--allow-unapproved-tools` to let the harness's permissions decide, and another
profile. A branch remembers the opt-out for its sends, forks and children. Claude Code's stream-json profile keeps both rules anywhere: a
`PreToolUse` hook sends every call to Branchyard, so an allow rule in the user's
or the repository's settings no longer approves on its own, and the session must
report `--permission-mode default`. Codex's app-server profile, Gemini CLI and
Qwen Code keep them in a private home: Codex gets a permission profile with a
deny entry, so an approved command is not run again outside its sandbox, and an
untrusted working tree; Gemini CLI and Qwen Code get `--approval-mode default`
and a rule file that asks about every call, and a session in another mode is
refused. Other profiles are refused under a restricting policy until a mechanism
is verified for them. Branchyard no longer writes
`/etc/claude-code/managed-settings.json` in a sandbox, which replaced an image
administrator's file. Over `antigravity-acp`, a private home now gets `ask` rules in the project file `agy acp` reads and `toolPermission: request-review`, so commands, file writes, edits and reads reach Branchyard; the `permissions` lists Branchyard's docs named for it are read only headless. Antigravity's ACP profile still cannot keep a restricting policy, since web search, scheduling and subagents run without asking. Claude Code takes `--effort` as `CLAUDE_CODE_EFFORT_LEVEL`.
Reported by @arsenyspb in
[#62](https://github.com/vamsiramakrishnan/branchyard/issues/62); the details
are in [composing with a harness's own permissions](docs/harness-integration.md#composing-with-a-harnesss-own-permissions).

Observability is rebuilt on the standard Rust stack: `tracing`,
`opentelemetry`, `opentelemetry_sdk`, `opentelemetry-otlp` and
`tracing-opentelemetry`, set up for every binary by the new
`branchyard-telemetry` crate. The hand-written span model, `traceparent` parser
and OTLP encoder are gone. Traces and metrics are configured by the standard
`OTEL_*` variables and exported over OTLP (HTTP with protobuf or JSON bodies,
or gRPC) from `by serve`, `by worker` and now any local `by` command, and only
when an endpoint is set. `GET /metrics` keeps every existing name and label and
gains HTTP request rate and duration by route template, refusals by error code,
operation duration, turns in flight, first-event latency and stalls, tool and
connector call durations, and the GenAI client metrics `gen_ai.client.operation.duration`
and `gen_ai.client.token.usage`. Setting `OTEL_EXPORTER_OTLP_ENDPOINT` for a
harness's own telemetry now also makes a `by` that inherits it export; see
[observability](docs/observability.md#configuration).

A message between siblings can now carry a deadline: `by message --deadline 10m`
(or `branchyard.message(..., deadline=600)`, or `deadline_ms` in the server's
`POST .../message` body and the Rust and Python clients; the MCP tool leaves it
out to stay within a leaf's tool-list cap). A message still pending when the
recipient's next turn starts after its deadline is not given to the turn: it
counts delivered, and a warning naming its id goes on the recipient's log. A
sibling with 32 undelivered peer messages now refuses another with `denied`,
naming the count and the limit.

`branchyard.toml` can now declare kinds of message siblings may send each other:
`[[messaging.kinds]]` with a `name`, an optional `schema_version` and
`description`, and an inline JSON Schema table (`[messaging.kinds.schema]`)
that a message's `--payload` must match. A yard registers them when it is opened
with its configuration, with the refusals `Yard::register_kind` makes; a bad
kind is a configuration error naming it. `by kinds [--json]` lists the built-in
and configured kinds.

`ask` takes an idempotency key like `message` does: `by ask --key KEY`, the MCP
`ask` tool's `key`, `branchyard.ask(key=)`, `key` in the server's `POST .../ask`
body and the Rust and Python clients. Asking again with the same key returns the
first question (and its answer once there is one) instead of asking twice; the
same key with other text is refused. `report`, `escalate` and `answer` do not
take a key.

A message and its entries on the sender's and the recipient's event logs are now
written in one transaction, on SQLite and on PostgreSQL, as a handoff's already
were: a failure writing either leaves neither, so no crash leaves a message that
no log names.

Connectors, skills and helpers are now one tools model: each passes through the
same states (available, allowed, ready, chosen, mounted), with one owner for
each. Tool policy lives in the store by tenant, group and person
(`GET/PUT/DELETE /v1/admin/policies`, and `GET/PUT /v1/me/policy` for a
person's own narrower choice), and a session's tools are one start field,
`tools`, checked against one catalogue (`GET /v1/tools`) with workspace defaults.
A turn mounts one searched tool tree instead of copying every skill into its
sandbox, and Branchyard's own MCP surface follows the grant. A turn's manifest
is pinned by digest and a worker holds a turn to the policy it was admitted
under. Connector calls from a sandbox go through a credential proxy inside it,
which fetches each turn's token from the server with a per-turn secret, and
egress is enforced. On Google Cloud, gateway tokens can be signed with Cloud KMS,
people can sign in through IAP or a federated OIDC issuer with their groups, and
the store can reach PostgreSQL over TLS with IAM tokens (AlloyDB). The console
gains a Tools page and one Tools control in the composer. See
[tools](docs/tools-model.md).

Harness images and launch time. `by images build` builds a toolchain image with
the harness CLIs preinstalled at pinned versions and labelled with what it holds,
installing Git when the base lacks it; `by images pin REF@DIGEST` makes a
digest-pinned image a provider's default, and the router reads what an image
holds from its labels. `by harnesses update ID --qualify` installs a release in a
private prefix, checks it, and pins it only on a pass; with `--with-model` only
this run's record counts. Every turn now records its startup phases by provider
and path, `by startup report` gives their p50 and p95, and GKE sandboxes can be
pre-booted in a warm pool. See [toolchain images](docs/images.md) and
[providers](docs/providers.md).

The console's board is drawn from each branch's timeline and kept current from
the event stream, instead of re-reading events. A new Trajectory page
(`#/trajectory/<repo>/<branch>`) shows what one agent did, step by step: a
zoomable waterfall of turns, startup phases, tool calls, permission waits,
steers, stalls and delegations, nested lanes for the helpers it delegated to
with a side-by-side comparison of siblings or `by fan` attempts, and a step's
content read only when it is opened. The timeline gained each turn's `seq`,
`startup`, `tokens` and `marks`, and the session's `session_tokens`, all without
content. See [Trajectory](docs/companion.md#trajectory).

Harness-to-harness messages go through one messaging layer: an envelope, a
registry of message kinds with JSON Schema payloads, and a pipeline of stages
(authorize, validate, persist, observe, deliver) that `ask`, `answer`,
`report`, `escalate` and peer handoffs now use, with unchanged output. Sibling
branches can message each other with a registered kind (`by message`, the MCP
`message` tool, `POST .../branches/{b}/message`, `Repo::message`,
`branchyard.message`), delivered at the recipient's next turn, idempotent under
a key and carrying the sender's trace. The store gains the additive `meta` and
`idempotency_key` message columns, which a store from before them gets when it
is opened. A session-start hook reads an unread message that carries them. See
[messaging](docs/messaging.md).

The release's checksum file no longer lists the per-job reports the release host
removes, so every name in it matches a published asset.

## 0.4.0 - 2026-11-02

A running branch reports engine liveness, and `by obligations` lists unresolved
work across branches. Recovered turns read the effect ledger before retrying
outside actions; failed calls are reported as failures rather than proof that
nothing happened. Calls from an earlier turn remain visible while a later turn
runs. Durable timers pace effect lookups using the store clock, and irreversible
calls without a lookup require a decision even when policy would allow them.
Shutdown stops active turns cleanly within its grace period. Rewinding across a
changed lockfile runs setup again, and the engine checks branch records against
their event logs.

The console shows clearer costs and decision actions. A documentation site is
built from the repository guides.

`by compute gce --service-account EMAIL` creates the worker with the
`cloud-platform` access scope, so harnesses on it reach Vertex AI, `gs://` and
Cloud KMS as that account, within its IAM roles. Workers previously got no
scopes, and their metadata server gave no usable token. `--scopes` takes a
comma-separated list or `none`. A worker made with an account by 0.4.0 or
earlier, which has no scopes, is reused as it is, and the result's
`access_scopes_note` says that its account cannot reach those services and how
to get a worker that can.

Every surface now places a branch with one table: its `stage` in branch JSON (`{"lane", "reason"}`, [what a branch needs from you](docs/concepts.md#what-a-branch-needs-from-you)). The console's lanes, `GET …/decisions`, the hook lines, the status line and bare `by` read it, so they agree. A branch waiting on its children now sits in Running, not Done. A delegated child that settled while its parent still runs or waits sits in Running too, and the console says "its parent decides". Bare `by` points at the first branch that needs you, a failed one before a ready one. A workspace session whose plan waits for approval no longer reads as failed.

`GET …/decisions` lists a branch whose plan waits for approval as a new `plan` decision (`waits: agent`) and a blocked branch as a `stop`, lists each branch at most once, and no longer lists a question from a branch whose turn ended or a settled child whose parent still works. The console's deck shows a plan card that opens the branch. An older Rust client's `decisions()` cannot parse the `plan` kind; Python and the console read kinds as strings.

The hook lines name a branch whose turn is parked on an approval, with `by approvals allow ID` and `by approvals deny ID`, and a running branch whose harness went silent past its stall window, with `by log NAME -f`. The status line and bare `by` count the first as asking and show a `stalled` count for the second.

An event a bot caused no longer fires a new event trigger by default. Each
source says when its event is a bot's: a GitHub App or `[bot]` account (never
a check suite), a Slack `bot_id` or `bot_message`, a Linear actor that is not a
user, a generic body's `"bot": true`, an email with `Auto-Submitted` other than
`no`; the event carries `bot`. A new event trigger is stored with
`conditions.bots: deny` unless it gives `--if bots=allow`, and a bot named in
`--if author=` still fires; a skipped bot event is a `skipped_condition` run
with the reason. Triggers created before this release have no `bots` and keep
allowing bots, and `by trigger list` and `show` print the value each acts on.
The bot fields are read as each source documents them; no live delivery has
confirmed them. The task a trigger's run starts records the trigger, the run
and who caused the event (`Task.trigger`, the `trigger` line of
`by task show`), and keeps it after the trigger is removed.

A trigger can observe before it fires. `by trigger add … --observe` (or
`"mode": "observe"` in a `TriggerSpec`) records each run that would fire as
`observed`, with the task it would have started, and starts nothing: no task,
no send, and none of the lifecycle of a branch it delivers to. Read the record
with `by trigger runs NAME --state observed` (`GET /v1/triggers/{t}/runs?state=`),
then let it fire with `by trigger mode NAME fire` (`POST /v1/triggers/{t}/mode`),
or from the console's **Observe only** toggle. An event observed stays observed
when redelivered after the switch. The default is `fire`. A server older than
this release cannot read a trigger stored with `mode: observe`; upgrade every
server on a shared database first. `Client::trigger_runs` takes a state.

The note a branch's next turn starts with after its engine stopped mid-turn (`<branchyard-recovered>`) now also says that an action the branch took outside its worktree before then (a push, a pull request, a comment, a message) may already have happened, and to check before repeating it. Connector calls were already recorded in the effect ledger; a command the agent ran from its own shell was not.

A server runs a request that continues existing work ahead of new work. A
send to an existing branch (`POST .../branches/{b}/send`), a plan's approval
or rejection, and a console session send are follow-ups: they are claimed
before every queued launch whatever its priority, and each process keeps one
slot beyond `--max-running` for them. A tenant at its `max_running` still
admits one follow-up while it has none unfinished. Previously such a send
waited behind every queued trigger-fired task, then for a running turn to
end, and a tenant that triggers had filled refused it with `429
quota_exceeded`. A trigger's send, a merge, an integration and a check stay
normal work, and a process now runs up to `max_running + 2` operations: one
follow-up and one console cancel or steer beyond the limit.

A branch nobody delegated (a root started with delegation, or a fork of one) can now `ask` and `escalate`, and its message goes to the person, `@person`. Its question keeps it in Needs you, with stage `question`, until someone answers it, also after its turn ends. `Yard::inbox` lists the person's messages and `Yard::answer` answers one. An answer to a branch whose turn ended does not start a turn; the branch gets it at the start of its next turn.

A root's `report-status blocked` or `failure` is now escalated to the person. Before, it was only recorded.

A fork's question or escalation now goes to the person. Before, it went to the branch it was forked from, which could not answer it.

The person answers with `by answer ID "TEXT"` and reads with `by inbox` (which marks an answered question `[answered]`, and with `--unread`, or `unread=True` in Python, lists only those still waiting), outside a harness and without `--as`; in the console's Needs you, which labels the box "Answer"; through `GET /v1/repos/{repo}/inbox` and `POST /v1/repos/{repo}/answer`; or with `Repo::person_inbox` and `Repo::answer_message` in the Rust client and `Repo.person_inbox()` and `Repo.answer_message()` in Python. When the asker's turn has ended, `by answer` and the console say it reads the answer at its next turn and how to start one (`by send NAME "<prompt>"`). Hook lines and notices put such a question to you (`- root asks you #12: "…". Answer: by answer 12 "TEXT"`). Inside a harness started without delegation, `by` still refuses, and the refusal now says how to start a branch that can use it (`by run --delegate`, or a trigger request's `delegation`).

`GET /v1/problems` lists what background work could not do that a person
can act on: a trigger that paused itself after `pause_after_failures` failed
runs in a row, a queued operation that requires labels no live worker
carries once it has waited `unclaimable_after`, a webhook whose last three
delivery attempts failed (every retry counts), a push subscription whose
last three sends failed, and an effect the latest recovery pass left
`unknown`. Each entry has `kind`, `key`, `what`, `since_ms`, `failures`
where counted, `error` and `next`, the one thing to do; a healthy server
lists nothing. A caller sees its tenant's push entries, its tenant's
trigger and operation entries on the repositories it may reach, and the
effect entries of those repositories, `admin` or not: `admin` never
crosses tenants, since a credential without `scopes` holds it. Webhook
entries, which are operator configuration, are seen only by an `admin`
that may reach the webhook's repository. Trigger and operation entries are derived from the shared store
and survive a restart; webhook, push and effect entries are what the
server process saw, start empty when it restarts, and come back after the
next failures. A push entry never shows the subscription's endpoint, and a
push send's error no longer carries it either. `Client::problems` and the
Python SDK's `Client.problems` read it, and the console's home page lists
the entries above its tiles, each with its error and the one thing to do,
and shows no strip when there are none. Previously a paused trigger showed
only in `GET /v1/triggers`, an unclaimable operation only when read by its
ID, a failing webhook or push only in the server's log, and an unknown
effect only in the effect ledger without its reason. `/healthz` is
unchanged. `by doctor` with a configured server adds a `server.problems`
row: `ok` when the server lists nothing, a warning with the count, the
oldest entry's `what` and `error` and its `next` as the fix when it lists
something, and a warning to upgrade a server that answers `404` for the
route.

Native container and GKE Agent Sandbox providers copy each turn's worktree and
private home into an owned allocation, enforce immutable image/runtime and
resource settings, and return files before whole-allocation cleanup. Container
defaults to gVisor; managed GKE also supports Kata Cloud Hypervisor MicroVMs.
The CLI exposes explicit runtime, network and Kubernetes target options. Server
and console access requires operator execution presets for the new providers.

GCE setup can install a pinned complete gVisor runtime. Microsandbox uses a
patched runtime that corrects the low-memory guest RAM layout; release delivery
verifies its archive, executable, firmware and provenance. Checkpoints bind to
their runtime identity and refuse incompatible or legacy references without
deleting them. Copied worktree return failures now fail ordinary coding turns,
and failed native cleanup remains registered for retry.

The Rust client resumes a response read interrupted by an operating-system
signal, keeping the same connection and request. Waiting for the first byte
previously returned a transport error. Timeouts and closed connections still
follow their existing error and retry rules.

The Rust client (`branchyard-client`, and the `by` hooks and CLI that use it) keeps its HTTP/1.1 connections alive: a request reuses an idle connection to the same server when its response left the connection open and its body was read to the end, instead of opening a new TCP and TLS connection for every request. A `GET` or `HEAD` that finds a connection the server had closed is sent once more on a new one; no other request is sent again because of a closed connection (a `POST` is still resent with its idempotency key, as before).

Four corrections from the 1 November qualification of the ACP harnesses.
DeepSeek Harness and Hermes run a benign shell command without asking their
client, so their profiles now say so (`tool_approvals` carries the caveat in
the compatibility matrix), the qualification runner records the permission
scenarios as declared for them, interrupts a running tool on the harness's
own word that it started rather than waiting for a request that never comes,
and fails `permission_allowed` where a harness that routes approvals let the
command run unasked. Provisioning projects the branch's policy into each
harness's own setting: `DSH_PERMISSION_MODE=read-only` for dsh unless the
policy allows the shell outright, and an `approvals.deny: ["*"]` rule in a
managed block of Hermes's `config.yaml` (a shared home is refused). The ACP
driver ends a turn `interrupted` when the agent answers a cancelled prompt
with an error instead of `cancelled` (Hermes 0.19.0), keeping the error as a
warning, and can choose a pinned model through a session's `model` config
option (`session/set_config_option`) where a profile turns it on. OpenCode
takes a `ZAI_API_KEY` secret as the `ZHIPU_API_KEY` its Z.ai providers read.
Each qualification report records the model the harness named in its usage
(`model_reported`) beside the one asked for.

The Python SDK's `Client` keeps one HTTP connection per thread and reuses it for ordinary calls (`http.client`), where it opened a new TCP and TLS connection for every call. A kept connection that has idled more than 5 seconds, was made before a `fork`, or has been closed by the server is replaced before the next request is sent, so an unkeyed `POST` or `DELETE` is not sent on a connection the client can already see is closed (a close still in flight, or a proxy with a very short idle timeout, can still race). A proxy from the environment and the event stream are unchanged. A `GET`, a `HEAD` or a keyed request answered with a redirect is sent again through `urllib`, which follows it as it always did (a `POST` answered 301, 302 or 303 becomes a `GET`; a 307 or 308 is raised as an error); any other request answered with a redirect is not sent again (the server may already have acted on it) and raises the status as an error.

The console's second pass gives it depth and density. Surfaces have three
elevations (the page, raised panels and cards, and the overlay for the one
object a page asks about), each a background, a border and a shadow in light
and dark, with tinted neutrals and a darker sidebar. Home leads with five
tiles (in flight, need you, ready, merged today, spent) and draws each branch's
turns on a clock that fits the work: a bar per turn from its own events, a tick
per tool call, the amber wait, the merge tick, each row's cost, the done
branches folded, and under the board the day's decisions and each branch's
spend. The deck's card has a tinted header band, its evidence as labelled
sections and its answers as a footer, the next card peeking under it, and the
day's decisions (from `GET …/approvals?all=true`, the merges and the ledger)
where the empty folds were. A branch reads as a report with the prompt as its
headline, legible margin notes joined to their paragraphs, a receipt of
labelled figures, a diff header that stays in view and counts on every tab.
Empty yards, decks, branches and workspaces say what to do. The README
screenshots add dark variants of the board and the deck, from a demo whose
branches run Claude Code's stream-json profile through a script that reports
cost.

Office files open in a full-width console viewer: DOCX pages load as you scroll,
PPTX slides have thumbnails and keyboard navigation, and XLSX workbooks have
sheet tabs, column widths, merged cells, formatted cached values with formula
tooltips, frozen headers and <!-- fact:artifact_preview.row_page -->200<!-- /fact -->-row pagination. Print view renders the selected
sheet through LibreOffice and Poppler. Page previews are cached individually
and bounded to <!-- fact:artifact_preview.page_cap -->64<!-- /fact --> pages, with download guidance for longer originals.

An HTML output of a workspace session can be seen and used from the console.
It previews as a page image like a DOCX (headless Chromium inside the
converter's Bubblewrap namespace, no network, the source read-only, so `GET
…/preview` answers `passed` with one page instead of `422 preview_unsupported`),
and **Open** runs the page in a sandboxed iframe: served from `/app/frame/{ticket}`
(minted by `POST …/artifacts/{artifact}/frame`) with `Content-Security-Policy:
sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline';
style-src 'unsafe-inline'; img-src data:; frame-ancestors 'self'`, framed with
`sandbox="allow-scripts"` and no `allow-same-origin`, so it reaches neither the
console's storage nor its token. The rest of the console keeps
`X-Frame-Options: DENY`; its policy gains `frame-src 'self'`.
`BRANCHYARD_PREVIEW_CHROMIUM` names the browser; the default is the one under
`PLAYWRIGHT_BROWSERS_PATH` or `/opt/pw-browsers`.

The console becomes a dispatcher's desk. Needs you is a deck: one decision
at a time, shaped for what it is (an approval, a question, a merge, a stop,
a stall), the question at the top, the evidence in the middle and the
answers at the bottom, taken from the keyboard; an allow or a deny is held
for eight seconds with Undo before it is sent, and a merge is a hold, not a
dialog. Home is a board: every open branch on one clock, the last hour to
scale, a wait on you filled amber from the moment the turn parked, with a
steer box under a running row. A branch page reads as a report: each tool
call is a note in the margin beside the paragraph it preceded, and each
turn ends with a receipt.

For that, a branch record now says what its running turn is parked on:
`awaiting` names the approval ask, what it asks and since when, read from
the pending asks whenever the branch is listed or looked up, and `by ls`
shows `waiting for approval: …`. The server adds `GET …/decisions`
(`DecisionList`, `Repo::decisions`): what waits for a person in the order to
take it, parked agents first, oldest wait first. Nothing in it expires.

The ground plan says which files are in two hands: `GET …/ground`
(`Ground`, `Repo::ground`, `app.ground()`) lists every path an open branch
changed with the open branches that changed it, read from their diffs when
asked; a branch whose diff cannot be read is named in `skipped`. A branch
page gains a Ground tab ("also in app-2" or "only here") and a merge card
names the files another open branch also holds.

In the deck, Enter in a question's answer box sends the answer (Shift+Enter adds a
line); it used to add a line, so only the Answer button sent.

Knowledge work reaches the deck. `GET /v1/projects/{project}/decisions`
(`Client::project_decisions`, `Client.project_decisions`) lists a project's
workspace outputs waiting to be accepted (`output`) and its sessions that
failed, were interrupted or never started (`session`) as `Decision`s, and
Needs you shows them beside the repository's: an output card mounts the
preview, with Download original and a held Accept, instead of a diff; the
project page's board draws its open sessions on one clock; the tab title
counts the cards.

Each turn's receipt now says what that turn cost. The engine records a
`turn_cost` event (`Activity::TurnCost`) when a turn's metering has settled:
what the branch's cost grew by, so a harness's running session total counts
only the part the turn added. A turn nothing measured records none, and the
branch's `cost_usd` stays its total. `by log`, `by show`'s checkpoints, the
event page and Python's `FeedEntry.turn_cost` carry it.

Reading an operation, or a fork, no longer fails with `404 unknown_branch`
for a branch that was removed meanwhile: a fork's removed parent, or a goal
judge's scratch branch removed between two reads of the operation that ran
it. The authorization walk ends at a branch that is gone.

The console renders an agent's reply instead of printing it: headings, lists,
quotes, pipe tables, emphasis, inline code and web links become elements, a
fenced block is code under a header with a Copy button, and a JSON block shows
its keys and values with the text one click away. Nothing from the server is
parsed as HTML, and a relative link target stays text. Each reply sits under a
head that names the harness and marks it as the agent's, and each tool call
carries an icon for its verb.

The page gains depth and the same system in both themes: three surfaces, three
shadows, one radius scale and motion that only moves and fades, still under
reduced motion. State is a tinted pill in the strip and on each turn's outcome,
the open branch carries its lane's colour, the changed files show how much each
adds and removes, the composer says which key sends, the filter shows its `/`
shortcut, and a loading conversation shows quiet bars rather than a sentence.
Text in the sidebar, strip and conversation is larger on a phone.

The README's console screenshots are regenerated for this console: the branch page
with margin notes and a receipt, and the workspace with its table preview.

DOCX and PPTX previews work under the default Bubblewrap backend. The namespace
set `SAL_USE_VCLPLUGIN=gen`, LibreOffice's X11 backend, which overrides
`--headless`, finds no display and exits 0 without a PDF, so every Office page
preview failed with "LibreOffice completed without producing the requested
PDF" while CSV and XLSX tables rendered. The namespace now sets `svp`, the
display-less backend the Docker backend already used; isolation is unchanged.
When a converter exits cleanly without a PDF, the failure message quotes its
first diagnostic line.

Antigravity runs over ACP by default. `antigravity-acp` launches `agy acp`,
the CLI's ACP server, so a branch on Antigravity can be cancelled
(`session/cancel` ends the turn `cancelled`), its shell and file tools ask
Branchyard before they run (`session/request_permission`, answered from the
branch's policy, so `--allow-unapproved-tools` is no longer needed), `--model`
is honoured through `session/set_model` against the models the agent lists,
and each turn reports its tokens. The headless stream stays as
`antigravity-stream-json`, with its permission rules. The ACP driver gained
the two unstable methods behind per-profile flags (`acp_models`, `acp_usage`),
off for every other agent. Checked against Antigravity CLI 1.4.12 with model
calls, recorded as fixtures, and live-qualified 9 of 9.

## 0.3.1 - 2026-10-31

Operators can name the environments console sessions run in.
`execution_presets` in the server configuration lists each environment's
provider, harnesses, models, secrets by name, tenants and worker labels, and
`require_workspace_execution_presets` makes workspace sessions choose one. The
browser sends a preset ID, and the server resolves the rest and validates it
through the existing checks. A session on a remote preset never falls back to
local execution, and members see placeholders where an error would name a
preset's paths, endpoints or secrets. `GET /v1/execution-presets` reports each
environment's readiness from configuration and offline checks only, and the
manager MCP starts sessions on a preset.

The console guides a workspace start: choose sources, an environment, a harness
and model, and the outputs to collect, then follow several sessions side by
side, each with its own draft and outputs. Sources open in the inspector like
outputs, outputs are grouped by session and turn, and only the current turn's
outputs can be accepted. Source titles may be any Unicode text, sent with
`X-Source-Title-Encoded`, and downloads keep the title. XLSX and CSV previews no
longer warn about columns they did not cut, a session's first message shows
what the person typed, and follow-ups in a session that collects outputs keep
collecting them.

A repository's own skills in `.agents/skills/` reach a branch once a person
trusts that set with `by skills trust` or a server operator allows them. Every
turn records the skills it ran with, and copied sandboxes record their ready
time and transfer sizes. `by up`, `by doctor`, `by setup` and
`by substrate check` report remote readiness as seven separate checks and never
treat a found binary as ready to run; `by up --plan --smoke` adds one bounded,
read-only call to the control plane.

CI runs the test jobs under cargo-nextest and splits the PostgreSQL and coverage
jobs into partitions. Pull requests plan releases instead of building every
target, and main rehearses the build. The README says why Branchyard exists and
shows the console.

The evidence for this release is hermetic: fake agents, fake providers and
recorded fixtures. No live model, GKE or Substrate run was made for it.

## 0.3.0 - 2026-10-29

One desktop console now handles coding and knowledge work. Projects contain
workspaces and named native sessions. People can upload sources, follow
conversations, preview CSV and Office outputs, download originals and accept
current results. `by serve --app --knowledge` starts without a repository.

Workspace access combines token scopes, membership and the session creator's
identity. Queued actions recheck exact device credentials. Runtime and pull-request
services use the existing durable queue; manager MCP carries workspace revisions
for lifecycle actions. AGY tool approval compatibility requires an explicit
acknowledgment and operator permission.

Remote inputs have one bounded metadata index linked from the native prompt.
Copied providers stage selected files before their initial upload. Concurrent
session starts retry rolled-back metadata conflicts, and follow-up turns retain
the validated session policy. The pre-push hook clears inherited Git repository
context before running checks in scratch repositories.

Live checks covered parallel document work on GCE and a captured CSV deliverable
in a GKE Substrate gVisor actor. The GKE helper offers a Docker-free agentgateway
path with a compatible immutable gateway image. Temporary cloud resources were
verified removed. See the [validation record](docs/console-validation-2026-10-29.md)
for versions, setup failures and the limits on retained runtimes, microVMs and
other harness/model combinations.

## 0.2.1 - 2026-10-29

Operation lookups recheck the caller's current repository grants, including
idempotency-key reconciliation and waiting requests. A tenant match alone does
not expose an operation from another repository.

The README now follows installation, an AGY task, review and merge, document
work and remote setup. Package descriptions cover coding and knowledge work.
A shared vector icon, wordmarks and sharing card give the CLI's companion and
repository a consistent identity. The CLI lists readiness with setup and doctor.

The companion keeps search focus during updates, distinguishes loading, empty,
failed and filtered lists, and keeps full status reasons and navigation usable
on small screens.

## 0.2.0 - 2026-10-29

Branchyard now supports cooperative harness teams for coding and knowledge work,
with frozen handoffs, result contracts and parallel deck assembly that preserve
each harness's native planning and delegation.

Document skills create and check editable Office and PDF artifacts. Knowledge
skills capture exact source bytes, extract tables, clean CSV data with explicit
policies, calculate quantities with units, check citation integrity and render
layout previews. Design skills cover composition, charts and diagrams. Small
folder indexes progressively disclose instructions and references. Reused
upstream material is pinned with licenses and installed-content checks.

Managed file capture supports declared ignored outputs on copied providers,
producer fencing, bounded receipts and recovery. Operator model/effort changes
retain stored credential sources. Failed waiting JSON sends return a failing
shell status. Native identity uses Google ADC and exact Google ID-token bindings;
the merged Anvil companion adds protected upstream MCP authentication.

Bar and column charts include zero, and local evidence citations retain checked
file hashes and locators. Python 3.9 remains supported for the SDK and most
artifact operations; patched PDF table extraction requires Python 3.10 or newer.

Installation remains a single shell command using the latest GitHub release.
See [knowledge skills](docs/knowledge-skills.md),
[atomic knowledge validation](docs/atomic-knowledge-validation-2026-10-29.md), and
[remote validation](docs/remote-validation-2026-10-28.md) for commands, evidence and
limits. Quotation matching does not establish factual support; rendering does
not establish visual approval. Live Google Workspace human OAuth consent and
the agentic compute engine remain unqualified.

<img src="assets/brand/icon.svg" width="56" height="56" alt="Branchyard">

# Branchyard

Run several coding agents at once. Each one works on its own branch. You merge what passes.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/screenshots/console-branches-dark.png">
  <img src="assets/screenshots/console-branches.png" alt="The Branchyard console. The sidebar sorts a Rust library's branches into Needs you, Running, Ready and Done. The open branch, parser-fix, shows the request, the agent's reply with each tool call in the margin, a receipt for the turn, Trajectory, Review and Merge in the status strip, and its diff and shared-file Ground tab in the inspector.">
</picture>

<sub>A scripted agent made this demo data. No model ran. [Regenerate the screenshots](assets/screenshots/README.md).</sub>

## Why

One agent in one checkout works. Two agents in one checkout overwrite each other's files. You lose track of which change came from which request. When a task ends, you still have to find its changes, run the tests and decide.

Branchyard fixes that:

- **Each task gets its own branch and worktree.** You can compare and test each change independently.
- **Your agent runs as it is.** Antigravity, Claude Code, Codex and others keep their own login and tools.
- **You see everything in one place.** The terminal or the browser shows what each agent said, changed and spent, and which files two branches both touched.
- **Nothing lands until it passes.** `by merge` runs your check on the merged result first.

## Install

Run this from your repository:

```sh
curl -fsSL https://github.com/vamsiramakrishnan/branchyard/releases/latest/download/install.sh | sh -s -- --setup
```

Setup finds the agents you have and connects them. It lists any login or trust step left for you. `by up --plan` checks readiness and changes nothing. [Install options](docs/distribution.md#install-by) covers pinned versions and headless machines.

If your team uses AIPlex, [connect your repository](#use-a-team-access-point) before the first agent run. To try Branchyard without a provider account, [run the fake agent](docs/getting-started.md#5-try-it-without-a-model) from a source checkout.

## Run a task

```sh
by run "Make the flaky parser test deterministic. Add a regression test." \
  --name parser-fix --harness antigravity \
  --check "cargo test" --yes --allow-unapproved-tools
by status
by explain parser-fix
by diff parser-fix --stat
by merge parser-fix
```

The agent works on `by/parser-fix`. `by status` shows active branches and spend. `by explain` summarizes the recorded activity, cost and next step for one branch. `by diff` shows its changes. `by merge` runs `cargo test` on the merged result and merges only if it passes. Use your own test command.

`--yes` approves the requests that reach Branchyard. `--allow-unapproved-tools` lets Antigravity apply its own tool rules. A local agent runs as you and can read your files. [Execution modes](docs/modes.md) lists the stronger isolation options.

`by run --issue 42` starts from an issue ([issues](docs/pull-requests.md#by-issue-and-starting-from-an-issue-on-a-server)), and `by run --base parser-fix` stacks a follow-up pull request on another branch's candidate ([stacked pull requests](docs/pull-requests.md#stacked-pull-requests)). `by watch` follows running tasks in the terminal. [Cooperative teams](docs/cooperative-teams.md) splits building and reviewing across agents.

## Follow work in the browser

`by serve --app` serves the console. `by serve token new --link` prints a sign-in link.

Home is a board. Every open branch sits on one clock. Each turn is a bar and each tool call a tick. Amber means it waits on you.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/screenshots/console-board-dark.png">
  <img src="assets/screenshots/console-board.png" alt="The console's home. Tiles count branches in flight, needing you, ready and merged today, and what they spent. Below, every open branch on one time axis: one waits on you in amber with an Answer button, running ones have Steer, ready ones have Merge, and each row shows its cost.">
</picture>

Needs you is a deck. You take one decision at a time, with the question, the evidence and the answers.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/screenshots/console-decide-dark.png">
  <img src="assets/screenshots/console-decide.png" alt="The console's Needs you view. One card asks whether the agent on the changelog branch may write CHANGELOG.md. It shows what the agent was doing beside what it asks, a reason field, and Allow, Deny, Open and Later. A queue beside it lists what comes next.">
</picture>

[Changes](docs/companion.md#changes-and-review) reviews a branch's diff file by file. Select lines, collect inline comments in a tray, and send them as one review—or steer them into a running turn.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/screenshots/console-changes-dark.png">
  <img src="assets/screenshots/console-changes.png" alt="The console's Changes view for parser-fix. The file list marks one of two files viewed. On src/record.rs, line 6 holds a queued inline comment, lines 10 to 12 have the multiline comment composer open, and the right tray queues Send review (1).">
</picture>

[Trajectory](docs/companion.md#trajectory) draws what an agent did step by step: startup phases, model segments, tool calls, permission waits and delegated helpers. Click any step to load its events on demand, or export the same run to Jaeger or Tempo with `by trace` ([observability](docs/observability.md)).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/screenshots/console-trajectory-dark.png">
  <img src="assets/screenshots/console-trajectory.png" alt="The console's Trajectory view for parser-fix. Summary tiles report turns, duration, tool calls, tokens, cost and where the time went. Below the turn waterfall, clicking the first tool call opens its recorded event on demand.">
</picture>

[Tools](docs/companion.md#tools-page) puts connectors, skills and agent helpers in one table, with operator policy and a personal switch per tool.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/screenshots/console-tools-dark.png">
  <img src="assets/screenshots/console-tools.png" alt="The console's Settings > Tools view, listing connectors, skills and agent helpers in one table with State, Allowed and personal Mine controls.">
</picture>

The console works on a phone. The [console guide](docs/companion.md) covers pairing, permissions and notifications.

<p align="center"><img src="assets/screenshots/console-phone.png" width="260" alt="The parser-fix branch on a phone, in one column, with Merge at the top."></p>

## Skills, memory and model budgets

```sh
by skills search "review a pull request"
by skills pull sql-audit
by memory consolidate
by memory review
```

Turns mount built-in skills, trusted repository skills in `.agents/skills/`, your own skills in `~/.config/branchyard/skills/`, and shared skills pulled from an [AIPlex](docs/model-gateway.md#aiplex-as-the-backend) access point (`by skills pull`, `publish`, `share`, `fork`), gated by digest and earned trust tier (`[skills]` in `branchyard.toml`; [skill registry](docs/skill-registry.md)). At the end of each turn, Branchyard derives scrubbed observations; `by memory consolidate` clusters repeated corrections and failed checks into proposed memories that `by memory review` approves into reviewed skill bundles ([memory](docs/memory.md)).

## Use a team access point

With `by` and `aiplex` on your path, sign in to the AIPlex deployment your team uses. Replace `ide` with the access point your administrator gave you. Run these commands in the repository.

```sh
by models connect ide --dry-run
by models connect ide
by config validate
```

The preview shows what will change in `branchyard.toml`. The write configures model routes, a local token proxy, shared skills and telemetry. Use `--no-skills` or `--no-telemetry` on both connect commands to opt out of either feature.

If validation reports ignored project settings, review the file. Run `by config trust` only if you approve all sensitive settings. Then check `by models`. Changing a trusted destination requires another review.

- **Track a model call.** Run `by explain parser-fix`. When a model call has an AIPlex request ID, the Ledger line gives you the `aiplex usage records` command to look it up. See [model routing and budgets](docs/model-gateway.md#aiplex-as-the-backend).
- **Share sandbox capacity.** [Set up SandboxPlex](docs/sandboxplex.md) with AIPlex 1.2.0 to budget concurrent runs, CPU, memory and ephemeral storage across Docker and GKE Agent Sandbox runners. Each delegated child needs a separate slot. Branchyard starts and stops each sandbox. Connecting models alone leaves your execution environment unchanged.

## Work with documents and data

```sh
by serve --app --knowledge
```

Run it from any folder. It does not need to be a Git repository. Create a project and upload your sources. Start one or more sessions. Each works in its own copy. Preview what they produce and keep what you want. The [console guide](docs/companion.md#projects-and-workspaces) covers credentials, permissions and previews.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/screenshots/console-workspace-dark.png">
  <img src="assets/screenshots/console-workspace.png" alt="A knowledge workspace. Tabs name two sessions. The open one answers questions about customer churn from two uploaded exports, and the Outputs tab previews the CSV table it published.">
</picture>

The [skills](plugins/branchyard/skills/INDEX.md) teach agents to read sources, clean tables, calculate and write editable documents. In the [parallel deck example](examples/rigs/parallel-deck.toml), several workers draft sections and one assembles the deck.

The [document tools](docs/artifact-toolkit.md#installed-skills-and-runtime) need their packages first. Office previews need LibreOffice and Poppler. Google Workspace needs a connected account. See [knowledge work](docs/knowledge-skills.md) and [collecting output files](docs/artifact-capture.md).

## Run on another machine

With `by` and your agent installed on an SSH worker:

```sh
by --remote ssh://you@worker.example/srv/project ls
```

`by serve` runs the same tasks for a team or on remote machines, and `by run --remote --env ID` targets a named execution preset planned in the operator [compute console](docs/admin-console.md) (`/admin`). See the [SSH guide](docs/remote-ssh.md), [GCE setup](docs/compute-gce.md) and [GKE setup](docs/substrate-gke.md).

## Status

Branchyard is early. The [status page](docs/status.md) lists what has run, on which versions, and what has not.

## Documentation

[Getting started](docs/getting-started.md) · [All guides](docs/README.md) · [SDKs](docs/sdk.md) · [Contributing](CONTRIBUTING.md)

The same pages are a [searchable site](https://vamsiramakrishnan.github.io/branchyard/), built from `docs/` on every push to `main`.

## License

Branchyard's own code is [Apache-2.0](LICENSE). Bundled dependencies keep their own licenses. See [third-party notices](THIRD_PARTY.md).

## Related projects

- [aiplex](https://github.com/vamsiramakrishnan/aiplex). Multi-tenant team access points, declarative org blueprints (`aiplex org`), multi-window budgets, WIF/STS credentials, shared skills and agents, and graduated trust across models and harnesses.
- [anvil](https://github.com/vamsiramakrishnan/anvil). Capability-scoped connector gateway, encrypted credential vault, and lean tool/skill packages plugged into Branchyard and AIPlex ([contract](docs/anvil-contract-v2.md)).
- [straitjacket](https://github.com/vamsiramakrishnan/straitjacket). Capture and retrieve command evidence within a coding agent's session.


<img src="assets/brand/icon.svg" width="56" height="56" alt="Branchyard">

# Branchyard

**Split work across agents. Ship one change.**

Give one coding agent the API, another the UI and a third the review. Let a lead agent delegate the work and bring the patches together. Or give two agents the same bug and compare their fixes. When you configure a check, Branchyard runs it on the combined code before it lands.

Start on your laptop with a Git worktree per agent. Add a sandbox when you need isolation. Leave long jobs on a persistent Branchyard server and review them from your phone.

[Try it without a model](docs/getting-started.md#compare-two-patches-without-a-model) · [Split a task](#split-a-task) · [Choose where to run](#choose-where-to-run) · [Connect AIPlex](#use-a-team-access-point)

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/screenshots/console-branches-dark.png">
  <img src="assets/screenshots/console-branches.png" alt="The Branchyard console. The sidebar sorts a Rust library's branches into Needs you, Running, Ready and Done. The open branch, parser-fix, shows the request, the agent's reply with each tool call in the margin, a receipt for the turn, Trajectory, Review and Merge in the status strip, and its diff and shared-file Ground tab in the inspector.">
</picture>

<sub>A scripted agent made this demo data. No model ran. [Regenerate the screenshots](assets/screenshots/README.md).</sub>

## Install

On macOS or Linux, install the CLI without modifying a repository.

```sh
curl -fsSL https://github.com/vamsiramakrishnan/branchyard/releases/latest/download/install.sh | sh -s -- --no-setup
export PATH="$HOME/.local/bin:$PATH"
by --version
```

[Install options](docs/distribution.md#install-by) cover pinned releases and headless machines.

## Try it without a model

From a [Branchyard checkout](docs/getting-started.md#compare-two-patches-without-a-model), run the local demo with Git, Python 3 and the installed CLI.

```sh
sh examples/compare-local.sh
```

Two scripted agents finish. One writes HTTP status 500, the other 200. Watch the first merge fail and the second pass. The demo deletes its temporary repository on exit. No model login, Rust build or server required.

## Split a task

Say you’re adding CSV export. One agent plans the pieces and shows you the plan. You say go. One agent builds the endpoint while another adds the download button.

```sh
by split "Add CSV export: the endpoint and the download button" \
  --name csv-export --helpers codex,antigravity --budget-usd 3 --check "cargo test"
```

Branchyard joins the pieces, runs the check on the joined result and has the lead fix what fails. You get one change. Look at it with `by diff csv-export`, then run `by merge csv-export`.

- **Carry on after a crash, or when the money runs out.** Run `by split resume csv-export`. If the money ran out, raise the limit with `--budget-usd 6`. You keep everything your agents wrote so far, finished or not. [How splits work](docs/split.md).
- **Let an agent decide.** Give one agent `--delegate` and it hands out work when it sees fit. [How to delegate](docs/delegation.md#turning-it-on).
- **Keep your own session in charge.** Your Claude Code or Codex session can [lead a team](docs/cooperative-teams.md) without restarting.
- **Reuse a team.** Save the roles, models and checks in a [team file](docs/rigs.md). Preview the [example](examples/rigs/feature.toml) with `by rig check examples/rigs/feature.toml` from a Branchyard checkout.

Working with [documents and data](#work-with-documents-and-data)? Split the research and charts across agents, then have one assemble the deck.

## Compare two fixes

In a trusted Rust project, give Claude Code and Codex the same bug. This example uses private homes so Codex can enforce the permission policy. Configure [credentials for isolated runs](docs/harness-lifecycle.md#logging-in) first. Your usual login files stay outside those homes. Both runs can incur model charges.

```sh
by setup --dry-run
by setup
by fan "Reject invalid dates in the parser. Add a regression test." \
  --name dates --harness claude-code,codex \
  --isolated=true --permissions edit-worktree --check "cargo test"
by compare --fan dates --check
by compare --fan dates --diff dates-claude-code dates-codex
```

`ready` means there is a patch to review. Look at the **CHECK** column for each candidate's test result. Review the diff against the base and the recorded activity before choosing. If you prefer the Codex change, for example, run these one at a time.

```sh
by diff dates-codex
by explain dates-codex
by merge dates-codex
```

Like parts of both? `by combine dates` builds one answer from the best of each, on a new branch ([how](docs/fleet.md#combine-attempts)).

If the target moved, the combined code can fail even after the candidate passed. A failed check leaves the target unchanged. The other worktree stays available for review.

**Worktrees separate edits.** Local agents and checks still run as your user. The [permission preset](docs/egress.md#permission-presets) allows edits and denies command requests routed through Branchyard. Review untrusted code before running checks and use [sandboxed execution](docs/modes.md) for stronger isolation.

## Choose where to run

| If you want to… | Start here |
| --- | --- |
| Work on your laptop | Use [local Git worktrees](docs/modes.md#local). Each agent edits its own copy. No server required. |
| Keep personal settings separate | Give each agent a [private home directory](docs/modes.md#isolated). It still runs as your OS user. |
| Isolate execution | Run each turn in a [local container with gVisor](docs/container-sandbox.md) or a [configured Kubernetes sandbox](docs/cloud-execution.md). Branchyard brings the files back and removes the sandbox. |
| Close your laptop mid-task | Connect to a [remote host over SSH](docs/remote-ssh.md) or a [persistent Branchyard server](docs/server.md). Work continues on that host after you disconnect. |
| Share work across machines | Connect [workers to a PostgreSQL queue](docs/modes.md#postgres) and choose an execution environment for each job. |

A server keeps the work and its history. You choose separately whether the worker runs the agent directly or in a sandbox.

## Follow work in the browser

`by serve --app` serves the console. For phone access, run it on a host your phone can reach over HTTPS. `by serve token new --link --public-url https://branchyard.example` prints a one-time pairing link and QR code using your server’s address. See the [pairing guide](docs/companion.md#setting-it-up).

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

- **Track a model call.** Run `by explain dates-codex`. When a model call has an AIPlex request ID, the Ledger line gives you the `aiplex usage records` command to look it up. See [model routing and budgets](docs/model-gateway.md#aiplex-as-the-backend).
- **Share sandbox capacity.** [Set up SandboxPlex](docs/sandboxplex.md) with AIPlex to budget concurrent runs, CPU, memory and ephemeral storage across Docker and GKE Agent Sandbox runners. Each delegated child needs a separate slot. Branchyard starts and stops each sandbox. Connecting models alone leaves your execution environment unchanged.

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

- [AIPlex](https://github.com/vamsiramakrishnan/aiplex) applies budgets to routed model calls and reserves capacity for managed sandboxes. [Configure each separately](#use-a-team-access-point).
- [Anvil](https://github.com/vamsiramakrishnan/anvil) enforces per-turn grants for connector operations without giving upstream credentials to the agent. The [gateway contract](docs/connectors.md) has been tested against Anvil with a simulated harness.
- [Straitjacket](https://github.com/vamsiramakrishnan/straitjacket) can store long check logs and review diffs. If the sidecar is available, follow the printed `ctx get` command for the full text. When a run ID is available, [Branchyard can tag routed requests](docs/model-gateway.md#what-is-sent) with `sj_run`. The AIPlex operator must allow that tag to retain it.

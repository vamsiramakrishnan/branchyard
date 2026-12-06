# Triggers and schedules

A **trigger** starts an ordinary Branchyard task on its own: on a cron schedule, at an interval, when a signed webhook from GitHub, Slack, Linear or any JSON sender arrives, or when an email arrives through Postmark's, Mailgun's or SendGrid's inbound webhook. It creates a branch per run, or, with [`deliver`](#a-branch-that-lives-on), continues one branch run after run, the way a chat assistant keeps a session. It is a durable object in the server's store, beside the operation registry, and every firing goes through the same admission path as `POST /v1/repos/{repo}/tasks`: quotas, branch locks, worker labels and an idempotency key, so a redelivered webhook or a restarted scheduler never starts a second task. This is the *triggers and schedules* track of the [roadmap](roadmap.md#wave-2), learned from Manus automations (validated conditions, test runs, pausing after repeated failures), Devin automations, Claude Code routines and Cursor's and Jules's scheduled tasks; the precheck is ported from Orca.

> **Status.** Implemented and tested hermetically: the cron parser, every adapter's signature check and normalization, the store's conformance suite on SQLite and PostgreSQL 16, [observe mode](#observe-before-firing) (an observed delivery and an observed schedule over loopback, the switch to fire, `by trigger` locally and with `--remote`), two to four dispatchers racing for one schedule time, a dispatcher that dies mid-fire, the HTTP API over loopback with the fake ACP agent and a manual clock (a branch that lives on going idle, dormant and being deleted included), and `by trigger` locally, through `by serve`, and with `--remote`. [Bots](#bots) are told apart hermetically (fakes only): a unit test per source over payloads written from each source's documentation, and a GitHub delivery over loopback skipped as a bot's and fired as a person's, its task recording the trigger. Not done: a live delivery from any source, so the fields bot detection reads (GitHub's account `type` and `[bot]` login, Slack's `bot_id` and `subtype`, Linear's `actor.type`, email's `Auto-Submitted`) are not confirmed against what a source sends. **Nothing has received a delivery from the real GitHub, Slack, Linear, Postmark, Mailgun or SendGrid**: the payloads are built from their documentation, and the signatures from their documented schemes. Email arrives only through a provider's inbound webhook; nothing polls a mailbox ([email](#email)).

## Where triggers fire

**Triggers fire only where a dispatcher runs**: a `by serve` or `branchyard-server` process, or a `by worker`, whose store holds the trigger and which serves its repository. Each has a trigger dispatcher beside its operation dispatcher. Nothing fires while none runs; a schedule time missed meanwhile fires once when one starts, if it is within the trigger's catch-up window ([missed times](#missed-times)).

- **Local mode.** `by trigger …` without `--remote` reads and writes the store of the server this repository would run: `by serve`'s data directory (`.branchyard/server/state.db` by default) or its `--database`, as `branchyard.toml`'s `[serve] config` says. Add triggers with `by trigger add`, then keep `by serve` (or `by worker --database …`) running; webhooks need the server's listener, which `by worker` does not have.
- **Remote mode.** `by --remote URL trigger …` and the HTTP API act as the token's principal: the trigger belongs to its tenant, and every run acts as that principal, the way a worker acts as an operation's admitting principal.

## By example

```sh
# Every weekday at 03:00 in Berlin: a branch per night, its check run before merging.
by trigger add nightly --cron '0 3 * * 1-5' --tz Europe/Berlin \
    --prompt 'Update the dependencies and fix what breaks' \
    --harness codex --check 'cargo test' --budget-usd 3 --yes

# An issue labeled `agent` on GitHub: one branch per issue, routed by the fleet table.
# It starts by observing: each issue that would start a branch is recorded, and nothing starts.
by trigger add triage --on github --if kind=issues.labeled --if label=agent \
    --prompt 'Resolve GitHub issue #{{event.number}}: {{event.title}}\n{{event.url}}\n\n{{event.text}}' \
    --branch-name 'issue-{{event.number}}' --auto --yes --observe
# created trigger triage (trg_…)
# webhook URL: https://by.example.com/v1/triggers/trg_…/fire
# webhook secret (shown once; give it to the sender): …
# observing: each run that would fire is recorded as observed; nothing starts
by trigger runs triage --state observed       # what it would have started, after a few days of issues
by trigger mode triage fire                   # then let it start them

# An assistant that lives on: every mention in Slack continues one branch per channel, and a
# heartbeat looks in every 30 minutes, skipping while it is busy.
by trigger add chat --on slack --if author=alice --if author=bob \
    --prompt '{{event.author}} in {{event.channel}}: {{event.text}}' \
    --to 'slack-{{event.channel}}' --busy steer --harness claude-code --budget-usd 20 --yes
by trigger add heartbeat --every 30m --to assistant --busy skip \
    --prompt 'Look at what changed since your last turn and act on anything that needs you' \
    --harness claude-code --budget-usd 20 --yes

by trigger test triage --event issue.json     # conditions, precheck and the rendered task; creates nothing
by trigger list                               # name, schedule or source, repository, state, next time or URL
by trigger runs triage                        # fired (branch, operation, outcome), skipped and why, failed, missed
by trigger disable triage; by trigger enable triage
by trigger secret triage --secret-file slack-signing-secret.txt
by trigger rm triage
```

| Command | Does |
|---|---|
| `by trigger add NAME (--cron EXPR [--tz ZONE] \| --every DURATION \| --on SOURCE) --prompt TEXT` | Create a trigger. Task: `--harness H` or `--auto [--kind K]`, `--branch-name TEMPLATE` or `--to TEMPLATE [--busy queue\|steer\|skip] [--idle-after D] [--dormant-after D] [--delete-after D]` ([a branch that lives on](#a-branch-that-lives-on), [its lifecycle](#lifecycle)), `--base REF`, `--check CMD`, `--budget-usd X`, `--max-turns N`, `--max-minutes N`, `--connector GRANT` (repeatable), `--require-label L` (repeatable), `--yes` (allow every tool request; otherwise each is denied). When: `--if FIELD=VALUE` (repeatable), `--precheck CMD [--precheck-timeout SECS]`. Policy: `--pause-after N`, `--catch-up DURATION`, `--secret-file FILE`, `--disabled`, `--observe` ([observe before firing](#observe-before-firing)) |
| `by trigger list` (`ls`) | Every trigger |
| `by trigger show NAME` | One in full |
| `by trigger test NAME [--event FILE] [--event-type TYPE] [--precheck]` | What it would do, creating nothing ([test runs](#test-runs)) |
| `by trigger enable NAME` / `disable NAME` | Start or stop it firing; enabling resets its failure count and counts a schedule's next time from now |
| `by trigger mode NAME fire\|observe` | Let a run that would fire start its task, or only record it ([observe before firing](#observe-before-firing)); leaves whether it is enabled, its failure count and its next time alone |
| `by trigger rm NAME` | Remove it and its runs |
| `by trigger runs NAME [--state STATE] [--limit N]` | Its runs, newest first (default 20); with `--state`, only those in that state, such as `observed` |
| `by trigger secret NAME [--secret-file FILE]` | Set the webhook secret from a file, or generate and print one |

Every action takes `--json`, which prints the wire types below. Durations are `90s`, `30m`, `2h`, `1d` or seconds. A trigger name is 1 to 63 of `a-z`, `0-9`, `.`, `_` and `-`, starting with a letter or digit, unique in its tenant. Locally a trigger is created in the `default` tenant, by `<user> (local)`.

## When a trigger fires

| `when` | Fires | Notes |
|---|---|---|
| `{"kind": "cron", "expr": "0 3 * * 1-5", "timezone": "Europe/Berlin"}` | At each matching minute in the time zone | `timezone` defaults to `UTC`; any IANA name the host's time-zone database knows |
| `{"kind": "interval", "seconds": 3600}` | Every `seconds`, 60 to a year | Counted from creation, or from when it was last enabled |
| `{"kind": "event", "source": "github"}` | On each delivery to its webhook URL | `github`, `slack`, `linear` or `generic`; for email `postmark`, `mailgun` or `sendgrid` ([email](#email)) |

**Cron syntax.** Five fields, minute (0–59), hour (0–23), day of month (1–31), month (1–12 or `jan`–`dec`) and day of week (0–7 or `sun`–`sat`, 0 and 7 both Sunday); each `*`, a number, a range `a-b`, a step `*/n`, `a-b/n` or `a/n`, or a list of those. `@hourly`, `@daily` (`@midnight`), `@weekly`, `@monthly` and `@yearly` (`@annually`) are shorthands. When both day fields are restricted, a day matching either fires (Vixie cron's rule: `0 0 13 * fri` is every 13th and every Friday). Seconds, `L`, `W`, `#` and `?` are refused, and so is an expression that never matches a date (`0 0 30 2 *`). No cron crate was in `Cargo.lock`, so the parser is [our own](../crates/branchyard-server/src/triggers/cron.rs), with tests for steps, lists, names, leap days and daylight saving; time zones come from [`jiff`](https://docs.rs/jiff), already locked.

**Daylight saving.** Times are civil times in the trigger's zone. A time that does not exist because clocks moved forward fires as far past the gap's start as it was meant to be (02:30 on a night that jumps from 02:00 to 03:00 fires at 03:30); a time that happens twice because clocks moved back fires once, at its first occurrence.

### Missed times

A schedule's next time is a column of the trigger, `next_due_ms`. Each tick, every dispatcher looks for enabled schedules of the repositories it serves that are due by its clock, and claims each by moving `next_due_ms` from the value it read to the next time after now, recording the run in the same transaction ([exactly once](#exactly-once)). When it was down for a while:

- the **latest** scheduled time fires once, if it is within the catch-up window (`policy.catch_up_seconds`, default 3600, never less than 60);
- any **earlier** times within the window fire with it, as that one run;
- times **older** than the window are recorded together as one `missed` run with their count and the first and last of them, and never fire.

## Events

Each event trigger has its own URL, `<public_url>/v1/triggers/<id>/fire`, and its own secret. The endpoint takes no bearer token: the signature is the authentication. A delivery is verified, read into one **normalized event**, matched against the trigger's conditions, and recorded as a run keyed by the event's own ID.

| Source | Signature (HMAC-SHA256, hex, constant-time compare) | Replay window | Event ID | Kinds read |
|---|---|---|---|---|
| GitHub | `X-Hub-Signature-256: sha256=HMAC(secret, body)` | none: GitHub signs no timestamp | a hash of the body | `issues.<action>` (`opened`, `labeled`, …), `issue_comment.<action>`, `pull_request.<action>`, `check_suite.<conclusion>` (`check_suite.failure`) on completion; `ping` is answered and ignored |
| Slack | `X-Slack-Signature: v0=HMAC(secret, "v0:" + X-Slack-Request-Timestamp + ":" + body)` | the signed timestamp, ±`replay_window_seconds` (default 300) | `event_id` | `app_mention`; `url_verification` is answered with its `challenge` |
| Linear | `Linear-Signature: HMAC(secret, body)` | the body's `webhookTimestamp`, ±`replay_window_seconds` | a hash of the body | `issue.create`, `issue.update`, `issue.remove` |
| Generic | `X-Branchyard-Signature: sha256=HMAC(secret, body)` (the scheme of Branchyard's own [outgoing webhooks](server.md#webhooks)) | none | the body's `id`, else a hash of the body | the body's `kind`, default `event` |
| Postmark, Mailgun, SendGrid | See [email](#email) | Mailgun's signed timestamp | the `Message-ID` header | `email.received` |

**An event's ID comes only from the signed bytes.** A delivery ID header (`X-GitHub-Delivery`, `Linear-Delivery`, `X-Branchyard-Event-Id`) is not covered by the signature, so it is recorded as the event's `delivery`, for finding the delivery at its sender, but never used as the key: a captured delivery replayed under a new header is the same event, and a sender's own redelivery of the same body is too.

The normalized event has `source`, `kind`, `id`, and where the source says: `repo` (GitHub `owner/name`, Linear team key, Slack team ID), `author` (GitHub login, Slack user ID or a bot's ID, Linear actor name), `bot` (`true` when a [bot](#bots) caused it), `title`, `text` (issue or pull request body, comment, mention text, Linear description), `url`, `number` (issue or pull request number, Linear identifier such as `ENG-12`), `branch` (pull request head, check suite branch), `labels`, `channel` (Slack), and `payload`, the body as sent. A generic sender sets any of them as top-level fields. GitHub's `application/x-www-form-urlencoded` content type (`payload=…`) is read too.

Answers: `202` with the pending run; `200` with a run skipped by condition, with `"duplicate": true` and the original run for a redelivery, or with `ignored` and why (a ping, an event kind no adapter reads, a disabled trigger, an email from a sender off the allowlist); `200 {"challenge": …}` for Slack's URL verification; `401 invalid_signature` or `401 stale_delivery`; `404 unknown_trigger` for an unknown ID or a schedule's (the same answer, so IDs cannot be probed); `413` over `max_body_bytes`.

### Conditions

Field matchers on the normalized event, every given field must match (any one of its values), checked when the trigger is created:

| Field | `--if` | Matches |
|---|---|---|
| `kind` | `kind=issues.labeled`, `kind=pull_request.*` | The kind, exactly or by a prefix ending in `*`; refused at creation unless the source sends it |
| `repo` | `repo=acme/app` | Ignoring case |
| `label` | `label=agent` | One of the event's labels, ignoring case |
| `author` | `author=alice` | Ignoring case |
| `branch` | `branch=main` | Exactly; refused for Slack |
| `text_contains` | `text=@branchyard` | The title or text contains it, ignoring case: a mention |
| `sender` | `sender=alice@example.com`, `sender=@example.com` | Email only, and required there: the From address is one of these, ignoring case; `@domain` is that domain exactly, not its subdomains. Anyone else is answered `ignored` and recorded nowhere |
| `recipient` | `recipient=agent@by.example`, `to=@by.example` | Email only: one of its To, Cc or envelope recipients |
| `subject_contains` | `subject=[agent]` | Email only: the subject contains it, ignoring case |
| `bots` | `bots=allow`, `bots=deny` | Whether an event a [bot](#bots) caused may fire when `author` is empty. A new event trigger is stored with `deny` unless it says otherwise |

A schedule takes no conditions. A delivery that does not match is recorded as a `skipped_condition` run saying which field missed (`no label agent (it has bug)`), so `by trigger runs` shows why nothing happened.

### Bots

An event a bot caused (`bot: true`) does not fire a trigger unless the trigger lets it. Without that, a trigger on comments that mention your agent fires again on the agent's own reply when the branch posts it through a GitHub App, and a branch fed every pull request comment answers each coverage and CI bot.

| Source | A bot's event, when |
|---|---|
| GitHub | The account it names has `type: "Bot"` (a GitHub App's account) or a login ending in `[bot]` (`dependabot[bot]`): the comment's author for `issue_comment.*`, else the `sender`. **Never** a `check_suite.*` event: a CI result has no requester, and GitHub documents that its `sender` may be the `ghost` user |
| Slack | The mention has a `bot_id`, or the subtype `bot_message`; its `author` is then the bot's ID |
| Linear | Its `actor.type` is given and is not `user`: an OAuth client or an integration (Sentry creating issues, say) |
| Generic | The body says `"bot": true` |
| Postmark, Mailgun, SendGrid | An `Auto-Submitted` header other than `no` ([RFC 3834](https://www.rfc-editor.org/rfc/rfc3834): auto-replies, out-of-office notices, mail a program generated) |

- **The rule.** With `conditions.author` given, the list decides, as ever: a bot fires only when it is named (`--if author=dependabot[bot]`). With `author` empty, `bots` decides: `deny` skips a bot's event as `skipped_condition`, with the reason (`dependabot[bot] is a bot (conditions.bots is deny; …)`); `allow` matches it like anyone's.
- **The default is written down.** A new event trigger is stored with `bots: deny` unless it gives `bots` (`--if bots=allow`), so the stored spec of every trigger made from now on says what it does. A trigger stored before bots were told apart has no `bots` and reads as `allow`, so it behaves as it did; `by trigger show`, `by trigger list` (`on github (bots allow)`) and the API's `Trigger` show the value it acts on.
- **Evidence.** Each source's fields are read as its documentation describes them, tested hermetically; none has been seen in a live delivery (see the status note above).

## The task

A trigger's `task` is a [`TaskRequest`](server.md#requests): `prompt`, `harness` or `harnesses`, `name`, `base`, `budget`, `policy`, `check`, `provision` (secrets by name, `model`, `effort`, `connectors`), `require_labels`, `provider`, and the opt-ins, each held to the server's rules when it fires, and also when the trigger is created through the API (`by trigger add` without `--remote` writes the store directly, so a refusal shows as the first run's `failed`). Its `prompt` and `name` may hold placeholders:

| Placeholder | Value |
|---|---|
| `{{event.title}}`, `text`, `url`, `number`, `repo`, `author`, `branch`, `channel`, `kind`, `id`, `source` | The event's field, empty when it has none |
| `{{event.labels}}` | Its labels, comma-separated |
| `{{event.from}}`, `to`, `cc`, `subject`, `message_id`, `attachments` | An email's sender, recipients (comma-separated), subject, `Message-ID`, and attachments as `name (type, N bytes)`; empty for other events |
| `{{event.payload.issue.user.login}}` | Any value of the body by path; a number indexes an array (`assignees.0.login`) |
| `{{trigger.name}}`, `{{trigger.id}}`, `{{trigger.repo}}`, `{{run.id}}` | The trigger's and the run's |
| `{{scheduled_at}}` | The scheduled time, or the arrival time for an event, RFC 3339 in UTC |

A trigger's run can ask the person a question (`by ask`, [the person's inbox](delegation.md#the-persons-inbox)) only when its request carries `delegation`; without it, `by` in the harness refuses to act.

An unknown placeholder, an unclosed `{{`, or an `event.*` one on a schedule is refused at creation. The branch name is the rendered `name`, reduced to `a-z`, `0-9` and `-`; without one it is `<trigger>-<number>-<6 hex of the event ID>` for an event with a number, `<trigger>-<8 hex>` for one without, and `<trigger>-<yyyymmdd>-<hhmm>` (UTC) for a schedule. A name the repository already has makes that run fail (`branch_exists`), which counts toward [pausing](#failures-and-pausing). For the issue-prompt shape `by run --issue` uses, see [pull requests](pull-requests.md#starting-from-an-issue).

**Routing.** `"route": {"kind": "bugfix"}` (`--auto [--kind K]`) names no harness: when the trigger fires, the server routes the rendered prompt through the repository's `[fleet]` table in `branchyard.toml` as `by run --auto` does ([fleet](fleet.md)), seeded from the run's key so a run fired again picks the same, and sets the chosen harness, model and effort on the task. A candidate's `command` is not used (the server's `harness_commands` are). There is no failover: the server does not fail a routed branch over to the next candidate, as it does not for any remote task.

## A branch that lives on

`"deliver": {"branch": "assistant", "busy": "skip"}` (`--to assistant --busy skip`) makes the trigger continue **one branch run after run** instead of creating a branch per run. The first run that finds the branch missing creates it from the task, under that name; every later run is a **send** to it: the same prompt, budget, policy and check as the task, in the branch's own harness and session, as `by send` would. The branch keeps its worktree, its history and its harness's context between runs, so it can be an assistant that lives on: a heartbeat that looks in on a schedule, or a conversation that goes on where it left off. `branch` takes the same placeholders as `task.name`, so one trigger keeps one branch per conversation: `slack-{{event.channel}}` continues a branch per Slack channel, `mail-{{event.from}}` one per correspondent. A `task.name` is not given with `deliver`; a placeholder that renders to nothing fails the run rather than pooling such events in one branch.

`busy` says what a run does while the branch is **running a turn**:

| `busy` | Does | For |
|---|---|---|
| `queue` (default) | The run stays `pending`, with the reason, until the turn ends (the dispatcher looks again every 30 seconds), then sends: the prompt runs as the next turn, runs in their order. Nothing is lost, nothing interrupts | Messages: each is answered in turn |
| `steer` | The prompt joins the running turn as steered input ([`by send --steer`](delegation.md)): the model reads it at the harness's next boundary, within this turn. When the harness takes no input mid-turn, or refuses it, the run queues a send instead. The run is settled as it fires, `fired` with `ok`, and has no operation | A conversation whose next message should reach the model now |
| `skip` | Nothing fires: the run is `skipped_busy`, which is not a failure | A heartbeat, whose next time comes anyway; nothing piles up behind a long turn |

A run that creates the branch, or sends to it, is `fired` with its operation as any run, and its outcome is the operation's. The server admits one operation on a branch at a time (`409 branch_busy` to a second), so two runs never drive the branch at once, and a `queue` run that finds the branch taken by any other send waits the same way; the trigger's `pause_after_failures` applies to the sends as to tasks. A trigger's send is normal work, queued in [scheduling](server.md#scheduling) order with the trigger's tasks, not a follow-up: a request's send to a branch goes ahead of it. The branch is an ordinary branch: `by inspect`, `by send`, `by rewind` and `by discard` work on it, a discarded branch is not recreated (a run to it fails as any send to a settled branch does), and the harness's session grows with every turn: give the branch a [lifecycle](#lifecycle) to have its session started over after it has rested, or [reincarnate](lifecycle.md#reincarnation) it yourself.

### Lifecycle

`"deliver": {"branch": "assistant", "lifecycle": {"idle_minutes": 30, "dormant_days": 7, "delete_days": 30}}` (`--to assistant --idle-after 30m --dormant-after 7d --delete-after 30d`) says what happens to the branch while no run reaches it, the way a Coder workspace has autostop, dormancy and auto-delete. Without a `lifecycle` the branch lives until someone removes it. Each threshold is optional, and all three count from **the end of the branch's last turn**, in absolute time. The server's dispatcher looks at the branches of triggers that have a lifecycle every 30 seconds, one look at a time: a tick that finds the last look still parking a branch skips, rather than finding that branch held and waiting another 30 seconds to take its next step.

| Threshold | Flag | When | What the server does | What you see |
|---|---|---|---|---|
| `idle_minutes` | `--idle-after 30m` (whole minutes) | The branch has ended no turn for that long and is running none | **Parks** it: releases what it holds. A kept sandbox (`keep = "pause"`, [sandbox snapshots](sandbox-snapshots.md#keeping-a-branchs-sandbox)) is destroyed and the next turn gets a fresh one; a branch that holds none has nothing to release. Its worktree, history and harness session are untouched, so the next run sends to it as before | A `lifecycle` event in `by log`: `idle: no turn ended for 31m, so it is idle; sandbox: not kept (the branch went idle)`, or `…; it held nothing to release`. One event, whether or not there was anything to release |
| `dormant_days` | `--dormant-after 7d` (whole days) | The branch has ended no turn for that long and is running none | Marks it **dormant** (and releases what it holds, as for idle). The next run that would send to it **reincarnates** it instead: its harness session is retired and the run's turn starts a fresh one on the same worktree, whose first prompt begins with a handoff, then the run's prompt. The run's operation is that reincarnation (`kind` `reincarnate`) | `dormant: no turn ended for 7d, so it is dormant; …` (the same release as idle's); at the next run `reincarnated: it was dormant: no turn ended for 7d; its harness session was retired, …`, then the turn |
| `delete_days` | `--delete-after 30d` (whole days) | The branch has ended no turn for that long and is running none | **Deletes** it as `by rm` does: worktree, record, kept sandbox and snapshots, and the git branch `by/NAME` unless it was merged, so commits no one merged go with it. The next run finds no branch and creates it from the trigger's task, as the first run did | `deleted: no turn ended for 31d, so it was deleted` in the repository's event feed (the branch's own log goes with it), and a run of state `lifecycle` in `by trigger runs` naming the branch |

- **The rules.** Each is at least 1, and when several are given they rise: `idle_minutes` < `dormant_days` < `delete_days`, compared in absolute time (`idle_minutes: 1440` is `dormant_days: 1` and is refused). At least one is given. A lifecycle is part of `deliver`: `--idle-after`, `--dormant-after` and `--delete-after` need `--to`, and a `lifecycle` beside `deliver` in the JSON is an unknown field. Every refusal names the field: `deliver.lifecycle.dormant_days (30d) must be less than delete_days (7d)`.
- **From the last turn, not from the last step.** A branch left alone for 31 days with the thresholds above is deleted, not marked dormant first: the furthest threshold reached wins (after a server was down, say). Each step is taken once; the branch's log is how the server knows which it is at (its last turn's end, and the lifecycle events after it), so nothing is stored beside it. A branch that has ended no turn counts from its creation.
- **A run ends the rest.** A turn that ends after a step starts the count over, whoever sent it. Only a **run** reincarnates a dormant branch: a `by send` to it continues its old session, as to any branch, and the dormancy ends with that turn.
- **What is left alone.** A branch running a turn, waiting for its children or for its plan to be approved is never touched, nor is one that was merged or discarded. A step takes the branch's lock as a removal does: while an operation on the branch is queued or running it waits for the next look.
- **The handoff.** A reincarnated session starts from what the log has: the branch's original task, its candidate, and the prompts and replies of its last six turns, each cut at 1,200 characters. It is the same machinery as the fresh session after a [rewind](checkpoints.md) a session cannot continue from, and `by log` shows a warning saying so at that turn. It is **not** `by reincarnate`, which makes a new branch under a new name ([lifecycle](lifecycle.md#reincarnation)): the branch here keeps its name, its worktree and its place in the trigger.
- **Delete is destructive.** The git branch and any commits not merged are removed with the worktree. Set `delete_days` where the branch's work is merged or disposable; nothing warns before it happens. It applies to every branch the trigger's runs have been delivered to, including one that already existed under that name when the first run found it.

**Heartbeats cost a full turn each.** A heartbeat whose prompt asks the model to look around makes model calls whether or not anything happened; set its budget, and prefer the longest interval that serves. Restrict a chat trigger's `conditions.author` (`--if author=`) to the people who may drive the branch: every message that matches runs as a prompt, with the trigger's budget and policy. A [bot's](#bots) message is skipped unless the trigger allows bots or names it.

## Prechecks

`"precheck": {"command": "…", "timeout_seconds": 60}` (`--precheck CMD`) runs a shell command before the trigger fires, in a **fresh detached worktree** of the repository at the task's `base` (default `HEAD`), removed afterwards. Ported from Orca's automation precheck ([`precheck-runner.ts`, `automation-precheck.ts`](../vendor/orca/src/main/automations/precheck-runner.ts)):

- **Exit 0 fires** the trigger. Any other exit, a timeout, or a command that cannot start **skips** the run (`skipped_precheck`), with Orca's reason: `Precheck exited with code 1.`, `Precheck timed out after 60s.`, `Precheck failed: …`. A skip is not a failure.
- The timeout is 1 to 600 seconds (default 60). On a timeout the command's whole process group gets SIGTERM, then SIGKILL two seconds later.
- The last 4,000 characters of standard output and error are recorded with the run, with whether they were cut.
- The command runs as the server's user with its environment, plus `BRANCHYARD_TRIGGER` (the trigger's name), `BRANCHYARD_TRIGGER_RUN` (the run's key) and, for an event, `BRANCHYARD_TRIGGER_EVENT`: a file holding the normalized event as JSON.
- Prechecks of one repository run at once, but their worktrees are made and removed one at a time, between the git writes of the server's own branches: two `git worktree add` of a repository at once fail at random (`fatal: failed to read .git/worktrees/<id>/commondir`), which failed runs that were to fire or be skipped.

**Trust.** A precheck is a command the server runs, so, like a repository's [`[workspace]` scripts](workspace.md#trust), it runs only where the server's operator allows it: `allow_trigger_prechecks` (`true`, or a list of served repositories) in the configuration, or `--allow-trigger-prechecks` on `by serve`. A trigger with a precheck is refused when created on a server that does not allow it (`403 precheck_not_allowed`; locally, `by trigger add` says so), and a run whose server stopped allowing it fails rather than skipping the check. `by trigger test --precheck` runs it at your terminal, as your own decision.

## Test runs

`by trigger test NAME [--event FILE]` (`POST /v1/triggers/{t}/test`) evaluates without creating anything: it reads `--event` as the trigger's source would send it (GitHub's event type from `--event-type`, else from the body's shape), checks the conditions, renders the task, and with `--precheck` runs the precheck. A schedule is rendered for its next time. It answers whether the run **would fire**, why not, the rendered task (prompt and branch name), the run key it would use, and the precheck's result.

## Observe before firing

A trigger with `"mode": "observe"` (`by trigger add … --observe`, or `by trigger mode NAME observe` later) records each run that would fire and **starts nothing**. Start an event trigger this way when its events come from people you do not control, read what it would have done over real traffic, then let it fire with `by trigger mode NAME fire` (`POST /v1/triggers/{t}/mode`). The default is `fire`; nothing changes for a trigger that does not set it.

- **What is recorded.** A run that matches its conditions is rendered, routed and prechecked exactly as when it fires; then, instead of admitting the task, the run is `observed`, with `task`: the task it would have created, its prompt rendered, its harness routed, and its `name` the branch it would have created or continued. It has no operation and names no branch in `branches`. `by trigger runs NAME --state observed` lists them: `would start issue-42 (codex)`.
- **What it does not do.** No task, no send, no steer, and no look at the branch it delivers to: an observing trigger never creates, wakes, parks or deletes a branch. The [lifecycle](#lifecycle) of a branch it delivered to while it fired stops while it observes, as while it is disabled.
- **The precheck runs.** So `observed` means "would have fired": a precheck that fails makes the run `skipped_precheck`, as when it fires. Unmatched events are `skipped_condition`, as ever.
- **Schedules keep their times.** An observing schedule records an `observed` run at each time, and missed times as `missed`.
- **Counting.** An observed run is neither a failure nor a success. A run that cannot be rendered or routed still fails and counts toward [pausing](#failures-and-pausing), so a broken trigger pauses itself while it observes too.
- **Switching does not replay.** An observed run keeps its key (`event:<id>`), so the same event redelivered after the switch to `fire` is answered `duplicate` with the observed run, and nothing fires. To act on one, start it yourself from its recorded `task`. The mode is read when a run fires, as `enabled` is: a run still `pending` when you switch (no dispatcher had served its repository yet) takes the new mode.
- **Test runs.** `by trigger test` on an observing trigger answers `would fire: no (the trigger observes: …)`, with whether it matches and the rendered task as usual.
- **Enabled is separate.** A disabled trigger records nothing, observing or not, and a paused observer resumes observing when enabled. `mode` changes neither whether the trigger is enabled nor its failure count nor its next time.

## Runs, outcomes and failures

Every firing is a **run**: a delivery, a scheduled time, or a block of missed times.

| State | Meaning |
|---|---|
| `pending` | Recorded, not fired yet; a dispatcher serving the repository fires it |
| `fired` | A task was admitted, or a send to the branch it delivers to: `operation` and `branches` name it. Once the operation ends, its `outcome` is recorded: `ok` when it succeeded and none of its branches ended `failed` or `interrupted`. A run steered into a running turn has no operation; its `outcome` is `ok` as it fires |
| `skipped_condition` | The event did not match |
| `skipped_precheck` | The precheck did not pass |
| `skipped_disabled` | The trigger was disabled or removed between recording and firing |
| `skipped_busy` | The branch it [delivers to](#a-branch-that-lives-on) was running a turn, and its `busy` policy is `skip` |
| `observed` | The trigger [observes](#observe-before-firing): the run matched and passed its precheck, and `task` is the task it would have started. Nothing was started. It counts neither as a failure nor as a success |
| `lifecycle` | Not a firing: the branch it delivers to was deleted by its [lifecycle](#lifecycle), which the branch's own log cannot say any more. `reason` says which branch and why, `branches` names it. It counts neither as a failure nor as a success |
| `failed` | No task could be admitted: a quota, a branch that exists, a refused option, a repository not served, a routing error |
| `missed` | Scheduled times older than the catch-up window |

### What a task records of its trigger

The task a run starts (`Task.trigger`, in `by task show` as `trigger    triage (trg_…), run run_…, for github:alice`) records the trigger's ID and name, the run's ID, and who caused the event: its source, the login, user ID, name or address the source gives, and whether it is a [bot](#bots). A schedule's has no actor. `by` stays the principal the run acted as, and `policy` what its attempt may do. The record is the task's, so it remains after `by trigger rm` removes the trigger and its runs. A run that continues a branch it [delivers to](#a-branch-that-lives-on) joins the task the first run started; each later event's author is on its own run.

A run's `key` is unique per trigger: `event:<event id>`, `schedule:<ms>`, `missed:<ms>` or `lifecycle:deleted:<branch>:<ms>`. (A test's key for GitHub, Linear or an ID-less generic body hashes the event file as re-serialized, which may differ from the bytes the sender will send.)

### Failures and pausing

A run that **failed**, or a fired run whose task's **outcome** was not ok, counts as a failure; an ok outcome starts the count over; skips, missed times and `lifecycle` notes count neither way. After `policy.pause_after_failures` failures in a row (`--pause-after`, default 3; 0 never) the trigger **disables itself** in the same transaction that recorded the last one, with the reason: `paused after 3 failed runs in a row; the last: branch_exists: …`. A delivery to a disabled trigger is answered `ignored`, and a schedule stops. `by trigger enable` resumes it with the count at zero. Until then the server lists it in [`GET /v1/problems`](server.md#problems); a trigger that a person disabled before it reached the count is not listed.

## Exactly once

- **Schedules.** A claim is a compare-and-set on `next_due_ms` (`UPDATE … WHERE id = … AND enabled AND next_due_ms = <what was read>`) in the transaction that records the run, so of any number of dispatchers on one store, one claims each time. Tested with four dispatchers ticking at once on SQLite, four handles racing on PostgreSQL, and two servers on one PostgreSQL database.
- **Deliveries.** A run's key is unique per trigger, so a redelivered webhook finds the run its first delivery recorded and nothing new happens.
- **Firing.** A claimed run is held by its dispatcher for 11 minutes (the longest precheck and a margin) under a fence, its attempt number; recording its outcome needs the fence. If the dispatcher dies, another fires the run once the hold expires, and the task's idempotency key — `trigger:<tenant>/<trigger id>` and the run's key, in the operation registry's unique index — makes the second admission return the first's operation instead of starting another. Before admitting, the dispatcher also looks the key up, so a run re-rendered differently (a routed run, whose fleet table changed in between) still maps to its first task.
- **Stopping.** A run that cannot be admitted because its server is shutting down is not a failure: it stays pending, held 30 seconds, after which any dispatcher fires it. A server on a data directory releases its predecessor's holds when it starts, so a run left by a crash or a restart fires at once.
- **Clocks.** Due times and holds use the dispatchers' clocks, not the database's: keep hosts on NTP. Tests inject a clock and never depend on wall-clock timing.

### Memory consolidation

The dispatcher runs one internal job that is not a trigger: [memory consolidation](memory.md#4-consolidation-deterministic), when the server's `memory.consolidate` names a cron (five fields, UTC). Each tick, for each served repository, it asks whether that cron came due since this dispatcher last ran the job for the repository (the first time is the cron's next time after the server came up), and if so consolidates every scope with observations no run has read (`Yard::memory_scopes_due`, then `consolidate_memory` as `the dispatcher`, trigger `schedule`). The job has no trigger row, no run key and no operation, so its exactly-once is not the registry's: two dispatchers on one store that both find a repository due both run it, and the memory store makes that harmless instead of impossible. A run commits with a compare-and-swap on the scope's watermark in the transaction that writes its proposals; the run whose swap changes no row writes nothing and records `lost_race` (`by memory runs` shows it). A minute with no unread observations runs no scope at all. Hermetic: `crates/branchyard-server/tests/memory.rs` on a manual clock; the race itself is the conformance case `memory_rows` on both stores.

## Through the API

| Method and path | Does | Needs | Returns |
|---|---|---|---|
| `POST /v1/triggers` | Create one from a `TriggerSpec` | `run` on its repository | `201` `TriggerCreated` (the generated secret, once) |
| `GET /v1/triggers` | The tenant's triggers on repositories the caller may see | `read` | `TriggerList` |
| `GET /v1/triggers/{t}` | One, by name or ID | `read` | `Trigger` |
| `DELETE /v1/triggers/{t}` | Remove it and its runs | `run` | `TriggerRemoved` |
| `POST /v1/triggers/{t}/enable`, `/disable` | `{}` | `run` | `Trigger` |
| `POST /v1/triggers/{t}/mode` | `{"mode": "fire"}` or `{"mode": "observe"}` | `run` | `Trigger` |
| `POST /v1/triggers/{t}/secret` | `{"secret": "…"}`, or `{}` to generate one | `run` | `SecretSet` |
| `POST /v1/triggers/{t}/test` | `TriggerTestRequest` | `run` | `TriggerTest` |
| `GET /v1/triggers/{t}/runs?limit=N&state=S` | Newest first; default 20, at most 200; `state` keeps only runs in it (`400` for an unknown one) | `read` | `TriggerRuns` |
| `POST /v1/triggers/{id}/fire` | A webhook delivery; **no bearer token**, the signature instead | — | `FireAck` |

Another tenant's trigger, or one on a repository the caller may not see, is `404 unknown_trigger`. A second trigger of one name in a tenant is `409 trigger_exists`. A spec the server refuses is `400 invalid_request` with the reason, or the task's own refusals (`403 provider_not_allowed`, `secret_not_allowed`, …). `branchyard-client` has a method per row (`Client::create_trigger`, `triggers`, `trigger`, `remove_trigger`, `enable_trigger`, `disable_trigger`, `set_trigger_mode`, `set_trigger_secret`, `test_trigger`, `trigger_runs`); the types are in [`schema/contract.json`](../schema/contract.json).

```json
POST /v1/triggers
{
  "name": "triage",
  "repo": "app",
  "when": { "kind": "event", "source": "github" },
  "conditions": { "kind": ["issues.labeled"], "label": ["agent"] },
  "task": {
    "prompt": "Resolve GitHub issue #{{event.number}}: {{event.title}}\n{{event.url}}\n\n{{event.text}}",
    "name": "issue-{{event.number}}",
    "harness": "codex",
    "budget": { "max_usd": 2.0 },
    "policy": { "mode": "allow" },
    "check": ["cargo", "test"],
    "provision": { "connectors": [{ "connector": "github", "mode": "read" }] }
  },
  "precheck": { "command": "test -f Cargo.toml", "timeout_seconds": 30 },
  "policy": { "pause_after_failures": 3, "catch_up_seconds": 3600, "replay_window_seconds": 300 },
  "secret": "the secret you will paste into GitHub"
}
```

```json
POST /v1/triggers (a branch that lives on)
{
  "name": "chat",
  "repo": "app",
  "when": { "kind": "event", "source": "slack" },
  "conditions": { "author": ["alice", "bob"] },
  "task": {
    "prompt": "{{event.author}} in {{event.channel}}: {{event.text}}",
    "harness": "claude-code",
    "budget": { "max_usd": 20.0 },
    "policy": { "mode": "allow" }
  },
  "deliver": {
    "branch": "slack-{{event.channel}}",
    "busy": "steer",
    "lifecycle": { "idle_minutes": 30, "dormant_days": 7, "delete_days": 30 }
  }
}
```

```json
TriggerRun
{
  "id": "run_3f1c…", "trigger": "trg_9a0b…", "key": "event:6b1f0e2c9a4d47e8b3c5a1f09d2e7c64",
  "state": "fired", "at_ms": 1790000000000,
  "event": { "source": "github", "kind": "issues.labeled", "id": "6b1f0e2c9a4d47e8b3c5a1f09d2e7c64",
             "delivery": "72d3162e-cc78-11e3-81ab-4c9367dc0958",
             "repo": "acme/app", "author": "alice", "title": "Parser crash", "number": "42",
             "labels": ["bug", "agent"], "payload": {} },
  "operation": "op_5d2e…", "branches": ["issue-42"],
  "outcome": { "ok": true, "detail": "operation op_5d2e… succeeded: issue-42 ready" },
  "finished_at_ms": 1790000000400
}
```

## Email

An email trigger fires when a provider's inbound webhook posts a message to its URL. Branchyard does not poll a mailbox (no IMAP): you point an address or domain at Postmark, Mailgun or SendGrid, and the provider posts each message it receives.

```sh
by trigger add mail-in --on mailgun --secret-file mailgun-signing-key.txt \
    --if sender=@partner.example --if to=agent@by.example --if subject=[agent] \
    --prompt 'Email from {{event.from}}: {{event.subject}}\n\n{{event.text}}\n\nAttachments: {{event.attachments}}' \
    --harness codex --yes
```

**A sender allowlist is required.** An email trigger is refused at creation without `--if sender=…` (an address, or `@domain`). A message from anyone else is answered `200` with `ignored` and recorded nowhere: answered, not refused, because every provider retries a refused delivery, SendGrid for days.

| Provider | How a delivery is authenticated | Replay | Body |
|---|---|---|---|
| Postmark | Postmark signs nothing. HTTP Basic authentication with the trigger's secret as the password (any user name), put in the URL Postmark posts to (`https://branchyard:SECRET@by.example.com/v1/triggers/ID/fire`); or the secret as the URL's last segment (`…/fire/SECRET`). Postmark also publishes the addresses it posts from, which a proxy in front of the server can enforce | none: nothing is signed or timed; a captured delivery is the same message, so it is the run its first delivery recorded | JSON |
| Mailgun | HMAC-SHA256 with the domain's HTTP webhook signing key (the trigger's secret), hex: for a form, over the `timestamp` and `token` fields; for JSON (a route URL ending in `json`: use `…/fire/json`), over `X-Mailgun-Timestamp` and the whole body, given in `X-Mailgun-Signature` | the signed timestamp within `replay_window_seconds` (default 300); a form's `token` is spent once | `multipart/form-data` with attachments, `application/x-www-form-urlencoded` without, or JSON |
| SendGrid | Inbound Parse signs nothing unless you set up its signed or OAuth webhooks, which Branchyard does not verify. As Postmark: a Basic password in the Destination URL, or the secret as its last segment | none, as Postmark | `multipart/form-data` |

Every comparison is constant-time; a missing or wrong password, path token or signature is `401 invalid_signature`, a timestamp outside the window `401 stale_delivery`, and nothing is recorded.

**Mailgun's form signature does not cover the message.** It signs only the timestamp and a random token, so whoever captures a delivery could post the token again with another message inside the window. The trigger spends each token once, for the message it came with (a table of tokens beside the runs, kept for twice the window): the same token with another message is `401 stale_delivery`, while Mailgun's own retry of a message, with a fresh token or the same one, is the run already recorded. Mailgun's JSON form signs the body; prefer it where you can.

**What a message becomes.** The normalized event has `source` (`postmark`, `mailgun`, `sendgrid`), `kind` `email.received`, `author` the From address, `title` the subject, `text` the plain text body (or the HTML body with its markup, scripts, styles and comments removed and character references decoded: plain text, never markup), cut at 64 KiB, and `email`: `from`, `from_name`, `to`, `cc`, `envelope_to`, `subject`, `message_id`, `date`, `text`, `text_truncated`, `attachments` (each `name`, `content_type`, `size`) and the provider's verdicts `spf`, `dkim` and `spam`. **Attachment contents are never kept**, and neither is the HTML: the event's `payload` is the `email` object, not the body as sent.

**Exactly once.** The run's key is `event:` and the `Message-ID` header (angle brackets removed; a long or unusual one hashed), so a provider's retries and a redelivery are one run, fired through the same admission path and idempotency key as any event. A message without a `Message-ID` is keyed by a hash of its sender, subject, date and text.

**The From address is what the message says.** A signature or password proves the provider delivered the message, not who wrote it: an allowlisted address can be forged unless its domain publishes DMARC and the provider enforces it. The provider's verdicts become labels for conditions: `spf:pass`, `dkim:pass` (Mailgun's DKIM check, SendGrid's verdict for the From domain, Postmark's `Authentication-Results` when present) and `spam`. `--if label=dkim:pass` fires only on messages DKIM-signed for their domain, where the provider says so. A prompt built from an email is text a stranger may have written: allow tools with care.

**Setting one up.**

- *Postmark:* Servers → your server → *Inbound* stream → *Settings* → *Webhook*: the trigger's URL with the password (`https://branchyard:SECRET@host/v1/triggers/ID/fire`) or the token (`…/fire/SECRET`). Postmark's *Check* button posts a sample, which the allowlist ignores unless its sender is on it.
- *Mailgun:* *Receiving* → *Create route*: an expression for the recipient, action *Forward* to the trigger's URL (or `…/fire/json`). Give the trigger the domain's *HTTP webhook signing key* (Settings → Webhooks): `by trigger secret NAME --secret-file FILE`.
- *SendGrid:* *Settings* → *Inbound Parse* → *Add Host & URL*: the trigger's URL with the password or the token as its Destination URL; leave *POST the raw, full MIME message* off (the raw form is not read).

`by trigger test NAME --event FILE` takes a Postmark message as JSON, or a Mailgun or SendGrid delivery's form fields as a JSON object (`{"from": …, "subject": …, "body-plain": …}`), and shows what it would do, the allowlist included.

## Setting up a sender

The webhook URL is `<public_url>/v1/triggers/<id>/fire`. Set `public_url` (or `--public-url`) to the address senders reach, such as your reverse proxy's `https://by.example.com`; it defaults to `http(s)://<listen>`, which only a sender on the same network can reach. GitHub, Slack and Linear need `https://` on a public address.

**GitHub.** Repository (or organization) → *Settings* → *Webhooks* → *Add webhook*. Payload URL: the trigger's webhook URL. Content type: `application/json` (`application/x-www-form-urlencoded` also works). Secret: the trigger's (`--secret-file`, or the generated one `by trigger add` printed). Events: *Let me select individual events* → Issues, Issue comments, Pull requests and/or Check suites, as the trigger's conditions read. GitHub's first delivery is a `ping`, answered `200` and ignored; its *Recent Deliveries* tab shows each answer and can redeliver one, which the trigger records once. Mentions: `--on github --if kind=issue_comment.created --if text=@your-bot`.

**Slack.** At api.slack.com, create an app; under *OAuth & Permissions* add the bot scope `app_mentions:read` and install it to the workspace. Copy *Basic Information* → *Signing Secret* into a file and give it to the trigger (`by trigger add … --on slack --secret-file FILE`, or `by trigger secret NAME --secret-file FILE` after creating it). Then *Event Subscriptions* → enable, *Request URL*: the trigger's webhook URL (Slack sends a signed `url_verification`, which the trigger answers), and *Subscribe to bot events*: `app_mention`. Slack retries a delivery not answered in three seconds; the trigger answers at once and fires afterwards, and its `event_id` deduplicates retries. Nothing is posted back to Slack: give the branch a Slack [connector](connectors.md) to reply.

**Linear.** Create the trigger first (`by trigger add … --on linear`), then in Linear *Settings* → *API* → *Webhooks* → *New webhook*: URL the trigger's webhook URL, resource type *Issues*. Linear shows the webhook's signing secret: `by trigger secret NAME --secret-file FILE`. Linear's deliveries carry `webhookTimestamp`, checked against the replay window; keep the server's clock on NTP.

**Anything else.** POST a JSON object signed like Branchyard's own webhooks:

```sh
body='{"id":"deploy-4711","kind":"deploy.failed","repo":"acme/app","text":"p95 regressed","labels":["prod"]}'
sig=$(printf '%s' "$body" | openssl dgst -sha256 -hmac "$(cat trigger.secret)" -r | cut -d' ' -f1)
curl -sS https://by.example.com/v1/triggers/trg_…/fire \
  -H "Content-Type: application/json" -H "X-Branchyard-Signature: sha256=$sig" -d "$body"
```

## Configuration

| Key | Flag | Meaning |
|---|---|---|
| `public_url` | `--public-url URL` | The base of every event trigger's webhook URL. Default `http(s)://<listen>` |
| `allow_trigger_prechecks` | `--allow-trigger-prechecks` (every repository) | `true`, or served repositories whose triggers may run prechecks. Off by default |
| `require_trigger_file_guard` | — | Default trigger-created branches to `guard = "required"`, refusing local `read-only` / `edit-worktree` turns when Landlock cannot hold ([file guard](modes.md#the-file-guard)). Off by default |

All three are in [`schema/server.config.json`](../schema/server.config.json). Every server and `by worker` runs a trigger dispatcher for the repositories it serves; it looks every second, and at once when a webhook records a run. `/metrics` counts its looks (`branchyard_trigger_looks_total`, [observability](observability.md)): a count that stops rising on a server that dispatches means its dispatcher has stopped.

## Security

- **Secrets.** Each event trigger has its own secret, generated (64 hex characters, shown once) or given. HMAC needs the secret itself, so the store holds it, in the trigger's row: protect `state.db` (mode 600 in a 700 directory) or the database as you would the tokens. It is never returned by the API or `by trigger show`; `by trigger secret` replaces it, and the old one stops working at once.
- **Signatures.** Every delivery's signature is checked before its body is read, in constant time, over the exact bytes received; a missing, malformed or wrong signature is `401 invalid_signature`, and nothing is recorded. The fire endpoint is the only route without a bearer token, and it does nothing but this.
- **Replays.** Slack's and Linear's signed timestamps must be within `replay_window_seconds` (default 300) of the server's clock (`401 stale_delivery`). GitHub and generic senders sign no timestamp, so a captured delivery can be sent again at any time; since an event's ID comes from the signed body, the replay is the run its first delivery recorded, and nothing fires again. What a replay cannot be is new: without the secret, no body that was not sent can be signed. Keep the URL and secret private, and terminate TLS so a delivery cannot be captured.
- **Who a run acts as.** A trigger keeps the principal that created it (tenant, subject, scopes, repositories), and every run is admitted as that principal: its tenant's quotas apply, and its repository must still be in the tenant's allowlist. Removing a token does not remove its triggers; remove or disable them too. The task a run starts records the trigger and who caused the event beside that principal ([what a task records](#what-a-task-records-of-its-trigger)).
- **Prechecks** run as the server's user, only where the operator allows ([trust](#prechecks)). Event fields reach the precheck as a file, never interpolated into its command line; they reach the harness only in the rendered prompt, and the task's `policy` governs what the harness may do with them. A prompt built from an issue body is text a stranger may have written: allow tools with care.
- **Unknown IDs** and schedules' IDs answer the same `404`, and bodies are bounded by `max_body_bytes`.

## What is durable

| State | Where | Survives a restart |
|---|---|---|
| Triggers, their secrets, state and next time | `DATA-DIR/state.db`'s `triggers`, or the database's `by_triggers` | Yes |
| Runs, their claims and outcomes | `trigger_runs` / `by_trigger_runs` | Yes: a pending run fires after the restart (tested), a held one once its hold expires |
| Mailgun form tokens already spent | `trigger_nonces` / `by_trigger_nonces`, until twice the replay window | Yes |
| The task a run fired | The operation registry, as any task | Yes |

The PostgreSQL tables are created like the registry's: a dispatcher opening the store checks the catalog first, and makes only what is missing, each step alone in a transaction under the schema's advisory lock.

A trigger's spec is kept as JSON in its row, and every server reads it strictly, refusing a field it does not know: a server older than a field a trigger uses (`mode: observe`, `conditions.bots`, which every event trigger made from this release on stores) cannot read that trigger, and its list of the tenant's triggers fails. Upgrade every server on a shared database before using a new field. A trigger that uses none of them stays readable by older servers.

## Not yet

- Polling a mailbox (IMAP); SendGrid's signed (ECDSA) or OAuth-verified Inbound Parse; attachment contents in the event; a message's raw MIME (SendGrid's raw mode, Mailgun's `mime` URLs); character sets other than UTF-8 are read lossily. GitHub `push`, `release` and other events; Linear comments; Slack messages other than mentions; replying to the sender (a branch that lives on answers in its own log and events, not in the channel).
- A GitHub App installation (one webhook for many repositories): each trigger has its own URL and secret.
- Editing a trigger in place: remove it and add it again (its runs go with it).
- Failover for a routed trigger's branch, as for any remote task; a limit on a trigger's concurrently running tasks beyond its tenant's `max_running`.
- Runs and missed blocks are kept until the trigger is removed.
- A lifecycle acts on rest only. A branch that is never idle for `dormant_days` is never reincarnated, so a busy conversation's session still grows until someone reincarnates it; a session is retired and replaced, never compacted. Going idle frees a kept sandbox, not the worktree's disk. No lifecycle by time of day or calendar, none per branch of a trigger that keeps many (every branch of one trigger has the trigger's thresholds), no warning before a deletion, and no keeping of unmerged work when a branch is deleted.
- Real deliveries from GitHub, Slack, Linear, Postmark, Mailgun and SendGrid: see the status note above.

## Learned from OpenClaw

A branch that lives on is Branchyard's form of what [OpenClaw](https://docs.openclaw.ai) calls a session: one per conversation (`agent:<id>:main`, or per channel and peer with `dmScope`), a heartbeat turn every 30 minutes, and a queue mode for a message that arrives mid-run (`steer`, the default there; `followup`; `interrupt`). Branchyard keeps its own shape: the session is a branch with a worktree and a git history, every run is an operation under the branch's lock and the trigger's idempotency key, the cost is the branch's budget, and the model never picks where a reply goes. What is not taken: a sandbox off by default, a public skill registry (341 of ClawHub's 2,857 skills were found malicious in February 2026), and a heartbeat that is a full turn by default with no budget. Branchyard does not compact a session either: a branch that rests long enough has its session retired and a fresh one started with a handoff ([lifecycle](#lifecycle)), and a branch that never rests keeps its session.

## Learned from Coder

The three thresholds of a branch's [lifecycle](#lifecycle) take the shape of what [Coder](https://coder.com/docs/admin/templates/managing-templates/schedule) documents for a workspace: stop it after it has been idle, mark it dormant after longer, delete it after longer still. Written from Coder's public documentation only. What differs: the thing that rests is a branch with a worktree and a git history, not a machine; "idle" is counted from the end of its last turn, not from connections; "dormant" has a consequence of its own (the next run starts the harness session over) where Coder's is a state a person reactivates; and there is no schedule, no time of day, no per-user override.

## Code

| Path | Contents |
|---|---|
| [`triggers/mod.rs`](../crates/branchyard-server/src/triggers/mod.rs) | The stored trigger, validation, conditions, the clock and settings |
| [`triggers/cron.rs`](../crates/branchyard-server/src/triggers/cron.rs) | The cron parser |
| [`triggers/events.rs`](../crates/branchyard-server/src/triggers/events.rs) | Signatures and the GitHub, Slack, Linear and generic adapters |
| [`triggers/email.rs`](../crates/branchyard-server/src/triggers/email.rs) | Postmark, Mailgun and SendGrid: authentication, form and multipart parsing, HTML to text, the allowlist |
| [`triggers/template.rs`](../crates/branchyard-server/src/triggers/template.rs) | Placeholders and branch names |
| [`triggers/precheck.rs`](../crates/branchyard-server/src/triggers/precheck.rs), [`target.rs`](../crates/branchyard-server/src/triggers/target.rs) | Ported from Orca: the precheck runner and run-target resolution |
| [`triggers/lifecycle.rs`](../crates/branchyard-server/src/triggers/lifecycle.rs), [`branchyard/src/lifecycle.rs`](../crates/branchyard/src/lifecycle.rs) | The thresholds, `decide` (pure: the clock, the branch's last turn and stage in, an action out) and the dispatcher's pass; the engine's side: when a branch last ended a turn, parking, reincarnating in place, retiring |
| [`triggers/store.rs`](../crates/branchyard-server/src/triggers/store.rs) | The SQLite and PostgreSQL stores and their conformance suite |
| [`triggers/engine.rs`](../crates/branchyard-server/src/triggers/engine.rs), [`dispatch.rs`](../crates/branchyard-server/src/triggers/dispatch.rs) | Claiming, firing, settling and pausing; the dispatcher in a server or worker |
| [`triggers/routes.rs`](../crates/branchyard-server/src/triggers/routes.rs) | The HTTP API and the webhook endpoint |
| [`branchyard-client/src/triggers.rs`](../crates/branchyard-client/src/triggers.rs) | Wire types and client methods |
| [`branchyard-cli/src/trigger_cmd.rs`](../crates/branchyard-cli/src/trigger_cmd.rs) | `by trigger` |
| Tests | Unit tests in each module (email: each provider's authentication, Mailgun's replay window and token, normalization of each, HTML, multipart, allowlists); [`tests/triggers.rs`](../crates/branchyard-server/tests/triggers.rs) (the server over loopback, email deliveries fired once on SQLite and PostgreSQL, and PostgreSQL); [`branchyard-cli/tests/triggers.rs`](../crates/branchyard-cli/tests/triggers.rs) (`by trigger` locally, through `by serve`, and remotely) |

# The durability contract

The rules a durable agent runtime keeps, stated so that more than one implementation can keep them: Branchyard's engine, which orchestrates harnesses it does not write, and Tape (`vamsiramakrishnan/durable-agents`), which journals agents you write. Each rule says what Branchyard does today and where; a rule marked *planned* is not built yet. Why the rules are shared and the code is not is in the [design record](superpowers/specs/2026-11-02-durability-primitives-design.md); how Branchyard implements them is in [durable execution](durability.md).

The model in one sentence: **one append-only journal, with projections of what is true now.** The journal says what happened; the effect ledger, the obligations and liveness say what is true. A projection is never a second source of truth: it is read from the journal and the tables beside it, or it is wrong.

## 1. Turns

| # | Rule | Branchyard |
|---|---|---|
| T1 | A model turn is an effect, never replayed. Recovery never submits a prompt again | `recover.rs`; [recovery](durability.md#recovery) |
| T2 | A turn whose prompt was submitted and whose end was not recorded has an *unknown* outcome, and says so | `End::Lost`; the branch ends `interrupted` |
| T3 | Resuming is re-deciding with what was known, not replaying: the next turn is told what happened, including every effect of the lost turn and what is known of it | `<branchyard-recovered>`, `wake::recovered_note` |
| T4 | Every step records its intent before its effect and its outcome after, keyed by (branch, turn, step); a step with a recorded outcome is not repeated | `steps` table, `begin_step`/`finish_step` |
| T5 | Going back in time keeps derived state consistent with the code: a rewind across a change to the setup inputs runs setup again before the next turn | the rewind step; [rewind](checkpoints.md#rewind) |

## 2. Effects

An effect is one call that changes something outside the machine.

```
staged ──promote──▶ begun ──answer──▶ confirmed ──▶ undone | compensated | undo_failed | expired
   │                  │  └──answer───▶ failed
   └──deny──▶ failed  └──answer lost / turn ended──▶ unknown ──lookup──▶ confirmed | failed
```

| # | Rule | Branchyard |
|---|---|---|
| E1 | An effect's entry is written, durably, before the call | the effect proxy writes `begun` and commits before it forwards |
| E2 | The entry's id is the call's idempotency key upstream | `EffectEntry::id` |
| E3 | `unknown` is a state, not an error. An unknown call is settled by asking the upstream (a lookup by key or captured id), never by calling it again | `reconcile.rs`; an entry with no lookup stays `unknown` and is shown |
| E4 | Every effect has a class (`reversible`, `compensable`, `irreversible`, `read`), declared by the operation, never guessed; one that declares nothing is `irreversible` | `EffectClass`; [effects](effects.md#effect-classes) |
| E5 | An undo is recorded on the original entry, with its deadline | `Undo::deadline_ms` |
| E6 | A call may name the decision it carries out; every call of it in the task sends the same key upstream, and one already made (confirmed, unknown or staged) is refused before it is sent | `EffectEntry::decision_key`, `EffectEntry::key`; [decision keys](effects.md#decision-keys) |
| E7 | An irreversible operation whose fate nothing could settle (no lookup) is never performed on a policy's say-so alone: it is staged by default, and an `allow` becomes an `ask` | `Layer::Unsettleable` in `resolve`; [approvals](effects.md#approvals) |

## 3. Ownership

| # | Rule | Branchyard |
|---|---|---|
| O1 | One owner at a time: a lease with a generation, and every write of the owner checks the generation in the same transaction | `leases`, `Fence`; [leases and fencing](durability.md#leases-and-fencing) |
| O2 | A takeover writes a new generation; exactly one contender wins | `take_over` updates only the observed generation |
| O3 | A fenced-out owner writes nothing more and stops its work | `Error::Fenced`; the heartbeat notices within one beat |
| O4 | Liveness is reported as known, unknown or lost, with when the owner was last heard and until when the lease holds; a reader is never told `running` without it | `BranchInfo::liveness`; [liveness](durability.md#liveness) |
| O5 | A graceful stop stops its turns before the process ends, through the durable cancel, so each ends with a known outcome rather than lost; only a turn that outlasts the grace period is left for recovery | the server's shutdown; [shutdown](durability.md#shutdown) |
| O6 | Lease expiry is written and judged on one clock, the store's: on a shared database, the database's, so owners on several hosts need no synchronized clocks | `Backend::clock_ms`; [leases and fencing](durability.md#leases-and-fencing) |

## 4. Signals and time

| # | Rule | Branchyard |
|---|---|---|
| S1 | A signal (cancel, steered input, an approval's answer) is a durable row bound to the turn it was meant for, never a flag in memory | `cancels`, `steers`, the asks |
| S2 | A deadline is stored with what it limits | `max_duration` with the lease |
| S3 | A timer is a row with a due time and a revision; a due timer is claimed for a lease, delivered at least once to an idempotent handler, and finished only by the revision claimed | `timers` / `by_timers`; [timers](durability.md#timers); its first user paces effect lookups |

## 5. Obligations

| # | Rule | Branchyard |
|---|---|---|
| B1 | What is still owed is one projection over the durable state: approvals, unknown and staged effects, lost turns and owners, blocked, ready and waiting children, parked parents, undo windows | `Yard::obligations`; [obligations](obligations.md) |
| B2 | An obligation is discharged exactly when its source changes; it is never stored separately | `obligations.rs` stores nothing |
| B3 | Each obligation names what deals with it | `Obligation::next` |

## 6. The record and the log

| # | Rule | Branchyard |
|---|---|---|
| P1 | Every write that changes a branch's status appends its status event in the same transaction, so the record's status is the log's last | A lease ends only with an `Ending`, whose fields are private and whose status event is made from the record, so a record cannot be written without it; and each other status write; `Yard::drift` checks it ([the record and the log](durability.md#the-record-and-the-log)) |
| P2 | What the record says of something kept outside the store, such as the commit a branch offers, is read from there again before a step acts on it | `candidate.rs`: `ops::hold` takes a branch as its Git branch is ([what a branch offers](durability.md#what-a-branch-offers)) |

## Conformance scenarios

Each is a scenario either implementation can run against its own store; the Branchyard test that runs it is named. For some of the rules above, `tools/rules.toml` holds the line of Branchyard that keeps the rule and a nightly job undoes it, to see that its test fails ([undoing a rule](ci-gates.md#undoing-a-rule)).

| Scenario | Rules | Branchyard test |
|---|---|---|
| An owner killed after submitting its prompt: recovered, its processes killed, the prompt received once | T1, T2 | `tests/durable.rs` `a_killed_engine_is_recovered_its_harness_killed_and_nothing_resubmitted` |
| The turn after a lost one is told which calls it made and what is known of each | T3 | `tests/effects.rs` `the_turn_after_a_lost_one_is_told_which_calls_it_made` |
| An owner killed at any commit or `git` call of a turn or a merge, or whose write or `git` call fails there: recovered, nothing submitted again, the way on it offers works, the work integrated once. A turn whose `git` call failed ends with the commit that its branch holds | T1, T2, T4, P1, P2 | `fault_sweep.rs`, one test per fault ([the fault sweep](durability.md#the-fault-sweep)) |
| An owner killed between moving a branch and moving the files of a checkout of it, or while it moves them: what uses the checkout next finishes the move, and keeps what was changed since | T2, T4 | `branchyard-workspace` `src/moving.rs`; `fault_sweep.rs` `a_merge_survives_a_crash_after_every_git_call` |
| A split of one task among several agents, its owner killed, or its write or `git` call failed: run again, it ends with the same change, and with every commit an agent made | T1, T2, T4, P1 | `fault_sweep/split.rs`, one test per fault, at every thirteenth point ([the fault sweep](durability.md#the-fault-sweep)) |
| Finished work of several agents landed together, one of whom breaks the check: its owner killed, its write or `git` call failed, a second owner at work beside it, or a commit by hand to the branch they land in or to one of theirs. Each is in once, the branch passes the check at every moment, and only the one at fault gets a turn | T1, T2, T4, O1, P1 | `fault_sweep/landing.rs`, one test per fault, at every thirteenth point ([the fault sweep](durability.md#the-fault-sweep)) |
| Work merged into a branch that has no turn, the owner killed or its write or `git` call failed at any step of that merge: whoever merges the branch next merges that work with it, or the work still says that it is not merged | P2, T4 | `fault_sweep/arrival.rs` `a_childs_work_reaches_main_with_its_leads`, a test per fault |
| A commit made to a branch by hand while an owner merges it, held at any commit or `git` call: the branch says merged only if the target has that commit | P2 | `fault_sweep/arrival.rs` `a_commit_to_a_branch_while_it_is_merged_is_never_left_out` |
| A merge that someone took out of its target again, and the owner that makes it again killed or its write failed at any commit: the branch is merged only if the target has its work | P2 | `fault_sweep/arrival.rs` `a_merge_that_was_undone_is_made_again` |
| A commit that reaches a branch after its check or its reviewer passed it, and before the step that waited for that: a pull request gets the commit that was checked, and a child lands only once its reviewer has seen the newer one | P2 | `branchyard-cli` `tests/pull_requests.rs` `a_commit_made_while_the_check_runs_is_not_pushed_unchecked`; `tests/landing.rs` `a_commit_made_while_children_land_is_reviewed_before_it_lands`; `fault_sweep/landing.rs` `a_piece_that_changed_since_it_was_read_is_not_landed_as_it_was` |
| An owner looks at a branch and stores what it found, held at that write or at a read: another owner takes the branch meanwhile | O1 | `conformance.rs` `amended_as_read`, both backends; `fault_sweep/arrival.rs` `a_look_keeps_nobody_from_a_branch` |
| Two owners acting on one branch, the first held at any commit or `git` call: what is left is what some order of the two explains | O1, O3, P1 | `fault_sweep.rs` `a_merge_and_a_removal_leave_one_story` and the four after it |
| Two owners act on one branch, the first held after any read of its record: what the second did is not undone; a lease is taken from the record as it was read, or not at all | O1 | `conformance.rs` `taken_as_read`, both backends; `fault_sweep.rs` `what_another_engine_does_after_a_read_is_never_undone` |
| A decision about a plan is one transaction with the lease that carries it out: a crash leaves it to be made, or made, and only one of two counts | O1, P1 | `fault_sweep.rs` `a_decision_on_a_plan_survives_a_crash_or_a_failure_at_every_commit`, `a_plan_is_decided_once` |
| An owner killed at any commit of a recovery, or whose write fails there: the next recovery finishes it | T1, T2 | `fault_sweep.rs` `a_turn_survives_a_crash_and_then_one_in_its_recovery`, a test per fault and third of the turn's commits, and `a_merge_survives_a_crash_and_then_one_in_its_recovery` |
| A commit that is durable and reported failed, at any transaction | T1, T4 | `fault_sweep.rs` `postgres::a_turn_survives_a_commit_whose_answer_was_lost_wherever_it_is` |
| A sandbox provider's call cut off, failed, or its answer lost: no sandbox is left, and the turn can be made again | T1, T2 | `fault_sweep/sandbox.rs`, one test per fault |
| The machine stops after any durable commit, and every file is what its last sync left | T2, T4 | `fault_sweep/power.rs` ([when the power goes](durability.md#when-the-power-goes)) |
| A turn that never ran is retried with its own prompt, not an earlier one | T3 | `fault_sweep.rs` `a_second_turn_survives_a_crash_before_every_commit` |
| A recorded step is used, not taken again | T4 | `tests/durable.rs` `a_recorded_snapshot_is_used_when_recovery_finishes_a_turn` |
| A rewind across a changed lockfile runs setup again before the next turn; one that leaves the inputs alone does not | T5 | `tests/workspace.rs` `a_rewind_across_a_changed_lockfile_runs_setup_again_before_the_next_turn` |
| A lost answer is unknown, never retried, and settled by the lookup | E1–E3 | `tests/effects.rs` `a_lost_answer_is_unknown_until_the_lookup_settles_it` |
| A decision whose answer was lost is refused in the next turn; once settled it is still not made again; another decision gets a key of its own | E6 | `tests/effects.rs` `a_decision_is_keyed_upstream_alike_across_turns_and_not_made_twice` |
| A call the gateway describes nothing about is irreversible, and, though a policy allows it, is asked about first | E4, E7 | `tests/effects.rs` `a_call_the_gateway_describes_nothing_about_is_irreversible` |
| Two owners never drive one branch; a cancel from the other reaches the owner | O1, S1 | `tests/durable.rs` `two_yards_never_drive_one_branch_and_a_cancel_reaches_the_other` |
| A write after losing the lease is refused | O3 | `tests/durable.rs` `an_event_of_a_turn_that_lost_its_lease_is_refused` |
| SIGTERM with a turn that never ends: the turn is stopped cleanly within the grace period, its operation finishes, its branch is `interrupted` by the shutdown with no recovery | O5 | `branchyard-server` `tests/signals.rs` `sigterm_stops_the_server_within_its_grace_period` |
| A lease's expiry is the store's clock plus its time to live, on grant and on renewal | O6 | `conformance.rs` `clock`, both backends |
| A held turn reads live from another owner; a dead owner's turn reads lost before recovery | O4 | `tests/durable.rs` (the two tests above); `liveness.rs` unit tests |
| A timer claimed by one holder is not claimed by another until its lease lapses; a finish naming a stale revision deletes nothing | S3 | `conformance.rs` `timers`, both backends |
| A lookup that cannot answer is asked again only after its backoff, and never again once settled | E3, S3 | `tests/effects.rs` `a_lookup_that_cannot_answer_is_asked_again_only_after_its_backoff` |
| After crashes, cancels, merges, rewinds, forks, parks and wakes, every record agrees with its log | P1 | `common::assert_no_drift` in 13 flow tests |
| What a branch owes appears, and disappears when its source settles | B1, B2 | `tests/effects.rs` `obligations_list_what_a_branch_owes_until_its_source_settles` |

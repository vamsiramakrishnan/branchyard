//! Startup reconciliation: turns whose engine stopped.
//!
//! A branch needs recovery when its lease is held by an engine that is no
//! longer running on this host, or whose lease expired, or when its record
//! says `running` and no engine holds its lease at all (a record from an
//! earlier version). Recovery takes the lease over with a new generation,
//! so the stopped engine's writes are fenced from then on, and then:
//!
//! 1. kills the turn's harness process group, only if its leader's pid and
//!    start time still match what was recorded on this host and boot, and
//!    deletes the Substrate actor the turn journaled, if it still exists;
//! 2. reads the turn's journal: a recorded `turn_end` is finished as the
//!    engine would have (the snapshot too, unless it was recorded); a
//!    submitted prompt with no recorded end becomes `interrupted`, its
//!    outcome unknown; a turn that never submitted its prompt becomes
//!    `interrupted` and says the turn never ran. Nothing is ever submitted
//!    again;
//! 3. records an [`Activity::Recovered`] and the final status, and releases
//!    the lease.
//!
//! It also frees names reserved by an engine that stopped before it created
//! the branch: gone from this host, or reserved longer ago than
//! [`crate::state::RESERVATION_TTL`].

use branchyard_support::best_effort;
use std::collections::BTreeSet;

use serde_json::Value;

use crate::engine::{self, Driven, End, STEP_START, STEP_SUBMIT, STEP_TURN_END};
use crate::record::{self, Recorder};
use crate::state::{Begun, Ending, Fence, Lease, LeaseRow, Record, Taken, LEASE_TTL};
use crate::{
    placement, proc, run, Activity, BranchStatus, CutOff, Error, Event, NativeSession,
    RecordedEvent, Recovery, Yard,
};

/// The journaled step that says a turn's recovery was begun before.
const STEP_RECOVERY: &str = "recovery";

/// Recover every branch that needs it. A branch that cannot be recovered
/// does not stop the others; the first such error is returned after all
/// were tried.
pub(crate) fn all(yard: &Yard) -> Result<Vec<Recovery>, Error> {
    let store = yard.store();
    let now = store.backend().clock_ms()?;
    let mut recovered = Vec::new();
    let mut failed = None;
    let leases = store.backend().leases()?;
    if leases.iter().any(|row| row.stale(now).is_some()) {
        finish_moves(yard);
    }
    for row in &leases {
        if let Some(why) = row.stale(now) {
            match lease(yard, row, &why) {
                Ok(done) => recovered.extend(done),
                Err(error) => failed = failed.or(Some(error)),
            }
        }
    }
    let held: BTreeSet<&str> = leases.iter().map(|row| row.branch.as_str()).collect();
    let records = store.list()?;
    crate::candidate::all(yard, &records, &held);
    for record in records {
        if record.info.status == BranchStatus::Running && !held.contains(&*record.info.name) {
            match unowned(yard, record) {
                Ok(done) => recovered.extend(done),
                Err(error) => failed = failed.or(Some(error)),
            }
        }
    }
    // Names reserved by an engine that stopped before creating the branch.
    for row in store.backend().reservations()? {
        if row.stale(now).is_some() {
            if let Err(error) = store.backend().reclaim(&row) {
                failed = failed.or(Some(error));
            }
        }
    }
    // Warm pool slots a stopped process was making or claiming, and
    // directories in the pool with no record.
    crate::pool::reclaim(yard);
    // Services whose owner stopped: what Branchyard started for them. A
    // registry that cannot be read never keeps the repository from
    // opening; `by services gc` says why.
    if yard.has_services() {
        best_effort(
            "reclaim the services of stopped processes",
            yard.reclaim_services(),
        );
    }
    // Effects whose turn stopped between writing the ledger and recording
    // the gateway's answer: unknown, for reconciliation, never retried.
    if let Err(error) = crate::effects::reconcile::orphans(yard, now) {
        failed = failed.or(Some(error));
    }
    match failed {
        Some(error) => Err(error),
        None => Ok(recovered),
    }
}

/// Recover `name` first if a stopped engine holds its lease, so a new turn
/// can start from what is known.
pub(crate) fn stale(yard: &Yard, name: &str) -> Result<(), Error> {
    let store = yard.store();
    let now = store.backend().clock_ms()?;
    for row in store.backend().leases()? {
        if row.branch == name {
            if let Some(why) = row.stale(now) {
                finish_moves(yard);
                lease(yard, &row, &why)?;
            }
        }
    }
    Ok(())
}

/// [`Yard::cut_off`].
pub(crate) fn cut_off(yard: &Yard, name: &str) -> Result<CutOff, Error> {
    settle(yard, name)?;
    let record = yard.store().read(name)?;
    Ok(match record.retry {
        _ if record.info.status == BranchStatus::Running => CutOff::Running,
        None => CutOff::Ended,
        Some(_) if record.stopped => CutOff::Stopped,
        Some(prompt) => CutOff::Prompt(prompt),
    })
}

/// Settle `name` if no live engine is running its turn: a lease a stopped
/// engine left, or a `running` record no engine holds a lease for. Nothing
/// happens while a live engine, in any process, holds its lease.
pub(crate) fn settle(yard: &Yard, name: &str) -> Result<(), Error> {
    let store = yard.store();
    let leases = store.backend().leases()?;
    match leases.iter().find(|row| row.branch == name) {
        Some(row) => {
            if let Some(why) = row.stale(store.backend().clock_ms()?) {
                finish_moves(yard);
                lease(yard, row, &why)?;
            }
        }
        None => {
            let record = match store.read(name) {
                Ok(record) => record,
                // Removed meanwhile: nothing is running.
                Err(Error::UnknownBranch(_)) => return Ok(()),
                Err(error) => return Err(error),
            };
            if record.info.status == BranchStatus::Running {
                unowned(yard, record)?;
            }
        }
    }
    Ok(())
}

/// A merge moves its target branch first, then the folders that have it
/// checked out: bring those along whose engine stopped in between. Done
/// before the lease of that merge ends, so that it is made again if it is
/// cut off here too.
fn finish_moves(yard: &Yard) {
    let _lock = crate::git::lock();
    best_effort("finish the merges cut off", yard.repo.finish_moves());
}

/// Take over `row` and settle its turn.
pub(crate) fn lease(yard: &Yard, row: &LeaseRow, why: &str) -> Result<Option<Recovery>, Error> {
    let store = yard.store();
    let Some(fence) = store.backend().take_over(row, store.owner(), LEASE_TTL)? else {
        // Another engine recovered or renewed it first.
        return Ok(None);
    };
    let mut lease = Lease::new(store.clone(), fence.clone())?;
    // A recovery that fails is made again from the journal by the next one,
    // once: a branch that cannot be recovered at all is released, so that it
    // does not keep the repository from opening.
    lease.leave_to_recovery();
    let backend = store.backend();
    let begun = backend.begin_step(&fence, row.turn, STEP_RECOVERY, &serde_json::json!({}))?;
    let first = matches!(begun, Begun::Fresh);
    if !first {
        lease.release_if_dropped();
    }
    let mut previous_fence = fence.clone();
    previous_fence.generation = row.generation;
    let _capture_cleanup = crate::contract::capture::staging_cleanup(yard, &previous_fence);
    let mut record = match store.read(&row.branch) {
        Ok(record) => record,
        Err(Error::UnknownBranch(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut killed = Vec::new();
    for process in store.backend().processes(&row.branch, row.turn)? {
        if process.host == proc::host() {
            killed.extend(proc::kill_group(process.pgid, &process.start));
        }
    }
    record.stopped = store.backend().cancel_requested(&previous_fence)?.is_some();
    let steps = store.backend().steps(&row.branch, row.turn)?;
    let step = |name: &str| steps.iter().find(|s| s.step == name);
    // A rewind is finished from its journaled intent, never left half-done.
    if let Some(rewind) = step(crate::checkpoint::STEP_REWIND) {
        let recovery = crate::checkpoint::recover(yard, lease, record, &rewind.intent, why)?;
        crate::graph::settled(yard, &row.branch, None);
        return Ok(Some(recovery));
    }
    // What carries the start's marker: a harness spawned just before the
    // engine stopped, whose pid was never recorded, and anything that left
    // the harness's process group.
    // The workspace setup's commands carry a marker of their own.
    for started in [step(STEP_START), step(crate::workspace::STEP_SETUP)]
        .into_iter()
        .flatten()
    {
        let here = started.intent.get("host").and_then(Value::as_str) == Some(proc::host());
        if let (true, Some(marker)) = (here, started.intent.get("spawn").and_then(Value::as_str)) {
            for pid in proc::kill_marked(marker) {
                if !killed.contains(&pid) {
                    killed.push(pid);
                }
            }
        }
    }
    // Nothing of the turn runs any more, so what locks the index is a git
    // command that was killed. It may have kept the files from following a
    // merge ([`finish_moves`]).
    if branchyard_workspace::unlock(&record.info.worktree) {
        finish_moves(yard);
    }
    // Held for a merge, a removal or another step outside any turn. That step
    // says itself how it is made again; the branch is as its last turn or
    // that step left it, and nothing of it was cut off. Its git branch may
    // have moved meanwhile, as when children landed in it.
    let turn = [run::STEP_CREATE, STEP_START, STEP_SUBMIT, STEP_TURN_END];
    if record.info.status != BranchStatus::Running && turn.iter().all(|name| step(name).is_none()) {
        let reason = format!("{why}, outside any turn: the branch is as it was left");
        let recovered = Activity::Recovered {
            reason: reason.clone(),
            killed: killed.clone(),
        };
        let along = best_effort(
            "bring the branch along with its git branch",
            crate::candidate::along(yard, &record),
        )
        .flatten();
        let ending = match &along {
            Some(along) => along.ending(),
            None => Ending::changed(&record, &record.info.status),
        };
        lease.finish(&ending.after(recovered))?;
        if let Some(along) = along {
            record = along.record;
        }
        crate::graph::settled(yard, &row.branch, None);
        return Ok(Some(Recovery {
            branch: row.branch.clone(),
            status: record.info.status,
            reason,
            killed,
        }));
    }
    // The worktree was never finished: nothing ran, and what is there is
    // part of a checkout. Undone, not snapshotted, and made again by the
    // branch's next turn.
    let unfinished = match step(run::STEP_CREATE) {
        Some(create) => create.outcome.is_none(),
        None => {
            record.info.turns == 0
                && record.info.candidate.is_none()
                && !record.info.worktree.exists()
        }
    };
    if unfinished {
        return never_made(yard, lease, record, why, killed).map(Some);
    }
    // Files the turn wrote, or git checked out, may not have reached the disk.
    let restarted = proc::restarted_since(&row.host);
    if restarted {
        run::restore_unsynced(yard, &record, &fence, None)?;
    }
    // Setup cut short: the record still says it is not ready, so the
    // branch's next turn runs it again from the start.
    let setup = match step(crate::workspace::STEP_SETUP) {
        Some(s) if s.outcome.is_none() => {
            "; its workspace setup was cut short and runs again, from the start, before its \
             next turn"
        }
        _ => "",
    };
    let parked = step(crate::snapshots::STEP_PARK).and_then(|s| s.outcome.clone());
    let mut sandbox = step(placement::STEP_SANDBOX)
        .and_then(|s| placement::recover(yard, &record, &s.intent, parked.as_ref()))
        .map(|done| format!("; {done}"))
        .unwrap_or_default();
    if let Some(done) =
        crate::snapshots::recover_steps(yard, &record, step(crate::snapshots::STEP_SNAPSHOT))
    {
        sandbox.push_str(&format!("; {done}"));
    }
    if let Some(done) =
        crate::environments::recover_step(yard, step(crate::environments::STEP_ENVIRONMENT))
    {
        sandbox.push_str(&format!("; {done}"));
    }
    // A turn that had ended is recorded from its worktree, unless that may
    // have lost what the turn wrote before it was committed.
    let kept = !restarted
        || step(engine::STEP_SNAPSHOT).is_some_and(|snapshot| snapshot.outcome.is_some());
    let ended = step(STEP_TURN_END).filter(|_| kept).and_then(|s| {
        let end = serde_json::from_value::<End>(s.outcome.clone()?).ok()?;
        let submitted = s.intent.get("submitted").and_then(Value::as_bool)?;
        Some((end, submitted))
    });
    let prompt = step(STEP_SUBMIT)
        .and_then(|s| s.intent.get("prompt")?.as_str().map(str::to_owned))
        .unwrap_or_else(|| {
            // Never submitted: what the turn was asked for, stored with its
            // lease.
            run::keep_first_prompt(&mut record);
            let asked = record.retry.as_ref();
            asked.unwrap_or(&record.info.prompt).clone()
        });
    let cut_off = ended.is_none();
    let clock = store.backend().clock_ms()?;
    let late = row
        .deadline_ms
        .filter(|deadline| *deadline <= clock)
        .map(|_| "; its max_duration deadline had passed")
        .unwrap_or_default();
    let late = match restarted {
        true => format!("{late}; the machine stopped too, so files written last may be empty"),
        false => late.to_owned(),
    };
    // A turn whose prompt was submitted and whose end is unknown.
    let lost = ended.is_none() && step(STEP_SUBMIT).is_some();
    let before = record.info.candidate.as_ref().map(|c| c.commit.clone());
    let (end, submitted, reason) = match ended {
        Some((end, submitted)) => (
            end,
            submitted,
            format!("{why}; the turn had ended, and recovery recorded its result{late}{sandbox}"),
        ),
        None if step(STEP_SUBMIT).is_some() && step(STEP_TURN_END).is_some() && !kept => {
            let reason = format!(
                "{why}; the turn had ended, and its work was not committed. \
                 `by send {} --retry` submits its prompt again{late}{sandbox}",
                row.branch
            );
            (
                End::Lost {
                    reason: reason.clone(),
                },
                true,
                reason,
            )
        }
        None if step(STEP_SUBMIT).is_some() => {
            let reason = format!(
                "{why}; the prompt had been submitted and the turn's outcome is unknown. \
                 It was not submitted again: `by send {} --retry` submits it again{late}{sandbox}",
                row.branch
            );
            (
                End::Lost {
                    reason: reason.clone(),
                },
                true,
                reason,
            )
        }
        None => {
            let started = match step(STEP_START) {
                Some(_) => "the prompt was submitted",
                None => "the harness was started",
            };
            let reason = format!(
                "{why} before {started}; the turn never ran: `by send {} --retry` runs its \
                 prompt{setup}{sandbox}",
                row.branch
            );
            (
                End::Lost {
                    reason: reason.clone(),
                },
                false,
                reason,
            )
        }
    };
    let mut recorder = Recorder::fenced(&store, &fence, None);
    recorder.record(Activity::Recovered {
        reason: reason.clone(),
        killed: killed.clone(),
    })?;
    let driven = Driven {
        end,
        submitted,
        session: last_session(yard, &row.branch),
        cost: turn_cost(yard, &row.branch),
        metered: metered_turn(yard, &row.branch),
        usage_gaps: 0,
        // What the turn spent as it ran is in the record it wrote.
        live_cost: None,
        held_on: Vec::new(),
        // The engine that held the turn's secrets is gone, so no
        // observation is derived here: the scrubber could not remove the
        // values (`docs/memory.md`, section 2).
        secret_values: Vec::new(),
        turn_from: None,
        instructions_digest: None,
        capabilities_digest: None,
    };
    let finished = (|| {
        engine::conclude(yard, &prompt, &fence, &mut record, &mut recorder, driven)?;
        if let Some(input) = step(STEP_TURN_END).and_then(|step| step.intent.get("wake")) {
            let input = serde_json::from_value::<crate::wake::ParkInput>(input.clone())
                .map_err(|error| Error::State(format!("recover turn wake policy: {error}")))?;
            crate::wake::park(yard, &mut record, &mut recorder, &input)?;
        } else if !cut_off
            && record
                .result_contract
                .as_ref()
                .is_some_and(|contract| contract.capture.is_some())
            && record.grant.as_ref().is_some_and(|grant| grant.can_spawn())
        {
            return Err(Error::Denied("recovery cannot determine a captured managed lead's final turn: its journal has no wake policy; retry the task".into()));
        }
        Ok(())
    })();
    if let Err(error) = finished {
        if first && matches!(error, Error::State(_)) {
            // The store's failure, not the turn's.
            return Err(error);
        }
        record.info.status = BranchStatus::Failed {
            reason: format!("recovery could not finish the turn: {error}"),
        };
    }
    if record
        .result_contract
        .as_ref()
        .is_some_and(|contract| contract.capture.is_some())
        && matches!(
            record.info.status,
            BranchStatus::Ready | BranchStatus::NoChanges | BranchStatus::Merged { .. }
        )
    {
        let receipt = step(crate::contract::CAPTURE_STEP).and_then(|step| step.outcome.as_ref());
        let captured = if step(placement::STEP_SANDBOX).is_some() && receipt.is_none() {
            Err(Error::Denied("artifact recovery has no completed provider-transfer capture receipt; retry the task".into()))
        } else {
            crate::contract::collect_artifacts(yard, &record, &fence)
                .and_then(|_| crate::contract::capture_native(yard, &record, &mut recorder))
        };
        if let Err(error) = captured {
            record.info.status = BranchStatus::Failed {
                reason: error.to_string(),
            };
        }
    }
    // The cut-off turn's prompt, for `by send --retry`.
    if cut_off {
        record.retry = Some(crate::checkpoint::asked_text(&prompt).to_owned());
    }
    if lost {
        // Its next turn's prompt starts with what happened.
        record.lost = Some(reason.clone());
        promote(&mut record, before.as_deref(), &mut recorder)?;
    }
    recorder.finish(lease, &record)?;
    crate::effects::reconcile::orphans_of(yard, &row.branch, clock)?;
    // What waits for it is blocked now, or, if it had settled, may start.
    crate::graph::settled(yard, &row.branch, None);
    Ok(Some(Recovery {
        branch: row.branch.clone(),
        status: record.info.status,
        reason,
        killed,
    }))
}

/// Settle a branch whose engine stopped before its worktree was made.
fn never_made(
    yard: &Yard,
    lease: Lease,
    mut record: Record,
    why: &str,
    killed: Vec<u32>,
) -> Result<Recovery, Error> {
    let store = yard.store();
    let name = record.info.name.clone();
    run::unmake(yard, &record)?;
    let reason = format!(
        "{why} before its worktree was made; the turn never ran: `by send {name} --retry` makes \
         it and runs its prompt"
    );
    run::keep_first_prompt(&mut record);
    record.info.status = BranchStatus::Interrupted;
    let mut recorder = Recorder::fenced(&store, lease.fence(), None);
    recorder.record(Activity::Recovered {
        reason: reason.clone(),
        killed: killed.clone(),
    })?;
    recorder.finish(lease, &record)?;
    crate::graph::settled(yard, &name, None);
    Ok(Recovery {
        branch: name,
        status: record.info.status,
        reason,
        killed,
    })
}

/// Settle the turn of `fence`, whose own engine is alive but could not go on
/// with it because of `error` (a full disk, a store that did not answer), as
/// if that engine had died: its prompt may have been submitted, so what is
/// known comes from its journal and nothing else. The lease is still held in
/// the store ([`Lease::hand_over`]); if this fails too, it lapses, and the
/// next look at the branch recovers it.
pub(crate) fn unrecorded(
    yard: &Yard,
    fence: &Fence,
    error: &Error,
) -> Result<Option<Recovery>, Error> {
    let leases = yard.store().backend().leases()?;
    match leases
        .iter()
        .find(|row| row.branch == fence.branch && row.generation == fence.generation)
    {
        Some(row) => lease(
            yard,
            row,
            &format!("its engine could not record the turn ({error})"),
        ),
        None => Ok(None),
    }
}

/// A delegated child whose lost turn left work in its worktree comes back
/// `ready` with that work as its candidate, not bare `interrupted`: its
/// parent decides what to do with it, and what depends on it is looked at
/// again. A warning says the turn was cut off and the work may be
/// incomplete.
fn promote(
    record: &mut Record,
    before: Option<&str>,
    recorder: &mut Recorder,
) -> Result<(), Error> {
    let delegated = record.info.depth > 0 && record.info.parent.is_some();
    let produced = record
        .info
        .candidate
        .as_ref()
        .is_some_and(|c| Some(c.commit.as_str()) != before);
    if delegated && produced && record.info.status == BranchStatus::Interrupted {
        recorder.record(Activity::Warning(
            "its turn was interrupted when its engine stopped, after it had changed files; \
             recovery committed them as its candidate and it is ready, but the work may be \
             incomplete: review it before integrating"
                .into(),
        ))?;
        record.info.status = BranchStatus::Ready;
    }
    Ok(())
}

/// The highest cumulative cost the harness reported since the turn's prompt,
/// as the engine would have kept it: spend is recorded whether or not the
/// turn's outcome is known.
fn turn_cost(yard: &Yard, name: &str) -> Option<f64> {
    cost_since_prompt(&record::read(&yard.store(), name).ok()?)
}

/// What the turn's calls through the model gateway cost, from the calls
/// it recorded after its gateway started; `None` when it had none.
fn metered_turn(yard: &Yard, name: &str) -> Option<f64> {
    let events = record::read(&yard.store(), name).ok()?;
    let start = events.iter().rposition(|event| {
        matches!(&event.activity, Activity::Model(m)
            if matches!(m.as_ref(), crate::models::ModelActivity::Gateway { .. }))
    })?;
    Some(
        events[start + 1..]
            .iter()
            .filter_map(|event| match &event.activity {
                Activity::Model(m) => match m.as_ref() {
                    crate::models::ModelActivity::Call(call) => call.cost_usd,
                    _ => None,
                },
                _ => None,
            })
            .sum(),
    )
}

fn cost_since_prompt(events: &[RecordedEvent]) -> Option<f64> {
    let start = events
        .iter()
        .rposition(|event| matches!(event.activity, Activity::Prompt(_)))
        .map_or(0, |i| i + 1);
    events[start..]
        .iter()
        .filter_map(|event| match &event.activity {
            Activity::Harness(Event::UsageObserved { usage, .. }) if usage.cumulative => {
                usage.cost_usd
            }
            _ => None,
        })
        .reduce(f64::max)
}

/// The session the harness last reported, which a resumed send needs.
fn last_session(yard: &Yard, name: &str) -> Option<NativeSession> {
    record::read(&yard.store(), name)
        .ok()?
        .into_iter()
        .rev()
        .find_map(|event| match event.activity {
            Activity::Harness(Event::SessionStarted { session, .. }) => Some(session),
            _ => None,
        })
}

/// A `running` record no engine holds a lease for.
fn unowned(yard: &Yard, mut record: Record) -> Result<Option<Recovery>, Error> {
    let store = yard.store();
    let reason = "its record says running but no engine holds its lease: it ran under an \
                  earlier version of Branchyard, or its engine failed without settling it. What \
                  its last turn did is unknown; nothing was submitted again"
        .to_owned();
    let seen = record.clone();
    record.info.status = BranchStatus::Interrupted;
    run::keep_first_prompt(&mut record);
    if record.info.session.is_none() {
        record.info.session = last_session(yard, &record.info.name).map(|s| s.to_string());
    }
    let lease = match store.acquire(&seen, &record) {
        Ok(Taken::Granted(lease)) => lease,
        // An engine started a turn on it meanwhile.
        Ok(Taken::Stale | Taken::Changed) | Err(Error::Running(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    let fence = lease.fence().clone();
    let mut recorder = Recorder::fenced(&store, &fence, None);
    recorder.record(Activity::Recovered {
        reason: reason.clone(),
        killed: Vec::new(),
    })?;
    recorder.finish(lease, &record)?;
    let clock = store.backend().clock_ms()?;
    crate::effects::reconcile::orphans_of(yard, &record.info.name, clock)?;
    crate::graph::settled(yard, &record.info.name, None);
    Ok(Some(Recovery {
        branch: record.info.name,
        status: record.info.status,
        reason,
        killed: Vec::new(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use branchyard_harness::Usage;

    fn usage(cumulative: bool, cost: f64) -> RecordedEvent {
        RecordedEvent {
            at_ms: 0,
            activity: Activity::Harness(Event::UsageObserved {
                turn: None,
                usage: Usage {
                    cumulative,
                    cost_usd: Some(cost),
                    ..Usage::default()
                },
            }),
        }
    }

    fn prompt() -> RecordedEvent {
        RecordedEvent {
            at_ms: 0,
            activity: Activity::Prompt("p".into()),
        }
    }

    #[test]
    fn a_recovered_turn_keeps_the_highest_cumulative_cost_since_its_prompt() {
        let events = [
            prompt(),
            usage(true, 5.0),
            prompt(),
            usage(true, 1.0),
            usage(false, 9.0),
            usage(true, 2.5),
            usage(true, 2.0),
        ];
        assert_eq!(cost_since_prompt(&events), Some(2.5));
        assert_eq!(cost_since_prompt(&events[..3]), None, "none reported yet");
        assert_eq!(cost_since_prompt(&[]), None);
    }
}

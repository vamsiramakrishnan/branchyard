//! Landing: the engine integrates a delegated child into its parent once
//! the child's work is ready, so a parent delegates and is resumed instead
//! of integrating each child itself.
//!
//! A child spawned with `land` (`by spawn --land`, a plan's `"land":
//! true`) is landed while its parent waits on its children
//! ([`crate::BranchStatus::WaitingOnChildren`]) or is idle (its turn ended
//! `ready` or `no_changes`, as when it delegated from outside a harness):
//! when the child's turn ends `ready` with a candidate, the engine
//! integrates it into the parent's git branch as `by integrate` would, the
//! check on the exact merge included, and the dependents waiting for it to
//! be integrated start. A parent running a turn receives it when that turn
//! ends. A parent whose
//! turn ends while such a child is ready waits on it too, so its work lands
//! before the parent is woken ([`crate::wake::park`]). The parent's wake
//! then has the landed work in its branch and its candidate, and says what
//! landed and what did not ([`wake_lines`]).
//!
//! Children that are ready at once land together: they are merged, their
//! check runs once on the result, and the parent's branch moves once. Those
//! that share their parent's check (they inherited it) wait until none of
//! the others left to land with it still runs, since a whole-suite check may
//! pass only with all of them. Of the others, those with the same check of
//! their own, or with none, go together.
//!
//! When the check fails on several, fewer are tried at a time (`search`):
//! those it passes on land, and the one that breaks it is found, instead of
//! holding up the others. Where children share their parent's check, that
//! needs a check that passes on the parent's branch without them; one that
//! does not says nothing of any of them alone.
//!
//! A child given a reviewer ([`crate::review`]) is reviewed first, each
//! time it is ready with a candidate no reviewer approved.
//!
//! A child that cannot land is sent a turn to make it land, at most
//! [`FIXES`] times: its work conflicts with the parent's branch (merge the
//! parent's branch and resolve), its own check fails on the merge (fix it),
//! it changed paths outside those it owns ([`crate::scope`]; undo them), or
//! its reviewer asked for changes (make them, or say why not).
//! After that, or when integrating failed for another reason, it is left
//! for its parent, and the wake says why. So are children that share a check
//! which says nothing of any of them alone.
//!
//! A child that has merged a sibling's branch has the sibling's work of that
//! time, which the sibling may have changed since. It is not asked to undo it,
//! nor to fix it: it lands with the sibling, or after it, and is left for its
//! parent when the sibling is ([`Waits`]).
//!
//! A child whose agent stopped before it finished (at a limit, failed,
//! interrupted, or cut off with its engine: [`half_done`]) does not land:
//! its parent hears what it left behind ([`wake_lines`]). `by split`, which
//! gives such a piece to its lead to finish, joins what the agent had
//! written first ([`join`]).
//!
//! The parent's lease is held while its children land, so no turn or wake
//! starts and nothing settles it in between. Whoever looks at the parent
//! next ([`crate::wake::look`]) lands what is ready first, then wakes it if
//! it waits. A child that is ready while others land finds the parent held,
//! so whoever lands looks again before it stops ([`settle`]).

mod group;
mod hints;
mod search;

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::delegation::Delegate;
use crate::projection::lock;
use crate::record::Recorder;
use crate::review::{ReviewSpec, Verdict};
use crate::scope::Stray;
use crate::state::{Ending, Lease, Record, Store};
use crate::{git, Activity, BranchStatus, CandidateInfo, Error, MergedAll, TaskOptions, Yard};

/// Turns the engine sends one child to make its work land before it leaves
/// the child for its parent.
pub const FIXES: u32 = 2;

/// The most reviewers that read children's work at once.
const REVIEWS: usize = 4;

/// More passes over a parent's children than landing them takes, so that a
/// mistake in it cannot go on forever: each lands a child, has it reviewed,
/// sends it one of its few turns, or leaves it.
const PASSES: usize = 1000;

/// Characters of a failed check's output a fix turn quotes.
const OUTPUT_SHOWN: usize = 2000;

/// Characters of a reviewer's findings a landing note quotes; the fix turn
/// has them all.
const NOTE_SHOWN: usize = 600;

/// What became of a child its parent left to the engine to land, as
/// `inspect` shows it.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Landing {
    /// Turns the engine sent it to make its work land.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub fixes: u32,
    /// Its latest landing: where it landed, or why it has not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// The engine stopped trying: its parent decides what to do with it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub left: bool,
    /// The candidate its reviewer approved, so it is not reviewed again
    /// until its work changes (`crate::review`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed: Option<String>,
    /// Its agent stopped before it finished, and its parent joins what it
    /// had written and finishes it. What waits for this branch goes on
    /// waiting meanwhile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unfinished: Option<Unfinished>,
    /// The siblings that land before it, or with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waits: Option<Waits>,
}

/// What a child that is ready waits for before it lands.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Waits {
    /// The siblings whose work it has merged and its parent's branch does not
    /// have yet.
    pub on: Vec<String>,
    /// The candidate that has their work. With another one it is looked at
    /// again.
    pub candidate: String,
}

/// How a child's agent stopped before it finished.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Unfinished {
    /// Why, in words that follow it: `ran out of money (--budget-usd)`.
    pub why: String,
    /// The turn that stopped. A branch that ran again since is judged by how
    /// that later turn ended.
    pub turn: u32,
}

fn is_zero(value: &u32) -> bool {
    *value == 0
}

/// Whether `record` was left to the engine to land.
pub(crate) fn wanted(record: &Record) -> bool {
    record.grant.as_ref().is_some_and(|grant| grant.land)
}

/// Whether the engine lands `record` now: its parent left it to the
/// engine, its turn ended `ready` with a candidate, and it was not left for
/// its parent.
pub(crate) fn pending(record: &Record) -> bool {
    wanted(record)
        && record.info.status == BranchStatus::Ready
        && record.info.candidate.is_some()
        && !half_done(record)
        && !record.landing.as_ref().is_some_and(|landing| landing.left)
}

/// Whether an engine stopped during `record`'s last turn. Recovery leaves it
/// `ready` with what the turn had written, which may be half of it: it does
/// not land until its prompt has run again, or its parent takes it as it is.
pub(crate) fn half_done(record: &Record) -> bool {
    record.retry.is_some()
}

/// Why `record`'s agent stopped before it finished, if it did: in its last
/// turn, however recovery left it.
pub(crate) fn stopped(record: &Record) -> Option<String> {
    use crate::operations::stop_text;
    match &record.info.status {
        status @ (BranchStatus::BudgetExceeded { .. }
        | BranchStatus::Interrupted
        | BranchStatus::Failed { .. }) => stop_text(status),
        _ if half_done(record) => stop_text(&BranchStatus::Interrupted),
        _ => None,
    }
}

/// Why the agent of `record` stopped before it finished the work that its
/// parent joins and finishes ([`join`]). No longer so once it ran again.
pub(crate) fn unfinished(record: &Record) -> Option<&str> {
    let stop = record.landing.as_ref()?.unfinished.as_ref()?;
    (stop.turn == record.info.turns).then_some(stop.why.as_str())
}

/// Whether the engine may still land `record`: now, or once it settles.
fn may_land(record: &Record) -> bool {
    wanted(record) && (still_working(&record.info.status) || pending(record))
}

/// The siblings that `record` waits for, as it is now, before it lands.
fn waits_on(record: &Record) -> &[String] {
    let candidate = record.info.candidate.as_ref().map(|c| c.commit.as_str());
    match record.landing.as_ref().and_then(|l| l.waits.as_ref()) {
        Some(waits) if candidate == Some(waits.candidate.as_str()) => &waits.on,
        _ => &[],
    }
}

/// Whether `record` is idle with its turn ended (`ready` or `no_changes`),
/// not waiting on its children: what is ready under it lands without its
/// being woken, as when it delegated from outside a harness (`by delegate
/// --parent`, the SDK) or its envelope allows it no wakes.
pub(crate) fn idle(record: &Record) -> bool {
    matches!(
        record.info.status,
        BranchStatus::Ready | BranchStatus::NoChanges
    )
}

/// Whether children may land into `record` now: it waits on them, or it is
/// idle.
fn receiving(record: &Record) -> bool {
    crate::wake::is_parked(&record.info.status) || idle(record)
}

/// The children of `parent` waiting to land, oldest first, as the store
/// has them now: a record read before its turn spawned them does not list
/// them.
pub(crate) fn pending_children(store: &Store, parent: &str) -> Vec<String> {
    let Ok(Some(parent)) = store.backend().read(parent) else {
        return Vec::new();
    };
    parent
        .info
        .children
        .iter()
        .filter(|child| {
            store
                .backend()
                .read(child)
                .ok()
                .flatten()
                .is_some_and(|record| pending(&record))
        })
        .cloned()
        .collect()
}

/// What one pass over a parent's children came to.
enum Swept {
    /// A child landed, was approved or sent a turn to fix its work, or was
    /// left for the parent.
    Progress,
    /// None of that, with these ready to land.
    Nothing(Landable),
    /// The parent does not receive children now, or something else holds it.
    NotNow,
}

/// Children that are ready to land, by name, each with its candidate.
type Landable = BTreeSet<(String, String)>;

/// Land what is ready under parked `parent`, and again while that makes
/// progress (a turn sent to fix a child may end meanwhile, leaving it ready
/// again) or while more is ready than the last pass saw: an engine whose
/// child is ready during a pass finds the parent held, and leaves it to this
/// one. A failure is recorded on the parent's log; what it left pending is
/// landed at the next look.
pub(crate) fn settle(yard: &Yard, parent: &str, given: Option<&TaskOptions>) {
    for _ in 0..PASSES {
        match sweep(yard, parent, given) {
            Ok(Swept::Progress) => {}
            Ok(Swept::Nothing(seen)) if !landable(&yard.store(), parent).is_subset(&seen) => {}
            Ok(Swept::Nothing(_) | Swept::NotNow) => break,
            Err(error) => {
                note(
                    &yard.store(),
                    parent,
                    parent,
                    format!("landing its children failed: {error}"),
                    true,
                );
                break;
            }
        }
    }
}

/// One pass over `parent`'s children waiting to land, holding its lease.
fn sweep(yard: &Yard, parent: &str, given: Option<&TaskOptions>) -> Result<Swept, Error> {
    let store = yard.store();
    let Some(record) = store.backend().read(parent)? else {
        return Ok(Swept::NotNow);
    };
    if !receiving(&record) || pending_children(&store, parent).is_empty() {
        return Ok(Swept::NotNow);
    }
    let (held, lease) = match crate::ops::hold(yard, parent) {
        Ok(held) => held,
        // Another look is landing them, its wake is starting, or a turn of
        // it is.
        Err(Error::Running(_)) => return Ok(Swept::NotNow),
        Err(error) => return Err(error),
    };
    if !receiving(&held) {
        lease.release()?;
        return Ok(Swept::NotNow);
    }
    let landed = land(yard, &held, given);
    let_go(yard, &held, lease)?;
    landed
}

/// End the hold on `held`, whose branch its children may have moved: its
/// candidate is what its branch now holds, so it is truthful whether it is
/// woken or settles as its turn ended.
fn let_go(yard: &Yard, held: &Record, lease: Lease) -> Result<(), Error> {
    match refreshed(yard, held) {
        // An idle branch that had nothing to integrate has now.
        Ok(Some((record, candidate))) => lease.finish(
            &Ending::changed(&record, &held.info.status).after(Activity::Snapshot(candidate)),
        ),
        Ok(None) => lease.release(),
        Err(error) => {
            lease.release()?;
            Err(error)
        }
    }
}

/// Join `names`, children of `parent`, whatever the parent's state and
/// theirs: work an agent left unfinished, which the parent goes on from,
/// and finished work that did not land because the parent had stopped. All
/// at once, else each alone, so one that cannot be joined (it conflicts, or
/// changed paths it does not own) keeps none of the others out; its landing
/// says why, and its work stays on its branch.
///
/// That a child is unfinished is on its record before its work is in the
/// parent's branch: an engine that stops in between leaves none that looks
/// done, and nothing that waits for it starts from half of it.
pub(crate) fn join(yard: &Yard, parent: &str, names: &[String]) -> Result<(), Error> {
    for name in names {
        let record = yard.store().read(name)?;
        if let Some(why) = stopped(&record) {
            let turn = record.info.turns;
            update_landing(yard, name, |l| {
                l.unfinished = Some(Unfinished { why, turn })
            })?;
        }
    }
    let (held, lease) = crate::ops::hold(yard, parent)?;
    let joined = join_each(yard, &held, names);
    let_go(yard, &held, lease)?;
    joined
}

fn join_each(yard: &Yard, parent: &Record, names: &[String]) -> Result<(), Error> {
    let store = yard.store();
    let target = &parent.info.git_branch;
    let mut joined = Vec::new();
    let mut refused = Vec::new();
    match crate::integrate::merge_many(yard, names, target) {
        Ok(merged) => joined = merged.branches,
        Err(_) => {
            for name in names {
                match crate::integrate::merge_many(yard, std::slice::from_ref(name), target) {
                    Ok(merged) => joined.extend(merged.branches),
                    Err(error) => refused.push((name, unjoined(yard, target, name, error)?)),
                }
            }
        }
    }
    for merged in joined {
        let short = &merged.commit[..merged.commit.len().min(10)];
        let text = match unfinished(&store.read(&merged.branch)?) {
            None => format!("landed in {target} at {short}"),
            Some(_) => format!("joined, unfinished, in {target} at {short}"),
        };
        update_landing(yard, &merged.branch, |l| {
            l.note = Some(text.clone());
            l.left = false;
        })?;
        note(&store, &parent.info.name, &merged.branch, text, false);
    }
    for (name, why) in refused {
        leave(yard, parent, &store.read(name)?, why)?;
    }
    Ok(())
}

/// Why `name`'s work could not be joined in `target`, in one line.
fn unjoined(yard: &Yard, target: &str, name: &str, error: Error) -> Result<String, Error> {
    let files = match error {
        Error::Conflict { files } | Error::ConflictBetween { files, .. } => files,
        other => {
            let head = head_of(yard, target)?;
            return Ok(
                match crate::scope::strays(yard, &yard.store().read(name)?, &head, &[])? {
                    Some(stray) if stray.paths().is_empty() => {
                        format!("it {}", crate::scope::needs(name, &stray.of))
                    }
                    Some(stray) => Fix::from(stray).reason(target),
                    None => other.to_string(),
                },
            );
        }
    };
    let conflict = Fix::Conflict {
        files,
        against: Vec::new(),
    };
    Ok(conflict.reason(target))
}

fn head_of(yard: &Yard, target: &str) -> Result<String, Error> {
    git::local_branch(yard.root(), target)?
        .ok_or_else(|| Error::Git(format!("{target} is missing")))
}

/// The reviewer that `child` still has to pass, and its candidate: `None`
/// when it has none, or one approved this candidate already.
fn to_review(child: &Record) -> Option<(&ReviewSpec, &CandidateInfo)> {
    let (spec, candidate) = (crate::review::of(child)?, child.info.candidate.as_ref()?);
    let approved = child.landing.as_ref().and_then(|l| l.reviewed.as_deref());
    (approved != Some(candidate.commit.as_str())).then_some((spec, candidate))
}

/// The paths `child` changed.
fn changed(yard: &Yard, child: &Record) -> Result<Vec<String>, Error> {
    match &child.info.candidate {
        Some(candidate) => git::changed_paths(yard.root(), &child.info.base, &candidate.commit),
        None => Ok(Vec::new()),
    }
}

/// Land each batch of `parent`'s children that is ready; see [`sweep`].
fn land(yard: &Yard, parent: &Record, given: Option<&TaskOptions>) -> Result<Swept, Error> {
    let store = yard.store();
    let options = parent_options(yard, parent, given);
    let delegate =
        crate::delegation::trusted(yard, &parent.info.name, options.clone().unwrap_or_default())?;
    let pass = Pass {
        yard,
        parent,
        delegate,
        options,
    };
    let children: Vec<Record> = parent
        .info
        .children
        .iter()
        .filter_map(|child| store.backend().read(child).ok().flatten())
        .collect();
    let deps = store.graph().dependencies(&parent.info.name)?;
    let batches = batches(&children, &deps);
    let seen = named_in(&batches);
    let mut progress = false;
    for mut batch in batches {
        pass.skip_what_waits_for_a_turn(&mut batch)?;
        if batch.children.is_empty() {
            continue;
        }
        // One that shares its check with none here is as one with its own.
        progress |= match batch.shared && batch.children.len() > 1 {
            true => pass.land_shared(&batch.children)?,
            false => pass.land_ready(&batch.children)?,
        };
    }
    Ok(match progress {
        true => Swept::Progress,
        false => Swept::Nothing(seen),
    })
}

/// One pass over what is ready under `parent`, whose lease is held.
struct Pass<'a> {
    yard: &'a Yard,
    parent: &'a Record,
    delegate: Delegate,
    /// What the turns it starts run with; `None` when this process has none,
    /// and starts none.
    options: Option<TaskOptions>,
}

impl Pass<'_> {
    /// Take out of `batch` those that this process found to need a turn
    /// that it cannot send them, if nothing changed since: whoever waits for
    /// their parent looks every second. Children that share a check are
    /// tried together, so they go when nothing changed for any of them.
    fn skip_what_waits_for_a_turn(&self, batch: &mut Batch<'_>) -> Result<(), Error> {
        if self.options.is_some() {
            return Ok(());
        }
        let mut waiting = Vec::new();
        for child in &batch.children {
            let (name, on) = (&child.info.name, waits_on(child));
            let known = lock(&self.yard.hub.unlanded).get(name).cloned();
            waiting.push(match on.is_empty() {
                true => known.is_some() && known == self.as_it_is(child)?,
                false => self.all_may_land(on, name)?,
            });
        }
        if batch.shared && waiting.contains(&false) {
            return Ok(());
        }
        let mut waiting = waiting.into_iter();
        batch.children.retain(|_| waiting.next() != Some(true));
        Ok(())
    }

    /// What decides whether `child` lands: its candidate, and where its
    /// parent's branch is.
    fn as_it_is(&self, child: &Record) -> Result<Option<(String, String)>, Error> {
        let Some(candidate) = &child.info.candidate else {
            return Ok(None);
        };
        let head = head_of(self.yard, &self.parent.info.git_branch)?;
        Ok(Some((candidate.commit.clone(), head)))
    }

    /// Land `children`, whose check is each one's own, or who have none:
    /// those that need no review now, and then have the others reviewed.
    fn land_ready(&self, children: &[&Record]) -> Result<bool, Error> {
        let (due, ready): (Vec<&Record>, Vec<&Record>) = children
            .iter()
            .partition(|child| to_review(child).is_some());
        let mut progress = !ready.is_empty() && self.land_group(&ready, None)?;
        let head = head_of(self.yard, &self.parent.info.git_branch)?;
        let mut to_read = Vec::new();
        for child in due {
            match crate::scope::strays(self.yard, child, &head, &[])? {
                Some(stray) => progress |= self.strayed(child, stray)?,
                None => to_read.push(child),
            }
        }
        Ok(self.review(&to_read)? || progress)
    }

    /// `child` would bring in what is not its to change.
    fn strayed(&self, child: &Record, stray: Stray) -> Result<bool, Error> {
        match stray.paths().is_empty() {
            true => self.goes_with(child, stray.of),
            false => self.fix(child, stray.into()),
        }
    }

    /// `child` has merged the work of its siblings `on`, which the parent's
    /// branch does not have: it lands after them. When one of them is not
    /// going to land, or waits for `child` in turn, they are left for the
    /// parent, who can integrate them at once.
    fn goes_with(&self, child: &Record, on: Vec<String>) -> Result<bool, Error> {
        let name = &child.info.name;
        if !self.all_may_land(&on, name)? {
            let why = format!("it {}", crate::scope::needs(name, &on));
            return leave(self.yard, self.parent, child, why);
        }
        let Some(candidate) = &child.info.candidate else {
            return Ok(false);
        };
        let text = format!("waits for {}, whose work it has merged", on.join(", "));
        let waits = Waits {
            on,
            candidate: candidate.commit.clone(),
        };
        let mut new = false;
        update_landing(self.yard, name, |l| {
            new = l.waits.as_ref() != Some(&waits);
            l.waits = Some(waits);
            l.note = Some(text.clone());
        })?;
        if new {
            let parent = &self.parent.info.name;
            note(&self.yard.store(), parent, name, text, false);
        }
        Ok(new)
    }

    /// Whether each of the siblings `on` may still land, and all that they
    /// wait for, without waiting for `child`.
    fn all_may_land(&self, on: &[String], child: &str) -> Result<bool, Error> {
        let store = self.yard.store();
        let (mut next, mut seen) = (on.to_vec(), BTreeSet::new());
        while let Some(name) = next.pop() {
            if name == child {
                return Ok(false);
            }
            if !seen.insert(name.clone()) {
                continue;
            }
            match store.backend().read(&name)? {
                Some(sibling) if may_land(&sibling) => next.extend_from_slice(waits_on(&sibling)),
                _ => return Ok(false),
            }
        }
        Ok(true)
    }

    /// Land `children`, several who share their parent's check: all of them,
    /// or, if it fails on them and passes without them, those it passes on.
    fn land_shared(&self, children: &[&Record]) -> Result<bool, Error> {
        let (yard, parent) = (self.yard, self.parent);
        let target = &parent.info.git_branch;
        // A change outside the paths it owns keeps a child out, whatever
        // its check says; the others wait for it. The candidates of those
        // before it do not count, so a sibling that merged an earlier one to
        // resolve a conflict is not blamed for that one's files.
        let head = head_of(yard, target)?;
        let mut strays = Vec::new();
        let mut earlier: Vec<String> = Vec::new();
        for child in children {
            if let Some(stray) = crate::scope::strays(yard, child, &head, &earlier)? {
                // Those whose work it has may land with it.
                let here = |name: &String| children.iter().any(|c| c.info.name == *name);
                if !stray.paths().is_empty() || !stray.of.iter().all(here) {
                    strays.push((*child, stray));
                }
            }
            earlier.extend(child.info.candidate.iter().map(|c| c.commit.clone()));
        }
        let mut progress = false;
        if !strays.is_empty() {
            for (child, stray) in strays {
                progress |= self.strayed(child, stray)?;
            }
            return Ok(progress);
        }
        let due: Vec<&Record> = children
            .iter()
            .copied()
            .filter(|child| to_review(child).is_some())
            .collect();
        if !due.is_empty() {
            return self.review(&due);
        }
        let names: Vec<String> = children.iter().map(|r| r.info.name.clone()).collect();
        // Merged directly, not through the parent's own `integrate`: an
        // attempt that fails is the engine's, not a call the parent made.
        let merged = group::unless_moved(|| crate::integrate::merge_many(yard, &names, target));
        match merged {
            Ok(merged) => {
                self.landed(&merged)?;
                Ok(true)
            }
            // Something started a turn of one of them: it lands when it
            // settles again.
            Err(Error::Running(_)) => Ok(false),
            Err(Error::ConflictBetween {
                branch,
                merged,
                files,
                ..
            }) => {
                let against: Vec<String> = merged
                    .iter()
                    .map(|sibling| {
                        children
                            .iter()
                            .find(|r| r.info.name == *sibling)
                            .map_or_else(|| format!("by/{sibling}"), |r| r.info.git_branch.clone())
                    })
                    .collect();
                if let Some(child) = children.iter().find(|r| r.info.name == branch) {
                    return self.fix(child, Fix::Conflict { files, against });
                }
                for child in children {
                    let with = match against.is_empty() {
                        true => target.clone(),
                        false => against.join(", "),
                    };
                    let why = format!(
                        "{branch} conflicted with {with} in {}",
                        crate::scope::named(&files)
                    );
                    progress |= leave(yard, parent, child, why)?;
                }
                Ok(progress)
            }
            Err(error @ (Error::CheckFailed { .. } | Error::CheckTimedOut { .. })) => {
                let check = children.iter().find_map(|child| child.check.as_deref());
                // Where it passes without them, it can tell them apart.
                if let Some(true) = check
                    .map(|check| crate::integrate::passes(yard, target, check))
                    .transpose()?
                {
                    return self.land_group(children, Some((error, head)));
                }
                self.leave_together(children, &error)
            }
            Err(error) => {
                for child in children {
                    let why = format!("integrating it failed: {error}");
                    progress |= leave(yard, parent, child, why)?;
                }
                Ok(progress)
            }
        }
    }

    /// Have some of `children` reviewed, all at once: each gets a reviewer
    /// that reads its work. Whoever is approved lands on the next pass, from
    /// a fresh record.
    fn review(&self, children: &[&Record]) -> Result<bool, Error> {
        let (yard, parent) = (self.yard, self.parent);
        let store = yard.store();
        if self.options.is_none() {
            return Ok(false);
        }
        let mut progress = false;
        let mut reviews = Vec::new();
        let mut taken: BTreeSet<String> = BTreeSet::new();
        for child in children {
            if reviews.len() == REVIEWS {
                break;
            }
            let Some((spec, candidate)) = to_review(child) else {
                continue;
            };
            // Its verdict could not be recorded while another engine has it,
            // and may be on work that is changing.
            match crate::ops::hold(yard, &child.info.name) {
                Ok((_, lease)) => lease.release()?,
                Err(Error::Running(_)) => continue,
                Err(error) => return Err(error),
            }
            let reviewer = crate::names::plan_one(
                &store,
                yard.root(),
                None,
                &format!("review {}", child.info.name),
                &taken,
            )?;
            taken.insert(reviewer.clone());
            reviews.push((*child, spec, candidate, reviewer));
        }
        let outcomes: Vec<_> = std::thread::scope(|scope| {
            let running: Vec<_> = reviews
                .into_iter()
                .map(|(child, spec, candidate, reviewer)| {
                    let review = scope.spawn(move || {
                        crate::review::run_as(yard, &self.delegate, parent, child, spec, reviewer)
                    });
                    (child, spec, candidate, review)
                })
                .collect();
            running
                .into_iter()
                .map(|(child, spec, candidate, review)| {
                    let outcome = review
                        .join()
                        .unwrap_or_else(|_| Err(Error::Harness("review thread panicked".into())));
                    (child, spec, candidate, outcome)
                })
                .collect()
        });
        for (child, spec, candidate, outcome) in outcomes {
            match outcome {
                Ok((Verdict::Approve, reviewer)) => {
                    let text = format!("its reviewer on {} approved it", spec.harness);
                    let commit = candidate.commit.clone();
                    let recorded = update_landing(yard, &child.info.name, |l| {
                        l.reviewed = Some(commit);
                        l.note = Some(text.clone());
                    })?;
                    if recorded {
                        note(
                            &store,
                            &parent.info.name,
                            &child.info.name,
                            format!("{text} (its review: by log {reviewer})"),
                            false,
                        );
                    }
                    progress |= recorded;
                }
                Ok((Verdict::Changes(findings), _)) => {
                    let why = Fix::Review {
                        harness: spec.harness.clone(),
                        findings,
                    };
                    progress |= self.fix(child, why)?;
                }
                Err(error) => {
                    let why = format!("its review could not be done: {error}");
                    progress |= leave(yard, parent, child, why)?;
                }
            }
        }
        Ok(progress)
    }

    /// What follows landing the branches of `merged`: what waited for them
    /// to be integrated starts, the outcome store learns the merge, and
    /// other children that the parent's branch now contains are merged too.
    fn landed(&self, merged: &MergedAll) -> Result<(), Error> {
        let (yard, parent) = (self.yard, &self.parent.info.name);
        for branch in &merged.branches {
            let short = &branch.commit[..branch.commit.len().min(10)];
            let text = format!("landed in {} at {short}", merged.target);
            update_landing(yard, &branch.branch, |l| {
                l.note = Some(text.clone());
                l.left = false;
                l.waits = None;
            })?;
            note(&yard.store(), parent, &branch.branch, text, false);
        }
        for branch in &merged.branches {
            crate::graph::settled(yard, &branch.branch, self.options.as_ref());
            branchyard_support::best_effort(
                "record the fleet outcome",
                crate::fleet::observe(yard, &branch.branch, None),
            );
        }
        crate::integrate::reconcile_children(yard, parent);
        Ok(())
    }

    /// Leave `children` for the parent: their check failed on them together,
    /// and nothing says which of them is at fault.
    fn leave_together(&self, children: &[&Record], error: &Error) -> Result<bool, Error> {
        let (summary, tail) = check_failure(error, &self.parent.info.git_branch);
        let output = output_of(error);
        let stored = (!output.is_empty() && crate::context_sidecar::is_local_record(self.parent))
            .then(|| {
                crate::context_sidecar::offload_text(
                    &self.parent.info.worktree,
                    &format!("check-{}", self.parent.info.name),
                    output,
                )
            })
            .flatten()
            .map(|h| {
                format!(
                    " (full check output {} bytes: `ctx get {}`)",
                    h.total_bytes, h.ref_id
                )
            })
            .unwrap_or_default();
        let mut paths = BTreeMap::new();
        for (index, child) in children.iter().enumerate() {
            paths.insert(index, changed(self.yard, child)?);
        }
        let named: Vec<String> = hints::named(output, &paths)
            .into_iter()
            .filter_map(|index| Some(children.get(index)?.info.name.clone()))
            .collect();
        let hint = match named.is_empty() || named.len() == children.len() {
            true => String::new(),
            false => format!(
                "; its output names files that {} changed",
                crate::scope::named(&named)
            ),
        };
        let ended = excerpt(&tail);
        let mut left = false;
        for child in children {
            let others: Vec<&str> = children
                .iter()
                .filter(|r| r.info.name != child.info.name)
                .map(|r| r.info.name.as_str())
                .collect();
            left |= leave(
                self.yard,
                self.parent,
                child,
                format!(
                    "{summary} with {} merged together, the siblings it shares its check with, \
                     and it fails without them too, so which of them is at fault is yours to \
                     find: integrate them yourself once fixed{stored}{hint}{ended}",
                    others.join(", ")
                ),
            )?;
        }
        Ok(left)
    }

    /// `child`'s check failed on its work alone, as `error` says; `others`
    /// broke it as well, each alone.
    fn broken_check(&self, child: &Record, error: &Error, others: Vec<String>) -> Fix {
        let (summary, mut tail) = check_failure(error, &self.parent.info.git_branch);
        let output = output_of(error);
        if output.chars().count() > OUTPUT_SHOWN && crate::context_sidecar::is_local_record(child) {
            if let Some(handle) = crate::context_sidecar::offload_text(
                &child.info.worktree,
                &format!("check-{}", child.info.name),
                output,
            ) {
                tail.push_str(&format!(
                    "\n\n[Full check output ({} bytes) stored in Straitjacket handle `{}`; \
                     inspect with `ctx get {}`]",
                    handle.total_bytes, handle.ref_id, handle.ref_id
                ));
            }
        }
        Fix::Check {
            summary,
            tail,
            others,
        }
    }

    /// Say on the parent's log what concerns several of its children.
    fn note_of_all(&self, outcome: String) {
        let parent = &self.parent.info.name;
        note(&self.yard.store(), parent, parent, outcome, false);
    }
}

/// What is known of a failed check's output, its end.
fn output_of(error: &Error) -> &str {
    match error {
        Error::CheckFailed { output_tail, .. } | Error::CheckTimedOut { output_tail, .. } => {
            output_tail.trim_end()
        }
        _ => "",
    }
}

/// Whether a shared-check sibling is still in progress (including awaiting
/// plan approval) and should keep independent siblings from landing alone.
fn still_working(status: &BranchStatus) -> bool {
    crate::wake::unsettled(status) || matches!(status, BranchStatus::AwaitingPlanApproval)
}

/// Descendants in `parent`'s task graph that cannot start until at least one
/// branch in `ready` is integrated: direct `After::Integrated` dependents of
/// `ready`, plus anything transitively depending on them.
fn blocked_on_integration<'a>(
    ready: &BTreeSet<&'a str>,
    deps: &'a [crate::graph::Dependency],
) -> BTreeSet<&'a str> {
    let mut blocked: BTreeSet<&'a str> = deps
        .iter()
        .filter(|dep| {
            dep.after == crate::graph::After::Integrated
                && ready.contains(dep.prerequisite.as_str())
        })
        .map(|dep| dep.dependent.as_str())
        .collect();
    loop {
        let mut added = false;
        for dep in deps {
            if blocked.contains(dep.prerequisite.as_str()) && blocked.insert(dep.dependent.as_str())
            {
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    blocked
}

/// The children of `parent` that can form a landable batch right now (as
/// [`batches`] sees them): empty when every pending shared-check child is
/// still waiting on an active or unapproved sibling.
pub(crate) fn landable_children(store: &Store, parent: &str) -> BTreeSet<String> {
    landable(store, parent)
        .into_iter()
        .map(|(name, _)| name)
        .collect()
}

fn landable(store: &Store, parent: &str) -> Landable {
    let Some(record) = branchyard_support::best_effort(
        "read parent record for landable batches",
        store.backend().read(parent),
    )
    .flatten() else {
        return Landable::new();
    };
    let children: Vec<Record> = record
        .info
        .children
        .iter()
        .filter_map(|child| {
            branchyard_support::best_effort(
                "read child record for landable batches",
                store.backend().read(child),
            )
            .flatten()
        })
        .collect();
    let deps = branchyard_support::best_effort(
        "read task graph dependencies for landable batches",
        store.graph().dependencies(parent),
    )
    .unwrap_or_default();
    named_in(&batches(&children, &deps))
}

fn named_in(batches: &[Batch<'_>]) -> Landable {
    batches
        .iter()
        .flat_map(|batch| &batch.children)
        .filter_map(|child| {
            let candidate = child.info.candidate.as_ref()?;
            Some((child.info.name.clone(), candidate.commit.clone()))
        })
        .collect()
}

/// Children that are ready to land, and go together.
struct Batch<'a> {
    children: Vec<&'a Record>,
    /// They share their parent's check, which may pass only with all of
    /// them.
    shared: bool,
}

/// The children ready to land, in the batches that land together, in the
/// order of `children`: those with the same check, or with none. Those that
/// inherited it from their parent may pass it only together, so they go once
/// none of the other siblings left to land with that check still works, or
/// waits for one that is not among them ([`Waits`]) —
/// except siblings that cannot start until a ready sibling is integrated
/// (`After::Integrated` and their transitive dependents).
fn batches<'a>(children: &'a [Record], deps: &[crate::graph::Dependency]) -> Vec<Batch<'a>> {
    let mut out: Vec<Batch<'a>> = Vec::new();
    let mut seen = BTreeSet::new();
    let kind = |r: &'a Record| (r.check.as_deref(), r.check.is_some() && r.check_inherited);
    let waits = |child: &'a Record| {
        children.iter().any(|sibling| {
            waits_on(child).contains(&sibling.info.name)
                && may_land(sibling)
                && !(kind(child).1 && kind(child) == kind(sibling))
        })
    };
    for child in children.iter().filter(|r| pending(r)) {
        let (check, shared) = kind(child);
        if !seen.insert((check, shared)) {
            continue;
        }
        let siblings: Vec<&'a Record> = children
            .iter()
            .filter(|r| wanted(r) && kind(r) == (check, shared))
            .collect();
        let mut ready: Vec<&'a Record> = siblings.iter().copied().filter(|r| pending(r)).collect();
        if !shared {
            ready.retain(|r| !waits(r));
            out.extend(ready.chunks(group::TOGETHER).map(|some| Batch {
                children: some.to_vec(),
                shared,
            }));
            continue;
        }
        let ready_names: BTreeSet<&str> = ready.iter().map(|r| r.info.name.as_str()).collect();
        let downstream = blocked_on_integration(&ready_names, deps);
        let not_yet = |r: &&'a Record| {
            still_working(&r.info.status) && !downstream.contains(r.info.name.as_str())
        };
        if siblings.iter().any(not_yet) || ready.iter().any(|r| waits(r)) {
            continue;
        }
        out.push(Batch {
            children: ready,
            shared,
        });
    }
    out
}

/// A compact output excerpt appended to a multi-sibling shared-check failure
/// note so the parent still sees why the check failed.
fn excerpt(tail: &str) -> String {
    let trimmed = tail.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let count = trimmed.chars().count();
    let shown = match count > NOTE_SHOWN {
        true => format!(
            "…{}",
            trimmed.chars().skip(count - NOTE_SHOWN).collect::<String>()
        ),
        false => trimmed.to_owned(),
    };
    format!("; check output ended: {shown}")
}

/// Why a child cannot land, and what its fix turn asks of it.
enum Fix {
    /// Its work conflicts with the parent's branch (when `against` is empty)
    /// or with earlier sibling branches in `against` in these files.
    Conflict {
        files: Vec<String>,
        against: Vec<String>,
    },
    /// Its check failed on its work merged into the parent's branch, as it
    /// did for each of `others`.
    Check {
        summary: String,
        tail: String,
        others: Vec<String>,
    },
    /// It changed these paths outside the scope `scope` describes, and `undo`
    /// takes a file of them back.
    Scope {
        paths: Vec<String>,
        scope: String,
        undo: String,
    },
    /// Its reviewer, on `harness`, asked for these changes.
    Review {
        harness: String,
        findings: Vec<String>,
    },
}

impl From<Stray> for Fix {
    fn from(stray: Stray) -> Fix {
        Fix::Scope {
            paths: stray.paths(),
            scope: stray.scope(),
            undo: stray.undo(),
        }
    }
}

impl Fix {
    /// One line for the parent's log and the child's landing note.
    fn reason(&self, target: &str) -> String {
        match self {
            Fix::Conflict { files, against } => {
                let with = match against.is_empty() {
                    true => target.to_owned(),
                    false => against.join(", "),
                };
                format!("it conflicts with {with} in {}", crate::scope::named(files))
            }
            Fix::Check { summary, .. } => summary.clone(),
            Fix::Scope { paths, scope, .. } => format!(
                "it changes {} outside the paths it owns ({scope})",
                crate::scope::named(paths)
            ),
            Fix::Review { harness, findings } => {
                let all = findings.join("; ");
                let shown = match all.chars().count() > NOTE_SHOWN {
                    true => format!("{}…", all.chars().take(NOTE_SHOWN).collect::<String>()),
                    false => all,
                };
                format!("its reviewer on {harness} asked for changes: {shown}")
            }
        }
    }

    /// The turn the engine sends the child, the `n`th it sends it.
    fn prompt(&self, target: &str, n: u32) -> String {
        let (what, how) = match self {
            Fix::Conflict { files, against } if against.is_empty() => (
                format!(
                    "your work conflicts with your parent's branch {target} in {}",
                    files.join(", ")
                ),
                format!(
                    "Merge your parent's branch into yours and resolve the conflicts, keeping \
                     what both sides meant: run `git merge {target}` in your worktree, fix each \
                     conflicted file, and commit the merge. Then run `by check` and fix what it \
                     reports."
                ),
            ),
            Fix::Conflict { files, against } => {
                let with = against.join(", ");
                let noun = if against.len() == 1 {
                    "sibling branch"
                } else {
                    "sibling branches"
                };
                let pronoun = if against.len() == 1 {
                    "that sibling branch"
                } else {
                    "those sibling branches"
                };
                let merge_cmd = against
                    .iter()
                    .map(|branch| format!("git merge {branch}"))
                    .collect::<Vec<_>>()
                    .join(" && ");
                (
                    format!(
                        "your work conflicts with {noun} {with} in {} when landing together into \
                         {target}",
                        files.join(", ")
                    ),
                    format!(
                        "Merge {pronoun} into yours and resolve the conflicts, keeping what both \
                         sides meant: run `{merge_cmd}` in your worktree, fix each conflicted \
                         file, and commit the merge. Then run `by check` and fix what it reports."
                    ),
                )
            }
            Fix::Check {
                summary,
                tail,
                others,
            } => (
                format!(
                    "{}. Its output ended:\n\n{tail}",
                    summary.replacen("its check", "your check", 1)
                ),
                format!(
                    "Fix it in your worktree, and run `by check` until it passes.{}",
                    match others.is_empty() {
                        true => String::new(),
                        false => format!(
                            " It failed on {} too, each without the others. If your work is \
                             right and needs theirs, change nothing and say so: the engine tries \
                             them together again.",
                            others.join(", ")
                        ),
                    }
                ),
            ),
            Fix::Scope { paths, scope, undo } => (
                format!(
                    "you changed {} outside the paths you own ({scope})",
                    paths.join(", ")
                ),
                format!(
                    "Undo those changes: for each file, run {undo}, or `git rm FILE` for one you \
                     added, and commit. If one came with a branch you merged, leave it and say \
                     so. If your task needs them, say what and why in your final message; your \
                     parent will make them or give them to whoever owns them."
                ),
            ),
            Fix::Review { harness, findings } => (
                format!(
                    "your reviewer on {harness} asked for changes before it lands:\n\n{}",
                    findings
                        .iter()
                        .enumerate()
                        .map(|(i, finding)| format!("{}. {finding}", i + 1))
                        .collect::<Vec<_>>()
                        .join("\n")
                ),
                "Make each change in your worktree, and run `by check`. If a finding is wrong, \
                 leave that code as it is and say why in your final message: your next reviewer \
                 reads it with your work."
                    .to_owned(),
            ),
        };
        format!(
            "<branchyard-land>\n\
             Your parent left your work to the engine to integrate into its branch, and it could \
             not land: {what}\n\n\
             {how}\n\n\
             Then end your turn: the engine integrates your work again. This is turn {n} of at \
             most {FIXES} the engine sends you to make your work land; after that, your parent \
             decides.\n\
             </branchyard-land>"
        )
    }
}

/// A check failure on a merge into `target`, as one line and its output's
/// tail.
fn check_failure(error: &Error, target: &str) -> (String, String) {
    let (summary, tail) = match error {
        Error::CheckTimedOut {
            timeout,
            output_tail,
            ..
        } => (
            format!(
                "its check timed out after {}s on its work merged into {target}",
                timeout.as_secs()
            ),
            output_tail.as_str(),
        ),
        Error::CheckFailed { output_tail, .. } => (
            format!("its check failed on its work merged into {target}"),
            output_tail.as_str(),
        ),
        other => (format!("its check failed: {other}"), ""),
    };
    let tail = tail.trim_end();
    let count = tail.chars().count();
    let tail = match count > OUTPUT_SHOWN {
        true => format!(
            "…{}",
            tail.chars().skip(count - OUTPUT_SHOWN).collect::<String>()
        ),
        false => tail.to_owned(),
    };
    (summary, tail)
}

impl Pass<'_> {
    /// Send `child` a turn to make its work land, or leave it for its parent
    /// once it was sent [`FIXES`]. False when nothing changed: no engine here
    /// can run its turn, and the next look that can does it.
    fn fix(&self, child: &Record, why: Fix) -> Result<bool, Error> {
        let (yard, parent) = (self.yard, self.parent);
        let target = &parent.info.git_branch;
        let reason = why.reason(target);
        let landing = child.landing.clone().unwrap_or_default();
        if landing.fixes >= FIXES {
            let after = format!(
                "{reason}, after {} turns the engine sent it to fix that",
                landing.fixes
            );
            return leave(yard, parent, child, after);
        }
        if self.options.is_none() {
            if let Some(as_it_is) = self.as_it_is(child)? {
                lock(&yard.hub.unlanded).insert(child.info.name.clone(), as_it_is);
            }
            return Ok(false);
        }
        let n = landing.fixes + 1;
        let recorded = update_landing(yard, &child.info.name, |l| {
            l.fixes = n;
            l.note = Some(reason.clone());
            l.left = false;
        })?;
        if !recorded {
            return Ok(false);
        }
        let prompt = why.prompt(target, n);
        match self.delegate.send(&child.info.name, &prompt) {
            Ok(_) => note(
                &yard.store(),
                &parent.info.name,
                &child.info.name,
                format!("{reason}; sent it a turn to fix that ({n} of {FIXES})"),
                false,
            ),
            Err(error) => {
                let not = format!("{reason}, and the turn to fix that could not start: {error}");
                leave(yard, parent, child, not)?;
            }
        }
        Ok(true)
    }
}

/// Stop landing `child`: its parent decides, and its wake says `why`. False
/// when another engine has it ([`update_landing`]).
fn leave(yard: &Yard, parent: &Record, child: &Record, why: String) -> Result<bool, Error> {
    let recorded = update_landing(yard, &child.info.name, |l| {
        l.note = Some(why.clone());
        l.left = true;
        l.waits = None;
    })?;
    if !recorded {
        return Ok(false);
    }
    note(
        &yard.store(),
        &parent.info.name,
        &child.info.name,
        format!("left for {}: {why}", parent.info.name),
        true,
    );
    Ok(true)
}

/// Change the landing on `name`'s record as it is now, under its lease. False
/// when another engine has it, as when it is running again: nothing changed,
/// and it lands once that one is done with it.
fn update_landing(
    yard: &Yard,
    name: &str,
    change: impl FnOnce(&mut Landing),
) -> Result<bool, Error> {
    let (mut record, lease) = match crate::ops::hold(yard, name) {
        Ok(held) => held,
        Err(Error::Running(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    let mut landing = record.landing.take().unwrap_or_default();
    change(&mut landing);
    record.landing = Some(landing);
    lease.finish(&Ending::settled(&record))?;
    Ok(true)
}

/// Record a landing on `parent`'s log, as its other delegation operations
/// are recorded.
fn note(store: &Store, parent: &str, branch: &str, outcome: String, refused: bool) {
    if let Ok(mut recorder) = Recorder::open(store, parent, None) {
        branchyard_support::best_effort(
            "record the landing",
            recorder.record(Activity::Delegation {
                tool: "land".into(),
                branch: branch.to_owned(),
                outcome,
                refused,
            }),
        );
    }
}

/// The options the engine runs a child's turn with for `parent`: those the
/// parent's own graph was applied with in this process, its parked turn's,
/// else the caller's, always preserving `parent`'s budget limits so pre-land
/// reviews and fix turns stay within the parent's cap. `None` when this
/// process has none.
fn parent_options(
    yard: &Yard,
    parent: &Record,
    given: Option<&TaskOptions>,
) -> Option<TaskOptions> {
    let mut options = if let Some(found) = lock(&yard.hub.graph_options).get(&parent.info.name) {
        found.clone()
    } else if let Some(found) = lock(&yard.hub.wake_options).get(&parent.info.name) {
        found.clone()
    } else {
        crate::graph::child_options(given?)
    };
    let stored = parent
        .parked
        .as_ref()
        .map(|p| &p.budget)
        .or(parent.limits.as_ref())
        .or_else(|| parent.grant.as_ref().and_then(|g| g.limits.as_ref()));
    if let Some(limits) = stored {
        if options.budget.max_usd.is_none() {
            options.budget.max_usd = limits.max_usd;
        }
        if options.budget.max_turns.is_none() {
            options.budget.max_turns = limits.max_turns;
        }
        if options.budget.max_duration.is_none() {
            options.budget.max_duration =
                limits.max_duration_ms.map(std::time::Duration::from_millis);
        }
    }
    Some(options)
}

/// [`refreshed`] for a `parent` whose engine stopped while it may have been
/// landing children in it, so that merging it leaves out none that landed.
pub(crate) fn caught_up(
    yard: &Yard,
    parent: &Record,
) -> Result<Option<(Record, CandidateInfo)>, Error> {
    let store = yard.store();
    let mut lands = false;
    for child in &parent.info.children {
        lands |= store.backend().read(child)?.is_some_and(|r| wanted(&r));
    }
    match lands && receiving(parent) {
        true => refreshed(yard, parent),
        false => Ok(None),
    }
}

/// `parent` as it should be stored now that its branch may have moved: its
/// candidate the branch's head against its base, and its status (or, while
/// it waits on its children, the status it settles to if it is not woken)
/// `ready` when it has one. `None` when its branch did not move past its
/// candidate.
fn refreshed(yard: &Yard, parent: &Record) -> Result<Option<(Record, CandidateInfo)>, Error> {
    let Some(head) = git::local_branch(yard.root(), &parent.info.git_branch)? else {
        return Ok(None);
    };
    if parent.info.candidate.as_ref().map(|c| c.commit.as_str()) == Some(head.as_str())
        || parent.info.base.is_empty()
        || git::same_tree(yard.root(), &parent.info.base, &head)?
    {
        return Ok(None);
    }
    let (files_changed, insertions, deletions) =
        git::numstat(yard.root(), &parent.info.base, &head)?;
    let candidate = CandidateInfo {
        commit: head,
        files_changed,
        insertions,
        deletions,
    };
    let mut record = yard.store().read(&parent.info.name)?;
    record.info.candidate = Some(candidate.clone());
    let settles = match record.parked.as_mut() {
        Some(parked) => &mut parked.ended,
        None => &mut record.info.status,
    };
    if matches!(
        settles,
        BranchStatus::NoChanges | BranchStatus::Merged { .. }
    ) {
        *settles = BranchStatus::Ready;
    }
    Ok(Some((record, candidate)))
}

/// The lines a parent's wake says about the children it left to land and
/// waited on (`waited`), so a child landed before an earlier wake is not
/// told again; none when there are none.
pub(crate) fn wake_lines(store: &Store, parent: &Record, waited: &[String]) -> Option<String> {
    let mut landed = Vec::new();
    let mut left = Vec::new();
    let mut waiting = Vec::new();
    for child in parent.info.children.iter().filter(|c| waited.contains(c)) {
        let Ok(Some(record)) = store.backend().read(child) else {
            continue;
        };
        if !wanted(&record) {
            continue;
        }
        let note = record
            .landing
            .as_ref()
            .and_then(|l| l.note.as_deref())
            .map(crate::untrusted::neutralize_inline)
            .unwrap_or_default();
        match (&record.info.status, &record.landing) {
            (BranchStatus::Merged { .. }, _) => landed.push(child.clone()),
            (_, Some(landing)) if landing.left => left.push(format!("{child} ({note})")),
            (status, _) if *status == BranchStatus::Ready && !half_done(&record) => {
                waiting.push(match waits_on(&record).is_empty() {
                    true => format!("{child} (ready, not landed yet)"),
                    false => format!("{child} (ready, {note})"),
                })
            }
            (status, _) => waiting.push(format!(
                "{child} ({}, {})",
                match half_done(&record) {
                    true => "cut off when its engine stopped".to_owned(),
                    false => crate::wake::status_text(status),
                },
                match &record.info.candidate {
                    Some(_) => format!(
                        "what it had written is on {}: integrate it, or send it a turn to finish",
                        record.info.git_branch
                    ),
                    None => "nothing to land".to_owned(),
                }
            )),
        }
    }
    if landed.is_empty() && left.is_empty() && waiting.is_empty() {
        return None;
    }
    let mut text = String::new();
    if !landed.is_empty() {
        text.push_str(&format!(
            "Landed for you, so they are in your branch and its candidate now: {}.\n",
            landed.join(", ")
        ));
    }
    if !left.is_empty() {
        text.push_str(&format!("Left for you, not landed: {}.\n", left.join("; ")));
    }
    if !waiting.is_empty() {
        text.push_str(&format!(
            "Not landed, and not left to you: {}.\n",
            waiting.join("; ")
        ));
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_fix_says_what_failed_and_how_to_make_it_land() {
        let conflict = Fix::Conflict {
            files: vec!["a.rs".into()],
            against: Vec::new(),
        };
        assert_eq!(
            conflict.reason("by/root"),
            "it conflicts with by/root in a.rs"
        );
        let text = conflict.prompt("by/root", 1);
        assert!(text.starts_with("<branchyard-land>\n"), "{text}");
        assert!(text.contains("`git merge by/root`"), "{text}");
        assert!(text.contains("turn 1 of at most 2"), "{text}");
        assert!(text.ends_with("</branchyard-land>"), "{text}");

        let sibling_conflict = Fix::Conflict {
            files: vec!["shared.txt".into()],
            against: vec!["by/a".into()],
        };
        assert_eq!(
            sibling_conflict.reason("by/root"),
            "it conflicts with by/a in shared.txt"
        );
        let text = sibling_conflict.prompt("by/root", 1);
        assert!(
            text.contains("conflicts with sibling branch by/a in shared.txt"),
            "{text}"
        );
        assert!(text.contains("`git merge by/a`"), "{text}");
        assert!(!text.contains("`git merge by/root`"), "{text}");

        let check = Fix::Check {
            summary: "its check failed on its work merged into by/root".into(),
            tail: "1 test failed".into(),
            others: vec!["b".into(), "c".into()],
        };
        let text = check.prompt("by/root", 2);
        assert!(
            text.contains("your check failed on its work merged"),
            "{text}"
        );
        assert!(text.contains("1 test failed"), "{text}");
        assert!(text.contains("It failed on b, c too"), "{text}");

        let scope = Fix::Scope {
            paths: vec!["docs/x.md".into()],
            scope: "src".into(),
            undo: "`git checkout 1234 -- FILE`".into(),
        };
        assert_eq!(
            scope.reason("by/root"),
            "it changes docs/x.md outside the paths it owns (src)"
        );
        let text = scope.prompt("by/root", 1);
        assert!(
            text.contains("run `git checkout 1234 -- FILE`, or"),
            "{text}"
        );
    }

    #[test]
    fn a_long_check_output_is_cut_from_the_front() {
        let error = Error::CheckFailed {
            output_tail: format!("start{}end", "x".repeat(OUTPUT_SHOWN)),
            ran: None,
            checks: Vec::new(),
            shared: None,
            own_work: Vec::new(),
        };
        let (summary, tail) = check_failure(&error, "by/root");
        assert_eq!(summary, "its check failed on its work merged into by/root");
        assert!(tail.starts_with('…') && tail.ends_with("end"), "{tail}");
        assert_eq!(tail.chars().count(), OUTPUT_SHOWN + 1);
    }
}

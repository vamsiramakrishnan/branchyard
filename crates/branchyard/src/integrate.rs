//! Integrating delegated children into their parent, several at once and
//! idempotently, and reconciling recorded statuses with git.
//!
//! A [`Group`] holds the branches to integrate. An attempt at some of them
//! ([`Group::integrate`]) merges each one's candidate, in order, in one
//! temporary worktree, runs their checks once on the result, and moves the
//! target with one compare-and-swap ([`branchyard_workspace::Staged`]).
//! [`merge_many`] is one attempt at all of them. Landing (`crate::land`)
//! makes others with fewer when their check fails. Other branches start,
//! end their turns and are merged while a check runs: the git lock is held
//! for what an attempt writes, not for its check.
//!
//! Each branch's merge is journaled as [`crate::ops::merge`] journals one
//! (`merge <target> <candidate>`, turn 0, intent before the effect), so an
//! engine that stops after the swap is recognised on the next attempt: a
//! pending step whose candidate the target contains is recorded as done.
//!
//! A candidate the target already contains is not an error: the branch is
//! recorded as merged through the commit that brought it in (`already`,
//! `via`). [`reconcile_children`] applies the same rule to a parent's
//! `ready` children whenever the parent's branch moves, however it moved
//! (an integration, a merge its harness ran itself, a turn's checkpoint).
//!
//! [`check_work`] runs a branch's check the way integrating it would, on
//! its uncommitted work merged into its parent's (uncommitted work
//! included), and moves nothing: what `by check` reports.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use branchyard_support::best_effort;
use branchyard_workspace::{Candidate, Check, Commit, DiffStat, IntegrationError, Staged};
use serde_json::json;

use crate::ops::{self, CHECK_TIMEOUT};
use crate::record::Recorder;
use crate::state::{Begun, Ending, Lease, Record};
use crate::{
    candidate, git, names, Activity, BranchStatus, CheckReport, CheckVerdict, Error, FailedCheck,
    IntegrationCheck, Merged, MergedAll, Yard,
};

/// Integrate `names`' candidates into `target`, all or none; see the
/// module documentation. A branch already recorded as merged into
/// `target`, which still has that merge, or whose candidate `target`
/// already contains, is reported with `already` and changes nothing.
pub(crate) fn merge_many(yard: &Yard, names: &[String], target: &str) -> Result<MergedAll, Error> {
    if names.is_empty() {
        return Err(Error::Denied(
            "name at least one branch to integrate".into(),
        ));
    }
    let mut seen = BTreeSet::new();
    if let Some(name) = names.iter().find(|name| !seen.insert(name.as_str())) {
        return Err(Error::Denied(format!("{name} is named twice")));
    }
    let merged = Group::of_all(yard, names, target)?.integrate_all()?;
    candidate::moved(yard, target);
    Ok(merged)
}

/// This process's turn at committing to `branch`, whose log `say` writes to.
/// What is being integrated into the branch comes first, with its check: a
/// commit meanwhile would have the integration refused, and a candidate taken
/// meanwhile would lack it.
pub(crate) fn turn_to_commit(
    yard: &Yard,
    branch: &str,
    say: impl FnOnce(Activity) -> Result<(), Error>,
) -> Result<git::Target, Error> {
    if git::integrating(&yard.root, branch) {
        say(Activity::Warning(format!(
            "other work is being integrated into {branch}; what was written in its worktree is \
             committed after that"
        )))?;
    }
    Ok(git::target(&yard.root, branch))
}

/// Branches held to be integrated into one target.
pub(crate) struct Group<'a> {
    yard: &'a Yard,
    target: &'a str,
    members: Vec<Member>,
}

struct Member {
    record: Record,
    candidate: Candidate,
    /// Until it is integrated or given back.
    lease: Option<Lease>,
    /// Merged into the target before, which still has it.
    merged: bool,
}

/// What an attempt does about a branch that does not go with the others.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rule {
    /// It integrates none of them, and says why not.
    AllOrNone,
    /// It goes on without that one.
    Each,
}

/// Why a branch does not go with the others.
pub(crate) enum Unfit {
    /// Its work conflicts with the target in `files`.
    Conflict { files: Vec<String> },
    /// It changed paths outside those it owns.
    Stray(crate::scope::Stray),
    /// It could not be merged for another reason.
    Failed(Error),
}

/// What an attempt at some of a [`Group`] came to. Each of them is in one
/// of these.
pub(crate) struct Tried {
    /// Those integrated.
    pub merged: MergedAll,
    /// The members that `merged` has, in the same order.
    pub landed: Vec<usize>,
    /// Those that cannot be integrated as they are.
    pub refused: Vec<(usize, Unfit)>,
    /// Those that have merged the work of these siblings, by name, which the
    /// target does not have, in paths that only the siblings may change.
    pub needs: Vec<(usize, Vec<String>)>,
    /// Those whose work conflicts with that of one before them: whether they
    /// can be integrated shows once that one is, or is not.
    pub later: Vec<usize>,
    /// Those whose checks did not pass on them together, so that none of
    /// them was integrated, and how.
    pub failed: Option<(Vec<usize>, Error)>,
}

/// A target that moved, or that has everything already.
struct Moved {
    /// Those that are now in the target, in order.
    members: Vec<usize>,
    /// Those whose merge was journaled as done by an earlier attempt.
    recorded: BTreeMap<usize, Merged>,
    /// What each was merged onto, and its merge if it needed one.
    merges: BTreeMap<String, (String, Option<String>)>,
    /// Each distinct check, with the branches whose check it is.
    checks: Vec<(Vec<String>, Vec<String>)>,
    /// The checkouts of the target that could not follow it.
    stale: Vec<PathBuf>,
    commit: String,
}

impl<'a> Group<'a> {
    fn new(yard: &'a Yard, target: &'a str) -> Group<'a> {
        Group {
            yard,
            target,
            members: Vec::new(),
        }
    }

    /// Hold all of `names`, to integrate them into `target`.
    pub fn of_all(yard: &'a Yard, names: &[String], target: &'a str) -> Result<Group<'a>, Error> {
        let held = names.iter().map(|name| ops::hold(yard, name));
        let held: Vec<(Record, Lease)> = held.collect::<Result<_, _>>()?;
        let mut group = Group::new(yard, target);
        for (record, lease) in held {
            group.add(record, lease)?;
        }
        Ok(group)
    }

    /// Hold all of `read`, to integrate them into `target`. `None` when one of
    /// them has changed since it was read: what was found of its work then
    /// says nothing of what it has now.
    pub fn as_read(
        yard: &'a Yard,
        read: &[&Record],
        target: &'a str,
    ) -> Result<Option<Group<'a>>, Error> {
        let names: Vec<String> = read.iter().map(|r| r.info.name.clone()).collect();
        let group = match Group::of_all(yard, &names, target) {
            Err(Error::NoCandidate(_)) => return Ok(None),
            group => group?,
        };
        let unchanged = |(member, read): (&Member, &&Record)| {
            let (held, read) = (&member.record.info, &read.info);
            held.status == read.status && held.candidate == read.candidate
        };
        let all = group.members.iter().zip(read).all(unchanged);
        Ok(all.then_some(group))
    }

    /// Hold those of `names` that no other engine holds and that `fit` says
    /// are still to be integrated into `target`. The others are not in it.
    pub fn of_fit(
        yard: &'a Yard,
        names: &[String],
        target: &'a str,
        fit: impl Fn(&Record) -> bool,
    ) -> Result<Group<'a>, Error> {
        let mut group = Group::new(yard, target);
        for name in names {
            let (record, lease) = match ops::hold(yard, name) {
                Ok(held) => held,
                // Something started a turn of it.
                Err(Error::Running(_)) => continue,
                Err(error) => return Err(error),
            };
            match fit(&record) {
                true => group.add(record, lease)?,
                false => lease.release()?,
            }
        }
        Ok(group)
    }

    fn add(&mut self, record: Record, lease: Lease) -> Result<(), Error> {
        let info = &record.info;
        let Some(proposed) = &info.candidate else {
            return Err(Error::NoCandidate(info.name.clone()));
        };
        let candidate = Candidate {
            branch: names::validate(&info.name)?,
            base: Commit(info.base.clone()),
            head: Commit(proposed.commit.clone()),
            stat: DiffStat {
                files_changed: proposed.files_changed as usize,
                insertions: proposed.insertions as usize,
                deletions: proposed.deletions as usize,
            },
        };
        self.members.push(Member {
            record,
            candidate,
            lease: Some(lease),
            merged: false,
        });
        Ok(())
    }

    /// The branches held, some of which may be integrated by now.
    pub fn len(&self) -> usize {
        self.members.len()
    }

    /// The record of member `index` as it was when it was held.
    pub fn record(&self, index: usize) -> Option<&Record> {
        self.members.get(index).map(|member| &member.record)
    }

    /// The place of the member called `name`.
    pub fn position(&self, name: &str) -> Option<usize> {
        let mut members = self.members.iter();
        members.position(|member| member.record.info.name == name)
    }

    /// Whether member `index` is still held: neither integrated nor given
    /// back.
    pub fn holds(&self, index: usize) -> bool {
        self.members
            .get(index)
            .is_some_and(|member| member.lease.is_some())
    }

    /// Give up member `index`, which is as it was unless it was integrated.
    pub fn give_back(&mut self, index: usize) -> Result<(), Error> {
        match self.members.get_mut(index).and_then(|m| m.lease.take()) {
            Some(lease) => lease.release(),
            None => Ok(()),
        }
    }

    /// Integrate all the members together, or none of them
    /// ([`Group::integrate`]).
    pub fn integrate_all(&mut self) -> Result<MergedAll, Error> {
        let all: Vec<usize> = (0..self.len()).collect();
        Ok(self.integrate(&all, Rule::AllOrNone)?.merged)
    }

    /// Integrate the members `which` together, in that order, as `rule`
    /// says. An error leaves the target where it was, except one in
    /// recording what was integrated, which the next attempt repeats.
    pub fn integrate(&mut self, which: &[usize], rule: Rule) -> Result<Tried, Error> {
        let (yard, target) = (self.yard, self.target);
        let _turn = git::target(&yard.root, target);
        let expected = git::local_branch(&yard.root, target)?
            .ok_or_else(|| Error::Git(format!("no local branch named {target}")))?;
        for index in which {
            if let Some(member) = self.members.get_mut(*index) {
                member.merged = ops::is_merged(yard, &member.record, target, &expected);
            }
        }
        let mut tried = Tried {
            merged: MergedAll {
                target: target.to_owned(),
                previous: expected.clone(),
                commit: expected.clone(),
                branches: Vec::new(),
                checks: Vec::new(),
                check_results: Vec::new(),
            },
            landed: Vec::new(),
            refused: Vec::new(),
            needs: Vec::new(),
            later: Vec::new(),
            failed: None,
        };
        let started = Commit(expected);
        let moved = git::lend(
            || {
                yard.repo
                    .stage(target, &started)
                    .map_err(|error| ops::integration_error(error, target))
            },
            |staged| self.attempt(staged, which, rule, &mut tried),
        )?;
        if let Some(moved) = moved {
            self.record_moved(moved, &mut tried)?;
        }
        Ok(tried)
    }

    /// Merge `which` in `staged`, check the result, and move the target to
    /// it, which is the last thing that can fail. `None` when none of them
    /// was integrated, for reasons that `tried` has.
    fn attempt(
        &self,
        staged: &mut Staged<'_>,
        which: &[usize],
        rule: Rule,
        tried: &mut Tried,
    ) -> Result<Option<Moved>, Error> {
        let members = self.merge(staged, which, rule, tried)?;
        if members.is_empty() {
            return Ok(None);
        }
        let checks = self.checks(&members);
        let moves = {
            let _lock = git::lock();
            staged.moves()
        };
        let moves = moves.map_err(|error| self.error(error, &checks))?;
        if moves {
            let argvs: Vec<Check> = checks.iter().map(|(argv, _)| check(argv)).collect();
            if let Err(error) = staged.check(&argvs) {
                let error = self.error(error, &checks);
                let failed = matches!(
                    error,
                    Error::CheckFailed { .. } | Error::CheckTimedOut { .. }
                );
                if rule == Rule::Each && failed {
                    tried.failed = Some((members, error));
                    return Ok(None);
                }
                return Err(error);
            }
        }
        let recorded = self.begin(&members, staged)?;
        let mut stale = Vec::new();
        if moves {
            let names: Vec<String> = staged
                .candidates()
                .iter()
                .map(|c| c.branch.clone())
                .collect();
            let reason = format!("branchyard: integrate {}", names.join(", "));
            let promoted = {
                let _lock = git::lock();
                staged.promote(&reason)
            };
            stale = match promoted {
                Ok(stale) => stale,
                Err(error) => {
                    // Refused before the target moved: nothing happened.
                    self.abandon(&members);
                    return Err(self.error(error, &checks));
                }
            };
        }
        Ok(Some(Moved {
            members,
            recorded,
            // Merges stack, each on the one before it.
            merges: staged
                .candidates()
                .iter()
                .map(|c| {
                    let merge = c.merge.as_ref().map(|m| m.0.clone());
                    (c.branch.clone(), (c.onto.0.clone(), merge))
                })
                .collect(),
            checks: match moves {
                true => checks,
                false => Vec::new(),
            },
            stale,
            commit: staged.merged().0.clone(),
        }))
    }

    /// Merge `which` in `staged`, in order. Returns those that are in it
    /// now, or were in the target before; `tried` has the others.
    fn merge(
        &self,
        staged: &mut Staged<'_>,
        which: &[usize],
        rule: Rule,
        tried: &mut Tried,
    ) -> Result<Vec<usize>, Error> {
        let head = staged.previous().0.clone();
        let some = || {
            which
                .iter()
                .filter_map(|i| Some((*i, self.members.get(*i)?)))
        };
        // A branch's changes outside the paths it owns are refused before
        // anything merges: each candidate is compared with the target and
        // with the candidates merged before it here ([`crate::scope::strays`]).
        // One that has a sibling's work goes with that sibling.
        let mut earlier: Vec<String> = Vec::new();
        if rule == Rule::AllOrNone {
            for (_, member) in some().filter(|(_, m)| !m.merged) {
                let stray = crate::scope::strays(self.yard, &member.record, &head, &earlier)?;
                let here = |name: &String| some().any(|(_, m)| m.record.info.name == *name);
                if let Some(stray) =
                    stray.filter(|stray| !stray.paths().is_empty() || !stray.of.iter().all(here))
                {
                    return Err(stray.refusal(&member.record.info.name));
                }
                earlier.push(member.candidate.head.0.clone());
            }
            earlier.clear();
        }
        let mut merged = Vec::new();
        for (index, member) in some() {
            if member.merged {
                merged.push(index);
                continue;
            }
            if rule == Rule::Each {
                let stray = crate::scope::strays(self.yard, &member.record, &head, &earlier)?;
                if let Some(stray) = stray {
                    match stray.paths().is_empty() {
                        true => tried.needs.push((index, stray.of)),
                        false => tried.refused.push((index, Unfit::Stray(stray))),
                    }
                    continue;
                }
            }
            let added = {
                let _lock = git::lock();
                staged.merge(&member.candidate)
            };
            match (added, rule) {
                (Ok(()), _) => {
                    earlier.push(member.candidate.head.0.clone());
                    merged.push(index);
                }
                (Err(IntegrationError::ConflictWith { merged, files, .. }), Rule::Each) => {
                    match merged.is_empty() {
                        true => tried.refused.push((index, Unfit::Conflict { files })),
                        false => tried.later.push(index),
                    }
                }
                (Err(error), rule) => {
                    let everyone = matches!(error, IntegrationError::DirtyTarget { .. });
                    let error = self.error(error, &[]);
                    if everyone || rule == Rule::AllOrNone {
                        return Err(error);
                    }
                    tried.refused.push((index, Unfit::Failed(error)));
                }
            }
        }
        Ok(merged)
    }

    /// Each distinct check of `members`, with the branches whose it is. One
    /// that was merged before brings none.
    fn checks(&self, members: &[usize]) -> Vec<(Vec<String>, Vec<String>)> {
        let mut checks: Vec<(Vec<String>, Vec<String>)> = Vec::new();
        for member in members.iter().filter_map(|i| self.members.get(*i)) {
            let Some(check) = member.record.check.as_ref() else {
                continue;
            };
            if member.merged {
                continue;
            }
            let name = member.record.info.name.clone();
            match checks.iter_mut().find(|(argv, _)| argv == check) {
                Some((_, owners)) => owners.push(name),
                None => checks.push((check.clone(), vec![name])),
            }
        }
        checks
    }

    /// The step that journals the merge of `member`.
    fn step(&self, member: &Member) -> String {
        format!("merge {} {}", self.target, member.candidate.head)
    }

    /// Journal that `members` are about to be in the target. Returns those
    /// that an earlier attempt journaled as done and that are in it.
    fn begin(
        &self,
        members: &[usize],
        staged: &Staged<'_>,
    ) -> Result<BTreeMap<usize, Merged>, Error> {
        let store = self.yard.store();
        let mut recorded = BTreeMap::new();
        for index in members {
            let Some(member) = self.members.get(*index) else {
                continue;
            };
            let (Some(lease), false) = (&member.lease, member.merged) else {
                continue;
            };
            let intent = json!({
                "target": self.target,
                "candidate": member.candidate.head.0,
                "expected": staged.previous().0,
            });
            let begun =
                store
                    .backend()
                    .begin_step(lease.fence(), 0, &self.step(member), &intent)?;
            let contained = staged
                .candidates()
                .iter()
                .any(|c| c.head == member.candidate.head && c.merge.is_none());
            if let (Begun::Done(outcome), true) = (begun, contained) {
                let merged = serde_json::from_value::<Merged>(outcome).ok();
                let here = |m: &Merged| ops::still_in(self.yard, &m.commit, &staged.previous().0);
                if let Some(merged) = merged.filter(here) {
                    recorded.insert(*index, merged);
                }
            }
        }
        Ok(recorded)
    }

    /// Abandon the merges that were journaled: the target did not move.
    fn abandon(&self, members: &[usize]) {
        let store = self.yard.store();
        for member in members.iter().filter_map(|i| self.members.get(*i)) {
            if let (Some(lease), false) = (&member.lease, member.merged) {
                best_effort(
                    "abandon the merge step",
                    store
                        .backend()
                        .abandon_step(lease.fence(), 0, &self.step(member)),
                );
            }
        }
    }

    /// Record each branch that `moved` brought into the target as merged.
    fn record_moved(&mut self, mut moved: Moved, tried: &mut Tried) -> Result<(), Error> {
        let (yard, target) = (self.yard, self.target);
        let store = yard.store();
        let previous = tried.merged.previous.clone();
        tried.merged.commit = moved.commit.clone();
        for index in moved.members {
            let Some(member) = self.members.get(index) else {
                continue;
            };
            let step = self.step(member);
            let head = member.candidate.head.0.clone();
            let was_merged = member.merged;
            let Some(member) = self.members.get_mut(index) else {
                continue;
            };
            let (record, Some(lease)) = (&mut member.record, member.lease.take()) else {
                continue;
            };
            let name = record.info.name.clone();
            if let (BranchStatus::Merged { commit, .. }, true) = (&record.info.status, was_merged) {
                tried.merged.branches.push(Merged {
                    branch: name,
                    target: target.to_owned(),
                    previous: previous.clone(),
                    commit: commit.clone(),
                    already: true,
                    via: Some(describe(yard, commit)),
                });
                tried.landed.push(index);
                lease.release()?;
                continue;
            }
            let merged = match moved.recorded.remove(&index) {
                Some(merged) => merged,
                None => {
                    let merged = match moved.merges.get(&record.info.git_branch).cloned() {
                        Some((onto, Some(commit))) => Merged {
                            branch: name.clone(),
                            target: target.to_owned(),
                            previous: onto,
                            commit,
                            already: false,
                            via: None,
                        },
                        _ => {
                            let via = brought_in_by(yard, &head, target)?
                                .unwrap_or_else(|| moved.commit.clone());
                            Merged {
                                branch: name.clone(),
                                target: target.to_owned(),
                                previous: previous.clone(),
                                via: Some(describe(yard, &via)),
                                commit: via,
                                already: true,
                            }
                        }
                    };
                    store.backend().finish_step(
                        lease.fence(),
                        0,
                        &step,
                        &serde_json::to_value(&merged).unwrap_or_default(),
                    )?;
                    merged
                }
            };
            record.info.status = BranchStatus::Merged {
                target: target.to_owned(),
                commit: merged.commit.clone(),
            };
            let mut recorder = Recorder::fenced(&store, lease.fence(), None);
            if let Some(via) = merged.via.as_ref().filter(|_| merged.already) {
                recorder.record(Activity::Warning(format!(
                    "{target} already contained its candidate, brought in by {via}; recorded \
                     as merged without a merge of its own"
                )))?;
            }
            for activity in crate::snapshots::discard_kept(yard, record, "the branch was merged") {
                recorder.record(activity)?;
            }
            lease.finish(&Ending::settled(record))?;
            tried.merged.branches.push(merged);
            tried.landed.push(index);
        }
        // A checkout of the target that could not follow is said where its
        // owner looks: on the first branch's log.
        if let (false, Some(first)) = (moved.stale.is_empty(), tried.merged.branches.first()) {
            if let Ok(mut recorder) = Recorder::open(&store, &first.branch, None) {
                for worktree in &moved.stale {
                    best_effort(
                        "record a stale checkout",
                        recorder.record(Activity::Warning(format!(
                            "{} still has {target}'s previous files; run `git read-tree -m -u \
                             {previous} {}` there",
                            worktree.display(),
                            moved.commit
                        ))),
                    );
                }
            }
        }
        // The checks ran once, on the result.
        tried.merged.checks = moved.checks.iter().map(|(argv, _)| argv.clone()).collect();
        tried.merged.check_results =
            verdicts(&moved.checks, moved.checks.len(), CheckVerdict::Passed);
        Ok(())
    }

    /// `error` from integrating members of this group, said with their
    /// names: a check that stopped it names every check (`owners`, with the
    /// branches whose check each is) and how each ended.
    fn error(&self, error: IntegrationError, owners: &[(Vec<String>, Vec<String>)]) -> Error {
        many_error(
            error,
            self.target,
            |git_branch| {
                self.members
                    .iter()
                    .find(|member| member.record.info.git_branch == git_branch)
                    .map_or(git_branch, |member| &member.record.info.name)
                    .to_owned()
            },
            owners,
        )
    }
}

/// `argv` as a check of an integration.
fn check(argv: &[String]) -> Check {
    Check {
        argv: argv.to_vec(),
        timeout: CHECK_TIMEOUT,
    }
}

/// Whether the check `argv` passes on `target` as it is, with nothing
/// merged.
pub(crate) fn passes(yard: &Yard, target: &str, argv: &[String]) -> Result<bool, Error> {
    let head = git::local_branch(&yard.root, target)?
        .ok_or_else(|| Error::Git(format!("no local branch named {target}")))?;
    git::lend(
        || yard.repo.worktree_at(&Commit(head)),
        |worktree| worktree.check(&check(argv)),
    )
    .map(|verified| verified.passed)
    .map_err(|error| ops::integration_error(error, target))
}

/// Run `record`'s check (its own or inherited) on its current work as
/// [`merge_many`] would run it, integrating nothing: the worktree's files
/// as they are, committed nowhere, merged in a temporary worktree into its
/// parent's work as integrating would snapshot it ([`parent_work`]). The
/// git lock is held to create and remove that worktree, not while the
/// check runs. Once `abandoned` says nobody waits for the report, the
/// check is killed and this fails. Returns the report and the commit the
/// work was merged into.
pub(crate) fn check_work(
    yard: &Yard,
    record: &Record,
    abandoned: &dyn Fn() -> bool,
) -> Result<(CheckReport, String), Error> {
    let info = &record.info;
    let branch = names::validate(&info.name)?;
    let workspace = yard.repo.workspace(&branch).map_err(git::error)?;
    let work = match workspace.filter(|w| w.path.exists()) {
        Some(workspace) => {
            workspace
                .excluding(crate::workspace::excluded(record))
                .working_commit(&format!("{}: work checked by by check", info.git_branch))
                .map_err(git::error)?
                .0
        }
        None => git::local_branch(&yard.root, &info.git_branch)?
            .ok_or_else(|| Error::Git(format!("{} is missing", info.git_branch)))?,
    };
    let parent = match &info.parent {
        Some(parent) => Some(yard.store().read(parent)?),
        None => None,
    };
    // A branch without a parent is checked alone: its work "merged" into
    // itself is the work.
    let (target, onto) = match &parent {
        Some(parent) => {
            let target = parent.info.git_branch.clone();
            (Some(target), parent_work(yard, parent)?)
        }
        None => (None, work.clone()),
    };
    // The paths it changed outside the scope it owns: integrating it would be
    // refused for them, whatever its check says. The work of a sibling that
    // it merged, as `Fix::Conflict` tells it to, is not among them.
    let outside_scope = match &parent {
        Some(_) => crate::scope::strays_of(yard, record, &work, &onto, &[])?
            .map_or_else(Vec::new, |stray| stray.paths()),
        None => Vec::new(),
    };
    let mut report = CheckReport {
        branch: info.name.clone(),
        check: record.check.clone(),
        inherited_from: info.parent.clone().filter(|_| record.check_inherited),
        work: work.clone(),
        target: target.clone(),
        checked: None,
        outcome: CheckVerdict::NotRun,
        conflicts: Vec::new(),
        outside_scope,
        output_tail: String::new(),
    };
    let merged = {
        let _lock = git::lock();
        yard.repo.merged_worktree(
            &branch,
            &Commit(work),
            target.as_deref().unwrap_or(&info.git_branch),
            &Commit(onto.clone()),
        )
    };
    let merged = match merged {
        Ok(merged) => merged,
        Err(IntegrationError::Conflict { files }) => {
            report.conflicts = files;
            return Ok((report, onto));
        }
        Err(error) => {
            return Err(ops::integration_error(
                error,
                target.as_deref().unwrap_or(&info.git_branch),
            ))
        }
    };
    let Some(argv) = record.check.clone() else {
        let _lock = git::lock();
        drop(merged);
        return Ok((report, onto));
    };
    let verified = merged.check_until(
        &Check {
            argv,
            timeout: CHECK_TIMEOUT,
        },
        abandoned,
    );
    report.checked = Some(merged.commit().0.clone());
    {
        let _lock = git::lock();
        drop(merged);
    }
    match verified {
        Ok(verified) => {
            report.outcome = match (verified.passed, verified.timed_out) {
                (true, _) => CheckVerdict::Passed,
                (false, true) => CheckVerdict::TimedOut,
                (false, false) => CheckVerdict::Failed,
            };
            report.output_tail = verified.output_tail;
        }
        Err(IntegrationError::CheckNotStarted(error)) => {
            report.outcome = CheckVerdict::NotStarted;
            report.output_tail = error.to_string();
        }
        Err(IntegrationError::CheckAbandoned) => {
            return Err(Error::State(format!(
                "{}'s check was stopped: its caller disconnected",
                info.name
            )))
        }
        Err(error) => {
            return Err(ops::integration_error(
                error,
                target.as_deref().unwrap_or(&info.git_branch),
            ))
        }
    }
    Ok((report, onto))
}

/// What integrating into `parent` merges into: the files of its worktree
/// as they are, minus its excluded files, as a commit made nowhere, as
/// integrating snapshots them first; its git branch's head when it has no
/// worktree.
fn parent_work(yard: &Yard, parent: &Record) -> Result<String, Error> {
    let target = &parent.info.git_branch;
    let workspace = match names::validate(&parent.info.name) {
        Ok(branch) => yard.repo.workspace(&branch).map_err(git::error)?,
        Err(_) => None,
    };
    match workspace.filter(|w| w.path.exists()) {
        Some(workspace) => Ok(workspace
            .excluding(crate::workspace::excluded(parent))
            .working_commit(&format!(
                "{target}: work integrated into, checked by by check"
            ))
            .map_err(git::error)?
            .0),
        None => git::local_branch(&yard.root, target)?
            .ok_or_else(|| Error::Git(format!("{target} is missing"))),
    }
}

/// Each check in `owners`, with its branches: those before `stopped`
/// passed, the one at `stopped` ended `how`, and those after did not run.
fn verdicts(
    owners: &[(Vec<String>, Vec<String>)],
    stopped: usize,
    how: CheckVerdict,
) -> Vec<IntegrationCheck> {
    owners
        .iter()
        .enumerate()
        .map(|(index, (check, branches))| IntegrationCheck {
            check: check.clone(),
            branches: branches.clone(),
            outcome: match index.cmp(&stopped) {
                std::cmp::Ordering::Less => CheckVerdict::Passed,
                std::cmp::Ordering::Equal => how,
                std::cmp::Ordering::Greater => CheckVerdict::NotRun,
            },
        })
        .collect()
}

/// `error` from integrating several branches, said with their names, which
/// `name` gives for a git branch; `owners` as in [`verdicts`].
fn many_error(
    error: IntegrationError,
    target: &str,
    name: impl Fn(&str) -> String,
    owners: &[(Vec<String>, Vec<String>)],
) -> Error {
    match error {
        IntegrationError::ConflictWith {
            candidate,
            merged,
            files,
        } => Error::ConflictBetween {
            branch: name(&candidate),
            target: target.to_owned(),
            merged: merged.iter().map(|m| name(m)).collect(),
            files,
        },
        IntegrationError::CheckStopped { index, error } => match *error {
            IntegrationError::CheckFailed {
                status,
                output_tail,
            } => Error::CheckFailed {
                output_tail,
                ran: Some(Box::new(FailedCheck {
                    command: owners
                        .get(index)
                        .map_or_else(Vec::new, |(check, _)| check.clone()),
                    status: ops::exit_text(status),
                })),
                checks: verdicts(owners, index, CheckVerdict::Failed),
                shared: None,
                own_work: Vec::new(),
            },
            IntegrationError::CheckTimedOut {
                timeout,
                output_tail,
            } => Error::CheckTimedOut {
                timeout,
                output_tail,
                checks: verdicts(owners, index, CheckVerdict::TimedOut),
            },
            IntegrationError::CheckNotStarted(e) => Error::CheckNotStarted {
                reason: e.to_string(),
                checks: verdicts(owners, index, CheckVerdict::NotStarted),
            },
            other => ops::integration_error(other, target),
        },
        other => ops::integration_error(other, target),
    }
}

/// The commit on `target`'s first-parent line that brought `commit` in.
fn brought_in_by(yard: &Yard, commit: &str, target: &str) -> Result<Option<String>, Error> {
    yard.repo
        .brought_in_by(&Commit(commit.to_owned()), target)
        .map(|found| found.map(|c| c.0))
        .map_err(git::error)
}

/// `commit`, short, with its subject.
fn describe(yard: &Yard, commit: &str) -> String {
    match git::run(&yard.root, &["log", "-1", "--format=%h %s", commit]) {
        Ok(line) if !line.trim().is_empty() => line.trim().to_owned(),
        _ => commit.to_owned(),
    }
}

/// Mark merged each of `parent`'s settled children whose candidate
/// `parent`'s git branch now contains, through the commit that brought it
/// in, and let what depends on them advance. A child another engine holds
/// is left for the next look. Returns the children marked.
pub(crate) fn reconcile_children(yard: &Yard, parent: &str) -> Vec<String> {
    let store = yard.store();
    let Ok(Some(record)) = store.backend().read(parent) else {
        return Vec::new();
    };
    if record.info.children.is_empty() {
        return Vec::new();
    }
    let target = record.info.git_branch.clone();
    let Ok(Some(head)) = git::local_branch(&yard.root, &target) else {
        return Vec::new();
    };
    let mut marked = Vec::new();
    for child in &record.info.children {
        let Ok(Some(found)) = store.backend().read(child) else {
            continue;
        };
        let reconcilable = matches!(
            found.info.status,
            BranchStatus::Ready | BranchStatus::Interrupted
        );
        let Some(candidate) = found.info.candidate.as_ref().filter(|_| reconcilable) else {
            continue;
        };
        let contained = git::test(
            &yard.root,
            &["merge-base", "--is-ancestor", &candidate.commit, &head],
        )
        .unwrap_or(false);
        if !contained {
            continue;
        }
        if let Some(done) = best_effort(
            "record a child its parent already contains as merged",
            mark_contained(yard, child, &target),
        ) {
            if done {
                marked.push(child.clone());
            }
        }
    }
    for child in &marked {
        crate::graph::settled(yard, child, None);
    }
    marked
}

/// Record `name` as merged into `target`, which contains its candidate.
/// False when it changed meanwhile, or another engine holds it.
fn mark_contained(yard: &Yard, name: &str, target: &str) -> Result<bool, Error> {
    let (mut record, lease) = match ops::hold(yard, name) {
        Ok(held) => held,
        Err(Error::Running(_)) => return Ok(false),
        Err(error) => return Err(error),
    };
    let Some(candidate) = record.info.candidate.clone() else {
        lease.release()?;
        return Ok(false);
    };
    if !matches!(
        record.info.status,
        BranchStatus::Ready | BranchStatus::Interrupted
    ) {
        lease.release()?;
        return Ok(false);
    }
    let Some(via) = brought_in_by(yard, &candidate.commit, target)? else {
        lease.release()?;
        return Ok(false);
    };
    let store = yard.store();
    let mut recorder = Recorder::fenced(&store, lease.fence(), None);
    recorder.record(Activity::Warning(format!(
        "{target} contains its candidate, brought in by {}; recorded as merged",
        describe(yard, &via)
    )))?;
    record.info.status = BranchStatus::Merged {
        target: target.to_owned(),
        commit: via,
    };
    lease.finish(&Ending::settled(&record))?;
    Ok(true)
}

//! A branch offers what its git branch holds.
//!
//! The end of a turn records the branch's candidate: where its git branch
//! is, against the commit it started from. Between turns the git branch
//! moves too. A person commits in the branch's folder, `by merge kid --into
//! by/lead` and `by integrate kid` merge into it, and delegating commits the
//! files that were left in it. The record would go on naming the commit
//! before that, and whoever merged, forked or showed the branch would leave
//! out what came since, without a word.
//!
//! So a step between turns brings the record along with the git branch
//! first. Whatever takes the branch's lease gets it that way
//! ([`crate::ops::hold`], [`let_go`]), and so does whatever only reads it
//! ([`current`]), without taking the lease: who finds one leaves it to its
//! holder to land what is ready, or to wake the branch. Opening the
//! repository does it for every branch, as does [`Yard::catch_up`] for one
//! that is kept open ([`all`]), and whoever moves a git branch does it for
//! that one right after ([`moved`]).

use std::collections::BTreeSet;
use std::time::{Duration, Instant};

use branchyard_support::best_effort_once;
use branchyard_workspace::BRANCH_PREFIX;

use crate::git::{self, In};
use crate::state::{Amended, Ending, Lease, Record};
use crate::wake::is_parked;
use crate::workspace::LOOK;
use crate::{Activity, BranchStatus, CandidateInfo, Error, Yard};

/// What a branch that started from `base` offers with its git branch at
/// `head`: nothing, when it holds what it started from.
pub(crate) fn of<'a>(
    root: impl Into<In<'a>>,
    base: &str,
    head: &str,
) -> Result<Option<CandidateInfo>, Error> {
    let root = root.into();
    if git::same_tree(root, base, head)? {
        return Ok(None);
    }
    let (files_changed, insertions, deletions) = git::numstat(root, base, head)?;
    Ok(Some(CandidateInfo {
        commit: head.to_owned(),
        files_changed,
        insertions,
        deletions,
    }))
}

/// A record brought along with its git branch.
pub(crate) struct Along {
    pub record: Record,
    /// What its log says of it.
    pub said: Activity,
    was: BranchStatus,
}

impl Along {
    /// The record to store, and what its log gets with it.
    pub fn ending(&self) -> Ending<'_> {
        Ending::changed(&self.record, &self.was).after(self.said.clone())
    }
}

/// Whether the git branch says what a branch with this status offers.
fn follows(status: &BranchStatus) -> bool {
    match status {
        // The end of its turn says it.
        BranchStatus::Running => false,
        // It has no git branch yet.
        BranchStatus::Waiting | BranchStatus::Blocked { .. } => false,
        // Nothing lands it, but whoever names it may merge it after all.
        BranchStatus::Discarded { .. }
        | BranchStatus::Ready
        | BranchStatus::NoChanges
        | BranchStatus::WaitingOnChildren
        | BranchStatus::AwaitingPlanApproval
        | BranchStatus::Interrupted
        | BranchStatus::BudgetExceeded { .. }
        | BranchStatus::Failed { .. }
        | BranchStatus::Merged { .. } => true,
    }
}

/// Where `record` says that its git branch is: at its candidate, or where
/// it started.
fn recorded(record: &Record) -> &str {
    match &record.info.candidate {
        Some(candidate) => &candidate.commit,
        None => &record.info.base,
    }
}

/// What `record` settles to: while it waits on its children, what it ends as
/// if nothing wakes it. A merge ends its waiting, and what it waited with
/// stays in the record.
fn settles(record: &mut Record) -> &mut BranchStatus {
    match record.parked.as_mut() {
        Some(parked) if is_parked(&record.info.status) => &mut parked.ended,
        _ => &mut record.info.status,
    }
}

/// Whether the local branch `target` has `commit`.
fn has(root: In<'_>, target: &str, commit: &str) -> Result<bool, Error> {
    match git::local_branch(root, target)? {
        Some(there) => git::test(root, &["merge-base", "--is-ancestor", commit, &there]),
        None => Ok(false),
    }
}

/// Whether `record`'s branch, at `head` with the files that it started from,
/// has something to merge all the same: its work was merged, and it has taken
/// that back since, which the target does not know.
fn takes_back(yard: &Yard, root: In<'_>, record: &Record, head: &str) -> Result<bool, Error> {
    let events = crate::record::read(&yard.store(), &record.info.name)?;
    let merged = events.iter().rev().find_map(|event| match &event.activity {
        Activity::Status(BranchStatus::Merged { target, .. }) => Some(target),
        _ => None,
    });
    match merged {
        Some(target) => Ok(!has(root, target, head)?),
        None => Ok(false),
    }
}

/// When a look that begins now has to end. An agent can write where git keeps
/// its references and its objects, and git waits for ever for a named pipe.
fn in_time() -> Instant {
    Instant::now() + LOOK
}

/// `record` as it should be stored, when its git branch is elsewhere than it
/// says; `None` when it is there, or when the status does not go by it.
pub(crate) fn along(yard: &Yard, record: &Record) -> Result<Option<Along>, Error> {
    along_by(yard, record, in_time())
}

/// [`along`], which fails if git has not said all by `until`.
fn along_by(yard: &Yard, record: &Record, until: Instant) -> Result<Option<Along>, Error> {
    let info = &record.info;
    if !follows(&info.status) || info.base.is_empty() {
        return Ok(None);
    }
    let head = yard.repo.branch_head(&info.git_branch, until);
    let Some(head) = head.map_err(git::error)?.map(|head| head.0) else {
        return Ok(None);
    };
    if head == recorded(record) {
        return Ok(None);
    }
    let root = In {
        dir: yard.root(),
        until: Some(until),
    };
    let mut candidate = of(root, &info.base, &head)?;
    if candidate.is_none() && takes_back(yard, root, record, &head)? {
        candidate = Some(CandidateInfo {
            commit: head.clone(),
            files_changed: 0,
            insertions: 0,
            deletions: 0,
        });
    }
    if candidate.is_none() && info.candidate.is_none() {
        return Ok(None);
    }
    let was = info.status.clone();
    let mut record = record.clone();
    let settles = settles(&mut record);
    match (&candidate, &*settles) {
        // Brought up to where it was merged, it has nothing new for that, and
        // stays merged; but what it holds may go elsewhere.
        (_, BranchStatus::Merged { target, .. }) if has(root, target, &head)? => {}
        (Some(_), BranchStatus::NoChanges | BranchStatus::Merged { .. }) => {
            *settles = BranchStatus::Ready;
        }
        (None, BranchStatus::Ready | BranchStatus::Merged { .. }) => {
            *settles = BranchStatus::NoChanges;
        }
        _ => {}
    }
    let said = match &candidate {
        Some(candidate) => Activity::Snapshot(candidate.clone()),
        None => Activity::Warning(format!(
            "{} has the files it started from again, and nothing to merge",
            record.info.git_branch
        )),
    };
    record.info.candidate = candidate;
    Ok(Some(Along { record, said, was }))
}

/// `name`'s record, brought along with its git branch, for a step that acts
/// on its candidate without holding it.
pub(crate) fn current(yard: &Yard, name: &str) -> Result<Record, Error> {
    bring(yard, yard.store().read(name)?, in_time())
}

/// [`current`] for a look at the branch, which shows what is stored when git
/// cannot tell where the branch is.
pub(crate) fn shown(yard: &Yard, name: &str) -> Result<Record, Error> {
    let record = yard.store().read(name)?;
    let brought = bring(yard, record.clone(), in_time());
    let brought = best_effort_once(&along_with(name), brought);
    Ok(brought.unwrap_or(record))
}

/// `record`, as it was read, brought along with its git branch and stored
/// so, unless someone holds the branch. Fails if that takes longer than
/// `until`.
fn bring(yard: &Yard, mut record: Record, until: Instant) -> Result<Record, Error> {
    let store = yard.store();
    while let Some(along) = along_by(yard, &record, until)? {
        match store.amend(&record, &along.ending())? {
            Amended::Written | Amended::Held => return Ok(along.record),
            Amended::Changed => record = store.read(&record.info.name)?,
        }
    }
    Ok(record)
}

/// What a step that may fail says that it was doing.
fn along_with(name: &str) -> String {
    format!("bring {name} along with its git branch")
}

/// End a hold on a branch whose git branch may have moved under it, as when
/// its children landed in it.
pub(crate) fn let_go(yard: &Yard, lease: Lease) -> Result<(), Error> {
    let record = yard.store().read(&lease.fence().branch)?;
    match along(yard, &record) {
        Ok(Some(along)) => lease.finish(&along.ending()),
        Ok(None) => lease.release(),
        Err(error) => {
            lease.release()?;
            Err(error)
        }
    }
}

/// The git branch `target` moved, and not by a turn of the branch whose it
/// is, if it is one's. A failure undoes nothing: the next step that takes
/// the branch brings it along.
pub(crate) fn moved(yard: &Yard, target: &str) {
    moved_by(yard, target, in_time());
}

/// [`moved`], and it is a failure too when that takes longer than `until`.
fn moved_by(yard: &Yard, target: &str, until: Instant) {
    let Some(name) = target.strip_prefix(BRANCH_PREFIX) else {
        return;
    };
    let record = yard.store().read(name);
    match record.and_then(|record| bring(yard, record, until)) {
        Err(Error::UnknownBranch(_)) => {}
        brought => {
            best_effort_once(&along_with(name), brought);
        }
    }
}

/// How long [`all`] looks at one branch. Every command waits for that, and one
/// that names the branch gives it [`LOOK`].
const GLANCE: Duration = Duration::from_secs(10);

/// Bring along every one of `records` whose git branch moved while nobody
/// looked, such as by a commit made by hand. Those `held` by an engine are
/// left to it, and one that fails to the next step that takes it.
pub(crate) fn all(yard: &Yard, records: &[Record], held: &BTreeSet<&str>) {
    all_within(yard, records, held, GLANCE);
}

/// [`all`] with `each` for a branch, and [`LOOK`] for all of them.
pub(crate) fn all_within(yard: &Yard, records: &[Record], held: &BTreeSet<&str>, each: Duration) {
    let end = in_time();
    let soon = || end.min(Instant::now() + each);
    let between_turns = |record: &&Record| {
        follows(&record.info.status) && !held.contains(record.info.name.as_str())
    };
    let ours = || records.iter().filter(between_turns);
    let branches = ours().map(|record| record.info.git_branch.as_str());
    let heads = yard.repo.branch_heads(branches, soon());
    for record in ours() {
        let branch = record.info.git_branch.as_str();
        let moved = match heads.as_ref().map(|heads| heads.get(branch)) {
            Ok(head) => head.is_some_and(|head| head.0 != recorded(record)),
            // One of them cannot be read. It says so when asked alone, and
            // keeps no other back.
            Err(_) => true,
        };
        if moved {
            moved_by(yard, branch, soon());
        }
    }
}

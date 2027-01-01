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
use std::path::Path;

use branchyard_support::{best_effort, best_effort_once};
use branchyard_workspace::BRANCH_PREFIX;

use crate::state::{Amended, Ending, Lease, Record};
use crate::{git, Activity, BranchStatus, CandidateInfo, Error, Yard};

/// What a branch that started from `base` offers with its git branch at
/// `head`: nothing, when it holds what it started from.
pub(crate) fn of(root: &Path, base: &str, head: &str) -> Result<Option<CandidateInfo>, Error> {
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
        // It offers nothing any more.
        BranchStatus::Discarded { .. } => false,
        BranchStatus::Ready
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

/// `record` as it should be stored, when its git branch is elsewhere than it
/// says; `None` when it is there, or when the status does not go by it.
pub(crate) fn along(yard: &Yard, record: &Record) -> Result<Option<Along>, Error> {
    let info = &record.info;
    if !follows(&info.status) || info.base.is_empty() {
        return Ok(None);
    }
    let head = yard.repo.branch_head(&info.git_branch);
    let Some(head) = head.map_err(git::error)?.map(|head| head.0) else {
        return Ok(None);
    };
    if head == recorded(record) {
        return Ok(None);
    }
    let root = yard.root();
    // Brought up to where it was merged, it has nothing new for that, and
    // stays merged; but what it holds may go elsewhere.
    let still = match &info.status {
        BranchStatus::Merged { target, .. } => {
            let has =
                |there: &String| git::test(root, &["merge-base", "--is-ancestor", &head, there]);
            let there = git::local_branch(root, target)?;
            there.as_ref().map(has).transpose()? == Some(true)
        }
        _ => false,
    };
    let candidate = of(root, &info.base, &head)?;
    if candidate.is_none() && info.candidate.is_none() {
        return Ok(None);
    }
    let was = info.status.clone();
    let mut record = record.clone();
    // While it waits on its children: what it settles to if it is not woken.
    let settles = match record.parked.as_mut() {
        Some(parked) => &mut parked.ended,
        None => &mut record.info.status,
    };
    match (&candidate, &settles) {
        (_, BranchStatus::Merged { .. }) if still => {}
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
    bring(yard, yard.store().read(name)?)
}

/// [`current`] for a look at the branch, which shows what is stored when git
/// cannot tell where the branch is.
pub(crate) fn shown(yard: &Yard, name: &str) -> Result<Record, Error> {
    let record = yard.store().read(name)?;
    let brought = best_effort_once(&along_with(name), bring(yard, record.clone()));
    Ok(brought.unwrap_or(record))
}

/// `record`, as it was read, brought along with its git branch and stored
/// so, unless someone holds the branch.
fn bring(yard: &Yard, mut record: Record) -> Result<Record, Error> {
    let store = yard.store();
    while let Some(along) = along(yard, &record)? {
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
    let Some(name) = target.strip_prefix(BRANCH_PREFIX) else {
        return;
    };
    match current(yard, name) {
        Err(Error::UnknownBranch(_)) => {}
        brought => {
            best_effort(&along_with(name), brought);
        }
    }
}

/// Bring along every one of `records` whose git branch moved while nobody
/// looked, such as by a commit made by hand. Those `held` by an engine are
/// left to it, and one that fails to the next step that takes it.
pub(crate) fn all(yard: &Yard, records: &[Record], held: &BTreeSet<&str>) {
    let between_turns = |record: &&Record| {
        follows(&record.info.status) && !held.contains(record.info.name.as_str())
    };
    let ours = || records.iter().filter(between_turns);
    let heads = yard
        .repo
        .branch_heads(ours().map(|record| record.info.git_branch.as_str()));
    let Some(heads) = best_effort("see where the git branches are", heads) else {
        return;
    };
    for record in ours() {
        let head = heads.get(record.info.git_branch.as_str());
        if head.is_some_and(|head| head.0 != recorded(record)) {
            moved(yard, &record.info.git_branch);
        }
    }
}

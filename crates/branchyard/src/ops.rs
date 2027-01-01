//! Opening a yard, merging a candidate, and removing a branch.

use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use branchyard_workspace::{Candidate, Check, Commit, DiffStat, IntegrationError, Repository};
use serde_json::json;

use crate::record::Recorder;
use crate::state::{Begun, Ending, Lease, Record, Store, Taken};
use crate::{
    git, names, recover, Activity, BranchInfo, BranchStatus, Error, FailedCheck, Merged,
    RemoveOptions, Yard,
};

/// How long a branch's check may run during a merge.
pub(crate) const CHECK_TIMEOUT: Duration = Duration::from_secs(30 * 60);

const EXCLUDE: &str = ".branchyard/";

pub(crate) fn open(path: &Path) -> Result<Yard, Error> {
    open_with(path, Store::open)
}

/// [`open`] with the store `store` opens at the repository root.
pub(crate) fn open_with(
    path: &Path,
    store: impl FnOnce(&Path) -> Result<Store, Error>,
) -> Result<Yard, Error> {
    let repo = Repository::open(path).map_err(git::error)?;
    let root = repo.root().to_path_buf();
    exclude(&root)?;
    let store = store(&root)?;
    let yard = Yard {
        root,
        repo,
        store,
        hub: Default::default(),
    };
    recover::all(&yard)?;
    Ok(yard)
}

/// Take `name`'s lease for a step outside any turn, such as a merge or a
/// removal, keeping its record. Refused while a turn runs on it.
pub(crate) fn hold(yard: &Yard, name: &str) -> Result<(Record, Lease), Error> {
    recover::stale(yard, name)?;
    match yard.store().hold(name)? {
        (record, Taken::Granted(lease)) => Ok((record, lease)),
        (_, Taken::Stale | Taken::Changed) => Err(Error::Running(name.to_owned())),
    }
}

/// Add `.branchyard/` to the repository's `info/exclude` unless it is there.
/// The common git directory holds the file for every worktree, so this works
/// from a linked worktree too.
fn exclude(root: &Path) -> Result<(), Error> {
    let _lock = git::lock();
    let info = git::common_dir(root)?.join("info");
    fs::create_dir_all(&info)?;
    let path = info.join("exclude");
    let current = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    let present = current.lines().any(|line| {
        matches!(
            line.trim(),
            ".branchyard/" | "/.branchyard/" | ".branchyard" | "/.branchyard"
        )
    });
    if present {
        return Ok(());
    }
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?;
    let separator = if current.is_empty() || current.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    write!(
        file,
        "{separator}# Branchyard state (branches, event logs, worktrees)\n{EXCLUDE}\n"
    )?;
    Ok(())
}

pub(crate) fn merge(yard: &Yard, name: &str, target: &str) -> Result<Merged, Error> {
    let store = yard.store();
    let (mut record, lease) = hold(yard, name)?;
    let fence = lease.fence().clone();
    let Some(candidate) = record.info.candidate.clone() else {
        return Err(Error::NoCandidate(name.to_owned()));
    };
    if matches!(&record.info.status, BranchStatus::Merged { target: t, .. } if t == target) {
        return Err(Error::AlreadyMerged {
            target: target.to_owned(),
        });
    }
    let branch = names::validate(name)?;
    // After whoever else in this process integrates into it, so that this
    // starts from what they leave.
    let _turn = git::target(&yard.root, target);
    let expected = git::local_branch(&yard.root, target)?
        .ok_or_else(|| Error::Git(format!("no local branch named {target}")))?;
    // Journaled per candidate and target, outside any turn. A merge whose
    // engine stopped after moving the target is recognised on the next
    // attempt instead of being refused or repeated.
    let step = format!("merge {target} {}", candidate.commit);
    let intent = json!({ "target": target, "candidate": candidate.commit, "expected": expected });
    let recorded = match store.backend().begin_step(&fence, 0, &step, &intent)? {
        Begun::Done(outcome) => serde_json::from_value::<Merged>(outcome).ok(),
        Begun::Pending(intent) => {
            let landed = landed(yard, name, target, &candidate.commit, &intent)?;
            if let Some(merged) = &landed {
                let outcome = serde_json::to_value(merged).unwrap_or_default();
                store.backend().finish_step(&fence, 0, &step, &outcome)?;
            }
            landed
        }
        Begun::Fresh => None,
    };
    let merged = match recorded {
        Some(merged) => merged,
        None => {
            let merged = integrate(yard, &record, &fence, target, &expected, branch);
            match merged {
                Ok(merged) => {
                    store.backend().finish_step(
                        &fence,
                        0,
                        &step,
                        &serde_json::to_value(&merged).unwrap_or_default(),
                    )?;
                    merged
                }
                Err(error) => {
                    // Refused before the target moved: nothing happened.
                    store.backend().abandon_step(&fence, 0, &step)?;
                    return Err(error);
                }
            }
        }
    };
    record.info.status = BranchStatus::Merged {
        target: target.to_owned(),
        commit: merged.commit.clone(),
    };
    // A merged branch runs no more turns: its kept sandbox goes. Its
    // snapshots stay, for forks, until it is removed.
    let discarded = crate::snapshots::discard_kept(yard, &record, "the branch was merged");
    if !discarded.is_empty() {
        let mut recorder = Recorder::fenced(&store, &fence, None);
        for activity in discarded {
            recorder.record(activity)?;
        }
    }
    lease.finish(&Ending::settled(&record))?;
    Ok(merged)
}

/// Set a settled branch aside: it ends `discarded` with `reason`, keeps its
/// record, worktree and cost, runs no more turns and is never merged, and
/// what waits for it is blocked. A branch still `waiting` for its
/// prerequisites never starts. Refused while a turn runs, while it waits
/// on its children, and once merged;
/// discarding a discarded branch again changes nothing.
pub(crate) fn discard(yard: &Yard, name: &str, reason: &str) -> Result<BranchInfo, Error> {
    let store = yard.store();
    let (mut record, lease) = hold(yard, name)?;
    match &record.info.status {
        BranchStatus::Running => return Err(Error::Running(name.to_owned())),
        BranchStatus::Merged { target, .. } => {
            return Err(Error::Denied(format!(
                "{name} was merged into {target}; there is nothing to discard (by rm removes it)"
            )))
        }
        BranchStatus::Discarded { .. } => return Ok(record.info),
        // Parked, not settled: it is woken when its children settle.
        BranchStatus::WaitingOnChildren => {
            return Err(Error::Denied(format!(
                "{name} is waiting on its children and is woken when they settle; \
                 `by cancel {name}` ends it and stops them, then discard it"
            )))
        }
        _ => {}
    }
    record.info.status = BranchStatus::Discarded {
        reason: reason.to_owned(),
    };
    // A discarded branch runs no more turns: its kept sandbox goes, as a
    // merged one's does.
    let discarded = crate::snapshots::discard_kept(yard, &record, "the branch was discarded");
    if !discarded.is_empty() {
        let mut recorder = Recorder::fenced(&store, lease.fence(), None);
        for activity in discarded {
            recorder.record(activity)?;
        }
    }
    lease.finish(&Ending::settled(&record))?;
    // What waited for it can never start now.
    crate::graph::settled(yard, name, None);
    Ok(record.info)
}

/// For a merge whose engine stopped after recording its intent: the
/// merge, if the candidate is already in the target.
fn landed(
    yard: &Yard,
    name: &str,
    target: &str,
    candidate: &str,
    intent: &serde_json::Value,
) -> Result<Option<Merged>, Error> {
    let Some(head) = git::local_branch(&yard.root, target)? else {
        return Ok(None);
    };
    let contained = git::test(
        &yard.root,
        &["merge-base", "--is-ancestor", candidate, &head],
    )?;
    Ok(contained.then(|| Merged {
        branch: name.to_owned(),
        target: target.to_owned(),
        previous: intent
            .get("expected")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned(),
        commit: head,
        already: false,
        via: None,
    }))
}

/// Integrate the record's candidate into `target` at `expected`.
fn integrate(
    yard: &Yard,
    record: &Record,
    fence: &crate::state::Fence,
    target: &str,
    expected: &str,
    branch: branchyard_workspace::BranchName,
) -> Result<Merged, Error> {
    let store = yard.store();
    let name = record.info.name.clone();
    let candidate = record
        .info
        .candidate
        .clone()
        .ok_or_else(|| Error::NoCandidate(name.clone()))?;
    let proposal = Candidate {
        branch,
        base: Commit(record.info.base.clone()),
        head: Commit(candidate.commit.clone()),
        stat: DiffStat {
            files_changed: candidate.files_changed as usize,
            insertions: candidate.insertions as usize,
            deletions: candidate.deletions as usize,
        },
    };
    let check = record.check.clone().map(|argv| Check {
        argv,
        timeout: CHECK_TIMEOUT,
    });
    let expected = Commit(expected.to_owned());
    let reason = format!("branchyard: integrate {}", record.info.git_branch);
    // As [`branchyard_workspace::Repository::integrate`], but for the git
    // lock, which is free while the check runs.
    let integrated = git::lend(
        || yard.repo.stage(target, &expected),
        |staged| {
            let moves = {
                let _lock = git::lock();
                staged.merge(&proposal)?;
                staged.moves()?
            };
            if !moves {
                return Err(IntegrationError::AlreadyIntegrated);
            }
            staged.check(check.as_slice())?;
            let _lock = git::lock();
            let stale = staged.promote(&reason)?;
            Ok((staged.merged().clone(), stale))
        },
    );
    let integrated = integrated.map_err(|e| match integration_error(e.alone(), target) {
        Error::CheckFailed {
            output_tail,
            ran,
            checks,
            shared,
            own_work,
        } => Error::CheckFailed {
            output_tail,
            ran: ran.map(|ran| {
                Box::new(FailedCheck {
                    command: check.as_ref().map(|c| c.argv.clone()).unwrap_or_default(),
                    status: ran.status,
                })
            }),
            checks,
            shared,
            own_work,
        },
        other => other,
    });
    let (commit, stale) = integrated?;
    let mut recorder = Recorder::fenced(&store, fence, None);
    for worktree in &stale {
        recorder.record(Activity::Warning(format!(
            "{} still has {target}'s previous files; run `git read-tree -m -u {expected} \
             {commit}` there",
            worktree.display(),
        )))?;
    }
    Ok(Merged {
        branch: name,
        target: target.to_owned(),
        previous: expected.0,
        commit: commit.0,
        already: false,
        via: None,
    })
}

/// How a check ended, as [`Error::CheckFailed`]'s `status` says it:
/// `exit 3`, or `signal 9` for a check a signal killed.
pub(crate) fn exit_text(status: std::process::ExitStatus) -> String {
    use std::os::unix::process::ExitStatusExt as _;
    match (status.code(), status.signal()) {
        (Some(code), _) => format!("exit {code}"),
        (None, Some(signal)) => format!("signal {signal}"),
        (None, None) => String::new(),
    }
}

pub(crate) fn integration_error(error: IntegrationError, target: &str) -> Error {
    match error {
        IntegrationError::TargetMoved { expected, actual } => Error::TargetMoved {
            expected: expected.0,
            actual: actual.map(|c| c.0),
        },
        IntegrationError::Conflict { files } => Error::Conflict { files },
        IntegrationError::CheckFailed {
            status,
            output_tail,
        } => Error::CheckFailed {
            output_tail,
            ran: Some(Box::new(FailedCheck {
                command: Vec::new(),
                status: exit_text(status),
            })),
            checks: Vec::new(),
            shared: None,
            own_work: Vec::new(),
        },
        IntegrationError::CheckTimedOut {
            timeout,
            output_tail,
        } => Error::CheckTimedOut {
            timeout,
            output_tail,
            checks: Vec::new(),
        },
        IntegrationError::CheckStopped { error, .. } => integration_error(*error, target),
        IntegrationError::CheckNotStarted(e) => Error::CheckNotStarted {
            reason: e.to_string(),
            checks: Vec::new(),
        },
        IntegrationError::DirtyTarget { worktree } => Error::DirtyTarget(worktree),
        IntegrationError::AlreadyIntegrated => Error::AlreadyMerged {
            target: target.to_owned(),
        },
        IntegrationError::InvalidCandidate(message) => Error::InvalidCandidate(message),
        IntegrationError::Git(e) => git::error(e),
        other => Error::Git(other.to_string()),
    }
}

pub(crate) fn remove(
    yard: &Yard,
    name: &str,
    options: &RemoveOptions,
) -> Result<Option<crate::WorkspaceReport>, Error> {
    remove_noting(yard, name, options, None)
}

/// [`remove`], recording `note` first: the last thing the branch's log
/// says, which stays in the repository's feed after the branch is gone.
pub(crate) fn remove_noting(
    yard: &Yard,
    name: &str,
    options: &RemoveOptions,
    note: Option<Activity>,
) -> Result<Option<crate::WorkspaceReport>, Error> {
    let store = yard.store();
    let (record, lease) = hold(yard, name)?;
    // Journaled so a removal cut short says so; repeating it finishes it.
    store
        .backend()
        .begin_step(lease.fence(), 0, "remove", &json!({}))?;
    // Best-effort: what it did goes in the log, and the removal goes on.
    let teardown = crate::workspace::teardown(yard, &record, Some(lease.fence()))?;
    let mut recorder = Recorder::fenced(&store, lease.fence(), None);
    if let Some(note) = note {
        recorder.record(note)?;
    }
    if let Some(report) = &teardown {
        recorder.record(Activity::Workspace(report.clone()))?;
    }
    // Its kept sandbox and its provider snapshots go with it.
    for activity in crate::snapshots::release_all(yard, &record) {
        recorder.record(activity)?;
    }
    let merged = matches!(record.info.status, BranchStatus::Merged { .. });
    let branch = names::validate(name)?;
    // Links into a prepared environment go first, and only links: what
    // they point at is shared.
    if let Some(workspace) = &record.workspace {
        branchyard_workspace::materialize::remove_links(
            &record.info.worktree,
            &workspace.spec.share,
        );
    }
    {
        let _lock = git::lock();
        match yard.repo.workspace(&branch).map_err(git::error)? {
            Some(workspace) => workspace.remove(!merged).map_err(git::error)?,
            None => {
                let git_branch = branch.branch();
                if !merged && git::branch_exists(&yard.root, &git_branch)? {
                    git::run(&yard.root, &["branch", "--quiet", "-D", &git_branch])?;
                }
            }
        }
    }
    crate::checkpoint::remove_refs(&yard.root, name)?;
    store.delete_held(lease)?;
    // Its task lists it as removed, and the name is free for another.
    crate::tasks::forget(&yard.root, name);
    crate::split::forget(yard, name);
    // What waited for it can never start now.
    crate::graph::settled(yard, name, None);
    crate::storage::gc_after_removal(&store)?;
    if !options.keep_credentials {
        remove_credentials(&store, &record)?;
    }
    remove_home(&store, &record)?;
    // Its private temporary directory, which nothing else uses, its
    // egress proxy's certificate authority, and the skills staged for it
    // when it had no private home.
    branchyard_support::cleanup_dir(store.tmp(name));
    branchyard_support::cleanup_dir(store.egress(name));
    branchyard_support::cleanup_dir(crate::capabilities::cache(store.dir(), name));
    Ok(teardown)
}

/// Remove the credentials provisioning wrote in the branch's private home,
/// before the home itself goes or while a fork keeps it. A branch still
/// running in a shared home keeps them until its turn ends; its next turn
/// provisions them again anyway.
fn remove_credentials(store: &Store, record: &Record) -> Result<(), Error> {
    let Some(home) = &record.home else {
        return Ok(());
    };
    if !home.is_dir() {
        return Ok(());
    }
    let running = store.list()?.iter().any(|other| {
        other.home.as_ref() == Some(home) && other.info.status == BranchStatus::Running
    });
    if running {
        return Ok(());
    }
    branchyard_provision::apply::remove_credentials(home)
        .map(|_| ())
        .map_err(|e| Error::State(format!("could not remove the credentials in its home: {e}")))
}

/// Delete an isolated home no remaining branch uses. Forks share their
/// parent's so they can find its sessions.
fn remove_home(store: &Store, record: &Record) -> Result<(), Error> {
    let Some(home) = &record.home else {
        return Ok(());
    };
    let shared = store
        .list()?
        .iter()
        .any(|other| other.home.as_ref() == Some(home));
    if !shared && home.starts_with(store.dir()) {
        match fs::remove_dir_all(home) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

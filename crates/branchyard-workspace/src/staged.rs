//! An integration in its steps: merge, check, promote.

use std::path::{Path, PathBuf};

use branchyard_support::best_effort;

use crate::check::{self, Check, CheckOutcome};
use crate::git::{is_object_id, Git, GitError};
use crate::integrate::{merge, TempWorktree};
use crate::{Candidate, Commit, IntegrationError, MergedCandidate, Repository};

/// Candidates merged into a target branch as it was, each on top of the one
/// before it, in a temporary worktree that is removed when this is dropped.
/// The target itself moves only with [`Staged::promote`].
///
/// These are the steps of [`Repository::integrate_many`], for a caller that
/// goes on without a candidate that conflicts ([`Staged::merge`]), or that
/// takes turns with others at writing to the repository: every step does, the
/// drop included, except [`Staged::check`], which may run for many minutes.
#[derive(Debug)]
pub struct Staged<'r> {
    repo: &'r Repository,
    target: String,
    target_ref: String,
    previous: Commit,
    merged: Commit,
    candidates: Vec<MergedCandidate>,
    /// `merged` checked out: made for the first candidate that needs a merge,
    /// and again after one whose failure git could not undo.
    scratch: Option<TempWorktree>,
}

impl Repository {
    /// Starts an integration into `target`, a local branch, with nothing
    /// merged yet. [`IntegrationError::TargetMoved`] unless it is at
    /// `expected`.
    pub fn stage(&self, target: &str, expected: &Commit) -> Result<Staged<'_>, IntegrationError> {
        let target_ref = self.target_ref(target)?;
        if !is_object_id(expected.as_str()) {
            return Err(GitError::InvalidRevision(expected.0.clone()).into());
        }
        let actual = self.read_ref(&target_ref)?;
        if actual.as_ref() != Some(expected) {
            return Err(IntegrationError::TargetMoved {
                expected: expected.clone(),
                actual,
            });
        }
        Ok(Staged {
            repo: self,
            target: target.to_owned(),
            target_ref,
            previous: expected.clone(),
            merged: expected.clone(),
            candidates: Vec::new(),
            scratch: None,
        })
    }
}

impl Staged<'_> {
    /// Merges `candidate` on top of those before it. One that the target or
    /// one of those already contains gets no merge commit, and is no error.
    ///
    /// After an error everything is as before the call, so the next candidate
    /// merges, and the checks run, as if this one was never tried.
    pub fn merge(&mut self, candidate: &Candidate) -> Result<(), IntegrationError> {
        let branch = candidate.branch.branch();
        let onto = self.merged.clone();
        let made = match self.repo.validate_candidate(candidate, &onto) {
            Ok(()) => {
                let worktree = self.worktree()?;
                let made = merge(&worktree, candidate, &self.target, &onto);
                if made.is_err() && !undone(&worktree) {
                    self.scratch = None;
                }
                made
            }
            Err(error) => Err(error),
        };
        let made = match made {
            Ok(commit) => Some(commit),
            Err(IntegrationError::AlreadyIntegrated) => None,
            Err(IntegrationError::Conflict { files }) => {
                return Err(IntegrationError::ConflictWith {
                    candidate: branch,
                    merged: self
                        .candidates
                        .iter()
                        .filter(|before| before.merge.is_some())
                        .map(|before| before.branch.clone())
                        .collect(),
                    files,
                })
            }
            Err(error) => return Err(error),
        };
        if let Some(commit) = &made {
            self.merged = commit.clone();
        }
        self.candidates.push(MergedCandidate {
            branch,
            head: candidate.head.clone(),
            onto,
            merge: made,
        });
        Ok(())
    }

    /// Where the merges are made. A target whose checkout has uncommitted
    /// changes is refused before anything is.
    fn worktree(&mut self) -> Result<PathBuf, IntegrationError> {
        if let Some(made) = &self.scratch {
            return Ok(made.path.clone());
        }
        self.repo
            .refuse_dirty_checkouts(&self.target_ref, &self.previous, None)?;
        let made = TempWorktree::create(self.repo, &self.merged)?;
        Ok(self.scratch.insert(made).path.clone())
    }

    /// Whether promoting would move the target: not when it already
    /// contained every candidate. What promoting would refuse as things are
    /// ([`IntegrationError::DirtyTarget`]) is refused here, so a caller
    /// learns of it before the checks run and not after.
    pub fn moves(&mut self) -> Result<bool, IntegrationError> {
        if self.merged == self.previous {
            return Ok(false);
        }
        // Here and not first in [`Staged::check`], which writes nothing to
        // the repository.
        self.worktree()?;
        self.repo
            .refuse_dirty_checkouts(&self.target_ref, &self.previous, Some(&self.merged))?;
        Ok(true)
    }

    /// Runs `checks`, in order, on the merge of all the candidates, and
    /// returns the last [`OUTPUT_TAIL_BYTES`](crate::OUTPUT_TAIL_BYTES)
    /// bytes of each one's output. The first that does not pass is
    /// [`IntegrationError::CheckStopped`], and those after it do not run.
    /// None runs when no candidate needed a merge.
    pub fn check(&mut self, checks: &[Check]) -> Result<Vec<String>, IntegrationError> {
        if self.merged == self.previous {
            return Ok(Vec::new());
        }
        let worktree = self.worktree()?;
        let mut tails = Vec::new();
        for (index, check) in checks.iter().enumerate() {
            let error = match check::run(check, &worktree) {
                Err(e) => IntegrationError::CheckNotStarted(e),
                Ok((CheckOutcome::Exited(status), tail)) if status.success() => {
                    tails.push(tail);
                    continue;
                }
                Ok((CheckOutcome::Exited(status), output_tail)) => IntegrationError::CheckFailed {
                    status,
                    output_tail,
                },
                Ok((CheckOutcome::TimedOut, output_tail)) => IntegrationError::CheckTimedOut {
                    timeout: check.timeout,
                    output_tail,
                },
            };
            return Err(IntegrationError::CheckStopped {
                index,
                error: Box::new(error),
            });
        }
        Ok(tails)
    }

    /// Moves the target to the merge of all the candidates with one
    /// compare-and-swap, and then the files of each worktree that has it
    /// checked out. Returns the worktrees whose files could not follow; see
    /// [`IntegratedMany::stale_checkouts`](crate::IntegratedMany::stale_checkouts).
    pub fn promote(&self, reason: &str) -> Result<Vec<PathBuf>, IntegrationError> {
        self.repo
            .promote(&self.target_ref, &self.previous, &self.merged, reason)
    }

    /// The target before this integration.
    pub fn previous(&self) -> &Commit {
        &self.previous
    }

    /// The merge of all the candidates so far; [`Staged::previous`] while
    /// none needed one.
    pub fn merged(&self) -> &Commit {
        &self.merged
    }

    /// The candidates merged so far, in order.
    pub fn candidates(&self) -> &[MergedCandidate] {
        &self.candidates
    }
}

/// Takes back a merge that failed in `worktree`. Whether that left nothing of
/// it there: git gives up where a directory of one side is a file of the
/// other, and does not start where the merge died while it wrote its files (a
/// disk that is full, a filter that fails).
fn undone(worktree: &Path) -> bool {
    let aborted = best_effort(
        "abort the merge",
        Git::new(worktree).args(["merge", "--abort"]).run(),
    );
    let left = aborted.and_then(|_| {
        best_effort(
            "look for what an aborted merge left",
            Git::new(worktree)
                .args(["status", "--porcelain", "--ignored"])
                .args(["--untracked-files=all", "--ignore-submodules=none"])
                .run(),
        )
    });
    left.is_some_and(|left| left.is_empty())
}

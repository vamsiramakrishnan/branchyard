//! Git-native workspaces for Branchyard: one branch per child agent, one
//! commit per candidate, and validated promotion into a target branch.
//!
//! Every child works on `by/<name>` in its own `git worktree`. A
//! [`Workspace::snapshot`] turns its state into a [`Candidate`], an exact
//! commit. [`Repository::integrate`] merges that commit in a private
//! temporary worktree, runs a trusted [`Check`] on the exact merge result,
//! and promotes it with a compare-and-swap of the target ref against the
//! commit the caller expected. [`Repository::integrate_many`] does the same
//! for several candidates at once: merged in order in one worktree, checked
//! once on the result, promoted with one compare-and-swap.
//!
//! Guarantees:
//! - The target ref changes only through that compare-and-swap, and only to
//!   a merge commit whose parents are the expected target and the candidate
//!   head. A moved target, conflict, failed or timed-out check, or dirty
//!   checkout leaves it unchanged.
//! - Merges and checks never run in the user's working tree. The temporary
//!   worktree is removed on every return path.
//! - An interruption before the compare-and-swap leaves the target
//!   untouched. The swap is a single ref update. An interruption after it,
//!   before a checkout of the target has followed, is finished by whatever
//!   reads that checkout next, or by [`Repository::finish_moves`].
//! - git runs from argument vectors, never a shell, with hooks disabled for
//!   Branchyard's own commits, merges, and checkouts.
//!
//! Not guaranteed:
//! - Authorization, sandboxing, or trust in the check command; the caller
//!   decides what may run and where.
//! - Durable recording. Git and the caller's database do not share a
//!   transaction; the caller persists the promotion intent (expected and
//!   merged commits) and reconciles against the actual ref after a crash.
//! - Protection against processes that write the repository's files or refs
//!   without going through git's own locking.
//! - Portability beyond Unix-like hosts with git 2.36 or later.
mod branch;
mod check;
pub mod git;
pub mod include;
mod integrate;
mod look;
pub mod materialize;
mod moving;
mod power;
mod repo;
mod staged;
mod stand_in;
mod worktree_list;

pub use branch::{BranchName, InvalidBranchName, BRANCH_PREFIX};
pub use check::{Check, OUTPUT_TAIL_BYTES};
pub use git::{Git, GitError};
pub use integrate::{
    CheckResult, Integrated, IntegratedMany, IntegrationError, MergedCandidate, MergedWorktree,
    Verified,
};
pub use look::{InnerRepository, Look, OnlyThere};
pub use moving::unlock;
pub use power::{mktree, sync_new_objects};
pub use repo::{Candidate, Commit, DiffStat, Rebased, Repository, Workspace};
pub use staged::Staged;

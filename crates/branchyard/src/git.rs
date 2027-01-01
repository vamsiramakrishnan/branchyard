//! The few git queries the engine makes itself, through
//! `branchyard_workspace`'s [`Git`], the one place that starts `git`;
//! everything that changes branches or worktrees goes through
//! `branchyard_workspace`'s repository API.

use branchyard_support::{CondvarExt as _, LockExt as _};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Instant;

use branchyard_workspace::{Git, GitError};

use crate::Error;

/// Serializes this process's writes to the repository's shared state.
/// Worktree creation, branch deletion and `git config` take the same
/// `config` lock, and git fails rather than waits when it is held, so
/// parallel branches would otherwise fail at random.
static WRITES: Mutex<()> = Mutex::new(());

pub(crate) fn lock() -> MutexGuard<'static, ()> {
    WRITES.lock_recovering("WRITES")
}

/// What `make` returns, lent to `work` and then dropped: [`lock`] is held to
/// make it and to drop it, and free while `work` runs, which takes it for
/// what it writes. For a temporary worktree that a check runs in for
/// minutes, while other branches start, end their turns and are merged.
pub(crate) fn lend<T, R, E>(
    make: impl FnOnce() -> Result<T, E>,
    work: impl FnOnce(&mut T) -> Result<R, E>,
) -> Result<R, E> {
    let mut made = {
        let _lock = lock();
        make()?
    };
    let worked = work(&mut made);
    let _lock = lock();
    drop(made);
    worked
}

/// The branches this process integrates into now: the repository's root and
/// the branch's name.
static TARGETS: Mutex<BTreeSet<(PathBuf, String)>> = Mutex::new(BTreeSet::new());
static TARGET_FREE: Condvar = Condvar::new();

/// This process's turn at integrating into a branch, until it is dropped.
pub(crate) struct Target((PathBuf, String));

/// Wait for this process's turn at integrating into `branch` of the
/// repository at `root`, or at committing to it. A check runs between reading
/// the branch and moving it, with [`lock`] free: of two integrations at once,
/// the later to end would find that the branch had moved, its check run for
/// nothing.
///
/// Taken before [`lock`], and after the leases of the branches to integrate,
/// which nobody waits for.
pub(crate) fn target(root: &Path, branch: &str) -> Target {
    let key = (root.to_owned(), branch.to_owned());
    let mut taken = TARGETS.lock_recovering("TARGETS");
    while !taken.insert(key.clone()) {
        taken = TARGET_FREE.wait_recovering(taken, "TARGETS");
    }
    Target(key)
}

/// Whether something in this process integrates into `branch` now, so that
/// [`target`] would wait.
pub(crate) fn integrating(root: &Path, branch: &str) -> bool {
    let key = (root.to_owned(), branch.to_owned());
    TARGETS.lock_recovering("TARGETS").contains(&key)
}

impl Drop for Target {
    fn drop(&mut self) {
        TARGETS.lock_recovering("TARGETS").remove(&self.0);
        TARGET_FREE.notify_all();
    }
}

/// Hold this while running git commands that write a repository's shared
/// state from outside the engine, such as a server adding and removing a
/// worktree of its own: the engine's worktree, branch and config writes in
/// this process wait for it, and it for them. Two `git worktree add` of one
/// repository at once fail at random, one reading the other's half-written
/// `.git/worktrees/<id>/` (`fatal: failed to read .../commondir`).
pub fn hold_writes() -> MutexGuard<'static, ()> {
    lock()
}

/// Where git runs, and when it must have ended, if it must.
#[derive(Clone, Copy)]
pub(crate) struct In<'a> {
    pub dir: &'a Path,
    pub until: Option<Instant>,
}

impl<'a, P: AsRef<Path> + ?Sized> From<&'a P> for In<'a> {
    fn from(dir: &'a P) -> In<'a> {
        let dir = dir.as_ref();
        In { dir, until: None }
    }
}

impl In<'_> {
    fn git(self, args: &[&str]) -> Git {
        let git = Git::new(self.dir).args(args);
        match self.until {
            Some(until) => git.until(until),
            None => git,
        }
    }
}

/// Run git in `dir` and return stdout, or the exit's stderr as an error.
pub(crate) fn run<'a>(dir: impl Into<In<'a>>, args: &[&str]) -> Result<String, Error> {
    dir.into().git(args).run().map_err(error)
}

/// `git worktree remove --force path`, for a caller that holds [`lock`] and
/// removes the directory itself afterwards. A path git does not know as a
/// worktree (a half-made one) is nothing to report; any other failure is.
pub(crate) fn remove_worktree(root: &Path, path: &Path) {
    let removed = run(
        root,
        &["worktree", "remove", "--force", &path.display().to_string()],
    );
    match removed {
        Err(e) if e.to_string().contains("is not a working tree") => {}
        other => {
            branchyard_support::best_effort(
                &format!("remove the worktree {}", path.display()),
                other,
            );
        }
    }
}

/// Whether git exits successfully.
pub(crate) fn test<'a>(dir: impl Into<In<'a>>, args: &[&str]) -> Result<bool, Error> {
    dir.into().git(args).succeeds().map_err(error)
}

fn output<'a>(dir: impl Into<In<'a>>, args: &[&str]) -> Result<(bool, String, String), Error> {
    let (out, _) = dir.into().git(args).output().map_err(error)?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

/// The branch checked out at `root`, or `None` when HEAD is detached: the
/// default target of a merge.
pub fn current_branch(root: &Path) -> Result<Option<String>, Error> {
    branchyard_workspace::git::current_branch(root).map_err(error)
}

/// The repository's common git directory, shared by all its worktrees.
pub(crate) fn common_dir(root: &Path) -> Result<PathBuf, Error> {
    let dir = run(
        root,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    Ok(PathBuf::from(dir.trim_end_matches('\n')))
}

pub(crate) fn branch_exists(root: &Path, git_branch: &str) -> Result<bool, Error> {
    test(
        root,
        &[
            "show-ref",
            "--verify",
            "--quiet",
            &format!("refs/heads/{git_branch}"),
        ],
    )
}

/// The commit `refs/heads/<branch>` points at, if the branch exists.
pub(crate) fn local_branch<'a>(
    root: impl Into<In<'a>>,
    branch: &str,
) -> Result<Option<String>, Error> {
    if branch.is_empty() || branch.starts_with('-') {
        return Ok(None);
    }
    let (ok, stdout, _) = output(
        root,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("refs/heads/{branch}^{{commit}}"),
        ],
    )?;
    Ok(ok.then(|| stdout.trim().to_owned()))
}

pub(crate) fn diff(root: &Path, base: &str, head: &str) -> Result<String, Error> {
    run(
        root,
        &["diff", "--no-color", "--no-ext-diff", base, head, "--"],
    )
}

pub(crate) fn error(error: GitError) -> Error {
    match error {
        GitError::NotAWorkTree(path) => Error::NotARepository(path),
        GitError::BranchExists(name) => Error::BranchExists(name.to_string()),
        other => Error::Git(other.to_string()),
    }
}

/// The full commit ID `rev` names in `dir`, if it names one.
pub(crate) fn commit(dir: &Path, rev: &str) -> Result<Option<String>, Error> {
    if rev.is_empty() || rev.starts_with('-') {
        return Ok(None);
    }
    let (ok, stdout, _) = output(
        dir,
        &[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{rev}^{{commit}}"),
        ],
    )?;
    Ok(ok.then(|| stdout.trim().to_owned()))
}

/// Point `name` at `commit`, creating it if needed.
pub(crate) fn update_ref(root: &Path, name: &str, commit: &str) -> Result<(), Error> {
    run(root, &["update-ref", "--no-deref", name, commit]).map(|_| ())
}

/// Delete `name` if it exists.
pub(crate) fn delete_ref(root: &Path, name: &str) -> Result<(), Error> {
    run(root, &["update-ref", "-d", "--no-deref", name]).map(|_| ())
}

/// Every ref under `prefix` (which ends with `/`), with the commit it names.
pub(crate) fn refs(root: &Path, prefix: &str) -> Result<Vec<(String, String)>, Error> {
    list_refs(root, &[prefix])
}

/// The refs that `which` picks, each with the commit it names.
fn list_refs(root: &Path, which: &[&str]) -> Result<Vec<(String, String)>, Error> {
    let mut list = vec!["for-each-ref", "--format=%(refname) %(objectname)"];
    list.extend(which);
    Ok(run(root, &list)?
        .lines()
        .filter_map(|line| {
            let (name, id) = line.split_once(' ')?;
            Some((name.to_owned(), id.to_owned()))
        })
        .collect())
}

/// Branchyard's branches that have `commit`, by full ref name, each with where
/// it is.
pub(crate) fn branches_with(root: &Path, commit: &str) -> Result<Vec<(String, String)>, Error> {
    let own = format!("refs/heads/{}", branchyard_workspace::BRANCH_PREFIX);
    list_refs(root, &["--contains", commit, &own])
}

/// Files changed, lines added and lines removed between two commits.
pub(crate) fn numstat<'a>(
    root: impl Into<In<'a>>,
    from: &str,
    to: &str,
) -> Result<(u32, u32, u32), Error> {
    let out = run(
        root,
        &[
            "diff",
            "--numstat",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            from,
            to,
            "--",
        ],
    )?;
    let (mut files, mut added, mut removed) = (0, 0, 0);
    for record in out.split('\0').filter(|r| !r.is_empty()) {
        let mut fields = record.splitn(3, '\t');
        let (Some(a), Some(d)) = (fields.next(), fields.next()) else {
            continue;
        };
        files += 1;
        added += a.parse::<u32>().unwrap_or(0);
        removed += d.parse::<u32>().unwrap_or(0);
    }
    Ok((files, added, removed))
}

/// The paths that differ between two commits, sorted.
pub(crate) fn changed_paths(root: &Path, from: &str, to: &str) -> Result<Vec<String>, Error> {
    let out = run(
        root,
        &[
            "diff",
            "--name-only",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            from,
            to,
            "--",
        ],
    )?;
    let mut paths: Vec<String> = out
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_owned)
        .collect();
    paths.sort();
    Ok(paths)
}

/// Whether two commits have the same tree.
pub(crate) fn same_tree<'a>(root: impl Into<In<'a>>, a: &str, b: &str) -> Result<bool, Error> {
    let root = root.into();
    let tree = |rev: &str| run(root, &["rev-parse", "--verify", &format!("{rev}^{{tree}}")]);
    Ok(tree(a)?.trim() == tree(b)?.trim())
}

/// `git status --porcelain` in `dir`, listing untracked files one by one
/// and leaving ignored ones out: empty when nothing is uncommitted.
pub(crate) fn status(dir: &Path) -> Result<String, Error> {
    run(
        dir,
        &[
            "status",
            "--porcelain",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )
}

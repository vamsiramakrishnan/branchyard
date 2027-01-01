//! Repositories, branch workspaces, and candidates.

use branchyard_support::best_effort;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::git::{self, failed, identity_args, is_object_id, Git, GitError};
use crate::{moving, power, BranchName};

/// Config key (under `branch.by/<name>.`) holding the commit a workspace
/// branch was created from. `git branch -D` removes it with the branch.
const BASE_KEY: &str = "branchyardBase";

static UNIQUE: AtomicU64 = AtomicU64::new(0);

/// A process-unique suffix for scratch paths.
pub(crate) fn unique_suffix() -> String {
    let nanos = (branchyard_support::time::now_nanos() % 1_000_000_000) as u32;
    format!(
        "{}-{nanos:08x}-{}",
        std::process::id(),
        UNIQUE.fetch_add(1, Ordering::Relaxed)
    )
}

/// A full commit object ID.
///
/// Values produced by this crate are always full IDs that resolved to a
/// commit. A hand-built value is checked again wherever it matters.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Commit(pub String);

impl Commit {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Commit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Line counts between two trees. Binary files count as changed files with
/// no lines.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiffStat {
    pub files_changed: usize,
    pub insertions: usize,
    pub deletions: usize,
}

/// An exact result to integrate: `head` is a commit on `branch` descending
/// from `base`. Identity is the commit ID, not the branch, which may move on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub branch: BranchName,
    pub base: Commit,
    pub head: Commit,
    pub stat: DiffStat,
}

/// A local, non-bare git repository, addressed through one of its working
/// trees.
#[derive(Debug, Clone)]
pub struct Repository {
    pub(crate) root: PathBuf,
    pub(crate) scratch: PathBuf,
}

impl Repository {
    /// Opens the working tree containing `path` and records its top level.
    pub fn open(path: &Path) -> Result<Repository, GitError> {
        let not_work_tree = || GitError::NotAWorkTree(path.to_path_buf());
        let out = match Git::new(path)
            .args(["rev-parse", "--is-inside-work-tree", "--show-toplevel"])
            .run()
        {
            Ok(out) => out,
            Err(GitError::Failed { .. }) => return Err(not_work_tree()),
            Err(e) => return Err(e),
        };
        let mut lines = out.lines();
        if lines.next() != Some("true") {
            return Err(not_work_tree());
        }
        let root = lines
            .next()
            .filter(|l| !l.is_empty())
            .ok_or_else(not_work_tree)?;
        Ok(Repository {
            root: PathBuf::from(root),
            scratch: std::env::temp_dir(),
        })
    }

    /// The top level of the working tree this repository was opened from.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Where temporary integration worktrees are created (default: the
    /// system temporary directory). A crash can leave one behind; it is a
    /// detached worktree that references no branch.
    pub fn set_scratch_dir(&mut self, dir: impl Into<PathBuf>) {
        self.scratch = dir.into();
    }

    /// Resolves `rev` to the full ID of the commit it names.
    pub fn resolve(&self, rev: &str) -> Result<Commit, GitError> {
        resolve_in(&self.root, rev)
    }

    /// The branch checked out in this working tree (`main`, not
    /// `refs/heads/main`), or `None` when HEAD is detached.
    pub fn current_branch(&self) -> Result<Option<String>, GitError> {
        current_branch_in(&self.root)
    }

    /// The commit that the local branch `branch` (`by/lead`) is at, or `None`
    /// when there is no such branch. See [`Repository::branch_heads`].
    pub fn branch_head(&self, branch: &str) -> Result<Option<Commit>, GitError> {
        Ok(self.branch_heads([branch])?.remove(branch))
    }

    /// The commit that each of the local `branches` is at, without those that
    /// do not exist. Read where gitrepository-layout(5) has it, in the
    /// branch's own file or in the one that git packs them into now and then,
    /// since this is asked at each look at a branch and a process costs
    /// milliseconds. Git is asked, once, for those in neither: it may keep
    /// its references another way.
    pub fn branch_heads<'a>(
        &self,
        branches: impl IntoIterator<Item = &'a str>,
    ) -> Result<BTreeMap<&'a str, Commit>, GitError> {
        let common = power::common_dir(&power::own_git_dir(&self.root)?)?;
        let heads = common.join("refs/heads");
        let inside = |part| matches!(part, Component::Normal(_));
        let mut found = BTreeMap::new();
        let (mut packed, mut elsewhere) = (BTreeSet::new(), BTreeSet::new());
        for branch in branches {
            let name = Path::new(branch);
            if branch.is_empty() || !name.components().all(inside) {
                continue;
            }
            let at = fs::read_to_string(heads.join(name));
            match at.as_deref().map(|at| at.trim_end_matches('\n')) {
                Ok(at) if is_object_id(at) => {
                    found.insert(branch, Commit(at.to_owned()));
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    packed.insert(branch);
                }
                _ => {
                    elsewhere.insert(branch);
                }
            }
        }
        // Read after the branches' own files: git removes one of those only
        // once this one has what it says.
        if !packed.is_empty() {
            if let Ok(refs) = fs::read(common.join("packed-refs")) {
                for (at, name) in refs.split(|byte| *byte == b'\n').filter_map(packed_branch) {
                    if let Some(branch) = packed.take(name) {
                        found.insert(branch, Commit(at.to_owned()));
                    }
                    // The branches come before the tags, which may be many.
                    if packed.is_empty() {
                        break;
                    }
                }
            }
            elsewhere.append(&mut packed);
        }
        if !elsewhere.is_empty() {
            let listed = Git::new(&self.root)
                .args(["for-each-ref", "--format=%(objectname) %(refname:lstrip=2)"])
                .args(elsewhere.iter().map(|name| format!("refs/heads/{name}")))
                .run()?;
            for (at, name) in listed.lines().filter_map(|line| line.split_once(' ')) {
                if let Some(branch) = elsewhere.get(name) {
                    found.insert(branch, Commit(at.to_owned()));
                }
            }
        }
        Ok(found)
    }

    /// Whether `ancestor` is reachable from `descendant` (a commit is its own
    /// ancestor). Recovery uses this to learn whether a candidate reached a
    /// target after an interrupted integration.
    pub fn is_ancestor(&self, ancestor: &Commit, descendant: &Commit) -> Result<bool, GitError> {
        let a = self.resolve(ancestor.as_str())?;
        let d = self.resolve(descendant.as_str())?;
        Git::new(&self.root)
            .args(["merge-base", "--is-ancestor", a.as_str(), d.as_str()])
            .test()
    }

    /// Creates branch `by/<name>` at `base` checked out in a new worktree at
    /// `dir`, and records `base` for later diffs and candidates.
    ///
    /// Fails with [`GitError::BranchExists`] rather than reusing a branch.
    /// A relative `dir` is taken relative to the current process directory.
    pub fn create_branch(
        &self,
        name: &BranchName,
        base: &Commit,
        dir: &Path,
    ) -> Result<Workspace, GitError> {
        let base = self.resolve(base.as_str())?;
        let dir = canonical_new_dir(dir)?;
        if Git::new(&self.root)
            .args(["show-ref", "--verify", "--quiet", &name.ref_name()])
            .test()?
        {
            return Err(GitError::BranchExists(name.clone()));
        }
        // The base is recorded before the branch exists so no crash can leave
        // a by/* branch without one; a stale record is overwritten on reuse.
        let key = base_key(name);
        Git::new(&self.root)
            .args(["config", &key, base.as_str()])
            .run()?;
        let added = Git::new(&self.root)
            .no_hooks()
            .args(["worktree", "add", "--quiet", "-b", &name.branch()])
            .arg(&dir)
            .arg(base.as_str())
            .run()
            .and_then(|_| crate::power::sync_new(&dir));
        if let Err(e) = added {
            // `git worktree add -b` that fails late leaves the branch.
            best_effort(
                "undo the branch's creation",
                self.undo_creation(name, &base, &dir),
            );
            return Err(e);
        }
        Ok(Workspace {
            name: name.clone(),
            path: dir,
            base,
            root: self.root.clone(),
            exclude: Vec::new(),
        })
    }

    /// Creates branch `by/<name>` at `base` in an existing detached worktree
    /// at `from` (a warm pool's ready slot), moved to `dir` first, and
    /// records `base` as [`Repository::create_branch`] does. `from` must be
    /// a worktree of this repository with no changes to tracked files; when
    /// its `HEAD` is not `base`, the checkout moves it there (a fast
    /// forward of what the slot holds), keeping untracked files that do not
    /// collide. An existing branch is refused before `from` is touched;
    /// a later failure removes the worktree wherever it is, and leaves
    /// neither the branch nor its base record behind.
    pub fn adopt_worktree(
        &self,
        name: &BranchName,
        base: &Commit,
        from: &Path,
        dir: &Path,
    ) -> Result<Workspace, GitError> {
        let base = self.resolve(base.as_str())?;
        let dir = canonical_new_dir(dir)?;
        if Git::new(&self.root)
            .args(["show-ref", "--verify", "--quiet", &name.ref_name()])
            .test()?
        {
            return Err(GitError::BranchExists(name.clone()));
        }
        let key = base_key(name);
        Git::new(&self.root)
            .args(["config", &key, base.as_str()])
            .run()?;
        let undo = |at: &Path| {
            let removed = Git::new(&self.root)
                .args(["worktree", "remove", "--force"])
                .arg(at)
                .run();
            // A worktree that was never made is nothing to report.
            if !matches!(&removed, Err(e) if e.to_string().contains("is not a working tree")) {
                best_effort("remove the new worktree", removed);
            }
            branchyard_support::cleanup_dir(at);
            best_effort(
                "git config --unset",
                Git::new(&self.root).args(["config", "--unset", &key]).run(),
            );
        };
        let moved = Git::new(&self.root)
            .no_hooks()
            .args(["worktree", "move"])
            .arg(from)
            .arg(&dir)
            .run();
        if let Err(e) = moved {
            undo(from);
            return Err(e);
        }
        let switched = Git::new(&dir)
            .no_hooks()
            .args(["switch", "--quiet", "--no-track", "-c", &name.branch()])
            .arg(base.as_str())
            .run()
            .and_then(|_| crate::power::sync_new(&dir));
        if let Err(e) = switched {
            undo(&dir);
            best_effort(
                "delete the new branch",
                Git::new(&self.root)
                    .args(["branch", "-D", &name.branch()])
                    .run(),
            );
            return Err(e);
        }
        Ok(Workspace {
            name: name.clone(),
            path: dir,
            base,
            root: self.root.clone(),
            exclude: Vec::new(),
        })
    }

    /// Pushes exactly `commit` to `remote` (a remote name or URL) as
    /// `refs/heads/<remote_branch>`, without a shell, without the
    /// repository's hooks and without a terminal prompt, so credentials come
    /// from the user's configured helpers or SSH agent. `force` replaces a
    /// remote branch that is not an ancestor of `commit`; without it such a
    /// push is refused by the remote.
    pub fn push(
        &self,
        remote: &str,
        commit: &Commit,
        remote_branch: &str,
        force: bool,
    ) -> Result<(), GitError> {
        let mode = match force {
            true => Replace::Any,
            false => Replace::Never,
        };
        self.push_replacing(remote, commit, remote_branch, mode)
    }

    /// [`Repository::push`] that replaces a remote branch that is not an
    /// ancestor of `commit` only where it still is `expected`: git's
    /// `--force-with-lease=refs/heads/<branch>:<expected>`, checked by the
    /// remote in the same exchange as the update, so a push that landed
    /// since `expected` was read is not overwritten.
    pub fn push_leased(
        &self,
        remote: &str,
        commit: &Commit,
        remote_branch: &str,
        expected: &Commit,
    ) -> Result<(), GitError> {
        let expected = self.resolve(expected.as_str())?;
        self.push_replacing(remote, commit, remote_branch, Replace::Lease(expected.0))
    }

    fn push_replacing(
        &self,
        remote: &str,
        commit: &Commit,
        remote_branch: &str,
        replace: Replace,
    ) -> Result<(), GitError> {
        if remote.is_empty() || remote.starts_with('-') {
            return Err(GitError::InvalidRef(remote.to_owned()));
        }
        let target = format!("refs/heads/{remote_branch}");
        if remote_branch.is_empty()
            || remote_branch.starts_with('-')
            || !Git::new(&self.root)
                .args(["check-ref-format", &target])
                .test()?
        {
            return Err(GitError::InvalidRef(remote_branch.to_owned()));
        }
        let commit = self.resolve(commit.as_str())?;
        let (lease, plus) = match &replace {
            Replace::Never => (None, ""),
            Replace::Any => (None, "+"),
            Replace::Lease(expected) => {
                (Some(format!("--force-with-lease={target}:{expected}")), "")
            }
        };
        let mut push = Git::new(&self.root)
            .no_hooks()
            .args(["push", "--quiet", "--porcelain"]);
        if let Some(lease) = lease {
            push = push.arg(lease);
        }
        push.args(["--", remote])
            .arg(format!("{plus}{commit}:{target}"))
            .run()?;
        Ok(())
    }

    /// The worktree that has `by/<name>` checked out, if any.
    pub fn workspace(&self, name: &BranchName) -> Result<Option<Workspace>, GitError> {
        for entry in git::worktrees(&self.root)? {
            if entry
                .branch
                .as_deref()
                .and_then(BranchName::from_branch)
                .as_ref()
                == Some(name)
            {
                return self.workspace_at(name.clone(), entry.path).map(Some);
            }
        }
        Ok(None)
    }

    /// The workspace of `name`, checked out at `path`.
    fn workspace_at(&self, name: BranchName, path: PathBuf) -> Result<Workspace, GitError> {
        let Some(base) = self.recorded_base(&name)? else {
            return Err(GitError::MissingBase(name));
        };
        Ok(self.workspace_on_record(name, path, base))
    }

    /// The workspace of `name` at `path`, made from `base`, as the caller has
    /// them on record. Git is not asked whether that is still so.
    pub fn workspace_on_record(&self, name: BranchName, path: PathBuf, base: Commit) -> Workspace {
        Workspace {
            name,
            path,
            base,
            root: self.root.clone(),
            exclude: Vec::new(),
        }
    }

    /// The base [`Repository::create_branch`] recorded for `name`.
    fn recorded_base(&self, name: &BranchName) -> Result<Option<Commit>, GitError> {
        let (out, args) = Git::new(&self.root)
            .args(["config", "--get", &base_key(name)])
            .output()?;
        // Exit 1 is git's "no such key"; anything else is not an answer.
        if !matches!(out.status.code(), Some(0 | 1)) {
            return Err(failed(args, &out));
        }
        let base = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        Ok(is_object_id(&base).then_some(Commit(base)))
    }

    /// Undoes a [`Repository::create_branch`] or
    /// [`Repository::adopt_worktree`] that was cut short: the worktree at
    /// `dir`, branch `by/<name>` and its recorded base go, as far as each was
    /// made, so the branch can be created again. Undoing one that never
    /// began, or twice, changes nothing.
    ///
    /// Only for a creation whose caller knows it did not finish: a checkout
    /// that was cut short is discarded with its files. What that creation did
    /// not make is left alone: anything at all unless `name`'s recorded base
    /// is `base` (creation writes it first), a branch that has moved off
    /// `base` and its worktree, a worktree of another branch, and a directory
    /// with files that is not a worktree of this repository.
    pub fn undo_creation(
        &self,
        name: &BranchName,
        base: &Commit,
        dir: &Path,
    ) -> Result<(), GitError> {
        let base = self.resolve(base.as_str())?;
        if self.recorded_base(name)?.as_ref() != Some(&base) {
            return Ok(());
        }
        let git_branch = name.branch();
        let (out, args) = Git::new(&self.root)
            .args(["rev-parse", "--verify", "--quiet", &name.ref_name()])
            .output()?;
        if !matches!(out.status.code(), Some(0 | 1)) {
            return Err(failed(args, &out));
        }
        let tip = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        if !tip.is_empty() && tip != base.as_str() {
            return Ok(());
        }
        let dir = canonical_new_dir(dir)?;
        let holds = |w: &crate::worktree_list::WorktreeEntry| {
            w.branch.as_deref() == Some(name.ref_name().as_str())
        };
        let worktrees = git::worktrees(&self.root)?;
        if worktrees.iter().any(|w| w.path != dir && holds(w)) {
            return Ok(());
        }
        match worktrees.iter().find(|w| w.path == dir) {
            Some(made) if made.branch.is_none() || holds(made) => {
                // The files first: git refuses to remove a worktree whose own
                // `.git` file is missing, which a removal cut short leaves.
                branchyard_support::cleanup_dir(&dir);
                // Forced twice: git keeps a worktree it is still making
                // locked.
                Git::new(&self.root)
                    .args(["worktree", "remove", "--force", "--force"])
                    .arg(&dir)
                    .run()?;
            }
            Some(_) => return Ok(()),
            // Made before git registers the worktree; one with files in it is
            // not ours.
            None => match std::fs::remove_dir(&dir) {
                Ok(()) => {}
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                    ) => {}
                Err(e) => return Err(e.into()),
            },
        }
        // Deleting the branch deletes its recorded base with it.
        match tip.is_empty() {
            true => Git::new(&self.root).args(["config", "--unset", &base_key(name)]),
            false => Git::new(&self.root).args(["branch", "--quiet", "-D", &git_branch]),
        }
        .run()
        .map(drop)
    }

    /// Every worktree with a `by/*` branch checked out. Worktrees whose
    /// directory has disappeared are included so they can be removed. Fails
    /// with [`GitError::MissingBase`] if a `by/*` worktree was not created by
    /// [`Repository::create_branch`].
    pub fn workspaces(&self) -> Result<Vec<Workspace>, GitError> {
        let mut found = Vec::new();
        for entry in git::worktrees(&self.root)? {
            let Some(name) = entry.branch.as_deref().and_then(BranchName::from_branch) else {
                continue;
            };
            found.push(self.workspace_at(name, entry.path)?);
        }
        Ok(found)
    }
}

/// `dir` made absolute with its parent canonicalized, so the returned path is
/// the one git records and later lists. `dir` itself must not exist yet.
fn canonical_new_dir(dir: &Path) -> Result<PathBuf, GitError> {
    let dir = std::path::absolute(dir)?;
    match (dir.parent(), dir.file_name()) {
        (Some(parent), Some(name)) => {
            fs::create_dir_all(parent)?;
            Ok(fs::canonicalize(parent)?.join(name))
        }
        _ => Ok(dir),
    }
}

/// The commit and the name of the local branch that a line of git's
/// `packed-refs` is about, if it is about one.
fn packed_branch(line: &[u8]) -> Option<(&str, &str)> {
    let (at, name) = std::str::from_utf8(line).ok()?.split_once(" refs/heads/")?;
    is_object_id(at).then_some((at, name))
}

fn base_key(name: &BranchName) -> String {
    format!("branch.{}.{BASE_KEY}", name.branch())
}

pub(crate) fn resolve_in(dir: &Path, rev: &str) -> Result<Commit, GitError> {
    if rev.is_empty() || rev.starts_with('-') {
        return Err(GitError::InvalidRevision(rev.to_owned()));
    }
    let (out, _) = Git::new(dir)
        .args(["rev-parse", "--verify", "--quiet", "--end-of-options"])
        .arg(format!("{rev}^{{commit}}"))
        .output()?;
    let id = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if out.status.success() && is_object_id(&id) {
        Ok(Commit(id))
    } else {
        Err(GitError::InvalidRevision(rev.to_owned()))
    }
}

pub(crate) fn current_branch_in(dir: &Path) -> Result<Option<String>, GitError> {
    let (out, args) = Git::new(dir)
        .args(["symbolic-ref", "--quiet", "HEAD"])
        .output()?;
    match out.status.code() {
        Some(0) => {
            let full = String::from_utf8_lossy(&out.stdout).trim().to_owned();
            Ok(Some(
                full.strip_prefix("refs/heads/")
                    .map(str::to_owned)
                    .unwrap_or(full),
            ))
        }
        Some(1) => Ok(None),
        _ => Err(git::failed(args, &out)),
    }
}

fn tree_of(dir: &Path, commit: &Commit) -> Result<String, GitError> {
    Ok(Git::new(dir)
        .args(["rev-parse", "--verify"])
        .arg(format!("{commit}^{{tree}}"))
        .run()?
        .trim()
        .to_owned())
}

pub(crate) fn numstat(dir: &Path, from: &str, to: &str) -> Result<DiffStat, GitError> {
    let out = Git::new(dir)
        .args([
            "diff",
            "--numstat",
            "-z",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            from,
            to,
            "--",
        ])
        .run()?;
    let mut stat = DiffStat::default();
    for record in out.split('\0').filter(|r| !r.is_empty()) {
        let mut fields = record.splitn(3, '\t');
        let (Some(added), Some(deleted), Some(_path)) =
            (fields.next(), fields.next(), fields.next())
        else {
            return Err(GitError::Parse(format!("numstat record {record:?}")));
        };
        stat.files_changed += 1;
        // Binary files report "-".
        stat.insertions += added.parse::<usize>().unwrap_or(0);
        stat.deletions += deleted.parse::<usize>().unwrap_or(0);
    }
    Ok(stat)
}

/// A worktree with branch `by/<name>` checked out, created from `base`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Workspace {
    pub name: BranchName,
    pub path: PathBuf,
    pub base: Commit,
    root: PathBuf,
    /// Paths, relative to the worktree, that [`Workspace::snapshot`] and
    /// [`Workspace::diff`] leave out even when git would add them; see
    /// [`Workspace::excluding`].
    exclude: Vec<String>,
}

/// What [`Workspace::rebase_onto`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rebased {
    /// The branch now sits on the new base; this is its head.
    Done(Commit),
    /// A commit did not apply; the rebase was aborted and the branch is
    /// unchanged. The paths that conflicted.
    Conflict(Vec<String>),
}

impl Workspace {
    /// Replay the commits of the workspace's branch after its base onto
    /// `onto` (the stacked-branch rebase, `rebase --onto <onto> <base>`),
    /// without hooks, and record `onto` as the new base. The worktree must
    /// be clean and on the branch. A conflict aborts the rebase, leaves the
    /// branch as it was and names the conflicting paths.
    pub fn rebase_onto(&self, onto: &Commit) -> Result<Rebased, GitError> {
        let onto = resolve_in(&self.path, onto.as_str())?;
        let identity = identity_args(&self.path)?;
        let (out, args) = Git::new(&self.path)
            .no_hooks()
            .args(identity)
            .args(["rebase", "--onto", onto.as_str(), self.base.as_str()])
            .output()?;
        if !out.status.success() {
            let files: Vec<String> = Git::new(&self.path)
                .args(["diff", "--name-only", "--diff-filter=U"])
                .run()
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect();
            let (aborted, abort_args) =
                Git::new(&self.path).args(["rebase", "--abort"]).output()?;
            if !aborted.status.success() {
                // The worktree may still be mid-rebase: say so, not
                // "conflict".
                return Err(git::failed(abort_args, &aborted));
            }
            if files.is_empty() {
                return Err(git::failed(args, &out));
            }
            return Ok(Rebased::Conflict(files));
        }
        let head = resolve_in(&self.path, "HEAD")?;
        Git::new(&self.root)
            .args(["config", &base_key(&self.name), onto.as_str()])
            .run()?;
        Ok(Rebased::Done(head))
    }

    /// This workspace with `paths` (relative to the worktree, taken
    /// literally, not as patterns) left out of every snapshot and diff,
    /// even when no ignore rule covers them: files placed in the worktree
    /// for the agent's use, such as a copied `.env`, never reach a
    /// candidate.
    pub fn excluding(mut self, paths: impl IntoIterator<Item = String>) -> Workspace {
        self.exclude.extend(paths);
        self
    }

    /// `git add --all` over the whole worktree minus [`Workspace::excluding`].
    /// A path an ignore rule already covers is not named: git refuses a
    /// pathspec, even an exclusion, that names an ignored file.
    fn add_all(&self) -> Result<Git, GitError> {
        let mut exclude = self.exclude.clone();
        if !exclude.is_empty() {
            // One path per line, as given: a path with a newline is
            // simply never recognised here, and stays named.
            let (out, _) = Git::new(&self.path)
                .args(["check-ignore", "--"])
                .args(&exclude)
                .output()?;
            let ignored: Vec<String> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::to_owned)
                .collect();
            exclude.retain(|p| !ignored.contains(p));
        }
        Ok(Git::new(&self.path)
            .args(["add", "--all", "--", "."])
            .args(exclude.iter().map(|p| format!(":(exclude,literal){p}"))))
    }

    /// Stages every change in the worktree, respecting `.gitignore`, and
    /// commits it on `by/<name>` if anything is staged.
    ///
    /// Returns the branch head as a candidate, or `None` when its tree equals
    /// the base tree. Commits the harness made itself are included. Fails if
    /// HEAD left `by/<name>` or no longer descends from `base`. Hooks are not
    /// run.
    pub fn snapshot(&self, message: &str) -> Result<Option<Candidate>, GitError> {
        let branch = current_branch_in(&self.path)?;
        if branch.as_deref() != Some(self.name.branch().as_str()) {
            return Err(GitError::NotOnBranch {
                expected: self.name.branch(),
                actual: branch,
            });
        }
        moving::finish(&self.path)?;
        self.add_all()?.run()?;
        let unchanged = Git::new(&self.path)
            .args(["diff", "--cached", "--quiet", "--no-ext-diff"])
            .test()?;
        if !unchanged {
            let identity = identity_args(&self.path)?;
            Git::new(&self.path)
                .no_hooks()
                .args(identity)
                .args(["commit", "--quiet", "--no-verify", "-m", message])
                .run()?;
        }
        let head = resolve_in(&self.path, "HEAD")?;
        if !Git::new(&self.path)
            .args([
                "merge-base",
                "--is-ancestor",
                self.base.as_str(),
                head.as_str(),
            ])
            .test()?
        {
            return Err(GitError::NotDescendant {
                base: self.base.0.clone(),
                head: head.0,
            });
        }
        if tree_of(&self.path, &head)? == tree_of(&self.path, &self.base)? {
            return Ok(None);
        }
        let stat = numstat(&self.path, self.base.as_str(), head.as_str())?;
        Ok(Some(Candidate {
            branch: self.name.clone(),
            base: self.base.clone(),
            head,
            stat,
        }))
    }

    /// The paths changed in the worktree that nobody committed on
    /// `by/<name>`, which [`Workspace::snapshot`] would commit now. What
    /// changed inside a git repository there is not among them
    /// ([`Workspace::inner_repositories`]). Fails if HEAD left `by/<name>`.
    /// Does not touch the worktree's index.
    pub fn uncommitted(&self) -> Result<Vec<String>, GitError> {
        moving::finish(&self.path)?;
        let exclude = self.exclude.iter();
        let status = Git::new(&self.path)
            .args(["--no-optional-locks", "status", "--porcelain=v1", "-z"])
            .args(["--branch", "--no-renames", "--untracked-files=all"])
            // Git would look inside a submodule by that one's configuration.
            .args(["--ignore-submodules=dirty"])
            .args(["--", "."])
            .args(exclude.map(|path| format!(":(exclude,literal){path}")))
            .run()?;
        let mut lines = status.split_terminator('\0');
        // `## BRANCH...UPSTREAM`, or `## HEAD (no branch)`. In a folder with no
        // checkout of its own, git speaks for the repository that it lies in.
        let head = lines.next().and_then(|line| line.strip_prefix("## "));
        let branch = head.and_then(|head| head.split("...").next());
        let branch = branch.filter(|name| !name.contains(' '));
        if branch != Some(self.name.branch().as_str()) {
            return Err(GitError::NotOnBranch {
                expected: self.name.branch(),
                actual: branch.map(str::to_owned),
            });
        }
        // Two letters and a space, then the path.
        let mut paths: Vec<String> = lines
            .filter_map(|line| line.get(3..).map(str::to_owned))
            .collect();
        paths.sort();
        Ok(paths)
    }

    /// Unified diff from `base` to the current working tree, including
    /// untracked files not ignored by `.gitignore`. Does not touch the
    /// worktree's index.
    pub fn diff(&self) -> Result<String, GitError> {
        let tree = self.working_tree()?;
        Git::new(&self.path)
            .args([
                "diff",
                "--no-color",
                "--no-ext-diff",
                self.base.as_str(),
                tree.as_str(),
                "--",
            ])
            .run()
    }

    /// Line counts for [`Workspace::diff`].
    pub fn diffstat(&self) -> Result<DiffStat, GitError> {
        let tree = self.working_tree()?;
        numstat(&self.path, self.base.as_str(), &tree)
    }

    /// Removes the worktree, discarding uncommitted changes, and optionally
    /// deletes `by/<name>` with its recorded base. Commits stay reachable
    /// only through other refs once the branch is deleted.
    pub fn remove(self, delete_branch: bool) -> Result<(), GitError> {
        if self.path.exists() {
            Git::new(&self.root)
                .args(["worktree", "remove", "--force"])
                .arg(&self.path)
                .run()?;
        } else {
            Git::new(&self.root).args(["worktree", "prune"]).run()?;
        }
        if delete_branch {
            Git::new(&self.root)
                .args(["branch", "--quiet", "-D", &self.name.branch()])
                .run()?;
        }
        Ok(())
    }

    /// The worktree's files as they are (tracked, untracked, not ignored,
    /// minus [`Workspace::excluding`]) as a commit whose parent is HEAD,
    /// written through a private copy of the index. No ref, index or file
    /// moves, and no hook runs: the commit is reachable from nothing, so
    /// the work can be checked without committing it.
    pub fn working_commit(&self, message: &str) -> Result<Commit, GitError> {
        let tree = self.working_tree()?;
        let head = resolve_in(&self.path, "HEAD")?;
        let identity = identity_args(&self.path)?;
        let commit = Git::new(&self.path)
            .no_hooks()
            .args(identity)
            .args([
                "commit-tree",
                tree.as_str(),
                "-p",
                head.as_str(),
                "-m",
                message,
            ])
            .run()?;
        Ok(Commit(commit.trim().to_owned()))
    }

    /// Writes the working tree (tracked, untracked, not ignored) as a tree
    /// object through a private copy of the index.
    fn working_tree(&self) -> Result<String, GitError> {
        moving::finish(&self.path)?;
        let index = Git::new(&self.path)
            .args(["rev-parse", "--path-format=absolute", "--git-path", "index"])
            .run()?;
        let index = PathBuf::from(index.trim_end_matches('\n'));
        let scratch = index.with_file_name(format!("branchyard-index-{}", unique_suffix()));
        let _cleanup = RemoveOnDrop(&scratch);
        match fs::copy(&index, &scratch) {
            // The copy keeps the index's modification time. Git compares
            // file times in whole seconds and trusts a stat-identical entry
            // only when the index is newer than the file ("racy git"); a
            // copy stamped now would make a same-size edit written in the
            // checkout's second look clean, and the diff would miss it.
            Ok(_) => fs::File::options()
                .write(true)
                .open(&scratch)?
                .set_modified(fs::metadata(&index)?.modified()?)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        self.add_all()?.env("GIT_INDEX_FILE", &scratch).run()?;
        Ok(Git::new(&self.path)
            .env("GIT_INDEX_FILE", &scratch)
            .arg("write-tree")
            .run()?
            .trim()
            .to_owned())
    }
}

/// What a push may replace on the remote.
enum Replace {
    /// Only a fast-forward.
    Never,
    /// Whatever is there.
    Any,
    /// What is there only if it is this commit.
    Lease(String),
}

struct RemoveOnDrop<'a>(&'a Path);

impl Drop for RemoveOnDrop<'_> {
    fn drop(&mut self) {
        branchyard_support::cleanup_file(self.0);
        let mut lock = self.0.as_os_str().to_owned();
        lock.push(".lock");
        branchyard_support::cleanup_file(PathBuf::from(lock));
    }
}

//! Git repositories inside a worktree: submodules, and those that somebody
//! made or cloned there. A commit of the worktree holds the id of one commit
//! of each and none of its files. What else such a repository has goes with
//! the worktree.
//!
//! Whoever works in the worktree also writes the configuration of these
//! repositories, and it can name programs that git runs to compare files or
//! to fetch a commit. A look runs none of them: what may not run in the
//! sandbox of an agent would run outside it.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::git::{failed, Git, GitError};
use crate::repo::Workspace;

/// A git repository inside a worktree, with something that exists only there.
/// See [`Workspace::inner_repositories`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InnerRepository {
    /// Its folder, from the top of the worktree.
    pub path: String,
    /// What exists only there.
    pub has: OnlyThere,
}

/// What exists only in a git repository inside a worktree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnlyThere {
    /// Changes in a submodule that nobody committed there.
    Changes,
    /// Commits in a submodule that nobody pushed to where `.gitmodules` says
    /// that others fetch them from.
    Commits,
    /// Whatever it has: it is no submodule, so nobody can fetch any of it.
    Everything,
}

impl Workspace {
    /// The git repositories inside the worktree with something that exists
    /// only there, one entry for each thing that one has: each submodule with
    /// changes that nobody committed or commits that nobody pushed, whether
    /// the worktree's commits name them or not, and each repository that is no
    /// submodule. Starts no program that their configuration names, and
    /// fetches nothing.
    pub fn inner_repositories(&self) -> Result<Vec<InnerRepository>, GitError> {
        let (mut found, mut seen) = (Vec::new(), BTreeSet::new());
        let mut unseen = vec![Checkout {
            dir: self.path.clone(),
            at: String::new(),
            base: Some(self.base.as_str().to_owned()),
        }];
        while let Some(checkout) = unseen.pop() {
            unseen.extend(look(&checkout, &mut seen, &mut found)?);
        }
        found.sort_by(|one, other| one.path.cmp(&other.path));
        Ok(found)
    }
}

/// The worktree, or a submodule inside it.
struct Checkout {
    dir: PathBuf,
    /// Its folder, from the top of the worktree, and then a `/`.
    at: String,
    /// The commits that this commit of it names are no work of the worktree,
    /// wherever they are from.
    base: Option<String>,
}

/// Add to `found` the repositories in `checkout`, other than those in the
/// folders `seen`, and return the submodules among them.
fn look(
    checkout: &Checkout,
    seen: &mut BTreeSet<PathBuf>,
    found: &mut Vec<InnerRepository>,
) -> Result<Vec<Checkout>, GitError> {
    let Checkout { dir, at, base } = checkout;
    let index = git(dir).args(["ls-files", "--stage", "-z"]).run_bytes()?;
    let mut links = Vec::new();
    for entry in index.split(|byte| *byte == 0) {
        if entry.starts_with(b"160000 ") {
            let entry = std::str::from_utf8(entry).map_err(|e| GitError::Parse(e.to_string()))?;
            links.extend(entry.split_once('\t').map(|(_, path)| path));
        }
    }
    // A submodule that nobody checked out is an empty folder.
    links.retain(|link| {
        let files = fs::read_dir(dir.join(link));
        is_folder_in(dir, link) && files.is_ok_and(|mut files| files.next().is_some())
    });
    let mut within = Vec::new();
    if links.is_empty() {
        return Ok(within);
    }
    let submodules = submodules(dir)?;
    for link in links {
        let (inside, path) = (dir.join(link), format!("{at}{link}"));
        // In a conflict the index names it once for each side.
        if !seen.insert(fs::canonicalize(&inside)?) {
            continue;
        }
        let mut add = |has| {
            let path = path.clone();
            found.push(InnerRepository { path, has });
        };
        // Without its `.git`, git takes it for one that nobody checked out,
        // and says nothing of the files there.
        if !submodules.contains(link) || !inside.join(".git").exists() {
            add(OnlyThere::Everything);
            continue;
        }
        let known = base.as_deref().and_then(|base| named_by(dir, base, link));
        if has_changes(&inside)? {
            add(OnlyThere::Changes);
        }
        if has_unpushed(&inside, known.as_deref())? {
            add(OnlyThere::Commits);
        }
        within.push(Checkout {
            dir: inside,
            at: format!("{path}/"),
            base: known,
        });
    }
    Ok(within)
}

/// Whether `link` is a folder in `dir`, and not one that a symbolic link leads
/// to: that one stays when the worktree goes. An agent can write an index by
/// hand, which then may name any folder.
fn is_folder_in(dir: &Path, link: &str) -> bool {
    let mut at = dir.to_path_buf();
    Path::new(link).components().all(|part| {
        at.push(part);
        let is_folder = fs::symlink_metadata(&at).is_ok_and(|found| found.is_dir());
        is_folder && matches!(part, Component::Normal(_))
    })
}

/// Git in `dir`, which fetches no commit or file that is missing there: the
/// repository's configuration says with which program. An older git does not
/// know the first of these, and refuses to connect for the second.
fn git(dir: &Path) -> Git {
    Git::new(dir)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "")
}

/// The paths of the submodules of `dir`.
fn submodules(dir: &Path) -> Result<BTreeSet<String>, GitError> {
    let args = ["config", "-z", "--file", ".gitmodules", "--get-regexp"];
    let wanted = git(dir).args(args).arg(r"^submodule\..*\.path$");
    // A key, a newline and its value.
    let paths = settings(wanted)?.into_iter();
    Ok(paths
        .filter_map(|entry| entry.split_once('\n').map(|(_, path)| path.to_owned()))
        .collect())
}

/// What `wanted`, a `git config` that ends each thing it prints with a NUL,
/// finds.
fn settings(wanted: Git) -> Result<Vec<String>, GitError> {
    let (out, args) = wanted.output()?;
    // Exit 1 is git's "none", and its answer when there is no such file.
    if !matches!(out.status.code(), Some(0 | 1)) {
        return Err(failed(args, &out));
    }
    let all = String::from_utf8_lossy(&out.stdout);
    Ok(all.split_terminator('\0').map(str::to_owned).collect())
}

/// The commit that the commit `base` of `dir` names for the repository at
/// `path`, if it names one.
fn named_by(dir: &Path, base: &str, path: &str) -> Option<String> {
    let id = git(dir)
        .args(["rev-parse", "--verify", "--quiet", "--end-of-options"])
        .arg(format!("{base}:{path}"))
        .run();
    id.ok().map(|id| id.trim().to_owned())
}

/// Whether the submodule at `dir` has changes that nobody committed there,
/// leaving out those inside submodules of its own.
fn has_changes(dir: &Path) -> Result<bool, GitError> {
    // A file's attributes name a filter, and the configuration its program.
    let args = ["config", "--show-scope", "--name-only", "-z"];
    let filters = git(dir)
        .args(args)
        .args(["--get-regexp", r"^filter\..*\.(clean|process|required)$"]);
    let filters = settings(filters)?;
    let mut status = git(dir).env("BRANCHYARD_NO_PROGRAM", "");
    for named in filters.chunks_exact(2) {
        // Those of the person who runs this are theirs to run.
        if matches!(named[0].as_str(), "local" | "worktree") {
            status = status.arg(format!("--config-env={}=BRANCHYARD_NO_PROGRAM", named[1]));
        }
    }
    let changes = status
        .args(["--no-optional-locks", "status", "--porcelain=v1", "-z"])
        .args(["--untracked-files=normal", "--ignore-submodules=dirty"])
        .run_bytes()?;
    Ok(!changes.is_empty())
}

/// Whether the submodule at `dir` has commits that its remote has on no branch
/// and under no tag, as far as anyone fetched them, other than what `known`
/// has: those checked out, on a local branch or in the stash.
fn has_unpushed(dir: &Path, known: Option<&str>) -> Result<bool, GitError> {
    let first = git(dir)
        .args(["rev-list", "--max-count=1", "--ignore-missing"])
        // `refs/stash`: a name without a pattern would be a folder of them.
        .args(["HEAD", "--branches", "--glob=refs/stas[h]"])
        .args(["--not", "--remotes", "--tags"])
        .args(known)
        .run()?;
    Ok(!first.is_empty())
}

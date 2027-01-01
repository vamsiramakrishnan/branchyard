//! What a worktree has that its branch lacks: changes that nobody committed,
//! and git repositories inside, which are submodules and those that somebody
//! made or cloned there. Of such a repository a commit of the worktree holds
//! the id of one commit, and none of the files. Whatever else it has goes with
//! the worktree.
//!
//! An agent can have written any of that by hand. So a [`Look`] asks git
//! through [`crate::stand_in`], where nothing of an agent's names a program,
//! fetches nothing for a repository inside, and ends in time whatever lies
//! there.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::fs::{self, Metadata};
use std::io::{self, ErrorKind};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use crate::git::{Git, GitError};
use crate::moving;
use crate::power::{common_dir, git_dir_on_disk, own_git_dir};
use crate::repo::Workspace;
use crate::stand_in::{settings, text_of, StandIn, StandIns};

/// A git repository inside a worktree, with something that exists only there.
/// See [`Look::inner_repositories`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InnerRepository {
    /// Its folder, from the top of the worktree. For
    /// [`OnlyThere::CommitsNotCheckedOut`], its git directory.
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
    /// The same of a submodule that is not checked out any more: git keeps its
    /// commits with the worktree.
    CommitsNotCheckedOut,
    /// Whatever it has: it is no submodule, so nobody can fetch any of it.
    Everything,
}

/// A look at what a worktree has that its branch lacks, from
/// [`Workspace::look`].
pub struct Look<'a> {
    workspace: &'a Workspace,
    /// The worktree's own git directory, if git has one for the folder.
    own: Option<PathBuf>,
    stand_ins: StandIns,
    /// What stands in for that directory, while the folder is there.
    top: Option<StandIn>,
}

impl Workspace {
    /// Look at what the worktree has that `by/<name>` lacks, for no longer
    /// than `limit`: after that, whatever the look is asked for fails. A move
    /// of the branch that was cut off is finished first. Fails for a folder
    /// that is not, or no longer, a worktree to git. In one that is gone,
    /// only what git kept of its submodules is left to find.
    pub fn look(&self, limit: Duration) -> Result<Look<'_>, GitError> {
        let until = Instant::now() + limit;
        let common = fs::canonicalize(common_dir(&own_git_dir(&self.root)?)?)?;
        let own = kept_for(&common, &self.path)?;
        let stand_ins = StandIns::new(&common, until)?;
        let top = match &own {
            _ if !self.path.try_exists()? => None,
            None => {
                return Err(GitError::NotOnBranch {
                    expected: self.name.branch(),
                    actual: None,
                })
            }
            Some(own) => {
                let top = stand_ins.of_worktree(&common, own, &self.path)?;
                // Of an index in two parts, one would go to the stand-in.
                let git = || top.git().args(["-c", "core.splitIndex=false"]);
                moving::finish_by(&self.path, own, &git)?;
                Some(top)
            }
        };
        Ok(Look {
            workspace: self,
            own,
            stand_ins,
            top,
        })
    }
}

impl Look<'_> {
    /// The git directory and the index to look at the worktree by, and when to
    /// be done with them. `None` when the folder is gone.
    pub fn by(&self) -> Option<(&Path, &Path, Instant)> {
        let top = self.top.as_ref()?;
        Some((top.git_dir(), top.index(), self.stand_ins.until()))
    }

    /// The paths changed in the worktree that nobody committed on
    /// `by/<name>`, which [`Workspace::snapshot`] would commit now. What
    /// changed inside a git repository there is not among them
    /// ([`Look::inner_repositories`]). Fails if HEAD left `by/<name>`, or that
    /// has no commit any more. Does not touch the worktree's index.
    pub fn uncommitted(&self) -> Result<Vec<String>, GitError> {
        let Some(top) = &self.top else {
            return Ok(Vec::new());
        };
        let exclude = self.workspace.exclude.iter();
        let status = top
            .git()
            .args(["--no-optional-locks", "status", "--porcelain=v2", "-z"])
            .args(["--branch", "--no-ahead-behind", "--no-renames"])
            .arg("--untracked-files=all")
            // Git would look inside a submodule by that one's configuration.
            .arg("--ignore-submodules=dirty")
            .args(["--", "."])
            .args(exclude.map(|path| format!(":(exclude,literal){path}")))
            .run_bytes()?;
        let said = |of: &str| {
            let mut lines = status.split(|byte| *byte == 0);
            let what = lines.find_map(|line| line.strip_prefix(of.as_bytes()));
            what.map(String::from_utf8_lossy).unwrap_or_default()
        };
        let (branch, commit) = (said("# branch.head "), said("# branch.oid "));
        let expected = self.workspace.name.branch();
        // One that git cannot read, or that somebody deleted. Every file would
        // be new to git then.
        if branch == "(unknown)" || branch == expected && commit == "(initial)" {
            return Err(GitError::InvalidRevision(expected));
        }
        if branch != expected {
            let actual = (branch != "(detached)").then(|| branch.into_owned());
            return Err(GitError::NotOnBranch { expected, actual });
        }
        let changed = changed(top, &status)?.into_iter();
        let mut paths: Vec<String> = changed
            .map(|path| path.to_string_lossy().into_owned())
            .collect();
        paths.sort();
        Ok(paths)
    }

    /// The git repositories inside the worktree with something that exists
    /// only there, one entry for each thing that one has: each submodule with
    /// changes that nobody committed or commits that nobody pushed, whether
    /// the worktree's commits name them or not, and each repository that is no
    /// submodule.
    pub fn inner_repositories(&self) -> Result<Vec<InnerRepository>, GitError> {
        let until = self.stand_ins.until();
        let (mut found, mut unseen) = (Found::default(), Vec::new());
        let kept = match &self.own {
            Some(own) => kept_within(own, until)?,
            None => Vec::new(),
        };
        if !kept.is_empty() {
            let git = || Git::new(&self.workspace.root).until(until);
            let branch = format!("refs/heads/{}", self.workspace.name.branch());
            found.needed.extend(submodule_commits(git(), &branch));
            let base = self.workspace.base.as_str();
            found.named.extend(submodule_commits(git(), base));
        }
        if let Some(top) = &self.top {
            unseen = self.within(top, Path::new(""), &mut found)?;
        }
        while let Some((by, at)) = unseen.pop() {
            unseen.extend(self.within(&by, &at, &mut found)?);
        }
        for own in kept {
            if found.git_dirs.contains(&own) {
                continue;
            }
            let by = self.stand_ins.of_repository(&own, None)?;
            if found.has_unpushed(&by, &own)? {
                found.add(&own, OnlyThere::CommitsNotCheckedOut);
            }
        }
        found.inside.sort_by(|one, other| one.path.cmp(&other.path));
        Ok(found.inside)
    }

    /// Add to `found` the repositories in the one that `by` stands in for,
    /// which is at `at` from the top of the worktree. Returns the submodules
    /// among them, and where each is.
    fn within(
        &self,
        by: &StandIn,
        at: &Path,
        found: &mut Found,
    ) -> Result<Vec<(StandIn, PathBuf)>, GitError> {
        let index = by.git().args(["ls-files", "--stage", "-z"]).run_bytes()?;
        let entries = index.split(|byte| *byte == 0);
        let links = entries.filter(|entry| entry.starts_with(b"160000 "));
        // A submodule that nobody checked out is an empty folder.
        let links: Vec<&Path> = links
            .filter_map(path_after_tab)
            .filter(|link| {
                let files = fs::read_dir(by.folder().join(link));
                is_folder_in(by.folder(), link)
                    && files.is_ok_and(|mut files| files.next().is_some())
            })
            .collect();
        let mut within = Vec::new();
        if links.is_empty() {
            return Ok(within);
        }
        let submodules = submodules(by, &index)?;
        for link in links {
            let (inside, at) = (by.folder().join(link), at.join(link));
            // In a conflict the index names it once for each side.
            if !found.folders.insert(fs::canonicalize(&inside)?) {
                continue;
            }
            let own = git_dir_on_disk(&inside).ok().flatten();
            let own = own.and_then(|own| fs::canonicalize(own).ok());
            found.git_dirs.extend(own.clone());
            // Without one, git takes it for a submodule that nobody checked
            // out, and says nothing of the files there.
            let Some(own) = own.filter(|_| submodules.contains(link)) else {
                found.add(&at, OnlyThere::Everything);
                continue;
            };
            let by = self.stand_ins.of_repository(&own, Some(&inside))?;
            if has_changes(&by)? {
                found.add(&at, OnlyThere::Changes);
            }
            if found.has_unpushed(&by, &own)? {
                found.add(&at, OnlyThere::Commits);
            }
            within.push((by, at));
        }
        Ok(within)
    }
}

/// What a look at the repositories inside a worktree has found.
#[derive(Default)]
struct Found {
    inside: Vec<InnerRepository>,
    /// The folders of those that it saw, and their git directories.
    folders: BTreeSet<PathBuf>,
    git_dirs: BTreeSet<PathBuf>,
    /// The commits of submodules that the branch's own commits name. Whoever
    /// has the branch needs them, and maybe nothing else there leads to one.
    needed: BTreeSet<String>,
    /// Those that a commit of others' names. Like one under a tag, such a
    /// commit can be on no branch of theirs.
    named: BTreeSet<String>,
}

impl Found {
    fn add(&mut self, path: &Path, has: OnlyThere) {
        let path = path.to_string_lossy().into_owned();
        self.inside.push(InnerRepository { path, has });
    }

    /// Whether the submodule with the git directory `own`, which `by` stands in
    /// for, has commits that its remote has on no branch, as far as anyone
    /// fetched them. One that others name, by a tag or in a commit, can be
    /// theirs: it counts if it was made here.
    fn has_unpushed(&mut self, by: &StandIn, own: &Path) -> Result<bool, GitError> {
        let ids = self.needed.union(&self.named);
        let ids: Vec<&str> = ids.map(String::as_str).collect();
        let only_here = ["rev-list", "--no-walk", "--ignore-missing", "--stdin"];
        let here = match ids.is_empty() {
            true => String::new(),
            false => by.git().args(only_here).stdin(ids.join("\n")).run()?,
        };
        let those_in = |ids: &BTreeSet<String>| -> Vec<&str> {
            here.lines().filter(|id| ids.contains(*id)).collect()
        };
        let (needed, named) = (those_in(&self.needed), those_in(&self.named));
        let nowhere = by
            .git()
            .args(["rev-list", "--max-count=1", "--exclude=refs/tags/*"])
            .args(["--exclude=refs/remotes/*", "--all"])
            .args(needed)
            .args(["--not", "--remotes", "--tags"])
            .args(&named)
            .run()?;
        let only_named = by.git().args(["rev-list", "--tags"]).args(&named);
        let only_named = only_named.args(["--not", "--remotes"]).run()?;
        let has_submodules = own.join("modules").exists();
        if only_named.is_empty() && !has_submodules {
            return Ok(!nowhere.is_empty());
        }
        let log = by
            .git()
            .args(["log", "--walk-reflogs", "--no-show-signature"])
            .args(["--format=%H %gs", "HEAD"])
            .run_bytes()
            .unwrap_or_default();
        let log = String::from_utf8_lossy(&log);
        let made: BTreeSet<&str> = log.lines().filter_map(made_by).collect();
        // Without that log nobody can tell.
        let made_here = |id: &str| log.is_empty() || made.contains(id);
        if has_submodules {
            let head = by.git().args(["rev-parse", "--verify", "HEAD"]).run();
            let head = head.unwrap_or_default();
            let commits: BTreeSet<&str> = here.lines().chain(head.lines()).collect();
            for commit in commits {
                let names = submodule_commits(by.git(), commit);
                match made_here(commit) {
                    true => self.needed.extend(names),
                    false => self.named.extend(names),
                }
            }
        }
        Ok(!nowhere.is_empty() || only_named.lines().any(made_here))
    }
}

/// The commits of submodules that `commit` names, asked of `git`. Those of a
/// commit that is not there are not known.
fn submodule_commits(git: Git, commit: &str) -> Vec<String> {
    let git = git.env("GIT_NO_LAZY_FETCH", "1");
    let tree = git.args(["ls-tree", "-r", "-z", commit]).run_bytes();
    let tree = tree.unwrap_or_default();
    let entries = tree.split(|byte| *byte == 0);
    let ids = entries.filter_map(|entry| {
        let id = entry.strip_prefix(b"160000 commit ")?;
        let id = id.split(|byte| *byte == b'\t').next()?;
        Some(String::from_utf8_lossy(id).into_owned())
    });
    ids.collect()
}

/// The path that `entry`, from a list of git's, ends with.
fn path_after_tab(entry: &[u8]) -> Option<&Path> {
    let tab = entry.iter().position(|byte| *byte == b'\t')?;
    Some(Path::new(OsStr::from_bytes(&entry[tab + 1..])))
}

/// The git directory that the repository at `common` keeps for the worktree at
/// `folder`. The folder's own `.git` may name any other by now.
fn kept_for(common: &Path, folder: &Path) -> Result<Option<PathBuf>, GitError> {
    let named = git_dir_on_disk(folder).ok().flatten();
    let named = named.and_then(|own| fs::canonicalize(own).ok());
    let (all, folder) = (common.join("worktrees"), where_is(folder));
    // The worktree that the repository was made with has no other.
    if folder.join(".git") == common {
        return Ok(Some(common.to_owned()));
    }
    let is_its = |own: &PathBuf| {
        // The path of the folder's `.git`, which can be one from here.
        let dot = text_of(&own.join("gitdir"));
        let dot = dot.map(|dot| own.join(dot.trim_end_matches('\n')));
        dot.is_ok_and(|dot| dot.parent().is_some_and(|at| where_is(at) == folder))
    };
    // That of another worktree can say that it is for this folder, too.
    let named = named.filter(|own| own.parent() == Some(&all) && is_its(own));
    if named.is_some() {
        return Ok(named);
    }
    let kept = match fs::read_dir(all) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        kept => kept?,
    };
    Ok(kept.flatten().map(|own| own.path()).find(is_its))
}

/// Where `path` leads, as far as there is something.
fn where_is(path: &Path) -> PathBuf {
    match (fs::canonicalize(path), path.parent(), path.file_name()) {
        (Ok(at), ..) => at,
        (Err(_), Some(parent), Some(name)) => where_is(parent).join(name),
        (Err(_), ..) => path.to_owned(),
    }
}

/// The git directories that the one at `own` holds for the submodules of its
/// worktree, until `until`. They stay there when a submodule's folder goes.
fn kept_within(own: &Path, until: Instant) -> Result<Vec<PathBuf>, GitError> {
    let (mut kept, mut unseen) = (Vec::new(), vec![own.join("modules")]);
    while let Some(folder) = unseen.pop() {
        if Instant::now() >= until {
            let why = format!("{} holds too much to look at", own.display());
            return Err(io::Error::new(ErrorKind::TimedOut, why).into());
        }
        let entries = match fs::read_dir(&folder) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            entries => entries?,
        };
        for entry in entries {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            // A submodule's name can have a `/`, and it can have some itself.
            let at = entry.path();
            if at.join("HEAD").exists() && at.join("objects").exists() {
                unseen.push(at.join("modules"));
                kept.push(at);
            } else {
                unseen.push(at);
            }
        }
    }
    Ok(kept)
}

/// Whether `link` is a folder in `dir`, and not one that a symbolic link leads
/// to: that one stays when the worktree goes. An agent can write an index by
/// hand, which then may name any folder.
fn is_folder_in(dir: &Path, link: &Path) -> bool {
    let mut at = dir.to_path_buf();
    link.components().all(|part| {
        at.push(part);
        let is_folder = fs::symlink_metadata(&at).is_ok_and(|found| found.is_dir());
        is_folder && matches!(part, Component::Normal(_))
    })
}

/// The paths of the submodules of the repository that `by` stands in for, and
/// that has `index`. A sparse checkout can leave out the file that says so.
fn submodules(by: &StandIn, index: &[u8]) -> Result<BTreeSet<PathBuf>, GitError> {
    const FILE: &str = ".gitmodules";
    let mut entries = index.split(|byte| *byte == 0).filter_map(path_after_tab);
    let is_left_out = !by.folder().join(FILE).exists() && entries.any(|path| path == FILE);
    let from = match is_left_out {
        true => ["--blob", ":.gitmodules"],
        false => ["--file", FILE],
    };
    let asked = by.git().args(["config", "-z"]).args(from);
    let asked = asked.args(["--get-regexp", r"^submodule\..*\.path$"]);
    // A key, a newline and its value.
    let paths = settings(asked)?.into_iter().filter_map(|entry| {
        let value = entry.iter().position(|byte| *byte == b'\n')? + 1;
        Some(PathBuf::from(OsStr::from_bytes(&entry[value..])))
    });
    Ok(paths.collect())
}

/// Whether the submodule that `by` stands in for has changes that nobody
/// committed there, leaving out those inside submodules of its own.
fn has_changes(by: &StandIn) -> Result<bool, GitError> {
    let status = by
        .git()
        .args(["--no-optional-locks", "status", "--porcelain=v2", "-z"])
        .args(["--no-renames", "--untracked-files=normal"])
        .arg("--ignore-submodules=dirty")
        .run_bytes()?;
    Ok(!changed(by, &status)?.is_empty())
}

/// What is changed in the folder that `by` stands in for, going by `status`,
/// which is what `git status --porcelain=v2 -z` says of it.
fn changed<'a>(by: &StandIn, status: &'a [u8]) -> Result<Vec<&'a Path>, GitError> {
    let (mut changed, mut compared) = (Vec::new(), BTreeSet::new());
    for line in status.split(|byte| *byte == 0) {
        // How many words come before the path.
        let words = match line.first() {
            None | Some(b'#') => continue,
            Some(b'?') => 1,
            Some(b'1') => 8,
            Some(b'u') => 10,
            Some(_) => {
                let line = String::from_utf8_lossy(line).into_owned();
                return Err(GitError::Parse(line));
            }
        };
        let path = line.splitn(words + 1, |byte| *byte == b' ').last();
        let path = Path::new(OsStr::from_bytes(path.unwrap_or_default()));
        // A file with other content than git keeps, and not a submodule.
        match by.leaves_out_filters() && line.starts_with(b"1 .M N... 100") {
            true => drop(compared.insert(path)),
            false => changed.push(path),
        }
    }
    if compared.is_empty() {
        return Ok(changed);
    }
    // Git looked into these files, and a filter that does not run here makes
    // one differ that nobody changed. So go by when each was last written.
    let index = by.git().args(["ls-files", "--debug", "-z"]).run_bytes()?;
    let mut parts = index.split(|byte| *byte == 0);
    let mut path = parts.next().unwrap_or_default();
    for part in parts {
        // Five lines of the file at `path`, then the next path.
        let mut ends = (0..part.len()).filter(|at| part[*at] == b'\n');
        let (lines, next) = part.split_at(ends.nth(4).map_or(part.len(), |end| end + 1));
        let file = Path::new(OsStr::from_bytes(path));
        if compared.contains(file) && is_as_found(&by.folder().join(file), lines) {
            compared.remove(file);
        }
        path = next;
    }
    changed.extend(compared);
    Ok(changed)
}

/// Whether nobody wrote the file at `path` since git last found it as it keeps
/// it: `lines` are what `git ls-files --debug` prints of it. In another form
/// they say that somebody did.
fn is_as_found(path: &Path, lines: &[u8]) -> bool {
    // Git keeps 32 bits of each.
    let low = |number: i128| number & i128::from(u32::MAX);
    let facts = |file: Metadata| {
        let (changed, written) = (low(file.ctime().into()), low(file.mtime().into()));
        [
            format!("ctime: {changed}:{}\n", file.ctime_nsec()),
            format!("mtime: {written}:{}\n", file.mtime_nsec()),
            format!("ino: {}\n", low(file.ino().into())),
            format!("size: {}\t", low(file.size().into())),
        ]
    };
    let lines = String::from_utf8_lossy(lines);
    fs::symlink_metadata(path)
        .is_ok_and(|file| facts(file).iter().all(|fact| lines.contains(fact.as_str())))
}

/// The commit that `entry`, from the log of a `HEAD`, says was made there, and
/// not only checked out.
fn made_by(entry: &str) -> Option<&str> {
    let (id, how) = entry.split_once(' ')?;
    let (did, what) = how.split_once(": ").unwrap_or((how, ""));
    let went_there = ["checkout", "clone", "reset"].contains(&did)
        || did.ends_with("(start)")
        || did.ends_with("(finish)")
        || what.eq_ignore_ascii_case("fast-forward");
    (!went_there).then_some(id)
}

//! Moving a branch that a worktree has checked out.
//!
//! [`Repository::integrate`] moves the branch in one step, then the files
//! and the index of each worktree it is checked out in. A process killed in
//! between, or a machine that loses power, leaves the worktree with the
//! files from before, and the next commit made there would take the merge
//! out again. So a note in the worktree's own git directory says from where
//! to where it goes, from before the branch moves until its files have
//! followed. Whatever reads those files next finishes the move first
//! ([`finish`]), and waits for one that is under way.

use std::collections::BTreeSet;
use std::fs::{self, File, TryLockError};
use std::io::{ErrorKind, Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use branchyard_support::{best_effort, fs::sync_dir};

use crate::git::{self, is_object_id, Git, GitError};
use crate::power::own_git_dir;
use crate::repo::{resolve_in, Commit, Repository};

/// The note, in the worktree's git directory; empty while nothing moves.
const NOTE: &str = "branchyard-moving";

/// How long a git command at work in a worktree is given to end.
const AT_WORK: Duration = Duration::from_secs(2);

/// How long another process is given to finish a move of its own.
const UNDER_WAY: Duration = Duration::from_secs(60);

/// One worktree's move, its note locked until this is dropped. Dropped
/// before [`Move::follow`] or [`Move::cancel`], it is finished by the next
/// [`finish`].
pub(crate) struct Move {
    worktree: PathBuf,
    note: File,
    from: Commit,
    to: Commit,
}

impl Move {
    /// Note on the disk that `worktree`, whose files are those of `from`,
    /// goes to `to`. Its branch may move after this.
    pub(crate) fn begin(worktree: &Path, from: &Commit, to: &Commit) -> Result<Move, GitError> {
        let own = own_git_dir(worktree)?;
        let mut note = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(own.join(NOTE))?;
        lock(&note, UNDER_WAY)?;
        settle(&mut note, worktree)?;
        note.rewind()?;
        note.write_all(format!("{from}\n{to}\n").as_bytes())?;
        note.sync_all()?;
        sync_dir(&own)?;
        Ok(Move {
            worktree: worktree.to_owned(),
            note,
            from: from.clone(),
            to: to.clone(),
        })
    }

    /// The branch moved: move the files and the index after it, unless that
    /// would overwrite a local change. The note stays when it fails.
    pub(crate) fn follow(self) -> Result<(), GitError> {
        refresh(&self.worktree);
        Git::new(&self.worktree)
            .no_hooks()
            .args(["read-tree", "-m", "-u"])
            .args([self.from.as_str(), self.to.as_str()])
            .run()?;
        Ok(self.note.set_len(0)?)
    }

    /// The branch did not move.
    pub(crate) fn cancel(self) {
        best_effort("clear the note of a move", self.note.set_len(0));
    }
}

/// Finish the move of `worktree` that was cut off, if one was, and wait for
/// one that is under way.
pub(crate) fn finish(worktree: &Path) -> Result<(), GitError> {
    let path = own_git_dir(worktree)?.join(NOTE);
    let mut note = match File::options().read(true).write(true).open(path) {
        Ok(note) => note,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    if note.metadata()?.len() == 0 {
        return Ok(());
    }
    lock(&note, UNDER_WAY)?;
    settle(&mut note, worktree)
}

/// Take the lock of `note`, which a process holds while it moves the files,
/// and which is free again as soon as that process is gone.
fn lock(note: &File, wait: Duration) -> Result<(), GitError> {
    let until = Instant::now() + wait;
    loop {
        match note.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::Error(error)) => return Err(error.into()),
            Err(TryLockError::WouldBlock) if Instant::now() >= until => {
                let why = "another process is still moving the files of this worktree to a merge";
                return Err(std::io::Error::new(ErrorKind::TimedOut, why).into());
            }
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// Do what the locked `note` says is left to do, and empty it.
fn settle(note: &mut File, worktree: &Path) -> Result<(), GitError> {
    let mut text = String::new();
    note.read_to_string(&mut text)?;
    let mut commits = text.lines().map(|line| Commit(line.to_owned()));
    // The note was whole on the disk before the branch moved, so a torn one
    // says that it did not; nor did a branch that is somewhere else.
    if let (Some(from), Some(to)) = (commits.next(), commits.next()) {
        if is_object_id(from.as_str()) && resolve_in(worktree, "HEAD")? == to {
            catch_up(worktree, &from, &to)?;
        }
    }
    Ok(note.set_len(0)?)
}

/// Give `worktree` the files and the index of `to`, its branch, where it
/// has those of `from`: all of them, or some, if the checkout itself was cut
/// off. A file with other content was changed since, and stays as it is.
fn catch_up(worktree: &Path, from: &Commit, to: &Commit) -> Result<(), GitError> {
    let (from, to) = (from.as_str(), to.as_str());
    let git = |args: &[&str]| Git::new(worktree).no_hooks().args(args);
    let paths = |args: &[&str]| -> Result<BTreeSet<String>, GitError> {
        let listed = git(args).run()?;
        let paths = listed.split('\0').filter(|path| !path.is_empty());
        Ok(paths.map(str::to_owned).collect())
    };
    let moved = |filter: &[&str]| {
        let diff = ["diff", "--name-only", "-z", "--no-renames"];
        paths(&[&diff, filter, &[from, to]].concat())
    };
    at_work(worktree);
    // The index moves last: once it has, the files have.
    if git(&["diff-index", "--cached", "--quiet", to]).test()? {
        return Ok(());
    }
    refresh(worktree);
    let mut changed = paths(&["diff-files", "--name-only", "-z"])?;
    let there = |path: &String| fs::symlink_metadata(worktree.join(path)).is_ok();
    changed.extend(moved(&["--diff-filter=A"])?.into_iter().filter(there));
    let mut behind = Vec::new();
    for path in moved(&[])? {
        if !changed.contains(&path) || half_written(worktree, to, &path)? {
            behind.push(path);
        }
    }
    if !behind.is_empty() {
        git(&["--literal-pathspecs", "restore", "--worktree"])
            .args(["--source", to])
            .args(["--pathspec-from-file=-", "--pathspec-file-nul"])
            .stdin(behind.join("\0"))
            .run()?;
    }
    git(&["read-tree", "-m", "-i", from, to]).run()?;
    refresh(worktree);
    Ok(())
}

/// Whether the file at `path` is missing, or is the beginning of what `to`
/// has there: git was killed while it wrote it.
fn half_written(worktree: &Path, to: &str, path: &str) -> Result<bool, GitError> {
    let at = worktree.join(path);
    match fs::symlink_metadata(&at) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
        Ok(file) if file.is_file() => {}
        _ => return Ok(false),
    }
    let (whole, _) = Git::new(worktree)
        .args(["cat-file", "--filters", &format!("{to}:{path}")])
        .output()?;
    Ok(whole.status.success() && whole.stdout.starts_with(&fs::read(at)?))
}

fn refresh(worktree: &Path) {
    best_effort(
        "refresh the git index of a checkout",
        Git::new(worktree)
            .args(["update-index", "-q", "--refresh"])
            .output(),
    );
}

/// Give a git command that has `worktree`'s index locked time to end. The
/// lock that is still there after that, if any.
fn at_work(worktree: &Path) -> Option<PathBuf> {
    let lock = own_git_dir(worktree).ok()?.join("index.lock");
    let until = Instant::now() + AT_WORK;
    while lock.exists() {
        if Instant::now() >= until {
            return Some(lock);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

impl Repository {
    /// Finish every move that was cut off, in any worktree of the
    /// repository: [`Repository::integrate`] moves a branch first and the
    /// files of its checkouts after it.
    pub fn finish_moves(&self) -> Result<(), GitError> {
        for worktree in git::worktrees(&self.root)? {
            if !worktree.bare && !worktree.prunable {
                best_effort("finish a move that was cut off", finish(&worktree.path));
            }
        }
        Ok(())
    }
}

/// Remove the lock that a killed git command left on the index of
/// `worktree`, which would stop every other one there. True when there was
/// one. For a caller that knows that no git command is at work there: one
/// that ends in the next moments is waited for.
pub fn unlock(worktree: &Path) -> bool {
    match at_work(worktree) {
        Some(lock) => {
            branchyard_support::cleanup_file(&lock);
            true
        }
        None => false,
    }
}

#[allow(clippy::unwrap_used)] // tests: a panic is the failure report
#[cfg(test)]
mod tests {
    use super::*;
    use crate::Workspace;
    use branchyard_testkit::Scratch;

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = Git::new(dir).args(args).run().unwrap();
        out.trim_end_matches('\n').to_owned()
    }

    fn write(dir: &Path, path: &str, text: &str) {
        let at = dir.join(path);
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        fs::write(at, text).unwrap();
    }

    const EDITED: &str = "edited by the child\n";
    const ADDED: &str = "added by the child\n";

    /// `by/lead`, moved to a merge that edits, adds and removes files, by a
    /// process that was killed before any of its files followed.
    struct CutOff {
        repo: Repository,
        lead: Workspace,
        from: Commit,
        to: Commit,
        _scratch: Scratch,
    }

    impl CutOff {
        fn new() -> CutOff {
            let cut = CutOff::at_the_start();
            let moving = Move::begin(&cut.lead.path, &cut.from, &cut.to).unwrap();
            cut.move_branch();
            drop(moving);
            cut
        }

        fn at_the_start() -> CutOff {
            let scratch = Scratch::new("moving");
            let root = scratch.join("repo");
            fs::create_dir(&root).unwrap();
            git(&root, &["init", "-q", "-b", "main"]);
            git(&root, &["config", "user.name", "t"]);
            git(&root, &["config", "user.email", "t@example.test"]);
            for path in ["edit.txt", "other.txt", "stays.txt", "gone/only.txt"] {
                write(&root, path, "as before\n");
            }
            git(&root, &["add", "."]);
            git(&root, &["commit", "-q", "-m", "first"]);
            let mut repo = Repository::open(&root).unwrap();
            repo.set_scratch_dir(scratch.join("scratch"));
            let from = repo.resolve("main").unwrap();
            let branch = |name: &str| {
                let dir = scratch.join(name);
                repo.create_branch(&name.parse().unwrap(), &from, &dir)
                    .unwrap()
            };
            let (lead, child) = (branch("lead"), branch("child"));
            for path in ["edit.txt", "other.txt"] {
                write(&child.path, path, EDITED);
            }
            write(&child.path, "new/added.txt", ADDED);
            write(&child.path, "new/second.txt", ADDED);
            fs::remove_file(child.path.join("gone/only.txt")).unwrap();
            let done = child.snapshot("its work").unwrap().unwrap();
            let merged = repo.merged_worktree(&done.branch, &done.head, "by/lead", &from);
            let to = merged.unwrap().commit().clone();
            CutOff {
                repo,
                lead,
                from,
                to,
                _scratch: scratch,
            }
        }

        fn move_branch(&self) {
            let to = self.to.as_str();
            git(self.repo.root(), &["update-ref", "refs/heads/by/lead", to]);
        }

        /// What git says is not as the branch has it.
        fn status(&self) -> String {
            git(&self.lead.path, &["status", "--porcelain"])
        }
    }

    #[test]
    fn a_move_that_was_cut_off_is_finished_before_the_next_commit() {
        let cut = CutOff::new();
        assert!(cut.status().contains("D  new/added.txt"));
        let candidate = cut.lead.snapshot("the next turn").unwrap().unwrap();
        assert_eq!(candidate.head, cut.to, "the merge was taken out again");
        assert_eq!(cut.status(), "");
        assert!(!cut.lead.path.join("gone").exists());
    }

    #[test]
    fn every_worktree_with_a_move_to_finish_is_found() {
        let cut = CutOff::new();
        cut.repo.finish_moves().unwrap();
        assert_eq!(cut.status(), "");
        // Nothing is left to do: an edit of now is not taken for the past.
        write(&cut.lead.path, "edit.txt", "as before\n");
        cut.repo.finish_moves().unwrap();
        assert_eq!(cut.status(), " M edit.txt");
    }

    /// Killed while git checked the files out: some are there, one is half
    /// written, one was unlinked to be written again.
    #[test]
    fn a_checkout_that_was_cut_off_halfway_is_finished() {
        let cut = CutOff::new();
        let lead = &cut.lead.path;
        write(lead, "edit.txt", EDITED);
        fs::remove_file(lead.join("other.txt")).unwrap();
        write(lead, "new/added.txt", ADDED);
        write(lead, "new/second.txt", &ADDED[..7]);
        fs::remove_dir_all(lead.join("gone")).unwrap();
        finish(lead).unwrap();
        assert_eq!(cut.status(), "");
        let second = fs::read_to_string(lead.join("new/second.txt")).unwrap();
        assert_eq!(second, ADDED);
    }

    #[test]
    fn what_was_changed_since_the_move_was_cut_off_stays() {
        let cut = CutOff::new();
        write(&cut.lead.path, "edit.txt", "changed since\n");
        write(&cut.lead.path, "stays.txt", "changed since\n");
        write(&cut.lead.path, "new/added.txt", "changed since\n");
        finish(&cut.lead.path).unwrap();
        assert_eq!(cut.status(), " M edit.txt\n M new/added.txt\n M stays.txt");
        for path in ["edit.txt", "new/added.txt", "stays.txt"] {
            let text = fs::read_to_string(cut.lead.path.join(path)).unwrap();
            assert_eq!(text, "changed since\n");
        }
    }

    #[test]
    fn a_branch_that_did_not_move_keeps_its_files() {
        let cut = CutOff::at_the_start();
        let note = own_git_dir(&cut.lead.path).unwrap().join(NOTE);
        drop(Move::begin(&cut.lead.path, &cut.from, &cut.to).unwrap());
        assert_ne!(fs::metadata(&note).unwrap().len(), 0);
        finish(&cut.lead.path).unwrap();
        assert_eq!(
            (cut.status().as_str(), fs::metadata(&note).unwrap().len()),
            ("", 0)
        );
        // A power cut tore the note itself.
        fs::write(&note, &cut.from.as_str()[..9]).unwrap();
        finish(&cut.lead.path).unwrap();
        assert_eq!(
            (cut.status().as_str(), fs::metadata(&note).unwrap().len()),
            ("", 0)
        );
    }

    /// The branch is ahead of its files for an instant: a commit made then
    /// would take the merge out again.
    #[test]
    fn a_snapshot_waits_for_a_move_that_is_under_way() {
        let cut = CutOff::at_the_start();
        let moving = Move::begin(&cut.lead.path, &cut.from, &cut.to).unwrap();
        cut.move_branch();
        let (start, started) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let other = scope.spawn(|| {
                start.send(()).unwrap();
                cut.lead.snapshot("the turn's end").unwrap().unwrap()
            });
            started.recv().unwrap();
            moving.follow().unwrap();
            assert_eq!(other.join().unwrap().head, cut.to);
        });
        assert_eq!(cut.status(), "");
    }

    /// Its process may be suspended: the next one says so and goes on.
    #[test]
    fn a_move_that_never_ends_is_not_waited_for_forever() {
        let cut = CutOff::at_the_start();
        let moving = Move::begin(&cut.lead.path, &cut.from, &cut.to).unwrap();
        let note = File::open(own_git_dir(&cut.lead.path).unwrap().join(NOTE)).unwrap();
        let refused = lock(&note, Duration::ZERO).unwrap_err().to_string();
        assert!(
            refused.contains("another process is still moving"),
            "{refused}"
        );
        drop(moving);
        lock(&note, Duration::ZERO).unwrap();
    }

    #[test]
    fn the_lock_a_killed_git_left_is_removed() {
        let cut = CutOff::new();
        assert!(!unlock(&cut.lead.path), "there was none");
        let lock = own_git_dir(&cut.lead.path).unwrap().join("index.lock");
        fs::write(&lock, "").unwrap();
        assert!(cut.lead.snapshot("locked").is_err());
        assert!(unlock(&cut.lead.path));
        assert_eq!(cut.lead.snapshot("again").unwrap().unwrap().head, cut.to);
    }
}

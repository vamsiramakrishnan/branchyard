//! Hermetic tests against temporary repositories. Requires `git` and `sh`.

#![allow(clippy::panic, clippy::unwrap_used)] // tests: a panic is the failure report
use branchyard_testkit::wait;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Once;
use std::time::{Duration, Instant};

use branchyard_workspace::{
    BranchName, Candidate, Check, CheckResult, Commit, Git, GitError, InnerRepository,
    IntegrationError, OnlyThere, Repository, Staged, Workspace,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);
static HERMETIC: Once = Once::new();

/// A temporary directory holding a repository (`repo/`), workspaces, and the
/// integration scratch directory. Removed on drop.
struct Fixture {
    dir: PathBuf,
    repo: Repository,
}

impl Fixture {
    fn new() -> Self {
        // Library calls inherit the process environment: keep the host's
        // global and system git configuration out of the tests.
        HERMETIC.call_once(|| {
            std::env::set_var("GIT_CONFIG_GLOBAL", "/dev/null");
            std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
        });
        let dir = std::env::temp_dir().join(format!(
            "branchyard-workspace-test-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        if dir.exists() {
            fs::remove_dir_all(&dir).unwrap();
        }
        fs::create_dir_all(dir.join("repo")).unwrap();
        fs::create_dir_all(dir.join("scratch")).unwrap();
        let dir = fs::canonicalize(dir).unwrap();
        let root = dir.join("repo");
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "Test"]);
        git(&root, &["config", "user.email", "test@localhost"]);
        git(&root, &["config", "commit.gpgsign", "false"]);
        fs::write(root.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        git(&root, &["add", "."]);
        git(&root, &["commit", "-q", "-m", "initial"]);
        let mut repo = Repository::open(&root).unwrap();
        repo.set_scratch_dir(dir.join("scratch"));
        Fixture { dir, repo }
    }

    fn root(&self) -> PathBuf {
        self.dir.join("repo")
    }

    fn head(&self, rev: &str) -> Commit {
        self.repo.resolve(rev).unwrap()
    }

    fn workspace(&self, name: &str) -> Workspace {
        let base = self.head("main");
        self.repo
            .create_branch(&name.parse().unwrap(), &base, &self.dir.join(name))
            .unwrap()
    }

    /// A candidate on `by/<name>` that writes `file`.
    fn candidate(&self, name: &str, file: &str, contents: &str) -> Candidate {
        let ws = self.workspace(name);
        fs::write(ws.path.join(file), contents).unwrap();
        ws.snapshot(&format!("write {file}")).unwrap().unwrap()
    }

    /// Commits `contents` to `file` on the checked-out main branch.
    fn commit_on_main(&self, file: &str, contents: &str) -> Commit {
        fs::write(self.root().join(file), contents).unwrap();
        git(&self.root(), &["add", file]);
        git(
            &self.root(),
            &["commit", "-q", "-m", &format!("main: {file}")],
        );
        self.head("main")
    }

    fn assert_no_integration_worktrees(&self) {
        let list = git(&self.root(), &["worktree", "list", "--porcelain"]);
        assert!(!list.contains("branchyard-integrate"), "{list}");
        let left: Vec<_> = fs::read_dir(self.dir.join("scratch")).unwrap().collect();
        assert!(left.is_empty(), "scratch not empty: {left:?}");
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        branchyard_support::cleanup_dir(&self.dir);
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

/// A commit of all that is in `dir`, a repository that has no identity set.
fn commit_all(dir: &Path, message: &str) {
    let identity = ["-c", "user.name=T", "-c", "user.email=t@localhost"];
    git(dir, &["add", "--all"]);
    git(
        dir,
        &[&identity[..], &["commit", "-q", "-m", message]].concat(),
    );
}

/// A named pipe at `path`: whoever reads it waits for somebody to write.
fn pipe(path: &Path) {
    let made = Command::new("mkfifo").arg(path).status().unwrap();
    assert!(made.success(), "{}", path.display());
}

/// A repository `name` beside the fixture's, with a commit of one.txt.
fn beside(fixture: &Fixture, name: &str) -> PathBuf {
    let dir = fixture.dir.join(name);
    git(&fixture.dir, &["init", "-q", "-b", "main", name]);
    fs::write(dir.join("one.txt"), "one\n").unwrap();
    commit_all(&dir, "one");
    dir
}

/// `git submodule` in `dir`, which may take one from this machine.
fn submodule(dir: &Path, args: &[&str]) {
    let local = ["-c", "protocol.file.allow=always", "submodule", "--quiet"];
    git(dir, &[&local, args].concat());
}

/// How long a look may take here.
const LOOK: Duration = Duration::from_secs(60);

/// The changes in `ws` that nobody committed.
fn uncommitted(ws: &Workspace) -> Result<Vec<String>, GitError> {
    ws.look(LOOK)?.uncommitted()
}

/// The repositories inside `ws` that have something of their own.
fn inner(ws: &Workspace) -> Result<Vec<InnerRepository>, GitError> {
    ws.look(LOOK)?.inner_repositories()
}

/// What is found for the repository at `path` alone.
fn only(path: &str, has: OnlyThere) -> [InnerRepository; 1] {
    let path = path.to_owned();
    [InnerRepository { path, has }]
}

/// A workspace `one` with a submodule `lib`, checked out there.
fn with_submodule(fixture: &Fixture) -> Workspace {
    let theirs = beside(fixture, "theirs");
    submodule(&fixture.root(), &["add", theirs.to_str().unwrap(), "lib"]);
    git(&fixture.root(), &["commit", "-q", "-m", "a submodule"]);
    let ws = fixture.workspace("one");
    submodule(&ws.path, &["update", "--init"]);
    ws
}

/// A workspace `one` with a submodule `lib` that has one of its own, `deep`,
/// both checked out there. Each is beside the fixture's repository, and gives
/// out a commit that is on no branch, as GitHub does.
fn with_nested_submodules(fixture: &Fixture) -> Workspace {
    let (deep, theirs) = (beside(fixture, "deep"), beside(fixture, "theirs"));
    for dir in [&deep, &theirs] {
        git(dir, &["config", "uploadpack.allowAnySHA1InWant", "true"]);
    }
    submodule(&theirs, &["add", deep.to_str().unwrap(), "deep"]);
    commit_all(&theirs, "with one of its own");
    submodule(&fixture.root(), &["add", theirs.to_str().unwrap(), "lib"]);
    commit_all(&fixture.root(), "a submodule");
    let ws = fixture.workspace("one");
    submodule(&ws.path, &["update", "--init", "--recursive"]);
    ws
}

/// A commit in `dir` that is on no branch there.
fn commit_on_no_branch(dir: &Path, message: &str) -> String {
    git(dir, &["checkout", "-q", "--detach"]);
    fs::write(dir.join(format!("{message}.txt")), "1\n").unwrap();
    commit_all(dir, message);
    let made = git(dir, &["rev-parse", "HEAD"]);
    git(dir, &["checkout", "-q", "main"]);
    made.trim().to_owned()
}

fn sh(script: &str, timeout: Duration) -> Check {
    Check {
        argv: vec!["sh".into(), "-c".into(), script.into()],
        timeout,
    }
}

/// A file system name need not be UTF-8, and git lists it as it is. One such
/// worktree, which Branchyard did not make, used to fail every listing, and
/// with it every operation that asks where a branch is checked out.
#[cfg(target_os = "linux")] // Not every file system takes the name (APFS does not).
#[test]
fn a_worktree_at_a_path_that_is_not_utf8_does_not_hide_the_others() {
    use std::os::unix::ffi::OsStrExt as _;
    let fixture = Fixture::new();
    let kid = fixture.workspace("kid");
    let odd = fixture.dir.join(std::ffi::OsStr::from_bytes(b"caf\xe9"));
    let added = Command::new("git")
        .current_dir(fixture.root())
        .args(["worktree", "add", "-q", "-b", "theirs"])
        .arg(&odd)
        .status()
        .unwrap();
    assert!(added.success());
    let listed: Vec<PathBuf> = fixture
        .repo
        .workspaces()
        .unwrap()
        .into_iter()
        .map(|w| w.path)
        .collect();
    assert_eq!(listed, [kid.path]);
}

#[test]
fn branch_names_are_validated() {
    let fixture = Fixture::new();
    for good in ["a", "fix-parser", "task/42", "v1.2_x", "a/b/c-d", "0"] {
        let name = BranchName::new(good).unwrap();
        assert_eq!(name.branch(), format!("by/{good}"));
        assert_eq!(name.ref_name(), format!("refs/heads/by/{good}"));
        git(
            &fixture.root(),
            &["check-ref-format", "--branch", &name.branch()],
        );
    }
    for bad in [
        "", "Upper", "-flag", ".hidden", "a..b", "a/", "/a", "a//b", "x.lock", "dot.", "a b",
        "a~1", "a^", "a:b", "a?", "a*", "a[b", "a\\b", "a@{1}", "@", "é",
    ] {
        assert!(BranchName::new(bad).is_err(), "{bad:?} accepted");
    }
    assert!(BranchName::new("x".repeat(101)).is_err());
    assert_eq!(
        BranchName::from_branch("refs/heads/by/task/1")
            .unwrap()
            .as_str(),
        "task/1"
    );
    assert!(BranchName::from_branch("main").is_none());
}

#[test]
fn open_resolve_and_current_branch() {
    let fixture = Fixture::new();
    assert!(matches!(
        Repository::open(&fixture.dir.join("scratch")),
        Err(GitError::NotAWorkTree(_))
    ));
    let sub = fixture.root().join("sub");
    fs::create_dir(&sub).unwrap();
    let repo = Repository::open(&sub).unwrap();
    assert_eq!(repo.root(), fixture.root());

    let head = fixture.head("HEAD");
    assert_eq!(head.as_str().len(), 40);
    assert_eq!(fixture.head("main"), head);
    assert!(matches!(
        fixture.repo.resolve("--all"),
        Err(GitError::InvalidRevision(_))
    ));
    assert!(fixture.repo.resolve("nope").is_err());
    assert_eq!(
        fixture.repo.current_branch().unwrap().as_deref(),
        Some("main")
    );
    assert_eq!(
        branchyard_workspace::git::current_branch(&sub)
            .unwrap()
            .as_deref(),
        Some("main")
    );
    git(&fixture.root(), &["checkout", "-q", "--detach"]);
    assert_eq!(fixture.repo.current_branch().unwrap(), None);
    assert_eq!(
        branchyard_workspace::git::current_branch(&fixture.root()).unwrap(),
        None
    );
}

/// The shared `Git` choke point: stdout, a failure's arguments, exit code
/// and stderr, yes/no answers, and a directory that is not there.
#[test]
fn the_git_runner_stops_git_when_its_time_is_up() {
    let fixture = Fixture::new();
    let root = fixture.root();
    pipe(&root.join("pipe"));
    let started = Instant::now();
    let soon = started + Duration::from_millis(200);
    let hung = Git::new(&root).args(["hash-object", "pipe"]).until(soon);
    let refused = hung.run().unwrap_err();
    assert!(
        matches!(&refused, GitError::Io(e) if e.kind() == std::io::ErrorKind::TimedOut),
        "{refused:?}"
    );
    // In time, all that it is given and says gets there.
    let text = "more than a pipe holds\n".repeat(20_000);
    let later = || Instant::now() + LOOK;
    let write = Git::new(&root).args(["hash-object", "-w", "--stdin"]);
    let id = write.stdin(text.as_str()).until(later()).run().unwrap();
    let read = Git::new(&root).args(["cat-file", "blob", id.trim()]);
    assert_eq!(read.until(later()).run().unwrap(), text);
    let none = Git::new(&root).args(["cat-file", "blob", "none"]);
    let refused = none.until(later()).run().unwrap_err();
    assert!(matches!(refused, GitError::Failed { .. }), "{refused:?}");
}

#[test]
fn the_git_runner_reports_output_and_failures() {
    use branchyard_workspace::Git;
    let fixture = Fixture::new();
    let root = &fixture.root();
    let out = Git::new(root)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .run();
    assert_eq!(out.unwrap(), "main\n");
    match Git::new(root).args(["rev-parse", "--verify", "nope"]).run() {
        Err(GitError::Failed { args, code, stderr }) => {
            assert_eq!(args, ["rev-parse", "--verify", "nope"]);
            assert_eq!(code, Some(128));
            assert!(!stderr.is_empty());
        }
        other => panic!("{other:?}"),
    }
    let exists = |r: &str| {
        Git::new(root)
            .args(["show-ref", "--verify", "--quiet", r])
            .succeeds()
            .unwrap()
    };
    assert!(exists("refs/heads/main"));
    assert!(!exists("refs/heads/nope"));
    // The variables that would point git elsewhere are not inherited.
    let dir = Git::new(root)
        .env("GIT_TEST_UNUSED", "1")
        .args(["rev-parse", "--show-toplevel"])
        .run()
        .unwrap();
    assert_eq!(Path::new(dir.trim()), root);
    assert!(matches!(
        Git::new(&fixture.dir.join("missing")).arg("status").run(),
        Err(GitError::Spawn(_))
    ));
}

/// Input on stdin and raw stdout bytes, as `by try` hashes, reads and
/// applies through the choke point.
#[test]
fn the_git_runner_feeds_stdin_and_returns_bytes() {
    use branchyard_workspace::Git;
    let fixture = Fixture::new();
    let root = &fixture.root();
    let bytes: Vec<u8> = (0..=255u8).cycle().take(300_000).collect();
    let blob = Git::new(root)
        .args(["hash-object", "-w", "--no-filters", "--stdin"])
        .stdin(bytes.clone())
        .run()
        .unwrap();
    let back = Git::new(root)
        .args(["cat-file", "blob", blob.trim()])
        .run_bytes()
        .unwrap();
    assert_eq!(back, bytes);
    // A failing command that stops reading its input early is a failure,
    // not a broken pipe.
    match Git::new(root)
        .args(["apply", "--check"])
        .stdin("not a patch\n".repeat(50_000))
        .run()
    {
        Err(GitError::Failed { args, .. }) => assert_eq!(args, ["apply", "--check"]),
        other => panic!("{other:?}"),
    }
}

#[test]
fn create_branch_snapshot_and_diff() {
    let fixture = Fixture::new();
    let base = fixture.head("main");
    let ws = fixture.workspace("feat");
    assert_eq!(ws.base, base);
    assert_eq!(ws.path, fixture.dir.join("feat"));
    assert_eq!(
        git(&ws.path, &["symbolic-ref", "HEAD"]).trim(),
        "refs/heads/by/feat"
    );
    assert!(matches!(
        fixture
            .repo
            .create_branch(&ws.name, &base, &fixture.dir.join("again")),
        Err(GitError::BranchExists(_))
    ));

    fs::write(ws.path.join("a.txt"), "one\nTWO\nthree\n").unwrap();
    fs::write(ws.path.join("new.txt"), "fresh\n").unwrap();
    fs::write(ws.path.join("debug.log"), "ignored\n").unwrap();

    let diff = ws.diff().unwrap();
    assert!(diff.contains("diff --git a/a.txt b/a.txt"), "{diff}");
    assert!(diff.contains("-two\n+TWO"), "{diff}");
    assert!(diff.contains("+++ b/new.txt"), "{diff}");
    assert!(!diff.contains("debug.log"), "{diff}");
    let stat = ws.diffstat().unwrap();
    assert_eq!(
        (stat.files_changed, stat.insertions, stat.deletions),
        (2, 2, 1)
    );
    // diff/diffstat do not stage anything.
    let status = git(&ws.path, &["status", "--porcelain"]);
    assert!(
        status.contains(" M a.txt") && status.contains("?? new.txt"),
        "{status}"
    );

    let candidate = ws.snapshot("child result").unwrap().unwrap();
    assert_eq!(candidate.branch, ws.name);
    assert_eq!(candidate.base, base);
    assert_eq!(candidate.head, fixture.head("by/feat"));
    assert_ne!(candidate.head, base);
    assert_eq!(candidate.stat, stat);
    let files = git(&ws.path, &["ls-tree", "--name-only", "HEAD"]);
    assert!(
        files.contains("new.txt") && !files.contains("debug.log"),
        "{files}"
    );
    assert_eq!(
        git(&ws.path, &["log", "-1", "--format=%s"]).trim(),
        "child result"
    );
    // The diff is still measured from base.
    assert_eq!(ws.diffstat().unwrap(), stat);
    // Snapshotting again without edits returns the same candidate.
    assert_eq!(ws.snapshot("again").unwrap().unwrap().head, candidate.head);

    let found = fixture.repo.workspace(&ws.name).unwrap().unwrap();
    assert_eq!(found, ws);
}

/// A same-size rewrite made in the same second as the checkout, with the
/// diff taken in a later second, still shows: git compares whole seconds
/// (racy git), so a stat-identical file is trusted as clean unless the
/// index it reads is no newer than the file. `diff` and `diffstat` work on a
/// copy of the index, which must keep the index's own time for that check.
#[test]
fn a_same_size_rewrite_in_the_checkout_second_is_diffed() {
    use std::os::unix::fs::MetadataExt;
    let fixture = Fixture::new();
    for attempt in 0.. {
        // Start just after a second begins, so the checkout and the rewrite
        // share it.
        let subsec_nanos = (branchyard_support::time::now_nanos() % 1_000_000_000) as u64;
        wait::settle(
            "to just after a second begins",
            Duration::from_nanos(1_000_000_000 - subsec_nanos),
        );
        let ws = fixture.workspace(&format!("racy{attempt}"));
        let file = ws.path.join("a.txt");
        fs::write(&file, "one\nTWO\nthree\n").unwrap();
        let index = git(
            &ws.path,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        );
        let index = fs::metadata(index.trim()).unwrap();
        let written = fs::metadata(&file).unwrap();
        if (written.mtime(), written.ctime()) != (index.mtime(), index.mtime()) {
            // Too slow to share the second; try again.
            assert!(attempt < 10, "never wrote within the checkout's second");
            continue;
        }
        // The diff runs in a later second than the checkout and the write.
        let next = Duration::from_secs(written.mtime() as u64 + 1);
        wait::until("the clock to reach the next second", || {
            Duration::from_millis(branchyard_support::time::now_ms()) >= next
        });
        let diff = ws.diff().unwrap();
        assert!(diff.contains("-two\n+TWO"), "{diff:?}");
        let stat = ws.diffstat().unwrap();
        assert_eq!(
            (stat.files_changed, stat.insertions, stat.deletions),
            (1, 1, 1)
        );
        let candidate = ws.snapshot("racy").unwrap().expect("a candidate");
        assert_eq!(candidate.stat, stat);
        return;
    }
}

/// A power cut leaves files git checked out empty, with the time they were
/// written: those come back, and nothing that was changed since does.
#[test]
fn files_a_power_cut_emptied_are_written_again() {
    let f = Fixture::new();
    for name in ["lost.txt", "new\nline.txt", "edited.txt", "cleared.txt"] {
        fs::write(f.root().join(name), "as committed\n").unwrap();
    }
    git(&f.root(), &["add", "."]);
    git(&f.root(), &["commit", "-q", "-m", "more"]);
    let ws = f.workspace("child");
    for name in ["lost.txt", "new\nline.txt"] {
        let file = fs::OpenOptions::new()
            .write(true)
            .open(ws.path.join(name))
            .unwrap();
        let written = file.metadata().unwrap().modified().unwrap();
        file.set_len(0).unwrap();
        file.set_modified(written).unwrap();
    }
    let index = ws
        .path
        .join(git(&ws.path, &["rev-parse", "--git-path", "index"]).trim());
    let written = fs::metadata(index).unwrap().modified().unwrap();
    let later = written + Duration::from_secs(5);
    for (name, text) in [("edited.txt", "mine\n"), ("cleared.txt", "")] {
        fs::write(ws.path.join(name), text).unwrap();
        let file = fs::File::options()
            .write(true)
            .open(ws.path.join(name))
            .unwrap();
        file.set_modified(later).unwrap();
    }
    // Started before the index was written: nothing can have been lost.
    let none: Vec<String> = Vec::new();
    assert_eq!(ws.restore_unsynced(Some(0)).unwrap(), none);
    assert_eq!(
        ws.restore_unsynced(Some(u64::MAX)).unwrap(),
        ["lost.txt", "new\nline.txt"]
    );
    let read = |name: &str| fs::read_to_string(ws.path.join(name)).unwrap();
    assert_eq!(read("lost.txt"), "as committed\n");
    assert_eq!(read("new\nline.txt"), "as committed\n");
    assert_eq!(read("edited.txt"), "mine\n");
    assert_eq!(read("cleared.txt"), "");
    assert_eq!(ws.restore_unsynced(None).unwrap(), none);
}

#[test]
fn snapshot_without_changes_is_none() {
    let fixture = Fixture::new();
    let ws = fixture.workspace("idle");
    assert_eq!(ws.snapshot("nothing").unwrap(), None);
    fs::write(ws.path.join("only.log"), "ignored\n").unwrap();
    assert_eq!(ws.snapshot("nothing").unwrap(), None);
    assert_eq!(ws.diff().unwrap(), "");
    assert_eq!(fixture.head("by/idle"), ws.base);
}

#[test]
fn snapshot_and_uncommitted_reject_head_off_branch() {
    let fixture = Fixture::new();
    let ws = fixture.workspace("wander");
    for (moved, on) in [("--detach", None), ("-bmine", Some("mine"))] {
        git(&ws.path, &["checkout", "-q", moved]);
        for refused in [ws.snapshot("x").err(), uncommitted(&ws).err()] {
            let Some(GitError::NotOnBranch { expected, actual }) = refused else {
                panic!("{refused:?}");
            };
            assert_eq!((&*expected, actual.as_deref()), ("by/wander", on));
        }
    }
}

/// Every file is new to git when the branch has no commit that it can read, and
/// that says nothing of what nobody committed.
#[test]
fn a_look_fails_when_the_branch_has_no_commit_any_more() {
    let fixture = Fixture::new();
    let ws = fixture.workspace("one");
    let branch = fixture.root().join(".git/refs/heads/by/one");
    for broken in [false, true] {
        match broken {
            true => fs::write(&branch, "no commit\n").unwrap(),
            false => fs::remove_file(&branch).unwrap(),
        }
        let refused = uncommitted(&ws).unwrap_err();
        assert!(
            matches!(&refused, GitError::InvalidRevision(one) if one == "by/one"),
            "{refused:?}"
        );
    }
}

/// A snapshot commits nothing of what changed inside a submodule, so a look
/// at the repositories inside names it, and not as something to commit here.
#[test]
fn a_submodule_with_changes_that_nobody_committed_there_is_named() {
    let fixture = Fixture::new();
    let theirs = beside(&fixture, "theirs");
    submodule(
        &fixture.root(),
        &["add", theirs.to_str().unwrap(), "their dir"],
    );
    git(&fixture.root(), &["commit", "-q", "-m", "a submodule"]);
    let ws = fixture.workspace("one");
    let named = || inner(&ws).unwrap();
    let has = |has| {
        let path = "their dir".to_owned();
        InnerRepository { path, has }
    };
    assert_eq!(named(), [], "nobody checked it out");
    submodule(&ws.path, &["update", "--init"]);
    assert_eq!(named(), []);

    let inside = ws.path.join("their dir");
    fs::write(inside.join("new.txt"), "new\n").unwrap();
    // Whatever git is told to show of it.
    git(&inside, &["config", "status.showUntrackedFiles", "no"]);
    git(&ws.path, &["config", "submodule.their dir.ignore", "all"]);
    assert_eq!(named(), [has(OnlyThere::Changes)]);
    assert_eq!(uncommitted(&ws).unwrap(), [""; 0]);
    // Committed there, the commit is what nobody committed here.
    commit_all(&inside, "theirs");
    assert_eq!(named(), [has(OnlyThere::Commits)]);
    assert_eq!(uncommitted(&ws).unwrap(), ["their dir"]);
    fs::write(inside.join("one.txt"), "more\n").unwrap();
    assert_eq!(named(), [has(OnlyThere::Changes), has(OnlyThere::Commits)]);
    git(&ws.path, &["commit", "-q", "-a", "-m", "their commit"]);
    assert_eq!(uncommitted(&ws).unwrap(), [""; 0]);

    // To git the folder is then one that nobody checked out, and it still has
    // the commit.
    let own = git(&inside, &["rev-parse", "--absolute-git-dir"]);
    fs::remove_file(inside.join(".git")).unwrap();
    let kept = only(own.trim(), OnlyThere::CommitsNotCheckedOut);
    assert_eq!(named(), [&kept[..], &[has(OnlyThere::Everything)]].concat());
    assert_eq!(uncommitted(&ws).unwrap(), [""; 0]);
}

/// The commit that a submodule needs of one of its own is a line of its index.
/// Nobody wrote a file when that changes, and nobody else has it before
/// somebody commits it.
#[test]
fn a_submodule_that_needs_another_commit_of_one_of_its_own_has_changes() {
    let fixture = Fixture::new();
    let ws = with_nested_submodules(&fixture);
    let inside = ws.path.join("lib");
    assert_eq!(inner(&ws).unwrap(), []);
    let push = ["push", "-q", "origin", "HEAD:refs/heads/ours"];
    // By the second time the index of `lib` has the times of that folder, and
    // a commit in there changes none of them.
    for text in ["two", "three"] {
        fs::write(inside.join("deep/one.txt"), text).unwrap();
        commit_all(&inside.join("deep"), text);
        git(&inside.join("deep"), &push);
        assert_eq!(inner(&ws).unwrap(), only("lib", OnlyThere::Changes));
        assert_eq!(uncommitted(&ws).unwrap(), [""; 0]);
        commit_all(&inside, text);
        git(&inside, &push);
        assert_eq!(inner(&ws).unwrap(), []);
        assert_eq!(uncommitted(&ws).unwrap(), ["lib"]);
        commit_all(&ws.path, text);
    }
}

/// An agent writes the configuration of a repository inside its worktree, and
/// with it, which programs git runs there. A look at the worktree runs none:
/// it is made outside the agent's sandbox.
#[cfg(unix)]
#[test]
fn a_look_runs_no_program_that_a_repository_inside_names() {
    let fixture = Fixture::new();
    let root = fixture.root();
    let deep = beside(&fixture, "deep");
    let theirs = beside(&fixture, "theirs");
    submodule(&theirs, &["add", deep.to_str().unwrap(), "deep"]);
    commit_all(&theirs, "with one of its own");
    submodule(&root, &["add", theirs.to_str().unwrap(), "lib"]);
    commit_all(&root, "a submodule");
    let ws = fixture.workspace("one");
    submodule(&ws.path, &["update", "--init", "--recursive"]);

    let ran = fixture.dir.join("ran");
    let program = format!("sh -c 'echo ran >> {}; cat'", ran.display());
    // Git would wait for what this one says, and it for git.
    let fetches = program.replace("; cat", "");
    let inside = ws.path.join("lib");
    let all = [inside.join("deep"), inside.clone()];
    for dir in &all {
        fs::write(dir.join(".gitattributes"), "* filter=a=b\n").unwrap();
        commit_all(dir, "attributes");
        git(dir, &["push", "-q", "origin", "HEAD:refs/heads/ours"]);
        for (key, value) in [
            ("core.fsmonitor", program.as_str()),
            ("filter.a=b.clean", &program),
            ("filter.a=b.required", "true"),
            ("core.repositoryformatversion", "1"),
            ("extensions.partialClone", "origin"),
            ("remote.origin.promisor", "true"),
            ("remote.origin.uploadpack", &fetches),
        ] {
            git(dir, &["config", key, value]);
        }
    }
    // Written again as it was, a file is compared, and by its filter.
    let write_again = || {
        for dir in &all {
            fs::write(dir.join("one.txt"), "one\n").unwrap();
        }
    };
    for dir in &all {
        write_again();
        let plain = Command::new("git")
            .args(["--no-optional-locks", "status", "--porcelain"])
            .arg("--ignore-submodules=dirty")
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(plain.status.success());
        assert!(ran.exists(), "git runs them when nothing tells it not to");
        fs::remove_file(&ran).unwrap();
    }
    write_again();
    assert_eq!(uncommitted(&ws).unwrap(), ["lib"], "its commit changed");
    assert_eq!(inner(&ws).unwrap(), []);
    assert!(!ran.exists(), "a look ran what the repository names");

    // Nor does it fetch a commit that is missing.
    let head = git(&inside, &["rev-parse", "HEAD"]);
    let (folder, file) = head.trim().split_at(2);
    let objects = git(&inside, &["rev-parse", "--git-path", "objects"]);
    let object = inside.join(objects.trim()).join(folder).join(file);
    fs::remove_file(object).unwrap();
    inner(&ws).unwrap_err();
    assert_eq!(uncommitted(&ws).unwrap(), ["lib"]);
    assert!(
        !ran.exists(),
        "a look fetched from where the repository says"
    );
}

/// An agent can write the `.git` of its worktree as well, and the git directory
/// which that names. A look goes by what the repository has of it.
#[test]
fn a_look_runs_no_program_that_an_agent_names_for_its_worktree() {
    let fixture = Fixture::new();
    let ws = fixture.workspace("one");
    let own = git(&ws.path, &["rev-parse", "--absolute-git-dir"]);
    let (own, dot) = (Path::new(own.trim()), ws.path.join(".git"));
    let ran = fixture.dir.join("ran");
    let program = format!("sh -c 'echo ran >> {}; cat'", ran.display());
    fs::write(ws.path.join(".gitattributes"), "* filter=theirs\n").unwrap();
    // Written again as it was, a file is compared, and by its filter.
    let write_again = || fs::write(ws.path.join("a.txt"), "one\ntwo\nthree\n").unwrap();
    let finds_the_same = || {
        write_again();
        let plain = ["--no-optional-locks", "status", "--porcelain"];
        git(&ws.path, &plain);
        assert!(ran.exists(), "git runs it when nothing tells it not to");
        fs::remove_file(&ran).unwrap();
        write_again();
        assert_eq!(uncommitted(&ws).unwrap(), [".gitattributes"]);
        assert!(!ran.exists(), "a look ran what the agent named");
    };

    // Git reads one for the worktree alone where a person wants that.
    let config = ["config", "extensions.worktreeConfig", "true"];
    git(&fixture.root(), &config);
    let named = format!("[filter \"theirs\"]\n\tclean = \"{program}\"\n");
    fs::write(own.join("config.worktree"), &named).unwrap();
    finds_the_same();
    fs::remove_file(own.join("config.worktree")).unwrap();
    // The worktree as one of another repository.
    let common = fixture.dir.join("common");
    fs::create_dir(&common).unwrap();
    for shared in ["objects", "refs"] {
        let from = fixture.root().join(".git").join(shared);
        std::os::unix::fs::symlink(from, common.join(shared)).unwrap();
    }
    fs::write(common.join("config"), &named).unwrap();
    let commondir = fs::read(own.join("commondir")).unwrap();
    fs::write(own.join("commondir"), common.to_str().unwrap()).unwrap();
    finds_the_same();
    fs::write(own.join("commondir"), commondir).unwrap();
    // A repository of its own in the worktree's place.
    fs::remove_file(&dot).unwrap();
    git(&ws.path, &["init", "-q", "-b", "by/one"]);
    git(&ws.path, &["config", "filter.theirs.clean", &program]);
    git(&ws.path, &["add", "a.txt"]);
    fs::remove_file(&ran).unwrap();
    finds_the_same();
    // Without any, the folder is still the branch's.
    fs::remove_dir_all(&dot).unwrap();
    assert_eq!(uncommitted(&ws).unwrap(), [".gitattributes"]);
    // And to a repository that has forgotten it, it is no worktree.
    fs::remove_dir_all(own).unwrap();
    let refused = ws.look(LOOK).map(drop).unwrap_err();
    assert!(
        matches!(&refused, GitError::NotOnBranch { actual: None, .. }),
        "{refused:?}"
    );
}

/// The git directory of another worktree, which another agent can write, may
/// say that it is for this one.
#[test]
fn a_look_goes_by_the_worktrees_own_git_directory() {
    let fixture = Fixture::new();
    let names = ["one", "two", "three"];
    let all = names.map(|name| fixture.workspace(name));
    let own = all.each_ref().map(|ws| {
        fs::write(ws.path.join("left.txt"), "left\n").unwrap();
        let own = git(&ws.path, &["rev-parse", "--absolute-git-dir"]);
        PathBuf::from(own.trim())
    });
    for (ws, own_of_it) in all.iter().zip(&own) {
        let gitdir = fs::read(own_of_it.join("gitdir")).unwrap();
        let others = own.iter().filter(|other| *other != own_of_it);
        let before: Vec<_> = others
            .map(|other| {
                (
                    other.join("gitdir"),
                    fs::read(other.join("gitdir")).unwrap(),
                )
            })
            .collect();
        for (at, _) in &before {
            fs::write(at, &gitdir).unwrap();
        }
        assert_eq!(uncommitted(ws).unwrap(), ["left.txt"]);
        for (at, text) in before {
            fs::write(at, text).unwrap();
        }
    }
    // Nor does it go by the one for the folder that the repository was made
    // with, when the agent's folder names that.
    let root = fixture.root();
    let dot = all[0].path.join(".git");
    fs::remove_file(&dot).unwrap();
    std::os::unix::fs::symlink(root.join(".git"), &dot).unwrap();
    assert_eq!(uncommitted(&all[0]).unwrap(), ["left.txt"]);
    fs::remove_file(&dot).unwrap();
    fs::write(&dot, format!("gitdir: {}\n", own[0].display())).unwrap();
    // That folder itself has no other.
    git(&all[0].path, &["checkout", "-q", "--detach"]);
    git(&root, &["checkout", "-q", "by/one"]);
    fs::write(root.join("here.txt"), "here\n").unwrap();
    let here = fixture.repo.workspace(&"one".parse().unwrap()).unwrap();
    assert_eq!(uncommitted(&here.unwrap()).unwrap(), ["here.txt"]);
}

/// Git waits for a pipe until somebody writes into it, and nobody does where an
/// agent left one.
#[test]
fn a_look_ends_at_its_limit_whatever_lies_there() {
    let fixture = Fixture::new();
    let ws = with_submodule(&fixture);
    let started = Instant::now();
    let in_time = |refused: GitError| {
        let GitError::Io(error) = refused else {
            panic!("{refused:?}");
        };
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut, "{error}");
        assert!(started.elapsed() < LOOK);
    };
    pipe(&ws.path.join("lib/.gitignore"));
    assert_eq!(uncommitted(&ws).unwrap(), [""; 0]);
    let limit = Duration::from_millis(500);
    let look = ws.look(limit).unwrap();
    in_time(look.inner_repositories().unwrap_err());
    fs::create_dir(ws.path.join("new")).unwrap();
    pipe(&ws.path.join("new/.gitignore"));
    in_time(ws.look(limit).unwrap().uncommitted().unwrap_err());

    // Not even that long for a file that the look reads by itself.
    let own = git(&ws.path.join("lib"), &["rev-parse", "--absolute-git-dir"]);
    let head = Path::new(own.trim()).join("HEAD");
    fs::remove_file(&head).unwrap();
    pipe(&head);
    inner(&ws).unwrap_err();
    assert!(started.elapsed() < LOOK);
}

/// A look leaves nothing in the repository, and takes away what one left that
/// was killed.
#[test]
fn a_look_leaves_nothing_behind() {
    let fixture = Fixture::new();
    let ws = with_submodule(&fixture);
    let common = fixture.root().join(".git");
    let left = || -> Vec<String> {
        let names = fs::read_dir(&common).unwrap();
        let names = names.map(|entry| entry.unwrap().file_name().into_string().unwrap());
        let mut ours: Vec<_> = names.filter(|name| name.contains("look")).collect();
        ours.sort();
        ours
    };
    assert_eq!(inner(&ws).unwrap(), []);
    assert_eq!(left(), [""; 0]);

    let hours = Duration::from_secs(2 * 60 * 60);
    for (name, ago) in [
        ("branchyard-look-1", hours),
        ("branchyard-look-2", Duration::ZERO),
    ] {
        let folder = common.join(name);
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("HEAD"), "").unwrap();
        let folder = fs::File::open(&folder).unwrap();
        let made = folder.metadata().unwrap().modified().unwrap();
        folder.set_modified(made - ago).unwrap();
    }
    assert_eq!(uncommitted(&ws).unwrap(), [""; 0]);
    assert_eq!(left(), ["branchyard-look-2"], "another look is at work");
}

/// Not every file system has symbolic links, and a look at a worktree with no
/// repository inside needs none.
#[test]
fn a_look_at_a_plain_worktree_makes_no_symbolic_link() {
    let fixture = Fixture::new();
    let ws = fixture.workspace("one");
    let look = ws.look(LOOK).unwrap();
    let (at, index, _) = look.by().unwrap();
    let own = git(&ws.path, &["rev-parse", "--absolute-git-dir"]);
    assert_eq!(index, Path::new(own.trim()).join("index"));
    for folder in [at.to_owned(), at.join("info")] {
        for entry in fs::read_dir(folder).unwrap() {
            let entry = entry.unwrap();
            assert!(!entry.file_type().unwrap().is_symlink(), "{entry:?}");
        }
    }
}

/// There are many ways to keep a repository, and a look gives git a directory
/// of its own for each. It finds what git finds.
#[test]
fn a_look_finds_what_is_there_however_git_keeps_it() {
    // For `git init`, for `git submodule update`, and then for git in the
    // worktree and in the submodule.
    type Way<'a> = (&'a [&'a str], &'a [&'a str], &'a [&'a str]);
    let ways: [Way<'_>; 8] = [
        (&["--object-format=sha256"], &[], &[]),
        (&["--ref-format=reftable"], &[], &[]),
        (&[], &["--depth=1"], &[]),
        (&[], &[], &["update-index", "--split-index"]),
        (&[], &[], &["update-index", "--force-untracked-cache"]),
        (&[], &[], &["sparse-checkout", "set", "some"]),
        (
            &[],
            &[],
            &["sparse-checkout", "set", "--sparse-index", "some"],
        ),
        (&[], &[], &["config", "core.autocrlf", "input"]),
    ];
    for (init, update, then) in ways {
        let way = [init, update, then].concat().join(" ");
        let fixture = Fixture::new();
        let (root, theirs) = (fixture.root(), fixture.dir.join("theirs"));
        fs::remove_dir_all(root.join(".git")).unwrap();
        let known = |dir: &Path| {
            let mut made = Command::new("git");
            made.args(["init", "-q", "-b", "main"]).args(init).arg(dir);
            made.output().unwrap().status.success()
        };
        if !known(&root) || !known(&theirs) {
            continue; // An older git does not know this way.
        }
        for dir in [&root, &theirs] {
            for file in ["one.txt", "some/two.txt", "other/three.txt"] {
                fs::create_dir_all(dir.join(file).parent().unwrap()).unwrap();
                fs::write(dir.join(file), "as it was\n").unwrap();
            }
            commit_all(dir, "the files");
        }
        let url = format!("file://{}", theirs.display());
        submodule(&root, &["add", &url, "lib"]);
        commit_all(&root, "a submodule");
        let ws = fixture.workspace("one");
        submodule(&ws.path, &[&["update", "--init"], update].concat());
        let inside = ws.path.join("lib");
        for dir in [&ws.path, &inside] {
            if !then.is_empty() {
                git(dir, then);
            }
        }
        if way.contains("reftable") {
            // A submodule is not made so, and an older git cannot change it.
            let mut migrate = Command::new("git");
            migrate.args(["refs", "migrate", "--ref-format=reftable"]);
            migrate.current_dir(&inside).output().unwrap();
        }
        let found = || {
            let status = ["--no-optional-locks", "status", "--porcelain=v1", "-z"];
            let all = ["--untracked-files=all", "--ignore-submodules=dirty"];
            let says = git(&ws.path, &[&status[..], &all].concat());
            let mut says: Vec<_> = says.split_terminator('\0').map(|line| &line[3..]).collect();
            says.sort_unstable();
            assert_eq!(uncommitted(&ws).unwrap(), says, "{way}");
            (says.join(" "), inner(&ws).unwrap())
        };
        assert_eq!(found(), (String::new(), vec![]), "{way}");
        // What git has seen of a file, it knows when somebody writes it again.
        let end = ["\n", "\r\n"][usize::from(way.contains("autocrlf"))];
        for dir in [&ws.path, &inside] {
            let write = || fs::write(dir.join("one.txt"), format!("as it was{end}")).unwrap();
            write();
            git(dir, &["add", "one.txt"]);
            write();
        }
        assert_eq!(found(), (String::new(), vec![]), "{way}, written again");

        fs::write(ws.path.join("some/two.txt"), "as it is\n").unwrap();
        fs::create_dir_all(ws.path.join("other")).unwrap();
        fs::write(ws.path.join("other/three.txt"), "as it is\n").unwrap();
        let changed = "other/three.txt some/two.txt";
        assert_eq!(found(), (changed.to_owned(), vec![]), "{way}");
        fs::write(inside.join("some/two.txt"), "as it is\n").unwrap();
        let has = |has| only("lib", has).to_vec();
        assert_eq!(found().1, has(OnlyThere::Changes), "{way}");
        commit_all(&inside, "ours");
        let changed = format!("lib {changed}");
        assert_eq!(found(), (changed.clone(), has(OnlyThere::Commits)), "{way}");
        // A shallow one follows one branch, and hears of no other.
        let all = "+refs/heads/*:refs/remotes/origin/*";
        git(&inside, &["config", "remote.origin.fetch", all]);
        git(&inside, &["push", "-q", "origin", "HEAD:refs/heads/ours"]);
        assert_eq!(found(), (changed, vec![]), "{way}");
    }
}

/// A filter gives a file another form in the repository, as git-crypt does to
/// keep it secret. A look runs none, and still knows a file that nobody changed.
#[test]
fn a_file_that_a_filter_gives_another_form_is_changed_when_somebody_writes_it() {
    let fixture = Fixture::new();
    let theirs = beside(&fixture, "theirs");
    fs::write(theirs.join(".gitattributes"), "*.key filter=caps\n").unwrap();
    fs::write(theirs.join("s.key"), "SECRET\n").unwrap();
    commit_all(&theirs, "a secret");
    submodule(&fixture.root(), &["add", theirs.to_str().unwrap(), "lib"]);
    git(&fixture.root(), &["commit", "-q", "-m", "a submodule"]);
    let ws = fixture.workspace("one");
    submodule(&ws.path, &["update", "--init"]);
    let inside = ws.path.join("lib");
    let key = inside.join("s.key");
    for (when, program) in [("clean", "tr a-z A-Z"), ("smudge", "tr A-Z a-z")] {
        let setting = format!("filter.caps.{when}");
        git(&inside, &["config", &setting, program]);
    }
    fs::remove_file(&key).unwrap();
    git(&inside, &["checkout", "-q", "--", "s.key"]);
    assert_eq!(fs::read_to_string(&key).unwrap(), "secret\n");
    assert_eq!(inner(&ws).unwrap(), []);

    // As long as it was, and in the second in which git wrote it.
    fs::write(&key, "public\n").unwrap();
    assert_eq!(inner(&ws).unwrap(), only("lib", OnlyThere::Changes));
    commit_all(&inside, "public");
    assert_eq!(inner(&ws).unwrap(), only("lib", OnlyThere::Commits));
}

/// A person's settings count in a look, and git can keep some for one worktree
/// alone. An agent can write those too, and a filter is a program: a look runs
/// none that is only there, such as Git LFS after `git lfs install --worktree`,
/// and still knows a file that nobody changed.
#[test]
fn a_look_goes_by_the_settings_of_one_worktree() {
    let fixture = Fixture::new();
    let root = fixture.root();
    fs::write(root.join(".gitattributes"), "*.key filter=caps\n").unwrap();
    fs::write(root.join("s.key"), "SECRET\n").unwrap();
    commit_all(&root, "a secret");
    git(&root, &["config", "extensions.worktreeConfig", "true"]);
    let filter = [
        ("filter.caps.clean", "tr a-z A-Z"),
        ("filter.caps.smudge", "tr A-Z a-z"),
    ];
    let ignored = fixture.dir.join("what to \"ignore\" \\ there");
    fs::write(&ignored, "*.mine\n").unwrap();
    let ignored = [("core.excludesFile", ignored.to_str().unwrap())];
    for (name, whose) in [("one", "--worktree"), ("two", "--local")] {
        let ws = fixture.workspace(name);
        for (key, value) in filter.iter().chain(&ignored) {
            git(&ws.path, &["config", whose, key, value]);
        }
        fs::write(ws.path.join("notes.mine"), "mine\n").unwrap();
        let key = ws.path.join("s.key");
        fs::remove_file(&key).unwrap();
        git(&ws.path, &["checkout", "-q", "--", "s.key"]);
        assert_eq!(fs::read_to_string(&key).unwrap(), "secret\n");
        assert_eq!(git(&ws.path, &["status", "--porcelain"]), "");
        assert_eq!(uncommitted(&ws).unwrap(), [""; 0], "{whose}");
        fs::write(&key, "public\n").unwrap();
        assert_eq!(uncommitted(&ws).unwrap(), ["s.key"], "{whose}");
        // One of the person's own does run, and finds the same as before.
        fs::write(&key, "secret\n").unwrap();
        let written: &[&str] = if name == "one" { &["s.key"] } else { &[] };
        assert_eq!(uncommitted(&ws).unwrap(), written, "{whose}");
    }
}

/// A submodule's commits go with the worktree unless somebody pushed them,
/// also when a commit of the worktree names them.
#[test]
fn a_submodule_with_commits_that_nobody_pushed_is_named() {
    let fixture = Fixture::new();
    let root = fixture.root();
    let deep = beside(&fixture, "deep");
    let theirs = beside(&fixture, "theirs");
    submodule(&theirs, &["add", deep.to_str().unwrap(), "deep"]);
    commit_all(&theirs, "with one of its own");
    // Main names a commit that is on no branch there, as after a squash.
    git(
        &theirs,
        &["config", "uploadpack.allowAnySHA1InWant", "true"],
    );
    git(&theirs, &["checkout", "-q", "--detach"]);
    fs::write(theirs.join("squashed.txt"), "old\n").unwrap();
    commit_all(&theirs, "squashed since");
    let squashed = git(&theirs, &["rev-parse", "HEAD"]);
    git(&theirs, &["checkout", "-q", "main"]);
    submodule(&root, &["add", theirs.to_str().unwrap(), "their dir"]);
    let ours = root.join("their dir");
    git(&ours, &["fetch", "-q", "origin", squashed.trim()]);
    git(&ours, &["checkout", "-q", squashed.trim()]);
    commit_all(&root, "a submodule");

    let ws = fixture.workspace("one");
    let named = || -> Vec<String> {
        let found = inner(&ws).unwrap().into_iter();
        let commits = found.filter(|inner| inner.has == OnlyThere::Commits);
        commits.map(|inner| inner.path).collect()
    };
    assert_eq!(named(), [""; 0], "nobody checked it out");
    submodule(&ws.path, &["update", "--init", "--recursive"]);
    assert_eq!(named(), [""; 0], "as it was fetched");

    let inside = ws.path.join("their dir");
    fs::write(inside.join("new.txt"), "new\n").unwrap();
    commit_all(&inside, "new");
    assert_eq!(named(), ["their dir"]);
    commit_all(&ws.path, "names it");
    assert_eq!(uncommitted(&ws).unwrap(), [""; 0]);
    assert_eq!(named(), ["their dir"]);
    git(
        &inside,
        &["push", "-q", "origin", "HEAD:refs/heads/theirs-now"],
    );
    assert_eq!(named(), [""; 0], "pushed");

    // Nothing of the worktree's names these.
    git(&inside, &["checkout", "-q", "-b", "side"]);
    fs::write(inside.join("side.txt"), "side\n").unwrap();
    commit_all(&inside, "side");
    git(&inside, &["checkout", "-q", "--detach", "HEAD~1"]);
    assert_eq!(uncommitted(&ws).unwrap(), [""; 0]);
    assert_eq!(named(), ["their dir"], "on another branch");
    git(&inside, &["branch", "-q", "-D", "side"]);
    fs::write(inside.join("one.txt"), "stashed\n").unwrap();
    git(
        &inside,
        &[
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@localhost",
            "stash",
            "-q",
        ],
    );
    assert_eq!(uncommitted(&ws).unwrap(), [""; 0]);
    assert_eq!(named(), ["their dir"], "in the stash");
    git(&inside, &["stash", "drop", "-q"]);
    assert_eq!(named(), [""; 0]);

    // A release may be under a tag alone.
    git(&theirs, &["checkout", "-q", "--detach"]);
    fs::write(theirs.join("version.txt"), "1\n").unwrap();
    commit_all(&theirs, "release");
    git(&theirs, &["tag", "v1"]);
    git(&inside, &["fetch", "-q", "origin", "tag", "v1"]);
    git(&inside, &["checkout", "-q", "v1"]);
    assert_eq!(named(), [""; 0], "a tag of theirs");

    fs::write(inside.join("deep/new.txt"), "new\n").unwrap();
    commit_all(&inside.join("deep"), "deep inside");
    assert_eq!(named(), ["their dir/deep"]);

    // A look that fails has not found that there is nothing.
    let own = git(&inside, &["rev-parse", "--absolute-git-dir"]);
    fs::remove_file(Path::new(own.trim()).join("HEAD")).unwrap();
    inner(&ws).unwrap_err();
    // Without the git directory, nobody can tell which files are new.
    fs::write(inside.join(".git"), "gitdir: nowhere\n").unwrap();
    let deep = format!("{}/modules/deep", own.trim());
    let kept = only(&deep, OnlyThere::CommitsNotCheckedOut);
    let all = only("their dir", OnlyThere::Everything);
    assert_eq!(inner(&ws).unwrap(), [kept, all].concat());
}

/// A tag is no proof that somebody pushed a commit: it can be a release of
/// theirs or a tag that an agent made. Git's log of the submodule tells, and no
/// date does: a commit has the one that whoever makes it says.
#[test]
fn a_commit_that_has_only_a_tag_is_named_if_it_was_made_there() {
    let fixture = Fixture::new();
    let ws = with_submodule(&fixture);
    let (theirs, inside) = (fixture.dir.join("theirs"), ws.path.join("lib"));
    git(&inside, &["config", "user.name", "T"]);
    git(&inside, &["config", "user.email", "t@localhost"]);
    let start = git(&inside, &["rev-parse", "HEAD"]);
    // Two releases, the second on top of the first.
    for release in ["v1", "v2"] {
        let made = commit_on_no_branch(&theirs, release);
        git(&theirs, &["tag", release, &made]);
        git(&theirs, &["reset", "-q", "--hard", release]);
    }
    git(&theirs, &["reset", "-q", "--hard", start.trim()]);
    git(&inside, &["fetch", "-q", "--tags"]);
    let named = |how: &[&str]| {
        git(&inside, &["checkout", "-q", "--detach", start.trim()]);
        for command in how {
            git(&inside, &command.split(' ').collect::<Vec<_>>());
        }
        let found = inner(&ws).unwrap();
        // Nothing but a tag has it then, wherever the submodule is.
        git(&inside, &["tag", "--force", "last"]);
        git(&inside, &["checkout", "-q", "--detach", start.trim()]);
        let tagged = inner(&ws).unwrap();
        git(&inside, &["tag", "--delete", "last"]);
        let log =
            Path::new(git(&inside, &["rev-parse", "--absolute-git-dir"]).trim()).join("logs/HEAD");
        fs::write(log, "").unwrap();
        (found, tagged)
    };
    let theirs_alone = (vec![], vec![]);
    for how in [
        &["checkout -q v2"][..],
        &["reset -q --hard v2"],
        &["merge -q --ff-only v2"],
        &["rebase -q v2"],
        &["pull -q --ff-only origin tag v2"],
        &["checkout -q v1", "cherry-pick --ff v2"],
    ] {
        assert_eq!(named(how), theirs_alone, "{how:?}");
    }
    let commits = || only("lib", OnlyThere::Commits).to_vec();
    let ours = (commits(), commits());
    for how in [
        &["commit -q --allow-empty --message ours --date 2001-01-01T00:00:00Z"][..],
        &["checkout -q v2", "commit -q --amend --message ours"],
        &["cherry-pick --no-commit v1", "commit -q --message v1"],
        &["cherry-pick -x v1"],
        &["checkout -q v2", "revert --no-edit HEAD"],
        &["merge -q --no-ff --message ours v2"],
        &[
            "commit -q --allow-empty --message ours",
            "rebase -q --empty=keep --force-rebase v2",
        ],
    ] {
        assert_eq!(named(how), ours, "{how:?}");
    }
}

/// Where git keeps no such log, or one that says nothing, a commit with only a
/// tag may be the agent's. Pushed, it is not only there.
#[test]
fn a_commit_that_has_only_a_tag_is_named_where_git_has_no_log() {
    let fixture = Fixture::new();
    let ws = with_submodule(&fixture);
    let inside = ws.path.join("lib");
    let own = git(&inside, &["rev-parse", "--absolute-git-dir"]);
    fs::remove_dir_all(Path::new(own.trim()).join("logs")).unwrap();
    git(&inside, &["config", "core.logAllRefUpdates", "false"]);
    assert_eq!(inner(&ws).unwrap(), [], "nothing has only a tag");
    fs::write(inside.join("new.txt"), "new\n").unwrap();
    commit_all(&inside, "new");
    git(&inside, &["tag", "v1"]);
    assert_eq!(inner(&ws).unwrap(), only("lib", OnlyThere::Commits));
    git(&inside, &["checkout", "-q", "--detach", "HEAD~1"]);
    assert_eq!(inner(&ws).unwrap(), only("lib", OnlyThere::Commits));
    git(&inside, &["push", "-q", "origin", "v1:refs/heads/ours"]);
    assert_eq!(inner(&ws).unwrap(), []);
}

/// A commit of others can name one that is on no branch of its submodule, as
/// after a squash. It is theirs, wherever the submodule is, and not when it was
/// made in this worktree.
#[test]
fn a_commit_that_others_name_is_named_if_it_was_made_there() {
    let fixture = Fixture::new();
    let ws = with_nested_submodules(&fixture);
    let (deep, theirs) = (fixture.dir.join("deep"), fixture.dir.join("theirs"));
    let inside = ws.path.join("lib");
    // A release of `lib` that needs such a commit of `deep`.
    let squashed = commit_on_no_branch(&deep, "squashed");
    git(&theirs.join("deep"), &["fetch", "-q", "origin", &squashed]);
    git(&theirs.join("deep"), &["checkout", "-q", &squashed]);
    commit_all(&theirs, "release");
    git(&inside, &["fetch", "-q", "--no-recurse-submodules"]);
    git(&inside, &["checkout", "-q", "origin/main"]);
    submodule(&inside, &["update"]);
    assert_eq!(git(&inside, &["submodule", "status"])[1..41], squashed);
    assert_eq!(inner(&ws).unwrap(), []);
    submodule(&inside, &["deinit", "deep"]);
    assert_eq!(inner(&ws).unwrap(), [], "git still has it");
    submodule(&inside, &["update", "--init"]);

    // The same of a branch that began with that release, and has a commit of
    // `lib` on top of it.
    let root = fixture.root();
    let push = ["push", "-q", "--no-recurse-submodules", "origin"];
    git(&root.join("lib"), &["pull", "-q", "origin", "main"]);
    git(&root, &["commit", "-q", "-am", "with the release"]);
    let two = fixture.workspace("two");
    submodule(&two.path, &["update", "--init", "--recursive"]);
    let top = two.path.join("lib");
    assert_eq!(git(&top, &["submodule", "status"])[1..41], squashed);
    fs::write(top.join("more.txt"), "more\n").unwrap();
    commit_all(&top, "more");
    git(&top, &[&push[..], &["HEAD:refs/heads/more"]].concat());
    assert_eq!(inner(&two).unwrap(), []);

    // A commit of `deep` that only the worktree has, and a commit of `lib` that
    // needs it, and that somebody pushed.
    fs::write(inside.join("deep/new.txt"), "new\n").unwrap();
    commit_all(&inside.join("deep"), "new");
    commit_all(&inside, "needs new");
    git(&inside, &[&push[..], &["HEAD:refs/heads/ours"]].concat());
    let named = only("lib/deep", OnlyThere::Commits);
    assert_eq!(inner(&ws).unwrap(), named);
    // Theirs by now, as far as `lib` goes.
    for (key, value) in [("user.name", "T"), ("user.email", "t@localhost")] {
        git(&theirs, &["config", key, value]);
    }
    git(&theirs, &["merge", "-q", "--no-ff", "ours"]);
    git(&inside, &["fetch", "-q", "--no-recurse-submodules"]);
    git(&inside, &["checkout", "-q", "origin/main"]);
    assert_eq!(inner(&ws).unwrap(), named);
    git(
        &inside.join("deep"),
        &["push", "-q", "origin", "HEAD:refs/heads/ours"],
    );
    assert_eq!(inner(&ws).unwrap(), []);
}

/// Git keeps a submodule's commits with the worktree, and they go with it, when
/// the submodule is not checked out any more and even when the folder is gone.
#[test]
fn commits_of_a_submodule_that_is_not_checked_out_any_more_are_named() {
    let fixture = Fixture::new();
    let root = fixture.root();
    let deep = beside(&fixture, "deep");
    let theirs = beside(&fixture, "theirs");
    submodule(&theirs, &["add", deep.to_str().unwrap(), "deep"]);
    commit_all(&theirs, "with one of its own");
    for name in ["lib", "some/other"] {
        submodule(&root, &["add", theirs.to_str().unwrap(), name]);
    }
    // One of them at a commit that is on no branch there.
    git(
        &theirs,
        &["config", "uploadpack.allowAnySHA1InWant", "true"],
    );
    let squashed = commit_on_no_branch(&theirs, "squashed");
    git(&root.join("lib"), &["fetch", "-q", "origin", &squashed]);
    git(&root.join("lib"), &["checkout", "-q", &squashed]);
    commit_all(&root, "two submodules");
    let ws = fixture.workspace("one");
    submodule(&ws.path, &["update", "--init", "--recursive"]);

    let own = git(&ws.path, &["rev-parse", "--absolute-git-dir"]);
    let modules = Path::new(own.trim()).join("modules");
    for at in ["some/other/deep", "some/other"] {
        let at = ws.path.join(at);
        fs::write(at.join("new.txt"), "new\n").unwrap();
        git(&at, &["add", "--all"]);
        // A release can have the date of what it was made from.
        let mut commit = Command::new("git");
        commit.args(["-c", "user.name=T", "-c", "user.email=t@localhost"]);
        commit.args(["commit", "-q", "-m", "new"]).current_dir(&at);
        commit.env("GIT_COMMITTER_DATE", "2001-01-01T00:00:00Z");
        assert!(commit.status().unwrap().success());
    }
    let named = || {
        let look = ws.look(LOOK).unwrap();
        assert_eq!(look.uncommitted().unwrap(), [""; 0]);
        look.inner_repositories().unwrap()
    };
    commit_all(&ws.path, "names them");
    let there = |path: &str, has| InnerRepository {
        path: path.to_owned(),
        has,
    };
    let checked_out = [
        there("some/other", OnlyThere::Commits),
        there("some/other/deep", OnlyThere::Commits),
    ];
    assert_eq!(named(), checked_out);
    let kept = ["some/other", "some/other/modules/deep"].map(|at| {
        let path = modules.join(at);
        there(path.to_str().unwrap(), OnlyThere::CommitsNotCheckedOut)
    });
    submodule(&ws.path, &["deinit", "--force", "some/other"]);
    assert_eq!(named(), kept);
    git(&ws.path, &["mv", "lib", "moved"]);
    commit_all(&ws.path, "moved");
    assert_eq!(named(), kept);
    fs::remove_dir_all(&ws.path).unwrap();
    assert_eq!(named(), kept);

    let head_of_each = |to: &str| {
        for inner in &kept {
            let (at, here) = (format!("--git-dir={}", inner.path), "--work-tree=.");
            git(&root, &[&at, here, "update-ref", "--no-deref", "HEAD", to]);
        }
    };
    // What only the branch names is needed. Without that, nobody has it.
    head_of_each("HEAD~1");
    assert_eq!(named(), kept);
    let names_them = git(&root, &["rev-parse", "by/one"]);
    git(&root, &["update-ref", "refs/heads/by/one", "main"]);
    assert_eq!(named(), []);
    head_of_each("HEAD@{1}");
    assert_eq!(named(), kept);
    git(
        &root,
        &["update-ref", "refs/heads/by/one", names_them.trim()],
    );

    // From there, somebody can still push them.
    for inner in &kept {
        let (at, here) = (format!("--git-dir={}", inner.path), "--work-tree=.");
        git(
            &root,
            &[&at, here, "push", "-q", "origin", "HEAD:refs/heads/ours"],
        );
    }
    assert_eq!(named(), []);
    // Where git has nothing for the folder, nothing is left.
    git(&root, &["worktree", "prune"]);
    assert_eq!(named(), []);
}

/// A submodule can have worktrees of its own, and git keeps what somebody
/// commits in one with the submodule.
#[test]
fn commits_in_a_worktree_of_a_submodule_are_named() {
    let fixture = Fixture::new();
    let ws = with_submodule(&fixture);
    let (inside, other) = (ws.path.join("lib"), fixture.dir.join("other"));
    let add = ["worktree", "add", "-q", "--detach"];
    git(&inside, &[&add[..], &[other.to_str().unwrap()]].concat());
    assert_eq!(inner(&ws).unwrap(), []);
    fs::write(other.join("new.txt"), "new\n").unwrap();
    commit_all(&other, "new");
    assert_eq!(inner(&ws).unwrap(), only("lib", OnlyThere::Commits));
    git(&other, &["push", "-q", "origin", "HEAD:refs/heads/ours"]);
    assert_eq!(inner(&ws).unwrap(), []);
}

/// Of a repository that is no submodule, the worktree's commits have an id
/// that nobody can fetch.
#[test]
fn a_repository_that_is_no_submodule_is_named_until_its_files_are_committed() {
    let fixture = Fixture::new();
    let ws = fixture.workspace("one");
    let app = ws.path.join("new app");
    fs::create_dir(&app).unwrap();
    git(&app, &["init", "-q"]);
    fs::write(app.join("main.txt"), "work\n").unwrap();
    commit_all(&app, "work");
    git(&app, &["tag", "v1"]);
    assert_eq!(uncommitted(&ws).unwrap(), ["new app/"]);
    ws.snapshot("the app").unwrap().unwrap();
    let named = only("new app", OnlyThere::Everything);
    assert_eq!(uncommitted(&ws).unwrap(), [""; 0]);
    assert_eq!(inner(&ws).unwrap(), named);

    // To git the folder is then one that nobody checked out.
    fs::remove_dir_all(app.join(".git")).unwrap();
    for dot in ["gitdir: nowhere\n", "junk", ""] {
        fs::write(app.join(".git"), dot).unwrap();
        assert_eq!(uncommitted(&ws).unwrap(), [""; 0], "{dot}");
        assert_eq!(inner(&ws).unwrap(), named, "{dot}");
    }
    fs::remove_file(app.join(".git")).unwrap();
    assert_eq!(uncommitted(&ws).unwrap(), [""; 0]);
    assert_eq!(inner(&ws).unwrap(), named);
    git(&ws.path, &["rm", "-q", "--cached", "new app"]);
    ws.snapshot("its files").unwrap().unwrap();
    assert_eq!(inner(&ws).unwrap(), []);
    assert_eq!(git(&ws.path, &["show", "HEAD:new app/main.txt"]), "work\n");
}

/// An index may name one folder many times and lead out of the worktree, by a
/// conflict, a link that somebody put there or an agent's own hand. A look
/// goes into what lies in the worktree, and into each repository once.
#[cfg(unix)]
#[test]
fn a_look_for_inner_repositories_goes_into_each_of_the_worktree_once() {
    let fixture = Fixture::new();
    let ws = with_submodule(&fixture);
    let theirs = fixture.dir.join("theirs");
    let inside = ws.path.join("lib");
    fs::write(inside.join("new.txt"), "new\n").unwrap();
    let named = only("lib", OnlyThere::Changes);

    let head = git(&inside, &["rev-parse", "HEAD"]);
    let sides = [1, 2, 3].map(|side| format!("160000 {} {side}\tlib\n", head.trim()));
    let mut conflict = Command::new("git")
        .args(["update-index", "--index-info"])
        .current_dir(&ws.path)
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let none = format!("0 {} 0\tlib\n", "0".repeat(40));
    let mut to = conflict.stdin.take().unwrap();
    std::io::Write::write_all(&mut to, (none + &sides.concat()).as_bytes()).unwrap();
    drop(to);
    assert!(conflict.wait().unwrap().success());
    assert!(git(&ws.path, &["status", "--porcelain"]).contains("UU lib"));
    assert_eq!(inner(&ws).unwrap(), named);

    // Somebody's own checkout stays when the worktree goes.
    fs::write(theirs.join("new.txt"), "new\n").unwrap();
    fs::remove_dir_all(&inside).unwrap();
    std::os::unix::fs::symlink(&theirs, &inside).unwrap();
    assert_eq!(inner(&ws).unwrap(), []);
}

/// The file that says which repositories are submodules need not be there: a
/// sparse checkout can leave it out, and somebody can delete it.
#[test]
fn a_submodule_is_one_without_the_file_that_says_so() {
    let fixture = Fixture::new();
    let ws = with_submodule(&fixture);
    git(&ws.path, &["sparse-checkout", "set", "--no-cone", "/lib/"]);
    assert!(!ws.path.join(".gitmodules").exists());
    assert_eq!(uncommitted(&ws).unwrap(), [""; 0]);
    assert_eq!(inner(&ws).unwrap(), []);
    fs::write(ws.path.join("lib/new.txt"), "new\n").unwrap();
    assert_eq!(inner(&ws).unwrap(), only("lib", OnlyThere::Changes));
    // To git it is none when neither the folder nor the index has the file.
    git(
        &ws.path,
        &["rm", "-q", "--sparse", "--cached", ".gitmodules"],
    );
    assert_eq!(inner(&ws).unwrap(), only("lib", OnlyThere::Everything));
}

/// Git lists every file there is, and one may have any name, as may the folder
/// of a submodule.
#[cfg(target_os = "linux")] // Not every file system takes the name (APFS does not).
#[test]
fn a_look_for_inner_repositories_passes_a_name_that_is_not_utf8() {
    use std::os::unix::ffi::OsStrExt as _;
    let fixture = Fixture::new();
    let root = fixture.root();
    let [odd, odder] = [b"caf\xe9", b"\xe9caf"].map(|name| std::ffi::OsStr::from_bytes(name));
    fs::write(root.join(odd), "x\n").unwrap();
    let theirs = beside(&fixture, "theirs");
    submodule(&root, &["add", theirs.to_str().unwrap(), "lib"]);
    commit_all(&root, "an odd name");
    let mut moves = Command::new("git");
    let moved = moves.args(["mv", "lib"]).arg(odder).current_dir(&root);
    assert!(moved.status().unwrap().success());
    commit_all(&root, "an odd name of a submodule");
    let ws = fixture.workspace("one");
    submodule(&ws.path, &["update", "--init"]);
    assert!(ws.path.join(odd).exists());
    assert_eq!(uncommitted(&ws).unwrap(), [""; 0]);
    assert_eq!(inner(&ws).unwrap(), []);
    fs::write(ws.path.join(odder).join("new.txt"), "new\n").unwrap();
    assert_eq!(inner(&ws).unwrap(), only("\u{fffd}caf", OnlyThere::Changes));
    commit_all(&ws.path.join(odder), "new");
    assert_eq!(inner(&ws).unwrap(), only("\u{fffd}caf", OnlyThere::Commits));
    assert_eq!(uncommitted(&ws).unwrap(), ["\u{fffd}caf"]);
}

/// What was put there for the agent's use is not work, whether git ignores
/// it or not; a file that only the index still has is.
#[test]
fn uncommitted_names_work_and_not_what_was_put_there() {
    let fixture = Fixture::new();
    let copied = ["env", "x.log", "gone"].map(str::to_owned);
    let ws = fixture.workspace("one").excluding(copied);
    fs::create_dir(ws.path.join("env")).unwrap();
    for file in ["env/new", "x.log", "y.log"] {
        fs::write(ws.path.join(file), "theirs\n").unwrap();
    }
    assert_eq!(uncommitted(&ws).unwrap(), [""; 0]);
    fs::write(ws.path.join("staged.txt"), "staged\n").unwrap();
    git(&ws.path, &["add", "staged.txt"]);
    fs::remove_file(ws.path.join("staged.txt")).unwrap();
    assert_eq!(uncommitted(&ws).unwrap(), ["staged.txt"]);
    fs::write(ws.path.join("a.txt"), "changed\n").unwrap();
    git(&ws.path, &["branch", "-q", "--set-upstream-to=main"]);
    assert_eq!(uncommitted(&ws).unwrap(), ["a.txt", "staged.txt"]);
}

#[test]
fn integrate_success_into_unchecked_out_target() {
    let fixture = Fixture::new();
    git(&fixture.root(), &["branch", "release"]);
    let expected = fixture.head("release");
    let candidate = fixture.candidate("feature", "feature.txt", "feature\n");

    let check = sh(
        "test -f feature.txt && echo check-ok",
        Duration::from_secs(30),
    );
    let done = fixture
        .repo
        .integrate(&candidate, "release", &expected, Some(&check))
        .unwrap();
    assert_eq!(done.target, "release");
    assert_eq!(done.previous, expected);
    assert_eq!(fixture.head("release"), done.merged);
    assert_eq!(fixture.head("release^1"), expected);
    assert_eq!(fixture.head("release^2"), candidate.head);
    assert!(done.check_output_tail.unwrap().contains("check-ok"));
    assert!(done.stale_checkouts.is_empty());
    // main is untouched and the user's tree still clean.
    assert_eq!(fixture.head("main"), expected);
    assert_eq!(git(&fixture.root(), &["status", "--porcelain"]), "");
    fixture.assert_no_integration_worktrees();
}

#[test]
fn integrate_updates_clean_checked_out_target() {
    let fixture = Fixture::new();
    let expected = fixture.head("main");
    let candidate = fixture.candidate("feature", "feature.txt", "feature\n");
    let done = fixture
        .repo
        .integrate(&candidate, "main", &expected, None)
        .unwrap();
    assert_eq!(done.check_output_tail, None);
    assert!(done.stale_checkouts.is_empty());
    assert_eq!(fixture.head("HEAD"), done.merged);
    assert_eq!(
        fs::read_to_string(fixture.root().join("feature.txt")).unwrap(),
        "feature\n"
    );
    assert_eq!(git(&fixture.root(), &["status", "--porcelain"]), "");
    fixture.assert_no_integration_worktrees();

    // The same candidate cannot be promoted twice.
    assert!(matches!(
        fixture
            .repo
            .integrate(&candidate, "main", &done.merged, None),
        Err(IntegrationError::AlreadyIntegrated)
    ));
    fixture.assert_no_integration_worktrees();
}

/// A person can have git go into submodules by itself. Where one lacks the
/// commit to go to, git then moves no file at all, and what follows the branch
/// is everything but the submodule.
#[test]
fn a_checkout_follows_its_branch_where_a_submodule_lacks_its_commit() {
    let fixture = Fixture::new();
    let ws = with_submodule(&fixture);
    let root = fixture.root();
    git(&root, &["config", "submodule.recurse", "true"]);
    let promote = |message: &str| {
        let candidate = ws.snapshot(message).unwrap().unwrap();
        let expected = fixture.head("main");
        let done = fixture.repo.integrate(&candidate, "main", &expected, None);
        assert!(done.unwrap().stale_checkouts.is_empty());
        git(&root, &["status", "--porcelain"])
    };
    let inside = ws.path.join("lib");
    fs::write(inside.join("new.txt"), "new\n").unwrap();
    commit_all(&inside, "new");
    git(&inside, &["push", "-q", "origin", "HEAD:refs/heads/ours"]);
    fs::write(ws.path.join("a.txt"), "changed\n").unwrap();
    assert_eq!(promote("needs new"), " M lib\n");
    let text = fs::read_to_string(root.join("a.txt")).unwrap();
    assert_eq!(text, "changed\n");

    // With the commit there, git moves the submodule too.
    submodule(&root, &["update"]);
    assert_eq!(git(&root, &["status", "--porcelain"]), "");
    git(&root.join("lib"), &["fetch", "-q", "origin", "main"]);
    git(&inside, &["checkout", "-q", "--detach", "HEAD~1"]);
    assert_eq!(promote("needs the first"), "");
    assert!(!root.join("lib/new.txt").exists());
}

#[test]
fn check_failure_leaves_target_untouched() {
    let fixture = Fixture::new();
    let expected = fixture.head("main");
    let candidate = fixture.candidate("bad", "feature.txt", "feature\n");
    let check = sh("echo boom; echo err >&2; exit 3", Duration::from_secs(30));
    match fixture
        .repo
        .integrate(&candidate, "main", &expected, Some(&check))
    {
        Err(IntegrationError::CheckFailed {
            status,
            output_tail,
        }) => {
            assert_eq!(status.code(), Some(3));
            assert!(output_tail.contains("boom") && output_tail.contains("err"));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(fixture.head("main"), expected);
    assert!(!fixture.root().join("feature.txt").exists());
    fixture.assert_no_integration_worktrees();

    let missing = Check {
        argv: vec!["branchyard-no-such-program".into()],
        timeout: Duration::from_secs(5),
    };
    assert!(matches!(
        fixture
            .repo
            .integrate(&candidate, "main", &expected, Some(&missing)),
        Err(IntegrationError::CheckNotStarted(_))
    ));
    assert_eq!(fixture.head("main"), expected);
    fixture.assert_no_integration_worktrees();
}

#[test]
fn check_output_tail_is_bounded() {
    let fixture = Fixture::new();
    let expected = fixture.head("main");
    let candidate = fixture.candidate("loud", "feature.txt", "feature\n");
    let check = sh(
        "i=0; while [ $i -lt 2000 ]; do echo line-$i; i=$((i+1)); done; echo last; exit 1",
        Duration::from_secs(30),
    );
    match fixture
        .repo
        .integrate(&candidate, "main", &expected, Some(&check))
    {
        Err(IntegrationError::CheckFailed { output_tail, .. }) => {
            assert!(output_tail.len() <= branchyard_workspace::OUTPUT_TAIL_BYTES);
            assert!(output_tail.ends_with("last\n"));
            assert!(!output_tail.contains("line-0\n"));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn check_timeout_kills_process_group() {
    let fixture = Fixture::new();
    let expected = fixture.head("main");
    let candidate = fixture.candidate("slow", "feature.txt", "feature\n");
    // The background sleep holds the output pipe; it must be killed too.
    // The timeout has to outlast the shell's start, which must have printed
    // `started` before the clock runs out (300 ms did not on a loaded
    // runner): 3 s leaves the margin of an instrumented, busy machine, and
    // the check is still cut at the timeout, not at the 30 s of its sleeps.
    let timeout = wait::scaled(Duration::from_secs(3));
    let check = sh("echo started; sleep 30 & sleep 30", timeout);
    let started = Instant::now();
    match fixture
        .repo
        .integrate(&candidate, "main", &expected, Some(&check))
    {
        Err(IntegrationError::CheckTimedOut {
            timeout: reported,
            output_tail,
        }) => {
            assert_eq!(reported, timeout);
            assert!(output_tail.contains("started"));
        }
        other => panic!("{other:?}"),
    }
    // The kill is prompt: well under the 30 s the sleeps would take.
    assert!(started.elapsed() < timeout + wait::scaled(Duration::from_secs(10)));
    assert_eq!(fixture.head("main"), expected);
    fixture.assert_no_integration_worktrees();
}

/// A `by check` whose caller was killed kept its check running for its
/// whole timeout. A check nobody waits for any more is killed, its
/// process group with it, long before its timeout.
#[test]
fn an_abandoned_check_kills_its_process_group() {
    let fixture = Fixture::new();
    let main = fixture.head("main");
    let candidate = fixture.candidate("slow", "feature.txt", "feature\n");
    let pid = fixture.dir.join("abandoned-check.pid");
    let check = sh(
        &format!("sleep 30 & echo $! > '{}'; sleep 30", pid.display()),
        Duration::from_secs(60),
    );
    let name: BranchName = "slow".parse().unwrap();
    let merged = fixture
        .repo
        .merged_worktree(&name, &candidate.head, "main", &main)
        .unwrap();
    let started = Instant::now();
    let abandoned = || pid.exists() && started.elapsed() > Duration::from_millis(200);
    assert!(matches!(
        merged.check_until(&check, &abandoned),
        Err(IntegrationError::CheckAbandoned)
    ));
    assert!(started.elapsed() < Duration::from_secs(10));
    // The background sleep, in the check's group, was killed too.
    let background = fs::read_to_string(&pid).unwrap();
    wait::gone(background.trim().parse::<u32>().unwrap());
    drop(merged);
    fs::remove_file(&pid).unwrap();
    fixture.assert_no_integration_worktrees();
}

#[test]
fn conflict_returns_files_and_aborts_cleanly() {
    let fixture = Fixture::new();
    let candidate = fixture.candidate("clash", "a.txt", "one\nchild\nthree\n");
    fs::write(fixture.root().join("other.txt"), "x\n").unwrap();
    let expected = fixture.commit_on_main("a.txt", "one\nparent\nthree\n");
    match fixture.repo.integrate(&candidate, "main", &expected, None) {
        Err(IntegrationError::Conflict { files }) => assert_eq!(files, ["a.txt"]),
        other => panic!("{other:?}"),
    }
    assert_eq!(fixture.head("main"), expected);
    assert_eq!(
        fs::read_to_string(fixture.root().join("a.txt")).unwrap(),
        "one\nparent\nthree\n"
    );
    // Untracked user files are not disturbed.
    assert!(fixture.root().join("other.txt").exists());
    assert_eq!(
        git(&fixture.root(), &["status", "--porcelain"]),
        "?? other.txt\n"
    );
    fixture.assert_no_integration_worktrees();
}

/// The battery's calc4 and recovery scenarios: siblings that share one
/// test suite cannot pass it one at a time, so each `integrate` alone is
/// refused; `integrate_many` merges them all in one worktree, checks the
/// result once and moves the target once.
#[test]
fn integrate_many_checks_the_combined_merge_once() {
    let fixture = Fixture::new();
    git(&fixture.root(), &["branch", "parent"]);
    let expected = fixture.head("parent");
    let a = fixture.candidate("a", "a-part.txt", "a\n");
    let b = fixture.candidate("b", "b-part.txt", "b\n");
    let counter = fixture.dir.join("checks-run");
    let suite = sh(
        &format!(
            "echo run >> '{}'; test -f a-part.txt && test -f b-part.txt && echo suite-ok",
            counter.display()
        ),
        Duration::from_secs(30),
    );
    for alone in [&a, &b] {
        assert!(matches!(
            fixture
                .repo
                .integrate(alone, "parent", &expected, Some(&suite)),
            Err(IntegrationError::CheckFailed { .. })
        ));
    }
    assert_eq!(fixture.head("parent"), expected);
    fs::remove_file(&counter).unwrap();

    let done = fixture
        .repo
        .integrate_many(&[a.clone(), b.clone()], "parent", &expected, &[suite])
        .unwrap();
    assert_eq!(done.previous, expected);
    assert_eq!(fixture.head("parent"), done.merged);
    assert_eq!(fs::read_to_string(&counter).unwrap(), "run\n", "one check");
    assert!(done.check_output_tails[0].contains("suite-ok"));
    // One merge commit per candidate, in order, on the target's line.
    assert_eq!(fixture.head("parent^1^1"), expected);
    assert_eq!(fixture.head("parent^1^2"), a.head);
    assert_eq!(fixture.head("parent^2"), b.head);
    let branches: Vec<&str> = done.candidates.iter().map(|c| c.branch.as_str()).collect();
    assert_eq!(branches, ["by/a", "by/b"]);
    assert!(done.candidates.iter().all(|c| c.merge.is_some()));
    // Merges stack: the second is made onto the first, not the old target.
    assert_eq!(done.candidates[0].onto, expected);
    assert_eq!(done.candidates[1].onto, fixture.head("parent^1"));
    assert_eq!(done.candidates[1].merge.as_ref(), Some(&done.merged));
    // The merge that brought each in.
    assert_eq!(
        fixture.repo.brought_in_by(&a.head, "parent").unwrap(),
        Some(fixture.head("parent^1"))
    );
    assert_eq!(
        fixture.repo.brought_in_by(&b.head, "parent").unwrap(),
        Some(done.merged.clone())
    );
    assert_eq!(fixture.repo.brought_in_by(&b.head, "main").unwrap(), None);
    fixture.assert_no_integration_worktrees();

    // Again: everything is contained, nothing moves, and it is not an error.
    let again = fixture
        .repo
        .integrate_many(&[a, b], "parent", &done.merged, &[])
        .unwrap();
    assert_eq!(again.merged, done.merged);
    assert!(again.candidates.iter().all(|c| c.merge.is_none()));
    fixture.assert_no_integration_worktrees();
}

#[test]
fn integrate_many_names_the_candidate_that_conflicts_and_moves_nothing() {
    let fixture = Fixture::new();
    let expected = fixture.head("main");
    let first = fixture.candidate("first", "first.txt", "1\n");
    let left = fixture.candidate("left", "a.txt", "one\nleft\nthree\n");
    let right = fixture.candidate("right", "a.txt", "one\nright\nthree\n");
    match fixture
        .repo
        .integrate_many(&[first, left, right], "main", &expected, &[])
    {
        Err(IntegrationError::ConflictWith {
            candidate,
            merged,
            files,
        }) => {
            assert_eq!(candidate, "by/right");
            assert_eq!(merged, ["by/first", "by/left"]);
            assert_eq!(files, ["a.txt"]);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(fixture.head("main"), expected);
    assert_eq!(git(&fixture.root(), &["status", "--porcelain"]), "");
    fixture.assert_no_integration_worktrees();
}

/// In steps, a candidate that conflicts is left out and the others go on as
/// if it was never tried: its half-made merge is not in the check's worktree
/// nor on the target.
#[test]
fn a_candidate_that_conflicts_does_not_keep_the_others_out() {
    let fixture = Fixture::new();
    let expected = fixture.head("main");
    let left = fixture.candidate("left", "a.txt", "one\nleft\nthree\n");
    let right = fixture.candidate("right", "a.txt", "one\nright\nthree\n");
    let last = fixture.candidate("last", "last.txt", "1\n");
    let mut staged = fixture.repo.stage("main", &expected).unwrap();
    assert!(!staged.moves().unwrap(), "nothing is merged yet");
    staged.merge(&left).unwrap();
    let with_left = staged.merged().clone();
    match staged.merge(&right) {
        Err(IntegrationError::ConflictWith {
            candidate,
            merged,
            files,
        }) => {
            assert_eq!(candidate, "by/right");
            assert_eq!(merged, ["by/left"]);
            assert_eq!(files, ["a.txt"]);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(staged.merged(), &with_left);
    staged.merge(&last).unwrap();
    // One that is in already is no error and makes no commit.
    staged.merge(&left).unwrap();
    let merges: Vec<(&str, bool)> = staged
        .candidates()
        .iter()
        .map(|c| (c.branch.as_str(), c.merge.is_some()))
        .collect();
    assert_eq!(
        merges,
        [("by/left", true), ("by/last", true), ("by/left", false)]
    );
    assert!(staged.moves().unwrap());
    let clean = sh(
        "grep -q left a.txt && test -f last.txt && test -z \"$(git status --porcelain)\"",
        Duration::from_secs(30),
    );
    staged.check(&[clean]).unwrap();
    // The target moves with the promotion and not before it.
    assert_eq!(fixture.head("main"), expected);
    assert_eq!(staged.promote("test").unwrap(), [] as [PathBuf; 0]);
    let merged = staged.merged().clone();
    drop(staged);
    assert_eq!(fixture.head("main"), merged);
    let text = fs::read_to_string(fixture.root().join("a.txt")).unwrap();
    assert_eq!(text, "one\nleft\nthree\n");
    assert!(fixture.root().join("last.txt").exists());
    assert_eq!(
        fixture.repo.brought_in_by(&right.head, "main").unwrap(),
        None
    );
    fixture.assert_no_integration_worktrees();

    // Given up before its promotion, it leaves nothing.
    let mut staged = fixture.repo.stage("main", &merged).unwrap();
    let other = fixture.candidate("other", "other.txt", "1\n");
    staged.merge(&other).unwrap();
    drop(staged);
    assert_eq!(fixture.head("main"), merged);
    fixture.assert_no_integration_worktrees();
}

/// Some failed merges git cannot undo: here one candidate made a file of the
/// directory in which the next one changed a file. Nothing of that next one is
/// where the check runs, and those after it merge.
#[test]
fn a_conflict_that_git_cannot_undo_leaves_nothing_for_the_check() {
    let fixture = Fixture::new();
    fs::create_dir(fixture.root().join("conf")).unwrap();
    let expected = fixture.commit_on_main("conf/x", "1\n");
    git(&fixture.root(), &["branch", "parent"]);
    let flat = fixture.workspace("flat");
    fs::remove_dir_all(flat.path.join("conf")).unwrap();
    fs::write(flat.path.join("conf"), "x = 1\n").unwrap();
    let flat = flat.snapshot("flat").unwrap().unwrap();
    let deep = fixture.workspace("deep");
    fs::write(deep.path.join("conf/x"), "2\n").unwrap();
    fs::write(deep.path.join("deep.txt"), "2\n").unwrap();
    let deep = deep.snapshot("deep").unwrap().unwrap();
    let last = fixture.candidate("last", "last.txt", "1\n");

    let mut staged = fixture.repo.stage("parent", &expected).unwrap();
    staged.merge(&flat).unwrap();
    match staged.merge(&deep) {
        Err(IntegrationError::ConflictWith {
            candidate, merged, ..
        }) => {
            assert_eq!(candidate, "by/deep");
            assert_eq!(merged, ["by/flat"]);
        }
        other => panic!("{other:?}"),
    }
    staged.merge(&last).unwrap();
    assert_only_what_is_promoted(&fixture, staged, "parent", &["conf", "last.txt"]);
}

/// A merge may die while it writes its files, as where git's large-file
/// storage has lost one of them: git then has no merge to undo.
#[test]
fn a_merge_that_dies_half_way_leaves_nothing_for_the_check() {
    let fixture = Fixture::new();
    let root = fixture.root();
    git(&root, &["config", "filter.big.clean", "cat"]);
    git(&root, &["config", "filter.big.smudge", "grep -v lost"]);
    git(&root, &["config", "filter.big.required", "true"]);
    let expected = fixture.commit_on_main(".gitattributes", "*.big filter=big\n");
    let first = fixture.candidate("first", "first.txt", "1\n");
    let lost = fixture.workspace("lost");
    fs::write(lost.path.join("a.txt"), "changed\n").unwrap();
    fs::write(lost.path.join("b.txt"), "added\n").unwrap();
    fs::write(lost.path.join("m.big"), "lost\n").unwrap();
    let lost = lost.snapshot("lost").unwrap().unwrap();
    let last = fixture.candidate("last", "last.txt", "1\n");

    let mut staged = fixture.repo.stage("main", &expected).unwrap();
    staged.merge(&first).unwrap();
    assert!(matches!(
        staged.merge(&lost),
        Err(IntegrationError::Git(GitError::Failed { .. }))
    ));
    staged.merge(&last).unwrap();
    assert_only_what_is_promoted(&fixture, staged, "main", &["first.txt", "last.txt"]);

    // The one that failed last: the check still runs, on the others' work.
    let expected = fixture.head("main");
    let next = fixture.candidate("next", "next.txt", "1\n");
    let mut staged = fixture.repo.stage("main", &expected).unwrap();
    staged.merge(&next).unwrap();
    staged.merge(&lost).unwrap_err();
    assert_only_what_is_promoted(&fixture, staged, "main", &["next.txt"]);
}

/// The check that decides on `staged` runs, where `there` are files and git
/// sees nothing but the commit to promote; and it can be promoted.
fn assert_only_what_is_promoted(
    fixture: &Fixture,
    mut staged: Staged<'_>,
    target: &str,
    there: &[&str],
) {
    let commit = staged.merged().clone();
    let files: String = there
        .iter()
        .map(|file| format!("test -f {file} && "))
        .collect();
    let clean = sh(
        &format!(
            "{files}test -z \"$(git status --porcelain --ignored)\" && \
             test \"$(git rev-parse HEAD)\" = {commit} && echo it-ran"
        ),
        Duration::from_secs(30),
    );
    let ran = staged.check(&[clean]).unwrap();
    assert!(ran[0].contains("it-ran"), "{ran:?}");
    assert!(staged.moves().unwrap());
    staged.promote("test").unwrap();
    drop(staged);
    assert_eq!(fixture.head(target), commit);
    fixture.assert_no_integration_worktrees();
}

/// The conflict3 and depth2 scenarios: a child that merged its sibling's
/// branch already carries it; the sibling is then contained, not refused.
#[test]
fn integrate_many_skips_a_candidate_an_earlier_one_brought_in() {
    let fixture = Fixture::new();
    let expected = fixture.head("main");
    let bounds = fixture.candidate("bounds", "bounds.txt", "b\n");
    let words = fixture.workspace("words");
    git(&words.path, &["merge", "-q", "--no-edit", "by/bounds"]);
    fs::write(words.path.join("words.txt"), "w\n").unwrap();
    let words = words.snapshot("words").unwrap().unwrap();
    let done = fixture
        .repo
        .integrate_many(&[words.clone(), bounds.clone()], "main", &expected, &[])
        .unwrap();
    assert!(done.candidates[0].merge.is_some());
    assert_eq!(done.candidates[1].merge, None, "brought in by words");
    assert_eq!(fixture.head("main^2"), words.head);
    assert_eq!(
        fixture.repo.brought_in_by(&bounds.head, "main").unwrap(),
        Some(done.merged)
    );
}

/// A check that fails on the combined merge refuses all of them: the
/// target stays, the checks after it never run, and the temporary
/// worktree is gone.
#[test]
fn integrate_many_refuses_a_failed_combined_check_and_cleans_up() {
    let fixture = Fixture::new();
    let expected = fixture.head("main");
    let a = fixture.candidate("a", "a-part.txt", "a\n");
    let b = fixture.candidate("b", "b-part.txt", "b\n");
    let ran = fixture.dir.join("second-ran");
    let passing = sh("true", Duration::from_secs(30));
    let failing = sh("echo suite-broken; exit 3", Duration::from_secs(30));
    let second = sh(
        &format!("touch '{}'", ran.display()),
        Duration::from_secs(30),
    );
    match fixture
        .repo
        .integrate_many(&[a, b], "main", &expected, &[passing, failing, second])
    {
        Err(IntegrationError::CheckStopped { index, error }) => {
            assert_eq!(index, 1, "the failed check is named by its place");
            match *error {
                IntegrationError::CheckFailed {
                    status,
                    output_tail,
                } => {
                    assert_eq!(status.code(), Some(3));
                    assert!(output_tail.contains("suite-broken"), "{output_tail}");
                }
                other => panic!("{other:?}"),
            }
        }
        other => panic!("{other:?}"),
    }
    assert!(!ran.exists(), "a check after the failed one ran");
    assert_eq!(fixture.head("main"), expected);
    assert_eq!(git(&fixture.root(), &["status", "--porcelain"]), "");
    fixture.assert_no_integration_worktrees();
}

/// A check that runs past its timeout, or cannot start, refuses the
/// integration like a failed one.
#[test]
fn integrate_many_refuses_a_check_that_times_out_or_cannot_start() {
    let fixture = Fixture::new();
    let expected = fixture.head("main");
    let a = fixture.candidate("a", "a-part.txt", "a\n");
    let slow = sh("sleep 30", Duration::from_millis(200));
    assert!(matches!(
        fixture
            .repo
            .integrate_many(std::slice::from_ref(&a), "main", &expected, &[slow]),
        Err(IntegrationError::CheckStopped { index: 0, error })
            if matches!(*error, IntegrationError::CheckTimedOut { .. })
    ));
    let missing = Check {
        argv: vec!["/nonexistent/branchyard-check".into()],
        timeout: Duration::from_secs(30),
    };
    assert!(matches!(
        fixture
            .repo
            .integrate_many(&[a], "main", &expected, &[missing]),
        Err(IntegrationError::CheckStopped { index: 0, error })
            if matches!(*error, IntegrationError::CheckNotStarted(_))
    ));
    assert_eq!(fixture.head("main"), expected);
    fixture.assert_no_integration_worktrees();
}

/// Refusals before anything merges: a target that moved, an expected
/// commit that is not one, a forged candidate, a dirty checkout. None
/// moves the target or leaves a worktree.
#[test]
fn integrate_many_refuses_bad_inputs_before_merging() {
    let fixture = Fixture::new();
    let old = fixture.head("main");
    let a = fixture.candidate("a", "a-part.txt", "a\n");
    let moved = fixture.commit_on_main("b.txt", "b\n");
    match fixture
        .repo
        .integrate_many(std::slice::from_ref(&a), "main", &old, &[])
    {
        Err(IntegrationError::TargetMoved { expected, actual }) => {
            assert_eq!((expected, actual), (old.clone(), Some(moved.clone())));
        }
        other => panic!("{other:?}"),
    }
    assert!(matches!(
        fixture.repo.integrate_many(
            std::slice::from_ref(&a),
            "main",
            &Commit("main".into()),
            &[]
        ),
        Err(IntegrationError::Git(GitError::InvalidRevision(_)))
    ));
    let mut forged = a.clone();
    forged.head = Commit("f".repeat(40));
    assert!(matches!(
        fixture
            .repo
            .integrate_many(&[a.clone(), forged], "main", &moved, &[]),
        Err(IntegrationError::InvalidCandidate(_))
    ));
    fs::write(fixture.root().join("a.txt"), "local edit\n").unwrap();
    match fixture.repo.integrate_many(&[a], "main", &moved, &[]) {
        Err(IntegrationError::DirtyTarget { worktree }) => assert_eq!(worktree, fixture.root()),
        other => panic!("{other:?}"),
    }
    assert_eq!(fixture.head("main"), moved);
    fixture.assert_no_integration_worktrees();
}

/// Nothing to merge is not an error: no candidates, or a candidate named
/// twice, whose second merge the first already made.
#[test]
fn integrate_many_takes_no_candidates_and_a_repeated_one() {
    let fixture = Fixture::new();
    let expected = fixture.head("main");
    let none = fixture
        .repo
        .integrate_many(&[], "main", &expected, &[])
        .unwrap();
    assert_eq!(none.merged, expected);
    assert!(none.candidates.is_empty() && none.check_output_tails.is_empty());

    let a = fixture.candidate("a", "a-part.txt", "a\n");
    let twice = fixture
        .repo
        .integrate_many(&[a.clone(), a.clone()], "main", &expected, &[])
        .unwrap();
    assert_eq!(fixture.head("main"), twice.merged);
    assert_eq!(twice.candidates[0].merge.as_ref(), Some(&twice.merged));
    assert_eq!(
        twice.candidates[1].merge, None,
        "the first merge brought it in"
    );
    assert_eq!(twice.candidates[1].onto, twice.merged);
    fixture.assert_no_integration_worktrees();
}

/// The target moved while the combined check ran: the compare-and-swap
/// loses, the concurrent commit stays, and nothing is left behind.
#[test]
fn integrate_many_loses_the_swap_to_a_concurrent_commit() {
    let fixture = Fixture::new();
    let expected = fixture.head("main");
    let a = fixture.candidate("a", "a-part.txt", "a\n");
    let b = fixture.candidate("b", "b-part.txt", "b\n");
    let check = sh(
        &format!(
            "git -C '{}' commit -q --allow-empty -m concurrent",
            fixture.root().display()
        ),
        Duration::from_secs(30),
    );
    match fixture
        .repo
        .integrate_many(&[a, b], "main", &expected, &[check])
    {
        Err(IntegrationError::TargetMoved {
            expected: e,
            actual,
        }) => {
            assert_eq!(e, expected);
            assert_eq!(actual, Some(fixture.head("main")));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(fixture.head("main^"), expected);
    assert!(!fixture.root().join("a-part.txt").exists());
    fixture.assert_no_integration_worktrees();
}

/// A candidate the target already contains is recorded without a merge,
/// in its place among the others, and the next one merges onto the
/// target as it was.
#[test]
fn integrate_many_passes_over_a_candidate_the_target_contains() {
    let fixture = Fixture::new();
    let start = fixture.head("main");
    let old = fixture.candidate("old", "old.txt", "o\n");
    let first = fixture.repo.integrate(&old, "main", &start, None).unwrap();
    let new = fixture.candidate("new", "new.txt", "n\n");
    let done = fixture
        .repo
        .integrate_many(&[old.clone(), new], "main", &first.merged, &[])
        .unwrap();
    assert_eq!(done.candidates[0].merge, None);
    assert_eq!(done.candidates[0].onto, first.merged);
    assert_eq!(done.candidates[1].onto, first.merged);
    assert_eq!(done.candidates[1].merge.as_ref(), Some(&done.merged));
    assert_eq!(fixture.head("main^1"), first.merged);
    fixture.assert_no_integration_worktrees();
}

/// `check_commit` runs a check on one commit and says how it went:
/// passed, failed or timed out, leaving no worktree.
#[test]
fn check_commit_reports_each_outcome() {
    let fixture = Fixture::new();
    let head = fixture.head("main");
    let run = |script: &str, timeout| fixture.repo.check_commit(&head, &sh(script, timeout));
    assert!(matches!(
        run("test -f a.txt && echo here", Duration::from_secs(30)).unwrap(),
        CheckResult::Passed { output_tail } if output_tail.contains("here")
    ));
    assert!(matches!(
        run("echo broken; exit 1", Duration::from_secs(30)).unwrap(),
        CheckResult::Failed { output_tail } if output_tail.contains("broken")
    ));
    assert!(matches!(
        run("sleep 30", Duration::from_millis(200)).unwrap(),
        CheckResult::TimedOut { .. }
    ));
    let empty = Check {
        argv: Vec::new(),
        timeout: Duration::from_secs(30),
    };
    assert!(matches!(
        fixture.repo.check_commit(&head, &empty),
        Err(GitError::Io(e)) if e.to_string().contains("argv is empty")
    ));
    fixture.assert_no_integration_worktrees();
}

/// Whichever way git keeps the branch, and from any of its worktrees.
#[test]
fn branch_head_is_where_git_has_the_branch() {
    let fixture = Fixture::new();
    let root = fixture.root();
    let until = Instant::now() + LOOK;
    let head = |branch: &str| fixture.repo.branch_head(branch, until).unwrap();
    let at = fixture.head("main");
    let main = Some(at.clone());
    assert_eq!(head("main"), main);
    let one = Some(fixture.candidate("one", "one.txt", "1\n").head);
    assert_ne!(one, main);
    assert_eq!(head("by/one"), one);
    let linked = Repository::open(&fixture.dir.join("one")).unwrap();
    assert_eq!(linked.branch_head("by/one", until).unwrap(), one);

    git(&root, &["pack-refs", "--all"]);
    assert!(!root.join(".git/refs/heads/by/one").exists());
    assert_eq!(head("by/one"), one);
    // Moved since it was packed.
    git(&root, &["update-ref", "refs/heads/by/one", "main"]);
    assert_eq!(head("by/one"), main);
    git(
        &root,
        &["symbolic-ref", "refs/heads/also", "refs/heads/main"],
    );
    assert_eq!(head("also"), main);

    // Several at once: one packed, one in its own file, and none of the rest.
    let two = fixture.candidate("two", "two.txt", "2\n").head;
    git(&root, &["pack-refs", "--all"]);
    git(&root, &["update-ref", "refs/heads/by/one", "main~0"]);
    let none = ["by/three", "by", "", "..", "by/../main", "/main"];
    for name in none {
        assert_eq!(head(name), None, "{name:?}");
    }
    let all = none.into_iter().chain(["by/two", "by/one"]);
    let heads = fixture.repo.branch_heads(all, until).unwrap();
    let heads: Vec<_> = heads.into_iter().collect();
    assert_eq!(heads, [("by/one", at), ("by/two", two)]);

    // In tables instead of files. An older git knows no such setting.
    let tables = fixture.dir.join("tables");
    let reftable = "init.defaultRefFormat=reftable";
    git(&root, &["-c", reftable, "clone", "-q", ".", "../tables"]);
    git(&tables, &["branch", "by/one"]);
    let repo = Repository::open(&tables).unwrap();
    let head_there = |branch: &str| repo.branch_head(branch, until).unwrap();
    assert_eq!(head_there("by/one"), head("main"));
    assert_eq!(head_there("by/two"), None);
}

/// An agent can write where git keeps the branches. Git waits for a pipe there
/// when another branch is only a name for it.
#[test]
fn nobody_waits_for_what_is_in_place_of_a_branch() {
    let fixture = Fixture::new();
    let one = fixture.candidate("one", "one.txt", "1\n").head;
    let file = fixture.root().join(".git/refs/heads/by/one");
    let elsewhere = fixture.dir.join("elsewhere");
    let started = Instant::now();
    let head = |limit| fixture.repo.branch_head("by/one", Instant::now() + limit);
    let refused = |limit, why: &str| {
        let error = head(limit).unwrap_err().to_string();
        assert!(error.contains(why), "{error}");
        assert!(started.elapsed() < LOOK);
    };
    fs::rename(&file, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &file).unwrap();
    assert_eq!(head(LOOK).unwrap(), Some(one));
    fs::remove_file(&file).unwrap();
    fs::write(&file, "ref: refs/heads/by/two\n").unwrap();
    pipe(&file.with_file_name("two"));
    refused(Duration::from_millis(500), "in the time it was given");

    fs::remove_file(&file).unwrap();
    pipe(&file);
    refused(LOOK, "by/one: it is no file");
    fs::remove_file(&file).unwrap();
    // A terabyte that takes no space on the disk.
    fs::File::create(&file).unwrap().set_len(1 << 40).unwrap();
    refused(LOOK, "by/one: it is too long");
}

/// A candidate the target fast-forwarded to, then built on, is on the
/// target's first-parent line itself: it brought itself in, not the
/// unrelated commit after it.
#[test]
fn brought_in_by_a_fast_forward_is_the_commit_itself() {
    let fixture = Fixture::new();
    let candidate = fixture.candidate("ff", "ff.txt", "f\n");
    git(&fixture.root(), &["merge", "-q", "--ff-only", "by/ff"]);
    let later = fixture.commit_on_main("later.txt", "l\n");
    assert_ne!(later, candidate.head);
    assert_eq!(
        fixture.repo.brought_in_by(&candidate.head, "main").unwrap(),
        Some(candidate.head.clone())
    );
    // At the head itself, and after a merge, as before.
    assert_eq!(
        fixture.repo.brought_in_by(&later, "main").unwrap(),
        Some(later)
    );
}

#[test]
fn stale_candidate_after_target_moved() {
    let fixture = Fixture::new();
    let old = fixture.head("main");
    let candidate = fixture.candidate("stale", "feature.txt", "feature\n");
    let moved = fixture.commit_on_main("b.txt", "b\n");
    match fixture.repo.integrate(&candidate, "main", &old, None) {
        Err(IntegrationError::TargetMoved { expected, actual }) => {
            assert_eq!(expected, old);
            assert_eq!(actual, Some(moved.clone()));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(fixture.head("main"), moved);
    fixture.assert_no_integration_worktrees();

    // Revalidating against the new target succeeds.
    let done = fixture
        .repo
        .integrate(&candidate, "main", &moved, None)
        .unwrap();
    assert_eq!(fixture.head("main^1"), moved);
    assert_eq!(fixture.head("main^2"), candidate.head);
    assert_eq!(done.previous, moved);
}

#[test]
fn target_moved_during_check_keeps_concurrent_commit() {
    let fixture = Fixture::new();
    let expected = fixture.head("main");
    let candidate = fixture.candidate("race", "feature.txt", "feature\n");
    let script = format!(
        "git -C '{}' commit -q --allow-empty -m concurrent",
        fixture.root().display()
    );
    let check = sh(&script, Duration::from_secs(30));
    match fixture
        .repo
        .integrate(&candidate, "main", &expected, Some(&check))
    {
        Err(IntegrationError::TargetMoved {
            expected: e,
            actual,
        }) => {
            assert_eq!(e, expected);
            assert_eq!(actual, Some(fixture.head("main")));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(
        git(&fixture.root(), &["log", "-1", "--format=%s", "main"]).trim(),
        "concurrent"
    );
    assert_eq!(fixture.head("main^"), expected);
    assert!(!fixture.root().join("feature.txt").exists());
    fixture.assert_no_integration_worktrees();
}

#[test]
fn dirty_checked_out_target_is_refused() {
    let fixture = Fixture::new();
    let expected = fixture.head("main");
    let candidate = fixture.candidate("dirty", "feature.txt", "feature\n");

    fs::write(fixture.root().join("a.txt"), "local edit\n").unwrap();
    match fixture.repo.integrate(&candidate, "main", &expected, None) {
        Err(IntegrationError::DirtyTarget { worktree }) => assert_eq!(worktree, fixture.root()),
        other => panic!("{other:?}"),
    }
    assert_eq!(fixture.head("main"), expected);
    assert_eq!(
        fs::read_to_string(fixture.root().join("a.txt")).unwrap(),
        "local edit\n"
    );
    git(&fixture.root(), &["checkout", "--", "a.txt"]);

    // An untracked file where the merge would add one is also refused.
    fs::write(fixture.root().join("feature.txt"), "mine\n").unwrap();
    assert!(matches!(
        fixture.repo.integrate(&candidate, "main", &expected, None),
        Err(IntegrationError::DirtyTarget { .. })
    ));
    assert_eq!(fixture.head("main"), expected);
    assert_eq!(
        fs::read_to_string(fixture.root().join("feature.txt")).unwrap(),
        "mine\n"
    );
    fixture.assert_no_integration_worktrees();
}

/// A file in the way of the merge is refused before the check runs, not
/// after it: the check may take many minutes.
#[test]
fn a_file_in_the_way_is_refused_before_the_check_runs() {
    let fixture = Fixture::new();
    let expected = fixture.head("main");
    let a = fixture.candidate("a", "feature.txt", "feature\n");
    let b = fixture.candidate("b", "b-part.txt", "b\n");
    fs::write(fixture.root().join("feature.txt"), "mine\n").unwrap();
    // Outside the repository, so the check's own mark is never in the way.
    let ran = fixture.dir.join("check-ran");
    let check = sh(
        &format!("touch '{}'", ran.display()),
        Duration::from_secs(30),
    );

    match fixture.repo.integrate(&a, "main", &expected, Some(&check)) {
        Err(IntegrationError::DirtyTarget { worktree }) => assert_eq!(worktree, fixture.root()),
        other => panic!("{other:?}"),
    }
    assert!(!ran.exists(), "the check ran before the refusal");
    match fixture
        .repo
        .integrate_many(&[b, a], "main", &expected, std::slice::from_ref(&check))
    {
        Err(IntegrationError::DirtyTarget { worktree }) => assert_eq!(worktree, fixture.root()),
        other => panic!("{other:?}"),
    }
    assert!(!ran.exists(), "the checks ran before the refusal");
    assert_eq!(fixture.head("main"), expected);
    assert_eq!(
        fs::read_to_string(fixture.root().join("feature.txt")).unwrap(),
        "mine\n"
    );
    fixture.assert_no_integration_worktrees();
}

#[test]
fn invalid_inputs_are_rejected() {
    let fixture = Fixture::new();
    let expected = fixture.head("main");
    let candidate = fixture.candidate("inputs", "feature.txt", "feature\n");
    assert!(matches!(
        fixture.repo.integrate(&candidate, "-main", &expected, None),
        Err(IntegrationError::Git(GitError::InvalidRef(_)))
    ));
    assert!(matches!(
        fixture.repo.integrate(&candidate, "a..b", &expected, None),
        Err(IntegrationError::Git(GitError::InvalidRef(_)))
    ));
    assert!(matches!(
        fixture
            .repo
            .integrate(&candidate, "absent", &expected, None),
        Err(IntegrationError::TargetMoved { actual: None, .. })
    ));
    let mut forged = candidate.clone();
    forged.head = Commit("f".repeat(40));
    assert!(matches!(
        fixture.repo.integrate(&forged, "main", &expected, None),
        Err(IntegrationError::InvalidCandidate(_))
    ));
    let mut unrelated = candidate.clone();
    unrelated.base = candidate.head.clone();
    unrelated.head = expected.clone();
    assert!(matches!(
        fixture.repo.integrate(&unrelated, "main", &expected, None),
        Err(IntegrationError::InvalidCandidate(_))
    ));
    assert_eq!(fixture.head("main"), expected);
    fixture.assert_no_integration_worktrees();
}

#[test]
fn remove_deletes_worktree_and_optionally_branch() {
    let fixture = Fixture::new();
    let keep = fixture.workspace("keep");
    let keep_path = keep.path.clone();
    fs::write(keep_path.join("scratch.txt"), "uncommitted\n").unwrap();
    keep.remove(false).unwrap();
    assert!(!keep_path.exists());
    fixture.head("by/keep");
    let name: BranchName = "keep".parse().unwrap();
    assert_eq!(fixture.repo.workspace(&name).unwrap(), None);

    let gone = fixture.workspace("gone");
    let gone_path = gone.path.clone();
    gone.remove(true).unwrap();
    assert!(!gone_path.exists());
    assert!(fixture.repo.resolve("by/gone").is_err());
    let config = git(&fixture.root(), &["config", "--list", "--local"]);
    assert!(!config.contains("by/gone"), "{config}");

    // A worktree whose directory vanished can still be removed.
    let vanished = fixture.workspace("vanished");
    fs::remove_dir_all(&vanished.path).unwrap();
    let listed = fixture
        .repo
        .workspace(&vanished.name)
        .unwrap()
        .expect("listed while prunable");
    listed.remove(true).unwrap();
    assert!(fixture.repo.workspaces().unwrap().is_empty());
}

#[test]
fn workspaces_lists_only_branchyard_branches() {
    let fixture = Fixture::new();
    let one = fixture.workspace("one");
    let two = fixture.workspace("two/nested");
    let other = fixture.dir.join("other");
    git(
        &fixture.root(),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "other",
            other.to_str().unwrap(),
        ],
    );
    let detached = fixture.dir.join("detached");
    git(
        &fixture.root(),
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            detached.to_str().unwrap(),
        ],
    );
    let mut names: Vec<String> = fixture
        .repo
        .workspaces()
        .unwrap()
        .into_iter()
        .map(|w| w.name.to_string())
        .collect();
    names.sort();
    assert_eq!(names, ["one", "two/nested"]);
    assert_eq!(fixture.repo.workspace(&one.name).unwrap().unwrap(), one);
    assert_eq!(fixture.repo.workspace(&two.name).unwrap().unwrap(), two);
}

#[test]
fn fallback_identity_when_none_configured() {
    let fixture = Fixture::new();
    git(&fixture.root(), &["config", "--unset", "user.name"]);
    git(&fixture.root(), &["config", "--unset", "user.email"]);
    let expected = fixture.head("main");
    let candidate = fixture.candidate("anon", "feature.txt", "feature\n");
    let done = fixture
        .repo
        .integrate(&candidate, "main", &expected, None)
        .unwrap();
    for commit in [&candidate.head, &done.merged] {
        assert_eq!(
            git(
                &fixture.root(),
                &["log", "-1", "--format=%an <%ae>", commit.as_str()]
            )
            .trim(),
            "Branchyard <branchyard@localhost>"
        );
    }
}

#[test]
fn verify_runs_a_check_on_one_commit_without_merging() {
    let fixture = Fixture::new();
    let candidate = fixture.candidate("feature", "feature.txt", "feature\n");
    let main = fixture.head("main");
    let pass = sh(
        "test -f feature.txt && echo verified",
        Duration::from_secs(30),
    );
    let verified = fixture.repo.verify(&candidate.head, &pass).unwrap();
    assert!(verified.passed && !verified.timed_out);
    assert_eq!(verified.commit, candidate.head);
    assert!(verified.output_tail.contains("verified"));
    let fail = sh("echo nope; exit 3", Duration::from_secs(30));
    let verified = fixture.repo.verify(&candidate.head, &fail).unwrap();
    assert!(!verified.passed && !verified.timed_out);
    assert!(verified.output_tail.contains("nope"));
    let slow = sh("sleep 5", Duration::from_millis(200));
    assert!(
        fixture
            .repo
            .verify(&candidate.head, &slow)
            .unwrap()
            .timed_out
    );
    let missing = Check {
        argv: vec!["/nonexistent/check".into()],
        timeout: Duration::from_secs(5),
    };
    assert!(matches!(
        fixture.repo.verify(&candidate.head, &missing),
        Err(IntegrationError::CheckNotStarted(_))
    ));
    // Nothing moved and nothing was left behind.
    assert_eq!(fixture.head("main"), main);
    fixture.assert_no_integration_worktrees();
}

/// The commit a check runs on stays what it was when its worktree was made,
/// however the repository moves on before the check starts.
#[test]
fn a_worktree_of_one_commit_keeps_to_it() {
    let fixture = Fixture::new();
    let before = fixture.head("main");
    let at = fixture.repo.worktree_at(&before).unwrap();
    fixture.commit_on_main("later.txt", "later\n");
    let alone = sh(
        "test ! -e later.txt && git rev-parse HEAD",
        Duration::from_secs(30),
    );
    let verified = at.check(&alone).unwrap();
    assert!(verified.passed, "{}", verified.output_tail);
    assert_eq!(verified.commit, before);
    assert_eq!(verified.output_tail.trim(), before.as_str());
    drop(at);
    fixture.assert_no_integration_worktrees();
}

/// A branch's uncommitted work, checked as integrating it would check it:
/// merged onto the target's current commit, with nothing committed,
/// moved or left behind.
#[test]
fn check_merged_checks_uncommitted_work_on_the_target_without_moving_anything() {
    let fixture = Fixture::new();
    let ws = fixture.workspace("work");
    fs::write(ws.path.join("feature.txt"), "feature\n").unwrap();
    fs::write(ws.path.join("debug.log"), "ignored\n").unwrap();
    let head_before = fixture.head("by/work");
    let status_before = git(&ws.path, &["status", "--porcelain"]);
    let work = ws.working_commit("work in progress").unwrap();
    // Nothing in the worktree moved: its HEAD, index and files are as they were.
    assert_eq!(fixture.head("by/work"), head_before);
    assert_eq!(git(&ws.path, &["status", "--porcelain"]), status_before);
    let listed = git(&fixture.root(), &["ls-tree", "--name-only", work.as_str()]);
    assert!(listed.contains("feature.txt"), "{listed}");
    assert!(!listed.contains("debug.log"), "{listed}");

    // The target moved on since the branch began: the check sees both.
    let main = fixture.commit_on_main("main.txt", "main\n");
    let both = sh(
        "test -f feature.txt && test -f main.txt && echo both",
        Duration::from_secs(30),
    );
    let name: BranchName = "work".parse().unwrap();
    let verified = fixture
        .repo
        .check_merged(&name, &work, "main", &main, &both)
        .unwrap();
    assert!(verified.passed, "{}", verified.output_tail);
    assert!(verified.output_tail.contains("both"));
    assert_ne!(verified.commit, main);
    let fail = sh("echo nope; exit 2", Duration::from_secs(30));
    let verified = fixture
        .repo
        .check_merged(&name, &work, "main", &main, &fail)
        .unwrap();
    assert!(!verified.passed && !verified.timed_out);

    // Work the target already contains is checked on the target itself.
    let contained = fixture
        .repo
        .check_merged(&name, &head_before, "main", &main, &both)
        .unwrap();
    assert_eq!(contained.commit, main);
    assert!(!contained.passed);

    // A conflict with the target is said, and the check does not run.
    fs::write(ws.path.join("main.txt"), "other\n").unwrap();
    let clash = ws.working_commit("clash").unwrap();
    match fixture
        .repo
        .check_merged(&name, &clash, "main", &main, &both)
    {
        Err(IntegrationError::Conflict { files }) => assert_eq!(files, ["main.txt"]),
        other => panic!("{other:?}"),
    }
    assert_eq!(fixture.head("main"), main);
    assert_eq!(fixture.head("by/work"), head_before);
    fixture.assert_no_integration_worktrees();
}

#[test]
fn push_sends_exactly_the_commit_to_a_remote_branch() {
    let fixture = Fixture::new();
    let remote = fixture.dir.join("remote.git");
    git(
        &fixture.dir,
        &["init", "-q", "--bare", remote.to_str().unwrap()],
    );
    git(
        &fixture.root(),
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    let first = fixture.candidate("feature", "feature.txt", "feature\n");
    fixture
        .repo
        .push("origin", &first.head, "by/feature", false)
        .unwrap();
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/by/feature"]).trim(),
        first.head.as_str()
    );
    // A commit that does not descend from what is there needs force.
    let other = fixture.candidate("other", "other.txt", "other\n");
    let refused = fixture
        .repo
        .push("origin", &other.head, "by/feature", false);
    assert!(
        matches!(refused, Err(GitError::Failed { .. })),
        "{refused:?}"
    );
    fixture
        .repo
        .push("origin", &other.head, "by/feature", true)
        .unwrap();
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/by/feature"]).trim(),
        other.head.as_str()
    );
    for (remote_name, branch) in [("-u", "x"), ("origin", "-x"), ("origin", "a..b"), ("", "x")] {
        assert!(matches!(
            fixture.repo.push(remote_name, &other.head, branch, false),
            Err(GitError::InvalidRef(_))
        ));
    }
}

#[test]
fn a_capped_git_run_reads_no_more_than_the_cap_and_stops_at_a_whole_line() {
    use branchyard_workspace::Git;
    let fixture = Fixture::new();
    let root = fixture.root();
    let lines: String = (0..20_000).map(|i| format!("line {i}\n")).collect();
    fs::write(root.join("big.txt"), &lines).unwrap();
    git(&root, &["add", "big.txt"]);
    git(&root, &["commit", "-q", "-m", "big"]);
    let (text, cut) = Git::new(&root)
        .args(["show", "HEAD:big.txt"])
        .run_capped(1_000)
        .unwrap();
    assert!(cut);
    assert!(
        text.len() <= 1_000 && text.ends_with('\n'),
        "{}",
        text.len()
    );
    assert!(lines.starts_with(&text));
    let (all, cut) = Git::new(&root)
        .args(["show", "HEAD:big.txt"])
        .run_capped(10_000_000)
        .unwrap();
    assert!(!cut);
    assert_eq!(all, lines);
    let failed = Git::new(&root)
        .args(["show", "HEAD:missing"])
        .run_capped(100);
    assert!(matches!(failed, Err(GitError::Failed { .. })), "{failed:?}");
}

#[test]
fn a_leased_push_replaces_only_the_commit_it_expects() {
    let fixture = Fixture::new();
    let remote = fixture.dir.join("remote.git");
    git(
        &fixture.dir,
        &["init", "-q", "--bare", remote.to_str().unwrap()],
    );
    git(
        &fixture.root(),
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    let first = fixture.candidate("feature", "feature.txt", "feature\n");
    fixture
        .repo
        .push("origin", &first.head, "by/feature", false)
        .unwrap();
    // Someone else moves the remote branch after `first` was read.
    let theirs = fixture.candidate("theirs", "theirs.txt", "theirs\n");
    fixture
        .repo
        .push("origin", &theirs.head, "by/feature", true)
        .unwrap();
    let mine = fixture.candidate("mine", "mine.txt", "mine\n");
    let refused = fixture
        .repo
        .push_leased("origin", &mine.head, "by/feature", &first.head);
    assert!(
        matches!(refused, Err(GitError::Failed { .. })),
        "{refused:?}"
    );
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/by/feature"]).trim(),
        theirs.head.as_str(),
        "the lease did not hold"
    );
    // Where it still is what was expected, it is replaced.
    fixture
        .repo
        .push_leased("origin", &mine.head, "by/feature", &theirs.head)
        .unwrap();
    assert_eq!(
        git(&remote, &["rev-parse", "refs/heads/by/feature"]).trim(),
        mine.head.as_str()
    );
}

#[test]
fn worktreeinclude_names_only_ignored_literal_paths_that_exist() {
    use branchyard_workspace::include;
    let f = Fixture::new();
    let root = f.root();
    fs::write(
        root.join(".gitignore"),
        "*.log\n.env\nnode_modules/\n.vscode/\n",
    )
    .unwrap();
    git(&root, &["add", ".gitignore"]);
    git(&root, &["commit", "-q", "-m", "ignore"]);
    fs::write(root.join(".env"), "SECRET=1\n").unwrap();
    fs::create_dir_all(root.join(".vscode")).unwrap();
    fs::write(root.join(".vscode/settings.json"), "{}").unwrap();
    fs::create_dir_all(root.join("node_modules")).unwrap();
    fs::write(root.join("notes.txt"), "untracked, not ignored").unwrap();
    fs::write(
        root.join(include::WORKTREE_INCLUDE_FILE),
        "# carried\n.env\n.vscode/\nnode_modules\na.txt\nnotes.txt\n*.log\n../escape\nmissing\n",
    )
    .unwrap();
    let included = include::resolve(&root);
    assert_eq!(included.paths, [".env", ".vscode", "node_modules"]);
    let skipped = included.skipped.join("\n");
    for named in ["a.txt", "notes.txt", "*.log", "../escape"] {
        assert!(skipped.contains(named), "{named} not in {skipped}");
    }
    assert!(!skipped.contains("missing"), "{skipped}");
    // No file, nothing.
    fs::remove_file(root.join(include::WORKTREE_INCLUDE_FILE)).unwrap();
    assert_eq!(include::resolve(&root), include::Included::default());
}

/// A detached worktree at `rev`, as a warm pool's slot is.
fn detached(f: &Fixture, name: &str, rev: &str) -> PathBuf {
    let slot = f.dir.join(name);
    git(
        &f.root(),
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            slot.to_str().unwrap(),
            rev,
        ],
    );
    slot
}

#[test]
fn a_detached_worktree_is_adopted_as_a_branch() {
    let f = Fixture::new();
    let base = f.head("main");
    // What setup produced (ignored) and a link beside the checkout.
    let slot = detached(&f, "slot", "main");
    fs::write(slot.join("build.log"), "built").unwrap();
    std::os::unix::fs::symlink(f.dir.join("scratch"), slot.join("shared")).unwrap();
    let name: BranchName = "warm".parse().unwrap();
    let ws = f
        .repo
        .adopt_worktree(&name, &base, &slot, &f.dir.join("warm"))
        .unwrap();
    assert!(!slot.exists());
    assert_eq!(ws.path, f.dir.join("warm"));
    assert_eq!(
        fs::read_to_string(ws.path.join("build.log")).unwrap(),
        "built"
    );
    assert!(fs::symlink_metadata(ws.path.join("shared"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(
        branchyard_workspace::git::current_branch(&ws.path).unwrap(),
        Some("by/warm".into())
    );
    // Listed like a created branch, with its base recorded.
    let listed = f.repo.workspace(&name).unwrap().unwrap();
    assert_eq!(listed.base, base);
    assert_eq!(listed.path, ws.path);

    // A slot behind the base is moved forward by the checkout.
    let older = f.head("main");
    let newer = f.commit_on_main("b.txt", "b\n");
    let slot = detached(&f, "slot2", older.as_str());
    let ws = f
        .repo
        .adopt_worktree(
            &"ahead".parse().unwrap(),
            &newer,
            &slot,
            &f.dir.join("ahead"),
        )
        .unwrap();
    assert_eq!(ws.base, newer);
    assert_eq!(fs::read_to_string(ws.path.join("b.txt")).unwrap(), "b\n");

    // An existing branch is refused before the slot is touched.
    let slot = detached(&f, "slot3", "main");
    let refused = f
        .repo
        .adopt_worktree(&name, &newer, &slot, &f.dir.join("again"));
    assert!(
        matches!(refused, Err(GitError::BranchExists(_))),
        "{refused:?}"
    );
    assert!(slot.is_dir() && !f.dir.join("again").exists());

    // A checkout that cannot happen (an untracked file in the way) removes
    // the moved worktree and leaves no branch.
    let slot = detached(&f, "slot4", older.as_str());
    fs::write(slot.join("b.txt"), "in the way").unwrap();
    let failed = f.repo.adopt_worktree(
        &"blocked".parse().unwrap(),
        &newer,
        &slot,
        &f.dir.join("blocked"),
    );
    assert!(failed.is_err(), "{failed:?}");
    assert!(!slot.exists() && !f.dir.join("blocked").exists());
    assert!(f
        .repo
        .workspace(&"blocked".parse().unwrap())
        .unwrap()
        .is_none());
    assert!(!git(&f.root(), &["branch", "--list", "by/blocked"]).contains("blocked"));
}

/// One `by/*` worktree nobody recorded a base for (made by hand, or its key
/// removed) is that branch's problem: every other branch's turns look
/// themselves up, and must not fail on it.
#[test]
fn a_worktree_without_a_base_fails_only_its_own_lookup() {
    let fixture = Fixture::new();
    let healthy = fixture.workspace("healthy");
    let bare = fixture.dir.join("by-hand");
    git(
        &fixture.root(),
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "by/hand",
            bare.to_str().unwrap(),
        ],
    );
    let found = fixture.repo.workspace(&healthy.name).unwrap().unwrap();
    assert_eq!(found, healthy);
    let hand: BranchName = "hand".parse().unwrap();
    assert!(matches!(
        fixture.repo.workspace(&hand),
        Err(GitError::MissingBase(name)) if name == hand
    ));
}

/// What a creation can leave behind, from the first thing it writes to the
/// last, and what it did not make.
#[test]
fn an_unfinished_creation_is_undone_and_nothing_else_is() {
    let fixture = Fixture::new();
    let root = fixture.root();
    let name: BranchName = "torn".parse().unwrap();
    let base = fixture.repo.resolve("HEAD").unwrap();
    let dir = fixture.dir.join("torn");
    let at = dir.to_str().unwrap().to_owned();
    let key = "branch.by/torn.branchyardBase";
    let undo = || fixture.repo.undo_creation(&name, &base, &dir).unwrap();
    let nothing_left = |what: &str| {
        assert!(!dir.exists(), "{what}: the directory");
        assert!(
            fixture.repo.resolve("by/torn").is_err(),
            "{what}: the branch"
        );
        let config = git(&root, &["config", "--list", "--local"]);
        assert!(!config.contains("by/torn"), "{what}: {config}");
        let listed = git(&root, &["worktree", "list", "--porcelain"]);
        assert!(!listed.contains(&at), "{what}: {listed}");
    };
    let record = || git(&root, &["config", key, base.as_str()]);
    let add = || git(&root, &["worktree", "add", "-q", "-b", "by/torn", &at]);

    undo();
    nothing_left("nothing was made");
    record();
    undo();
    nothing_left("only the base was recorded");
    record();
    git(&root, &["branch", "by/torn"]);
    fs::create_dir(&dir).unwrap();
    undo();
    nothing_left("no worktree was registered");
    record();
    add();
    git(
        &root,
        &["worktree", "lock", "--reason", "initializing", &at],
    );
    fs::write(dir.join("half"), "a checkout cut short").unwrap();
    undo();
    nothing_left("the checkout was cut short");
    record();
    add();
    fs::remove_file(dir.join(".git")).unwrap();
    undo();
    nothing_left("an earlier undo was cut short");
    record();
    git(&root, &["worktree", "add", "-q", "--detach", &at]);
    undo();
    nothing_left("a pool's worktree was moved and not switched");

    // Not this creation's: files where the worktree would go, with a base
    // recorded and without one.
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("mine"), "keep").unwrap();
    undo();
    record();
    undo();
    assert_eq!(fs::read_to_string(dir.join("mine")).unwrap(), "keep");
    fs::remove_dir_all(&dir).unwrap();

    // Nor a branch that has work on it.
    let made = fixture.repo.create_branch(&name, &base, &dir).unwrap();
    fs::write(made.path.join("work"), "done").unwrap();
    made.snapshot("work").unwrap().unwrap();
    undo();
    assert!(dir.join("work").exists());
    assert_ne!(fixture.repo.resolve("by/torn").unwrap(), base);
}

/// `git worktree add -b` that fails once it has made the branch must not
/// leave it: the name could never be created again.
#[test]
fn a_creation_that_fails_leaves_nothing_behind() {
    let fixture = Fixture::new();
    let name: BranchName = "taken".parse().unwrap();
    let base = fixture.repo.resolve("HEAD").unwrap();
    let dir = fixture.dir.join("taken");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("mine"), "keep").unwrap();
    fixture.repo.create_branch(&name, &base, &dir).unwrap_err();
    assert_eq!(fs::read_to_string(dir.join("mine")).unwrap(), "keep");
    assert!(fixture.repo.resolve("by/taken").is_err());
    fs::remove_dir_all(&dir).unwrap();
    fixture.repo.create_branch(&name, &base, &dir).unwrap();
}

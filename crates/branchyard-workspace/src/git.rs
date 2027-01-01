//! Running the `git` executable with argument vectors: the one place in
//! Branchyard that starts `git` on the host. Every invocation goes through
//! [`Git`], which runs in a given directory with no stdin, no terminal
//! prompt, the C locale, and without the `GIT_DIR`-style variables that
//! would point it at another repository; its failures are [`GitError`]s
//! carrying the arguments, exit code and stderr. The engine
//! (`branchyard::git`, checkpoint refs, and `by try`'s patches and blobs,
//! fed through [`Git::stdin`]), the CLI (`by pr`'s branch names and
//! diffstat), the server and the Substrate transfer all use it rather than
//! a `Command` of their own.

use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Instant;

use crate::worktree_list::WorktreeEntry;
use crate::BranchName;

/// Variables that would redirect git away from the directory we pass. They
/// leak in when Branchyard itself runs under a git hook or `git exec`.
pub(crate) const SCRUBBED_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_NAMESPACE",
    "GIT_PREFIX",
];

/// Variables that change what a path means to git, which Branchyard says for
/// itself.
const PATHS_ENV: &[&str] = &[
    "GIT_LITERAL_PATHSPECS",
    "GIT_GLOB_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
];

/// Repository hooks are not run by Branchyard's own commits, merges, and
/// checkouts; acceptance is decided by an explicit [`crate::Check`].
#[cfg(not(windows))]
const NO_HOOKS: &str = "core.hooksPath=/dev/null";
#[cfg(windows)]
const NO_HOOKS: &str = "core.hooksPath=NUL";

/// Errors from git invocations or from repository state Branchyard requires.
#[derive(Debug)]
#[non_exhaustive]
pub enum GitError {
    /// The `git` executable could not be started.
    Spawn(io::Error),
    /// git exited unsuccessfully.
    Failed {
        args: Vec<String>,
        code: Option<i32>,
        stderr: String,
    },
    /// The path is not inside a git working tree.
    NotAWorkTree(PathBuf),
    /// A revision did not resolve to a commit.
    InvalidRevision(String),
    /// A local branch name was rejected.
    InvalidRef(String),
    /// `by/<name>` already exists.
    BranchExists(BranchName),
    /// The workspace's HEAD is not on its `by/<name>` branch.
    NotOnBranch {
        expected: String,
        actual: Option<String>,
    },
    /// The base commit recorded for a workspace branch is missing.
    MissingBase(BranchName),
    /// The workspace head does not descend from its recorded base.
    NotDescendant { base: String, head: String },
    /// Filesystem error outside git.
    Io(io::Error),
    /// git produced output this crate could not interpret.
    Parse(String),
}

impl fmt::Display for GitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "could not run git: {e}"),
            Self::Failed { args, code, stderr } => {
                write!(f, "git {} failed", args.join(" "))?;
                if let Some(code) = code {
                    write!(f, " with exit code {code}")?;
                }
                if !stderr.trim().is_empty() {
                    write!(f, ": {}", stderr.trim())?;
                }
                Ok(())
            }
            Self::NotAWorkTree(p) => write!(f, "{} is not a git working tree", p.display()),
            Self::InvalidRevision(r) => write!(f, "{r:?} does not name a commit"),
            Self::InvalidRef(r) => write!(f, "{r:?} is not a valid local branch name"),
            Self::BranchExists(b) => write!(f, "branch {} already exists", b.branch()),
            Self::NotOnBranch { expected, actual } => write!(
                f,
                "workspace HEAD is on {} instead of {expected}",
                actual.as_deref().unwrap_or("a detached commit")
            ),
            Self::MissingBase(b) => write!(f, "no base commit recorded for {}", b.branch()),
            Self::NotDescendant { base, head } => {
                write!(f, "{head} does not descend from base {base}")
            }
            Self::Io(e) => write!(f, "{e}"),
            Self::Parse(m) => write!(f, "unexpected git output: {m}"),
        }
    }
}

impl std::error::Error for GitError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Spawn(e) | Self::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for GitError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

/// The metric family hot git operations are observed in. The server
/// declares it (`branchyard_server::metrics::GIT_OPERATION`); a test there
/// checks the two names are one string.
pub const OPERATION_FAMILY: &str = "branchyard_git_operation_duration_seconds";

/// The operation of a git invocation that is on a branch's hot path:
/// `worktree_add`, `commit` (a candidate), `merge`, `rebase` or `push`;
/// `None` for any other (reads, status, ref updates), which are not
/// spanned.
pub fn hot_operation(args: &[String]) -> Option<&'static str> {
    let mut rest = args.iter().map(String::as_str);
    // Leading `-c key=value` pairs and flags come before the subcommand.
    let subcommand = loop {
        match rest.next()? {
            "-c" | "-C" => {
                rest.next();
            }
            flag if flag.starts_with('-') => {}
            other => break other,
        }
    };
    match subcommand {
        "worktree" => (rest.next() == Some("add")).then_some("worktree_add"),
        "commit" | "commit-tree" => Some("commit"),
        "merge" | "merge-tree" => Some("merge"),
        "rebase" => Some("rebase"),
        "push" => Some("push"),
        _ => None,
    }
}

/// A git invocation rooted at one directory.
pub struct Git {
    cmd: Command,
    args: Vec<String>,
    input: Option<Vec<u8>>,
    until: Option<Instant>,
}

impl Git {
    pub fn new(dir: &Path) -> Self {
        let mut cmd = branchyard_support::child::git_command();
        cmd.current_dir(dir)
            .stdin(Stdio::null())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C");
        for var in SCRUBBED_ENV.iter().chain(PATHS_ENV) {
            cmd.env_remove(var);
        }
        Self {
            cmd,
            args: Vec::new(),
            input: None,
            until: None,
        }
    }

    /// Kill git if it has not ended by `until`, and fail. For files that an
    /// agent can write: git may wait for one of them for ever, such as a named
    /// pipe called `.gitignore`.
    pub fn until(mut self, until: Instant) -> Self {
        self.until = Some(until);
        self
    }

    /// Feed `bytes` to git's stdin (instead of none), as `git apply` and
    /// `git hash-object --stdin` read it.
    pub fn stdin(mut self, bytes: impl Into<Vec<u8>>) -> Self {
        self.input = Some(bytes.into());
        self
    }

    /// For commands that commit, merge, or check out on Branchyard's behalf.
    pub fn no_hooks(self) -> Self {
        self.arg("-c").arg(NO_HOOKS)
    }

    pub fn arg(mut self, arg: impl AsRef<OsStr>) -> Self {
        let arg = arg.as_ref();
        self.args.push(arg.to_string_lossy().into_owned());
        self.cmd.arg(arg);
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        for a in args {
            self = self.arg(a);
        }
        self
    }

    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.cmd.env(key, value);
        self
    }

    /// Runs git and returns its output whatever the exit status. The
    /// operations on a branch's hot path (see [`hot_operation`]) are a span
    /// and an observation in `branchyard_git_operation_duration_seconds`;
    /// the span names the operation, never its arguments.
    pub fn output(self) -> Result<(Output, Vec<String>), GitError> {
        let Some(operation) = hot_operation(&self.args) else {
            return self.execute();
        };
        let timer = branchyard_support::trace::Timer::start(
            OPERATION_FAMILY,
            vec![("operation", operation.to_owned())],
        );
        let span = branchyard_support::trace_span!(
            "git",
            "otel.name" = format!("git {operation}"),
            "by.git.operation" = operation,
            "otel.status_description" = branchyard_support::trace::tracing::field::Empty,
        );
        let result = span.in_scope(|| self.execute());
        let ok = match &result {
            Ok((out, _)) => out.status.success(),
            Err(_) => false,
        };
        if !ok {
            span.record(
                "otel.status_description",
                match &result {
                    Ok((out, _)) => format!("git exited with {}", out.status),
                    Err(error) => error.to_string().chars().take(200).collect(),
                }
                .as_str(),
            );
        }
        timer.finish(ok);
        result
    }

    fn execute(mut self) -> Result<(Output, Vec<String>), GitError> {
        let input = self.input.take();
        if input.is_none() && self.until.is_none() {
            let out = self.cmd.output().map_err(GitError::Spawn)?;
            return Ok((out, self.args));
        }
        if input.is_some() {
            self.cmd.stdin(Stdio::piped());
        }
        let mut child = self
            .cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(GitError::Spawn)?;
        // Written from another thread so a large input cannot deadlock
        // against git filling its stdout pipe.
        let writer = input.zip(child.stdin.take()).map(|(input, mut stdin)| {
            std::thread::spawn(move || {
                use std::io::Write;
                // git may exit before reading everything (a failed apply);
                // its exit status says so, not the broken pipe.
                branchyard_support::best_effort("feed git its input", stdin.write_all(&input));
            })
        });
        let out = match self.until {
            None => child.wait_with_output(),
            Some(until) => output_by(child, until),
        };
        let out = out.map_err(GitError::Io)?;
        if let Some(writer) = writer {
            branchyard_support::join_reporting("writer", writer);
        }
        Ok((out, self.args))
    }

    /// Runs git, requiring success; returns stdout's bytes unchanged.
    pub fn run_bytes(self) -> Result<Vec<u8>, GitError> {
        let (out, args) = self.output()?;
        if out.status.success() {
            Ok(out.stdout)
        } else {
            Err(failed(args, &out))
        }
    }

    /// Runs git, requiring success; returns stdout.
    pub fn run(self) -> Result<String, GitError> {
        let (out, args) = self.output()?;
        if out.status.success() {
            String::from_utf8(out.stdout).map_err(|e| GitError::Parse(e.to_string()))
        } else {
            Err(failed(args, &out))
        }
    }

    /// Runs git, requiring success, and reads at most `max_bytes` of its
    /// stdout: past that the process is killed and the text is cut at its
    /// last whole line. Returns the text and whether it was cut. For
    /// commands whose output grows with the repository (a large diff).
    pub fn run_capped(mut self, max_bytes: usize) -> Result<(String, bool), GitError> {
        use std::io::Read;
        let mut child = self
            .cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(GitError::Spawn)?;
        let stderr = child.stderr.take();
        let drain = std::thread::spawn(move || {
            let mut text = Vec::new();
            if let Some(mut stderr) = stderr {
                // Only the start is kept; the rest is read and dropped so
                // git never blocks on a full pipe.
                branchyard_support::best_effort(
                    "read git's stderr",
                    (&mut stderr).take(64 << 10).read_to_end(&mut text),
                );
                branchyard_support::best_effort(
                    "drain git's stderr",
                    io::copy(&mut stderr, &mut io::sink()),
                );
            }
            text
        });
        let mut bytes = Vec::new();
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| GitError::Io(io::Error::other("git's stdout was not captured")))?;
        let limit = u64::try_from(max_bytes)
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        (&mut stdout).take(limit).read_to_end(&mut bytes)?;
        let cut = bytes.len() > max_bytes;
        if cut {
            bytes.truncate(max_bytes);
            branchyard_support::best_effort("stop a capped git", child.kill());
        }
        drop(stdout);
        let status = child.wait()?;
        let stderr = drain.join().unwrap_or_default();
        if !cut && !status.success() {
            return Err(GitError::Failed {
                args: self.args,
                code: status.code(),
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
            });
        }
        if cut {
            // Back to the end of the last whole line.
            if let Some(end) = bytes.iter().rposition(|b| *b == b'\n') {
                bytes.truncate(end + 1);
            }
        }
        let text = String::from_utf8(bytes)
            .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());
        Ok((text, cut))
    }

    /// Runs git and says whether it exited successfully, for commands
    /// whose failure is an answer (any non-zero exit is `false`).
    pub fn succeeds(self) -> Result<bool, GitError> {
        let (out, _) = self.output()?;
        Ok(out.status.success())
    }

    /// Runs git for a yes/no answer: exit 0 is true, exit 1 is false.
    pub fn test(self) -> Result<bool, GitError> {
        let (out, args) = self.output()?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(failed(args, &out)),
        }
    }
}

/// [`Child::wait_with_output`] for a child that is killed at `until`.
fn output_by(mut child: Child, until: Instant) -> io::Result<Output> {
    let (stdout, stderr) = (all_of(child.stdout.take()), all_of(child.stderr.take()));
    let by_then = |said: mpsc::Receiver<Vec<u8>>| {
        let left = until.saturating_duration_since(Instant::now());
        said.recv_timeout(left)
    };
    // Git closes both as it ends.
    let (Ok(stdout), Ok(stderr)) = (by_then(stdout), by_then(stderr)) else {
        branchyard_support::best_effort("stop git", child.kill());
        branchyard_support::best_effort("reap git", child.wait());
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "git had not ended in the time it was given",
        ));
    };
    Ok(Output {
        status: child.wait()?,
        stdout,
        stderr,
    })
}

/// What `from` has until it closes, read in another thread.
fn all_of(from: Option<impl io::Read + Send + 'static>) -> mpsc::Receiver<Vec<u8>> {
    let (whole, read) = mpsc::channel();
    std::thread::spawn(move || {
        let mut all = Vec::new();
        if let Some(mut from) = from {
            branchyard_support::best_effort("read git's output", from.read_to_end(&mut all));
        }
        // Nobody waits for it after the time is up.
        whole.send(all).ok();
    });
    read
}

/// The error for a git run that exited unsuccessfully.
pub fn failed(args: Vec<String>, out: &Output) -> GitError {
    GitError::Failed {
        args,
        code: out.status.code(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

/// `-c user.name=...`/`-c user.email=...` when the repository has no
/// identity configured, so Branchyard's commits do not fail on fresh hosts.
pub(crate) fn identity_args(dir: &Path) -> Result<Vec<&'static str>, GitError> {
    let mut args = Vec::new();
    for (key, value) in [
        ("user.name", "user.name=Branchyard"),
        ("user.email", "user.email=branchyard@localhost"),
    ] {
        if !Git::new(dir).args(["config", "--get", key]).test()? {
            args.extend(["-c", value]);
        }
    }
    Ok(args)
}

/// Full object IDs only (SHA-1 or SHA-256), lowercase hex.
pub(crate) fn is_object_id(s: &str) -> bool {
    (s.len() == 40 || s.len() == 64) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The worktrees of the repository at `dir`, the main one first.
pub(crate) fn worktrees(dir: &Path) -> Result<Vec<WorktreeEntry>, GitError> {
    let out = Git::new(dir)
        .args(["worktree", "list", "--porcelain", "-z"])
        .run_bytes()?;
    crate::worktree_list::parse(&out).map_err(GitError::Parse)
}

/// The branch checked out in the working tree at `dir` (such as `main`),
/// or `None` when HEAD is detached.
pub fn current_branch(dir: &Path) -> Result<Option<String>, GitError> {
    crate::repo::current_branch_in(dir)
}

#[cfg(test)]
mod hot_operation_tests {
    use super::hot_operation;

    fn op(args: &[&str]) -> Option<&'static str> {
        hot_operation(&args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>())
    }

    #[test]
    fn only_the_hot_operations_are_named() {
        assert_eq!(
            op(&["worktree", "add", "--quiet", "-b", "x"]),
            Some("worktree_add")
        );
        assert_eq!(op(&["worktree", "remove", "--force"]), None);
        assert_eq!(
            op(&["-c", "core.hooksPath=/dev/null", "commit", "-m", "m"]),
            Some("commit")
        );
        assert_eq!(op(&["commit-tree", "HEAD^{tree}"]), Some("commit"));
        assert_eq!(op(&["merge", "--no-ff", "b"]), Some("merge"));
        assert_eq!(op(&["merge-tree", "--write-tree", "a", "b"]), Some("merge"));
        assert_eq!(op(&["rebase", "--onto", "a", "b"]), Some("rebase"));
        assert_eq!(op(&["push", "origin", "x"]), Some("push"));
        for quiet in [
            &["status", "--porcelain"][..],
            &["rev-parse", "HEAD"],
            &["worktree"],
            &[],
        ] {
            assert_eq!(op(quiet), None, "{quiet:?}");
        }
    }
}

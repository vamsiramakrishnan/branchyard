//! A branch's workspace lifecycle: what makes a fresh worktree ready to
//! work, and what cleans up after it. See `docs/workspace.md`.
//!
//! - **Copy.** Untracked files matching [`WorkspaceSpec::copy`] are copied
//!   from the repository root into the new worktree (a `.env`, say). Only
//!   regular files inside the repository are copied: a glob that could
//!   leave it, a symbolic link (never followed, never recreated), a path
//!   under `.git` or `.branchyard`, and a file reached through a linked
//!   directory outside the repository are refused and named in the event.
//!   Files git tracks are left alone, since the worktree has the branch's
//!   own. Copied files are left out of every snapshot of the branch
//!   ([`branchyard_workspace::Workspace::excluding`]), so they never reach
//!   a candidate even when no ignore rule covers them.
//! - **Setup.** [`WorkspaceSpec::setup`]'s commands run, one after another
//!   with `sh -c`, in the worktree, before the harness starts on the
//!   branch's first turn. A failure fails the branch with the command's
//!   output (its last [`OUTPUT_TAIL`] bytes) in an [`Activity::Workspace`]
//!   event.
//! - **Teardown.** [`WorkspaceSpec::teardown`]'s commands run in the
//!   worktree when the branch is removed, best-effort: a failure is
//!   recorded and the removal goes on.
//!
//! Every command gets `BRANCHYARD_BRANCH`, `BRANCHYARD_WORKTREE`,
//! `BRANCHYARD_ROOT` and `BRANCHYARD_PORT`, a TCP port reserved for the
//! branch in the store ([`crate::state::PortBackend`]), so it is the same
//! on every turn and after a restart, differs from every other branch's
//! in the store, and is released when the branch is removed. The harness
//! gets the same variables.
//!
//! Setup is a journaled step (`setup`), intent before effect. Its commands
//! are recorded as processes of the turn and carry the turn's spawn
//! marker, so recovery kills them when their engine stops. A branch whose
//! setup did not complete keeps [`WorkspaceState::ready`] false, and its
//! next turn runs copy and setup again from the start; setup commands must
//! therefore be idempotent, as package installs are. Recovery never runs
//! them itself.
//!
//! Nothing here decides whether a repository's scripts may run: the caller
//! does ([`crate::TaskOptions::workspace`]), after its own trust decision.
//! [`crate::Yard::deny_workspace_scripts`] makes a yard refuse to run any.

use branchyard_support::LockExt as _;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::net::TcpListener;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use branchyard_workspace::{Commit, GitError, OnlyThere};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::record::Recorder;
use crate::state::{Begun, Fence, ProcessRow, Record, Store};
use crate::{git, harness, proc, Activity, Error, Yard};

/// The variable naming the branch's worktree.
pub const ENV_WORKTREE: &str = "BRANCHYARD_WORKTREE";
/// The variable holding the branch's reserved port.
pub const ENV_PORT: &str = "BRANCHYARD_PORT";

/// The ports reserved for branches: 20000 to 29999, below the usual
/// ephemeral range and above the usual development servers.
pub const PORT_RANGE: (u16, u16) = (20000, 29999);

/// The most command output an event keeps: the last bytes.
pub const OUTPUT_TAIL: usize = 16 * 1024;

/// How long setup may run before it is killed and the branch fails.
pub const SETUP_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// How long teardown may run before it is killed.
pub const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// The journaled step that copies files and runs setup.
pub(crate) const STEP_SETUP: &str = "setup";

/// How often a running script is checked for its deadline and a cancel.
const TICK: Duration = Duration::from_millis(100);

/// What prepares a new branch's worktree and cleans up after it; see the
/// module documentation. Stored with the branch, so every later turn,
/// fork, reincarnation and delegated child uses what was decided when it
/// was created.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceSpec {
    /// Globs, relative to the repository root, of untracked files to copy
    /// into each new worktree, such as `.env` or `config/*.local.json`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub copy: Vec<String>,
    /// Commands run with `sh -c` in each new worktree, in order, before its
    /// first turn.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub setup: Vec<String>,
    /// Commands run with `sh -c` in the worktree when the branch is
    /// removed, best-effort.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub teardown: Vec<String>,
    /// A shell snippet (`nvm use`, `source .venv/bin/activate`) run with
    /// `/bin/sh` in the worktree before each turn's harness and before
    /// setup and teardown on this host; the variables it adds or changes
    /// are given to them. See `shell_env`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_setup: Option<String>,
    /// Variables the scripts and the harness get besides `BRANCHYARD_*`
    /// (`[workspace.env]`; a devcontainer's `containerEnv` and
    /// `remoteEnv`). A value's `$VAR`, `${VAR}` and `${VAR:-default}` are
    /// expanded on this host from the environment the script runs with and
    /// the `BRANCHYARD_*` variables; see [`WorkspaceSpec::expanded_env`].
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env: std::collections::BTreeMap<String, String>,
    /// What the configuration this came from hashed to when it was trusted,
    /// for display; the engine does not check it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    /// Prepared environments (`docs/environments.md`): setup runs once per
    /// environment key and later branches start from its result.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prepare: bool,
    /// Globs of the files whose content keys the environment; empty for
    /// [`crate::environments::DEFAULT_INPUTS`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<String>,
    /// Directories setup produces that branches link to in the prepared
    /// environment instead of copying (on this host only).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub share: Vec<String>,
    /// A warm pool of ready worktrees new branches take instead of waiting
    /// for theirs (`docs/pools.md`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<crate::PoolSpec>,
}

impl WorkspaceSpec {
    /// Whether it runs any command.
    pub fn has_scripts(&self) -> bool {
        !self.setup.is_empty() || !self.teardown.is_empty() || self.shell_setup.is_some()
    }

    /// The spec's variables, expanded: `$VAR`, `${VAR}` and
    /// `${VAR:-default}` from `branch_vars` (the `BRANCHYARD_*` variables)
    /// first, then this process's environment; an unset variable is
    /// empty, as in a shell. A name `branch_vars` sets is left out: the
    /// branch's own variables are never overridden.
    pub fn expanded_env(&self, branch_vars: &[(String, String)]) -> Vec<(String, String)> {
        let lookup = |name: &str| -> Option<String> {
            branch_vars
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.clone())
                .or_else(|| std::env::var(name).ok())
        };
        self.env
            .iter()
            .filter(|(name, _)| !branch_vars.iter().any(|(n, _)| n == *name))
            .map(|(name, value)| (name.clone(), expand(value, &lookup)))
            .collect()
    }
}

/// `value` with its `$VAR`, `${VAR}` and `${VAR:-default}` references
/// replaced by `lookup`, an unset one by its default or nothing; `$$` is
/// one `$`, and a `$` followed by anything else stays.
pub fn expand(value: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::new();
    let mut rest = value;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        let after = &rest[at + 1..];
        if let Some(inner) = after.strip_prefix('{') {
            let Some(close) = inner.find('}') else {
                out.push_str(&rest[at..]);
                return out;
            };
            let (name, default) = match inner[..close].split_once(":-") {
                Some((name, default)) => (name, Some(default)),
                None => (&inner[..close], None),
            };
            match lookup(name) {
                Some(found) if !found.is_empty() || default.is_none() => out.push_str(&found),
                _ => out.push_str(default.unwrap_or_default()),
            }
            rest = &inner[close + 1..];
            continue;
        }
        if let Some(stripped) = after.strip_prefix('$') {
            out.push('$');
            rest = stripped;
            continue;
        }
        let end = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .unwrap_or(after.len());
        if end == 0 || after.starts_with(|c: char| c.is_ascii_digit()) {
            out.push('$');
            rest = after;
            continue;
        }
        out.push_str(&lookup(&after[..end]).unwrap_or_default());
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

/// A branch's workspace as stored with its record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct WorkspaceState {
    pub spec: WorkspaceSpec,
    /// Copy and setup completed. False until they do; a turn that finds it
    /// false runs them (again) first.
    #[serde(default)]
    pub ready: bool,
    /// The paths copied (a matched directory once), relative to the
    /// worktree; left out of snapshots.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub copied: Vec<String>,
    /// What setup left in the worktree that git does not track (a created
    /// directory once), and each copied file it changed, relative to it:
    /// what a branch that inherits this setup from a sandbox snapshot gets
    /// copied into its own worktree.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub produced: Vec<String>,
    /// The prepared environment its setup built or came from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// What its worktree took from its warm pool, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<crate::pool::PoolClaim>,
}

impl WorkspaceState {
    pub fn new(spec: WorkspaceSpec) -> WorkspaceState {
        WorkspaceState {
            spec,
            ready: false,
            copied: Vec::new(),
            produced: Vec::new(),
            environment: None,
            pool: None,
        }
    }
}

/// The paths a branch's snapshots leave out.
pub(crate) fn excluded(record: &Record) -> Vec<String> {
    record
        .workspace
        .as_ref()
        .map(|w| w.copied.clone())
        .unwrap_or_default()
}

/// What only a branch's worktree has. See [`crate::Branch::left_behind`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct LeftBehind {
    /// The paths changed since the branch's last turn, whose end commits what
    /// is there, that nobody committed. A submodule is one of them while it
    /// has changes of its own, which no turn commits. Files that git ignores,
    /// or that were copied there for the agent, are not.
    pub uncommitted: Vec<String>,
    /// The submodules with commits that nobody pushed, as far as git knows.
    /// The branch has at most the ids of those commits.
    pub submodules: Vec<String>,
    /// The same of submodules that are not checked out any more: the git
    /// directories that still have the commits, and that go with the worktree.
    pub not_checked_out: Vec<String>,
    /// The folders that are git repositories of their own, and no submodules.
    /// The branch has the id of a commit there, and none of the files.
    pub repositories: Vec<String>,
}

impl LeftBehind {
    /// Whether it is nothing.
    pub fn is_empty(&self) -> bool {
        *self == LeftBehind::default()
    }
}

/// How long a look at a worktree may take. An agent can leave files there that
/// git waits on for ever, and a large repository on a slow disk needs its time.
pub(crate) const LOOK: Duration = Duration::from_secs(5 * 60);

/// What the worktree of `record`'s branch has that the branch has not.
pub(crate) fn left_behind(yard: &Yard, record: &Record) -> Result<LeftBehind, Error> {
    let name = crate::names::validate(&record.info.name)?;
    let own = &record.info.worktree;
    let gone = |folder: &Path| matches!(folder.try_exists(), Ok(false));
    // A removal deletes the folder that has the branch checked out. Git still
    // has one on its list that somebody deleted.
    let not_elsewhere = || {
        let _lock = git::lock();
        match yard.repo.workspace(&name).map_err(git::error)? {
            Some(other) if !gone(&other.path) => Err(Error::State(format!(
                "{} is checked out in {}, and not in its own folder {}",
                record.info.git_branch,
                other.path.display(),
                own.display()
            ))),
            _ => Ok(()),
        }
    };
    if gone(own) {
        not_elsewhere()?;
    }
    let base = Commit(record.info.base.clone());
    let workspace = yard
        .repo
        .workspace_on_record(name.clone(), own.clone(), base)
        .excluding(excluded(record));
    let look = workspace.look(LOOK);
    let look = look.and_then(|look| Ok((look.uncommitted()?, look)));
    let (uncommitted, look) = match look {
        Err(GitError::NotOnBranch { expected, actual }) => {
            not_elsewhere()?;
            let on = actual.as_deref().unwrap_or("no branch");
            let own = own.display();
            let why = format!("{own} has {on} checked out, and not {expected}");
            return Err(Error::State(why));
        }
        found => found.map_err(git::error)?,
    };
    let mut left = LeftBehind {
        uncommitted,
        ..LeftBehind::default()
    };
    for inner in look.inner_repositories().map_err(git::error)? {
        let named = match inner.has {
            OnlyThere::Changes => &mut left.uncommitted,
            OnlyThere::Commits => &mut left.submodules,
            OnlyThere::CommitsNotCheckedOut => &mut left.not_checked_out,
            OnlyThere::Everything => &mut left.repositories,
        };
        // One may have a new commit, which is a change here, and more.
        if !named.contains(&inner.path) {
            named.push(inner.path);
        }
    }
    // In a task's own repository, those that git is told to leave alone.
    left.uncommitted
        .extend(crate::tasks::large_changes(yard, own, &look)?);
    Ok(left)
}

/// Which part of the lifecycle an [`Activity::Workspace`] event reports.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspacePhase {
    /// Untracked files copied into the new worktree.
    Copy,
    /// The setup commands, before the first turn.
    Setup,
    /// The teardown commands, at removal.
    Teardown,
    /// A named run script, from `by workspace run`.
    Run,
}

/// Where a workspace phase's commands ran.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RanIn {
    /// On this host, in the worktree.
    Host,
    /// In the branch's sandbox, through its provider.
    Sandbox,
}

/// What one phase of a branch's workspace lifecycle did.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceReport {
    pub phase: WorkspacePhase,
    pub ok: bool,
    /// The commands that ran, in order, up to and including one that failed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<String>,
    /// Paths copied, relative to the repository root; a directory a glob
    /// matched is named once for everything copied under it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub copied: Vec<String>,
    /// Paths or globs not copied, each with why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<String>,
    /// The last command's exit code; `None` when it was killed or never
    /// started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// The commands' combined standard output and error, at most its last
    /// [`OUTPUT_TAIL`] bytes.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub output: String,
    /// Why it failed when no exit code says so: a timeout, a cancel, a
    /// command that could not start, scripts denied on this yard.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub duration_ms: u64,
    /// The branch's reserved port, as the commands saw it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Where the commands ran: on this host, or in the sandbox the
    /// branch's harness runs in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ran_in: Option<RanIn>,
    /// Setup did not run for this branch: it inherited another branch's,
    /// with a sandbox branched from that branch's (a fork from a sandbox
    /// snapshot, or a fan whose setup ran once), named here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_from: Option<String>,
    /// The prepared environment setup built, or that stood in for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<Box<crate::environments::EnvironmentUse>>,
    /// Whether the branch's worktree came from its warm pool (a hit) or
    /// not (a miss, with why), and when the branch was asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pool: Option<Box<crate::PoolUse>>,
}

impl WorkspaceReport {
    /// A report of `phase` that has not run anything yet.
    pub fn new(phase: WorkspacePhase, port: Option<u16>) -> WorkspaceReport {
        WorkspaceReport {
            phase,
            ok: true,
            commands: Vec::new(),
            copied: Vec::new(),
            refused: Vec::new(),
            exit_code: None,
            output: String::new(),
            error: None,
            duration_ms: 0,
            port,
            ran_in: None,
            inherited_from: None,
            environment: None,
            pool: None,
        }
    }

    /// One line on why it failed, for a branch's status.
    pub fn failure(&self) -> String {
        // No command ran when `shell_setup` failed first: its error says so.
        let what = match self.phase {
            WorkspacePhase::Copy => "copying files ".to_owned(),
            WorkspacePhase::Setup | WorkspacePhase::Teardown | WorkspacePhase::Run => self
                .commands
                .last()
                .map_or_else(String::new, |c| format!("`{c}` ")),
        };
        let how = match (&self.error, self.exit_code) {
            (Some(error), _) => error.clone(),
            (None, Some(code)) => format!("exited with status {code}"),
            (None, None) => "failed".to_owned(),
        };
        let phase = match self.phase {
            WorkspacePhase::Copy | WorkspacePhase::Setup => "workspace setup",
            WorkspacePhase::Teardown => "workspace teardown",
            WorkspacePhase::Run => "workspace run script",
        };
        format!("{phase} failed: {what}{how}; its output is in the branch's log")
    }
}

/// A branch's workspace as [`crate::Yard::workspace`] reports it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    pub branch: String,
    pub worktree: PathBuf,
    /// What the branch was created with; `None` when it has no workspace
    /// lifecycle.
    pub spec: Option<WorkspaceSpec>,
    /// Copy and setup completed.
    pub ready: bool,
    /// Paths copied, relative to the worktree (a matched directory once).
    pub copied: Vec<String>,
    /// The branch's reserved port, if one is reserved.
    pub port: Option<u16>,
}

/// The first port to try for `branch` of the repository at `root`, spread
/// over [`PORT_RANGE`] so branches of different repositories rarely start
/// from the same one.
pub(crate) fn port_start(root: &Path, branch: &str) -> u16 {
    let hash = blake3::hash(format!("{}\0{branch}", root.display()).as_bytes());
    let bytes = hash.as_bytes();
    let n = u16::from_le_bytes([bytes[0], bytes[1]]);
    let (low, high) = PORT_RANGE;
    low + n % (high - low + 1)
}

/// Whether nothing on this host listens on `port`.
pub(crate) fn port_free(port: u16) -> bool {
    TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// The next port to try after `port`, wrapping within [`PORT_RANGE`].
pub(crate) fn next_port(port: u16) -> u16 {
    let (low, high) = PORT_RANGE;
    match port >= high {
        true => low,
        false => port + 1,
    }
}

/// Reserve `branch`'s port, or return the one it has.
pub(crate) fn reserve_port(store: &Store, root: &Path, branch: &str) -> Result<u16, Error> {
    store
        .ports()
        .reserve_port(branch, port_start(root, branch), &port_free)
}

/// `vars` with the spec's own variables before them, expanded against
/// them: the branch's variables win over the spec's.
pub(crate) fn with_spec_env(
    spec: &WorkspaceSpec,
    vars: Vec<(String, String)>,
) -> Vec<(String, String)> {
    let mut env = spec.expanded_env(&vars);
    env.extend(vars);
    env
}

/// [`with_spec_env`], with what the spec's `shell_setup` adds or changes
/// between the spec's variables and the branch's: the environment a
/// script on this host runs with. `Err` says why `shell_setup` failed.
pub(crate) fn script_env(
    spec: &WorkspaceSpec,
    worktree: &Path,
    vars: Vec<(String, String)>,
    cancel: &dyn Fn() -> Option<String>,
) -> Result<Vec<(String, String)>, String> {
    let mut env = spec.expanded_env(&vars);
    if let Some(snippet) = &spec.shell_setup {
        let mut start = env.clone();
        start.extend(vars.iter().cloned());
        env.extend(shell_env(snippet, worktree, &start, cancel)?);
    }
    env.extend(vars);
    Ok(env)
}

/// How long `shell_setup` may run before it is killed and what needed it
/// fails.
pub const SHELL_SETUP_TIMEOUT: Duration = Duration::from_secs(60);
/// How long, once the snippet's shell has exited, its output may take to
/// reach its end before what was read is used.
const SHELL_DRAIN_GRACE: Duration = Duration::from_secs(2);

/// The most of `shell_setup`'s standard error a failure quotes: the last
/// bytes.
const SHELL_SETUP_TAIL: usize = 2048;

/// Variables `shell_setup` never sets: the shell's own bookkeeping, and
/// `HOME`, which Branchyard decides for the harness.
const SHELL_IGNORED: &[&str] = &["_", "SHLVL", "PWD", "OLDPWD", "HOME"];

/// The script `shell_env` runs: the snippet, its output sent to standard
/// error so standard output carries only the environment, then the
/// environment, NUL-separated, so a value may hold a newline.
const SHELL_CAPTURE: &str = "eval \"$1\" >&2 || exit; exec env -0";

/// The variables `snippet` adds or changes: it runs with `/bin/sh -c` in
/// `cwd`, with this process's environment (minus inherited Branchyard and
/// parent-session variables) and `env` over it, and its resulting
/// environment is compared with the one it started with. Never a
/// Branchyard or parent-session variable, nor one of [`SHELL_IGNORED`];
/// a variable it unsets is not reported. `Err` names the snippet, how it
/// failed and the tail of its standard error: a non-zero exit, a timeout
/// ([`SHELL_SETUP_TIMEOUT`]), a cancel, or no `sh` to run it.
pub(crate) fn shell_env(
    snippet: &str,
    cwd: &Path,
    env: &[(String, String)],
    cancel: &dyn Fn() -> Option<String>,
) -> Result<Vec<(String, String)>, String> {
    use std::os::unix::process::CommandExt;
    // Captured from this process and replayed onto a cleared environment:
    // what the process hides from its children is left out here too.
    let hidden = branchyard_support::child::hidden();
    let mut start: BTreeMap<String, String> = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .filter(|(name, _)| {
            !harness::is_branchyard_variable(name)
                && !harness::is_parent_session_variable(name)
                && !hidden.contains(name)
        })
        .collect();
    for (name, value) in env {
        start.insert(name.clone(), value.clone());
    }
    // Nor does the snippet start with a control plane's token, under a name
    // this process has it or one the table gave it.
    start.retain(|_, value| branchyard_support::child::guarded(value).is_none());
    let fail = |how: String, stderr: &[u8]| {
        let text = String::from_utf8_lossy(stderr);
        let text = text.trim();
        let cut = text
            .char_indices()
            .map(|(at, _)| at)
            .find(|at| text.len() - at <= SHELL_SETUP_TAIL)
            .unwrap_or(text.len());
        match &text[cut..] {
            "" => format!("shell_setup `{snippet}` {how}"),
            tail => format!("shell_setup `{snippet}` {how}: {tail}"),
        }
    };
    let mut child = branchyard_support::child::command("/bin/sh")
        .arg("-c")
        .arg(SHELL_CAPTURE)
        .arg("by-shell-setup")
        .arg(snippet)
        .env_clear()
        .envs(&start)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .spawn()
        .map_err(|e| fail(format!("could not start /bin/sh: {e}"), b""))?;
    let pid = child.id();
    let started = proc::start_time(pid).unwrap_or_default();
    // Each pipe is read into a buffer on a thread of its own, which says
    // when it reaches the end. A process the snippet left running outside
    // what `kill_group` can reach (off Linux, once the shell is reaped) may
    // hold a pipe open; the output is complete by then, so the wait for its
    // end is bounded by `SHELL_DRAIN_GRACE` rather than by that process.
    let drain = |pipe: Option<Box<dyn Read + Send>>| {
        let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (done, ended) = std::sync::mpsc::channel::<()>();
        let into = bytes.clone();
        std::thread::spawn(move || {
            if let Some(mut pipe) = pipe {
                let mut chunk = [0u8; 8192];
                loop {
                    match pipe.read(&mut chunk) {
                        Ok(0) => break,
                        Ok(n) => into
                            .lock_recovering("shell_setup output")
                            .extend_from_slice(&chunk[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                        Err(e) => {
                            branchyard_support::best_effort("read shell_setup", Err::<(), _>(e));
                            break;
                        }
                    }
                }
            }
            // The receiver is gone only once the result was taken.
            done.send(()).ok();
        });
        (bytes, ended)
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn Read + Send>),
    );
    let deadline = Instant::now() + SHELL_SETUP_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) => {}
            Err(e) => break Err(format!("could not be waited for: {e}")),
        }
        if Instant::now() >= deadline {
            break Err(format!(
                "timed out after {}s",
                SHELL_SETUP_TIMEOUT.as_secs()
            ));
        }
        if let Some(why) = cancel() {
            break Err(format!("was stopped: {why}"));
        }
        std::thread::sleep(TICK);
    };
    // What it left running in its group would hold its output open.
    proc::kill_group(pid, &started);
    if status.is_err() {
        branchyard_support::best_effort("reap shell_setup", child.wait());
    }
    let drained = Instant::now() + SHELL_DRAIN_GRACE;
    let take = |(bytes, ended): (
        std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
        std::sync::mpsc::Receiver<()>,
    )| {
        // Ended or not, what was read is the output.
        ended
            .recv_timeout(drained.saturating_duration_since(Instant::now()))
            .ok();
        std::mem::take(&mut *bytes.lock_recovering("shell_setup output"))
    };
    let out = take(stdout);
    let err = take(stderr);
    match status {
        Ok(status) if status.success() => {}
        Ok(status) => {
            let how = match status.code() {
                Some(code) => format!("exited with status {code}"),
                None => "was killed by a signal".to_owned(),
            };
            return Err(fail(how, &err));
        }
        Err(how) => return Err(fail(how, &err)),
    }
    let mut changed = Vec::new();
    for entry in out.split(|b| *b == 0).filter(|e| !e.is_empty()) {
        let entry = String::from_utf8_lossy(entry);
        let Some((name, value)) = entry.split_once('=') else {
            continue;
        };
        let ours = harness::is_branchyard_variable(name)
            || harness::is_parent_session_variable(name)
            || SHELL_IGNORED.contains(&name);
        // What the snippet exported with the token in it (read from a
        // file, say) is passed on to nothing.
        let guarded = branchyard_support::child::guarded(value).is_some();
        if !ours && !guarded && start.get(name).map(String::as_str) != Some(value) {
            changed.push((name.to_owned(), value.to_owned()));
        }
    }
    Ok(changed)
}

/// The variables a branch's scripts and harness get.
pub(crate) fn variables(
    yard: &Yard,
    branch: &str,
    worktree: &Path,
    port: Option<u16>,
) -> Vec<(String, String)> {
    let mut vars = vec![
        (crate::ENV_BRANCH.to_owned(), branch.to_owned()),
        (ENV_WORKTREE.to_owned(), worktree.display().to_string()),
        (crate::ENV_ROOT.to_owned(), yard.root.display().to_string()),
    ];
    if let Some(port) = port {
        vars.push((ENV_PORT.to_owned(), port.to_string()));
    }
    vars
}

/// Where a branch's setup commands run.
pub(crate) enum Runner<'a> {
    /// On this host, in the worktree.
    Host,
    /// In the turn's sandbox, through its provider, in `cwd` (where the
    /// worktree is in the sandbox). `mounted`: the worktree is this host's,
    /// mounted, so what setup leaves in it is seen here.
    Sandbox {
        provider: &'a dyn branchyard_sandbox::SandboxProvider,
        name: &'a str,
        cwd: String,
        mounted: bool,
    },
}

/// Setup this branch does not run, because its sandbox was branched from
/// another branch's that had run it.
pub(crate) struct Inherit {
    /// The branch whose setup this is.
    pub from: String,
    /// Its worktree on this host, to copy what its setup produced from;
    /// `None` when the worktree is not mounted (the outputs are already in
    /// the branched sandbox).
    pub worktree: Option<PathBuf>,
    /// What its setup produced or changed, relative to its worktree.
    pub produced: Vec<String>,
    /// The prepared environment it is, when it is one.
    pub environment: Option<Box<crate::environments::EnvironmentUse>>,
}

/// Prepare the worktree of the turn's branch when its workspace is not
/// ready: reserve its port, copy, and run setup (where `runner` says, or
/// not at all when `inherit` says another branch's already reached this
/// one's sandbox), as the journaled `setup` step. `Ok(Err(reason))` fails
/// the branch; the report is recorded either way. Stops early, and fails,
/// when the turn is cancelled or its lease lost.
pub(crate) fn prepare(
    yard: &Yard,
    record: &mut Record,
    fence: &Fence,
    recorder: &mut Recorder,
    lost: &dyn Fn() -> bool,
    runner: &Runner<'_>,
    inherit: Option<&Inherit>,
) -> Result<Result<(), String>, Error> {
    let Some(state) = record.workspace.clone() else {
        return Ok(Ok(()));
    };
    if state.ready {
        return Ok(Ok(()));
    }
    let store = yard.store();
    let name = record.info.name.clone();
    let worktree = record.info.worktree.clone();
    if !worktree.is_dir() {
        // The `create` step failed and already said so.
        return Ok(Ok(()));
    }
    let port = reserve_port(&store, &yard.root, &name)?;
    let marker = format!(
        "{}-{}-{}-setup",
        store.owner().id,
        fence.incarnation,
        fence.generation
    );
    let sandbox = match runner {
        Runner::Host => None,
        Runner::Sandbox { name, .. } => Some(name.to_string()),
    };
    let intent = json!({
        "copy": state.spec.copy,
        "setup": state.spec.setup,
        "port": port,
        "spawn": marker,
        "host": proc::host(),
        "sandbox": sandbox,
        "inherited_from": inherit.map(|i| i.from.clone()),
        "prepare": state.spec.prepare,
    });
    // A pending intent is an earlier attempt of this turn that stopped
    // midway; setup is idempotent, so it runs again.
    if let Begun::Done(_) = store
        .backend()
        .begin_step(fence, fence.turn, STEP_SETUP, &intent)?
    {
        return Ok(Ok(()));
    }
    let copied = copy(&yard.root, &worktree, &state.spec.copy, Some(port));
    let copied_ok = copied.ok;
    let mut copied_paths = copied.copied.clone();
    if !state.spec.copy.is_empty() || !copied.copied.is_empty() || !copied.refused.is_empty() {
        recorder.record(Activity::Workspace(copied.clone()))?;
    }
    let mut outcome = json!({ "ok": copied_ok, "copied": copied_paths });
    let mut produced = Vec::new();
    let mut environment = None;
    let cancel = || {
        if lost() {
            return Some("its engine lost the branch's lease".to_owned());
        }
        store
            .backend()
            .cancel_requested(fence)
            .ok()
            .flatten()
            .map(|by| format!("cancelled {}", crate::operations::actor_text(&by)))
    };
    // What the worktree took from its warm pool, on the setup report.
    let pool_use = state.pool.as_ref().map(|p| Box::new(p.used.clone()));
    let result = if !copied_ok {
        Err(copied.failure())
    } else if let Some(inherit) = inherit {
        let mut report = WorkspaceReport::new(WorkspacePhase::Setup, Some(port));
        report.inherited_from = Some(inherit.from.clone());
        report.ran_in = Some(RanIn::Sandbox);
        report.environment = inherit.environment.clone();
        environment = inherit
            .environment
            .as_ref()
            .map(|e| e.used.clone().unwrap_or_else(|| e.key.clone()));
        if let Some(from) = &inherit.worktree {
            if let Err(error) = replicate(from, &worktree, &inherit.produced, &copied_paths) {
                report.ok = false;
                report.error = Some(format!(
                    "could not copy what {}'s setup produced: {error}",
                    inherit.from
                ));
            }
        }
        produced = inherit.produced.clone();
        outcome = json!({
            "ok": report.ok,
            "copied": copied_paths,
            "inherited_from": inherit.from,
        });
        let failed = (!report.ok).then(|| report.failure());
        recorder.record(Activity::Workspace(report))?;
        match failed {
            Some(reason) => Err(reason),
            None => Ok(()),
        }
    } else if state.spec.setup.is_empty() {
        if pool_use.is_some() {
            let mut report = WorkspaceReport::new(WorkspacePhase::Setup, Some(port));
            report.ran_in = Some(RanIn::Host);
            report.pool = pool_use;
            recorder.record(Activity::Workspace(report))?;
        }
        Ok(())
    } else if yard.hub.scripts_denied() {
        let mut report = WorkspaceReport::new(WorkspacePhase::Setup, Some(port));
        report.ok = false;
        report.error = Some(DENIED.to_owned());
        outcome = json!({ "ok": false, "copied": copied_paths, "error": report.error });
        let reason = report.failure();
        recorder.record(Activity::Workspace(report))?;
        Err(reason)
    } else {
        let setup = Setup {
            yard,
            runner,
            spec: &state.spec,
            worktree: &worktree,
            name: &name,
            port,
            marker: &marker,
            fence,
            copied: &copied_paths,
            cancel: &cancel,
            pool: state.pool.as_ref(),
        };
        let host_environment = state.spec.prepare && matches!(runner, Runner::Host);
        let mut links = Vec::new();
        let (mut report, made, key) = match host_environment {
            true => prepared(&setup, recorder, &mut links)?,
            false => {
                let mut report = WorkspaceReport::new(WorkspacePhase::Setup, Some(port));
                let made = setup.run(&mut report)?;
                // A sandboxed branch's environment is a snapshot of its
                // sandbox, taken now that setup has run in it.
                let key = match (&state.spec.prepare, runner) {
                    (true, Runner::Sandbox { .. }) => crate::environments::after_sandbox_setup(
                        yard,
                        record,
                        fence,
                        runner,
                        &made,
                        &mut report,
                    ),
                    _ => None,
                };
                (report, made, key)
            }
        };
        for link in links {
            if !copied_paths.contains(&link) {
                copied_paths.push(link);
            }
        }
        produced = made;
        environment = key;
        outcome = json!({
            "ok": report.ok,
            "copied": copied_paths,
            "exit_code": report.exit_code,
            "error": report.error,
            "environment": environment,
        });
        report.pool = pool_use;
        let failed = (!report.ok).then(|| report.failure());
        recorder.record(Activity::Workspace(report))?;
        match failed {
            Some(reason) => Err(reason),
            None => Ok(()),
        }
    };
    if let Some(workspace) = record.workspace.as_mut() {
        workspace.copied = copied_paths;
        workspace.ready = result.is_ok();
        workspace.produced = produced;
        workspace.environment = environment;
    }
    store.write_fenced(record, fence)?;
    store
        .backend()
        .finish_step(fence, fence.turn, STEP_SETUP, &outcome)?;
    Ok(result)
}

/// Everything running a branch's setup needs.
pub(crate) struct Setup<'a> {
    pub yard: &'a Yard,
    pub runner: &'a Runner<'a>,
    pub spec: &'a WorkspaceSpec,
    pub worktree: &'a Path,
    pub name: &'a str,
    pub port: u16,
    pub marker: &'a str,
    pub fence: &'a Fence,
    /// The paths copy placed.
    pub copied: &'a [String],
    pub cancel: &'a dyn Fn() -> Option<String>,
    /// What the worktree took from its warm pool.
    pub pool: Option<&'a crate::pool::PoolClaim>,
}

impl Setup<'_> {
    /// Run setup where the runner says, into `report`; returns what it
    /// produced (when the worktree can be seen here).
    pub fn run(&self, report: &mut WorkspaceReport) -> Result<Vec<String>, Error> {
        let store = self.yard.store();
        let worktree = self.worktree;
        // What setup leaves in the worktree, when it can be seen here.
        let seen = !matches!(self.runner, Runner::Sandbox { mounted: false, .. });
        let before = seen.then(|| (untracked(worktree), fingerprints(worktree, self.copied)));
        match self.runner {
            Runner::Host => {
                report.ran_in = Some(RanIn::Host);
                let env = match script_env(
                    self.spec,
                    worktree,
                    variables(self.yard, self.name, worktree, Some(self.port)),
                    self.cancel,
                ) {
                    Ok(env) => env,
                    Err(why) => {
                        report.ok = false;
                        report.error = Some(why);
                        return Ok(Vec::new());
                    }
                };
                let on_spawn = |row: &ProcessRow| store.backend().record_process(self.fence, row);
                run_commands(
                    report,
                    &self.spec.setup,
                    worktree,
                    &env,
                    Some(self.marker),
                    SETUP_TIMEOUT,
                    &on_spawn,
                    self.cancel,
                )?;
            }
            Runner::Sandbox {
                provider,
                name: sandbox,
                cwd,
                ..
            } => {
                report.ran_in = Some(RanIn::Sandbox);
                // The root and the port are this host's; the worktree
                // is where the sandbox sees it.
                let env = with_spec_env(
                    self.spec,
                    vec![
                        (crate::ENV_BRANCH.to_owned(), self.name.to_owned()),
                        (ENV_WORKTREE.to_owned(), cwd.clone()),
                        (ENV_PORT.to_owned(), self.port.to_string()),
                    ],
                );
                run_in_sandbox(
                    report,
                    &self.spec.setup,
                    InSandbox {
                        provider: *provider,
                        sandbox,
                        cwd,
                        env: &env,
                        timeout: SETUP_TIMEOUT,
                        cancel: self.cancel,
                    },
                );
            }
        }
        let Some((before, copies)) = before else {
            return Ok(Vec::new());
        };
        let copied: BTreeSet<&String> = self.copied.iter().collect();
        let mut paths: BTreeSet<String> = untracked(worktree)
            .into_iter()
            .filter(|p| !before.contains(p) && !copied.contains(p))
            .collect();
        // A copied file setup changed (a `.env` it appended to): an
        // inheritor must get setup's version, not the copy.
        let after = fingerprints(worktree, self.copied);
        paths.extend(
            copies
                .into_iter()
                .filter(|(path, print)| after.get(path).is_some_and(|now| now != print))
                .map(|(path, _)| path),
        );
        Ok(paths.into_iter().collect())
    }
}

/// Setup on this host with `prepare`: restore the key's environment, or
/// build it (setup, then capture), or, when the key's build failed, restore
/// the last good one of its recipe. Returns the report to record, what the
/// worktree has from setup, and the environment used. Shared paths are
/// added to `excluded` (they are links into `.branchyard`, and must never
/// reach a snapshot).
#[allow(clippy::expect_used)] // ratchet: branchyard
fn prepared(
    setup: &Setup<'_>,
    recorder: &mut Recorder,
    excluded: &mut Vec<String>,
) -> Result<(WorkspaceReport, Vec<String>, Option<String>), Error> {
    use crate::environments::{self as envs, EnvironmentOrigin, Plan};
    let root = &setup.yard.root;
    let mut report = WorkspaceReport::new(WorkspacePhase::Setup, Some(setup.port));
    report.ran_in = Some(RanIn::Host);
    let started = Instant::now();
    let restore = |report: &mut WorkspaceReport,
                   excluded: &mut Vec<String>,
                   info: &envs::EnvironmentInfo,
                   mut used: envs::EnvironmentUse| {
        match envs::restore(root, info, setup.worktree, &setup.spec.share) {
            Ok((method, shared)) => {
                used.method = method.map(|m| m.as_str().to_owned());
                used.built_by = Some(info.built_by.clone());
                for path in &shared {
                    if !excluded.contains(path) {
                        excluded.push(path.clone());
                    }
                }
                used.shared = shared;
                report.environment = Some(Box::new(used));
                report.ok = true;
                Some(info.key.clone())
            }
            Err(why) => {
                report.ok = false;
                report.error = Some(why);
                report.environment = Some(Box::new(used));
                None
            }
        }
    };
    let plan = match envs::plan(root, setup.spec, setup.worktree, setup.cancel) {
        Ok(plan) => plan,
        Err(why) => {
            report.ok = false;
            report.error = Some(why);
            return Ok((report, Vec::new(), None));
        }
    };
    // A worktree from a warm pool already holds an environment: the one
    // the plan wants (nothing to restore), or another, whose files go
    // before this one is placed or built.
    let slot = setup.pool.filter(|p| p.used.slot.is_some());
    let in_slot = |info: &envs::EnvironmentInfo| {
        slot.and_then(|p| p.key.as_deref()) == Some(info.key.as_str())
    };
    let from_slot = |report: &mut WorkspaceReport,
                     excluded: &mut Vec<String>,
                     info: &envs::EnvironmentInfo,
                     mut used: envs::EnvironmentUse| {
        let claim = slot.expect("checked by in_slot");
        used.method = claim.method.clone();
        used.built_by = Some(info.built_by.clone());
        for path in &claim.shared {
            if !excluded.contains(path) {
                excluded.push(path.clone());
            }
        }
        used.shared = claim.shared.clone();
        envs::touch(root, info);
        report.environment = Some(Box::new(used));
        Some(info.key.clone())
    };
    let reused = match &plan {
        Plan::Restore(info) | Plan::LastGood { good: info, .. } => in_slot(info),
        Plan::Build { .. } => false,
    };
    if let (Some(claim), false) = (slot, reused) {
        envs::clear_failed(setup.worktree, &claim.produced, setup.copied);
        envs::clear_failed(setup.worktree, &claim.shared, setup.copied);
    }
    match plan {
        Plan::Restore(info) => {
            let used = envs::new_use(&info.key, EnvironmentOrigin::Restored);
            let key = match reused {
                true => from_slot(&mut report, excluded, &info, used),
                false => restore(&mut report, excluded, &info, used),
            };
            report.duration_ms = started.elapsed().as_millis() as u64;
            Ok((report, info.produced.clone(), key))
        }
        Plan::LastGood { key, good, reason } => {
            let mut used = envs::new_use(&key, EnvironmentOrigin::LastGood);
            used.used = Some(good.key.clone());
            used.reason = Some(reason);
            let used_key = match reused {
                true => from_slot(&mut report, excluded, &good, used),
                false => restore(&mut report, excluded, &good, used),
            };
            report.duration_ms = started.elapsed().as_millis() as u64;
            Ok((report, good.produced.clone(), used_key))
        }
        Plan::Build {
            key,
            recipe,
            inputs,
            lock,
        } => {
            let made = setup.run(&mut report)?;
            if !report.ok {
                let reason = report.failure();
                envs::record_failure(
                    root,
                    setup.spec,
                    envs::Failed {
                        key: &key,
                        recipe: &recipe,
                        place: envs::HOST,
                        inputs,
                        branch: setup.name,
                        reason: &reason,
                    },
                );
                drop(lock);
                // Its own build failed: the last good one of its recipe
                // stands in, and says so.
                let Some(good) = envs::last_good(root, &recipe, &key) else {
                    return Ok((report, made, None));
                };
                recorder.record(Activity::Workspace(report))?;
                envs::clear_failed(setup.worktree, &made, setup.copied);
                let mut fallback = WorkspaceReport::new(WorkspacePhase::Setup, Some(setup.port));
                fallback.ran_in = Some(RanIn::Host);
                let mut used = envs::new_use(&key, EnvironmentOrigin::LastGood);
                used.used = Some(good.key.clone());
                used.reason = Some(format!("its own build failed: {reason}"));
                let used_key = restore(&mut fallback, excluded, &good, used);
                return Ok((fallback, good.produced.clone(), used_key));
            }
            let captured = envs::capture(
                envs::Capture {
                    root,
                    spec: setup.spec,
                    key: &key,
                    recipe: &recipe,
                    place: envs::HOST,
                    inputs,
                    branch: setup.name,
                    worktree: Some(setup.worktree),
                    produced: &made,
                    snapshot: None,
                },
                Some((&setup.yard.store(), setup.fence)),
                None,
            );
            drop(lock);
            match captured {
                Ok(info) => {
                    let used = envs::new_use(&key, EnvironmentOrigin::Built);
                    let exit_code = report.exit_code;
                    let key = restore(&mut report, excluded, &info, used);
                    report.exit_code = exit_code;
                    envs::prune_after_build(setup.yard);
                    Ok((report, info.produced, key))
                }
                Err((why, _)) => {
                    // What setup made is back in the worktree: the branch
                    // goes on, without an environment for the next one.
                    let mut used = envs::new_use(&key, EnvironmentOrigin::NotKept);
                    used.reason = Some(why);
                    report.environment = Some(Box::new(used));
                    Ok((report, made, None))
                }
            }
        }
    }
}

/// Every path in `worktree` git does not track, ignored or not, a wholly
/// untracked directory once (with a trailing `/` removed).
pub(crate) fn untracked(worktree: &Path) -> BTreeSet<String> {
    let output = branchyard_support::child::git_command()
        .arg("-C")
        .arg(worktree)
        .args(["ls-files", "-z", "--others", "--directory"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Ok(output) = output else {
        return BTreeSet::new();
    };
    output
        .stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8_lossy(p).trim_end_matches('/').to_owned())
        .collect()
}

/// A fingerprint of each file and symbolic link at or under `paths`
/// (relative to `worktree`), by path: a file named itself is hashed with
/// its mode, a link by its target, and a file under a named directory
/// (a copied `node_modules`, say) by its length, mode and modification
/// time, so as not to read it all twice.
fn fingerprints(worktree: &Path, paths: &[String]) -> BTreeMap<String, u64> {
    use std::hash::{Hash, Hasher};
    fn walk(worktree: &Path, rel: &str, top: bool, out: &mut BTreeMap<String, u64>) {
        let full = worktree.join(rel);
        let Ok(meta) = fs::symlink_metadata(&full) else {
            return;
        };
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        if meta.is_dir() {
            let Ok(entries) = fs::read_dir(&full) else {
                return;
            };
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                walk(worktree, &format!("{rel}/{name}"), false, out);
            }
            return;
        } else if meta.file_type().is_symlink() {
            fs::read_link(&full).ok().hash(&mut hasher);
        } else {
            #[cfg(unix)]
            std::os::unix::fs::PermissionsExt::mode(&meta.permissions()).hash(&mut hasher);
            meta.len().hash(&mut hasher);
            if top {
                fs::read(&full).ok().hash(&mut hasher);
            } else {
                meta.modified().ok().hash(&mut hasher);
            }
        }
        out.insert(rel.to_owned(), hasher.finish());
    }
    let mut out = BTreeMap::new();
    for rel in paths {
        if check_relative(rel) {
            walk(worktree, rel, true, &mut out);
        }
    }
    out
}

/// Copy each of `paths` (relative) from `from` into `to`, keeping modes and
/// symbolic links, where `to` does not have it yet or has it only because
/// it is (or is under) one of `placed`, the paths copy just put there:
/// those get the source's version, which its setup may have changed.
pub(crate) fn replicate(
    from: &Path,
    to: &Path,
    paths: &[String],
    placed: &[String],
) -> Result<(), String> {
    for rel in paths {
        if !check_relative(rel) {
            return Err(format!("{rel:?} is not a path inside the worktree"));
        }
        let source = from.join(rel);
        let target = to.join(rel);
        if source.symlink_metadata().is_err() {
            continue;
        }
        if let Ok(meta) = target.symlink_metadata() {
            let was_placed = placed
                .iter()
                .any(|p| rel == p || rel.starts_with(&format!("{p}/")));
            if !was_placed || meta.is_dir() {
                continue;
            }
            fs::remove_file(&target).map_err(|e| format!("{}: {e}", target.display()))?;
        }
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        let status = branchyard_support::child::command("cp")
            .arg("-a")
            .arg(&source)
            .arg(&target)
            .stdin(Stdio::null())
            .status()
            .map_err(|e| format!("cp: {e}"))?;
        if !status.success() {
            return Err(format!("cp -a {rel} failed with {status}"));
        }
    }
    Ok(())
}

fn check_relative(rel: &str) -> bool {
    let path = Path::new(rel);
    !rel.is_empty() && path.components().all(|c| matches!(c, Component::Normal(_)))
}

/// Why a yard that denies workspace scripts did not run them.
pub(crate) const DENIED: &str = "workspace scripts are not allowed here: the server running this \
     branch runs a repository's scripts only when its operator allows them \
     (allow_workspace_scripts)";

/// Run the branch's teardown in its worktree, best-effort, and return its
/// report; `None` when it has none or the worktree is gone. Its processes
/// are recorded under `fence` when one is given, so recovery kills them.
pub(crate) fn teardown(
    yard: &Yard,
    record: &Record,
    fence: Option<&Fence>,
) -> Result<Option<WorkspaceReport>, Error> {
    let Some(state) = &record.workspace else {
        return Ok(None);
    };
    let worktree = &record.info.worktree;
    if state.spec.teardown.is_empty() || !worktree.is_dir() {
        return Ok(None);
    }
    let store = yard.store();
    let port = store.ports().port(&record.info.name)?;
    let mut report = WorkspaceReport::new(WorkspacePhase::Teardown, port);
    if yard.hub.scripts_denied() {
        report.ok = false;
        report.error = Some(DENIED.to_owned());
        return Ok(Some(report));
    }
    // A sandboxed branch's teardown runs in a sandbox of its own, as its
    // setup did: its kept one when it has one, else a fresh one.
    if let (Some(fence), true) = (fence, crate::placement::sandboxed(record.provider.as_ref())) {
        report.ran_in = Some(RanIn::Sandbox);
        let plan = crate::placement::SandboxPlan::Default;
        match crate::placement::Placement::prepare(yard, record, fence, &plan) {
            Ok(mut placement) => {
                if let Some((provider, name)) = placement.sandbox() {
                    let cwd = placement.cwd();
                    // As for setup: the worktree where the sandbox sees it,
                    // the port, and not this host's root.
                    let mut env = vec![
                        (crate::ENV_BRANCH.to_owned(), record.info.name.clone()),
                        (ENV_WORKTREE.to_owned(), cwd.clone()),
                    ];
                    if let Some(port) = port {
                        env.push((ENV_PORT.to_owned(), port.to_string()));
                    }
                    let env = with_spec_env(&state.spec, env);
                    run_in_sandbox(
                        &mut report,
                        &state.spec.teardown,
                        InSandbox {
                            provider,
                            sandbox: name,
                            cwd: &cwd,
                            env: &env,
                            timeout: TEARDOWN_TIMEOUT,
                            cancel: &|| None,
                        },
                    );
                }
                if let Some(warning) = placement.discard() {
                    report.error.get_or_insert(warning);
                }
            }
            Err(why) => {
                report.ok = false;
                report.error = Some(format!("could not get a sandbox to run it in: {why}"));
            }
        }
        return Ok(Some(report));
    }
    report.ran_in = Some(RanIn::Host);
    let env = match script_env(
        &state.spec,
        worktree,
        variables(yard, &record.info.name, worktree, port),
        &|| None,
    ) {
        Ok(env) => env,
        Err(why) => {
            report.ok = false;
            report.error = Some(why);
            return Ok(Some(report));
        }
    };
    let on_spawn = |row: &ProcessRow| match fence {
        Some(fence) => store.backend().record_process(fence, row),
        None => Ok(()),
    };
    run_commands(
        &mut report,
        &state.spec.teardown,
        worktree,
        &env,
        None,
        TEARDOWN_TIMEOUT,
        &on_spawn,
        &|| None,
    )?;
    Ok(Some(report))
}

/// Copy the untracked files `globs` match from `root` into `worktree`. See
/// the module documentation for what is refused. Not ok when a glob itself
/// is refused or a file could not be written.
pub(crate) fn copy(
    root: &Path,
    worktree: &Path,
    globs: &[String],
    port: Option<u16>,
) -> WorkspaceReport {
    let started = Instant::now();
    let mut report = WorkspaceReport::new(WorkspacePhase::Copy, port);
    let (root, worktree) = match (fs::canonicalize(root), fs::canonicalize(worktree)) {
        (Ok(root), Ok(worktree)) => (root, worktree),
        (Err(e), _) | (_, Err(e)) => {
            report.ok = false;
            report.error = Some(format!("could not resolve the repository or worktree: {e}"));
            return report;
        }
    };
    let options = glob::MatchOptions {
        case_sensitive: true,
        require_literal_separator: true,
        require_literal_leading_dot: false,
    };
    let mut found = BTreeSet::new();
    let mut matched_dirs = BTreeSet::new();
    for pattern in globs {
        if let Err(why) = check_glob(pattern) {
            report.ok = false;
            report.refused.push(format!("{pattern}: {why}"));
            continue;
        }
        let full = format!(
            "{}/{pattern}",
            glob::Pattern::escape(&root.display().to_string())
        );
        let paths = match glob::glob_with(&full, options) {
            Ok(paths) => paths,
            Err(e) => {
                report.ok = false;
                report.refused.push(format!("{pattern}: {e}"));
                continue;
            }
        };
        for path in paths.flatten() {
            let is_dir = fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir());
            if let (true, Ok(rel)) = (is_dir, path.strip_prefix(&root)) {
                matched_dirs.insert(rel.display().to_string());
            }
            collect(&root, &path, &mut found, &mut report.refused);
        }
    }
    // `.worktreeinclude`: the ignored files and directories it names, as a
    // copy glob's would be, each refused for the same reasons. An entry it
    // cannot honour is named, and fails nothing.
    let included = branchyard_workspace::include::resolve(&root);
    for rel in &included.paths {
        let path = root.join(rel);
        if fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir()) {
            matched_dirs.insert(rel.clone());
        }
        collect(&root, &path, &mut found, &mut report.refused);
    }
    report
        .refused
        .extend(included.skipped.into_iter().map(|why| {
            format!(
                "{}: {why}",
                branchyard_workspace::include::WORKTREE_INCLUDE_FILE
            )
        }));
    let tracked = tracked(&root, &found);
    let mut copied = Vec::new();
    for rel in found.into_iter().filter(|rel| !tracked.contains(rel)) {
        match copy_one(&root, &worktree, &rel) {
            Ok(()) => copied.push(rel),
            Err(why) => {
                report.ok = false;
                report.refused.push(format!("{rel}: {why}"));
            }
        }
    }
    // A directory is named whole only when the branch tracks nothing in
    // it: leaving it out of a snapshot must never drop the agent's edits.
    let whole: BTreeSet<String> = matched_dirs
        .into_iter()
        .filter(|dir| tracks_nothing(&worktree, dir))
        .collect();
    report.copied = collapse(copied, &whole);
    report.duration_ms = started.elapsed().as_millis() as u64;
    report
}

/// `files` with those under a directory a glob matched named once, by
/// that directory: what the event lists and what snapshots leave out, so
/// a copied `node_modules` is one path, not thousands.
fn collapse(files: Vec<String>, dirs: &BTreeSet<String>) -> Vec<String> {
    let under = |file: &str| {
        dirs.iter()
            .filter(|dir| file.starts_with(&format!("{dir}/")))
            .min_by_key(|dir| dir.len())
            .cloned()
    };
    let mut named = BTreeSet::new();
    for file in files {
        named.insert(under(&file).unwrap_or(file));
    }
    named.into_iter().collect()
}

/// Why a copy glob is refused, if it is: it must stay inside the
/// repository.
pub fn check_glob(pattern: &str) -> Result<(), String> {
    if pattern.trim().is_empty() {
        return Err("is empty".into());
    }
    if pattern.starts_with('/') || pattern.starts_with('~') || pattern.starts_with('\\') {
        return Err("must be relative to the repository root".into());
    }
    if Path::new(pattern)
        .components()
        .any(|c| matches!(c, Component::ParentDir))
        || pattern.split('/').any(|part| part == "..")
    {
        return Err("must not leave the repository ('..')".into());
    }
    if pattern
        .split('/')
        .next()
        .is_some_and(|first| first == ".git" || first == ".branchyard")
    {
        return Err("must not reach into .git or .branchyard".into());
    }
    glob::Pattern::new(pattern).map_err(|e| format!("is not a glob: {e}"))?;
    Ok(())
}

/// Add `path` (a match under `root`), or the regular files under it, to
/// `found` as paths relative to `root`, refusing what may not be copied.
fn collect(root: &Path, path: &Path, found: &mut BTreeSet<String>, refused: &mut Vec<String>) {
    let Ok(rel) = path.strip_prefix(root) else {
        refused.push(format!("{}: is outside the repository", path.display()));
        return;
    };
    let rel_text = rel.display().to_string();
    if rel_text.is_empty() {
        return;
    }
    let first = rel.components().next();
    if matches!(first, Some(Component::Normal(c)) if c == ".git" || c == ".branchyard") {
        return;
    }
    // The directory holding it must resolve inside the repository: a glob
    // can pass through a linked directory.
    let inside = path
        .parent()
        .and_then(|p| fs::canonicalize(p).ok())
        .is_some_and(|p| p.starts_with(root));
    if !inside {
        refused.push(format!(
            "{rel_text}: is reached through a link outside the repository"
        ));
        return;
    }
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() {
        refused.push(format!(
            "{rel_text}: is a symbolic link, which is never copied"
        ));
    } else if meta.is_file() {
        found.insert(rel_text);
    } else if meta.is_dir() {
        let Ok(entries) = fs::read_dir(path) else {
            refused.push(format!("{rel_text}: could not be read"));
            return;
        };
        let mut entries: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        entries.sort();
        for entry in entries {
            collect(root, &entry, found, refused);
        }
    } else {
        refused.push(format!("{rel_text}: is not a regular file"));
    }
}

/// Which of `paths` git tracks at `root`.
fn tracked(root: &Path, paths: &BTreeSet<String>) -> BTreeSet<String> {
    let mut tracked = BTreeSet::new();
    let paths: Vec<&String> = paths.iter().collect();
    for chunk in paths.chunks(500) {
        let out = branchyard_support::child::git_command()
            .args(["ls-files", "-z", "--cached", "--"])
            .args(chunk.iter().map(|p| format!(":(literal){p}")))
            .current_dir(root)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        if let Ok(out) = out {
            for path in out.stdout.split(|b| *b == 0).filter(|p| !p.is_empty()) {
                tracked.insert(String::from_utf8_lossy(path).into_owned());
            }
        }
    }
    tracked
}

/// Whether the worktree's branch tracks no file under `dir`.
fn tracks_nothing(worktree: &Path, dir: &str) -> bool {
    branchyard_support::child::git_command()
        .args(["ls-files", "-z", "--cached", "--"])
        .arg(format!(":(literal){dir}"))
        .current_dir(worktree)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|out| out.status.success() && out.stdout.is_empty())
}

fn copy_one(root: &Path, worktree: &Path, rel: &str) -> Result<(), String> {
    let source = root.join(rel);
    let target = worktree.join(rel);
    let parent = target
        .parent()
        .ok_or_else(|| "has no parent directory".to_owned())?;
    fs::create_dir_all(parent).map_err(|e| format!("could not create its directory: {e}"))?;
    // A linked directory in the worktree must not carry the file out of it.
    let inside = fs::canonicalize(parent).is_ok_and(|p| p.starts_with(worktree));
    if !inside {
        return Err("its directory in the worktree is a link outside it".into());
    }
    if fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_symlink() || m.is_dir()) {
        return Err("the worktree already has a link or directory there".into());
    }
    branchyard_support::cleanup_file(&target);
    branchyard_workspace::materialize::clone_file(&source, &target)
        .map(|_| ())
        .map_err(|e| format!("could not be copied: {e}"))
}

/// Run `commands` in order with `sh -c` in `cwd`, stopping at the first
/// that fails, into `report`. Each leads its own process group, which is
#[allow(clippy::too_many_arguments)] // ratchet: branchyard
/// killed at `timeout` or when `cancel` returns a reason.
pub(crate) fn run_commands(
    report: &mut WorkspaceReport,
    commands: &[String],
    cwd: &Path,
    env: &[(String, String)],
    marker: Option<&str>,
    timeout: Duration,
    on_spawn: &dyn Fn(&ProcessRow) -> Result<(), Error>,
    cancel: &dyn Fn() -> Option<String>,
) -> Result<(), Error> {
    use std::os::unix::process::CommandExt;
    let started = Instant::now();
    let deadline = started + timeout;
    let mut output = Tail::default();
    for command in commands {
        report.commands.push(command.clone());
        let (mut reader, writer) = match std::io::pipe() {
            Ok(pipe) => pipe,
            Err(e) => {
                report.ok = false;
                report.error = Some(format!("could not start: {e}"));
                break;
            }
        };
        let spawned = {
            let mut sh = branchyard_support::child::command("sh");
            sh.arg("-c")
                .arg(command)
                .current_dir(cwd)
                .stdin(Stdio::null())
                .process_group(0);
            for (name, _) in std::env::vars_os() {
                if let Some(name) = name.to_str() {
                    if harness::is_branchyard_variable(name)
                        || harness::is_parent_session_variable(name)
                    {
                        sh.env_remove(name);
                    }
                }
            }
            // A value that holds a control plane's token is not given to a
            // script, whoever put it in the table or exported it.
            for (name, value) in env {
                if branchyard_support::child::guarded(value).is_none() {
                    sh.env(name, value);
                }
            }
            if let Some(marker) = marker {
                sh.env(proc::ENV_SPAWN, marker);
            }
            // `sh` holds the pipe's write ends until it is dropped at the
            // end of this block; after that only the child does.
            match writer.try_clone() {
                Ok(out) => {
                    sh.stdout(out).stderr(writer);
                    sh.spawn()
                }
                Err(e) => Err(e),
            }
        };
        let mut child = match spawned {
            Ok(child) => child,
            Err(e) => {
                report.ok = false;
                report.error = Some(format!("could not start sh: {e}"));
                break;
            }
        };
        let pid = child.id();
        let start = proc::start_time(pid).unwrap_or_default();
        on_spawn(&ProcessRow {
            pid,
            pgid: pid,
            start: start.clone(),
            host: proc::host().to_owned(),
        })?;
        // The pipe's write ends live only in the child (and its children):
        // the reader ends when the last of them exits.
        let collector = std::thread::spawn(move || {
            let mut tail = Tail::default();
            let mut buffer = [0u8; 8192];
            loop {
                match reader.read(&mut buffer) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => tail.push(&buffer[..n]),
                }
            }
            tail
        });
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {}
                Err(e) => break Err(format!("could not wait for it: {e}")),
            }
            if Instant::now() >= deadline {
                proc::kill_group(pid, &start);
                branchyard_support::best_effort("reap child", child.wait());
                break Err(format!("timed out after {}s", timeout.as_secs()));
            }
            if let Some(why) = cancel() {
                proc::kill_group(pid, &start);
                branchyard_support::best_effort("reap child", child.wait());
                break Err(format!("stopped: {why}"));
            }
            std::thread::sleep(TICK);
        };
        // What the command left running in its group would hold the pipe
        // open; it goes with the command.
        proc::kill_group(pid, &start);
        if let Ok(tail) = collector.join() {
            output.push(&tail.bytes);
        }
        match status {
            Ok(status) if status.success() => {
                report.exit_code = status.code();
            }
            Ok(status) => {
                report.ok = false;
                report.exit_code = status.code();
                if status.code().is_none() {
                    report.error = Some("was killed by a signal".into());
                }
                break;
            }
            Err(why) => {
                report.ok = false;
                report.error = Some(why);
                break;
            }
        }
    }
    report.output = output.text();
    report.duration_ms = started.elapsed().as_millis() as u64;
    Ok(())
}

/// Where, and under what limits, [`run_in_sandbox`] runs its commands.
pub(crate) struct InSandbox<'a> {
    pub provider: &'a dyn branchyard_sandbox::SandboxProvider,
    pub sandbox: &'a str,
    pub cwd: &'a str,
    pub env: &'a [(String, String)],
    pub timeout: Duration,
    pub cancel: &'a dyn Fn() -> Option<String>,
}

/// [`run_commands`], each command exec'd with `sh -c` in `sandbox`
/// through `provider`, in `cwd`. Each exec is its own process group in the
/// sandbox; it is torn down when the command ends, at `timeout`, or when
/// `cancel` returns a reason. Nothing is recorded as a host process: the
/// sandbox is the turn's journaled `sandbox`, which recovery destroys.
pub(crate) fn run_in_sandbox(report: &mut WorkspaceReport, commands: &[String], at: InSandbox<'_>) {
    let InSandbox {
        provider,
        sandbox,
        cwd,
        env,
        timeout,
        cancel,
    } = at;
    use std::sync::{Arc, Mutex};
    let started = Instant::now();
    let deadline = started + timeout;
    let output = Arc::new(Mutex::new(Tail::default()));
    for command in commands {
        report.commands.push(command.clone());
        let spec = branchyard_sandbox::ExecSpec {
            argv: vec!["sh".into(), "-c".into(), command.clone()],
            cwd: PathBuf::from(cwd),
            // As for a script on this host (`run_commands`): a value that
            // holds a control plane's token is not given to it, whoever put
            // it in the table. The provider's exec inherits nothing here,
            // so this is the whole of what the script is handed.
            env: env
                .iter()
                .filter(|(_, value)| branchyard_support::child::guarded(value).is_none())
                .map(|(n, v)| (n.into(), v.into()))
                .collect(),
            writable: None,
        };
        let mut process = match provider.exec(sandbox, &spec) {
            Ok(process) => process,
            Err(error) => {
                report.ok = false;
                report.error = Some(format!("could not start sh in sandbox {sandbox}: {error}"));
                break;
            }
        };
        drop(process.take_stdin());
        let readers: Vec<_> = [process.take_stdout(), process.take_stderr()]
            .into_iter()
            .flatten()
            .map(|mut pipe| {
                let output = output.clone();
                std::thread::spawn(move || {
                    let mut buffer = [0u8; 8192];
                    loop {
                        match pipe.read(&mut buffer) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => output.lock_recovering("output").push(&buffer[..n]),
                        }
                    }
                })
            })
            .collect();
        let status = loop {
            match process.try_wait() {
                Ok(Some(status)) => break Ok(status),
                Ok(None) => {}
                Err(e) => break Err(format!("could not wait for it: {e}")),
            }
            if Instant::now() >= deadline {
                branchyard_support::best_effort("kill process", process.kill());
                break Err(format!("timed out after {}s", timeout.as_secs()));
            }
            if let Some(why) = cancel() {
                branchyard_support::best_effort("kill process", process.kill());
                break Err(format!("stopped: {why}"));
            }
            std::thread::sleep(TICK);
        };
        // What the command left running in its group would hold its
        // output open; it goes with the command.
        process.teardown();
        for reader in readers {
            branchyard_support::join_reporting("reader", reader);
        }
        match status {
            Ok(status) if status.success() => report.exit_code = status.code,
            Ok(status) => {
                report.ok = false;
                report.exit_code = status.code;
                if status.code.is_none() {
                    report.error = Some(format!("ended with {status}"));
                }
                break;
            }
            Err(why) => {
                report.ok = false;
                report.error = Some(why);
                break;
            }
        }
    }
    report.output = output.lock_recovering("output").text();
    report.duration_ms = started.elapsed().as_millis() as u64;
}

/// The last [`OUTPUT_TAIL`] bytes written.
#[derive(Default)]
struct Tail {
    bytes: Vec<u8>,
}

impl Tail {
    fn push(&mut self, data: &[u8]) {
        self.bytes.extend_from_slice(data);
        if self.bytes.len() > 2 * OUTPUT_TAIL {
            let cut = self.bytes.len() - OUTPUT_TAIL;
            self.bytes.drain(..cut);
        }
    }

    fn text(&self) -> String {
        let start = self.bytes.len().saturating_sub(OUTPUT_TAIL);
        String::from_utf8_lossy(&self.bytes[start..]).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs nothing: every exec is refused after its environment is kept.
    #[derive(Default)]
    struct Recording(std::sync::Mutex<Vec<Vec<(String, String)>>>);

    impl branchyard_sandbox::SandboxProvider for Recording {
        fn capabilities(&self) -> branchyard_sandbox::Capabilities {
            branchyard_sandbox::Capabilities::default()
        }
        fn ensure(
            &self,
            spec: &branchyard_sandbox::SandboxSpec,
        ) -> Result<branchyard_sandbox::SandboxInfo, branchyard_sandbox::ProviderError> {
            Ok(branchyard_sandbox::SandboxInfo {
                name: spec.name.clone(),
                state: branchyard_sandbox::SandboxState::Running,
            })
        }
        fn inspect(
            &self,
            _: &str,
        ) -> Result<Option<branchyard_sandbox::SandboxInfo>, branchyard_sandbox::ProviderError>
        {
            Ok(None)
        }
        fn exec(
            &self,
            _: &str,
            spec: &branchyard_sandbox::ExecSpec,
        ) -> Result<Box<dyn branchyard_sandbox::Process>, branchyard_sandbox::ProviderError>
        {
            let env = spec
                .env
                .iter()
                .map(|(name, value)| {
                    (
                        name.to_string_lossy().into_owned(),
                        value.to_string_lossy().into_owned(),
                    )
                })
                .collect();
            self.0.lock_recovering("recorded").push(env);
            Err(branchyard_sandbox::ProviderError::Runtime(
                "recorded, not run".into(),
            ))
        }
        fn stop(&self, _: &str) -> Result<(), branchyard_sandbox::ProviderError> {
            Ok(())
        }
        fn destroy(&self, _: &str) -> Result<(), branchyard_sandbox::ProviderError> {
            Ok(())
        }
    }

    #[test]
    fn a_script_in_a_sandbox_is_given_no_entry_that_holds_a_guarded_token() {
        // What `[workspace.env]` expanded from this process, as
        // `with_spec_env` hands it over for setup and for teardown.
        const TOKEN: &str = "sandbox-script-token-0123456789";
        branchyard_support::child::guard("ap", TOKEN);
        let env: Vec<(String, String)> = [
            ("GOOGLE_GENERATIVE_AI_API_KEY", TOKEN.to_owned()),
            ("MY_TOKEN", TOKEN.to_owned()),
            ("MY_BEARER", format!("Bearer {TOKEN}")),
            ("MY_OTHER", "harmless".to_owned()),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect();
        let provider = Recording::default();
        for phase in [WorkspacePhase::Setup, WorkspacePhase::Teardown] {
            let mut report = WorkspaceReport::new(phase, None);
            run_in_sandbox(
                &mut report,
                &["env".to_owned()],
                InSandbox {
                    provider: &provider,
                    sandbox: "box",
                    cwd: "/workspace",
                    env: &env,
                    timeout: Duration::from_secs(5),
                    cancel: &|| None,
                },
            );
            // (The stand-in runs nothing, so the phase reports that.)
            assert!(!report.ok);
            assert!(!format!("{report:?}").contains(TOKEN));
        }
        let given = provider.0.lock_recovering("recorded").clone();
        let harmless = vec![("MY_OTHER".to_owned(), "harmless".to_owned())];
        assert_eq!(given, [harmless.clone(), harmless]);
    }

    #[test]
    fn env_values_expand_from_the_branch_then_the_process() {
        let lookup = |name: &str| -> Option<String> {
            match name {
                "BRANCHYARD_WORKTREE" => Some("/w/t".into()),
                "HOME" => Some("/home/me".into()),
                "EMPTY" => Some(String::new()),
                _ => None,
            }
        };
        for (value, expanded) in [
            ("${BRANCHYARD_WORKTREE}/.cache", "/w/t/.cache"),
            ("$HOME/x", "/home/me/x"),
            ("${UNSET:-fallback}", "fallback"),
            ("${EMPTY:-fallback}", "fallback"),
            ("${UNSET}", ""),
            ("$UNSET.", "."),
            ("${HOME:-no}", "/home/me"),
            ("cost $$5 $ and $1", "cost $5 $ and $1"),
            ("plain", "plain"),
            ("${open", "${open"),
        ] {
            assert_eq!(expand(value, &lookup), expanded, "{value}");
        }
        let spec = WorkspaceSpec {
            env: [
                (
                    "APP_HOME".to_owned(),
                    "${BRANCHYARD_WORKTREE}/.app".to_owned(),
                ),
                ("MODE".to_owned(), "dev".to_owned()),
            ]
            .into_iter()
            .collect(),
            ..WorkspaceSpec::default()
        };
        let vars = vec![("BRANCHYARD_WORKTREE".to_owned(), "/w/t".to_owned())];
        let env = with_spec_env(&spec, vars.clone());
        assert_eq!(
            env,
            [
                ("APP_HOME".to_owned(), "/w/t/.app".to_owned()),
                ("MODE".to_owned(), "dev".to_owned()),
                ("BRANCHYARD_WORKTREE".to_owned(), "/w/t".to_owned()),
            ]
        );
        // A spec naming one of the branch's variables does not override it.
        let mut taken = spec.clone();
        taken
            .env
            .insert("BRANCHYARD_WORKTREE".into(), "/elsewhere".into());
        let env = with_spec_env(&taken, vars);
        assert_eq!(
            env.iter()
                .filter(|(n, _)| n == "BRANCHYARD_WORKTREE")
                .count(),
            1
        );
        assert!(env.contains(&("BRANCHYARD_WORKTREE".to_owned(), "/w/t".to_owned())));
    }

    #[test]
    fn globs_that_leave_the_repository_are_refused() {
        for bad in [
            "",
            "/etc/passwd",
            "~/x",
            "../x",
            "a/../../x",
            ".git/config",
            ".branchyard/x",
        ] {
            assert!(check_glob(bad).is_err(), "{bad:?}");
        }
        for good in [".env", ".env.*", "config/**/*.local.json", "a..b"] {
            assert!(check_glob(good).is_ok(), "{good:?}");
        }
    }

    #[test]
    fn ports_start_inside_the_range_and_wrap() {
        let (low, high) = PORT_RANGE;
        for name in ["a", "b", "some-branch"] {
            let port = port_start(Path::new("/r"), name);
            assert!((low..=high).contains(&port));
        }
        assert_eq!(next_port(high), low);
        assert_eq!(next_port(low), low + 1);
    }

    #[test]
    fn files_under_a_matched_directory_are_named_by_it() {
        let dirs: BTreeSet<String> = ["config".into(), "config/deep".into()].into();
        let files = vec![
            ".env".into(),
            "config/a.json".into(),
            "config/deep/b.json".into(),
            "configx/c.json".into(),
        ];
        assert_eq!(collapse(files, &dirs), [".env", "config", "configx/c.json"]);
    }

    #[test]
    fn a_tail_keeps_the_last_bytes() {
        let mut tail = Tail::default();
        for _ in 0..10 {
            tail.push(&[b'a'; OUTPUT_TAIL]);
        }
        tail.push(b"end");
        let text = tail.text();
        assert_eq!(text.len(), OUTPUT_TAIL);
        assert!(text.ends_with("end"));
    }

    #[test]
    fn shell_setup_reports_what_it_adds_or_changes_and_why_it_failed() {
        let scratch = branchyard_testkit::Scratch::new("shell-env");
        let dir = scratch.path();
        let start = vec![
            ("BY_UNIT_KEPT".to_owned(), "same".to_owned()),
            ("BY_UNIT_CHANGED".to_owned(), "before".to_owned()),
            ("BRANCHYARD_PORT".to_owned(), "20001".to_owned()),
        ];
        let changed = shell_env(
            "echo noise; export BY_UNIT_NEW='two\nlines' BY_UNIT_CHANGED=after \
             BY_UNIT_KEPT=same BRANCHYARD_PORT=1 HOME=/x; cd /; unset BY_UNIT_KEPT",
            dir,
            &start,
            &|| None,
        )
        .unwrap();
        let get = |name: &str| {
            changed
                .iter()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(get("BY_UNIT_NEW"), Some("two\nlines"));
        assert_eq!(get("BY_UNIT_CHANGED"), Some("after"));
        for name in ["BY_UNIT_KEPT", "BRANCHYARD_PORT", "HOME", "PWD", "OLDPWD"] {
            assert_eq!(get(name), None, "{name}");
        }
        let error = shell_env("echo first >&2; echo 'boom' >&2; exit 4", dir, &[], &|| {
            None
        })
        .unwrap_err();
        assert!(error.starts_with("shell_setup `echo first"), "{error}");
        assert!(
            error.contains("exited with status 4: first\nboom"),
            "{error}"
        );
        // A process left running outside the shell's group holds standard
        // error open; the result still comes once the shell exits.
        // Python, since macOS has no `setsid` command.
        let pid_file = dir.join("leftover.pid");
        let leave = dir.join("leave.py");
        fs::write(
            &leave,
            "import os, sys, time\nos.setsid()\n\
             open(sys.argv[1], 'w').write(str(os.getpid()))\ntime.sleep(30)\n",
        )
        .unwrap();
        let began = Instant::now();
        let changed = shell_env(
            &format!(
                "python3 '{}' '{}' & export BY_UNIT_LEFT=1",
                leave.display(),
                pid_file.display()
            ),
            dir,
            &[],
            &|| None,
        )
        .unwrap();
        assert!(
            began.elapsed() < Duration::from_secs(10),
            "{:?}",
            began.elapsed()
        );
        assert!(changed.contains(&("BY_UNIT_LEFT".to_owned(), "1".to_owned())));
        if let Some(pid) = fs::read_to_string(&pid_file)
            .ok()
            .and_then(|pid| pid.trim().parse::<u32>().ok())
        {
            branchyard_support::kill_process(pid);
        }
        let stopped = shell_env("sleep 5", dir, &[], &|| Some("cancelled".into())).unwrap_err();
        assert!(stopped.contains("was stopped: cancelled"), "{stopped}");
        // `script_env`: the spec's variables, then the snippet's, then the
        // branch's, which win.
        let spec = WorkspaceSpec {
            shell_setup: Some("export BY_UNIT_MODE=shell".into()),
            env: [("BY_UNIT_MODE".to_owned(), "spec".to_owned())].into(),
            ..WorkspaceSpec::default()
        };
        let env = script_env(&spec, dir, start.clone(), &|| None).unwrap();
        let last = |name: &str| {
            env.iter()
                .rev()
                .find(|(n, _)| n == name)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(last("BY_UNIT_MODE"), Some("shell"));
        assert_eq!(last("BRANCHYARD_PORT"), Some("20001"));
    }

    #[test]
    fn commands_run_in_order_with_their_environment_and_stop_at_a_failure() {
        let dir = std::env::temp_dir().join(format!("by-ws-unit-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut report = WorkspaceReport::new(WorkspacePhase::Setup, Some(20001));
        let env = vec![("BRANCHYARD_PORT".to_owned(), "20001".to_owned())];
        run_commands(
            &mut report,
            &[
                "echo port=$BRANCHYARD_PORT".into(),
                "echo oops >&2; exit 3".into(),
                "echo never".into(),
            ],
            &dir,
            &env,
            None,
            Duration::from_secs(30),
            &|_| Ok(()),
            &|| None,
        )
        .unwrap();
        assert!(!report.ok);
        assert_eq!(report.exit_code, Some(3));
        assert_eq!(report.commands.len(), 2);
        assert!(report.output.contains("port=20001"), "{}", report.output);
        assert!(report.output.contains("oops"));
        assert!(!report.output.contains("never"));
        assert!(report.failure().contains("exited with status 3"));

        let mut slow = WorkspaceReport::new(WorkspacePhase::Setup, None);
        run_commands(
            &mut slow,
            &["sleep 30".into()],
            &dir,
            &[],
            None,
            Duration::from_millis(300),
            &|_| Ok(()),
            &|| None,
        )
        .unwrap();
        assert!(!slow.ok);
        assert!(slow.error.as_deref().unwrap().contains("timed out"));
        fs::remove_dir_all(&dir).unwrap();
    }
}

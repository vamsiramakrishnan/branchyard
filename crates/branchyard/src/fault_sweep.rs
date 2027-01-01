//! A fault at every step of a branch's life, one at a time.
//!
//! A child process runs the real engine, with the fake agent, on a real
//! repository: a turn, or a merge. One fault is armed in it, at its `n`th
//! store commit (`crate::fault`) or its `n`th `git` call (a stand-in `git`
//! first on its `PATH`), and `n` runs over every one there is. After each,
//! this process opens the repository as the next `by` command would, and the
//! same oracle judges what it finds, whatever the fault was:
//!
//! - recovery settles the branch, submits nothing, and has nothing left to
//!   do when it runs again;
//! - the record agrees with its log (rule P1 of `docs/durability-contract.md`);
//! - the way on that the branch itself offers works: it is absent and its
//!   name is free, or it has the work, or `--retry` runs its prompt;
//! - merging it leaves the target with exactly the tree a run without a
//!   fault leaves, integrated once, in a repository `git fsck` accepts.
//!
//! The same points, and every read of a record, are where a second engine is
//! let in: with the first held at each one, the other recovers, cancels,
//! merges, removes or decides on a plan, and the end must still be one that
//! some order of the two explains.
//!
//! A second fault strikes the recovery from the first, at each of its
//! commits. With `BY_TEST_POSTGRES_URL` set, the sweeps of the store's
//! commits run on PostgreSQL too (the `postgres` feature).

use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use branchyard_support::LockExt as _;
use branchyard_testkit::{wait, Scratch};

use crate::{Activity, BranchStatus, Error, PlanActivity, PlanPhase, Policy, TaskOptions, Yard};

mod arrival;
mod landing;
#[cfg(target_os = "linux")]
mod power;
mod sandbox;
mod split;

const NAME: &str = "swept";

/// Trials at once in one test: each is mostly waiting on processes.
const WORKERS: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Act {
    /// The branch's first turn.
    Run,
    /// Its second.
    Send,
    /// Its merge after one turn.
    Merge,
    /// What a second engine does to it ([`sweep_pairs`]).
    Cancel,
    Remove,
    /// A first turn that plans, and what is decided about its plan.
    Plan,
    Approve,
    Replan,
    Reject,
    /// Opening the repository, which recovers what an engine left.
    Recover,
    /// `by send --retry`, on a branch a container's turn was cut off in.
    Retry,
    /// `by split`, from its plan to one change ([`split`]).
    Split,
    /// Pieces of a task made ready to land, and landed ([`landing`]).
    Pieces,
    Land,
    /// A lead and its child, which neither runs, and the child merged into
    /// the lead's branch ([`arrival`]).
    Pair,
    Arrive,
}

impl Act {
    fn name(self) -> &'static str {
        match self {
            Act::Run => "run",
            Act::Send => "send",
            Act::Merge => "merge",
            Act::Cancel => "cancel",
            Act::Remove => "remove",
            Act::Plan => "plan",
            Act::Approve => "approve",
            Act::Replan => "replan",
            Act::Reject => "reject",
            Act::Recover => "recover",
            Act::Retry => "retry",
            Act::Split => "split",
            Act::Pieces => "pieces",
            Act::Land => "land",
            Act::Pair => "pair",
            Act::Arrive => "arrive",
        }
    }

    /// The prompt of the turn the branch must have run in the end.
    fn prompt(self) -> &'static str {
        match self {
            Act::Send => "WRITE second.txt=two",
            _ => "WRITE made.txt=one",
        }
    }

    /// The file that turn makes, and the tree every trial must end with.
    fn makes(self) -> (&'static str, &'static str) {
        match self {
            Act::Send => ("second.txt", "kept.txt made.txt second.txt"),
            _ => ("made.txt", "kept.txt made.txt"),
        }
    }

    /// The turn the branch has run before this act.
    fn after(self) -> Option<Act> {
        match self {
            Act::Run | Act::Plan | Act::Recover | Act::Split | Act::Pieces | Act::Land => None,
            Act::Pair => None,
            Act::Arrive => Some(Act::Pair),
            Act::Approve | Act::Replan | Act::Reject => Some(Act::Plan),
            _ => Some(Act::Run),
        }
    }
}

/// One armed fault.
#[derive(Clone, Copy, Debug)]
enum Fault {
    Commit(&'static str, usize),
    Git(&'static str, usize),
}

struct Trial {
    scratch: Scratch,
    /// The PostgreSQL scope its state is in; `None` is its `state.db`.
    scope: Option<String>,
}

/// The stand-in `git`: counts the engine's calls and acts at the `n`th. Each
/// call is one line of the log, whatever is in its arguments and however many
/// run at once, so that no number is passed over: a sweep ends at the first
/// one that does not fire.
/// `torn` is a machine that stopped while a worktree was being checked out:
/// registered, locked as git locks one it is still making, and with only
/// part of its files.
const GIT_SHIM: &str = r#"#!/bin/sh
call="$$ $*"
echo "${call%%
*}" >> "$BY_GIT_LOG"
n=$(awk -v me=$$ '$1 == me { n = NR } END { print n }' "$BY_GIT_LOG")
if [ "${BY_GIT_FAULT#*:}" = "$((n))" ]; then
    : > "$BY_FAULT_AT.fired"
    case "$BY_GIT_FAULT" in
        before:*) kill -9 $PPID; exit 137 ;;
        after:*) "$BY_REAL_GIT" "$@"; kill -9 $PPID; exit 137 ;;
        fail:*) echo "fatal: unable to write new index file" >&2; exit 128 ;;
        pause:*)
            : > "$BY_FAULT_AT.reached"
            while [ ! -e "$BY_FAULT_AT.go" ]; do sleep 0.02; done ;;
    esac
fi
case "$BY_GIT_FAULT $*" in
    "torn worktree add "*|"torn "*" worktree add "*)
        : > "$BY_FAULT_AT.fired"
        "$BY_REAL_GIT" "$@"
        rm -f .branchyard/worktrees/*/kept.txt
        "$BY_REAL_GIT" worktree lock --reason initializing .branchyard/worktrees/*
        kill -9 $PPID
        exit 137 ;;
esac
exec "$BY_REAL_GIT" "$@"
"#;

fn on_path(program: &str) -> PathBuf {
    std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|dir| dir.join(program))
        .find(|path| path.is_file())
        .unwrap()
}

/// Written by a child, so that this process never has the script open: a
/// child another worker forks meanwhile would inherit the descriptor, and
/// until it execs, running the script fails with "Text file busy".
fn script(path: &Path, text: &str) {
    use std::io::Write as _;
    let mut child = Command::new("/bin/sh")
        .args(["-c", r#"cat > "$1" && chmod 755 "$1""#, "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(text.as_bytes()).unwrap();
    drop(stdin);
    assert!(child.wait().unwrap().success(), "write {}", path.display());
}

impl Trial {
    fn new() -> Trial {
        let scratch = Scratch::new("sweep");
        let trial = Trial {
            scratch,
            scope: None,
        };
        std::fs::create_dir_all(trial.root()).unwrap();
        std::fs::create_dir_all(trial.path("bin")).unwrap();
        trial.git(&["init", "-q", "-b", "main"]);
        for (key, value) in [
            ("user.name", "Test"),
            ("user.email", "test@localhost"),
            ("commit.gpgsign", "false"),
            // Newer git leaves this running behind a commit, where it takes
            // files away while a trial copies or counts them.
            ("maintenance.autoDetach", "false"),
            ("gc.autoDetach", "false"),
        ] {
            trial.git(&["config", key, value]);
        }
        std::fs::write(trial.root().join("kept.txt"), "kept\n").unwrap();
        trial.git(&["add", "."]);
        trial.git(&["commit", "-q", "-m", "initial"]);
        script(&trial.path("bin/git"), GIT_SHIM);
        // Who starts a harness, so one that recovery started is seen.
        std::fs::write(trial.path("spawned"), "").unwrap();
        script(
            &trial.path("agent"),
            &format!(
                "#!/bin/sh\necho $PPID >> '{}'\nexec '{}' \"$@\"\n",
                trial.path("spawned").display(),
                branchyard_testkit::fake_agent_here().display()
            ),
        );
        trial
    }

    /// A repository on which everything before `act` is done.
    fn ready_for(act: Act, scope: Option<String>) -> Trial {
        let trial = Trial {
            scope,
            ..Trial::new()
        };
        if let Some(before) = act.after() {
            assert!(trial.act(before, None).success(), "the turn before");
            trial.forget_git();
        }
        trial
    }

    /// Count `git` calls from here on.
    fn forget_git(&self) {
        std::fs::remove_file(self.path("git.log")).unwrap();
    }

    fn path(&self, name: &str) -> PathBuf {
        self.scratch.join(name)
    }

    fn root(&self) -> PathBuf {
        self.path("repo")
    }

    fn git(&self, args: &[&str]) -> String {
        let out = branchyard_support::child::git_command()
            .args(args)
            .current_dir(self.root())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn command(&self, act: Act, fault: Option<Fault>) -> Command {
        let mut command = Command::new(std::env::current_exe().unwrap());
        let mut path = vec![self.path("bin")];
        path.extend(std::env::split_paths(&std::env::var_os("PATH").unwrap()));
        command
            .args([
                "fault_sweep::engine_child",
                "--exact",
                "--ignored",
                "--test-threads=1",
                "--nocapture",
            ])
            .env("BY_SWEEP_ROOT", self.root())
            .env("BY_SWEEP_ACT", act.name())
            .env("BY_SWEEP_AGENT", self.path("agent"))
            .env("BY_REAL_GIT", on_path("git"))
            .env("BY_GIT_LOG", self.path("git.log"))
            .env("BY_FAULT_AT", self.path("fault"))
            .env("PATH", std::env::join_paths(path).unwrap())
            .env_remove("BY_FAULT")
            .env("BY_GIT_FAULT", "none")
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        match fault {
            Some(Fault::Commit(mode, at)) => command.env("BY_FAULT", format!("{mode}:{at}")),
            Some(Fault::Git("torn", _)) => command.env("BY_GIT_FAULT", "torn"),
            Some(Fault::Git(mode, at)) => command.env("BY_GIT_FAULT", format!("{mode}:{at}")),
            // Past every commit: it counts and never fires.
            None => &mut command,
        };
        if let Some(scope) = &self.scope {
            command.env("BY_SWEEP_SCOPE", scope);
        }
        command
    }

    fn act(&self, act: Act, fault: Option<Fault>) -> ExitStatus {
        let stderr = std::fs::File::create(self.path("stderr")).unwrap();
        let mut command = self.command(act, fault);
        command.stderr(stderr).status().unwrap()
    }

    /// `act` in an engine of its own, which `fault` holds; `None` when it was
    /// done before that.
    fn held(&self, act: Act, fault: Fault) -> Option<Child> {
        let mut engine = self.command(act, Some(fault)).spawn().unwrap();
        let reached = self.path("fault.reached");
        wait::until("the engine is held or done", || {
            reached.exists() || engine.try_wait().unwrap().is_some()
        });
        reached.exists().then_some(engine)
    }

    /// Let the engine that [`Trial::held`] holds go on, and see it end.
    fn let_go(&self, mut held: Child) -> ExitStatus {
        std::fs::write(self.path("fault.go"), "").unwrap();
        held.wait().unwrap()
    }

    /// Do `second` in another engine while `first` is held, then let that one
    /// go on: how each ended, and whether the second did while the first was
    /// held. It may instead wait for what the first holds; then it goes on
    /// once the first does.
    fn beside(&self, first: Child, second: Act) -> (ExitStatus, ExitStatus, bool) {
        let mut two = self
            .command(second, None)
            .env("BY_GIT_LOG", self.path("git-two.log"))
            .spawn()
            .unwrap();
        let done =
            wait::try_until_for(Duration::from_secs(2), || two.try_wait().unwrap().is_some())
                .is_ok();
        let one = self.let_go(first);
        (one, two.wait().unwrap(), done)
    }

    /// A commit that a person makes on `branch`. By ref, so that a lock an
    /// engine holds on a checkout's index does not decide it.
    fn commit_by_hand(&self, branch: &str) -> String {
        let before = self.git(&["rev-parse", branch]);
        let tree = format!("{before}^{{tree}}");
        let mine = self.git(&["commit-tree", "-p", &before, "-m", "by hand", &tree]);
        let branch = format!("refs/heads/{branch}");
        self.git(&["update-ref", &branch, &mine, &before]);
        mine
    }

    /// Fails if the last act ended badly and no fault was the reason: the
    /// sweep has not reached its end, something else is wrong.
    fn faultless(&self, status: ExitStatus) -> Result<(), String> {
        check(self.fired() || status.success(), || {
            let said = std::fs::read_to_string(self.path("stderr")).unwrap();
            format!("failed with no fault ({status}): {}", said.trim())
        })
    }

    fn fired(&self) -> bool {
        self.path("fault.fired").exists()
    }

    /// Harnesses this process started, rather than the engine under test.
    fn started_here(&self) -> usize {
        let here = std::process::id().to_string();
        std::fs::read_to_string(self.path("spawned"))
            .unwrap()
            .lines()
            .filter(|pid| *pid == here)
            .count()
    }

    fn yard(&self) -> Result<Yard, String> {
        open(&self.root(), self.scope.as_deref())
            .map_err(|e| format!("the repository does not open: {e}"))
    }

    fn options(&self) -> TaskOptions {
        options(&self.path("agent"))
    }

    /// What the module's documentation says, or what is wrong.
    fn judge(&self, act: Act) -> Result<(), String> {
        let yard = self.yard()?;
        let again = yard.recover().map_err(|e| format!("recover: {e}"))?;
        check(again.is_empty(), || format!("recovered twice: {again:?}"))?;
        check(self.started_here() == 0, || "recovery ran a turn".into())?;
        agrees(&yard)?;
        let info = match yard.branch(NAME) {
            Ok(branch) => Some(branch.info().clone()),
            Err(Error::UnknownBranch(_)) => None,
            Err(error) => return Err(format!("inspect: {error}")),
        };
        let before = info.as_ref().map(|i| i.status.clone());
        // `failed` says that nothing ran. Once the prompt reached the harness
        // the turn is lost or it ended, and is never called failed.
        if let Some(status @ BranchStatus::Failed { .. }) = before.as_ref().filter(|s| !unsaved(s))
        {
            let events = yard.branch(NAME).and_then(|branch| branch.events());
            let asked =
                |e: &&crate::RecordedEvent| matches!(e.activity, crate::Activity::Prompt(_));
            let prompts = events.map_err(|e| format!("events: {e}"))?;
            let prompts = prompts.iter().filter(asked).count();
            let earlier = usize::from(act != Act::Run);
            check(prompts <= earlier, || {
                format!("{status:?}, though its prompt was submitted")
            })?;
        }
        let (made, _) = act.makes();
        let has = |commit: &str| {
            let tree = self.git(&["ls-tree", "-r", "--name-only", commit]);
            tree.lines().any(|path| path == made)
        };
        let way_on = match &info {
            None => run(&yard, &self.path("agent")).map(|_| ()),
            Some(info) if matches!(info.status, BranchStatus::Merged { .. }) => Ok(()),
            // A turn cut off may have been killed halfway through a write, so
            // only a turn that ended is taken at its candidate's word.
            Some(info)
                if info.status == BranchStatus::Ready
                    && info.candidate.as_ref().is_some_and(|c| has(&c.commit)) =>
            {
                Ok(())
            }
            Some(info) if info.status == BranchStatus::Running => {
                return Err("still running once recovered".into())
            }
            Some(_) => yard.branch(NAME).and_then(|branch| {
                let prompt = match branch.retry_prompt() {
                    Ok(prompt) if prompt == act.prompt() => prompt,
                    Ok(other) => {
                        return Err(Error::State(format!("--retry would run {other:?}")));
                    }
                    // Stopped before anything recorded that it was asked for:
                    // the branch is as its first turn left it.
                    Err(_) if act == Act::Send && before == Some(BranchStatus::Ready) => {
                        act.prompt().to_owned()
                    }
                    // The turn ran and its work could not be committed: it is
                    // in the worktree, for the next turn's snapshot.
                    Err(_) if before.as_ref().is_some_and(unsaved) => act.prompt().to_owned(),
                    Err(error) => return Err(error),
                };
                branch.send(&prompt, self.options()).map(|_| ())
            }),
        };
        way_on.map_err(|e| format!("no way on from {before:?}: {e}"))?;
        if matches!(before, None | Some(BranchStatus::Interrupted)) {
            check(self.started_here() == 1, || {
                "the turn did not run here".into()
            })?;
        }
        if !matches!(before, Some(BranchStatus::Merged { .. })) {
            match yard.merge(NAME, "main") {
                Ok(_) | Err(Error::AlreadyMerged { .. }) => {}
                Err(error) => return Err(format!("merge from {before:?}: {error}")),
            }
        }
        agrees(&yard)?;
        self.whole(act, &yard, before)
    }

    /// [`Trial::judge`] for a plan and the decisions about it: the plan can
    /// still be decided, or the turn that was decided on runs, as what was
    /// decided; a re-plan never gets to write.
    fn judge_plan(&self, act: Act) -> Result<(), String> {
        let yard = self.yard()?;
        let left = yard.recover().map_err(|e| format!("recover: {e}"))?;
        check(left.is_empty(), || format!("recovered twice: {left:?}"))?;
        check(self.started_here() == 0, || "recovery ran a turn".into())?;
        agrees(&yard)?;
        let agent = self.path("agent");
        let look = || -> Result<_, String> {
            let branch = yard.branch(NAME).map_err(|e| format!("inspect: {e}"))?;
            let plan = yard.plan(NAME).map_err(|e| format!("plan: {e}"))?;
            Ok((branch.info().status.clone(), plan.phase, plan.round))
        };
        if let Err(Error::UnknownBranch(_)) = yard.branch(NAME) {
            check(act == Act::Plan, || "the branch vanished".into())?;
            return plan(&yard, &agent).map_err(|e| format!("no way on from nothing: {e}"));
        }
        let before = look()?;
        let way_on = |e: Error| format!("no way on from {before:?}: {e}");
        match &before {
            // Cut off, or ended by the failed write: submitted again.
            (BranchStatus::Interrupted, ..)
            | (BranchStatus::Failed { .. }, PlanPhase::Approved | PlanPhase::Planning, _) => {
                let branch = yard.branch(NAME).map_err(way_on)?;
                let prompt = branch.retry_prompt().map_err(way_on)?;
                branch.send(&prompt, self.options()).map_err(way_on)?;
            }
            // Decided and not carried out: the decision is made again.
            (BranchStatus::AwaitingPlanApproval, PlanPhase::Awaiting, 1) if act != Act::Plan => {
                decide(&yard, act, &agent).map_err(way_on)?;
            }
            _ => {}
        }
        agrees(&yard)?;
        let (status, phase, round) = look()?;
        let worktree = self.root().join(".branchyard/worktrees").join(NAME);
        check(!worktree.join(SNEAKED).exists(), || {
            "a planning turn wrote a file".into()
        })?;
        let ended = match act {
            Act::Approve => {
                status == BranchStatus::Ready
                    && phase == PlanPhase::Approved
                    && worktree.join("made.txt").exists()
            }
            Act::Reject => {
                matches!(status, BranchStatus::Failed { .. }) && phase == PlanPhase::Rejected
            }
            _ => {
                status == BranchStatus::AwaitingPlanApproval
                    && phase == PlanPhase::Awaiting
                    && round == 1 + u32::from(act == Act::Replan)
            }
        };
        check(ended, || {
            format!("{before:?} became {status:?}, {phase:?}, round {round}")
        })
    }

    /// Two engines decided on one plan: at most one of them did, and the
    /// branch is as that one left it.
    fn decided_once(&self, first: Act, one: bool, second: Act, two: bool) -> Result<(), String> {
        // Which plan each decision was about, as the log has it.
        let branch = self.yard()?.branch(NAME).map_err(|e| e.to_string())?;
        let log = branch.events().map_err(|e| e.to_string())?;
        let decided: Vec<u32> =
            log.iter()
                .filter_map(|event| match &event.activity {
                    Activity::Plan(activity) => match **activity {
                        PlanActivity::Approved { round, .. }
                        | PlanActivity::Rejected { round, .. } => Some(round),
                        _ => None,
                    },
                    _ => None,
                })
                .collect();
        check(decided.windows(2).all(|pair| pair[0] < pair[1]), || {
            format!("one plan was decided twice: rounds {decided:?}")
        })?;
        if one && two {
            // A re-plan was over when the other read the plan it decided.
            check(decided == [1, 2], || {
                format!("both decided on the same plan: rounds {decided:?}")
            })?;
            return self.judge_plan(if first == Act::Replan { second } else { first });
        }
        check(one || two, || "neither could decide".into())?;
        self.judge_plan(if one { first } else { second })
    }

    /// What two engines left is a state some order of the two explains.
    fn explained(&self, first: Act, one: bool, second: Act, two: bool) -> Result<(), String> {
        let yard = self.yard()?;
        let left = yard.recover().map_err(|e| format!("recover: {e}"))?;
        check(left.is_empty(), || format!("recovered twice: {left:?}"))?;
        agrees(&yard)?;
        self.git(&["fsck", "--no-dangling"]);
        let on_main = self.git(&["ls-tree", "-r", "--name-only", "main"]);
        let merged = on_main.lines().any(|path| path == "made.txt");
        let integrated = self.git(&["log", "--format=%H", "--first-parent", "main"]);
        let integrated = integrated.lines().count() - 1;
        check(integrated == usize::from(merged), || {
            format!("integrated {integrated} times")
        })?;
        let did = |act: Act| (first == act && one) || (second == act && two);
        check(!did(Act::Merge) || merged, || {
            "a merge that succeeded is not on main".into()
        })?;
        let refs = self.git(&["branch", "--list", "by/swept"]);
        let worktree = self.root().join(".branchyard/worktrees").join(NAME);
        match yard.branch(NAME) {
            Err(Error::UnknownBranch(_)) => {
                check(did(Act::Remove), || "the branch vanished".into())?;
                // Removing a merged branch keeps its git branch.
                check(refs.is_empty() || merged, || {
                    format!("removed, but git has {refs}")
                })?;
                check(!worktree.exists(), || {
                    "removed, but its worktree is there".into()
                })
            }
            Err(error) => Err(format!("inspect: {error}")),
            Ok(branch) => {
                let status = branch.info().status.clone();
                check(!did(Act::Remove), || {
                    format!("removed, but still {status:?}")
                })?;
                check(status != BranchStatus::Running, || "left running".into())?;
                check(!refs.is_empty() || !worktree.exists(), || {
                    format!("{status:?} with a worktree and no branch")
                })?;
                match status {
                    BranchStatus::Merged { .. } => {
                        check(merged, || "says merged; main lacks its work".into())
                    }
                    _ => Ok(()),
                }
            }
        }
    }

    /// The status the branch has once recovered, without its reason.
    fn status_once_recovered(&self) -> Result<String, String> {
        let yard = self.yard()?;
        match yard.branch(NAME) {
            Ok(branch) => {
                let status = format!("{:?}", branch.info().status);
                let word = status.split([' ', '{']).next().unwrap_or_default();
                Ok(word.to_owned())
            }
            Err(Error::UnknownBranch(_)) => Ok("none".into()),
            Err(error) => Err(error.to_string()),
        }
    }

    fn judged(&self, act: Act) -> Result<(), String> {
        match act {
            Act::Plan | Act::Approve | Act::Replan | Act::Reject => self.judge_plan(act),
            _ => self.judge(act),
        }
    }

    /// The end of the turn said what its branch holds, whatever failed: whoever
    /// waited for the turn goes by that, and looks no further.
    fn names_what_it_committed(&self) -> Result<(), String> {
        let store = crate::state::Store::open(&self.root()).map_err(|e| format!("store: {e}"))?;
        let record = store.backend().read(NAME);
        let Some(record) = record.map_err(|e| format!("read: {e}"))? else {
            return Ok(());
        };
        let of = format!("refs/heads/{}", record.info.git_branch);
        let holds = self.git(&["for-each-ref", "--format=%(objectname)", &of]);
        let said = record.info.candidate.map(|c| c.commit);
        let said = said.unwrap_or(record.info.base);
        check(holds.is_empty() || holds == said, || {
            let status = record.info.status;
            format!("its branch is at {holds}, and its turn ended {status:?} with {said}")
        })
    }

    /// The target holds the work, once, and the repository is sound.
    fn whole(&self, act: Act, yard: &Yard, before: Option<BranchStatus>) -> Result<(), String> {
        let tree = self.git(&["ls-tree", "-r", "--name-only", "main"]);
        let tree = tree.split_whitespace().collect::<Vec<_>>().join(" ");
        check(tree == act.makes().1, || {
            format!("main holds {tree:?} after {before:?}")
        })?;
        let made = self.git(&["show", "main:made.txt"]);
        check(made == "one", || format!("made.txt is {made:?}"))?;
        let integrated = self.git(&["log", "--format=%H", "--first-parent", "main"]);
        let integrated = integrated.lines().count() - 1;
        check(integrated == 1, || format!("integrated {integrated} times"))?;
        self.git(&["fsck", "--no-dangling"]);
        // The folder it is checked out in has followed it. Only a power cut
        // ([`power`]) may empty files there, as after any `git pull`.
        let behind = self.git(&["status", "--porcelain", "--untracked-files=no"]);
        let whole = behind.is_empty() || self.path("synced").exists();
        check(whole, || format!("main's folder: {behind}"))?;
        let status = yard
            .branch(NAME)
            .map_err(|e| format!("inspect: {e}"))?
            .info()
            .status
            .clone();
        check(matches!(status, BranchStatus::Merged { .. }), || {
            format!("merged, but its record says {status:?}")
        })
    }
}

fn unsaved(status: &BranchStatus) -> bool {
    matches!(status, BranchStatus::Failed { reason } if reason.contains(crate::engine::UNSAVED))
}

fn check(holds: bool, why: impl FnOnce() -> String) -> Result<(), String> {
    match holds {
        true => Ok(()),
        false => Err(why()),
    }
}

fn agrees(yard: &Yard) -> Result<(), String> {
    let drift = yard.drift(None).map_err(|e| format!("drift: {e}"))?;
    check(drift.is_empty(), || {
        format!("record and log disagree: {drift:?}")
    })?;
    // A plan is told of twice too: by its record and by its events.
    let (Ok(branch), Ok(plan)) = (yard.branch(NAME), yard.plan(NAME)) else {
        return Ok(());
    };
    let events = branch.events().map_err(|e| format!("events: {e}"))?;
    let told = crate::plan::from_events(NAME, &events).map(|p| (p.phase, p.round));
    check(told == Some((plan.phase, plan.round)), || {
        format!(
            "the plan is {:?} in round {}; its log says {told:?}",
            plan.phase, plan.round
        )
    })
}

/// The repository, its state in PostgreSQL under `scope` if given.
fn open(root: &Path, scope: Option<&str>) -> Result<Yard, Error> {
    match scope {
        None => Yard::open(root),
        #[cfg(feature = "postgres")]
        Some(scope) => {
            let url = std::env::var("BY_TEST_POSTGRES_URL")
                .map_err(|e| Error::State(format!("BY_TEST_POSTGRES_URL: {e}")))?;
            Yard::open_postgres(root, &url, scope)
        }
        #[cfg(not(feature = "postgres"))]
        Some(scope) => panic!("{scope} needs the postgres feature"),
    }
}

/// What a planning turn is asked to write, and must not.
const SNEAKED: &str = "sneaked.txt";

fn plan(yard: &Yard, agent: &Path) -> Result<(), Error> {
    yard.task(format!("PERMISSION WRITE {SNEAKED}=1"))
        .options(TaskOptions {
            plan: true,
            ..options(agent)
        })
        .name(NAME)
        .run()
        .map(|_| ())
}

fn decide(yard: &Yard, act: Act, agent: &Path) -> Result<(), Error> {
    let options = options(agent);
    let again = format!("PERMISSION WRITE {SNEAKED}=1");
    match act {
        Act::Approve => yard.approve_plan(NAME, Some(act.prompt()), "ana", &options),
        Act::Replan => yard.reject_plan(NAME, Some(&again), true, "ana", &options),
        Act::Reject => yard.reject_plan(NAME, Some("no"), false, "ana", &options),
        _ => panic!("{act:?} decides nothing"),
    }
    .map(|_| ())
}

fn options(agent: &Path) -> TaskOptions {
    TaskOptions {
        harness: Some("gemini-cli".into()),
        command: Some(vec![agent.display().to_string()]),
        policy: Policy::allow_all(),
        unapproved_tools: true,
        provider: std::env::var_os("BY_SWEEP_CONTAINER").map(|_| sandbox::container()),
        ..TaskOptions::default()
    }
}

fn run(yard: &Yard, agent: &Path) -> Result<crate::Branch, Error> {
    yard.task(Act::Run.prompt())
        .options(options(agent))
        .name(NAME)
        .run()
}

/// The engine a sweep breaks. Run only as its child.
#[test]
#[ignore = "the child process of the fault sweeps"]
fn engine_child() {
    let (Some(root), Ok(act), Some(agent)) = (
        std::env::var_os("BY_SWEEP_ROOT"),
        std::env::var("BY_SWEEP_ACT"),
        std::env::var_os("BY_SWEEP_AGENT"),
    ) else {
        return;
    };
    let scope = std::env::var("BY_SWEEP_SCOPE").ok();
    let yard = open(Path::new(&root), scope.as_deref()).unwrap();
    match act.as_str() {
        "recover" => {}
        "retry" => {
            let branch = yard.branch(NAME).unwrap();
            let prompt = branch.retry_prompt().unwrap();
            drop(branch.send(&prompt, options(Path::new(&agent))).unwrap());
        }
        "plan" => plan(&yard, Path::new(&agent)).unwrap(),
        "approve" => decide(&yard, Act::Approve, Path::new(&agent)).unwrap(),
        "replan" => decide(&yard, Act::Replan, Path::new(&agent)).unwrap(),
        "reject" => decide(&yard, Act::Reject, Path::new(&agent)).unwrap(),
        "run" => drop(run(&yard, Path::new(&agent)).unwrap()),
        "split" => assert!(split::run(&yard, Path::new(&agent)).unwrap().done),
        "pieces" => landing::pieces(&yard, Path::new(&agent)).unwrap(),
        "land" => landing::land(&yard, Path::new(&agent)).unwrap(),
        "pair" => arrival::pair(&yard, Path::new(&agent)).unwrap(),
        "arrive" => arrival::arrive(&yard).unwrap(),
        "send" => {
            let branch = yard.branch(NAME).unwrap();
            drop(
                branch
                    .send(Act::Send.prompt(), options(Path::new(&agent)))
                    .unwrap(),
            );
        }
        "merge" => drop(yard.merge(NAME, "main").unwrap()),
        "cancel" => drop(yard.cancel(NAME).unwrap()),
        "remove" => yard.remove(NAME).unwrap(),
        other => panic!("unknown act {other}"),
    }
    if let Some(path) = std::env::var_os("BY_SWEEP_COMMITS") {
        std::fs::write(path, crate::fault::synced().to_string()).unwrap();
    }
}

/// What a turn and a merge cost in commits that wait for the disk: counted,
/// not timed, so the same on every machine. Raising one is a decision: the
/// change that needs it says why.
#[test]
fn a_turn_and_a_merge_commit_no_more_often_than_they_did() {
    branchyard_testkit::fake_agent_here();
    let trial = Trial::new();
    for (act, most) in [(Act::Run, 22), (Act::Send, 16), (Act::Merge, 6)] {
        let counted = trial.path("commits");
        let status = trial
            .command(act, Some(Fault::Commit("count", 0)))
            .env("BY_SWEEP_COMMITS", &counted)
            .status()
            .unwrap();
        assert!(status.success());
        let commits: usize = std::fs::read_to_string(&counted).unwrap().parse().unwrap();
        assert!(
            commits <= most,
            "{act:?} makes {commits} commits; at most {most}"
        );
    }
}

/// Run `trial` for 1, 2, 3, … until the fault no longer fires, and fail
/// with every point that broke. At least `least` must have fired.
fn sweep(what: &str, least: usize, trial: impl Fn(usize) -> (bool, Result<(), String>) + Sync) {
    // Built once, before any trial's clock runs.
    branchyard_testkit::fake_agent_here();
    let next = AtomicUsize::new(1);
    let end = AtomicUsize::new(usize::MAX);
    let broken = Mutex::new(Vec::new());
    std::thread::scope(|scope| {
        for _ in 0..WORKERS {
            scope.spawn(|| loop {
                let n = next.fetch_add(1, Ordering::SeqCst);
                if n >= end.load(Ordering::SeqCst) {
                    return;
                }
                let (fired, judged) = trial(n);
                if !fired {
                    end.fetch_min(n, Ordering::SeqCst);
                }
                if let Err(why) = judged {
                    broken.lock_recovering("broken").push((n, why));
                }
            });
        }
    });
    let points = end.load(Ordering::SeqCst) - 1;
    let mut broken = broken.into_inner().unwrap();
    broken.sort();
    let list: Vec<String> = broken
        .iter()
        .map(|(n, why)| format!("  {n}: {why}"))
        .collect();
    assert!(
        broken.is_empty(),
        "{what}: {} of {points} points broke:\n{}",
        broken.len(),
        list.join("\n")
    );
    assert!(
        points >= least,
        "{what}: only {points} points fired; the sweep no longer reaches the engine"
    );
}

/// [`sweep`] of one fault over one act, the trial ending in the oracle.
fn sweep_faults(act: Act, least: usize, fault: impl Fn(usize) -> Fault + Sync) {
    sweep_faults_in(None, act, least, fault);
}

/// [`sweep_faults`] with the state in scopes of PostgreSQL that start with
/// `scope`, if given.
fn sweep_faults_in(
    scope: Option<&str>,
    act: Act,
    least: usize,
    fault: impl Fn(usize) -> Fault + Sync,
) {
    let what = format!("{act:?} {:?}", fault(0));
    sweep(&what, least, |n| {
        let trial = Trial::ready_for(act, scope.map(|s| format!("{s}-{n}")));
        struck(&trial, act, fault(n), |trial| trial.judged(act))
    });
}

/// [`sweep`] of a long act: `trial` runs at its `first` point and each
/// `every` after it, since it has hundreds and each trial runs several
/// agents. `BY_SWEEP_EVERY=1` tries them all, and `BY_SWEEP_AT=137` that one.
/// At least `least` must fire.
fn sweep_some(
    what: &str,
    (first, every, least): (usize, usize, usize),
    trial: impl Fn(usize) -> (bool, Result<(), String>) + Sync,
) {
    let set = |name: &str| std::env::var(name).ok().map(|n| n.parse().unwrap());
    let every = set("BY_SWEEP_EVERY").unwrap_or(every);
    let (first, every, least) = match set("BY_SWEEP_AT") {
        Some(at) => (at, 1_000_000, 1),
        None => (first.min(every), every, least),
    };
    sweep(what, least, |n| {
        let at = first + (n - 1) * every;
        let (fired, judged) = trial(at);
        (fired, judged.map_err(|why| format!("at {at}: {why}")))
    });
}

/// `act` struck by `fault`, on what `trial` made, then judged by `judge`:
/// whether the fault fired, and what is wrong.
fn struck(
    trial: &Trial,
    act: Act,
    fault: Fault,
    judge: impl Fn(&Trial) -> Result<(), String>,
) -> (bool, Result<(), String>) {
    let status = trial.act(act, Some(fault));
    if let Err(why) = trial.faultless(status) {
        return (true, Err(why));
    }
    let judged = judge(trial).map_err(|why| format!("{why} (child: {status})"));
    (trial.fired(), judged)
}

/// `act` cut off at `first(n)`, then its recovery cut off at `second(m)`,
/// for every `n` and `m`.
fn sweep_twice(
    act: Act,
    least: usize,
    first: impl Fn(usize) -> Fault + Sync,
    second: impl Fn(usize) -> Fault + Sync,
) {
    let what = format!("{act:?} {:?} then {:?}", first(1), second(1));
    let twice = AtomicUsize::new(0);
    sweep(&what, least, |n| {
        let mut left = Vec::new();
        for m in 1.. {
            let trial = Trial::ready_for(act, None);
            let status = trial.act(act, Some(first(n)));
            if let Err(why) = trial.faultless(status) {
                return (true, Err(why));
            }
            if !trial.fired() {
                return (false, Ok(()));
            }
            std::fs::remove_file(trial.path("fault.fired")).unwrap();
            if trial.path("git.log").exists() {
                trial.forget_git();
            }
            let status = trial.act(Act::Recover, Some(second(m)));
            if let Err(why) = trial.faultless(status) {
                return (true, Err(format!("and at {m} of its recovery: {why}")));
            }
            let settled = trial.status_once_recovered();
            if !trial.fired() {
                // This recovery had no fault, so it says how the turn ended:
                // one that completed is not run again because the first
                // recovery of it was cut off.
                let other = left.iter().position(|status| *status != settled);
                let agreed = check(other.is_none(), || {
                    format!("{settled:?}, but with a fault in its recovery {left:?}")
                });
                return (true, agreed);
            }
            left.push(settled);
            twice.fetch_add(1, Ordering::SeqCst);
            if let Err(why) = trial.judged(act) {
                return (true, Err(format!("and at {m} of its recovery: {why}")));
            }
        }
        unreachable!("a recovery has an end")
    });
    // Every cut leaves something to recover, and that is written down.
    let twice = twice.into_inner();
    assert!(twice >= least, "{what}: only {twice} second faults fired");
}

/// An engine that cannot work is no end of a sweep: both sweeps say why.
#[test]
fn an_act_that_ends_badly_with_no_fault_is_reported_with_its_reason() {
    branchyard_testkit::fake_agent_here();
    let trial = Trial::new();
    let status = trial.act(Act::Run, Some(Fault::Commit("count", 0)));
    assert_eq!(trial.faultless(status), Ok(()));

    let trial = Trial::new();
    script(&trial.path("bin/git"), "#!/bin/sh\nexit 1\n");
    let status = trial.act(Act::Run, Some(Fault::Commit("after", 1000)));
    let why = trial.faultless(status).unwrap_err();
    assert!(why.contains("failed with no fault"), "{why}");
    assert!(why.contains("NotARepository"), "{why}");
}

#[test]
fn a_turn_survives_a_crash_before_every_commit() {
    sweep_faults(Act::Run, 25, |n| Fault::Commit("before", n));
}

#[test]
fn a_turn_survives_a_crash_after_every_commit() {
    sweep_faults(Act::Run, 25, |n| Fault::Commit("after", n));
}

#[test]
fn a_turn_survives_one_failed_commit_wherever_it_is() {
    sweep_faults(Act::Run, 25, |n| Fault::Commit("fail", n));
}

#[test]
fn a_turn_survives_a_store_that_stops_taking_writes_wherever_it_is() {
    sweep_faults(Act::Run, 25, |n| Fault::Commit("fail-from", n));
}

#[test]
fn a_turn_survives_a_crash_before_every_git_call() {
    sweep_faults(Act::Run, 15, |n| Fault::Git("before", n));
}

#[test]
fn a_turn_survives_a_crash_after_every_git_call() {
    sweep_faults(Act::Run, 15, |n| Fault::Git("after", n));
}

#[test]
fn a_turn_survives_one_failed_git_call_wherever_it_is() {
    sweep("Run, one failed git call", 15, |n| {
        let trial = Trial::ready_for(Act::Run, None);
        struck(&trial, Act::Run, Fault::Git("fail", n), |trial| {
            trial.names_what_it_committed()?;
            trial.judge(Act::Run)
        })
    });
}

#[test]
fn a_second_turn_survives_a_crash_before_every_commit() {
    sweep_faults(Act::Send, 20, |n| Fault::Commit("before", n));
}

#[test]
fn a_second_turn_survives_one_failed_commit_wherever_it_is() {
    sweep_faults(Act::Send, 20, |n| Fault::Commit("fail", n));
}

#[test]
fn a_second_turn_survives_a_crash_after_every_git_call() {
    sweep_faults(Act::Send, 5, |n| Fault::Git("after", n));
}

#[test]
fn a_merge_survives_a_crash_or_a_failure_at_every_commit() {
    for mode in ["before", "after", "fail", "fail-from"] {
        sweep_faults(Act::Merge, 4, |n| Fault::Commit(mode, n));
    }
}

#[test]
fn a_merge_survives_a_crash_before_every_git_call() {
    sweep_faults(Act::Merge, 10, |n| Fault::Git("before", n));
}

#[test]
fn a_merge_survives_a_crash_after_every_git_call() {
    sweep_faults(Act::Merge, 10, |n| Fault::Git("after", n));
}

/// A machine that stopped during the first checkout leaves a worktree with
/// part of its files. That is not the harness's work: committing it would
/// make a candidate that deletes the rest.
#[test]
fn a_checkout_cut_short_is_made_again_not_taken_for_work() {
    let trial = Trial::new();
    trial.act(Act::Run, Some(Fault::Git("torn", 0)));
    assert!(trial.fired());
    trial.judge(Act::Run).unwrap();
    assert_eq!(trial.git(&["show", "main:kept.txt"]), "kept");
}

/// Hold `first` at each of its commits and `git` calls in turn while a
/// second engine does `second` to the same branch, and check what the two
/// leave. Every schedule of the two with one switch, at those points, runs.
///
/// Either may refuse (its exit status says so); what is not allowed is a
/// state neither explains.
fn sweep_pairs(first: Act, second: Act, least: usize, fault: impl Fn(usize) -> Fault + Sync) {
    let what = format!("{first:?} held at {:?} for {second:?}", fault(0));
    sweep(&what, least, |n| {
        let trial = Trial::ready_for(first, None);
        let Some(held) = trial.held(first, fault(n)) else {
            return (false, Ok(()));
        };
        let (one, two, done) = trial.beside(held, second);
        let judged = match first.after() {
            Some(Act::Plan) => trial.decided_once(first, one.success(), second, two.success()),
            _ => trial.explained(first, one.success(), second, two.success()),
        }
        .map_err(|why| format!("{why} (first: {one}, second: {two}, held out: {done})"));
        (true, judged)
    });
}

/// A person commits to the target while a merge into it is held at each of
/// its `git` calls: between any read of the target and git's own compare as
/// it moves the ref. The commit is never lost, and the merge is refused or
/// is made from it.
#[test]
fn a_commit_to_the_target_during_a_merge_is_never_lost() {
    sweep("Merge held for a commit", 10, |n| {
        let trial = Trial::ready_for(Act::Merge, None);
        let Some(held) = trial.held(Act::Merge, Fault::Git("pause", n)) else {
            return (false, Ok(()));
        };
        let mine = trial.commit_by_hand("main");
        let ended = trial.let_go(held);
        let main = trial.git(&["rev-list", "main"]);
        let judged = check(main.lines().any(|commit| commit == mine), || {
            format!("the commit made during the merge is gone (merge: {ended})")
        })
        .and_then(|()| trial.yard().and_then(|yard| agrees(&yard)));
        (true, judged)
    });
}

#[test]
fn a_merge_and_a_removal_leave_one_story() {
    sweep_pairs(Act::Merge, Act::Remove, 4, |n| Fault::Commit("pause", n));
    sweep_pairs(Act::Merge, Act::Remove, 10, |n| Fault::Git("pause", n));
}

#[test]
fn two_merges_of_one_branch_integrate_it_once() {
    sweep_pairs(Act::Merge, Act::Merge, 4, |n| Fault::Commit("pause", n));
    sweep_pairs(Act::Merge, Act::Merge, 10, |n| Fault::Git("pause", n));
}

#[test]
fn a_merge_and_a_new_turn_leave_one_story() {
    sweep_pairs(Act::Merge, Act::Send, 4, |n| Fault::Commit("pause", n));
    sweep_pairs(Act::Merge, Act::Send, 10, |n| Fault::Git("pause", n));
}

#[test]
fn a_turn_cancelled_at_any_commit_settles() {
    sweep_pairs(Act::Run, Act::Cancel, 25, |n| Fault::Commit("pause", n));
}

#[test]
fn a_turn_removed_at_any_commit_leaves_nothing_or_all_of_it() {
    sweep_pairs(Act::Run, Act::Remove, 25, |n| Fault::Commit("pause", n));
}

/// Held once a record is read, which is what it writes back with the lease:
/// whatever the other did in between is not undone.
#[test]
fn what_another_engine_does_after_a_read_is_never_undone() {
    let read = |n| Fault::Commit("pause-read", n);
    for (first, second) in [
        (Act::Merge, Act::Merge),
        (Act::Merge, Act::Send),
        (Act::Send, Act::Merge),
        (Act::Merge, Act::Remove),
    ] {
        sweep_pairs(first, second, 1, read);
    }
}

/// Each named for the decision that is held and the one made meanwhile.
mod a_plan_is_decided_once {
    use super::*;

    fn held(first: Act, second: Act) {
        sweep_pairs(first, second, 1, |n| Fault::Commit("pause-read", n));
        sweep_pairs(first, second, 2, |n| Fault::Commit("pause", n));
    }

    #[test]
    fn approved_and_approved() {
        held(Act::Approve, Act::Approve);
    }

    #[test]
    fn approved_and_rejected() {
        held(Act::Approve, Act::Reject);
    }

    /// Approved as read, and written again since: refused.
    #[test]
    fn approved_and_planned_again() {
        held(Act::Approve, Act::Replan);
    }

    #[test]
    fn planned_again_and_approved() {
        held(Act::Replan, Act::Approve);
    }

    #[test]
    fn rejected_and_approved() {
        held(Act::Reject, Act::Approve);
    }
}

mod a_decision_on_a_plan_survives_a_crash_or_a_failure_at_every_commit {
    use super::*;

    fn at_every_commit(act: Act, least: usize) {
        for mode in ["before", "after", "fail", "fail-from"] {
            sweep_faults(act, least, |n| Fault::Commit(mode, n));
        }
    }

    #[test]
    fn approved() {
        at_every_commit(Act::Approve, 10);
    }

    #[test]
    fn planned_again() {
        at_every_commit(Act::Replan, 10);
    }

    #[test]
    fn rejected() {
        at_every_commit(Act::Reject, 3);
    }
}

#[test]
fn a_planning_turn_survives_a_crash_at_every_commit() {
    for mode in ["before", "after"] {
        sweep_faults(Act::Plan, 20, |n| Fault::Commit(mode, n));
    }
}

/// A turn dies after each of its commits, and its recovery at, or with a
/// failed write in, each of its own. Every third commit of the turn is a test
/// of its own: all of them in one outlast a slow runner's limit for a test.
mod a_turn_survives_a_crash_and_then_one_in_its_recovery {
    use super::*;

    fn third(part: usize, second: &'static str) {
        sweep_twice(
            Act::Run,
            7,
            |n| Fault::Commit("after", 3 * (n - 1) + part),
            |m| Fault::Commit(second, m),
        );
    }

    #[test]
    fn before_first() {
        third(1, "before");
    }

    #[test]
    fn before_second() {
        third(2, "before");
    }

    #[test]
    fn before_third() {
        third(3, "before");
    }

    #[test]
    fn after_first() {
        third(1, "after");
    }

    #[test]
    fn after_second() {
        third(2, "after");
    }

    #[test]
    fn after_third() {
        third(3, "after");
    }

    #[test]
    fn failed_write_first() {
        third(1, "fail");
    }

    #[test]
    fn failed_write_second() {
        third(2, "fail");
    }

    #[test]
    fn failed_write_third() {
        third(3, "fail");
    }
}

mod a_merge_survives_a_crash_and_then_one_in_its_recovery {
    use super::*;

    fn first(least: usize, fault: impl Fn(usize) -> Fault + Sync) {
        sweep_twice(Act::Merge, least, fault, |m| Fault::Commit("before", m));
    }

    #[test]
    fn after_a_commit() {
        first(4, |n| Fault::Commit("after", n));
    }

    /// Every third `git` call from `part`.
    fn after_git(part: usize) {
        first(3, |n| Fault::Git("after", 3 * (n - 1) + part));
    }

    #[test]
    fn after_a_git_call_first() {
        after_git(1);
    }

    #[test]
    fn after_a_git_call_second() {
        after_git(2);
    }

    #[test]
    fn after_a_git_call_third() {
        after_git(3);
    }
}

/// The sweeps of the store's commits, with the store in PostgreSQL.
#[cfg(feature = "postgres")]
mod postgres {
    use super::*;

    fn sweep(act: Act, least: usize, mode: &'static str) {
        if std::env::var("BY_TEST_POSTGRES_URL").map_or(true, |url| url.is_empty()) {
            eprintln!("skipped: set BY_TEST_POSTGRES_URL to run the PostgreSQL fault sweeps");
            return;
        }
        let scope = format!(
            "sweep-{}-{act:?}-{mode}",
            branchyard_support::new_ulid().unwrap()
        );
        sweep_faults_in(Some(&scope), act, least, |n| Fault::Commit(mode, n));
    }

    #[test]
    fn a_turn_survives_a_crash_before_every_commit() {
        sweep(Act::Run, 25, "before");
    }

    #[test]
    fn a_turn_survives_a_crash_after_every_commit() {
        sweep(Act::Run, 25, "after");
    }

    #[test]
    fn a_turn_survives_one_failed_commit_wherever_it_is() {
        sweep(Act::Run, 25, "fail");
    }

    /// Only a database server has this one: it committed, and the engine is
    /// told that it did not.
    #[test]
    fn a_turn_survives_a_commit_whose_answer_was_lost_wherever_it_is() {
        sweep(Act::Run, 25, "lost");
    }

    #[test]
    fn a_turn_survives_a_database_that_goes_away_wherever_it_does() {
        sweep(Act::Run, 25, "fail-from");
    }

    #[test]
    fn a_second_turn_survives_a_lost_answer_wherever_it_is() {
        sweep(Act::Send, 20, "lost");
    }

    #[test]
    fn a_merge_survives_a_fault_at_every_commit() {
        for mode in ["before", "after", "fail", "lost", "fail-from"] {
            sweep(Act::Merge, 4, mode);
        }
    }

    #[test]
    fn a_decision_on_a_plan_survives_a_fault_at_every_commit() {
        for mode in ["after", "lost"] {
            sweep(Act::Approve, 10, mode);
            sweep(Act::Reject, 3, mode);
        }
    }
}

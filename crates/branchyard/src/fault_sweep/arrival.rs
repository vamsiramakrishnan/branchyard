//! Work that arrives at the branch of a lead that has no turn: its child's,
//! merged into it by an engine that a fault strikes at one of its steps, and
//! a person's, committed to it while an engine merges it; and a merge that a
//! person took out of its target again. Whatever happened, "merged" means that
//! the target has all that the branch holds, so whoever merges the lead next,
//! and knows nothing of it, leaves no work out.

use std::collections::BTreeSet;
use std::time::Instant;

use super::*;

const KID: &str = "kid";

/// The lead's branch.
const LEAD: &str = "by/swept";

/// The lead after its turn, and its child after its own: the child's work is
/// on the child's branch alone.
pub(super) fn pair(yard: &Yard, agent: &Path) -> Result<(), Error> {
    let options = TaskOptions {
        delegation: Some(crate::Envelope::default()),
        delegation_server: Some(vec![agent.display().to_string()]),
        ..options(agent)
    };
    let lead = yard.task(Act::Run.prompt()).options(options.clone());
    let lead = lead.name(NAME).run()?;
    lead.delegate(options)?.spawn(crate::Spawn {
        prompt: "WRITE kid.txt=two".into(),
        name: Some(KID.into()),
        ..crate::Spawn::default()
    })?;
    lead.wait_subtree().map(|_| ())
}

/// `by merge kid --into by/swept`.
pub(super) fn arrive(yard: &Yard) -> Result<(), Error> {
    yard.merge(KID, LEAD).map(|_| ())
}

/// `by merge NAME --into TARGET`, which may find it done already.
fn merge(yard: &Yard, name: &str, target: &str) -> Result<(), String> {
    match yard.merge(name, target) {
        Ok(_) | Err(Error::AlreadyMerged { .. }) => Ok(()),
        Err(error) => Err(format!("merge {name} into {target}: {error}")),
    }
}

/// Merge the lead into main, which then has all that its branch holds.
fn merge_whole(trial: &Trial, yard: &Yard) -> Result<(), String> {
    merge(yard, NAME, "main")?;
    let lacks = trial.git(&["rev-list", &format!("main..{LEAD}")]);
    check(lacks.is_empty(), || {
        format!("the lead says merged, and main lacks {lacks}")
    })
}

fn judge(trial: &Trial) -> Result<(), String> {
    let yard = trial.yard()?;
    let left = yard.recover().map_err(|e| format!("recover: {e}"))?;
    check(left.is_empty(), || format!("recovered twice: {left:?}"))?;
    check(trial.started_here() == 0, || "recovery ran a turn".into())?;
    agrees(&yard)?;
    let info = |name: &str| -> Result<_, String> {
        let branch = yard.branch(name).map_err(|e| format!("inspect: {e}"))?;
        Ok(branch.info().clone())
    };
    let arrived = trial.git(&["ls-tree", "--name-only", LEAD, "kid.txt"]) == "kid.txt";
    let kid = info(KID)?.status;
    let says = matches!(kid, BranchStatus::Merged { .. });
    check(arrived || !says, || {
        "the child says merged, and its lead's branch lacks its work".into()
    })?;
    // As a list shows it, which brings nothing along.
    let lead = yard.store().read(NAME).map_err(|e| format!("read: {e}"))?;
    let offered = lead.info.candidate.map(|c| c.commit);
    let head = trial.git(&["rev-parse", LEAD]);
    check(offered.as_ref() == Some(&head), || {
        format!("the lead offers {offered:?}; its branch is at {head}")
    })?;
    // Whoever merges the lead now need not know that the child's merge was
    // cut off. That merge made again is the way on, and then the lead's.
    merge_whole(trial, &yard)?;
    merge(&yard, KID, LEAD)?;
    merge_whole(trial, &yard)?;
    agrees(&yard)?;
    let main = trial.git(&["ls-tree", "-r", "--name-only", "main"]);
    let main = main.split_whitespace().collect::<Vec<_>>().join(" ");
    check(main == "kept.txt kid.txt made.txt", || {
        format!("main holds {main:?}; the child was {kid:?}")
    })?;
    // Files that a cut-off merge left behind in the lead's folder are put
    // right by the look for what nobody committed, and not taken for that.
    let lead = yard.branch(NAME).map_err(|e| format!("inspect: {e}"))?;
    let left = lead
        .left_behind()
        .map_err(|e| format!("left behind: {e}"))?;
    check(left.is_empty(), || format!("only the folder has {left:?}"))?;
    let folder = lead.info().worktree.display().to_string();
    let behind = trial.git(&["-C", &folder, "status", "--porcelain"]);
    check(behind.is_empty(), || format!("the lead's folder: {behind}"))?;
    trial.git(&["fsck", "--no-dangling"]);
    Ok(())
}

fn survives(least: usize, fault: impl Fn(usize) -> Fault + Sync) {
    sweep(&format!("Arrival, {:?}", fault(0)), least, |n| {
        let trial = Trial::ready_for(Act::Arrive, None);
        struck(&trial, Act::Arrive, fault(n), judge)
    });
}

mod a_childs_work_reaches_main_with_its_leads {
    use super::*;

    #[test]
    fn after_a_crash_at_any_commit() {
        for mode in ["before", "after"] {
            survives(6, |n| Fault::Commit(mode, n));
        }
    }

    #[test]
    fn after_a_failed_commit() {
        for mode in ["fail", "fail-from"] {
            survives(6, |n| Fault::Commit(mode, n));
        }
    }

    #[test]
    fn after_a_crash_before_any_git_call() {
        survives(10, |n| Fault::Git("before", n));
    }

    #[test]
    fn after_a_crash_after_any_git_call() {
        survives(10, |n| Fault::Git("after", n));
    }

    #[test]
    fn after_a_failed_git_call() {
        survives(10, |n| Fault::Git("fail", n));
    }
}

/// That merge may not have the commit. The branch says so then, and its next
/// merge takes it.
#[test]
fn a_commit_to_a_branch_while_it_is_merged_is_never_left_out() {
    let during = |least: usize, fault: &(dyn Fn(usize) -> Fault + Sync)| {
        sweep("Merge held for a commit to its branch", least, |n| {
            let trial = Trial::ready_for(Act::Merge, None);
            let Some(held) = trial.held(Act::Merge, fault(n)) else {
                return (false, Ok(()));
            };
            let mine = trial.commit_by_hand(LEAD);
            let ended = trial.let_go(held);
            (true, left_nothing_out(&trial, &mine, ended))
        });
    };
    during(4, &|n| Fault::Commit("pause", n));
    during(1, &|n| Fault::Commit("pause-read", n));
    during(10, &|n| Fault::Git("pause", n));
}

/// A person took a merge out of main again, and merged the branch elsewhere
/// since, so that only the journal says that it is in main.
#[test]
fn a_merge_that_was_undone_is_made_again() {
    for mode in ["before", "after", "fail"] {
        sweep(&format!("Merge again, {mode} a commit"), 3, |n| {
            let trial = Trial::ready_for(Act::Merge, None);
            if let Err(why) = trial.yard().and_then(|yard| undone(&trial, &yard)) {
                return (true, Err(why));
            }
            struck(&trial, Act::Merge, Fault::Commit(mode, n), |trial| {
                let yard = trial.yard()?;
                agrees(&yard)?;
                merge_whole(trial, &yard)?;
                agrees(&yard)?;
                let branch = yard.branch(NAME).map_err(|e| format!("inspect: {e}"))?;
                let says = &branch.info().status;
                let there = matches!(says, BranchStatus::Merged { target, .. } if target == "main");
                check(there, || {
                    format!("main has all of it, and it says {says:?}")
                })
            })
        });
    }
}

/// With commits of main's own, so that neither merge is the branch's commit
/// or the other merge.
fn undone(trial: &Trial, yard: &Yard) -> Result<(), String> {
    trial.git(&["branch", "elsewhere"]);
    trial.commit_by_hand("main");
    merge(yard, NAME, "main")?;
    merge(yard, NAME, "elsewhere")?;
    trial.git(&["reset", "-q", "--hard", "HEAD~1"]);
    trial.commit_by_hand("main");
    let lacks = trial.git(&["rev-list", &format!("main..{LEAD}")]);
    check(!lacks.is_empty(), || "the merge is still there".into())
}

/// A look at a branch stores where its git branch is, as opening the
/// repository does, and holds nobody up: whoever finds a branch held leaves
/// it to the holder to wake it, or to land what is ready for it.
#[test]
fn a_look_keeps_nobody_from_a_branch() {
    let during = |fault: &(dyn Fn(usize) -> Fault + Sync)| {
        sweep("A look held for a merge", 1, |n| {
            let trial = Trial::ready_for(Act::Merge, None);
            let mine = trial.commit_by_hand(LEAD);
            let Some(held) = trial.held(Act::Recover, fault(n)) else {
                return (false, Ok(()));
            };
            let (look, merge, done) = trial.beside(held, Act::Merge);
            let judged = check(look.success() && merge.success(), || {
                format!("look: {look}, merge: {merge}, held out: {done}")
            })
            .and_then(|()| left_nothing_out(&trial, &mine, merge));
            (true, judged)
        });
    };
    during(&|n| Fault::Commit("pause", n));
    during(&|n| Fault::Commit("pause-read", n));
}

/// An agent can write where git keeps its branches and its objects, and git
/// waits for ever for what comes out of a pipe there. That branch is then shown
/// as it is stored, and every other one as it is.
#[test]
fn a_look_ends_though_git_waits_and_keeps_no_other_branch_back() {
    let trial = Trial::ready_for(Act::Arrive, None);
    let yard = trial.yard().unwrap();
    let read = |name: &str| yard.store().read(name).unwrap();
    let offers = |name: &str| read(name).info.candidate.unwrap().commit;
    let pipe = |at: PathBuf| {
        assert!(Command::new("mkfifo").arg(at).status().unwrap().success());
    };
    let kid = offers(KID);
    let look = || {
        let mine = trial.commit_by_hand(LEAD);
        wait::until("the lead to be brought along", || {
            let (both, started) = ([read(KID), read(NAME)], Instant::now());
            let soon = Duration::from_millis(500);
            crate::candidate::all_within(&yard, &both, &BTreeSet::new(), soon);
            assert!(started.elapsed() < Duration::from_secs(60));
            assert_eq!(offers(KID), kid);
            offers(NAME) == mine
        });
    };

    let (branches, commit) = (trial.root().join(".git/refs/heads/by"), "12".repeat(20));
    let objects = trial.root().join(".git/objects/12");
    std::fs::create_dir_all(&objects).unwrap();
    pipe(objects.join(&commit[2..]));
    std::fs::write(branches.join(KID), format!("{commit}\n")).unwrap();
    look();
    pipe(branches.join("pipe"));
    std::fs::write(branches.join(KID), "ref: refs/heads/by/pipe\n").unwrap();
    look();
    std::fs::remove_file(branches.join(KID)).unwrap();
    pipe(branches.join(KID));
    look();
}

fn left_nothing_out(trial: &Trial, mine: &str, ended: ExitStatus) -> Result<(), String> {
    let yard = trial.yard()?;
    agrees(&yard)?;
    let has = || {
        let main = trial.git(&["rev-list", "main"]);
        main.lines().any(|commit| commit == mine)
    };
    let branch = yard.branch(NAME).map_err(|e| format!("inspect: {e}"))?;
    let says = &branch.info().status;
    let merged = matches!(says, BranchStatus::Merged { .. });
    check(has() == merged, || {
        let has = has();
        format!("says {says:?}; main has the commit: {has} (merge: {ended})")
    })?;
    merge(&yard, NAME, "main")?;
    check(has(), || "main lacks the commit".into())?;
    agrees(&yard)
}

//! A branch offers what its git branch holds: work that reaches a branch
//! while it has no turn goes wherever the branch goes next, whoever looks at
//! the branch sees that work, and "merged X into T" means that T has all
//! that X's git branch holds. Through the SDK, against the fake ACP agent.

#![allow(clippy::panic, clippy::unwrap_used)] // tests: a panic is the failure report
use crate::common;

use std::fs;
use std::path::Path;

use branchyard::{
    Activity, Branch, BranchStatus, Envelope, Error, Policy, Spawn, TaskOptions, Yard,
};
use branchyard_testkit::wait;
use common::{assert_no_drift, fake_agent, git, Fixture};

fn delegating(f: &Fixture) -> TaskOptions {
    TaskOptions {
        delegation: Some(Envelope::default()),
        delegation_server: Some(vec![fake_agent().display().to_string()]),
        policy: Policy::allow_all(),
        ..f.options()
    }
}

/// `lead` after a turn of `prompt`.
fn lead(f: &Fixture, prompt: &str) -> Branch {
    let task = f.yard.task(prompt).options(delegating(f)).name("lead");
    task.run().unwrap()
}

/// Have `lead` start a child `name`, and see its turn through.
fn child(f: &Fixture, lead: &Branch, name: &str, prompt: &str) {
    let spawn = Spawn {
        prompt: prompt.into(),
        name: Some(name.into()),
        ..Spawn::default()
    };
    let delegate = lead.delegate(delegating(f)).unwrap();
    delegate.spawn(spawn).unwrap();
    lead.wait_subtree().unwrap();
}

/// [`lead`] and its child `kid`, which made kid.txt. Neither has a turn, and
/// `by/lead` does not have the child's work.
fn lead_and_kid(f: &Fixture, prompt: &str) -> Branch {
    let lead = lead(f, prompt);
    child(f, &lead, "kid", "WRITE kid.txt=k");
    assert!(!has(f, "by/lead", "kid.txt"));
    lead
}

/// A commit that a person makes in `branch`'s worktree: `file`, new there.
fn commit_by_hand(branch: &Branch, file: &str) -> String {
    let worktree = &branch.info().worktree;
    fs::write(worktree.join(file), "by hand\n").unwrap();
    git(worktree, &["add", file]);
    git(worktree, &["commit", "-q", "-m", "by hand"]);
    at(worktree, "HEAD")
}

fn at(dir: &Path, rev: &str) -> String {
    git(dir, &["rev-parse", rev]).trim().to_owned()
}

fn has(f: &Fixture, rev: &str, file: &str) -> bool {
    let files = f.git(&["ls-tree", "-r", "--name-only", rev]);
    files.lines().any(|line| line == file)
}

fn status(f: &Fixture, name: &str) -> BranchStatus {
    f.yard.branch(name).unwrap().info().status.clone()
}

/// The commit that `name`'s record offers.
fn offered(f: &Fixture, name: &str) -> Option<String> {
    let branch = f.yard.branch(name).unwrap();
    branch.info().candidate.as_ref().map(|c| c.commit.clone())
}

/// Merge `name` into main, which then has all that its git branch holds.
fn merge_whole(f: &Fixture, name: &str) {
    f.yard.merge(name, "main").unwrap();
    let git_branch = format!("by/{name}");
    f.git(&["merge-base", "--is-ancestor", &git_branch, "main"]);
}

/// How kid.txt reaches `by/lead`, by whose hand, and how to do it.
type Route = (&'static str, Hand, fn(&Fixture, &Branch));

#[derive(Clone, Copy, PartialEq)]
enum Hand {
    Engine,
    Person,
}

const ROUTES: [Route; 6] = [
    ("the child is merged into it", Hand::Engine, |f, _| {
        f.yard.merge("kid", "by/lead").unwrap();
    }),
    ("the child is integrated", Hand::Engine, |f, lead| {
        let delegate = lead.delegate(delegating(f)).unwrap();
        delegate.integrate("kid").unwrap();
    }),
    ("two are integrated", Hand::Engine, |f, lead| {
        child(f, lead, "two", "WRITE two.txt=2");
        let delegate = lead.delegate(delegating(f)).unwrap();
        delegate.integrate_all(&["kid", "two"]).unwrap();
    }),
    (
        "a child starts from what is left",
        Hand::Engine,
        |f, lead| {
            fs::write(lead.info().worktree.join("kid.txt"), "left\n").unwrap();
            child(f, lead, "next", "say hi");
        },
    ),
    ("git merges the child there", Hand::Person, |_, lead| {
        let worktree = &lead.info().worktree;
        git(worktree, &["merge", "-q", "--no-edit", "by/kid"]);
    }),
    ("a person commits it there", Hand::Person, |_, lead| {
        commit_by_hand(lead, "kid.txt");
    }),
];

#[test]
fn work_that_reaches_a_branch_between_its_turns_goes_where_the_branch_goes() {
    for (how, _, route) in ROUTES {
        let f = Fixture::new();
        let lead = lead_and_kid(&f, "WRITE lead.txt=l");
        route(&f, &lead);
        assert!(has(&f, "by/lead", "kid.txt"), "{how}");
        merge_whole(&f, "lead");
        for file in ["lead.txt", "kid.txt"] {
            assert!(has(&f, "main", file), "{how}: main lacks {file}");
        }
        assert!(matches!(status(&f, "lead"), BranchStatus::Merged { .. }));
        assert_no_drift(&f.yard);
    }
}

/// A list shows what is stored. What the engine brings to a branch it stores
/// there at once, and what a person brings as it opens the repository.
#[test]
fn a_list_shows_what_reached_a_branch() {
    for (how, hand, route) in ROUTES {
        let f = Fixture::new();
        let lead = lead_and_kid(&f, "WRITE lead.txt=l");
        route(&f, &lead);
        let yard = match hand {
            Hand::Engine => f.yard.clone(),
            Hand::Person => Yard::open(&f.root).unwrap(),
        };
        let mut listed = yard.branches().unwrap().into_iter();
        let info = listed.find(|info| info.name == "lead").unwrap();
        let offered = info.candidate.map(|c| c.commit);
        assert_eq!(offered, Some(at(&f.root, "by/lead")), "{how}");
    }

    // One that keeps the repository open looks again when it is told to.
    let f = Fixture::new();
    let lead = lead(&f, "say hi");
    let commit = commit_by_hand(&lead, "new.txt");
    f.yard.catch_up().unwrap();
    let listed = f.yard.branches().unwrap().remove(0);
    assert_eq!(listed.status, BranchStatus::Ready);
    assert_eq!(listed.candidate.unwrap().commit, commit);
}

/// Every look at a branch shows, or takes, what a merge would: each comes
/// first after a commit made by hand.
#[test]
fn whoever_looks_at_a_branch_sees_what_a_merge_would_take() {
    type Look = (&'static str, fn(&Fixture, &Branch) -> Option<String>);
    let looks: [Look; 10] = [
        ("branch", |f, _| offered(f, "lead")),
        ("inspect", |f, lead| {
            let delegate = lead.delegate(delegating(f)).unwrap();
            let inspected = delegate.inspect("lead").unwrap();
            inspected.candidate.map(|c| c.commit)
        }),
        ("changes", |_, lead| lead.changes().unwrap().commit),
        ("reviews", |_, lead| lead.reviews().unwrap().candidate),
        ("compare", |f, _| {
            let compared = f.yard.compare(&["lead".into()], false).unwrap();
            compared.into_iter().next().unwrap().candidate
        }),
        ("fork", |f, lead| {
            let fork = lead.fork("say hi", true, f.options()).unwrap();
            let info = fork.info().clone();
            f.yard.remove(&info.name).unwrap();
            Some(info.base)
        }),
        ("try", |f, _| {
            let tried = f.yard.try_on("lead").unwrap();
            f.yard.try_off(false).unwrap();
            Some(tried.commit)
        }),
        ("check", |_, lead| {
            let run = lead.verify_candidate().unwrap().unwrap();
            assert!(run.passed, "{run:?}");
            Some(run.commit)
        }),
        ("push", |f, lead| {
            let remote = f.dir.join("remote.git");
            let remote = remote.to_str().unwrap();
            Some(lead.push_candidate(remote, "theirs", false).unwrap().commit)
        }),
        ("push over a commit", |f, lead| {
            let remote = f.dir.join("remote.git");
            let there = at(&remote, "theirs");
            let remote = remote.to_str().unwrap();
            let pushed = lead.push_candidate_leased(remote, "theirs", &there);
            Some(pushed.unwrap().commit)
        }),
    ];
    let f = Fixture::new();
    f.git(&["init", "-q", "--bare", "../remote.git"]);
    let task = f.yard.task("WRITE lead.txt=l").options(TaskOptions {
        check: Some(vec!["true".into()]),
        ..delegating(&f)
    });
    let lead = task.name("lead").run().unwrap();
    for (i, (what, look)) in looks.into_iter().enumerate() {
        let commit = commit_by_hand(&lead, &format!("{i}.txt"));
        assert_eq!(look(&f, &lead), Some(commit), "{what}");
    }
    commit_by_hand(&lead, "last.txt");
    assert!(lead.diff().unwrap().contains("+++ b/last.txt"));
    child(&f, &lead, "kid", "WRITE kid.txt=k");
    commit_by_hand(&lead, "between.txt");
    let between = f.yard.diff_between("kid", "lead").unwrap();
    assert!(between.contains("+++ b/between.txt"), "{between}");
    assert_no_drift(&f.yard);
}

#[test]
fn a_branch_is_ready_while_it_holds_something_to_merge() {
    let f = Fixture::new();
    let lead = lead(&f, "say hi");
    assert_eq!(lead.info().status, BranchStatus::NoChanges);
    let commit = commit_by_hand(&lead, "new.txt");
    assert_eq!(status(&f, "lead"), BranchStatus::Ready);
    assert_eq!(offered(&f, "lead"), Some(commit));

    git(&lead.info().worktree, &["reset", "-q", "--hard", "HEAD~1"]);
    assert_eq!(status(&f, "lead"), BranchStatus::NoChanges);
    assert_eq!(offered(&f, "lead"), None);
    let said = lead.events().unwrap().into_iter().rev();
    let warning = said
        .map(|e| e.activity)
        .find_map(|activity| match activity {
            Activity::Warning(text) => Some(text),
            _ => None,
        });
    assert_eq!(
        warning.as_deref(),
        Some("by/lead has the files it started from again, and nothing to merge")
    );
    let refused = f.yard.merge("lead", "main").unwrap_err();
    assert!(matches!(refused, Error::NoCandidate(_)), "{refused}");
    assert_no_drift(&f.yard);
}

#[test]
fn a_merged_branch_is_ready_again_only_for_what_its_target_lacks() {
    let f = Fixture::new();
    let lead = lead_and_kid(&f, "WRITE lead.txt=l");
    merge_whole(&f, "lead");
    let merged = status(&f, "lead");
    f.git(&["commit", "-q", "--allow-empty", "-m", "on main"]);
    // Brought up to main, it has nothing that main lacks.
    let worktree = &lead.info().worktree;
    git(worktree, &["merge", "-q", "--no-edit", "main"]);
    assert_eq!(status(&f, "lead"), merged);
    let again = f.yard.merge("lead", "main").unwrap_err();
    assert!(matches!(again, Error::AlreadyMerged { .. }), "{again}");

    f.yard.merge("kid", "by/lead").unwrap();
    assert_eq!(status(&f, "lead"), BranchStatus::Ready);
    merge_whole(&f, "lead");
    assert!(has(&f, "main", "kid.txt"));
    assert!(matches!(status(&f, "lead"), BranchStatus::Merged { .. }));
    assert_no_drift(&f.yard);
}

/// Merged into one branch, it may go into others, each time with what it
/// holds by then: what it got since, and nothing that it let go of.
#[test]
fn a_merged_branch_goes_elsewhere_with_what_it_holds_by_then() {
    let f = Fixture::new();
    f.git(&["branch", "more"]);
    f.git(&["branch", "less"]);
    let lead = lead_and_kid(&f, "WRITE lead.txt=l");
    let worktree = &lead.info().worktree;
    merge_whole(&f, "lead");
    merge_whole(&f, "kid");
    // It gets the child's work from main.
    git(worktree, &["merge", "-q", "--no-edit", "main"]);
    f.yard.merge("lead", "more").unwrap();
    f.git(&["merge-base", "--is-ancestor", "by/lead", "more"]);
    assert!(has(&f, "more", "lead.txt") && has(&f, "more", "kid.txt"));

    git(worktree, &["reset", "-q", "--hard", "HEAD~1"]);
    f.yard.merge("lead", "less").unwrap();
    assert!(has(&f, "less", "lead.txt") && !has(&f, "less", "kid.txt"));

    git(worktree, &["reset", "-q", "--hard", &lead.info().base]);
    assert!(matches!(status(&f, "lead"), BranchStatus::Merged { .. }));
    let nothing = f.yard.merge("lead", "more").unwrap_err();
    assert!(matches!(nothing, Error::NoCandidate(_)), "{nothing}");
    assert_no_drift(&f.yard);
}

#[test]
fn a_branch_whose_turn_failed_stays_so_and_offers_what_it_holds() {
    let f = Fixture::new();
    let lead = lead(&f, "WRITE lead.txt=l EXIT");
    let failed = lead.info().status.clone();
    assert!(matches!(failed, BranchStatus::Failed { .. }), "{failed:?}");
    let commit = commit_by_hand(&lead, "fixed.txt");
    assert_eq!(status(&f, "lead"), failed);
    assert_eq!(offered(&f, "lead"), Some(commit));
    merge_whole(&f, "lead");
    assert!(has(&f, "main", "fixed.txt"));
    assert_no_drift(&f.yard);
}

/// While its turn runs, what the branch offers is for the end of the turn to
/// say.
#[test]
fn what_reaches_a_branch_during_its_turn_is_recorded_as_the_turn_ends() {
    let f = Fixture::new();
    let lead = lead_and_kid(&f, "WRITE lead.txt=l");
    let before = offered(&f, "lead");
    let (started, go) = (f.dir.join("started"), f.dir.join("go"));
    let prompt = format!(
        "SH touch {}; until [ -f {} ]; do sleep 0.05; done; echo t > turn.txt",
        started.display(),
        go.display()
    );
    std::thread::scope(|scope| {
        let turn = scope.spawn(|| lead.send(&prompt, delegating(&f)).unwrap());
        wait::until("the turn runs", || started.exists());
        f.yard.merge("kid", "by/lead").unwrap();
        assert!(has(&f, "by/lead", "kid.txt"));
        assert_eq!(status(&f, "lead"), BranchStatus::Running);
        assert_eq!(offered(&f, "lead"), before);
        fs::write(&go, "").unwrap();
        turn.join().unwrap();
    });
    assert_eq!(offered(&f, "lead"), Some(at(&f.root, "by/lead")));
    merge_whole(&f, "lead");
    for file in ["kid.txt", "turn.txt"] {
        assert!(has(&f, "main", file), "main lacks {file}");
    }
    assert_no_drift(&f.yard);
}

/// A merge never says that it merged a branch when it could only merge
/// something else.
#[test]
fn a_branch_moved_off_the_commit_it_started_from_is_refused_until_it_is_back() {
    let f = Fixture::new();
    fs::write(f.root.join("second.txt"), "2\n").unwrap();
    f.git(&["add", "."]);
    f.git(&["commit", "-q", "-m", "second"]);
    let base = at(&f.root, "main");
    let lead = lead(&f, "WRITE lead.txt=l");
    let worktree = &lead.info().worktree;
    git(worktree, &["reset", "-q", "--hard", "main~1"]);
    let off = commit_by_hand(&lead, "off.txt");

    let refused = f.yard.merge("lead", "main").unwrap_err();
    assert!(matches!(refused, Error::InvalidCandidate(_)), "{refused}");
    let why = refused.to_string();
    assert!(why.contains(&off) && why.contains(&base), "{why}");
    assert_eq!(at(&f.root, "main"), base);
    assert_eq!(status(&f, "lead"), BranchStatus::Ready);

    git(worktree, &["rebase", "-q", "main"]);
    merge_whole(&f, "lead");
    assert!(has(&f, "main", "off.txt"));
    assert_no_drift(&f.yard);
}

/// A merge that someone took out of its target again is made again, by
/// whichever step. The branch's record still says it, and so does the
/// journal, when the branch was merged elsewhere since.
#[test]
fn a_merge_that_was_taken_out_again_is_made_again() {
    let f = Fixture::new();
    let lead = lead_and_kid(&f, "WRITE lead.txt=l");
    let undo = || {
        f.git(&["reset", "-q", "--hard", "HEAD~1"]);
        assert!(!has(&f, "main", "kid.txt"));
    };
    let rewind = || {
        lead.rewind(1).unwrap();
        assert!(!has(&f, "by/lead", "kid.txt"));
    };

    merge_whole(&f, "kid");
    undo();
    merge_whole(&f, "kid");
    undo();
    f.yard.merge("kid", "by/lead").unwrap();
    merge_whole(&f, "kid");
    assert!(has(&f, "main", "kid.txt"));

    rewind();
    f.yard.merge("kid", "by/lead").unwrap();
    assert!(has(&f, "by/lead", "kid.txt"));
    rewind();
    let delegate = lead.delegate(delegating(&f)).unwrap();
    assert!(!delegate.integrate("kid").unwrap().already);
    assert!(has(&f, "by/lead", "kid.txt"));
    merge_whole(&f, "lead");
    assert_no_drift(&f.yard);
}

/// One that is still there is not made twice, whatever its commit is now.
#[test]
fn a_merge_that_its_target_still_has_is_not_made_again() {
    let f = Fixture::new();
    let lead = lead_and_kid(&f, "WRITE lead.txt=l");
    f.yard.merge("kid", "by/lead").unwrap();
    for reworded in [false, true] {
        if reworded {
            let worktree = &lead.info().worktree;
            git(worktree, &["commit", "-q", "--amend", "-m", "the child's"]);
        }
        let before = at(&f.root, "by/lead");
        let refused = f.yard.merge("kid", "by/lead").unwrap_err();
        assert!(matches!(refused, Error::AlreadyMerged { .. }), "{refused}");
        let delegate = lead.delegate(delegating(&f)).unwrap();
        assert!(delegate.integrate("kid").unwrap().already);
        assert_eq!(at(&f.root, "by/lead"), before);
    }
    assert_no_drift(&f.yard);
}

/// Removing a branch that was merged keeps its git branch: what was
/// committed to it since is nowhere else.
#[test]
fn removing_a_merged_branch_keeps_what_was_committed_to_it_since() {
    let f = Fixture::new();
    let lead = lead(&f, "WRITE lead.txt=l");
    merge_whole(&f, "lead");
    let commit = commit_by_hand(&lead, "since.txt");
    assert_eq!(status(&f, "lead"), BranchStatus::Ready);
    f.yard.remove("lead").unwrap();
    assert_eq!(at(&f.root, "by/lead"), commit);
    assert!(!lead.info().worktree.exists());
}

/// One whose work no merge took goes with its git branch, as it always did:
/// one that had merged and then ran a turn again is such a one.
#[test]
fn removing_a_branch_whose_last_turn_was_not_merged_takes_its_git_branch() {
    let f = Fixture::new();
    let lead = lead(&f, "WRITE lead.txt=l");
    merge_whole(&f, "lead");
    lead.send("WRITE more.txt=m", delegating(&f)).unwrap();
    f.yard.remove("lead").unwrap();
    assert_eq!(f.git(&["branch", "--list", "by/lead"]), "");
}

/// With no git branch to say otherwise, the branch offers what is recorded.
#[test]
fn a_branch_whose_git_branch_is_gone_offers_what_is_recorded() {
    let f = Fixture::new();
    for unreadable in [false, true] {
        let lead = lead(&f, "WRITE lead.txt=l");
        let recorded = lead.info().candidate.clone();
        match unreadable {
            true => fs::write(f.root.join(".git/refs/heads/by/lead"), "no commit\n").unwrap(),
            false => drop(f.git(&["update-ref", "-d", "refs/heads/by/lead"])),
        }
        let now = f.yard.branch("lead").unwrap();
        assert_eq!(now.info().candidate, recorded);
        assert_eq!(now.info().status, BranchStatus::Ready);
        f.yard.merge("lead", "main").unwrap();
        assert!(has(&f, "main", "lead.txt"));
        f.yard.remove("lead").unwrap();
        f.git(&["reset", "-q", "--hard", "HEAD~1"]);
    }
}

/// When git cannot tell what the branch holds, nobody merges it for what it
/// held before, and it can still be looked at and removed.
#[test]
fn a_branch_at_a_commit_that_is_missing_is_not_merged_and_can_be_removed() {
    let f = Fixture::new();
    let lead = lead(&f, "WRITE lead.txt=l");
    let missing = format!("{}\n", "12".repeat(20));
    fs::write(f.root.join(".git/refs/heads/by/lead"), missing).unwrap();
    let shown = f.yard.branch("lead").unwrap();
    assert_eq!(shown.info().candidate, lead.info().candidate);
    let refused = f.yard.merge("lead", "main").unwrap_err();
    assert!(matches!(refused, Error::Git(_)), "{refused}");
    assert!(!has(&f, "main", "lead.txt"));
    f.yard.remove("lead").unwrap();
    let gone = f.yard.branch("lead");
    assert!(matches!(gone, Err(Error::UnknownBranch(_))));
}

#[test]
fn uncommitted_names_what_the_next_turn_would_commit() {
    let f = Fixture::new();
    let lead = lead(&f, "WRITE lead.txt=l WRITE old.txt=o");
    let worktree = &lead.info().worktree;
    assert_eq!(lead.uncommitted().unwrap(), [""; 0]);
    fs::write(worktree.join("lead.txt"), "changed\n").unwrap();
    fs::create_dir(worktree.join("new dir")).unwrap();
    fs::write(worktree.join("new dir/é.txt"), "new\n").unwrap();
    fs::remove_file(worktree.join("old.txt")).unwrap();
    fs::write(worktree.join(".gitignore"), "*.log\n").unwrap();
    fs::write(worktree.join("build.log"), "ignored\n").unwrap();
    let left = [".gitignore", "lead.txt", "new dir/é.txt", "old.txt"];
    assert_eq!(lead.uncommitted().unwrap(), left);
    // Merging leaves them out, and where they are.
    merge_whole(&f, "lead");
    assert_eq!(f.git(&["show", "main:lead.txt"]), "l\n");
    assert_eq!(lead.uncommitted().unwrap(), left);
    // The next turn commits them.
    lead.send("say hi", delegating(&f)).unwrap();
    assert_eq!(lead.uncommitted().unwrap(), [""; 0]);
    merge_whole(&f, "lead");
    assert_eq!(f.git(&["show", "main:lead.txt"]), "changed\n");
    // A folder that is gone has none.
    fs::remove_dir_all(worktree).unwrap();
    assert_eq!(lead.uncommitted().unwrap(), [""; 0]);
}

/// With something else checked out in the branch's folder, nobody can tell
/// what its next turn would commit, and that is no reason to say "nothing".
#[test]
fn uncommitted_fails_while_the_folder_has_something_else_checked_out() {
    let f = Fixture::new();
    let lead = lead(&f, "WRITE lead.txt=l");
    let worktree = &lead.info().worktree;
    fs::write(worktree.join("left.txt"), "left\n").unwrap();
    for other in [&["--detach"][..], &["-b", "mine"]] {
        git(worktree, &[&["checkout", "-q"], other].concat());
        let error = lead.uncommitted().unwrap_err().to_string();
        assert!(error.contains("no worktree has by/lead"), "{error}");
    }
    git(worktree, &["checkout", "-q", "by/lead"]);
    assert_eq!(lead.uncommitted().unwrap(), ["left.txt"]);
}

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
    let looks: [Look; 7] = [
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
    ];
    let f = Fixture::new();
    let lead = lead(&f, "WRITE lead.txt=l");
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

/// A merged branch with the files it started from took its work back, by hand
/// or in a turn. Its target has that work until someone merges this too.
#[test]
fn a_merged_branch_that_takes_its_work_back_has_that_to_merge() {
    type TakeBack = fn(&Fixture, Branch) -> BranchStatus;
    let by_hand: TakeBack = |f, branch| {
        let worktree = &branch.info().worktree;
        git(worktree, &["revert", "--no-edit", "HEAD"]);
        status(f, &branch.info().name)
    };
    let in_a_turn: TakeBack = |f, branch| {
        let sent = branch.send("SH git rm -q lead.txt", delegating(f));
        sent.unwrap().info().status.clone()
    };
    for take_back in [by_hand, in_a_turn] {
        let f = Fixture::new();
        let never_merged = lead(&f, "WRITE lead.txt=l");
        assert_eq!(take_back(&f, never_merged), BranchStatus::NoChanges);
        assert_eq!(offered(&f, "lead"), None);
        f.yard.remove("lead").unwrap();

        let lead = lead(&f, "WRITE lead.txt=l");
        merge_whole(&f, "lead");
        assert_eq!(take_back(&f, lead), BranchStatus::Ready);
        assert!(has(&f, "main", "lead.txt"));
        merge_whole(&f, "lead");
        assert!(!has(&f, "main", "lead.txt"));
        assert!(matches!(status(&f, "lead"), BranchStatus::Merged { .. }));
        assert_no_drift(&f.yard);
    }
}

/// Nothing lands a discarded branch by itself, and who merges or integrates
/// it by name all the same gets all that it holds.
#[test]
fn a_discarded_branch_that_someone_merges_brings_all_it_holds() {
    let f = Fixture::new();
    let lead = lead_and_kid(&f, "WRITE lead.txt=l");
    child(&f, &lead, "two", "WRITE two.txt=2");
    for (name, late) in [("kid", "kid-late.txt"), ("two", "two-late.txt")] {
        f.yard.discard(name, "not now").unwrap();
        let commit = commit_by_hand(&f.yard.branch(name).unwrap(), late);
        assert!(matches!(status(&f, name), BranchStatus::Discarded { .. }));
        assert_eq!(offered(&f, name), Some(commit));
    }
    let delegate = lead.delegate(delegating(&f)).unwrap();
    f.yard.merge("kid", "by/lead").unwrap();
    delegate.integrate("two").unwrap();
    merge_whole(&f, "lead");
    for file in ["kid.txt", "kid-late.txt", "two.txt", "two-late.txt"] {
        assert!(has(&f, "main", file), "main lacks {file}");
    }
    assert_no_drift(&f.yard);
}

/// A commit made by hand makes a merged branch `ready` again. To rewind it
/// would still leave the merge behind, and drop that commit.
#[test]
fn a_branch_whose_last_turn_was_merged_is_not_rewound() {
    let f = Fixture::new();
    let lead = lead(&f, "WRITE lead.txt=l");
    merge_whole(&f, "lead");
    let commit = commit_by_hand(&lead, "since.txt");
    assert_eq!(status(&f, "lead"), BranchStatus::Ready);
    let refused = lead.rewind(1).unwrap_err();
    assert!(matches!(refused, Error::Denied(_)), "{refused}");
    assert!(refused.to_string().contains("was merged into main"));
    assert_eq!(at(&f.root, "by/lead"), commit);
    // A turn that nobody merged can be taken back.
    lead.send("WRITE more.txt=m", delegating(&f)).unwrap();
    lead.rewind(1).unwrap();
    assert!(!has(&f, "by/lead", "more.txt"));
    assert_no_drift(&f.yard);
}

/// A lead merged while it waits on its children is `ready` again for what
/// they bring it, and stays merged when its target has all that it holds.
#[test]
fn a_branch_merged_while_it_waits_on_its_children_takes_their_work_next() {
    let f = Fixture::new();
    let lead = lead(&f, "WRITE lead.txt=l");
    let go = f.dir.join("go");
    let spawn = Spawn {
        prompt: format!(
            "SH until [ -f {} ]; do sleep 0.05; done; echo k > kid.txt",
            go.display()
        ),
        name: Some("kid".into()),
        ..Spawn::default()
    };
    let delegate = lead.delegate(delegating(&f)).unwrap();
    delegate.spawn(spawn).unwrap();
    lead.send("say hi", delegating(&f)).unwrap();
    assert_eq!(status(&f, "lead"), BranchStatus::WaitingOnChildren);
    merge_whole(&f, "lead");
    let merged = status(&f, "lead");
    f.git(&["commit", "-q", "--allow-empty", "-m", "on main"]);
    git(&lead.info().worktree, &["merge", "-q", "main"]);
    assert_eq!(status(&f, "lead"), merged);

    fs::write(&go, "").unwrap();
    lead.wait_subtree().unwrap();
    f.yard.merge("kid", "by/lead").unwrap();
    assert_eq!(status(&f, "lead"), BranchStatus::Ready);
    merge_whole(&f, "lead");
    assert!(has(&f, "main", "kid.txt"));
    assert_no_drift(&f.yard);
}

/// A merged branch whose next turn waits on its children is merged again when
/// that settles, also when it was brought up to its target meanwhile.
#[test]
fn a_merged_branch_that_waits_on_its_children_stays_merged() {
    let f = Fixture::new();
    let lead = lead(&f, "WRITE lead.txt=l");
    merge_whole(&f, "lead");
    let go = f.dir.join("go");
    let spawn = Spawn {
        prompt: format!("SH until [ -f {} ]; do sleep 0.05; done", go.display()),
        name: Some("kid".into()),
        ..Spawn::default()
    };
    let delegate = lead.delegate(delegating(&f)).unwrap();
    delegate.spawn(spawn).unwrap();
    lead.send("say hi", delegating(&f)).unwrap();
    assert_eq!(status(&f, "lead"), BranchStatus::WaitingOnChildren);
    f.git(&["commit", "-q", "--allow-empty", "-m", "on main"]);
    git(&lead.info().worktree, &["merge", "-q", "main"]);
    assert_eq!(offered(&f, "lead"), Some(at(&f.root, "main")));

    fs::write(&go, "").unwrap();
    lead.wait_subtree().unwrap();
    let after = status(&f, "lead");
    assert!(matches!(after, BranchStatus::Merged { .. }), "{after:?}");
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

/// So is one that plain git made after it, with what reached the branch
/// since: the target still has the first of them.
#[test]
fn a_later_merge_that_was_taken_out_again_is_made_again() {
    let f = Fixture::new();
    let lead = lead_and_kid(&f, "WRITE lead.txt=l");
    let worktree = &lead.info().worktree;
    let kid = f.yard.branch("kid").unwrap();
    let merged = |name: &str| matches!(status(&f, name), BranchStatus::Merged { .. });

    f.yard.merge("kid", "by/lead").unwrap();
    commit_by_hand(&kid, "later.txt");
    git(worktree, &["merge", "-q", "--no-edit", "by/kid"]);
    assert!(merged("kid"));
    git(worktree, &["reset", "-q", "--hard", "HEAD~1"]);
    assert!(has(&f, "by/lead", "kid.txt") && !has(&f, "by/lead", "later.txt"));
    let delegate = lead.delegate(delegating(&f)).unwrap();
    assert!(!delegate.integrate("kid").unwrap().already);
    assert!(has(&f, "by/lead", "later.txt"));

    merge_whole(&f, "lead");
    commit_by_hand(&lead, "last.txt");
    f.git(&["merge", "-q", "--no-edit", "by/lead"]);
    assert!(merged("lead"));
    f.git(&["reset", "-q", "--hard", "HEAD~1"]);
    assert!(has(&f, "main", "later.txt") && !has(&f, "main", "last.txt"));
    merge_whole(&f, "lead");
    assert!(has(&f, "main", "last.txt"));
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
/// held before, and it can still be set aside and removed.
#[test]
fn a_branch_at_a_commit_that_is_missing_is_not_merged_and_can_be_removed() {
    let f = Fixture::new();
    let lead = lead(&f, "WRITE lead.txt=l");
    f.lose("lead");
    let refused = f.yard.merge("lead", "main").unwrap_err();
    assert!(matches!(refused, Error::Git(_)), "{refused}");
    let refused = lead.fork("say hi", true, f.options()).err().unwrap();
    assert!(matches!(refused, Error::Git(_)), "{refused}");
    assert!(!has(&f, "main", "lead.txt"));
    let aside = f.yard.discard("lead", "its commit is missing").unwrap();
    assert!(matches!(aside.status, BranchStatus::Discarded { .. }));
    f.yard.remove("lead").unwrap();
    let gone = f.yard.branch("lead");
    assert!(matches!(gone, Err(Error::UnknownBranch(_))));
}

/// What the turns of such a branch made can still be looked at, next to the
/// others, and built on from where a turn ended.
#[test]
fn a_branch_at_a_commit_that_is_missing_can_still_be_looked_at() {
    let f = Fixture::new();
    let (lead, other) = (lead(&f, "WRITE lead.txt=l"), "other".to_owned());
    f.task("WRITE other.txt=o").name(&other).run().unwrap();
    let commit = offered(&f, "lead");
    let diff = f.yard.diff_between("lead", &other).unwrap();
    f.lose("lead");

    assert_eq!(offered(&f, "lead"), commit);
    let compared = f.yard.compare(&["lead".into(), other], false).unwrap();
    assert_eq!(compared[0].candidate, commit);
    assert_eq!(f.yard.diff_between("lead", "other").unwrap(), diff);
    assert!(lead.diff().unwrap().contains("+++ b/lead.txt"));
    assert_eq!(lead.changes().unwrap().commit, commit);
    assert_eq!(lead.reviews().unwrap().candidate, commit);
    let fork = lead.fork_at(1, "say hi", f.options()).unwrap();
    assert!(has(&f, &fork.info().git_branch, "lead.txt"));
}

/// Somebody chose a commit that they saw. What reached the branch since then
/// was seen by nobody.
#[test]
fn merge_at_takes_the_commit_that_was_chosen_and_no_other() {
    let f = Fixture::new();
    let lead = lead(&f, "WRITE lead.txt=l");
    let chosen = offered(&f, "lead").unwrap();
    let late = commit_by_hand(&lead, "late.txt");
    let main = at(&f.root, "main");
    let refused = f.yard.merge_at("lead", &chosen, "main").unwrap_err();
    let Error::StaleCandidate {
        branch,
        expected,
        actual,
    } = refused
    else {
        panic!("{refused}");
    };
    assert_eq!((&*branch, expected, &actual), ("lead", chosen, &late));
    assert_eq!(at(&f.root, "main"), main);
    assert_eq!(status(&f, "lead"), BranchStatus::Ready);
    f.yard.merge_at("lead", &late, "main").unwrap();
    assert!(has(&f, "main", "late.txt"));
}

/// What nobody committed in `branch`'s folder, which has nothing else that
/// its commits lack.
fn uncommitted(branch: &Branch) -> Vec<String> {
    let left = branch.left_behind().unwrap();
    assert_eq!(left.is_empty(), left.uncommitted.is_empty(), "{left:?}");
    left.uncommitted
}

#[test]
fn a_merge_leaves_behind_what_the_next_turn_would_commit() {
    let f = Fixture::new();
    let lead = lead(&f, "WRITE lead.txt=l WRITE old.txt=o");
    let worktree = &lead.info().worktree;
    assert_eq!(uncommitted(&lead), [""; 0]);
    fs::write(worktree.join("lead.txt"), "changed\n").unwrap();
    fs::create_dir(worktree.join("new dir")).unwrap();
    fs::write(worktree.join("new dir/é.txt"), "new\n").unwrap();
    fs::remove_file(worktree.join("old.txt")).unwrap();
    fs::write(worktree.join(".gitignore"), "*.log\n").unwrap();
    fs::write(worktree.join("build.log"), "ignored\n").unwrap();
    let left = [".gitignore", "lead.txt", "new dir/é.txt", "old.txt"];
    assert_eq!(uncommitted(&lead), left);
    merge_whole(&f, "lead");
    assert_eq!(f.git(&["show", "main:lead.txt"]), "l\n");
    assert_eq!(uncommitted(&lead), left);
    // The next turn commits them.
    lead.send("say hi", delegating(&f)).unwrap();
    assert_eq!(uncommitted(&lead), [""; 0]);
    merge_whole(&f, "lead");
    assert_eq!(f.git(&["show", "main:lead.txt"]), "changed\n");
    // A folder that is gone has none.
    fs::remove_dir_all(worktree).unwrap();
    assert_eq!(uncommitted(&lead), [""; 0]);
}

/// An agent may make a git repository of its own for what it writes, as some
/// project generators do. The branch's commits have none of those files.
#[test]
fn a_merge_leaves_behind_the_files_of_a_repository_that_an_agent_made() {
    let f = Fixture::new();
    let own = "git init -q app && cd app && echo w > w.txt && git add . \
               && git -c user.name=T -c user.email=t@localhost commit -q -m own";
    let lead = lead(&f, &format!("SH {own}"));
    merge_whole(&f, "lead");
    assert!(!has(&f, "main", "app/w.txt"));
    let left = lead.left_behind().unwrap();
    assert_eq!(left.repositories, ["app"]);
    assert!(!left.is_empty());
    assert_eq!(
        (left.uncommitted, left.submodules),
        (Vec::new(), Vec::new())
    );
    // Another turn can put that right.
    let as_files = "SH rm -rf app/.git && git rm -q --cached app";
    lead.send(as_files, delegating(&f)).unwrap();
    merge_whole(&f, "lead");
    assert!(has(&f, "main", "app/w.txt"));
    assert!(lead.left_behind().unwrap().is_empty());
}

/// With something else checked out in the branch's folder, or nothing, nobody
/// can tell what its next turn would commit, and that is no reason to say
/// "nothing".
#[test]
fn left_behind_fails_while_the_folder_has_something_else_checked_out() {
    let f = Fixture::new();
    let lead = lead(&f, "WRITE lead.txt=l");
    let worktree = &lead.info().worktree;
    let refused = || lead.left_behind().unwrap_err().to_string();
    fs::write(worktree.join("left.txt"), "left\n").unwrap();
    for (other, on) in [("-bmine", "mine"), ("--detach", "no branch")] {
        git(worktree, &["checkout", "-q", other]);
        let error = refused();
        assert!(
            error.ends_with(&format!("lead has {on} checked out, and not by/lead")),
            "{error}"
        );
    }
    // Somebody has the branch in a folder of theirs, which is the one that a
    // removal of the branch would delete.
    let theirs = f.dir.join("theirs");
    f.git(&["worktree", "add", "-q", theirs.to_str().unwrap(), "by/lead"]);
    for own_folder_is_gone in [false, true] {
        if own_folder_is_gone {
            fs::rename(worktree, f.dir.join("aside")).unwrap();
        }
        let error = refused();
        assert!(
            error.contains("by/lead is checked out in") && error.contains("/theirs, and not in"),
            "{error}"
        );
    }
    f.git(&["worktree", "remove", theirs.to_str().unwrap()]);
    fs::rename(f.dir.join("aside"), worktree).unwrap();
    git(worktree, &["checkout", "-q", "by/lead"]);
    assert_eq!(uncommitted(&lead), ["left.txt"]);
    // Git in the folder would answer for the repository that it lies in.
    fs::remove_file(worktree.join(".git")).unwrap();
    assert_eq!(uncommitted(&lead), ["left.txt"]);
}

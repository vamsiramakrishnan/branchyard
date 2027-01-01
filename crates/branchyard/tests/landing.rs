//! Landing through the SDK against the fake ACP agent: a child its parent
//! left to the engine is integrated into the parent's branch once it is
//! ready while the parent waits on its children; one that cannot land is
//! sent a turn to fix its work, and left for its parent after
//! `LAND_FIXES` of them; and the parent's wake says what landed.

#![allow(clippy::panic, clippy::unwrap_used)] // tests: a panic is the failure report
use crate::common;

use std::fs;
use std::path::{Path, PathBuf};

use branchyard::{
    Activity, After, Branch, BranchStatus, Budget, CheckVerdict, ChildBudget, Envelope, GraphEdit,
    Policy, ReviewSpec, Seat, Seats, Spawn, SpawnSpec, TaskOptions,
};
use branchyard_testkit::wait;
use common::{fake_agent, Fixture};

/// Options that delegate, with `land` as the fake agent's script for a
/// turn the engine sends a child to make its work land.
fn delegating(f: &Fixture, land: Option<&Path>) -> TaskOptions {
    let agent = fake_agent().display().to_string();
    let command = match land {
        Some(script) => vec![
            "env".to_owned(),
            format!("FAKE_ACP_LAND={}", script.display()),
            agent,
        ],
        None => vec![agent],
    };
    TaskOptions {
        delegation: Some(Envelope::default()),
        delegation_server: Some(vec![fake_agent().display().to_string()]),
        policy: Policy::allow_all(),
        command: Some(command),
        ..f.options()
    }
}

/// A child's prompt that waits for `go` to exist, then runs `then` in its
/// worktree; so its parent's turn ends while it still runs.
fn held(go: &Path, then: &str) -> String {
    format!(
        "SH until [ -f {} ]; do sleep 0.05; done; {then}",
        go.display()
    )
}

fn landing(prompt: String, name: &str) -> Spawn {
    Spawn {
        prompt,
        name: Some(name.into()),
        land: true,
        ..Spawn::default()
    }
}

/// `root` after a first turn, its delegate, and the gate its held children
/// wait for.
struct Parent {
    root: Branch,
    delegate: branchyard::Delegate,
    options: TaskOptions,
    go: PathBuf,
}

fn parent(f: &Fixture, options: TaskOptions) -> Parent {
    let root = f
        .yard
        .task("say hi")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    let delegate = root.delegate(options.clone()).unwrap();
    Parent {
        root,
        delegate,
        options,
        go: f.dir.join("go"),
    }
}

impl Parent {
    /// A turn of the parent that ends while its children run: it parks.
    fn end_turn(&self, prompt: &str) {
        let after = self.root.send(prompt, self.options.clone()).unwrap();
        assert_eq!(after.info().status, BranchStatus::WaitingOnChildren);
    }

    fn release(&self) {
        fs::write(&self.go, "").unwrap();
    }
}

fn status(f: &Fixture, name: &str) -> BranchStatus {
    f.yard.branch(name).unwrap().info().status.clone()
}

fn settled(f: &Fixture, name: &str) -> BranchStatus {
    wait::until(&format!("{name} to settle"), || {
        let status = status(f, name);
        (!matches!(
            status,
            BranchStatus::Running | BranchStatus::Waiting | BranchStatus::WaitingOnChildren
        ))
        .then_some(status)
    })
}

/// Its log's landing records, as `(branch, outcome)`.
fn landings(f: &Fixture, name: &str) -> Vec<(String, String)> {
    f.yard
        .branch(name)
        .unwrap()
        .events()
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.activity {
            Activity::Delegation {
                tool,
                branch,
                outcome,
                ..
            } if tool == "land" => Some((branch, outcome)),
            _ => None,
        })
        .collect()
}

/// The prompts of its turns, oldest first.
fn prompts(f: &Fixture, name: &str) -> Vec<String> {
    f.yard
        .branch(name)
        .unwrap()
        .events()
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.activity {
            Activity::Prompt(text) => Some(text),
            _ => None,
        })
        .collect()
}

fn merged_into_root(status: &BranchStatus) -> bool {
    matches!(status, BranchStatus::Merged { target, .. } if target == "by/root")
}

#[test]
fn a_ready_child_lands_while_its_parent_waits_and_its_wake_says_so() {
    let f = Fixture::new();
    let p = parent(&f, delegating(&f, None));
    let spawned = p
        .delegate
        .spawn(landing(held(&p.go, "echo k > kid.txt"), "kid"))
        .unwrap();
    assert!(spawned.land);
    assert!(p.delegate.inspect("kid").unwrap().land);
    p.end_turn("WRITE root.txt=r");
    p.release();

    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    assert!(
        merged_into_root(&status(&f, "kid")),
        "{:?}",
        status(&f, "kid")
    );
    // Its work and the parent's own are on the parent's branch, and in the
    // candidate its wake ended with.
    assert_eq!(f.git(&["show", "by/root:kid.txt"]), "k\n");
    assert_eq!(f.git(&["show", "by/root:root.txt"]), "r\n");
    let head = f.git(&["rev-parse", "by/root"]);
    let root = f.yard.branch("root").unwrap().info().clone();
    assert_eq!(root.candidate.unwrap().commit, head.trim());
    assert_eq!(root.turns, 3, "its own two, and the wake");

    let landed = landings(&f, "root");
    assert_eq!(landed.len(), 1, "{landed:?}");
    assert_eq!(landed[0].0, "kid");
    assert!(
        landed[0].1.starts_with("landed in by/root at "),
        "{landed:?}"
    );
    let wake = prompts(&f, "root").pop().unwrap();
    assert!(wake.contains("<branchyard-wake>"), "{wake}");
    assert!(
        wake.contains("Landed for you, so they are in your branch and its candidate now: kid."),
        "{wake}"
    );
    let inspected = p.delegate.inspect("kid").unwrap();
    let note = inspected.landing.unwrap();
    assert_eq!(note.fixes, 0);
    assert!(!note.left);
    assert!(note.note.unwrap().starts_with("landed in by/root"));
}

/// What a limit cut off is half of the work: it does not land as if it were
/// done. The parent hears why, and where to find it.
#[test]
fn a_child_stopped_at_a_limit_does_not_land_and_its_parent_hears_what_it_left() {
    let f = Fixture::new();
    let p = parent(&f, delegating(&f, None));
    let prompt = format!("LIMIT\n{}", held(&p.go, "echo half > kid.txt"));
    p.delegate.spawn(landing(prompt, "kid")).unwrap();
    p.end_turn("WRITE root.txt=r");
    p.release();

    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    let kid = status(&f, "kid");
    assert!(
        matches!(kid, BranchStatus::BudgetExceeded { .. }),
        "{kid:?}"
    );
    assert_eq!(landings(&f, "root"), []);
    let wake = prompts(&f, "root").pop().unwrap();
    assert!(
        wake.contains(
            "what it had written is on by/kid: integrate it, or send it a turn to finish)"
        ),
        "{wake}"
    );
}

/// A child spawned during its parent's turn and ready before that turn
/// ends lands before the parent is woken: the parent waits on it, though
/// its turn began before the child existed.
#[test]
fn a_child_ready_before_its_parents_turn_ends_lands_before_it_is_woken() {
    let f = Fixture::new();
    let p = parent(&f, delegating(&f, None));
    let gate = f.dir.join("gate");
    let turn = held(&gate, "true");
    std::thread::scope(|s| {
        let running = s.spawn(|| p.root.send(&turn, p.options.clone()).unwrap());
        wait::until("root's turn to run", || {
            status(&f, "root") == BranchStatus::Running
        });
        p.delegate
            .spawn(landing("WRITE kid.txt=k".into(), "kid"))
            .unwrap();
        wait::until("kid to be ready", || {
            status(&f, "kid") == BranchStatus::Ready
        });
        assert!(landings(&f, "root").is_empty(), "not while its parent runs");
        fs::write(&gate, "").unwrap();
        let after = running.join().unwrap();
        assert_eq!(after.info().status, BranchStatus::WaitingOnChildren);
    });
    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    assert!(
        merged_into_root(&status(&f, "kid")),
        "{:?}",
        status(&f, "kid")
    );
    let root = f.yard.branch("root").unwrap().info().clone();
    assert_eq!(root.turns, 3, "its own two, and the wake");
    let wake = prompts(&f, "root").pop().unwrap();
    assert!(wake.contains("Landed for you"), "{wake}");
}

/// Delegated from outside a harness, its parent idle: the child lands as it
/// ends, and its parent, which had nothing, has its work without a turn.
#[test]
fn a_child_of_an_idle_parent_lands_without_waking_it() {
    let f = Fixture::new();
    let p = parent(&f, delegating(&f, None));
    assert_eq!(status(&f, "root"), BranchStatus::NoChanges);
    p.delegate
        .spawn(landing("WRITE kid.txt=k".into(), "kid"))
        .unwrap();
    p.root.wait_subtree().unwrap();

    assert!(
        merged_into_root(&status(&f, "kid")),
        "{:?}",
        status(&f, "kid")
    );
    assert_eq!(f.git(&["show", "by/root:kid.txt"]), "k\n");
    let root = f.yard.branch("root").unwrap().info().clone();
    assert_eq!(root.status, BranchStatus::Ready, "it has work now");
    assert_eq!(root.turns, 1, "not woken");
    let head = f.git(&["rev-parse", "by/root"]);
    assert_eq!(root.candidate.unwrap().commit, head.trim());
    let log = f.yard.branch("root").unwrap().events().unwrap();
    assert!(log
        .iter()
        .any(|e| e.activity == Activity::Status(BranchStatus::Ready)));
    assert_eq!(landings(&f, "root").len(), 1);
}

#[test]
fn a_child_whose_check_fails_on_the_merge_is_sent_a_turn_to_fix_it_then_lands() {
    let f = Fixture::new();
    let script = f.dir.join("land.txt");
    fs::write(&script, "SH echo fixed > kid.txt\n").unwrap();
    let p = parent(&f, delegating(&f, Some(&script)));
    p.delegate
        .spawn(Spawn {
            check: Some(vec![
                "sh".into(),
                "-c".into(),
                "grep -q fixed kid.txt".into(),
            ]),
            ..landing(held(&p.go, "echo broken > kid.txt"), "kid")
        })
        .unwrap();
    p.end_turn("say hi again");
    p.release();

    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    assert!(
        merged_into_root(&status(&f, "kid")),
        "{:?}",
        status(&f, "kid")
    );
    assert_eq!(f.git(&["show", "by/root:kid.txt"]), "fixed\n");
    // The child was told what failed and how to make it land.
    let fix = prompts(&f, "kid").pop().unwrap();
    assert!(fix.contains("<branchyard-land>"), "{fix}");
    assert!(
        fix.contains("your check failed on its work merged into by/root"),
        "{fix}"
    );
    assert!(fix.contains("turn 1 of at most 2"), "{fix}");
    let outcomes: Vec<String> = landings(&f, "root").into_iter().map(|l| l.1).collect();
    assert_eq!(outcomes.len(), 2, "{outcomes:?}");
    assert!(
        outcomes[0].contains("its check failed")
            && outcomes[0].ends_with("sent it a turn to fix that (1 of 2)"),
        "{outcomes:?}"
    );
    assert!(outcomes[1].starts_with("landed in by/root"), "{outcomes:?}");
    assert_eq!(p.delegate.inspect("kid").unwrap().landing.unwrap().fixes, 1);
    // The parent is woken once, after its child landed.
    let root = f.yard.branch("root").unwrap().info().clone();
    assert_eq!(root.turns, 3);
}

#[test]
fn a_child_that_cannot_land_after_its_fixes_is_left_for_its_parent() {
    let f = Fixture::new();
    let script = f.dir.join("land.txt");
    fs::write(&script, "SH echo still broken > kid.txt\n").unwrap();
    let p = parent(&f, delegating(&f, Some(&script)));
    p.delegate
        .spawn(Spawn {
            check: Some(vec!["sh".into(), "-c".into(), "exit 1".into()]),
            ..landing(held(&p.go, "echo broken > kid.txt"), "kid")
        })
        .unwrap();
    p.end_turn("say hi again");
    p.release();

    assert_eq!(settled(&f, "root"), BranchStatus::NoChanges);
    assert_eq!(status(&f, "kid"), BranchStatus::Ready, "not merged");
    assert!(f
        .git(&["ls-tree", "--name-only", "by/root"])
        .lines()
        .all(|file| file != "kid.txt"));
    let note = p.delegate.inspect("kid").unwrap().landing.unwrap();
    assert_eq!(note.fixes, branchyard::LAND_FIXES);
    assert!(note.left);
    let why = note.note.unwrap();
    assert!(
        why.contains("its check failed")
            && why.ends_with("after 2 turns the engine sent it to fix that"),
        "{why}"
    );
    let fixes = prompts(&f, "kid")
        .iter()
        .filter(|p| p.contains("<branchyard-land>"))
        .count();
    assert_eq!(fixes, 2);
    let wake = prompts(&f, "root").pop().unwrap();
    assert!(
        wake.contains("Left for you, not landed: kid (its check failed"),
        "{wake}"
    );
}

#[test]
fn a_child_that_strays_outside_its_scope_undoes_it_and_lands() {
    let f = Fixture::new();
    let script = f.dir.join("land.txt");
    fs::write(&script, "SH git rm -q stray.txt\n").unwrap();
    let p = parent(&f, delegating(&f, Some(&script)));
    p.delegate
        .spawn(Spawn {
            owns: vec!["src/kid".into()],
            ..landing(
                held(
                    &p.go,
                    "mkdir -p src/kid && echo k > src/kid/a.txt && echo s > stray.txt",
                ),
                "kid",
            )
        })
        .unwrap();
    p.end_turn("say hi again");
    p.release();

    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    assert!(
        merged_into_root(&status(&f, "kid")),
        "{:?}",
        status(&f, "kid")
    );
    let files = f.git(&["ls-tree", "-r", "--name-only", "by/root"]);
    assert!(files.lines().any(|file| file == "src/kid/a.txt"), "{files}");
    assert!(!files.lines().any(|file| file == "stray.txt"), "{files}");
    let fix = prompts(&f, "kid").pop().unwrap();
    assert!(
        fix.contains("you changed stray.txt outside the paths you own (src/kid)"),
        "{fix}"
    );
}

#[test]
fn a_child_that_conflicts_merges_its_parents_branch_and_lands() {
    let f = Fixture::new();
    let script = f.dir.join("land.txt");
    fs::write(
        &script,
        "SH git merge -q by/root >/dev/null 2>&1; printf 'root\\nkid\\n' > shared.txt; \
         git add shared.txt; git commit -q -m 'merge by/root'\n",
    )
    .unwrap();
    let p = parent(&f, delegating(&f, Some(&script)));
    p.delegate
        .spawn(landing(held(&p.go, "echo kid > shared.txt"), "kid"))
        .unwrap();
    // The parent changes the same file meanwhile.
    p.end_turn("WRITE shared.txt=root");
    p.release();

    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    assert!(
        merged_into_root(&status(&f, "kid")),
        "{:?}",
        status(&f, "kid")
    );
    assert_eq!(f.git(&["show", "by/root:shared.txt"]), "root\nkid\n");
    let fix = prompts(&f, "kid").pop().unwrap();
    assert!(
        fix.contains("your work conflicts with your parent's branch by/root in shared.txt"),
        "{fix}"
    );
    assert!(fix.contains("`git merge by/root`"), "{fix}");
}

#[test]
fn siblings_sharing_their_parents_check_land_together_once_both_are_ready() {
    let f = Fixture::new();
    let options = TaskOptions {
        check: Some(vec![
            "sh".into(),
            "-c".into(),
            "test -f a.out && test -f b.out".into(),
        ]),
        ..delegating(&f, None)
    };
    let p = parent(&f, options);
    let go_b = f.dir.join("go-b");
    p.delegate
        .spawn(landing(held(&p.go, "echo a > a.out"), "a"))
        .unwrap();
    p.delegate
        .spawn(landing(held(&go_b, "echo b > b.out"), "b"))
        .unwrap();
    assert!(p.delegate.inspect("a").unwrap().check_inherited);
    p.end_turn("say hi again");

    // Alone, a would fail the check it shares: it waits for b.
    p.release();
    assert_eq!(settled(&f, "a"), BranchStatus::Ready);
    assert_eq!(status(&f, "root"), BranchStatus::WaitingOnChildren);
    assert!(landings(&f, "root").is_empty());
    fs::write(&go_b, "").unwrap();

    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    assert!(merged_into_root(&status(&f, "a")), "{:?}", status(&f, "a"));
    assert!(merged_into_root(&status(&f, "b")), "{:?}", status(&f, "b"));
    let landed: Vec<String> = landings(&f, "root").into_iter().map(|l| l.0).collect();
    assert_eq!(landed, ["a", "b"]);
}

/// A reviewer on the parent's own harness, answering from `rubric`: the
/// fake agent replies with the canned verdicts it names.
fn reviewed(prompt: String, name: &str, rubric: String) -> Spawn {
    Spawn {
        review: Some(ReviewSpec {
            harness: "gemini-cli".into(),
            rubric: Some(rubric),
            ..ReviewSpec::default()
        }),
        ..landing(prompt, name)
    }
}

/// Canned verdicts, answered in order.
fn verdicts(f: &Fixture, answers: &[&str]) -> PathBuf {
    let dir = f.dir.join("verdicts");
    fs::create_dir_all(&dir).unwrap();
    for (i, answer) in answers.iter().enumerate() {
        fs::write(dir.join(format!("{i}.json")), answer).unwrap();
    }
    dir
}

/// The reviewers spawned for `child`, as children of root.
fn reviewers(f: &Fixture, child: &str) -> Vec<String> {
    f.yard
        .branch("root")
        .unwrap()
        .info()
        .children
        .iter()
        .filter(|c| c.starts_with(&format!("review-{child}")))
        .cloned()
        .collect()
}

#[test]
fn a_reviewer_asks_for_changes_the_child_makes_them_and_it_lands() {
    let f = Fixture::new();
    let script = f.dir.join("land.txt");
    fs::write(&script, "SH echo hello > kid.txt\n").unwrap();
    let dir = verdicts(
        &f,
        &[
            r#"{"approve": false, "findings": ["kid.txt must say hello"]}"#,
            r#"Fixed. {"approve": true}"#,
        ],
    );
    let p = parent(&f, delegating(&f, Some(&script)));
    let spawned = p
        .delegate
        .spawn(reviewed(
            held(&p.go, "echo hi > kid.txt"),
            "kid",
            format!("REPLY_SEQUENCE {}", dir.display()),
        ))
        .unwrap();
    assert_eq!(spawned.review.unwrap().harness, "gemini-cli");
    p.end_turn("say hi again");
    p.release();

    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    assert!(
        merged_into_root(&status(&f, "kid")),
        "{:?}",
        status(&f, "kid")
    );
    assert_eq!(f.git(&["show", "by/root:kid.txt"]), "hello\n");
    // The child was sent the findings, numbered.
    let fix = prompts(&f, "kid").pop().unwrap();
    assert!(
        fix.contains(
            "your reviewer on gemini-cli asked for changes before it lands:\n\n\
             1. kid.txt must say hello"
        ),
        "{fix}"
    );
    // Two reviews, each a child of root, set aside after; the first saw the
    // task and the diff.
    let names = reviewers(&f, "kid");
    assert_eq!(names.len(), 2, "{names:?}");
    for name in &names {
        let info = f.yard.branch(name).unwrap().info().clone();
        assert!(
            matches!(info.status, BranchStatus::Discarded { .. }),
            "{name}: {:?}",
            info.status
        );
    }
    let asked = prompts(&f, &names[0]).remove(0);
    assert!(asked.contains("<branchyard-review>"), "{asked}");
    assert!(asked.contains("echo hi > kid.txt"), "the task: {asked}");
    assert!(asked.contains("+hi"), "the diff: {asked}");
    let outcomes: Vec<String> = landings(&f, "root").into_iter().map(|l| l.1).collect();
    assert!(
        outcomes[0].starts_with("its reviewer on gemini-cli asked for changes: kid.txt must"),
        "{outcomes:?}"
    );
    assert!(
        outcomes
            .iter()
            .any(|o| o.starts_with("its reviewer on gemini-cli approved it")),
        "{outcomes:?}"
    );
    assert!(outcomes.last().unwrap().starts_with("landed in by/root"));
    let landing = p.delegate.inspect("kid").unwrap().landing.unwrap();
    assert_eq!(landing.fixes, 1);
    // What was approved is the candidate that landed, not the merge.
    let kid = f.yard.branch("kid").unwrap().info().clone();
    assert_eq!(landing.reviewed, Some(kid.candidate.unwrap().commit));
}

#[test]
fn a_review_with_no_verdict_leaves_the_child_for_its_parent() {
    let f = Fixture::new();
    let answer = f.dir.join("answer.txt");
    fs::write(&answer, "It looks fine to me.").unwrap();
    let p = parent(&f, delegating(&f, None));
    p.delegate
        .spawn(reviewed(
            held(&p.go, "echo hi > kid.txt"),
            "kid",
            format!("REPLY_FILE {}", answer.display()),
        ))
        .unwrap();
    p.end_turn("say hi again");
    p.release();

    assert_eq!(settled(&f, "root"), BranchStatus::NoChanges);
    assert_eq!(status(&f, "kid"), BranchStatus::Ready, "not landed");
    let landing = p.delegate.inspect("kid").unwrap().landing.unwrap();
    assert!(landing.left);
    let why = landing.note.unwrap();
    assert!(
        why.starts_with("its review could not be done: ")
            && why.contains("gave no verdict: its answer has no JSON object"),
        "{why}"
    );
    let wake = prompts(&f, "root").pop().unwrap();
    assert!(
        wake.contains("Left for you, not landed: kid (its review could not be done"),
        "{wake}"
    );
}

#[test]
fn a_review_is_refused_without_land_or_a_harness_the_parent_may_run() {
    let f = Fixture::new();
    let p = parent(&f, delegating(&f, None));
    let review = ReviewSpec {
        harness: "gemini-cli".into(),
        ..ReviewSpec::default()
    };
    let unlanded = p.delegate.spawn(Spawn {
        prompt: "say hi".into(),
        name: Some("a".into()),
        review: Some(review.clone()),
        ..Spawn::default()
    });
    assert!(
        matches!(&unlanded, Err(branchyard::Error::Denied(why)) if why.contains("gates landing")),
        "{unlanded:?}"
    );
    let elsewhere = p.delegate.spawn(Spawn {
        review: Some(ReviewSpec {
            harness: "codex".into(),
            ..review
        }),
        ..landing("say hi".into(), "b")
    });
    assert!(
        matches!(&elsewhere, Err(branchyard::Error::Denied(why))
            if why.contains("may not delegate to") && why.contains("so it may not review with it")),
        "{elsewhere:?}"
    );
    assert!(f.yard.branch("a").is_err() && f.yard.branch("b").is_err());
}

/// Regression for Repro #1: a shared-check parent with `land: true` and an
/// `after: integrated` dependency chain lands the upstream prerequisite first
/// instead of deadlocking while waiting for its dependent to finish.
#[test]
fn shared_check_after_integrated_dag_lands_without_deadlock() {
    let f = Fixture::new();
    let options = TaskOptions {
        check: Some(vec!["sh".into(), "-c".into(), "true".into()]),
        ..delegating(&f, None)
    };
    let p = parent(&f, options);
    p.delegate
        .apply_graph(
            vec![
                GraphEdit::Spawn(SpawnSpec {
                    name: Some("a".into()),
                    prompt: held(&p.go, "echo from-a > a.txt"),
                    land: true,
                    ..SpawnSpec::default()
                }),
                GraphEdit::Spawn(SpawnSpec {
                    name: Some("b".into()),
                    prompt: "SH cat a.txt > b.txt && echo from-b >> b.txt".into(),
                    depends_on: vec!["a".into()],
                    after: After::Integrated,
                    land: true,
                    ..SpawnSpec::default()
                }),
            ],
            0,
        )
        .unwrap();
    p.end_turn("say hi again");
    p.release();

    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    assert!(merged_into_root(&status(&f, "a")), "{:?}", status(&f, "a"));
    assert!(merged_into_root(&status(&f, "b")), "{:?}", status(&f, "b"));
    assert_eq!(f.git(&["show", "by/root:a.txt"]), "from-a\n");
    assert_eq!(f.git(&["show", "by/root:b.txt"]), "from-a\nfrom-b\n");
}

/// Regression for Repro #2: when two siblings in a shared-check batch modify
/// the same file, the conflicting sibling's fix prompt names the conflicting
/// sibling branch (`by/a`) rather than falsely blaming `by/root`, and merging
/// `by/a` allows both siblings to land cleanly.
#[test]
fn multi_sibling_conflict_names_sibling_branch_and_lands_after_merge() {
    let f = Fixture::new();
    let script = f.dir.join("resolve.txt");
    fs::write(
        &script,
        "SH git merge --no-edit by/a || (printf 'from-a\\nfrom-b\\n' > shared.txt && git add shared.txt && git commit -m resolve)\n",
    )
    .unwrap();
    let options = TaskOptions {
        check: Some(vec!["sh".into(), "-c".into(), "true".into()]),
        ..delegating(&f, Some(&script))
    };
    let p = parent(&f, options);
    p.delegate
        .spawn(landing(held(&p.go, "echo from-a > shared.txt"), "a"))
        .unwrap();
    p.delegate
        .spawn(landing(held(&p.go, "echo from-b > shared.txt"), "b"))
        .unwrap();
    p.end_turn("say hi again");
    p.release();

    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    assert!(merged_into_root(&status(&f, "a")), "{:?}", status(&f, "a"));
    assert!(merged_into_root(&status(&f, "b")), "{:?}", status(&f, "b"));
    let b_prompts = prompts(&f, "b");
    let fix = b_prompts
        .iter()
        .find(|prompt| prompt.contains("<branchyard-land>"))
        .expect("b should receive a land fix prompt");
    assert!(fix.contains("sibling branch by/a"), "{fix}");
    assert!(fix.contains("git merge by/a"), "{fix}");
    assert!(!fix.contains("git merge by/root"), "{fix}");
    assert_eq!(f.git(&["show", "by/root:shared.txt"]), "from-a\nfrom-b\n");
}

/// Regression for Repro #3 + multi-hop shared brief inheritance:
/// 1. A grandchild inherits its grandparent's shared brief in oldest-first order.
/// 2. When a root parks on a grandchild (whose direct parent settled earlier),
///    the root's `<branchyard-wake>` lists the grandchild with its parent lineage.
#[test]
fn grandchild_wake_includes_lineage_and_multi_hop_brief() {
    let f = Fixture::new();
    let options = TaskOptions {
        delegation: Some(Envelope {
            max_depth: 2,
            ..Envelope::default()
        }),
        ..delegating(&f, None)
    };
    let p = parent(&f, options.clone());
    p.delegate.brief(Some("Root contract: API=v2.")).unwrap();

    p.delegate
        .spawn(Spawn {
            prompt: "say hi".into(),
            name: Some("lead".into()),
            ..Spawn::default()
        })
        .unwrap();
    wait::until("lead to finish first turn", || {
        status(&f, "lead") == BranchStatus::NoChanges
    });

    let lead = f.yard.branch("lead").unwrap();
    let lead_delegate = lead.delegate(options.clone()).unwrap();
    lead_delegate
        .brief(Some("Lead contract: keep errors typed."))
        .unwrap();

    // Verify 2-hop brief inheritance on a grandchild.
    lead_delegate
        .spawn(Spawn {
            prompt: "SHOW_INSTRUCTIONS".into(),
            name: Some("leaf-brief".into()),
            ..Spawn::default()
        })
        .unwrap();
    wait::until("leaf-brief to settle", || {
        status(&f, "leaf-brief") == BranchStatus::NoChanges
    });
    let leaf_text = common::text(&f.yard.branch("leaf-brief").unwrap().events().unwrap());
    let root_pos = leaf_text
        .find("Root contract: API=v2.")
        .expect("grandchild must inherit root brief");
    let lead_pos = leaf_text
        .find("Lead contract: keep errors typed.")
        .expect("grandchild must inherit lead brief");
    assert!(root_pos < lead_pos, "oldest ancestor first: {leaf_text}");

    // Hold another grandchild running, fail `lead`, park `root` on `leaf`,
    // then release `leaf` and verify `root`'s wake names `leaf (under lead)`.
    lead_delegate
        .spawn(Spawn {
            prompt: held(&p.go, "echo leaf-done > leaf.txt"),
            name: Some("leaf".into()),
            ..Spawn::default()
        })
        .unwrap();
    wait::until("leaf to be running", || {
        status(&f, "leaf") == BranchStatus::Running
    });
    let lead_failed = lead.send("EXIT", options).unwrap();
    assert!(
        matches!(lead_failed.info().status, BranchStatus::Failed { .. }),
        "{:?}",
        lead_failed.info().status
    );

    p.end_turn("say hi again");
    p.release();

    assert_eq!(settled(&f, "root"), BranchStatus::NoChanges);
    let wake = prompts(&f, "root").pop().unwrap();
    assert!(wake.contains("<branchyard-wake>"), "{wake}");
    assert!(
        wake.contains("- leaf (under lead): ready"),
        "expected grandchild with lineage in wake prompt:\n{wake}"
    );
}

/// Regression for Repro #7: a non-landing child (`land: false`) with a waiting
/// `after: integrated` sibling wakes the parked parent once the prerequisite is
/// ready instead of deadlocking forever in `waiting_on_children`.
#[test]
fn non_landing_after_integrated_wakes_parent_without_deadlock() {
    let f = Fixture::new();
    let p = parent(&f, delegating(&f, None));
    p.delegate
        .apply_graph(
            vec![
                GraphEdit::Spawn(SpawnSpec {
                    name: Some("a".into()),
                    prompt: held(&p.go, "echo from-a > a.txt"),
                    land: false,
                    ..SpawnSpec::default()
                }),
                GraphEdit::Spawn(SpawnSpec {
                    name: Some("b".into()),
                    prompt: "WRITE b.txt=from-b".into(),
                    depends_on: vec!["a".into()],
                    after: After::Integrated,
                    land: false,
                    ..SpawnSpec::default()
                }),
            ],
            0,
        )
        .unwrap();
    p.end_turn("say hi again");
    p.release();

    assert_eq!(settled(&f, "root"), BranchStatus::NoChanges);
    assert_eq!(status(&f, "a"), BranchStatus::Ready);
    assert_eq!(status(&f, "b"), BranchStatus::Waiting);
    let wake = prompts(&f, "root").pop().unwrap();
    assert!(wake.contains("<branchyard-wake>"), "{wake}");
    assert!(wake.contains("- a: ready"), "{wake}");
}

/// Regression for Repro #8, Bug 6C, and Bug 6D: inside a rig at `max_children`
/// capacity with a `max_usd` budget, internal pre-land reviewers bypass rig
/// seat enforcement and `max_children`, inherit parent budget, receive the
/// shared brief and child `owns` scope, and run concurrently across a batch.
#[test]
fn rig_pre_land_review_preserves_budget_bypasses_seat_and_cap_and_sees_brief_and_owns() {
    let f = Fixture::new();
    let approve = f.dir.join("approve.json");
    fs::write(&approve, r#"{"approve": true}"#).unwrap();
    let worker = Seat {
        harness: "gemini-cli".into(),
        budget: ChildBudget {
            max_usd: Some(0.5),
            ..ChildBudget::default()
        },
        check: None,
        deny: Vec::new(),
        isolated: false,
        provision: None,
        delegates_to: Vec::new(),
        escalates_to: Vec::new(),
        instances: 2,
        bindings: Vec::new(),
        owns: Vec::new(),
        result: None,
    };
    let seats = Seats {
        rig: "team".into(),
        seat: "lead".into(),
        delegates_to: vec!["worker".into()],
        escalates_to: Vec::new(),
        table: [("worker".to_owned(), worker)].into_iter().collect(),
    };
    let options = TaskOptions {
        check: Some(vec!["sh".into(), "-c".into(), "true".into()]),
        delegation: Some(Envelope {
            max_children: 2,
            ..Envelope::default()
        }),
        seats: Some(seats),
        budget: Budget {
            max_usd: Some(2.5),
            ..Budget::default()
        },
        ..delegating(&f, None)
    };
    let p = parent(&f, options);
    p.delegate.brief(Some("Shared interface=v3.")).unwrap();

    for (name, owns, file) in [("a", "a/**", "a/out.txt"), ("b", "b/**", "b/out.txt")] {
        p.delegate
            .spawn(Spawn {
                seat: Some("worker".into()),
                owns: vec![owns.into()],
                review: Some(ReviewSpec {
                    harness: "gemini-cli".into(),
                    model: None,
                    rubric: Some(format!("REPLY_FILE {}", approve.display())),
                    budget_usd: Some(0.25),
                }),
                ..landing(
                    held(&p.go, &format!("mkdir -p {name} && echo ok > {file}")),
                    name,
                )
            })
            .unwrap();
    }
    p.end_turn("say hi again");
    p.release();

    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    assert!(merged_into_root(&status(&f, "a")), "{:?}", status(&f, "a"));
    assert!(merged_into_root(&status(&f, "b")), "{:?}", status(&f, "b"));
    for (name, owns) in [("a", "a/**"), ("b", "b/**")] {
        let rev = reviewers(&f, name);
        assert_eq!(rev.len(), 1, "expected 1 reviewer for {name}: {rev:?}");
        assert_eq!(p.delegate.inspect(&rev[0]).unwrap().max_usd, Some(0.25));
        let asked = prompts(&f, &rev[0]).remove(0);
        assert!(asked.contains("Shared interface=v3."), "{asked}");
        assert!(asked.contains(owns), "{asked}");
    }
}

/// Regression for Repro #9: a `plan: true` child waiting for approval wakes its
/// parked parent despite a waiting dependent sibling, and rejecting the plan
/// with `replan: false` settles the graph so the dependent transitions to
/// `blocked`.
#[test]
fn plan_approval_wakes_parent_and_reject_blocks_dependent() {
    let f = Fixture::new();
    let p = parent(&f, delegating(&f, None));
    p.delegate
        .apply_graph(
            vec![
                GraphEdit::Spawn(SpawnSpec {
                    name: Some("p".into()),
                    prompt: held(&p.go, "echo plan ready"),
                    plan: true,
                    ..SpawnSpec::default()
                }),
                GraphEdit::Spawn(SpawnSpec {
                    name: Some("q".into()),
                    prompt: "WRITE q.txt=done".into(),
                    depends_on: vec!["p".into()],
                    after: After::Settled,
                    ..SpawnSpec::default()
                }),
            ],
            0,
        )
        .unwrap();
    p.end_turn("say hi again");
    p.release();

    assert_eq!(settled(&f, "root"), BranchStatus::NoChanges);
    assert_eq!(status(&f, "p"), BranchStatus::AwaitingPlanApproval);
    assert_eq!(status(&f, "q"), BranchStatus::Waiting);

    let rejected = f
        .yard
        .reject_plan("p", Some("not needed"), false, "root", &p.options)
        .unwrap();
    assert!(
        matches!(rejected.info().status, BranchStatus::Failed { .. }),
        "{:?}",
        rejected.info().status
    );
    wait::until("q to transition to blocked", || {
        matches!(status(&f, "q"), BranchStatus::Blocked { .. })
    });
}

/// Regression for Finding #2: when siblings `a` and `b` both edit `other.txt`
/// non-conflictingly and `c` (which does NOT own `other.txt`) resolves a
/// batch conflict by running `git merge by/a && git merge by/b`, `scope::outside`
/// compares `c` against the cumulative merged tree of `target + a + b` so `c`
/// is not falsely rejected with `Fix::Scope`.
#[test]
fn three_sibling_conflict_with_shared_other_file_lands_without_false_scope_rejection() {
    let f = Fixture::new();
    let script = f.dir.join("resolve-3.txt");
    fs::write(
        &script,
        "SH git merge --no-edit by/a || (printf 'from-a\\nfrom-c\\n' > shared.txt && git add shared.txt && git commit -m merge-a); \
         git merge --no-edit by/b || (printf 'from-a\\nfrom-b\\nfrom-c\\n' > shared.txt && git add shared.txt && git commit -m merge-b)\n",
    )
    .unwrap();
    let options = TaskOptions {
        check: Some(vec!["sh".into(), "-c".into(), "true".into()]),
        ..delegating(&f, Some(&script))
    };
    // Seed a multi-line `other.txt` and `shared.txt` on root's branch before
    // spawning `a`, `b`, and `c` so `a` and `b` can touch disjoint lines of `other.txt`.
    let root = f
        .yard
        .task(
            "SH printf 'L1\\nL2\\nL3\\nL4\\nL5\\nL6\\nL7\\nL8\\nL9\\nL10\\n' > other.txt && \
             printf 'base\\n' > shared.txt",
        )
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    let delegate = root.delegate(options.clone()).unwrap();
    let go = f.dir.join("go");

    delegate
        .spawn(Spawn {
            owns: vec!["a.txt".into(), "other.txt".into(), "shared.txt".into()],
            ..landing(
                held(
                    &go,
                    "echo a > a.txt && sed '1s/L1/A1/' other.txt > t && mv t other.txt && printf 'from-a\\n' > shared.txt",
                ),
                "a",
            )
        })
        .unwrap();
    delegate
        .spawn(Spawn {
            owns: vec!["b.txt".into(), "other.txt".into()],
            ..landing(
                held(
                    &go,
                    "echo b > b.txt && sed '10s/L10/B10/' other.txt > t && mv t other.txt",
                ),
                "b",
            )
        })
        .unwrap();
    delegate
        .spawn(Spawn {
            // `c` deliberately does NOT own `other.txt`.
            owns: vec!["c.txt".into(), "shared.txt".into()],
            ..landing(
                held(&go, "echo c > c.txt && printf 'from-c\\n' > shared.txt"),
                "c",
            )
        })
        .unwrap();

    let after = root.send("say hi again", options).unwrap();
    assert_eq!(after.info().status, BranchStatus::WaitingOnChildren);
    fs::write(&go, "").unwrap();

    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    assert!(merged_into_root(&status(&f, "a")), "{:?}", status(&f, "a"));
    assert!(merged_into_root(&status(&f, "b")), "{:?}", status(&f, "b"));
    assert!(merged_into_root(&status(&f, "c")), "{:?}", status(&f, "c"));
    let other = f.git(&["show", "by/root:other.txt"]);
    assert!(other.starts_with("A1\n"), "{other}");
    assert!(other.ends_with("B10\n"), "{other}");
    assert_eq!(f.git(&["show", "by/root:c.txt"]), "c\n");
}

/// Regression for Finding #3: after `b` merges sibling `by/a` to resolve a
/// conflict (while `a` is still `Ready` and not yet merged into `by/root`),
/// `by check` (`integrate::check_work`) passes `a` in `earlier` to
/// `scope::outside` so `a`'s files are NOT reported in `outside_scope`.
#[test]
fn by_check_after_sibling_merge_passes_with_empty_outside_scope() {
    let f = Fixture::new();
    let options = TaskOptions {
        check: Some(vec!["sh".into(), "-c".into(), "true".into()]),
        ..delegating(&f, None)
    };
    let p = parent(&f, options.clone());
    p.delegate
        .spawn(Spawn {
            name: Some("a".into()),
            prompt: "SH echo a > a.txt && printf 'from-a\\n' > shared.txt".into(),
            owns: vec!["a.txt".into(), "shared.txt".into()],
            ..Spawn::default()
        })
        .unwrap();
    p.delegate
        .spawn(Spawn {
            name: Some("b".into()),
            prompt: "SH echo b > b.txt && printf 'from-b\\n' > shared.txt".into(),
            owns: vec!["b.txt".into(), "shared.txt".into()],
            ..Spawn::default()
        })
        .unwrap();
    assert_eq!(settled(&f, "a"), BranchStatus::Ready);
    assert_eq!(settled(&f, "b"), BranchStatus::Ready);

    // `b` follows the Fix::Conflict instruction: merge `by/a`, resolve
    // `shared.txt`, commit, and run `by check`.
    let b = f.yard.branch("b").unwrap();
    b.send(
        "SH git merge --no-edit by/a || (printf 'from-a\\nfrom-b\\n' > shared.txt && git add shared.txt && git commit -m resolve)",
        options,
    )
    .unwrap();
    assert_eq!(
        status(&f, "a"),
        BranchStatus::Ready,
        "a not yet merged into root"
    );

    let report = p.delegate.check("b").unwrap();
    assert!(
        report.outside_scope.is_empty(),
        "sibling's a.txt should not be flagged outside scope: {:?}",
        report.outside_scope
    );
    assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);
    assert_eq!(report.outcome, CheckVerdict::Passed);
}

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
use common::{edit_record, fake_agent, Fixture};

/// The children that a parent here may have at once, as many as any of these
/// tests gives it: on a slow machine the first still runs when the last is
/// spawned.
const CHILDREN: usize = 8;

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
        delegation: Some(Envelope {
            max_children: CHILDREN as u32,
            ..Envelope::default()
        }),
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

/// An engine that stops after a child landed in an idle parent, before the
/// parent's record says so: recovery says it, so that merging the parent does
/// not leave out the child's work.
#[test]
fn what_landed_in_an_idle_parent_before_a_crash_goes_where_the_parent_goes() {
    let f = Fixture::new();
    let p = parent(&f, delegating(&f, None));
    let own = p
        .root
        .send("WRITE own.txt=o", delegating(&f, None))
        .unwrap();
    let before = serde_json::to_value(own.info()).unwrap();
    p.delegate
        .spawn(landing("WRITE kid.txt=k".into(), "kid"))
        .unwrap();
    p.root.wait_subtree().unwrap();
    assert!(merged_into_root(&status(&f, "kid")));
    edit_record(&f.root, "root", |record| {
        record["info"]["candidate"] = before["candidate"].clone();
    });
    let mut gone = std::process::Command::new("true").spawn().unwrap();
    let held = "UPDATE leases SET owner = 'gone', pid = ?1, expires_ms = 9999999999999 \
                WHERE branch = 'root'";
    let db = rusqlite::Connection::open(f.root.join(".branchyard/state.db")).unwrap();
    db.execute(held, [gone.id()]).unwrap();
    gone.wait().unwrap();
    drop(db);

    let yard = branchyard::Yard::open(&f.root).unwrap();
    let mut listed = yard.branches().unwrap().into_iter();
    let root = listed.find(|info| info.name == "root").unwrap();
    let head = f.git(&["rev-parse", "by/root"]);
    assert_eq!(root.candidate.unwrap().commit, head.trim());
    yard.merge("root", "main").unwrap();
    for (file, text) in [("own.txt", "o\n"), ("kid.txt", "k\n")] {
        assert_eq!(f.git(&["show", &format!("main:{file}")]), text);
    }
    common::assert_no_drift(&yard);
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

/// A check that says in the file `runs` that it ran, and then does `test`.
fn counted(runs: &Path, test: &str) -> Option<Vec<String>> {
    let script = format!("echo run >> {}; {test}", runs.display());
    Some(vec!["sh".into(), "-c".into(), script])
}

fn runs(file: &Path) -> usize {
    fs::read_to_string(file).unwrap_or_default().lines().count()
}

/// A check that creates the first file as it begins, and goes on until the
/// second exists.
fn checking(f: &Fixture, name: &str) -> (Option<Vec<String>>, PathBuf, PathBuf) {
    let file = |what: &str| f.dir.join(format!("{name}-{what}"));
    let (began, end) = (file("began"), file("end"));
    let script = format!(
        "touch {}; until [ -f {} ]; do sleep 0.05; done",
        began.display(),
        end.display()
    );
    let check = Some(vec!["sh".into(), "-c".into(), script]);
    (check, began, end)
}

/// Releases the parent when it is dropped.
struct Release<'a>(&'a Parent);

impl Drop for Release<'_> {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// Spawn `children`, all of them ready to land at once: their parent runs a
/// turn until they are.
fn all_at_once(f: &Fixture, p: &Parent, children: Vec<Spawn>) {
    assert!(children.len() <= CHILDREN, "their parent may not have all");
    let names: Vec<String> = children.iter().filter_map(|c| c.name.clone()).collect();
    let prompt = held(&p.go, "true");
    std::thread::scope(|scope| {
        let turn = scope.spawn(|| p.root.send(&prompt, p.options.clone()).unwrap());
        // Also when something fails before: the scope waits for the turn.
        let release = Release(p);
        wait::until("the parent to run", || {
            (status(f, "root") == BranchStatus::Running).then_some(())
        });
        for child in children {
            p.delegate.spawn(child).unwrap();
        }
        for name in &names {
            assert_eq!(settled(f, name), BranchStatus::Ready, "{name}");
        }
        drop(release);
        turn.join().unwrap();
    });
}

/// The names that landed in `root`, in order.
fn landed(f: &Fixture) -> Vec<String> {
    landings(f, "root")
        .into_iter()
        .filter(|(_, outcome)| outcome.starts_with("landed in by/root"))
        .map(|(name, _)| name)
        .collect()
}

/// A child that writes `text` to `NAME.txt`, which its `check` looks at.
fn writes(name: &str, text: &str, check: Option<Vec<String>>) -> Spawn {
    Spawn {
        check,
        ..landing(format!("WRITE {name}.txt={text}"), name)
    }
}

#[test]
fn children_that_are_ready_at_once_land_after_one_run_of_their_check() {
    let f = Fixture::new();
    let count = f.dir.join("runs");
    let p = parent(&f, delegating(&f, None));
    let children = ["a", "b", "c", "d"].map(|name| writes(name, "good", counted(&count, "true")));
    all_at_once(&f, &p, children.into());

    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    assert_eq!(landed(&f), ["a", "b", "c", "d"]);
    assert_eq!(runs(&count), 1);
}

/// One child of eight breaks the check they were all given. It is found from
/// the file its output names, gets a turn to fix it, and holds up no other.
#[test]
fn the_child_that_breaks_a_check_is_sent_back_and_the_others_land() {
    let f = Fixture::new();
    let script = f.dir.join("land.txt");
    fs::write(&script, "SH echo good > e.txt\n").unwrap();
    let count = f.dir.join("runs");
    let p = parent(&f, delegating(&f, Some(&script)));
    let check = counted(&count, "! grep -l bad *.txt");
    let children = ["a", "b", "c", "d", "e", "f", "g", "h"].map(|name| {
        let text = if name == "e" { "bad" } else { "good" };
        writes(name, text, check.clone())
    });
    all_at_once(&f, &p, children.into());

    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    assert_eq!(landed(&f), ["a", "b", "c", "d", "f", "g", "h", "e"]);
    // All of them, all but the one named, that one alone, and once fixed.
    assert_eq!(runs(&count), 4);
    let fix = prompts(&f, "e").pop().unwrap();
    assert!(
        fix.contains("your check failed on its work merged into by/root") && fix.contains("e.txt"),
        "{fix}"
    );
    for name in ["a", "b", "c", "d", "f", "g", "h"] {
        assert_eq!(prompts(&f, name).len(), 1, "{name} has nothing to fix");
    }
    let log = landings(&f, "root");
    assert!(
        log[0].1.contains("their check failed on a, b, c")
            && log[0].1.ends_with("together: landing fewer at a time"),
        "{log:?}"
    );
}

/// As before, under the check their parent gave them all, which passes
/// without them.
#[test]
fn one_sibling_that_breaks_the_check_they_share_does_not_hold_up_the_others() {
    let f = Fixture::new();
    let script = f.dir.join("land.txt");
    fs::write(&script, "SH echo good > c.txt\n").unwrap();
    let count = f.dir.join("runs");
    let options = TaskOptions {
        // Its output names no file.
        check: counted(&count, "! grep -q bad *.txt"),
        ..delegating(&f, Some(&script))
    };
    let p = parent(&f, options);
    let children = ["a", "b", "c", "d"].map(|name| {
        let text = if name == "c" { "bad" } else { "good" };
        writes(name, text, None)
    });
    all_at_once(&f, &p, children.into());

    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    assert_eq!(landed(&f).last().map(String::as_str), Some("c"));
    assert_eq!(landed(&f).len(), 4);
    for name in ["a", "b", "d"] {
        assert_eq!(prompts(&f, name).len(), 1, "{name} has nothing to fix");
    }
    assert!(prompts(&f, "c")[1].contains("your check failed on its work merged"));
}

/// A check that fails on the parent's branch without the children says
/// nothing of any one of them, so their parent hears what is known.
#[test]
fn a_check_that_passes_only_with_every_sibling_blames_none_of_them() {
    let f = Fixture::new();
    let options = TaskOptions {
        check: counted(
            &f.dir.join("runs"),
            "test -f one.txt && test -f two.txt && ! grep -l bad *.txt",
        ),
        ..delegating(&f, None)
    };
    let p = parent(&f, options);
    let children = vec![writes("one", "good", None), writes("two", "bad", None)];
    all_at_once(&f, &p, children);

    assert_eq!(settled(&f, "root"), BranchStatus::NoChanges);
    for name in ["one", "two"] {
        assert_eq!(
            status(&f, name),
            BranchStatus::Ready,
            "{name} is not merged"
        );
        assert_eq!(prompts(&f, name).len(), 1, "{name} is not sent back");
        let landing = p.delegate.inspect(name).unwrap().landing.unwrap();
        let why = landing.note.unwrap();
        assert!(landing.left, "{why}");
        for said in [
            "it fails without them too",
            "which of them is at fault is yours to find",
            "its output names files that two changed",
        ] {
            assert!(why.contains(said), "{said:?} is not in {why}");
        }
    }
}

/// Two that need each other, and between them one that breaks the check: none
/// passes it alone, so it cannot tell which is wrong.
#[test]
fn siblings_that_may_need_each_other_are_left_for_their_parent() {
    let f = Fixture::new();
    let options = TaskOptions {
        // Passes with neither of `left` and `right`, or with both.
        check: counted(
            &f.dir.join("runs"),
            "test $(ls | grep -c -e left -e right) != 1 && ! grep -q bad *.txt",
        ),
        ..delegating(&f, None)
    };
    let p = parent(&f, options);
    let children = vec![
        writes("left", "good", None),
        writes("wrong", "bad", None),
        writes("right", "good", None),
    ];
    all_at_once(&f, &p, children);

    assert_eq!(settled(&f, "root"), BranchStatus::NoChanges);
    for name in ["left", "right", "wrong"] {
        assert_eq!(prompts(&f, name).len(), 1, "{name} is not sent back");
        let landing = p.delegate.inspect(name).unwrap().landing.unwrap();
        let why = landing.note.unwrap();
        assert!(
            landing.left && why.contains("they may need each other"),
            "{why}"
        );
    }
}

#[test]
fn a_check_that_fails_now_and_then_sends_no_one_back_and_is_named() {
    let f = Fixture::new();
    let (count, flag) = (f.dir.join("runs"), f.dir.join("flag"));
    let once = format!("test -f {0} || {{ touch {0}; false; }}", flag.display());
    let p = parent(&f, delegating(&f, None));
    let children = ["a", "b", "c", "d"].map(|name| writes(name, "good", counted(&count, &once)));
    all_at_once(&f, &p, children.into());

    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    assert_eq!(landed(&f), ["a", "b", "c", "d"]);
    assert_eq!(runs(&count), 4, "all of them, two, one, and the last");
    let log = landings(&f, "root");
    assert!(
        log.iter()
            .any(|(_, said)| said.ends_with("it does not give the same answer each time")),
        "{log:?}"
    );
}

/// Two of three ready children clash, and one changed a file it does not
/// own: each is sent back for that, and holds up no other.
#[test]
fn children_that_cannot_merge_do_not_hold_up_the_others() {
    let f = Fixture::new();
    let script = f.dir.join("land.txt");
    fs::write(
        &script,
        "SH case $(git branch --show-current) in \
         by/b) git merge -q by/root || { echo both > shared.txt; git commit -qam merged; };; \
         by/c) git rm -qf stray.txt;; esac\n",
    )
    .unwrap();
    let p = parent(&f, delegating(&f, Some(&script)));
    let children = vec![
        landing("WRITE shared.txt=a".into(), "a"),
        landing("WRITE shared.txt=b".into(), "b"),
        Spawn {
            owns: vec!["c".into()],
            ..landing(
                "SH mkdir c && echo c > c/c.txt && echo c > stray.txt".into(),
                "c",
            )
        },
        landing("WRITE d.txt=d".into(), "d"),
    ];
    all_at_once(&f, &p, children);

    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    let landed = landed(&f);
    assert_eq!(landed[..2], ["a", "d"]);
    assert_eq!(landed.len(), 4, "{landed:?}");
    assert_eq!(f.git(&["show", "by/root:shared.txt"]), "both\n");
    assert!(prompts(&f, "b")[1].contains("conflicts with your parent's branch by/root"));
    assert!(prompts(&f, "c")[1].contains("you changed stray.txt outside the paths you own"));
}

/// Someone commits to the parent's branch while the check runs: the merge it
/// checked is not what would land, so it is made and checked again.
#[test]
fn a_branch_that_moves_under_a_check_is_tried_again() {
    moved_under_a_check(false);
}

#[test]
fn a_branch_that_moves_under_a_check_its_children_share_is_tried_again() {
    moved_under_a_check(true);
}

fn moved_under_a_check(shared: bool) {
    let f = Fixture::new();
    let (count, flag) = (f.dir.join("runs"), f.dir.join("flag"));
    let commit = format!(
        "test -f {0} || {{ touch {0}; cd {1} && git update-ref refs/heads/by/root \
         $(git -c user.name=t -c user.email=t@example.com commit-tree -p by/root -m moved \
         by/root^{{tree}}); }}",
        flag.display(),
        f.root.display()
    );
    let check = counted(&count, &commit);
    let (theirs, own) = match shared {
        true => (check, None),
        false => (None, check),
    };
    let options = TaskOptions {
        check: theirs,
        ..delegating(&f, None)
    };
    let p = parent(&f, options);
    let children = ["a", "b"].map(|name| writes(name, "good", own.clone()));
    all_at_once(&f, &p, children.into());

    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    assert_eq!(landed(&f), ["a", "b"]);
    assert_eq!(runs(&count), 2);
    let log = f.git(&["log", "--format=%s", "by/root"]);
    assert!(log.contains("moved"), "{log}");
}

/// `children` with their turns ended, one after the other, and nobody left
/// in this process who would land them.
fn finished(f: &Fixture, p: &Parent, children: Vec<Spawn>) {
    for child in children {
        let name = child.name.clone().unwrap();
        p.delegate
            .spawn(Spawn {
                land: false,
                ..child
            })
            .unwrap();
        assert_eq!(settled(f, &name), BranchStatus::Ready);
    }
    p.root.wait_subtree().unwrap();
}

/// `children`, whose turns have ended, are the engine's to land, and no
/// engine has looked at them yet.
fn left_to_land(f: &Fixture, children: &[&str]) {
    for name in children {
        edit_record(&f.root, name, |record| {
            record["grant"]["land"] = true.into();
        });
    }
}

/// `root` waits for its children, as a process that is gone left it.
fn parked(f: &Fixture) {
    edit_record(&f.root, "root", |record| {
        record["info"]["status"] = serde_json::json!({"state": "waiting_on_children"});
    });
}

/// What an engine that stopped left ready, one of them breaking the check, is
/// landed when the graph is resumed, whether their parent waits for them or
/// is idle. The process then waits for each turn that this led to: the one
/// that fixes the check, and the one its parent is woken for.
#[test]
fn what_an_engine_left_ready_lands_when_the_graph_is_resumed() {
    for waits in [true, false] {
        let f = Fixture::new();
        let script = f.dir.join("land.txt");
        fs::write(&script, "SH echo good > bad.txt\n").unwrap();
        let options = delegating(&f, Some(&script));
        let p = parent(&f, options.clone());
        let check = || Some(vec!["sh".into(), "-c".into(), "! grep -l bad *.txt".into()]);
        let children = ["bad", "good"].map(|name| writes(name, name, check()));
        finished(&f, &p, children.into());
        left_to_land(&f, &["bad", "good"]);
        if waits {
            parked(&f);
        }
        let elsewhere = branchyard::Yard::open(&f.root).unwrap();
        elsewhere.resume_graph(&options).unwrap();
        let ran = elsewhere.wait_here();

        assert_eq!(landed(&f), ["good", "bad"], "waits: {waits}");
        let turns = |name: &str| f.yard.branch(name).unwrap().info().turns;
        assert_eq!((turns("bad"), turns("good")), (2, 1));
        assert_eq!(status(&f, "root"), BranchStatus::Ready);
        match waits {
            true => assert_eq!((ran, turns("root")), (vec!["bad".into(), "root".into()], 2)),
            false => assert_eq!((ran, turns("root")), (vec!["bad".into()], 1)),
        }
        assert!(elsewhere.resume_graph(&options).unwrap().is_empty());
        assert!(elsewhere.wait_here().is_empty());
    }
}

/// Git cannot tell what the branch of one child holds. It is left for its
/// parent, and the others land, also where they share their parent's check.
#[test]
fn a_child_whose_commit_is_missing_holds_up_no_other() {
    for shared in [false, true] {
        let f = Fixture::new();
        let options = TaskOptions {
            check: shared.then(|| vec!["true".into()]),
            ..delegating(&f, None)
        };
        let p = parent(&f, options.clone());
        let names = ["a", "b", "c"];
        finished(&f, &p, names.map(|name| writes(name, "good", None)).into());
        left_to_land(&f, &names);
        parked(&f);
        f.lose("b");
        let elsewhere = branchyard::Yard::open(&f.root).unwrap();
        elsewhere.resume_graph(&options).unwrap();
        elsewhere.wait_here();

        assert_eq!(landed(&f), ["a", "c"], "shared: {shared}");
        assert_eq!(status(&f, "b"), BranchStatus::Ready);
        let landing = p.delegate.inspect("b").unwrap().landing.unwrap();
        let why = landing.note.unwrap();
        assert!(landing.left && why.contains("121212"), "{why}");
    }
}

/// So do the others when something happens to one of them while children land:
/// git loses its commit, someone moves it off the commit that it started from,
/// or removes it.
#[test]
fn a_child_that_is_lost_while_others_land_holds_up_no_other() {
    type Lose = fn(&Fixture);
    let ways: [(Option<&str>, Lose); 3] = [
        (Some("what it holds cannot be read"), |f| f.lose("b")),
        (Some("does not descend from base"), |f| {
            let off = f.git(&["commit-tree", "-m", "off", "by/b^{tree}"]);
            f.git(&["update-ref", "refs/heads/by/b", off.trim()]);
        }),
        (None, |f| f.yard.remove("b").unwrap()),
    ];
    for ((left, lose), shared) in ways.into_iter().flat_map(|way| [(way, false), (way, true)]) {
        let f = Fixture::new();
        let options = TaskOptions {
            check: shared.then(|| vec!["true".into()]),
            ..delegating(&f, None)
        };
        let p = parent(&f, options.clone());
        let (check, began, end) = checking(&f, "a");
        let children = [("a", check), ("b", None), ("c", None)];
        let children = children.map(|(name, check)| writes(name, "good", check));
        finished(&f, &p, children.into());
        left_to_land(&f, &["a", "b", "c"]);
        parked(&f);
        let elsewhere = branchyard::Yard::open(&f.root).unwrap();
        std::thread::scope(|scope| {
            let looks = scope.spawn(|| elsewhere.resume_graph(&options).unwrap());
            wait::until("the check of a", || began.exists().then_some(()));
            lose(&f);
            fs::write(&end, "").unwrap();
            looks.join().unwrap();
        });
        elsewhere.wait_here();

        assert_eq!(landed(&f), ["a", "c"], "{left:?}, shared: {shared}");
        if let Some(why) = left {
            let landing = p.delegate.inspect("b").unwrap().landing.unwrap();
            let note = landing.note.unwrap();
            assert!(landing.left && note.contains(why), "{note}");
        }
    }
}

/// A child that is ready during a look that lands nobody: its own engine found
/// their parent held and left it to that look, which looks once more.
#[test]
fn a_child_that_is_ready_while_nobody_lands_is_not_left_behind() {
    let f = Fixture::new();
    let p = parent(&f, delegating(&f, None));
    let (check, began, end) = checking(&f, "bad");
    let fails = check.map(|argv| [&argv[..2], &[format!("{}; false", argv[2])]].concat());
    let children = vec![writes("bad", "bad", fails), writes("good", "good", None)];
    finished(&f, &p, children);
    left_to_land(&f, &["bad"]);
    parked(&f);
    // It has no options, so no turn for the child whose check fails.
    let elsewhere = branchyard::Yard::open(&f.root).unwrap();
    std::thread::scope(|scope| {
        let look = scope.spawn(|| elsewhere.branch("root").unwrap().wait_subtree().unwrap());
        wait::until("the check of bad", || began.exists().then_some(()));
        left_to_land(&f, &["good"]);
        fs::write(&end, "").unwrap();
        look.join().unwrap();
    });

    assert_eq!(landed(&f), ["good"]);
    assert_eq!(status(&f, "bad"), BranchStatus::Ready);
}

/// Whoever waits for a parent looks every second whether its children can
/// land. One that can send them no turn, as in another process, runs a check
/// that failed again only once something changed.
#[test]
fn a_look_that_can_send_no_turn_does_not_repeat_a_failed_check() {
    let f = Fixture::new();
    let count = f.dir.join("runs");
    let p = parent(&f, delegating(&f, None));
    let children =
        ["bad", "good"].map(|name| writes(name, name, counted(&count, "! test -f bad.txt")));
    finished(&f, &p, children.into());
    left_to_land(&f, &["bad", "good"]);
    parked(&f);
    let elsewhere = branchyard::Yard::open(&f.root).unwrap();
    let look = || elsewhere.branch("root").unwrap().wait_subtree().unwrap();

    look();
    assert!(merged_into_root(&status(&f, "good")));
    assert_eq!(status(&f, "bad"), BranchStatus::Ready);
    assert_eq!(prompts(&f, "bad").len(), 1);
    assert_eq!(runs(&count), 4, "both, one, the other, and the first again");
    look();
    look();
    assert_eq!(runs(&count), 4, "nothing changed");
    commit_to_root(&f);
    look();
    assert_eq!(runs(&count), 5, "its parent's branch moved");
}

/// As before, where another child has merged the work that breaks the check
/// they share with their parent, before or after it had a commit of its own:
/// it waits for the one that is at fault, and causes no more runs than that
/// one does.
#[test]
fn a_look_that_can_send_no_turn_lets_a_child_wait_for_another() {
    for merge in [
        "SH git merge -q --no-edit by/bad; echo has > has.txt",
        "SH echo has > has.txt; git add has.txt; git commit -qm has; \
         git merge -q --no-edit by/bad",
    ] {
        let f = Fixture::new();
        let count = f.dir.join("runs");
        let options = TaskOptions {
            check: counted(&count, "! test -f bad.txt"),
            ..delegating(&f, None)
        };
        let p = parent(&f, options);
        let children = [("bad", "WRITE bad.txt=bad"), ("has", merge)]
            .map(|(name, prompt)| landing(prompt.into(), name));
        finished(&f, &p, children.into());
        left_to_land(&f, &["bad", "has"]);
        parked(&f);
        let elsewhere = branchyard::Yard::open(&f.root).unwrap();
        let look = || elsewhere.branch("root").unwrap().wait_subtree().unwrap();

        look();
        let note = |name| {
            let landing = p.delegate.inspect(name).unwrap().landing;
            landing.and_then(|landing| landing.note)
        };
        assert_eq!(note("bad"), None, "a turn is what it needs");
        let waits = "waits for bad, whose work it has merged";
        assert_eq!(note("has").as_deref(), Some(waits), "{merge}");
        assert_eq!(runs(&count), 4, "both, none of them, and each");
        look();
        look();
        assert_eq!(runs(&count), 4, "nothing changed");
        commit_to_root(&f);
        look();
        assert_eq!(runs(&count), 8, "their parent's branch moved");
    }
}

fn commit_to_root(f: &Fixture) {
    let worktree = f.yard.branch("root").unwrap().info().worktree.clone();
    let id = ["-c", "user.name=t", "-c", "user.email=t@localhost"];
    let commit = ["commit", "--quiet", "--allow-empty", "-m", "more"];
    common::git(&worktree, &[&id[..], &commit].concat());
}

/// `a` and `b` both change `shared.txt`, so `b` is told to merge the branch of
/// `a`, whose own file breaks the check that they share. `FIX` is what `a`
/// does about that. With `owns`, `b` may not change that file.
fn b_merges_the_broken_work_of_a(f: &Fixture, owns: bool, check: &str, fix: &str) -> Parent {
    let script = f.dir.join("land.txt");
    fs::write(
        &script,
        format!(
            "SH case $(git branch --show-current) in by/a) {fix};; \
             by/b) git merge -q --no-edit by/a || {{ echo both > shared.txt; \
             git add shared.txt; git commit -qm merged; }};; esac\n"
        ),
    )
    .unwrap();
    let options = TaskOptions {
        check: counted(&f.dir.join("runs"), check),
        ..delegating(f, Some(&script))
    };
    let p = parent(f, options);
    let children = [("a", "bad"), ("b", "good")].map(|(name, text)| Spawn {
        owns: match owns {
            true => vec![format!("{name}.txt"), "shared.txt".into()],
            false => Vec::new(),
        },
        ..landing(
            format!("WRITE {name}.txt={text}\nWRITE shared.txt={name}"),
            name,
        )
    });
    all_at_once(f, &p, children.into());
    p
}

/// Only `a` is asked to fix its work. `b` has it as it was, waits, and lands
/// with what `a` made of it, whether or not it owns the file.
#[test]
fn a_child_that_merged_a_siblings_broken_work_waits_for_the_sibling() {
    for owns in [true, false] {
        let f = Fixture::new();
        b_merges_the_broken_work_of_a(&f, owns, "! grep -l bad *.txt", "echo good > a.txt");
        assert_eq!(settled(&f, "root"), BranchStatus::Ready);
        for (file, text) in [("a", "good\n"), ("b", "good\n"), ("shared", "both\n")] {
            let landed = f.git(&["show", &format!("by/root:{file}.txt")]);
            assert_eq!(landed, text, "{file}.txt");
        }
        let (a, b) = (prompts(&f, "a"), prompts(&f, "b"));
        assert_eq!((a.len(), b.len()), (2, 2), "{a:?} {b:?}");
        assert!(a[1].contains("your check failed on its work"), "{}", a[1]);
        assert!(b[1].contains("run `git merge by/a`"), "{}", b[1]);
        let waits = (
            "b".to_owned(),
            "waits for a, whose work it has merged".to_owned(),
        );
        let log = landings(&f, "root");
        assert_eq!(log.iter().filter(|said| **said == waits).count(), 1);
    }
}

/// When `a` is left for its parent, so is `b`: it does not go in without it.
#[test]
fn a_child_is_left_with_the_sibling_whose_work_it_merged() {
    for owns in [true, false] {
        let f = Fixture::new();
        let fine = f.dir.join("fine");
        let check = format!("test -f {} || ! grep -q bad *.txt", fine.display());
        let p = b_merges_the_broken_work_of_a(&f, owns, &check, "true");
        assert_eq!(settled(&f, "root"), BranchStatus::NoChanges);
        assert_eq!(prompts(&f, "b").len(), 2);
        for (name, why) in [
            ("a", "after 2 turns the engine sent it to fix that"),
            (
                "b",
                "it has merged the work of a, which is not integrated yet: integrate them at \
                 once (`by integrate a b`)",
            ),
        ] {
            let landing = p.delegate.inspect(name).unwrap().landing.unwrap();
            let note = landing.note.unwrap();
            assert!(landing.left && note.contains(why), "{name}: {note}");
        }
        fs::write(&fine, "").unwrap();
        let merged = p.delegate.integrate_all(&["b", "a"]).unwrap();
        assert_eq!(merged.branches.len(), 2);
    }
}

/// `a` merged the work of `b`, and `b` that of `a`, so that both are at the
/// same commit: neither can land before the other.
#[test]
fn children_that_merged_each_other_are_left_for_their_parent() {
    let f = Fixture::new();
    let p = parent(&f, delegating(&f, None));
    let commit =
        |name: &str| format!("echo {name} > {name}.txt; git add {name}.txt; git commit -qm {name}");
    let until = |done: &str| format!("until {done}; do sleep 0.05; done");
    let children = [
        ("a", until("git merge -q --no-edit by/b && test -f b.txt")),
        (
            "b",
            until("git merge -q --ff-only by/a && test $(cat a.txt) = a"),
        ),
    ]
    .map(|(name, merge)| Spawn {
        owns: vec![format!("{name}.txt")],
        ..landing(format!("SH {}; {merge}", commit(name)), name)
    });
    all_at_once(&f, &p, children.into());

    assert_eq!(settled(&f, "root"), BranchStatus::NoChanges);
    let commit = |name: &str| {
        let info = f.yard.branch(name).unwrap().info().clone();
        info.candidate.unwrap().commit
    };
    assert_eq!(commit("a"), commit("b"));
    for (name, other) in [("a", "b"), ("b", "a")] {
        assert_eq!(prompts(&f, name).len(), 1, "{name} has nothing to undo");
        let landing = p.delegate.inspect(name).unwrap().landing.unwrap();
        let note = landing.note.unwrap();
        let why = format!("it has merged the work of {other}, which is not integrated yet");
        assert!(landing.left && note.starts_with(&why), "{note}");
    }
    p.delegate.integrate_all(&["a", "b"]).unwrap();
    let files = f.git(&["ls-tree", "--name-only", "by/root"]);
    assert_eq!(files, "a.txt\nb.txt\n");
}

/// `b` merges the work of `a` and takes a file of it back, one that only `a`
/// may change. The command that the engine gives it to undo that brings back
/// what `a` wrote, not what was there before `a`.
#[test]
fn undoing_a_change_to_a_siblings_work_keeps_that_work() {
    let f = Fixture::new();
    let script = f.dir.join("land.txt");
    fs::write(
        &script,
        "SH undo=$(printf %s \"$FAKE_ACP_ASKED\" | grep -o 'git checkout [0-9a-f]* -- FILE'); \
         ${undo%FILE}a.txt\n",
    )
    .unwrap();
    let p = parent(&f, delegating(&f, Some(&script)));
    let merge = "until git merge -q --no-edit by/a && grep -q mine a.txt; do sleep 0.05; done";
    let children = vec![
        Spawn {
            owns: vec!["a.txt".into()],
            ..landing("WRITE a.txt=mine".into(), "a")
        },
        Spawn {
            owns: vec!["b.txt".into()],
            ..landing(
                format!("SH {merge}; git checkout -q by/root -- a.txt; echo b > b.txt"),
                "b",
            )
        },
    ];
    all_at_once(&f, &p, children);

    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    assert_eq!(landed(&f).len(), 2);
    assert_eq!(f.git(&["show", "by/root:a.txt"]), "mine\n");
    assert_eq!(prompts(&f, "a").len(), 1);
    let fix = prompts(&f, "b").pop().unwrap();
    assert!(fix.contains("you changed a.txt outside"), "{fix}");
}

/// Six of seven break the check, too many to try each again. The last has
/// merged the work of the first and put it right, so once it landed there is
/// nothing left to fix in the first.
#[test]
fn a_fault_that_a_sibling_put_right_costs_no_turn() {
    let f = Fixture::new();
    let script = f.dir.join("land.txt");
    fs::write(
        &script,
        "SH name=$(git branch --show-current); echo good > ${name#by/}.txt\n",
    )
    .unwrap();
    let p = parent(&f, delegating(&f, Some(&script)));
    let check = counted(&f.dir.join("runs"), "! grep -q bad *.txt");
    let bad = ["first", "c", "d", "e", "f", "g"];
    let mut children: Vec<Spawn> = bad.map(|name| writes(name, "bad", check.clone())).into();
    let merge = "until git merge -q --no-edit by/first && test -f first.txt; do sleep 0.05; done";
    children.push(Spawn {
        check,
        ..landing(format!("SH {merge}; echo good > first.txt"), "last")
    });
    all_at_once(&f, &p, children);

    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    assert_eq!(f.git(&["show", "by/root:first.txt"]), "good\n");
    assert!(merged_into_root(&status(&f, "first")));
    for name in bad {
        let turns = if name == "first" { 1 } else { 2 };
        assert_eq!(prompts(&f, name).len(), turns, "{name}");
        assert!(merged_into_root(&status(&f, name)), "{name}");
    }
}

/// A check may run for minutes. Meanwhile other agents start, end their
/// turns and have their work merged.
#[test]
fn others_go_on_while_a_check_runs() {
    let f = Fixture::new();
    let p = parent(&f, delegating(&f, None));
    let (check, landing_began, land) = checking(&f, "land");
    std::thread::scope(|scope| {
        p.delegate.spawn(writes("kid", "work", check)).unwrap();
        wait::until("the check of kid", || landing_began.exists().then_some(()));
        let (check, merging_began, merge) = checking(&f, "merge");
        f.task("WRITE merged.txt=work")
            .options(TaskOptions {
                check,
                ..f.options()
            })
            .name("merged")
            .run()
            .unwrap();
        let merging = scope.spawn(|| f.yard.merge("merged", "main").unwrap());
        wait::until("the check of merged", || {
            merging_began.exists().then_some(())
        });
        // Both checks run. A whole turn of another agent, and its merge.
        let other = f.task("WRITE other.txt=work").name("other").run().unwrap();
        assert_eq!(other.info().status, BranchStatus::Ready);
        f.git(&["branch", "elsewhere"]);
        f.yard.merge("other", "elsewhere").unwrap();
        assert!(!merging.is_finished());
        assert_eq!(status(&f, "kid"), BranchStatus::Ready, "not merged yet");
        fs::write(&merge, "").unwrap();
        merging.join().unwrap();
        fs::write(&land, "").unwrap();
    });
    wait::until("kid to land", || {
        merged_into_root(&status(&f, "kid")).then_some(())
    });
}

/// Two merges into one branch at once: the second starts from what the first
/// leaves. Otherwise both checks would run on the branch as it was, and the
/// later to end would find that it had moved.
#[test]
fn two_merges_into_one_branch_take_turns() {
    let f = Fixture::new();
    let (held, began, end) = checking(&f, "first");
    let after = Some(vec!["test".into(), "-f".into(), "first.txt".into()]);
    for (name, check) in [("first", held), ("second", after)] {
        f.task(&format!("WRITE {name}.txt=work"))
            .options(TaskOptions {
                check,
                ..f.options()
            })
            .name(name)
            .run()
            .unwrap();
    }
    let db = rusqlite::Connection::open(f.root.join(".branchyard/state.db")).unwrap();
    std::thread::scope(|scope| {
        let first = scope.spawn(|| f.yard.merge("first", "main").unwrap());
        wait::until("the check of first", || began.exists().then_some(()));
        let second = scope.spawn(|| f.yard.merge("second", "main").unwrap());
        wait::until("the merge of second to begin", || {
            let held = "SELECT owner IS NOT NULL FROM leases WHERE branch = 'second'";
            let held: bool = db.query_row(held, [], |row| row.get(0)).unwrap();
            held.then_some(())
        });
        fs::write(&end, "").unwrap();
        first.join().unwrap();
        second.join().unwrap();
    });
}

/// Its parent integrates `kid`, whose check runs until `meanwhile` returns.
fn during_an_integration(f: &Fixture, p: &Parent, meanwhile: impl FnOnce()) {
    let (check, began, end) = checking(f, "kid");
    let kid = writes("kid", "work", check);
    p.delegate.spawn(Spawn { land: false, ..kid }).unwrap();
    assert_eq!(settled(f, "kid"), BranchStatus::Ready);
    std::thread::scope(|scope| {
        let integration = scope.spawn(|| p.delegate.integrate("kid").unwrap());
        wait::until("the check of kid", || began.exists().then_some(()));
        meanwhile();
        fs::write(&end, "").unwrap();
        integration.join().unwrap();
    });
}

/// Whether a commit to its branch waits for an integration into it.
fn waits(f: &Fixture, name: &str) -> bool {
    let events = f.yard.branch(name).unwrap().events().unwrap();
    events.into_iter().any(|event| {
        matches!(event.activity, Activity::Warning(said)
            if said.contains("other work is being integrated into"))
    })
}

/// A parent's agent may stop waiting for an integration whose check runs for
/// minutes, and end its turn: what the turn leaves has the work that was
/// integrated, and what it wrote is committed after that.
#[test]
fn a_turn_that_ends_during_an_integration_waits_for_it() {
    for then in ["true", "echo mine > mine.txt"] {
        let f = Fixture::new();
        let p = parent(&f, delegating(&f, None));
        let prompt = held(&p.go, then);
        std::thread::scope(|scope| {
            let turn = scope.spawn(|| p.root.send(&prompt, p.options.clone()).unwrap());
            wait::until("the parent to run", || {
                (status(&f, "root") == BranchStatus::Running).then_some(())
            });
            during_an_integration(&f, &p, || {
                p.release();
                wait::until("the turn to wait, or to end", || {
                    (waits(&f, "root") || turn.is_finished()).then_some(())
                });
            });
            turn.join().unwrap();
        });
        assert_eq!(status(&f, "root"), BranchStatus::Ready);
        f.yard.merge("root", "main").unwrap();
        assert_eq!(f.git(&["show", "main:kid.txt"]), "work\n");
        let wrote = f.git(&["ls-tree", "--name-only", "main", "mine.txt"]);
        assert_eq!(wrote.is_empty(), then == "true");
    }
}

/// Children start while the work of others is checked. What their parent has
/// not committed goes with one that starts then, once the check has ended.
#[test]
fn a_child_started_during_an_integration_waits_only_for_a_commit() {
    let f = Fixture::new();
    let p = parent(&f, delegating(&f, None));
    let folder = f.yard.branch("root").unwrap().info().worktree.clone();
    let start = |name: &str| {
        let child = writes(name, "work", None);
        p.delegate
            .spawn(Spawn {
                land: false,
                ..child
            })
            .unwrap();
    };
    std::thread::scope(|scope| {
        during_an_integration(&f, &p, || {
            start("early");
            assert!(!waits(&f, "root"));
            fs::write(folder.join("mine.txt"), "mine").unwrap();
            scope.spawn(|| start("late"));
            wait::until("the parent to wait, or late to start", || {
                (waits(&f, "root") || f.yard.branch("late").is_ok()).then_some(())
            });
        });
    });
    for (name, files) in [
        ("early", "a.txt early.txt"),
        ("late", "a.txt kid.txt late.txt mine.txt"),
    ] {
        assert_eq!(settled(&f, name), BranchStatus::Ready);
        let tree = f.git(&["ls-tree", "--name-only", &format!("by/{name}")]);
        let tree: Vec<&str> = tree.lines().collect();
        assert_eq!(tree.join(" "), files, "{name}");
    }
}

/// While one child's check runs, the turns of others end, and what they made
/// ready lands after it: each of these is ready only once the check of the
/// one before it runs, when their parent is held.
#[test]
fn children_that_are_ready_while_others_land_are_not_left_behind() {
    let f = Fixture::new();
    let count = 7;
    let p = parent(&f, delegating(&f, None));
    let name = |i: usize| format!("kid{i}");
    let go = |i: usize| f.dir.join(format!("go-{i}"));
    let mut checks = Vec::new();
    for i in 0..count {
        let (check, began, end) = checking(&f, &name(i));
        p.delegate
            .spawn(Spawn {
                check,
                ..landing(held(&go(i), &format!("echo {i} > {i}.txt")), &name(i))
            })
            .unwrap();
        checks.push((began, end));
    }
    p.end_turn("say hi again");
    fs::write(go(0), "").unwrap();
    for (i, (began, end)) in checks.iter().enumerate() {
        wait::until(&format!("the check of kid{i}"), || {
            began.exists().then_some(())
        });
        if i + 1 < count {
            fs::write(go(i + 1), "").unwrap();
            assert_eq!(settled(&f, &name(i + 1)), BranchStatus::Ready);
        }
        fs::write(end, "").unwrap();
    }
    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    assert_eq!(landed(&f).len(), count);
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

/// A commit that reaches a child while the check it shares runs has no
/// approval, and lands once its reviewer has seen it. The parent's branch
/// moves under the same check, so that the merge is made again: for the work
/// that was approved.
#[test]
fn a_commit_made_while_children_land_is_reviewed_before_it_lands() {
    let f = Fixture::new();
    let (count, once) = (f.dir.join("runs"), f.dir.join("once"));
    let (a, root) = (f.root.join(".branchyard/worktrees/a"), &f.root);
    let commit = format!(
        "test -f {once} || {{ touch {once}; \
         cd {a} && echo late > late.txt && git add late.txt && git commit -q -m late && \
         cd {root} && git update-ref refs/heads/by/root \
         $(git commit-tree -p by/root -m moved by/root^{{tree}}); }}",
        once = once.display(),
        a = a.display(),
        root = root.display()
    );
    let options = TaskOptions {
        check: counted(&count, &commit),
        ..delegating(&f, None)
    };
    let p = parent(&f, options);
    let children = ["a", "b"].map(|name| {
        let dir = f.dir.join(format!("verdicts-{name}"));
        fs::create_dir_all(&dir).unwrap();
        for i in 0..2 {
            fs::write(dir.join(format!("{i}.json")), r#"{"approve": true}"#).unwrap();
        }
        let rubric = format!("REPLY_SEQUENCE {}", dir.display());
        reviewed(format!("WRITE {name}.txt=good"), name, rubric)
    });
    all_at_once(&f, &p, children.into());

    assert_eq!(settled(&f, "root"), BranchStatus::Ready);
    let log = f.git(&["log", "--format=%s", "by/root"]);
    assert!(log.contains("moved"), "{log}");
    assert_eq!(f.git(&["show", "by/root:late.txt"]), "late\n");
    assert_eq!(reviewers(&f, "a").len(), 2);
    assert_eq!(reviewers(&f, "b").len(), 1);
    let landings = landings(&f, "root");
    let approved = |said: &str| said.contains("approved it");
    let of_a = landings.iter().filter(|(name, _)| name == "a");
    let of_a: Vec<bool> = of_a.map(|(_, said)| approved(said)).collect();
    assert_eq!(of_a, [true, false, true, false], "{landings:?}");
}

/// Something else merges a ready child into another branch, and holds it while
/// the check runs. It is not reviewed meanwhile, since what its reviewer says
/// could not be put on its record, and would be asked for again and again.
#[test]
fn a_child_that_something_else_holds_is_not_reviewed() {
    let f = Fixture::new();
    let dir = verdicts(&f, &[r#"{"approve": true}"#]);
    let p = parent(&f, delegating(&f, None));
    let (check, began, end) = checking(&f, "kid");
    let prompt = held(&p.go, "true");
    let reviewed = std::thread::scope(|scope| {
        let turn = scope.spawn(|| p.root.send(&prompt, p.options.clone()).unwrap());
        wait::until("the parent to run", || {
            (status(&f, "root") == BranchStatus::Running).then_some(())
        });
        let kid = reviewed(
            "WRITE kid.txt=work".into(),
            "kid",
            format!("REPLY_SEQUENCE {}", dir.display()),
        );
        p.delegate.spawn(Spawn { check, ..kid }).unwrap();
        assert_eq!(settled(&f, "kid"), BranchStatus::Ready);
        let merging = scope.spawn(|| f.yard.merge("kid", "main").unwrap());
        wait::until("the check of kid", || began.exists().then_some(()));
        p.release();
        wait::until("the parent to look, or a review", || {
            (turn.is_finished() || !reviewers(&f, "kid").is_empty()).then_some(())
        });
        let reviewed = reviewers(&f, "kid");
        fs::write(&end, "").unwrap();
        merging.join().unwrap();
        turn.join().unwrap();
        reviewed
    });
    assert!(reviewed.is_empty(), "{reviewed:?}");
    p.root.wait_subtree().unwrap();
    assert_eq!(status(&f, "root"), BranchStatus::NoChanges);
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

/// Siblings `a` and `b` both edit `other.txt`, without a conflict. When `c`,
/// which does not own that file, resolves a conflict by merging both of their
/// branches, what git made of the two is not `c`'s change.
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

/// After `b` merges its sibling `a` to resolve a conflict, while `a` is not in
/// their parent's branch yet, `by check` does not take `a`'s files for `b`'s
/// changes outside the paths it owns.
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

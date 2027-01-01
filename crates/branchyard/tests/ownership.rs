//! Ownership scopes through the SDK against the fake ACP agent: a child is
//! given the paths it owns, told them, and refused at integration for
//! changes anywhere else, with its scope bounded by every ancestor's.

#![allow(clippy::panic, clippy::unwrap_used)] // tests: a panic is the failure report
use crate::common;

use branchyard::{Branch, BranchStatus, Delegate, Envelope, Error, Policy, Spawn, TaskOptions};
use common::{fake_agent, Fixture};

fn delegating(f: &Fixture, envelope: Envelope) -> TaskOptions {
    TaskOptions {
        delegation: Some(envelope),
        delegation_server: Some(vec![fake_agent().display().to_string()]),
        policy: Policy::allow_all(),
        ..f.options()
    }
}

fn owning(prompt: &str, name: &str, owns: &[&str]) -> Spawn {
    Spawn {
        prompt: prompt.into(),
        name: Some(name.into()),
        owns: owns.iter().map(|o| (*o).to_owned()).collect(),
        ..Spawn::default()
    }
}

fn denied<T: std::fmt::Debug>(result: Result<T, Error>, needles: &[&str]) {
    match result {
        Err(Error::Denied(why)) if needles.iter().all(|n| why.contains(n)) => {}
        other => panic!("expected a denial mentioning {needles:?}, got {other:?}"),
    }
}

#[test]
fn a_child_in_its_scope_lands_and_one_that_strays_is_refused_with_its_paths() {
    let f = Fixture::new();
    let options = delegating(&f, Envelope::default());
    let root = f
        .yard
        .task("say hi")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    let delegate = root.delegate(options).unwrap();
    let a = delegate
        .spawn(owning("WRITE src/a/x.txt=1", "a", &["./src/a/"]))
        .unwrap();
    assert_eq!(a.owns, ["src/a"], "stored normalized");
    delegate
        .spawn(owning(
            "WRITE src/b/y.txt=2\nWRITE src/a/z.txt=3",
            "b",
            &["src/b"],
        ))
        .unwrap();
    root.wait_subtree().unwrap();

    // Its check says so before anything is integrated.
    let report = delegate.check("b").unwrap();
    assert_eq!(report.outside_scope, ["src/a/z.txt"], "{report:?}");
    assert!(!report.passed());
    assert!(delegate.check("a").unwrap().passed());

    delegate.integrate("a").unwrap();
    let head = f.git(&["rev-parse", "by/root"]);
    denied(
        delegate.integrate("b"),
        &[
            "outside the paths it owns (src/b)",
            "src/a/z.txt",
            "nothing was integrated",
        ],
    );
    // All or none: a batch that names it moves nothing either.
    denied(delegate.integrate_all(&["b"]), &["src/a/z.txt"]);
    assert_eq!(
        f.git(&["rev-parse", "by/root"]),
        head,
        "the target did not move"
    );
    assert_eq!(
        f.yard.branch("b").unwrap().info().status,
        BranchStatus::Ready,
        "still a candidate, to be fixed"
    );

    // Once it undoes the stray change, it lands.
    delegate.send("b", "SH git rm -q src/a/z.txt").unwrap();
    root.wait_subtree().unwrap();
    assert!(delegate.check("b").unwrap().outside_scope.is_empty());
    delegate.integrate("b").unwrap();
    let inspected = delegate.inspect("b").unwrap();
    assert_eq!(inspected.owns, ["src/b"]);
    assert!(inspected.owns_within.is_empty());
}

/// `a` and `b`, children of a root, which own `src/a` and `src/b`, and then
/// one turn after the other, each of which says whose it is.
fn after(turns: &[(&str, &str)]) -> (Fixture, Branch, Delegate) {
    let f = Fixture::new();
    let options = delegating(&f, Envelope::default());
    let root = f
        .yard
        .task("say hi")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    let delegate = root.delegate(options).unwrap();
    for (prompt, name, owns) in [
        ("WRITE src/a/x.txt=1", "a", "src/a"),
        ("WRITE src/b/y.txt=2", "b", "src/b"),
    ] {
        delegate.spawn(owning(prompt, name, &[owns])).unwrap();
    }
    root.wait_subtree().unwrap();
    for (name, prompt) in turns {
        f.yard
            .branch(name)
            .unwrap()
            .send(prompt, delegating(&f, Envelope::default()))
            .unwrap();
    }
    root.wait_subtree().unwrap();
    (f, root, delegate)
}

/// The files that `root`'s branch has in `src`, each with its text.
fn sources(f: &Fixture) -> Vec<(String, String)> {
    let files = f.git(&["ls-tree", "-r", "--name-only", "by/root", "src"]);
    let text = |file: &str| f.git(&["show", &format!("by/root:{file}")]);
    files
        .lines()
        .map(|file| (file.to_owned(), text(file)))
        .collect()
}

const MERGE_A: &str = "SH git merge -q --no-edit by/a";

/// `b` reconciles with `a` before either is integrated. It has the work of
/// `a` as it was then, so it goes in with `a`, in either order, or after it.
#[test]
fn a_child_that_merged_a_siblings_work_goes_in_with_that_sibling() {
    for order in [["a", "b"], ["b", "a"]] {
        let (f, _root, delegate) = after(&[("b", MERGE_A), ("a", "WRITE src/a/x.txt=3")]);
        let report = delegate.check("b").unwrap();
        assert!(report.outside_scope.is_empty(), "{report:?}");
        denied(
            delegate.integrate("b"),
            &["b has merged the work of a", "`by integrate a b`"],
        );
        let merged = delegate.integrate_all(&order).unwrap();
        assert_eq!(merged.branches.len(), 2);
        let files = [("src/a/x.txt", "3\n"), ("src/b/y.txt", "2\n")]
            .map(|(file, text)| (file.to_owned(), text.to_owned()));
        assert_eq!(sources(&f), files, "{order:?}");
    }
}

/// `b` merges the branch of `a` and then takes back what `a` wrote. Integrated
/// with both, or after `a`, their parent's branch would lose it, without a
/// conflict.
#[test]
fn undoing_a_siblings_work_is_the_childs_own_change() {
    let undo = "SH git rm -q src/a/x.txt";
    let (f, root, delegate) = after(&[("b", MERGE_A), ("b", undo)]);
    let report = delegate.check("b").unwrap();
    assert_eq!(report.outside_scope, ["src/a/x.txt"], "{report:?}");
    let said = ["b changed 1 file outside", "src/a/x.txt"];
    denied(delegate.integrate_all(&["a", "b"]), &said);
    delegate.integrate("a").unwrap();
    denied(delegate.integrate("b"), &said);

    // As the engine tells a child that it lands: the file as `a` had it.
    delegate
        .send("b", "SH git checkout -q by/a -- src/a/x.txt")
        .unwrap();
    root.wait_subtree().unwrap();
    delegate.integrate("b").unwrap();
    assert_eq!(sources(&f).len(), 2);
}

/// A child that merges its parent's branch has its files as they were then.
/// They are not the child's changes once its parent has gone on.
#[test]
fn an_older_version_of_the_parents_files_is_not_the_childs_change() {
    let (f, _root, delegate) = after(&[
        ("root", "WRITE src/own.txt=old"),
        ("b", "SH git merge -q --no-edit by/root"),
        ("root", "WRITE src/own.txt=new"),
    ]);
    assert!(delegate.check("b").unwrap().outside_scope.is_empty());
    delegate.integrate("b").unwrap();
    assert_eq!(f.git(&["show", "by/root:src/own.txt"]), "new\n");
}

#[test]
fn a_grandchilds_scope_is_bounded_by_its_parents() {
    let f = Fixture::new();
    let options = delegating(&f, Envelope::depth(2));
    let root = f
        .yard
        .task("say hi")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    let delegate = root.delegate(options.clone()).unwrap();
    delegate.spawn(owning("say hi", "lead", &["src"])).unwrap();
    root.wait_subtree().unwrap();
    let lead = f
        .yard
        .branch("lead")
        .unwrap()
        .delegate(options.clone())
        .unwrap();

    // Disjoint from its parent's scope: nothing it changed could land.
    denied(
        lead.spawn(owning("say hi", "docs", &["docs"])),
        &["may not own docs", "outside lead's scope (src)"],
    );
    // Malformed entries are refused before anything is created.
    denied(
        lead.spawn(owning("say hi", "up", &["../x"])),
        &["inside the repository"],
    );

    // A child given nothing of its own is still bounded by its parent's.
    lead.spawn(owning(
        "WRITE src/ok.txt=1\nWRITE docs/no.txt=2",
        "leaf",
        &[],
    ))
    .unwrap();
    f.yard.branch("lead").unwrap().wait_subtree().unwrap();
    let inspected = lead.inspect("leaf").unwrap();
    assert!(inspected.owns.is_empty());
    assert_eq!(inspected.owns_within, [vec!["src".to_owned()]]);
    denied(
        lead.integrate("leaf"),
        &["leaf changed 1 file", "docs/no.txt"],
    );
}

#[test]
fn a_child_is_told_the_paths_it_owns_every_turn() {
    let f = Fixture::new();
    let options = delegating(&f, Envelope::default());
    let root = f
        .yard
        .task("say hi")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    let delegate = root.delegate(options).unwrap();
    delegate
        .spawn(owning("SHOW_INSTRUCTIONS", "a", &["src/a", "tests/a_*.rs"]))
        .unwrap();
    delegate
        .spawn(owning("SHOW_INSTRUCTIONS", "free", &[]))
        .unwrap();
    root.wait_subtree().unwrap();
    let said = |name: &str| common::text(&f.yard.branch(name).unwrap().events().unwrap());
    let told = said("a");
    assert!(told.contains("## The paths you own"), "{told}");
    assert!(told.contains("`src/a`, `tests/a_*.rs`"), "{told}");
    assert!(told.contains("is refused"), "{told}");
    let free = said("free");
    assert!(free.contains("instructions:"), "{free}");
    assert!(!free.contains("The paths you own"), "{free}");
}

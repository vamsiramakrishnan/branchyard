//! Delegation through the SDK against the fake ACP agent: children,
//! envelopes, budgets, authority and cancellation. The MCP server and a
//! harness calling it are tested end to end in `branchyard-mcp`.

#![allow(clippy::panic, clippy::unwrap_used)] // tests: a panic is the failure report
use crate::common;

use std::fs;
use std::time::{Duration, Instant};

use branchyard::{
    Activity, BranchStatus, Budget, CheckVerdict, ChildBudget, Delegate, Envelope, Error, Policy,
    Provisioning, Seat, Seats, SecretSource, Spawn, SteerState, TaskOptions, Yard,
};
use branchyard_testkit::wait;
use common::{edit_record, fake_agent, Fixture};

/// Root options that may delegate. The MCP server is never started here,
/// since no prompt asks the agent to, so any executable stands in for it.
fn delegating(f: &Fixture, envelope: Envelope) -> TaskOptions {
    TaskOptions {
        delegation: Some(envelope),
        delegation_server: Some(vec![fake_agent().display().to_string()]),
        policy: Policy::allow_all(),
        ..f.options()
    }
}

fn spawn(prompt: &str, name: &str) -> Spawn {
    Spawn {
        prompt: prompt.into(),
        name: Some(name.into()),
        ..Spawn::default()
    }
}

fn denied(result: Result<impl std::fmt::Debug, Error>, needle: &str) {
    match result {
        Err(Error::Denied(why)) if why.contains(needle) => {}
        other => panic!("expected a denial mentioning {needle:?}, got {other:?}"),
    }
}

#[test]
fn children_run_in_parallel_threads_from_the_parents_current_work() {
    let f = Fixture::new();
    let options = delegating(&f, Envelope::default());
    let root = f
        .yard
        .task("WRITE root.txt=r")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    // Uncommitted work in the parent's worktree is committed before the
    // child starts from it.
    fs::write(root.info().worktree.join("pending.txt"), "p\n").unwrap();
    let delegate = root.delegate(options).unwrap();
    assert_eq!(delegate.branch(), "root");
    let kid = delegate
        .spawn(spawn("HANG", "kid"))
        .expect("a child within the envelope");
    assert_eq!(kid.status, BranchStatus::Running);
    assert_eq!(kid.depth, 1);
    assert_eq!(kid.base, f.git(&["rev-parse", "by/root"]).trim());
    let kid_info = f.yard.branch("kid").unwrap().info().clone();
    assert_eq!(kid_info.parent.as_deref(), Some("root"));
    assert!(kid_info.worktree.join("pending.txt").is_file());
    assert!(kid_info.worktree.join("root.txt").is_file());
    // spawn returned while the child's turn is still going.
    let other = delegate.spawn(spawn("WRITE other.txt=o", "other")).unwrap();
    assert_eq!(other.status, BranchStatus::Running);
    let root_info = f.yard.branch("root").unwrap().info().clone();
    assert_eq!(root_info.children, ["kid", "other"]);

    assert_eq!(delegate.cancel("kid").unwrap().cancelled, ["kid"]);
    let finished = root.wait_subtree().unwrap();
    let names: Vec<&str> = finished.iter().map(|i| i.name.as_str()).collect();
    assert_eq!(names, ["kid", "other"]);
    assert_eq!(finished[0].status, BranchStatus::Interrupted);
    assert_eq!(finished[1].status, BranchStatus::Ready);
    let kid_log = f.yard.branch("kid").unwrap().events().unwrap();
    assert!(kid_log
        .iter()
        .any(|e| e.activity == Activity::Warning("cancelled by root".into())));
    // Nothing is left to cancel.
    assert!(delegate.cancel("kid").unwrap().cancelled.is_empty());
}

#[test]
fn a_parent_integrates_a_child_into_its_own_branch_only() {
    let f = Fixture::new();
    let options = TaskOptions {
        check: Some(vec!["test".into(), "-f".into(), "child.txt".into()]),
        ..delegating(&f, Envelope::default())
    };
    let root = f
        .yard
        .task("say hi")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    let main_before = f.git(&["rev-parse", "main"]);
    let delegate = root.delegate(options).unwrap();
    delegate
        .spawn(spawn("WRITE child.txt=from-kid", "kid"))
        .unwrap();
    root.wait_subtree().unwrap();
    let merged = delegate.integrate("kid").unwrap();
    assert_eq!(merged.target, "by/root");
    assert_eq!(f.git(&["rev-parse", "by/root"]).trim(), merged.commit);
    assert_eq!(
        f.git(&["rev-parse", "main"]),
        main_before,
        "main is untouched"
    );
    // The parent's worktree moved to the merge.
    let worktree = &root.info().worktree;
    assert_eq!(
        fs::read_to_string(worktree.join("child.txt")).unwrap(),
        "from-kid\n"
    );
    assert_eq!(
        f.yard.branch("kid").unwrap().info().status,
        BranchStatus::Merged {
            target: "by/root".into(),
            commit: merged.commit.clone()
        }
    );
    // The parent's next turn picks the merge up as its candidate.
    let root = root.send("say done", f.options()).unwrap();
    assert_eq!(root.info().status, BranchStatus::Ready);
    assert_eq!(
        root.info().candidate.as_ref().unwrap().commit,
        merged.commit
    );
    common::assert_no_drift(&f.yard);
}

/// A child runs the check it inherited on its work as it is, merged into
/// its parent's branch as integrating it would, and nothing is committed,
/// moved or integrated.
#[test]
fn a_child_checks_its_current_work_before_it_finishes() {
    let f = Fixture::new();
    let options = TaskOptions {
        check: Some(vec![
            "sh".into(),
            "-c".into(),
            "test -f child.txt && test -f extra.txt && test -f root.txt && echo all-there".into(),
        ]),
        ..delegating(&f, Envelope::default())
    };
    let root = f
        .yard
        .task("WRITE root.txt=r")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    let delegate = root.delegate(options.clone()).unwrap();
    delegate
        .spawn(spawn("WRITE child.txt=from-kid", "kid"))
        .unwrap();
    root.wait_subtree().unwrap();
    let kid = f
        .yard
        .branch("kid")
        .unwrap()
        .delegate(options.clone())
        .unwrap();

    // Its work lacks extra.txt: the inherited check fails, and says why.
    let failed = kid.check("kid").unwrap();
    assert_eq!(failed.outcome, CheckVerdict::Failed, "{failed:?}");
    assert!(!failed.passed());
    assert_eq!(failed.inherited_from.as_deref(), Some("root"));
    assert_eq!(failed.target.as_deref(), Some("by/root"));
    assert!(failed.checked.is_some());

    // Uncommitted work counts, and stays uncommitted.
    let worktree = f.yard.branch("kid").unwrap().info().worktree.clone();
    let head = f.git(&["rev-parse", "by/kid"]);
    let parent_head = f.git(&["rev-parse", "by/root"]);
    fs::write(worktree.join("extra.txt"), "x\n").unwrap();
    let passed = kid.check("kid").unwrap();
    assert_eq!(passed.outcome, CheckVerdict::Passed, "{passed:?}");
    assert!(passed.passed());
    assert!(passed.output_tail.contains("all-there"));
    assert_eq!(f.git(&["rev-parse", "by/kid"]), head);
    assert_eq!(f.git(&["rev-parse", "by/root"]), parent_head);
    let status = common::git(&worktree, &["status", "--porcelain"]);
    assert!(status.contains("?? extra.txt"), "{status}");
    // The parent sees the same on its child; nothing was integrated.
    assert_eq!(delegate.check("kid").unwrap().outcome, CheckVerdict::Passed);
    assert_eq!(
        f.yard.branch("kid").unwrap().info().status,
        BranchStatus::Ready
    );
    // The same through the tool, with the branch omitted.
    let called = kid.call("check", serde_json::json!({})).unwrap();
    assert_eq!(called["outcome"], "passed");
    assert_eq!(called["branch"], "kid");

    // A branch without a parent is checked alone; a leaf checks only
    // itself.
    let alone = delegate.check("root").unwrap();
    assert_eq!(alone.target, None);
    assert_eq!(alone.outcome, CheckVerdict::Failed);
    denied(kid.check("root"), "it acts only on itself");
}

/// A branch with no check runs none, and integrating it would run none.
#[test]
fn a_branch_without_a_check_reports_that_none_ran() {
    let f = Fixture::new();
    let root = f
        .yard
        .task("WRITE root.txt=r")
        .options(f.options())
        .name("root")
        .run()
        .unwrap();
    let report = root.delegate(f.options()).unwrap().check("root").unwrap();
    assert_eq!(report.check, None);
    assert_eq!(report.outcome, CheckVerdict::NotRun);
    assert!(report.passed());
    assert!(report.conflicts.is_empty());
}

#[test]
fn the_envelope_bounds_depth_width_and_harnesses() {
    let f = Fixture::new();
    let options = delegating(
        &f,
        Envelope {
            max_depth: 2,
            max_children: 2,
            harnesses: Vec::new(),
            ..Envelope::default()
        },
    );
    let root = f
        .yard
        .task("say hi")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    let delegate = root.delegate(options.clone()).unwrap();
    // Only the parent's own profile unless the envelope lists others.
    denied(
        delegate.spawn(Spawn {
            harness: Some("qwen-code".into()),
            ..spawn("x", "q")
        }),
        "may not delegate to qwen-code (qwen-code-acp)",
    );
    // A child cannot be allowed what its parent is not.
    denied(
        delegate.spawn(Spawn {
            harnesses: Some(vec!["codex".into()]),
            ..spawn("x", "c")
        }),
        "may not be allowed codex",
    );
    // `max_children` bounds the children running at once.
    delegate.spawn(spawn("AWAIT_STEER", "a")).unwrap();
    delegate
        .spawn(Spawn {
            max_depth: Some(0),
            ..spawn("AWAIT_STEER", "b")
        })
        .unwrap();
    denied(delegate.spawn(spawn("say c", "c")), "max_children");
    for kid in ["a", "b"] {
        wait::until("the child to wait for steering", || {
            delegate
                .inspect(kid)
                .is_ok_and(|i| i.last_message.contains("waiting for steering"))
        });
        delegate.steer(kid, "that is all").unwrap();
    }
    root.wait_subtree().unwrap();

    // `a` is one level down and may create one more level; `b` gave that up.
    let a = f
        .yard
        .branch("a")
        .unwrap()
        .delegate(options.clone())
        .unwrap();
    let grandchild = a.spawn(spawn("say g", "g")).unwrap();
    assert_eq!(grandchild.depth, 2);
    root.wait_subtree().unwrap();
    let g = f
        .yard
        .branch("g")
        .unwrap()
        .delegate(options.clone())
        .unwrap();
    denied(g.spawn(spawn("say gg", "gg")), "max_depth is 0");
    let b = f
        .yard
        .branch("b")
        .unwrap()
        .delegate(options.clone())
        .unwrap();
    denied(b.spawn(spawn("say bb", "bb")), "max_depth is 0");
    // The root sees the whole tree.
    let tree: Vec<String> = root
        .descendants()
        .unwrap()
        .into_iter()
        .map(|i| i.name)
        .collect();
    assert_eq!(tree, ["a", "b", "g"]);
    // A branch that was never given delegation can look at itself but not
    // create children.
    let plain = f.task("say plain").name("plain").run().unwrap();
    let plain = plain.delegate(options).unwrap();
    assert_eq!(plain.inspect("plain").unwrap().envelope, None);
    denied(plain.spawn(spawn("say p", "p")), "not given delegation");
}

/// Every child gets the delegation tools. Antigravity's headless stream
/// takes MCP servers only in its configuration, in a home private to the
/// branch, so a child on that profile of a parent without one is refused
/// when it is spawned, naming what would give it one, rather than failing
/// its first turn; nothing is created. The harness's executable is never
/// looked for first. (Antigravity's default, `agy acp`, takes them on the
/// session, so the profile is named.)
#[test]
fn a_child_whose_harness_cannot_take_the_tools_where_it_runs_is_refused_at_spawn() {
    let f = Fixture::new();
    let envelope = Envelope {
        harnesses: vec!["antigravity-stream-json".into()],
        ..Envelope::default()
    };
    let options = TaskOptions {
        unapproved_tools: true,
        ..delegating(&f, envelope)
    };
    let root = f
        .yard
        .task("say hi")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    let delegate = root.delegate(options).unwrap();
    let refused = delegate.spawn(Spawn {
        harness: Some("antigravity-stream-json".into()),
        ..spawn("x", "agy")
    });
    match refused {
        Err(Error::Unsupported(why)) => assert!(
            why.contains("antigravity-stream-json cannot be given Branchyard's delegation tools")
                && why.contains("--isolated"),
            "{why}"
        ),
        other => panic!("expected a refusal, got {other:?}"),
    }
    assert!(f.yard.branch("agy").is_err());
}

/// A parent adds input to its running child's turn: delivered by the
/// engine running the child, recorded with the parent as its sender, and
/// the child's turn goes on to end once. Only descendants can be steered.
#[test]
fn a_parent_steers_its_running_child() {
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
    delegate.spawn(spawn("AWAIT_STEER", "kid")).unwrap();
    wait::until("the child to wait for steering", || {
        delegate
            .inspect("kid")
            .is_ok_and(|i| i.last_message.contains("waiting for steering"))
    });
    // Through the tool as every surface calls it.
    let steered = delegate
        .call(
            "steer",
            serde_json::json!({"branch": "kid", "text": "use the fast path"}),
        )
        .unwrap();
    let state: SteerState = serde_json::from_value(steered["state"].clone()).unwrap();
    assert!(
        matches!(state, SteerState::Written | SteerState::Accepted),
        "{steered}"
    );
    assert_eq!(steered["by"], "root");
    let finished = root.wait_subtree().unwrap();
    assert_eq!(finished[0].status, BranchStatus::NoChanges);
    let log = f.yard.branch("kid").unwrap().events().unwrap();
    assert!(log.iter().any(|e| matches!(&e.activity,
        Activity::Steered { by, text, .. } if by == "root" && text == "use the fast path")));
    assert!(delegate
        .inspect("kid")
        .unwrap()
        .last_message
        .contains("steered: use the fast path"));
    // Recorded on the asking branch, like every delegation operation.
    let root_log = f.yard.branch("root").unwrap().events().unwrap();
    assert!(root_log.iter().any(|e| matches!(&e.activity,
        Activity::Delegation { tool, branch, refused: false, .. } if tool == "steer" && branch == "kid")));
    // With no turn running, and outside the subtree, it is refused.
    assert!(matches!(
        delegate.steer("kid", "again"),
        Err(Error::NotRunning(name)) if name == "kid"
    ));
    denied(delegate.steer("root", "hi"), "only on its descendants");
    denied(delegate.steer("main", "hi"), "not a descendant");
}

#[test]
fn a_branch_acts_only_on_its_descendants() {
    let f = Fixture::new();
    let options = delegating(&f, Envelope::depth(2));
    let root = f
        .yard
        .task("say hi")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    let sibling = f
        .yard
        .task("say hi")
        .options(options.clone())
        .name("sibling")
        .run()
        .unwrap();
    let delegate = root.delegate(options.clone()).unwrap();
    delegate.spawn(spawn("say kid", "kid")).unwrap();
    sibling
        .delegate(options.clone())
        .unwrap()
        .spawn(spawn("say theirs", "theirs"))
        .unwrap();
    root.wait_subtree().unwrap();
    sibling.wait_subtree().unwrap();

    // Read-only tools accept the branch itself; nothing else outside the
    // subtree is reachable.
    assert_eq!(delegate.inspect("root").unwrap().children, ["kid"]);
    for target in ["sibling", "theirs", "main", "nope"] {
        denied(delegate.inspect(target), "not a descendant");
        denied(delegate.events(target, None, 10), "not a descendant");
        denied(delegate.send(target, "hi"), "not a descendant");
        denied(delegate.integrate(target), "not a descendant");
        denied(delegate.cancel(target), "not a descendant");
    }
    denied(delegate.cancel("root"), "only on its descendants");
    assert_eq!(
        delegate
            .children()
            .unwrap()
            .descendants
            .iter()
            .map(|i| i.name.as_str())
            .collect::<Vec<_>>(),
        ["kid"]
    );
    // A child cannot reach its parent or its sibling's subtree.
    let kid = f.yard.branch("kid").unwrap().delegate(options).unwrap();
    denied(kid.inspect("root"), "not a descendant");
    denied(kid.send("theirs", "hi"), "not a descendant");

    // Events come with a cursor.
    let page = delegate.events("kid", Some(0), 2).unwrap();
    assert_eq!((page.events.len(), page.next_cursor), (2, 2));
    let rest = delegate.events("kid", Some(page.next_cursor), 200).unwrap();
    assert_eq!(rest.next_cursor, rest.total);
    let recent = delegate.events("kid", None, 1).unwrap();
    assert_eq!(recent.next_cursor, recent.total);
    let answer = delegate.inspect("kid").unwrap().last_message;
    assert!(answer.starts_with("echo: "), "{answer}");
    assert!(common::names_its_tools(&answer), "{answer}");
    assert!(answer.ends_with("\n\nsay kid"), "{answer}");
}

#[test]
fn child_budgets_fit_in_what_the_parent_has_left() {
    let f = Fixture::new();
    let options = TaskOptions {
        budget: Budget::usd(1.0).turns(3),
        ..delegating(&f, Envelope::default())
    };
    let root = f
        .yard
        .task("say hi")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    let delegate = root.delegate(options.clone()).unwrap();
    denied(
        delegate.spawn(spawn("HANG", "a")),
        "needs one too, max_usd (--budget-usd); $1.0000 remains",
    );
    let with = |usd: f64, name: &str| Spawn {
        budget: Budget::usd(usd),
        ..spawn("HANG", name)
    };
    delegate
        .spawn(Spawn {
            budget: Budget::usd(0.6).turns(1),
            ..spawn("AWAIT_STEER", "a")
        })
        .unwrap();
    denied(
        delegate.spawn(with(0.5, "b")),
        "exceeds what root has left, $0.4000",
    );
    denied(
        delegate.spawn(Spawn {
            budget: Budget::usd(0.1).turns(4),
            ..spawn("HANG", "b")
        }),
        "max_turns (--max-turns) 4 exceeds root's 3",
    );
    let b = delegate.spawn(with(0.4, "b")).unwrap();
    assert_eq!(b.status, BranchStatus::Running);
    let me = delegate.inspect("root").unwrap();
    assert_eq!(me.max_usd, Some(1.0));
    assert!(me.remaining_usd.unwrap().abs() < 1e-9, "{me:?}");
    let a = delegate.inspect("a").unwrap();
    assert_eq!((a.max_usd, a.remaining_usd), (Some(0.6), Some(0.6)));

    // Reserving the whole budget leaves the parent no room for its own
    // turns: running children's reservations count against it.
    let exceeded = root.send("say more", options.clone()).unwrap();
    assert_eq!(
        exceeded.info().status,
        BranchStatus::BudgetExceeded {
            limit: "max_usd".into()
        }
    );
    // Consume a's first turn before cancelling it. A spawn can return
    // before the harness receives its prompt.
    wait::until("child a to acknowledge its first prompt", || {
        delegate
            .inspect("a")
            .is_ok_and(|info| info.last_message.contains("waiting for steering"))
    });
    // Cancelled, they hold only what they spent, and the parent runs.
    delegate.cancel("a").unwrap();
    delegate.cancel("b").unwrap();
    root.wait_subtree().unwrap();
    let root = root.send("say more", options).unwrap();
    assert_eq!(root.info().status, BranchStatus::NoChanges);
    // A child's limits bound its turns whoever sends them.
    let a = f.yard.branch("a").unwrap();
    assert_eq!(a.info().turns, 1);
    let a = a.send("say", f.options()).unwrap();
    assert_eq!(
        a.info().status,
        BranchStatus::BudgetExceeded {
            limit: "max_turns".into()
        }
    );
}

/// A child holds its whole limit only while it can run turns without
/// asking: settled, merged or removed, it holds what it spent, and
/// `max_children` counts only live children. Sending a settled child more
/// work holds its limit again, narrowed to what is left.
#[test]
fn settled_children_give_back_what_they_did_not_spend() {
    let f = Fixture::new();
    let options = TaskOptions {
        budget: Budget::usd(1.5),
        ..delegating(
            &f,
            Envelope {
                max_children: 2,
                ..Envelope::default()
            },
        )
    };
    let root = f
        .yard
        .task("say hi")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    let delegate = root.delegate(options.clone()).unwrap();
    let with = |usd: f64, prompt: &str, name: &str| Spawn {
        budget: Budget::usd(usd),
        ..spawn(prompt, name)
    };
    delegate.spawn(with(0.6, "WRITE a.txt=a", "a")).unwrap();
    delegate.spawn(with(0.6, "say b", "b")).unwrap();
    root.wait_subtree().unwrap();
    // The children spent $0.25 and nothing; they are settled.
    edit_record(&f.root, "a", |r| r["info"]["cost_usd"] = 0.25.into());
    let me = delegate.inspect("root").unwrap();
    assert!((me.remaining_usd.unwrap() - 1.25).abs() < 1e-9, "{me:?}");
    assert_eq!((me.reserved_usd, me.reserving_children), (0.0, 0));
    assert!((me.settled_children_usd - 0.25).abs() < 1e-9, "{me:?}");
    assert!((me.subtree_cost_usd - 0.25).abs() < 1e-9, "{me:?}");

    // Two children exist, but neither is live: there is room for two more.
    delegate.spawn(with(0.6, "AWAIT_STEER", "c")).unwrap();
    delegate.spawn(with(0.6, "HANG", "d")).unwrap();
    denied(delegate.spawn(with(0.01, "say e", "e")), "2 live children");
    let me = delegate.inspect("root").unwrap();
    assert_eq!(me.reserving_children, 2, "{me:?}");
    assert!((me.reserved_usd - 1.2).abs() < 1e-9, "{me:?}");
    wait::until("c to wait for steering", || {
        delegate
            .inspect("c")
            .is_ok_and(|i| i.last_message.contains("waiting for steering"))
    });
    delegate.steer("c", "finish").unwrap();

    // Merged, then removed, a child still counts what it spent.
    delegate.integrate("a").unwrap();
    f.yard.remove("a").unwrap();
    f.yard.remove("b").unwrap();
    let me = delegate.inspect("root").unwrap();
    assert!((me.subtree_cost_usd - 0.25).abs() < 1e-9, "{me:?}");
    assert!((me.remaining_usd.unwrap() - (1.5 - 0.25 - 0.6)).abs() < 1e-9);

    // c, settled, is sent more work while d holds $0.60: its $0.60 limit
    // no longer fits in the $0.65 left once it runs beside a $0.60 child,
    // so it is narrowed.
    wait::until("c to settle", || {
        delegate
            .inspect("c")
            .is_ok_and(|c| c.status == BranchStatus::NoChanges)
    });
    edit_record(&f.root, "root", |r| r["info"]["cost_usd"] = 0.5.into());
    // Left: 1.5 - 0.5 (root) - 0.25 (a) - 0.6 (d) = 0.15.
    delegate.send("c", "say again").unwrap();
    let c = wait::until("c to settle again", || {
        delegate
            .inspect("c")
            .ok()
            .filter(|c| c.turns == 2 && c.status != BranchStatus::Running)
    });
    assert!((c.max_usd.unwrap() - 0.15).abs() < 1e-9, "{c:?}");
    let log = f.yard.branch("c").unwrap().events().unwrap();
    assert!(log.iter().any(|e| matches!(&e.activity,
        Activity::Warning(w) if w.contains("narrowed from $0.6000 to $0.1500"))));
    delegate.cancel("d").unwrap();
    root.wait_subtree().unwrap();
    // With nothing left, a settled child is not sent more.
    edit_record(&f.root, "root", |r| r["info"]["cost_usd"] = 1.25.into());
    denied(delegate.send("c", "and again"), "nothing left");
}

#[test]
fn tokens_are_issued_per_turn_and_forged_ones_are_refused() {
    let f = Fixture::new();
    let options = delegating(&f, Envelope::default());
    let yard = f.yard.clone();
    let running = std::thread::spawn(move || {
        yard.task("HANG")
            .options(options)
            .name("root")
            .run()
            .unwrap()
    });
    let token_file = f.root.join(".branchyard/delegation/root.json");
    // Wait for what the file holds: the writer creates it before it writes it.
    let file: serde_json::Value = wait::until("the token file to parse", || {
        let text = fs::read_to_string(&token_file).map_err(|e| e.to_string())?;
        serde_json::from_str::<serde_json::Value>(&text).map_err(|e| e.to_string())
    });
    use std::os::unix::fs::PermissionsExt;
    let mode = fs::metadata(&token_file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let token = file["token"].as_str().unwrap().to_owned();
    assert_eq!(token.len(), 64);

    denied(f.yard.as_branch("forged").map(|_| ()), "no running turn");
    // In the engine's process the token finds the running turn directly...
    let delegate = f.yard.as_branch(&token).unwrap();
    assert_eq!(delegate.branch(), "root");
    assert_eq!(
        delegate.inspect("root").unwrap().status,
        BranchStatus::Running
    );
    let kid = delegate.spawn(spawn("say kid", "kid")).unwrap();
    assert_eq!(kid.depth, 1);
    // ...and from anywhere else, through the broker, with the same answers.
    let remote = Delegate::connect(&f.root, &token).unwrap();
    assert_eq!(remote.branch(), "root");
    // A wait through the broker is the engine's blocking wait: settled,
    // or refused as still running once its timeout passes.
    let settled = remote.wait("kid", Duration::MAX).unwrap();
    assert_ne!(settled.status, BranchStatus::Running, "{settled:?}");
    match remote.wait("root", Duration::from_millis(200)) {
        Err(Error::Running(branch)) => assert_eq!(branch, "root"),
        other => panic!("{other:?}"),
    }
    root_waits_for(&f, "kid");
    assert_eq!(
        remote.inspect("kid").unwrap(),
        delegate.inspect("kid").unwrap()
    );
    assert_eq!(remote.children().unwrap(), delegate.children().unwrap());
    let refusal = remote.inspect("main").unwrap_err();
    assert_eq!(refusal.kind(), "denied");
    assert!(
        refusal.to_string().contains("not a descendant"),
        "{refusal}"
    );
    let value = remote.call("inspect", serde_json::json!({})).unwrap();
    assert_eq!(value["name"], "root");
    match Delegate::connect(&f.root, "forged") {
        Err(Error::Denied(why)) => assert!(why.contains("no running turn"), "{why}"),
        other => panic!("{other:?}"),
    }

    // Ending the turn revokes the token.
    let root = f.yard.branch("root").unwrap();
    assert!(root.cancel().unwrap().contains(&"root".to_owned()));
    let root_after = running.join().unwrap();
    assert_eq!(root_after.info().status, BranchStatus::Interrupted);
    root.wait_subtree().unwrap();
    assert!(!token_file.exists());
    assert!(
        fs::read_dir(f.root.join(".branchyard/delegation"))
            .unwrap()
            .all(|e| !e.unwrap().file_name().to_string_lossy().ends_with(".sock")),
        "the broker's socket is removed"
    );
    denied(f.yard.as_branch(&token).map(|_| ()), "no running turn");
    let stale = remote.inspect("root").unwrap_err();
    assert!(matches!(stale.kind(), "denied" | "state"), "{stale:?}");
}

fn root_waits_for(f: &Fixture, name: &str) {
    wait::until(name, || {
        f.yard.branch(name).unwrap().info().status != BranchStatus::Running
    });
}

#[test]
fn delegation_needs_a_server_before_anything_is_created() {
    let f = Fixture::new();
    let options = TaskOptions {
        delegation: Some(Envelope::default()),
        delegation_server: Some(vec!["/nonexistent/branchyard-mcp".into()]),
        ..f.options()
    };
    let result = f.yard.task("say hi").options(options).name("x").run();
    assert!(
        matches!(&result, Err(Error::Unsupported(why)) if why.contains("MCP server")),
        "{result:?}"
    );
    assert!(f.yard.branches().unwrap().is_empty());
}

/// Leave `name` as an engine that died mid-turn would: its record says
/// running, its lease is held by a process that has exited, and the turn's
/// end was never recorded.
fn die_mid_turn(f: &Fixture, name: &str) {
    let mut gone = std::process::Command::new("true").spawn().unwrap();
    let dead = gone.id();
    gone.wait().unwrap();
    edit_record(&f.root, name, |record| {
        record["info"]["status"] = serde_json::json!({"state": "running"});
    });
    let db = rusqlite::Connection::open(f.root.join(".branchyard/state.db")).unwrap();
    let held = db
        .execute(
            "UPDATE leases SET owner = 'gone', pid = ?2, expires_ms = 9999999999999 \
             WHERE branch = ?1",
            rusqlite::params![name, dead],
        )
        .unwrap();
    assert_eq!(held, 1);
    db.execute(
        "DELETE FROM steps WHERE branch = ?1 AND step IN ('turn_end', 'snapshot')",
        [name],
    )
    .unwrap();
}

fn recovered(f: &Fixture, name: &str) -> Vec<String> {
    f.yard
        .branch(name)
        .unwrap()
        .events()
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.activity {
            Activity::Recovered { reason, .. } => Some(reason),
            _ => None,
        })
        .collect()
}

/// The battery's wait-since scenario: a wait after a send waits for the
/// turn the send started, not the settled one before it, through the
/// engine's process and another's.
#[test]
fn a_wait_after_a_send_waits_for_the_sent_turn() {
    let f = Fixture::new();
    let options = delegating(&f, Envelope::default());
    let root = f
        .yard
        .task("WRITE root.txt=r")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    let delegate = root.delegate(options.clone()).unwrap();
    delegate.spawn(spawn("WRITE first.txt=1", "kid")).unwrap();
    let first = delegate.wait("kid", Duration::from_secs(30)).unwrap();
    assert_eq!((first.status, first.turns), (BranchStatus::Ready, 1));
    let go = f.root.join("go");
    let held = format!(
        "SH until [ -f {} ]; do sleep 0.05; done; echo k > kid.txt",
        go.display()
    );
    delegate.send("kid", &held).unwrap();
    let short = Duration::from_millis(300);
    let waited = delegate.wait_for(&["kid"], false, Some(short)).unwrap();
    assert!(waited.timed_out, "{waited:?}");
    assert_eq!(waited.pending, ["kid"]);
    assert!(matches!(
        delegate.wait("kid", short),
        Err(Error::Running(_))
    ));
    let other = Yard::open(&f.root).unwrap();
    let waited = other.wait_for(&["kid"], false, Some(short)).unwrap();
    assert_eq!(waited.pending, ["kid"], "{waited:?}");
    fs::write(&go, "").unwrap();
    let done = delegate.wait("kid", Duration::from_secs(30)).unwrap();
    assert_eq!((done.status, done.turns), (BranchStatus::Ready, 2));
    root.wait_subtree().unwrap();
}

#[test]
fn a_subtree_driven_by_another_engine_is_waited_for_and_a_stopped_ones_recovered() {
    let f = Fixture::new();
    let options = delegating(&f, Envelope::default());
    let root = f
        .yard
        .task("WRITE root.txt=r")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    // The child runs on a thread of the fixture's yard; another yard,
    // standing in for another process, has no thread to join.
    let delegate = root.delegate(options.clone()).unwrap();
    delegate.spawn(spawn("SH sleep 1", "slow")).unwrap();
    let other = Yard::open(&f.root).unwrap();
    let started = Instant::now();
    let waited = other.branch("root").unwrap().wait_subtree().unwrap();
    assert!(started.elapsed() >= Duration::from_millis(500), "it waited");
    assert_eq!(waited.len(), 1);
    assert_eq!(waited[0].status, BranchStatus::NoChanges);
    root.wait_subtree().unwrap();

    // A child whose engine stopped is recovered by the wait, not waited
    // for forever: through the subtree wait and through a delegate's.
    die_mid_turn(&f, "slow");
    let waited = root.wait_subtree().unwrap();
    assert_eq!(waited[0].status, BranchStatus::Interrupted);
    let reasons = recovered(&f, "slow");
    assert_eq!(reasons.len(), 1);
    assert!(
        reasons[0].contains("is no longer running"),
        "{}",
        reasons[0]
    );

    die_mid_turn(&f, "slow");
    let other_delegate = other.branch("root").unwrap().delegate(options).unwrap();
    let inspection = other_delegate
        .wait("slow", Duration::from_secs(30))
        .unwrap();
    assert_eq!(inspection.status, BranchStatus::Interrupted);
    assert_eq!(recovered(&f, "slow").len(), 2);

    // A running record no engine holds a lease for is settled too.
    edit_record(&f.root, "slow", |record| {
        record["info"]["status"] = serde_json::json!({"state": "running"});
    });
    let waited = other.branch("root").unwrap().wait_subtree().unwrap();
    assert_eq!(waited[0].status, BranchStatus::Interrupted);
    let reasons = recovered(&f, "slow");
    assert!(
        reasons[2].contains("no engine holds its lease"),
        "{}",
        reasons[2]
    );
    common::assert_no_drift(&branchyard::Yard::open(&f.root).unwrap());
}

fn seat(below: &[&str]) -> Seat {
    Seat {
        harness: "gemini-cli".into(),
        budget: ChildBudget::default(),
        check: None,
        deny: Vec::new(),
        isolated: false,
        provision: None,
        delegates_to: below.iter().map(|s| (*s).to_owned()).collect(),
        escalates_to: Vec::new(),
        instances: 1,
        bindings: Vec::new(),
        owns: Vec::new(),
        result: None,
    }
}

/// lead -> worker (twice, 3 turns, instructed), lead -> planner -> helper.
fn team() -> Seats {
    let worker = Seat {
        budget: ChildBudget {
            max_turns: Some(3),
            ..ChildBudget::default()
        },
        deny: vec!["Bash".into()],
        provision: Some(Provisioning {
            instructions: Some("You are the worker.".into()),
            ..Provisioning::default()
        }),
        instances: 2,
        ..seat(&[])
    };
    Seats {
        rig: "team".into(),
        seat: "lead".into(),
        delegates_to: vec!["worker".into(), "planner".into()],
        escalates_to: Vec::new(),
        table: [
            ("worker".to_owned(), worker),
            ("planner".to_owned(), seat(&["helper"])),
            ("helper".to_owned(), seat(&[])),
        ]
        .into_iter()
        .collect(),
    }
}

fn by_seat(seat: &str, prompt: &str) -> Spawn {
    Spawn {
        seat: Some(seat.into()),
        ..Spawn::new(prompt)
    }
}

#[test]
fn a_seats_scope_and_result_are_inherited_and_cannot_be_replaced() {
    let f = Fixture::new();
    let mut seats = team();
    let contract =
        branchyard::ResultContract::deliverable(serde_json::json!({"type": "object"})).unwrap();
    let worker = seats.table.get_mut("worker").unwrap();
    worker.owns = vec!["src".into()];
    worker.result = Some(contract.clone());
    let options = TaskOptions {
        seats: Some(seats.clone()),
        ..delegating(&f, seats.envelope())
    };
    let root = f
        .yard
        .task("coordinate")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    let lead = root.delegate(options).unwrap();
    denied(
        lead.spawn(Spawn {
            owns: vec!["docs".into()],
            ..by_seat("worker", "outside")
        }),
        "owned paths",
    );
    denied(
        lead.spawn(Spawn {
            result: Some(
                branchyard::ResultContract::new(serde_json::json!({"type": "string"}), true)
                    .unwrap(),
            ),
            ..by_seat("worker", "wrong schema")
        }),
        "result contract",
    );
    denied(
        lead.spawn(Spawn {
            land: true,
            ..by_seat("worker", "cannot auto-land knowledge output")
        }),
        "automatic code landing",
    );
    assert!(lead.children().unwrap().descendants.is_empty());
    let child = lead
        .spawn(Spawn {
            owns: vec!["src/parser".into()],
            ..by_seat("worker", "report findings")
        })
        .unwrap();
    root.wait_subtree().unwrap();
    let inspection = lead.inspect(&child.name).unwrap();
    assert_eq!(inspection.owns, ["src/parser"]);
    assert_eq!(inspection.result_contract, Some(contract));
}

#[test]
fn a_rigs_branches_spawn_only_the_seats_below_their_own() {
    let f = Fixture::new();
    let seats = team();
    let envelope = seats.envelope();
    assert_eq!((envelope.max_depth, envelope.max_children), (2, 3));
    let options = TaskOptions {
        seats: Some(seats),
        ..delegating(&f, envelope)
    };
    let root = f
        .yard
        .task("say hi")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    let lead = root.delegate(options.clone()).unwrap();
    let me = lead.inspect("root").unwrap();
    assert_eq!(me.seat.as_deref(), Some("lead"));
    assert_eq!(me.seats, ["worker", "planner"]);

    denied(lead.spawn(spawn("x", "free")), "spawns only by seat");
    denied(
        lead.spawn(by_seat("helper", "x")),
        "may spawn only worker, planner, not helper",
    );
    denied(
        lead.spawn(Spawn {
            harness: Some("qwen-code".into()),
            ..by_seat("worker", "x")
        }),
        "fixes the child's harness",
    );
    denied(
        lead.spawn(Spawn {
            check: Some(vec!["true".into()]),
            ..by_seat("worker", "x")
        }),
        "fixes the child's check",
    );
    denied(
        lead.spawn(Spawn {
            budget: Budget::default().turns(5),
            ..by_seat("worker", "x")
        }),
        "exceeds seat worker's",
    );

    // The seat fills the child: its name, limits and instructions.
    let first = lead.spawn(by_seat("worker", "INSTRUCTED")).unwrap();
    assert_eq!(first.name, "root-worker");
    assert_eq!(first.seat.as_deref(), Some("worker"));
    assert_eq!(first.budget.max_turns, Some(3));
    let second = lead
        .spawn(Spawn {
            budget: Budget::default().turns(2),
            ..by_seat("worker", "say again")
        })
        .unwrap();
    assert_eq!(second.name, "root-worker-2");
    assert_eq!(second.budget.max_turns, Some(2));
    denied(lead.spawn(by_seat("worker", "x")), "the seat's instances");
    let planner = lead.spawn(by_seat("planner", "say plan")).unwrap();
    root.wait_subtree().unwrap();

    let worker = lead.inspect("root-worker").unwrap();
    assert_eq!(worker.seat.as_deref(), Some("worker"));
    assert!(worker.seats.is_empty());
    assert_eq!(worker.envelope.as_ref().unwrap().max_depth, 0);
    // A leaf seat gets no delegation skill: its instructions are its seat's.
    assert_eq!(worker.last_message, "instructed=true");
    let plan = lead.inspect(&planner.name).unwrap();
    assert_eq!(plan.seats, ["helper"]);
    assert_eq!(
        plan.envelope,
        Some(Envelope {
            max_depth: 1,
            max_children: 1,
            harnesses: vec!["gemini-cli".into()],
            ..Envelope::default()
        })
    );

    // One level down, only that seat's own seats.
    let planner = f
        .yard
        .branch(&planner.name)
        .unwrap()
        .delegate(options.clone())
        .unwrap();
    denied(
        planner.spawn(by_seat("worker", "x")),
        "seat planner of rig team may spawn only helper, not worker",
    );
    let helper = planner.spawn(by_seat("helper", "say help")).unwrap();
    assert_eq!(helper.name, "root-planner-helper");
    assert_eq!(helper.depth, 2);
    root.wait_subtree().unwrap();

    // Outside a rig, a seat means nothing.
    let plain = f
        .yard
        .task("say plain")
        .options(delegating(&f, Envelope::default()))
        .name("plain")
        .run()
        .unwrap();
    let plain = plain.delegate(options).unwrap();
    denied(plain.spawn(by_seat("worker", "x")), "not in a rig");
}

#[test]
fn seats_are_checked_before_anything_is_created() {
    let f = Fixture::new();
    let refused = |options: TaskOptions, needle: &str| {
        match f.yard.task("say hi").options(options).name("r").run() {
            Err(Error::Unsupported(why)) if why.contains(needle) => {}
            other => panic!("expected {needle:?}, got {other:?}"),
        }
        assert!(f.yard.branch("r").is_err(), "nothing was created");
    };
    refused(
        TaskOptions {
            seats: Some(team()),
            ..f.options()
        },
        "seats need a delegation envelope",
    );
    let mut loose = team();
    loose.table.insert("loose".into(), seat(&[]));
    refused(
        TaskOptions {
            seats: Some(loose),
            ..delegating(&f, Envelope::default())
        },
        "loose is not below seat lead",
    );
    let mut secret = team();
    secret.table.get_mut("helper").unwrap().provision = Some(Provisioning {
        secrets: vec![SecretSource::parse("GEMINI_API_KEY").unwrap()],
        ..Provisioning::default()
    });
    refused(
        TaskOptions {
            seats: Some(secret.clone()),
            ..delegating(&f, Envelope::default())
        },
        "seat helper",
    );
    // An isolated seat above it gives it a private home.
    secret.table.get_mut("planner").unwrap().isolated = true;
    let root = f
        .yard
        .task("say hi")
        .options(TaskOptions {
            seats: Some(secret),
            ..delegating(&f, Envelope::depth(2))
        })
        .name("r")
        .run()
        .unwrap();
    assert_eq!(root.info().status, BranchStatus::NoChanges);
}

/// The envelope's `max_wakes` caps consecutive automatic wakes: a parent
/// parked after as many wakes as it allows is not woken again when its
/// children settle; it settles as its turn ended, and its log says why.
#[test]
fn a_parent_woken_max_wakes_times_settles_without_another_wake() {
    let f = Fixture::new();
    let envelope = Envelope {
        max_wakes: 1,
        ..Envelope::default()
    };
    let options = delegating(&f, envelope);
    let root = f
        .yard
        .task("WRITE root.txt=r")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    let delegate = root.delegate(options).unwrap();
    delegate.spawn(spawn("HANG", "kid")).unwrap();
    // As the engine leaves a parent whose turn ended while kid ran, after
    // the one wake its envelope allows.
    edit_record(&f.root, "root", |record| {
        record["info"]["status"] = serde_json::json!({"state": "waiting_on_children"});
        record["parked"] = serde_json::json!({
            "since_ms": 0,
            "ended": {"state": "ready"},
            "on": ["kid"],
            "budget": {},
        });
        record["wakes"] = serde_json::json!(1);
    });
    delegate.cancel("kid").unwrap();
    wait::until("root to settle", || {
        f.yard.branch("root").unwrap().info().status == BranchStatus::Ready
    });
    // The warning is recorded with the status it explains, just before it.
    let log = f.yard.branch("root").unwrap().events().unwrap();
    let why = log.iter().position(|e| {
        matches!(&e.activity,
            Activity::Warning(w) if w.contains("woken 1 times in a row, its envelope's max_wakes"))
    });
    let settled = log
        .iter()
        .rposition(|e| e.activity == Activity::Status(BranchStatus::Ready));
    assert!(why.is_some() && why < settled, "{log:?}");
    let root_info = f.yard.branch("root").unwrap().info().clone();
    assert_eq!(root_info.turns, 1, "not woken");
    common::assert_no_drift(&f.yard);
}

/// What ran two branches is gone, and one of them cannot go on, because this
/// version does not know its harness. The other one does, whether the lost
/// one waited for its children or for a turn to start.
#[test]
fn a_branch_that_cannot_go_on_does_not_stop_the_others() {
    let parked = "waiting_on_children";
    for (lost, state, other) in [
        ("a", parked, "b"),
        ("b", parked, "a"),
        ("a", "waiting", "b"),
    ] {
        let f = Fixture::new();
        let options = delegating(&f, Envelope::default());
        for name in ["lead", "a", "b"] {
            let task = f.yard.task("say hi").options(options.clone());
            task.name(name).run().unwrap();
        }
        edit_record(&f.root, other, |record| {
            record["info"]["status"]["state"] = parked.into();
        });
        edit_record(&f.root, lost, |record| {
            record["info"]["status"]["state"] = state.into();
            record["info"]["profile"] = "gone".into();
            record["info"]["parent"] = "lead".into();
        });
        let elsewhere = branchyard::Yard::open(&f.root).unwrap();
        let resumed = elsewhere.resume_graph(&options);
        assert!(
            matches!(resumed, Err(Error::UnknownHarness(_))),
            "{state}: {resumed:?}"
        );
        assert_eq!(elsewhere.wait_here(), [other]);
        let turns = |name: &str| f.yard.branch(name).unwrap().info().turns;
        assert_eq!((turns(lost), turns(other)), (1, 2));
    }
}

/// A child's model is refused where its profile cannot deliver it, with
/// the reason, before anything is created: Gemini CLI's ACP profile takes
/// one only in its `settings.json`, so only with a private home. A blank
/// one is refused too.
#[test]
fn a_model_its_profile_cannot_deliver_is_refused() {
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
    let asked = Spawn {
        model: Some("small".into()),
        ..spawn("WRITE kid.txt=k", "kid")
    };
    match delegate.spawn(asked) {
        Err(Error::Unsupported(why)) => {
            assert!(
                why.contains("gemini-cli-acp cannot be given a model"),
                "{why}"
            );
            assert!(why.contains("Gemini CLI's settings.json"), "{why}");
            assert!(why.contains("--isolated"), "{why}");
        }
        other => panic!("expected the model refused, got {other:?}"),
    }
    let blank = Spawn {
        model: Some(" ".into()),
        ..spawn("WRITE kid.txt=k", "kid")
    };
    denied(delegate.spawn(blank), "may not be blank");
    assert!(f.yard.branch("root").unwrap().info().children.is_empty());
    assert!(f.yard.branch("kid").is_err());
}

/// An ACP profile whose provisioner sets the model itself takes a child's:
/// isolated, Gemini CLI's is written to its `settings.json`.
#[test]
fn a_model_its_provisioner_delivers_is_given_over_acp() {
    let f = Fixture::new();
    let options = TaskOptions {
        isolated: true,
        ..delegating(&f, Envelope::default())
    };
    let root = f
        .yard
        .task("say hi")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    let delegate = root.delegate(options).unwrap();
    let kid = delegate
        .spawn(Spawn {
            model: Some("gemini-2.5-flash".into()),
            ..spawn("WRITE kid.txt=k", "kid")
        })
        .unwrap();
    assert_eq!(kid.profile, "gemini-cli-acp");
    assert_eq!(kid.model.as_deref(), Some("gemini-2.5-flash"));
    wait::until("kid to finish", || {
        f.yard.branch("kid").unwrap().info().status == BranchStatus::Ready
    });
    assert_eq!(
        f.yard.branch("kid").unwrap().info().model.as_deref(),
        Some("gemini-2.5-flash")
    );
}

/// A seat's provisioning replaces its parent's, but on its parent's
/// harness a seat without a model keeps its parent's; a seat's own model
/// wins.
#[test]
fn a_seat_without_a_model_keeps_its_parents_on_the_same_harness() {
    let f = Fixture::new();
    let mut seats = team();
    seats.table.get_mut("planner").unwrap().provision = Some(Provisioning {
        model: Some("gemini-2.5-pro".into()),
        ..Provisioning::default()
    });
    let options = TaskOptions {
        isolated: true,
        provision: Some(Provisioning {
            model: Some("gemini-2.5-flash".into()),
            ..Provisioning::default()
        }),
        seats: Some(seats.clone()),
        ..delegating(&f, seats.envelope())
    };
    let root = f
        .yard
        .task("say hi")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    let lead = root.delegate(options).unwrap();
    let worker = lead.spawn(by_seat("worker", "say work")).unwrap();
    assert_eq!(worker.model.as_deref(), Some("gemini-2.5-flash"));
    let planner = lead.spawn(by_seat("planner", "say plan")).unwrap();
    assert_eq!(planner.model.as_deref(), Some("gemini-2.5-pro"));
    // The worker's own provisioning is kept with it.
    edit_record(&f.root, &worker.name, |record| {
        let provision = &record["provision"];
        assert_eq!(provision["instructions"], "You are the worker.", "{record}");
        assert_eq!(provision["model"], "gemini-2.5-flash", "{record}");
    });
}

/// The warnings in a branch's log.
fn warnings_of(f: &Fixture, name: &str) -> Vec<String> {
    f.yard
        .branch(name)
        .unwrap()
        .events()
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.activity {
            Activity::Warning(text) => Some(text),
            _ => None,
        })
        .collect()
}

/// A cost limit bounds the whole tree under it, not only what the branch
/// reserved: a child is refused when a limit above its parent has less left
/// than it asks, whatever its parent has reserved; and once the tree has
/// spent the limit nothing is spawned below it and every turn still running
/// there is stopped over budget, recorded on the branch that holds the limit
/// and on each branch stopped.
#[test]
fn a_cost_limit_bounds_the_whole_tree_under_it() {
    let f = Fixture::new();
    let options = TaskOptions {
        budget: Budget::usd(1.0),
        ..delegating(
            &f,
            Envelope {
                max_depth: 2,
                ..Envelope::default()
            },
        )
    };
    let root = f
        .yard
        .task("say hi")
        .options(options.clone())
        .name("root")
        .run()
        .unwrap();
    let delegate = root.delegate(options.clone()).unwrap();
    let with = |usd: f64, name: &str| Spawn {
        budget: Budget::usd(usd),
        ..spawn("HANG", name)
    };
    delegate.spawn(with(0.8, "mid")).unwrap();
    let mid = f
        .yard
        .branch("mid")
        .unwrap()
        .delegate(options.clone())
        .unwrap();

    // root spent half its limit itself. Its child holds $0.80 of what it
    // had, so mid may grant $0.80, but only $0.50 is left to spend under
    // root: a child of mid asking more is refused, by the limit it breaks.
    edit_record(&f.root, "root", |r| r["info"]["cost_usd"] = 0.5.into());
    denied(
        mid.spawn(with(0.7, "leaf")),
        "exceeds what the tree under root has left, $0.5000: root and everything below it has \
         spent $0.5000 of its max_usd (--budget-usd) $1.0000",
    );
    let seen = mid.inspect("mid").unwrap();
    assert_eq!(seen.remaining_usd, Some(0.8), "{seen:?}");
    assert_eq!(seen.tree_remaining_usd, Some(0.5), "{seen:?}");
    assert_eq!(seen.tree_capped_by.as_deref(), Some("root"));
    let seen = delegate.inspect("root").unwrap();
    assert_eq!(seen.tree_remaining_usd, None, "nothing is above root");
    mid.spawn(with(0.4, "leaf")).unwrap();

    // root has now spent all of it. Nothing more is spawned by root, or by
    // a branch below it, whatever its own reservation says.
    edit_record(&f.root, "root", |r| r["info"]["cost_usd"] = 1.0.into());
    denied(
        delegate.spawn(with(0.01, "late")),
        "root cannot spawn: root and everything below it has spent $1.0000",
    );
    denied(
        mid.spawn(with(0.01, "later")),
        "mid cannot spawn: root and everything below it has spent $1.0000",
    );
    let seen = mid.inspect("mid").unwrap();
    assert_eq!(seen.tree_remaining_usd, Some(0.0), "{seen:?}");

    // The children still running notice and stop, over budget.
    wait::until("mid and leaf to stop", || {
        ["mid", "leaf"]
            .iter()
            .all(|name| f.yard.branch(name).unwrap().info().status != BranchStatus::Running)
    });
    for name in ["mid", "leaf"] {
        assert_eq!(
            f.yard.branch(name).unwrap().info().status,
            BranchStatus::BudgetExceeded {
                limit: "max_usd".into()
            },
            "{name}"
        );
        assert!(
            warnings_of(&f, name).iter().any(|w| w.contains(
                "stopped at the cost limit of root, which bounds this branch's tree: root and \
                 everything below it has spent $1.0000"
            )),
            "{name}: {:?}",
            warnings_of(&f, name)
        );
        assert!(
            warnings_of(&f, "root").iter().any(|w| w.contains(&format!(
                "stopped {name}'s turn: the tree under root has spent its cost limit"
            ))),
            "root: {:?}",
            warnings_of(&f, "root")
        );
    }

    // And they do not run again while the tree stays at its limit, whoever
    // sends them work: root has nothing left to give mid; mid has room of
    // its own for leaf, but the limit above it is spent; a person's turn
    // ends at once.
    denied(delegate.send("mid", "go on"), "nothing left");
    denied(
        mid.send("leaf", "go on"),
        "leaf cannot run again: root and everything below it has spent",
    );
    let again = f
        .yard
        .branch("mid")
        .unwrap()
        .send("go on", f.options())
        .unwrap();
    assert_eq!(
        again.info().status,
        BranchStatus::BudgetExceeded {
            limit: "max_usd".into()
        }
    );
    assert_eq!(again.info().turns, 1, "it ran no turn");
}

/// A branch whose envelope allows no child is told what a leaf may do, not
/// given the delegation skill, though it holds a token and a server; one
/// with helpers is given the skill.
#[test]
fn a_branch_with_no_helpers_gets_the_leaf_note_and_not_the_delegate_skill() {
    let f = Fixture::new();
    let leaf_text = "Your delegated branch cannot create Branchyard children";
    let skill_text = "# Delegating with Branchyard";
    let told = |name: &str, envelope: Envelope| {
        let branch = f
            .yard
            .task("SHOW_INSTRUCTIONS")
            .options(delegating(&f, envelope))
            .name(name)
            .run()
            .unwrap();
        common::text(&branch.events().unwrap())
    };
    let none = told(
        "alone",
        Envelope {
            max_children: 0,
            ..Envelope::default()
        },
    );
    assert!(none.contains(leaf_text), "{none}");
    assert!(!none.contains(skill_text), "{none}");
    let flat = told("flat", Envelope::depth(0));
    assert!(
        flat.contains(leaf_text) && !flat.contains(skill_text),
        "{flat}"
    );
    let helpers = told("helped", Envelope::default());
    assert!(helpers.contains(skill_text), "{helpers}");
    assert!(!helpers.contains(leaf_text), "{helpers}");
}

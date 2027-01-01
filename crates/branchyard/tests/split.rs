//! `by split` through the SDK against the fake ACP agent: the plan is read
//! from a read-only turn, each piece runs on its own branch and lands in
//! the lead's, the check runs on the joined result, and the lead finishes
//! what is left. And `by combine`: several attempts become one answer on a
//! new branch.

#![allow(clippy::panic, clippy::unwrap_used)] // tests: a panic is the failure report
use crate::common;

use std::fs;

use branchyard::{
    Activity, AttemptCheck, Branch, BranchStatus, Error, Policy, SplitSpec, TaskOptions,
};
use common::{fake_agent, Fixture};

/// Options in `f` for a lead that answers `plan` when asked to plan,
/// `replan` when that is no plan, and does `finish` when it is asked to
/// finish the joined work.
fn options(f: &Fixture, plan: &str, replan: &str, finish: &str) -> TaskOptions {
    let file = |name: &str, text: &str| -> String {
        let path = f.dir.join(name);
        fs::write(&path, text).unwrap();
        path.display().to_string()
    };
    // The planning turns are read-only: they answer from a file.
    let reply = |name: &str, text: &str| -> String {
        let answer = file(&format!("{name}.txt"), text);
        file(name, &format!("REPLY_FILE {answer}"))
    };
    TaskOptions {
        policy: Policy::allow_all(),
        delegation_server: Some(vec![fake_agent().display().to_string()]),
        command: Some(vec![
            "env".to_owned(),
            format!("FAKE_ACP_SPLIT_PLAN={}", reply("plan", plan)),
            format!("FAKE_ACP_SPLIT_REPLAN={}", reply("replan", replan)),
            format!("FAKE_ACP_SPLIT_FINISH={}", file("finish", finish)),
            fake_agent().display().to_string(),
        ]),
        ..f.options()
    }
}

fn plan(pieces: &str) -> String {
    format!(
        "Here is the plan.\n```json\n{{\"brief\": \"agree on csv\", \"pieces\": {pieces}}}\n```"
    )
}

const TWO: &str = r#"[
  {"name": "service", "prompt": "WRITE service.txt=service", "owns": ["service.txt"]},
  {"name": "button", "prompt": "SH test -f service.txt && echo button > button.txt",
   "owns": ["button.txt"], "depends_on": ["service"]}]"#;

fn spec(check: &str) -> SplitSpec {
    SplitSpec {
        check: Some(vec!["sh".into(), "-c".into(), check.into()]),
        ..SplitSpec::new("export", "Add CSV export")
    }
}

/// The prompts of its turns, oldest first.
fn prompts(f: &Fixture, name: &str) -> Vec<String> {
    let events = f.yard.branch(name).unwrap().events().unwrap();
    events
        .into_iter()
        .filter_map(|e| match e.activity {
            Activity::Prompt(text) => Some(text),
            _ => None,
        })
        .collect()
}

#[test]
fn pieces_run_on_their_own_branches_and_become_one_change() {
    let f = Fixture::new();
    let options = options(&f, &plan(TWO), "", "say nothing");
    let planned = f
        .yard
        .plan_split(spec("test -f service.txt && test -f button.txt"), &options)
        .unwrap();
    assert_eq!(planned.plan.as_ref().unwrap().pieces.len(), 2);
    // Nothing starts before it is asked to.
    let lead = f.yard.branch("export").unwrap();
    assert_eq!(lead.info().status, BranchStatus::NoChanges);
    assert!(lead.info().children.is_empty());
    assert_eq!(lead.info().prompt, "Add CSV export");

    let report = f.yard.run_split("export", &options).unwrap();
    assert!(report.done, "{report:?}");
    assert_eq!(report.check, AttemptCheck::Passed);
    assert_eq!(report.finishing_turns, 0);
    assert!(report.pieces.iter().all(|p| p.joined), "{report:?}");
    assert_eq!(report.pieces[1].branch, "export-button");
    // Every piece reads the task, the brief, who owns what and the check.
    let brief = f
        .yard
        .branch("export")
        .unwrap()
        .delegate(options.clone())
        .unwrap()
        .brief(None)
        .unwrap();
    let brief = &brief.entries[0];
    for said in [
        "Add CSV export",
        "agree on csv",
        "service: owns service.txt",
        "test -f",
    ] {
        assert!(brief.contains(said), "{said:?} is not in {brief}");
    }

    // One change: the whole of it, against where the split started.
    let diff = report_diff(&f);
    assert!(diff.contains("service.txt") && diff.contains("button.txt"));
    assert!(!f.root.join("service.txt").exists());
    f.yard.merge("export", "main").unwrap();
    assert_eq!(
        fs::read_to_string(f.root.join("button.txt")).unwrap(),
        "button\n"
    );

    // Asked again, it starts nothing new.
    let again = f.yard.run_split("export", &options).unwrap();
    assert!(again.done, "{again:?}");
    assert_eq!(f.yard.branches().unwrap().len(), 3);
}

fn report_diff(f: &Fixture) -> String {
    f.yard.branch("export").unwrap().diff().unwrap()
}

#[test]
fn a_reply_that_is_no_plan_gets_one_more_turn() {
    let f = Fixture::new();
    let opts = options(&f, "I would start with the service.", &plan(TWO), "x");
    let planned = f.yard.plan_split(spec("true"), &opts).unwrap();
    assert!(planned.plan.is_some());
    let prompts = prompts(&f, "export");
    assert_eq!(prompts.len(), 2);
    assert!(
        prompts[1].contains("That plan cannot be used"),
        "{prompts:?}"
    );

    let g = Fixture::new();
    let opts = options(&g, "no", "still no", "x");
    match g.yard.plan_split(spec("true"), &opts) {
        Err(Error::Harness(why)) => assert!(why.contains("no usable plan"), "{why}"),
        other => panic!("{other:?}"),
    }
    // Asked again, it plans again on the same branch.
    fs::write(g.dir.join("plan.txt"), plan(TWO)).unwrap();
    assert!(g
        .yard
        .plan_split(spec("true"), &opts)
        .unwrap()
        .plan
        .is_some());
}

#[test]
fn the_lead_takes_over_a_piece_whose_agent_failed() {
    let f = Fixture::new();
    let pieces = r#"[
      {"name": "service", "prompt": "WRITE service.txt=service"},
      {"name": "button", "prompt": "EXIT"}]"#;
    let opts = options(&f, &plan(pieces), "", "WRITE button.txt=by the lead");
    f.yard
        .plan_split(spec("test -f service.txt && test -f button.txt"), &opts)
        .unwrap();
    let report = f.yard.run_split("export", &opts).unwrap();
    assert!(report.done, "{report:?}");
    assert_eq!(report.finishing_turns, 1);
    let button = &report.pieces[1];
    assert!(button.taken_over && !button.joined, "{button:?}");
    assert!(report.pieces[0].joined && !report.pieces[0].taken_over);
    let asked = prompts(&f, "export").pop().unwrap();
    assert!(asked.contains("### button"), "{asked}");
    assert!(!asked.contains("### service"), "{asked}");
}

/// A server holds the repository open, so nothing but the split looks at the
/// piece after the person committed to it.
#[test]
fn a_piece_that_a_person_did_by_hand_is_joined() {
    let f = Fixture::new();
    let pieces = r#"[
      {"name": "service", "prompt": "WRITE service.txt=service"},
      {"name": "button", "prompt": "EXIT"}]"#;
    let plan = plan(pieces);
    let opts = options(&f, &plan, "", "EXIT");
    let both = spec("test -f service.txt && grep hand button.txt");
    f.yard.plan_split(both, &opts).unwrap();
    let report = f.yard.run_split("export", &opts).unwrap();
    assert!(!report.done, "{report:?}");
    let folder = f
        .yard
        .branch("export-button")
        .unwrap()
        .info()
        .worktree
        .clone();
    fs::write(folder.join("button.txt"), "by hand\n").unwrap();
    common::git(&folder, &["add", "."]);
    common::git(&folder, &["commit", "-qm", "by hand"]);

    let opts = options(&f, &plan, "", "SH grep -q hand button.txt");
    let report = f.yard.run_split("export", &opts).unwrap();
    assert!(report.done, "{report:?}");
    assert!(report.pieces[1].joined, "{report:?}");
    assert_eq!(on(&f, "export", "button.txt"), "by hand\n");
}

/// What the fake agent's own limit did to a turn.
const CUT: &str = "reached a limit of its harness (max_tokens)";

/// `file` as `branch` holds it.
fn on(f: &Fixture, branch: &str, file: &str) -> String {
    f.git(&["show", &format!("by/{branch}:{file}")])
}

#[test]
fn the_lead_goes_on_from_what_an_agent_wrote_before_its_limit_stopped_it() {
    let f = Fixture::new();
    let pieces = r#"[
      {"name": "service", "prompt": "WRITE service.txt=service"},
      {"name": "button", "prompt": "LIMIT WRITE button.txt=half", "owns": ["button.txt"]},
      {"name": "help", "prompt": "LIMIT WRITE help.txt=half"}]"#;
    // It finishes them only if the halves are there to finish.
    let finish = "SH grep -q half button.txt && echo whole > button.txt\n\
                  SH grep -q half help.txt && echo whole > help.txt";
    let opts = options(&f, &plan(pieces), "", finish);
    f.yard
        .plan_split(
            spec("test -f service.txt && grep whole button.txt && grep whole help.txt"),
            &opts,
        )
        .unwrap();
    let report = f.yard.run_split("export", &opts).unwrap();
    assert!(report.done, "{report:?}");
    assert_eq!(report.finishing_turns, 1);
    assert_eq!(report.pieces[0].stopped, None);
    for piece in &report.pieces[1..] {
        assert!(piece.joined && piece.taken_over, "{piece:?}");
        assert_eq!(piece.stopped.as_deref(), Some(CUT));
    }
    let asked = prompts(&f, "export").pop().unwrap();
    for said in [
        "### button",
        "### help",
        &format!("stopped before it finished: it {CUT}."),
        "joined here already",
        "by/export-button`: 1 file, +1 -0)",
        "wrote button.txt",
    ] {
        assert!(asked.contains(said), "{said:?} is not in {asked}");
    }
    assert!(!asked.contains("did not do it"), "{asked}");
    assert!(!asked.contains("### service"), "{asked}");
    // The command it is given shows the agent's work, and nothing else.
    let command = asked.split("`git diff ").nth(1).unwrap();
    let range: Vec<&str> = command.split('`').next().unwrap().split(' ').collect();
    let shown = f.git(&["diff", range[0], range[1]]);
    assert!(shown.contains("+half") && !shown.contains("service"));

    // Asked again, nothing is left to do.
    let again = f.yard.run_split("export", &opts).unwrap();
    assert!(again.done && again.finishing_turns == 0, "{again:?}");
}

#[test]
fn an_agent_that_wrote_nothing_before_its_limit_leaves_the_piece_to_the_lead() {
    let f = Fixture::new();
    let pieces = r#"[
      {"name": "service", "prompt": "WRITE service.txt=service"},
      {"name": "button", "prompt": "LIMIT"}]"#;
    let opts = options(&f, &plan(pieces), "", "WRITE button.txt=by-the-lead");
    f.yard
        .plan_split(spec("test -f button.txt"), &opts)
        .unwrap();
    let report = f.yard.run_split("export", &opts).unwrap();
    assert!(report.done, "{report:?}");
    let button = &report.pieces[1];
    assert!(button.taken_over && !button.joined, "{button:?}");
    assert_eq!(button.stopped, None);
    let asked = prompts(&f, "export").pop().unwrap();
    assert!(
        asked.contains(&format!("did not do it: it {CUT}. Do it.")),
        "{asked}"
    );
}

#[test]
fn a_piece_that_waits_for_a_cut_off_one_starts_once_the_lead_has_finished_it() {
    let f = Fixture::new();
    // `page` needs the whole of `api`, and `docs` needs `page`.
    let pieces = r#"[
      {"name": "api", "prompt": "LIMIT WRITE api.txt=half"},
      {"name": "page", "prompt": "SH grep -q whole api.txt && echo page > page.txt",
       "depends_on": ["api"]},
      {"name": "docs", "prompt": "SH grep -q page page.txt && echo docs > docs.txt",
       "depends_on": ["page", "api"]}]"#;
    let opts = options(&f, &plan(pieces), "", "WRITE api.txt=whole");
    f.yard.plan_split(spec("test -f docs.txt"), &opts).unwrap();
    let report = f.yard.run_split("export", &opts).unwrap();
    assert!(report.done, "{report:?}");
    assert_eq!(report.finishing_turns, 1);
    assert!(report.pieces[0].taken_over);
    for piece in &report.pieces[1..] {
        assert!(piece.joined && !piece.taken_over, "{piece:?}");
    }
    let asked = prompts(&f, "export").pop().unwrap();
    assert!(!asked.contains("### page"), "{asked}");
    assert!(!asked.contains("### docs"), "{asked}");
}

#[test]
fn cut_off_work_that_cannot_join_stays_on_its_branch_and_the_lead_hears_why() {
    let f = Fixture::new();
    let pieces = r#"[
      {"name": "first", "prompt": "WRITE both.txt=first"},
      {"name": "clash", "prompt": "LIMIT WRITE both.txt=clash"},
      {"name": "stray", "prompt": "LIMIT WRITE mine.txt=mine WRITE yours.txt=stray",
       "owns": ["mine.txt"]},
      {"name": "fits", "prompt": "LIMIT WRITE fits.txt=half"}]"#;
    let finish = "SH grep -q half fits.txt && echo whole > fits.txt";
    let opts = options(&f, &plan(pieces), "", finish);
    f.yard
        .plan_split(spec("grep whole fits.txt"), &opts)
        .unwrap();
    let report = f.yard.run_split("export", &opts).unwrap();
    assert!(report.done, "{report:?}");
    let [first, clash, stray, fits] = report.pieces.as_slice() else {
        panic!("{report:?}");
    };
    // One that cannot join keeps none of the others out.
    assert!(first.joined && fits.joined, "{report:?}");
    assert!(!clash.joined && !stray.joined, "{report:?}");
    assert_eq!(on(&f, "export-clash", "both.txt"), "clash\n");
    let asked = prompts(&f, "export").pop().unwrap();
    for said in [
        "on by/export-clash but could not be joined: it conflicts with by/export in both.txt. \
         Merge that branch here (`git merge by/export-clash`)",
        "on by/export-stray but could not be joined: it changes yours.txt outside the paths it \
         owns (mine.txt)",
    ] {
        assert!(asked.contains(said), "{said:?} is not in {asked}");
    }
}

#[test]
fn a_lead_that_stopped_goes_on_and_still_knows_which_piece_is_half_done() {
    let f = Fixture::new();
    // `page` needs the whole of `button`.
    let pieces = r#"[
      {"name": "service", "prompt": "WRITE service.txt=service"},
      {"name": "button", "prompt": "LIMIT WRITE button.txt=half"},
      {"name": "page", "prompt": "SH grep -q whole button.txt && echo page > page.txt",
       "depends_on": ["button"]}]"#;
    let opts = options(&f, &plan(pieces), "", "EXIT");
    f.yard
        .plan_split(spec("grep whole button.txt && test -f page.txt"), &opts)
        .unwrap();
    // The lead's agent dies once the half is joined, and no turn follows.
    let report = f.yard.run_split("export", &opts).unwrap();
    assert!(!report.done, "{report:?}");
    assert_eq!(report.finishing_turns, 1);
    let button = &report.pieces[1];
    assert!(button.joined && !button.taken_over, "{button:?}");
    assert_eq!(button.stopped.as_deref(), Some(CUT));
    assert_eq!(on(&f, "export", "button.txt"), "half\n");

    // The next run goes on from there, and does not start `page` on the half.
    // Its first turn reaches a limit of its own with part of the work done,
    // and the second has a fresh one.
    let script = f.dir.join("finish");
    let last = f.dir.join("last");
    fs::write(
        &last,
        "SH grep -q most button.txt && echo whole > button.txt",
    )
    .unwrap();
    fs::write(
        &script,
        format!(
            "LIMIT\nSH grep -q half button.txt && echo most > button.txt\nSH cp {} {}",
            last.display(),
            script.display()
        ),
    )
    .unwrap();
    let report = f.yard.run_split("export", &opts).unwrap();
    assert!(report.done, "{report:?}");
    assert_eq!(report.finishing_turns, 2);
    let page = &report.pieces[2];
    assert!(page.joined && !page.taken_over, "{page:?}");
    let asked = prompts(&f, "export");
    for turn in &asked[asked.len() - 2..] {
        assert!(turn.contains("### button"), "{turn}");
        assert!(turn.contains("joined here already"), "{turn}");
        assert!(turn.contains("Your last turn here stopped"), "{turn}");
    }
}

/// Once a piece is joined, its work is in the lead's branch, whatever becomes
/// of its own.
#[test]
fn a_piece_that_git_lost_after_it_was_joined_stops_nobody() {
    let f = Fixture::new();
    let pieces = r#"[
      {"name": "service", "prompt": "WRITE service.txt=service"},
      {"name": "button", "prompt": "LIMIT WRITE button.txt=half"}]"#;
    let opts = options(&f, &plan(pieces), "", "EXIT");
    f.yard
        .plan_split(spec("grep whole button.txt"), &opts)
        .unwrap();
    assert!(!f.yard.run_split("export", &opts).unwrap().done);
    f.lose("export-service");
    let opts = options(&f, &plan(pieces), "", "WRITE button.txt=whole");
    let report = f.yard.run_split("export", &opts).unwrap();
    assert!(report.done, "{report:?}");
    assert!(report.pieces[0].joined, "{report:?}");
    assert_eq!(on(&f, "export", "service.txt"), "service\n");
}

#[test]
fn a_piece_that_finished_later_is_no_longer_a_half_done_one() {
    let f = Fixture::new();
    let pieces = r#"[{"name": "button", "prompt": "LIMIT WRITE button.txt=half"}]"#;
    let opts = options(&f, &plan(pieces), "", "EXIT");
    f.yard
        .plan_split(spec("grep whole button.txt"), &opts)
        .unwrap();
    assert!(!f.yard.run_split("export", &opts).unwrap().done);
    // Someone lets its own agent finish, and the lead has nothing to do.
    f.yard
        .branch("export-button")
        .unwrap()
        .send("WRITE button.txt=whole", f.options())
        .unwrap();
    let report = f.yard.run_split("export", &opts).unwrap();
    assert!(report.done, "{report:?}");
    assert_eq!(report.finishing_turns, 0);
    let button = &report.pieces[0];
    assert!(button.joined && button.stopped.is_none(), "{button:?}");
    // The branch says so too, though its last turn failed.
    assert_eq!(report.lead.status, BranchStatus::Ready);
    common::assert_no_drift(&f.yard);
}

#[test]
fn a_check_that_fails_on_the_joined_result_goes_back_to_the_lead_twice() {
    let f = Fixture::new();
    let opts = options(&f, &plan(TWO), "", "SH echo again >> tries.txt");
    // Each piece is right alone; the second finishing turn makes it pass.
    f.yard
        .plan_split(
            spec("grep -c again tries.txt | grep -q 2 || { echo not yet; exit 1; }"),
            &opts,
        )
        .unwrap();
    let report = f.yard.run_split("export", &opts).unwrap();
    assert!(report.done, "{report:?}");
    assert_eq!(report.finishing_turns, 2);
    let asked = prompts(&f, "export").pop().unwrap();
    assert!(asked.contains("not yet"), "{asked}");

    // One that never passes stops, and says so.
    let g = Fixture::new();
    let opts = options(&g, &plan(TWO), "", "SH echo again >> tries.txt");
    g.yard.plan_split(spec("false"), &opts).unwrap();
    let report = g.yard.run_split("export", &opts).unwrap();
    assert!(!report.done);
    assert_eq!(report.finishing_turns, 2);
    assert!(matches!(report.check, AttemptCheck::Failed { .. }));
}

#[test]
fn a_split_that_cannot_run_is_refused_before_any_agent_starts() {
    let f = Fixture::new();
    let opts = options(&f, &plan(TWO), "", "x");
    let mut many = spec("true");
    many.max_pieces = 1;
    many.hints = vec!["one".into(), "two".into()];
    assert!(f.yard.plan_split(many, &opts).is_err());
    let mut unknown = spec("true");
    unknown.helpers = vec!["nobody".into()];
    assert!(f.yard.plan_split(unknown, &opts).is_err());
    assert!(f.yard.run_split("export", &opts).is_err());
    assert!(f.yard.split("../export").is_err());
    assert!(f.yard.branches().unwrap().is_empty());

    f.yard.plan_split(spec("true"), &opts).unwrap();
    let other = SplitSpec {
        task: "something else".into(),
        ..spec("true")
    };
    assert!(f.yard.plan_split(other, &opts).is_err());
    assert!(f.yard.split_name(Some("export"), "x").is_err());
}

fn attempt(f: &Fixture, name: &str, prompt: &str) -> Branch {
    f.task(prompt)
        .name(name)
        .check(["test", "-f", "both.txt"])
        .run()
        .unwrap()
}

fn combining(f: &Fixture, script: &str) -> TaskOptions {
    let path = f.dir.join("combine");
    fs::write(&path, script).unwrap();
    TaskOptions {
        command: Some(vec![
            "env".to_owned(),
            format!("FAKE_ACP_COMBINE={}", path.display()),
            fake_agent().display().to_string(),
        ]),
        ..f.options()
    }
}

#[test]
fn attempts_combine_into_one_answer_with_the_whole_change_in_its_diff() {
    let f = Fixture::new();
    attempt(&f, "login-a", "WRITE a_part.txt=from-a");
    attempt(&f, "login-b", "WRITE b_part.txt=from-b");
    attempt(&f, "login-c", "say hi");
    let names: Vec<String> = ["login-a", "login-b", "login-c"].map(String::from).into();
    let opts = combining(
        &f,
        "SH git checkout -q by/login-a -- a_part.txt; git show by/login-b:b_part.txt > b_part.txt; cat a_part.txt b_part.txt > both.txt",
    );
    let report = f
        .yard
        .combine(&names, Some("keep b's names"), &opts)
        .unwrap();
    assert!(report.done, "{report:?}");
    assert_eq!(report.branch.name, "login-combined");
    assert_eq!(report.branch.prompt, "WRITE a_part.txt=from-a");
    // The attempts' check became the result's.
    assert_eq!(report.check, AttemptCheck::Passed);
    // The one that changed nothing gave nothing.
    assert_eq!(report.from, ["login-a", "login-b"]);
    let branch = f.yard.branch("login-combined").unwrap();
    let diff = branch.diff().unwrap();
    for file in ["a_part.txt", "b_part.txt", "both.txt"] {
        assert!(diff.contains(file), "{file} is not in {diff}");
    }
    let asked = &prompts(&f, "login-combined")[0];
    for said in [
        "+from-a",
        "+from-b",
        "keep b's names",
        "check failed",
        "test -f both.txt",
    ] {
        assert!(asked.contains(said), "{said:?} is not in {asked}");
    }
    assert!(!asked.contains("login-c") && !asked.contains("check's output"));
    assert_eq!(
        f.yard.branch("login-a").unwrap().info().status,
        BranchStatus::Ready
    );
}

#[test]
fn a_combination_whose_check_fails_gets_turns_to_fix_it_and_then_says_so() {
    let f = Fixture::new();
    attempt(&f, "a", "WRITE a_part.txt=from a");
    attempt(&f, "b", "WRITE b_part.txt=from b");
    let names: Vec<String> = ["a", "b"].map(String::from).into();
    let report = f
        .yard
        .combine(&names, None, &combining(&f, "WRITE a_part.txt=only a"))
        .unwrap();
    assert!(!report.done);
    assert!(matches!(report.check, AttemptCheck::Failed { .. }));
    let prompts = prompts(&f, &report.branch.name);
    assert_eq!(prompts.len(), 3);
    assert!(
        prompts[1].contains("`test -f both.txt` failed"),
        "{prompts:?}"
    );
}

#[test]
fn combining_refuses_what_it_cannot_combine() {
    let f = Fixture::new();
    attempt(&f, "a", "WRITE a_part.txt=from a");
    attempt(&f, "idle", "say hi");
    let opts = combining(&f, "x");
    let refused = |names: [&str; 2]| match f.yard.combine(&names.map(String::from), None, &opts) {
        Err(Error::Unsupported(why)) => why,
        other => panic!("{other:?}"),
    };
    assert!(refused(["a", "idle"]).contains("at least two attempts"));
    fs::write(f.root.join("new.txt"), "x").unwrap();
    f.git(&["add", "."]);
    f.git(&["commit", "-q", "-m", "later"]);
    attempt(&f, "later", "WRITE b_part.txt=from b");
    assert!(refused(["a", "later"]).contains("different commits"));
}

//! A whole `by split`, cut off anywhere in it: the plan, the pieces at once
//! (one is stopped by a limit with work behind, another waits for it), the
//! joins, and the lead's turn that finishes what was cut off. Wherever it
//! stopped, the same command again must end with the change that a run
//! without a fault makes.

use super::*;

const PLAN: &str = r#"```json
{"pieces": [
  {"name": "api", "prompt": "LIMIT WRITE api.txt=half"},
  {"name": "page", "prompt": "SH grep -q whole api.txt && echo page > page.txt",
   "depends_on": ["api"]},
  {"name": "help", "prompt": "WRITE help.txt=help"},
  {"name": "tips", "prompt": "SH grep -q help help.txt && echo tips > tips.txt",
   "depends_on": ["help"]}]}
```"#;

/// What the split must end with, whatever stopped it.
const MADE: [(&str, &str); 5] = [
    ("api.txt", "whole"),
    ("help.txt", "help"),
    ("kept.txt", "kept"),
    ("page.txt", "page"),
    ("tips.txt", "tips"),
];

/// The lead's finishing turn: the pieces it is told of, and no others.
const FINISH: &str = r#"
told() { printf '%s' "$FAKE_ACP_ASKED" | grep -qx "[#][#][#] $1"; }
told api && echo whole > api.txt
told page && grep -q whole api.txt && echo page > page.txt
told help && echo help > help.txt
told tips && grep -q help help.txt && echo tips > tips.txt
"#;

fn trial() -> Trial {
    let trial = Trial::new();
    let reply = format!("REPLY_FILE {}", trial.path("plan.txt").display());
    let finish = format!("SH sh {}", trial.path("finish.sh").display());
    for (name, text) in [
        ("plan.txt", PLAN),
        ("plan", &reply),
        ("finish.sh", FINISH),
        ("finish", &finish),
    ] {
        std::fs::write(trial.path(name), text).unwrap();
    }
    trial
}

/// What `by split`, and `by split resume` after it, run.
pub(super) fn run(yard: &Yard, agent: &Path) -> Result<crate::SplitReport, Error> {
    let beside = agent.parent().unwrap();
    let says = |var: &str, file: &str| format!("{var}={}", beside.join(file).display());
    let options = TaskOptions {
        command: Some(vec![
            "env".into(),
            says("FAKE_ACP_SPLIT_PLAN", "plan"),
            says("FAKE_ACP_SPLIT_FINISH", "finish"),
            agent.display().to_string(),
        ]),
        delegation_server: Some(vec![agent.display().to_string()]),
        ..options(agent)
    };
    let check = "grep -q whole api.txt && cat help.txt page.txt tips.txt";
    let spec = crate::SplitSpec {
        check: Some(vec!["sh".into(), "-c".into(), check.into()]),
        ..crate::SplitSpec::new(NAME, "Three files")
    };
    yard.plan_split(spec, &options)?;
    yard.run_split(NAME, &options)
}

/// What of `report` says why a split is not done.
fn unfinished(report: &crate::SplitReport) -> String {
    let pieces: Vec<String> = report
        .pieces
        .iter()
        .map(|p| {
            format!(
                "{} is {:?} (joined: {}, taken over: {}, stopped: {:?}, note: {:?})",
                p.name, p.status, p.joined, p.taken_over, p.stopped, p.note
            )
        })
        .collect();
    format!(
        "{}; the lead is {:?} after {} turns, {} of them now; check: {:?}",
        pieces.join("; "),
        report.lead.status,
        report.lead.turns,
        report.finishing_turns,
        report.check
    )
}

fn judge(trial: &Trial) -> Result<(), String> {
    let yard = trial.yard()?;
    let left = yard.recover().map_err(|e| format!("recover: {e}"))?;
    check(left.is_empty(), || format!("recovered twice: {left:?}"))?;
    check(trial.started_here() == 0, || "recovery ran a turn".into())?;
    agrees(&yard)?;
    let report = run(&yard, &trial.path("agent")).map_err(|e| format!("again: {e}"))?;
    let of = |p: &crate::SplitPieceReport| {
        let info = yard.branch(&p.branch).map(|b| b.info().clone());
        info.map(|info| (info.git_branch, info.candidate.is_some()))
            .map_err(|e| format!("inspect {}: {e}", p.name))
    };
    check(report.done, || format!("not done: {}", unfinished(&report)))?;
    yard.merge(NAME, "main")
        .map_err(|e| format!("merge: {e}"))?;
    for piece in &report.pieces {
        // The lead did what an agent did not, and nothing that an agent did.
        let (git_branch, wrote) = of(piece)?;
        check(piece.joined || (piece.taken_over && !wrote), || {
            format!("{} is out: {}", piece.name, unfinished(&report))
        })?;
        if wrote {
            let main = trial.git(&["log", "--format=%H", "main"]);
            let head = trial.git(&["rev-parse", &git_branch]);
            check(main.lines().any(|c| c == head), || {
                format!("{} is not in main: {}", piece.name, unfinished(&report))
            })?;
        }
    }
    let made = trial.git(&["ls-tree", "-r", "--name-only", "main"]);
    let paths: Vec<&str> = MADE.iter().map(|(path, _)| *path).collect();
    check(made.lines().eq(paths), || format!("main holds {made:?}"))?;
    for (path, text) in MADE {
        let holds = trial.git(&["show", &format!("main:{path}")]);
        check(holds == text, || format!("{path} is {holds:?}"))?;
    }
    let behind = trial.git(&["status", "--porcelain", "--untracked-files=no"]);
    check(behind.is_empty(), || format!("main's folder: {behind}"))?;
    trial.git(&["fsck", "--no-dangling"]);
    agrees(&yard)
}

/// One in so many of a split's points is tried: there are hundreds, and
/// each trial runs up to six agents. `BY_SWEEP_EVERY=1` tries them all, and
/// `BY_SWEEP_AT=137` that one.
const EVERY: usize = 13;

/// [`sweep`] of `fault` over a split, at its `first` point and each `every`
/// after it. At least `least` must fire.
fn cut_off(
    what: &str,
    (first, every, least): (usize, usize, usize),
    fault: impl Fn(usize) -> Fault + Sync,
) {
    let set = |name: &str| std::env::var(name).ok().map(|n| n.parse().unwrap());
    let every = set("BY_SWEEP_EVERY").unwrap_or(every);
    let (first, every, least) = match set("BY_SWEEP_AT") {
        Some(at) => (at, 1_000_000, 1),
        None => (first.min(every), every, least),
    };
    sweep(&format!("Split, {what}"), least, |n| {
        let trial = trial();
        let at = first + (n - 1) * every;
        let status = trial.act(Act::Split, Some(fault(at)));
        if let Err(why) = trial.faultless(status) {
            return (true, Err(format!("at {at}: {why}")));
        }
        let judged = judge(&trial).map_err(|why| format!("at {at}: {why} (child: {status})"));
        (trial.fired(), judged)
    });
}

#[test]
fn a_split_survives_a_crash_before_its_commits() {
    cut_off("before", (1, EVERY, 18), |n| Fault::Commit("before", n));
}

#[test]
fn a_split_survives_a_crash_after_its_commits() {
    cut_off("after", (7, EVERY, 18), |n| Fault::Commit("after", n));
}

#[test]
fn a_split_survives_one_failed_commit() {
    cut_off("fail", (4, EVERY, 18), |n| Fault::Commit("fail", n));
}

/// Fewer points: an agent whose end cannot be written keeps its lease until
/// it expires, half a minute later, and the split ends with that error then.
#[test]
fn a_split_survives_a_store_that_stops_taking_writes() {
    cut_off("fail-from", (10, 4 * EVERY, 4), |n| {
        Fault::Commit("fail-from", n)
    });
}

#[test]
fn a_split_survives_a_crash_before_its_git_calls() {
    cut_off("before git", (2, EVERY, 18), |n| Fault::Git("before", n));
}

#[test]
fn a_split_survives_a_crash_after_its_git_calls() {
    cut_off("after git", (8, EVERY, 18), |n| Fault::Git("after", n));
}

#[test]
fn a_split_survives_one_failed_git_call() {
    cut_off("fail git", (5, EVERY, 18), |n| Fault::Git("fail", n));
}

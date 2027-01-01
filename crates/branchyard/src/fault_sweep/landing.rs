//! Four pieces that are ready at once, landed by an engine that a fault
//! strikes at one of its steps: their merge, the check that one of them
//! breaks, the search for that one, the turn that fixes it, its own landing,
//! and the wake of the lead that waits for them. Wherever it struck, the
//! lead's branch passes the check, and whoever looks at the lead next ends
//! with what a run without a fault makes: each piece in once, no turn sent to
//! one that was not at fault, and none left to the lead, unless the fault was
//! a write or a git call that failed.
//!
//! There are hundreds of such steps, so a run tries one in [`EVERY`] of them
//! ([`sweep_some`]).

use super::*;
use crate::state::{Ending, Record};
use crate::wake::Parked;
use crate::Spawn;

/// The pieces, what each writes to its file, and so which one breaks the
/// check they were all given.
const PIECES: [(&str, &str); 4] = [
    ("ant", "good"),
    ("bee", "good"),
    ("cat", "bad"),
    ("dog", "good"),
];
const AT_FAULT: &str = "cat";
const FIX: &str = "SH echo good > cat.txt";
const CHECK: &str = "! grep -l bad *.txt";

/// The lead's branch.
const LEAD: &str = "by/swept";

/// The options of the lead and its pieces. The turn that the engine sends a
/// piece whose work cannot land fixes the one at fault.
fn options(agent: &Path) -> TaskOptions {
    let fix = agent.with_file_name("fix");
    TaskOptions {
        command: Some(vec![
            "env".into(),
            format!("FAKE_ACP_LAND={}", fix.display()),
            agent.display().to_string(),
        ]),
        delegation: Some(crate::Envelope::default()),
        delegation_server: Some(vec![agent.display().to_string()]),
        ..super::options(agent)
    }
}

/// How the pieces are to land.
#[derive(Clone, Copy, PartialEq)]
enum Way {
    /// Each has a check of its own, and their lead waits for them.
    Own,
    /// They share their lead's check.
    Shared,
    /// Their lead does not wait, so nothing wakes it.
    Idle,
}

/// The file beside the agent whose presence says so.
fn marks(way: Way) -> Option<&'static str> {
    match way {
        Way::Own => None,
        Way::Shared => Some("shared"),
        Way::Idle => Some("idle"),
    }
}

/// Every piece ready to land, and none looked at yet: as the lead's turn
/// leaves them when it ends after they do.
pub(super) fn pieces(yard: &Yard, agent: &Path) -> Result<(), Error> {
    let marked = |way| marks(way).is_some_and(|mark| agent.with_file_name(mark).exists());
    let check = Some(vec!["sh".into(), "-c".into(), CHECK.into()]);
    let (theirs, own) = match marked(Way::Shared) {
        true => (check, None),
        false => (None, check),
    };
    std::fs::write(agent.with_file_name("fix"), FIX)?;
    let options = options(agent);
    let lead = yard
        .task("say hi")
        .options(TaskOptions {
            check: theirs,
            ..options.clone()
        })
        .name(NAME)
        .run()?;
    let delegate = lead.delegate(options)?;
    for (name, text) in PIECES {
        delegate.spawn(Spawn {
            prompt: format!("WRITE {name}.txt={text}"),
            name: Some(name.into()),
            check: own.clone(),
            ..Spawn::default()
        })?;
    }
    lead.wait_subtree()?;
    for (name, _) in PIECES {
        change(yard, name, |record| {
            record.grant = record.grant.take().map(|grant| crate::delegation::Grant {
                land: true,
                ..grant
            });
        })?;
    }
    if marked(Way::Idle) {
        return Ok(());
    }
    change(yard, NAME, |record| {
        record.parked = Some(Parked {
            since_ms: branchyard_support::time::now_ms(),
            ended: record.info.status.clone(),
            on: PIECES.map(|(name, _)| name.to_owned()).into(),
            budget: Default::default(),
        });
        record.info.status = BranchStatus::WaitingOnChildren;
    })
}

fn change(yard: &Yard, name: &str, change: impl FnOnce(&mut Record)) -> Result<(), Error> {
    let (mut record, lease) = crate::ops::hold(yard, name)?;
    let was = record.info.status.clone();
    change(&mut record);
    lease.finish(&Ending::changed(&record, &was))
}

/// Land them, and see the lead's next turn through.
pub(super) fn land(yard: &Yard, agent: &Path) -> Result<(), Error> {
    yard.wake(NAME, &options(agent))?;
    wait(yard)
}

/// Until neither the lead nor a piece runs.
fn wait(yard: &Yard) -> Result<(), Error> {
    yard.branch(NAME)?.wait_subtree().map(|_| ())
}

fn trial(way: Way) -> Trial {
    let trial = Trial::new();
    if let Some(mark) = marks(way) {
        std::fs::write(trial.path(mark), "").unwrap();
    }
    assert!(trial.act(Act::Pieces, None).success(), "the turns before");
    trial.forget_git();
    trial
}

/// The check the pieces were given passes on the lead's branch as it is.
fn passes(trial: &Trial) -> Result<(), String> {
    let paths = trial.git(&["ls-tree", "-r", "--name-only", LEAD]);
    for path in paths.lines() {
        let text = trial.git(&["show", &format!("{LEAD}:{path}")]);
        check(!text.contains("bad"), || {
            format!("{path} is {text:?} in the lead's branch")
        })?;
    }
    Ok(())
}

/// What is done about `name`: a turn that was cut off, or whose work could
/// not be committed, runs again. A piece that the engine `left` to its lead is
/// the lead's to integrate in its next turn, after a turn of the piece's own if
/// its check fails.
fn go_on(yard: &Yard, name: &str, left: bool, agent: &Path) -> Result<(), Error> {
    let branch = yard.branch(name)?;
    let status = &branch.info().status;
    let again = match name == NAME {
        true => "say hi",
        false => FIX,
    };
    let prompt = branch.retry_prompt().ok();
    if let Some(prompt) = prompt.or_else(|| unsaved(status).then(|| again.to_owned())) {
        branch.send(&prompt, options(agent))?;
        return wait(yard);
    }
    if !left || matches!(status, BranchStatus::Merged { .. }) {
        return Ok(());
    }
    let lead = yard.branch(NAME)?;
    let delegate = lead.delegate(options(agent))?;
    if let Err(Error::CheckFailed { .. }) = delegate.integrate(name) {
        branch.send(FIX, options(agent))?;
        delegate.integrate(name)?;
    }
    lead.send("say hi", options(agent))?;
    wait(yard)
}

/// What struck a landing.
#[derive(Clone, Copy, PartialEq)]
enum Struck {
    /// Its engine stopped, or another one landed the pieces beside it.
    Engine,
    /// A write or a git call failed, and the engine went on.
    Failure,
    /// A person made a commit to the lead's branch.
    ByHand,
    /// A person made a commit to a piece's branch.
    ByHandToAPiece,
}

/// What the module's documentation says, or what is wrong.
fn judge(trial: &Trial, way: Way, by: Struck) -> Result<(), String> {
    let yard = trial.yard()?;
    let left = yard.recover().map_err(|e| format!("recover: {e}"))?;
    check(left.is_empty(), || format!("recovered twice: {left:?}"))?;
    check(trial.started_here() == 0, || "recovery ran a turn".into())?;
    let agent = trial.path("agent");
    let look = |name: &str| -> Result<_, String> {
        let record = yard.store().read(name);
        record.map_err(|e| format!("inspect {name}: {e}"))
    };
    let mut ways = Vec::new();
    for _ in 0..=crate::LAND_FIXES {
        passes(trial)?;
        agrees(&yard)?;
        for name in PIECES.map(|(name, _)| name).into_iter().chain([NAME]) {
            let landing = look(name)?.landing;
            let left = landing.as_ref().is_some_and(|landing| landing.left);
            ways.push(format!(
                "{name}: {:?}, {landing:?}",
                look(name)?.info.status
            ));
            check(!left || by == Struck::Failure, || {
                format!("{name} was left to its lead; {ways:#?}")
            })?;
            go_on(&yard, name, left, &agent)
                .map_err(|e| format!("no way on for {name}: {e}; {ways:#?}"))?;
        }
        land(&yard, &agent).map_err(|e| format!("land again: {e}; {ways:#?}"))?;
    }
    passes(trial)?;
    agrees(&yard)?;
    for (name, _) in PIECES {
        let record = look(name)?;
        let landing = record.landing.clone().unwrap_or_default();
        let told = || format!("{name} is {:?}, {landing:?}; {ways:#?}", record.info.status);
        let merged =
            matches!(&record.info.status, BranchStatus::Merged { target, .. } if target == LEAD);
        check(merged, || format!("not in: {}", told()))?;
        let turns = record.info.turns;
        let wanted = match name == AT_FAULT {
            true => (2..=2 + crate::LAND_FIXES).contains(&turns),
            false => turns == 1 && landing.fixes == 0,
        };
        check(wanted, || format!("ran {turns} turns: {}", told()))?;
        let text = trial.git(&["show", &format!("{LEAD}:{name}.txt")]);
        check(text == "good", || format!("{name}.txt is {text:?}"))?;
    }
    let commits = trial.git(&[
        "log",
        "--format=%H",
        "--first-parent",
        &format!("main..{LEAD}"),
    ]);
    let commits = commits.lines().count();
    let more = match by {
        Struck::Engine | Struck::Failure => 0..=0,
        Struck::ByHand => 1..=1,
        // One that came too late for the merge of the piece lands by itself.
        Struck::ByHandToAPiece => 0..=1,
    };
    let whole = more.map(|more| PIECES.len() + more).any(|n| n == commits);
    check(whole, || {
        format!("{commits} commits on the lead's branch; {ways:#?}")
    })?;
    // The lead has all of it, in its folder and as its candidate, and went on
    // with it in a turn it was woken for, unless its log says why that did not
    // start.
    let lead = look(NAME)?.info;
    let candidate = lead.candidate.map(|c| c.commit).unwrap_or_default();
    let since = trial.git(&["rev-list", &format!("{candidate}..{LEAD}")]);
    let whole = since.is_empty();
    let log = yard.branch(NAME).and_then(|branch| branch.events());
    let refused = log.map_err(|e| format!("events: {e}"))?.iter().any(|event| {
        matches!(&event.activity, Activity::Warning(why) if why.contains("could not start"))
    });
    let turns = match (way, by) {
        (Way::Idle, Struck::Failure) => 1..=4,
        (Way::Idle, _) => 1..=1,
        _ => 2 - u32::from(refused)..=4,
    };
    let whole = whole && lead.status == BranchStatus::Ready && turns.contains(&lead.turns);
    check(whole, || {
        let (status, turns) = (&lead.status, lead.turns);
        format!("the lead is {status:?} after {turns} turns, without {since:?}; {ways:#?}")
    })?;
    let folder = lead.worktree.display().to_string();
    let behind = trial.git(&["-C", &folder, "status", "--porcelain"]);
    check(behind.is_empty(), || format!("the lead's folder: {behind}"))?;
    trial.git(&["fsck", "--no-dangling"]);
    Ok(())
}

/// A piece whose record cannot be read keeps no other back, and the engine
/// says which one it is.
#[test]
fn a_piece_that_cannot_be_read_keeps_no_other_from_landing() {
    let trial = trial(Way::Own);
    let yard = trial.yard().unwrap();
    let db = rusqlite::Connection::open(trial.root().join(".branchyard/state.db")).unwrap();
    db.execute("UPDATE branches SET record = '{' WHERE name = 'ant'", [])
        .unwrap();
    let land = || crate::land::settle(&yard, NAME, None);
    let ((), survived) = branchyard_support::collect_failures(land);

    let said: Vec<&str> = survived.iter().map(|f| f.context.as_str()).collect();
    assert!(said.contains(&"read ant to land it"), "{survived:?}");
    for name in ["bee", "dog"] {
        let status = yard.store().read(name).unwrap().info.status;
        assert!(matches!(status, BranchStatus::Merged { .. }), "{status:?}");
    }
}

/// What a pass of the landing found of a piece, such as its reviewer's
/// verdict, says nothing of a commit that reached the piece since, and a
/// person may have discarded it: that pass lands neither it nor those that go
/// with it.
#[test]
fn a_piece_that_changed_since_it_was_read_is_not_landed_as_it_was() {
    let trial = trial(Way::Shared);
    let yard = trial.yard().unwrap();
    let read = |name: &str| crate::candidate::current(&yard, name).unwrap();
    let held = |read: &[&Record]| {
        let held = crate::integrate::Group::as_read(&yard, read, LEAD).unwrap();
        held.map(|group| group.len())
    };

    let (ant, bee) = (read("ant"), read("bee"));
    assert_eq!(held(&[&ant, &bee]), Some(2));
    let mine = trial.commit_by_hand("by/ant");
    assert_eq!(held(&[&ant, &bee]), None);
    let ant = read("ant");
    assert_eq!(ant.info.candidate.as_ref().unwrap().commit, mine);
    assert_eq!(held(&[&ant, &bee]), Some(2));
    let base = trial.git(&["rev-parse", "main"]);
    trial.git(&["update-ref", "refs/heads/by/ant", &base]);
    assert_eq!(held(&[&ant, &bee]), None, "it has nothing to land now");

    let (cat, dog) = (read("cat"), read("dog"));
    assert_eq!(held(&[&cat, &dog]), Some(2));
    yard.discard("dog", "not needed").unwrap();
    assert_eq!(held(&[&cat, &dog]), None, "nobody wants it any more");
}

/// One in so many points is tried.
const EVERY: usize = 13;

/// The faults to survive at the `first` step and each [`EVERY`] after it.
fn survives(way: Way, by: Struck, first: usize, fault: impl Fn(usize) -> Fault + Sync) {
    let what = format!("Landing, {:?}", fault(0));
    sweep_some(&what, (first, EVERY, 5), |at| {
        struck(&trial(way), Act::Land, fault(at), |trial| {
            judge(trial, way, by)
        })
    });
}

#[test]
fn a_landing_survives_a_crash_before_its_commits() {
    survives(Way::Own, Struck::Engine, 1, |n| Fault::Commit("before", n));
}

#[test]
fn a_landing_survives_a_crash_after_its_commits() {
    survives(Way::Own, Struck::Engine, 3, |n| Fault::Commit("after", n));
}

#[test]
fn a_landing_survives_one_failed_commit() {
    survives(Way::Own, Struck::Failure, 5, |n| Fault::Commit("fail", n));
}

#[test]
fn a_landing_survives_a_crash_before_its_git_calls() {
    survives(Way::Own, Struck::Engine, 2, |n| Fault::Git("before", n));
}

#[test]
fn a_landing_survives_a_crash_after_its_git_calls() {
    survives(Way::Own, Struck::Engine, 4, |n| Fault::Git("after", n));
}

#[test]
fn a_landing_survives_one_failed_git_call() {
    survives(Way::Own, Struck::Failure, 6, |n| Fault::Git("fail", n));
}

#[test]
fn a_landing_of_pieces_that_share_a_check_survives_a_crash() {
    survives(Way::Shared, Struck::Engine, 7, |n| Fault::Git("after", n));
}

#[test]
fn a_landing_in_an_idle_lead_survives_a_crash() {
    survives(Way::Idle, Struck::Engine, 6, |n| Fault::Commit("before", n));
}

/// Whoever waits for a lead lands its pieces, so two engines may start at
/// once: the first is held at one of its steps while the second does all
/// that it can.
fn beside_another(first: usize, fault: impl Fn(usize) -> Fault + Sync) {
    let what = format!("Two landings, one held at {:?}", fault(0));
    sweep_some(&what, (first, EVERY, 5), |at| {
        let trial = trial(Way::Own);
        let Some(held) = trial.held(Act::Land, fault(at)) else {
            return (false, Ok(()));
        };
        let (one, two, done) = trial.beside(held, Act::Land);
        let judged = judge(&trial, Way::Own, Struck::Engine)
            .map_err(|why| format!("{why} (first: {one}, second: {two}, held out: {done})"));
        (true, judged)
    });
}

#[test]
fn two_engines_land_each_piece_once_whatever_was_written() {
    beside_another(4, |n| Fault::Commit("pause", n));
}

#[test]
fn two_engines_land_each_piece_once_whatever_was_read() {
    beside_another(3, |n| Fault::Commit("pause-read", n));
}

#[test]
fn two_engines_land_each_piece_once_whatever_git_did() {
    beside_another(1, |n| Fault::Git("pause", n));
}

/// A person commits to `branch` while a landing is held at one of its `git`
/// calls. In the end the lead's branch has that commit.
fn beside_a_person(way: Way, branch: &str, by: Struck, first: usize) {
    let what = format!("A landing held for a commit to {branch}");
    sweep_some(&what, (first, EVERY, 5), |at| {
        let trial = trial(way);
        let Some(held) = trial.held(Act::Land, Fault::Git("pause", at)) else {
            return (false, Ok(()));
        };
        let mine = trial.commit_by_hand(branch);
        let ended = trial.let_go(held);
        let judged = judge(&trial, way, by).and_then(|()| {
            let log = trial.git(&["rev-list", LEAD]);
            check(log.lines().any(|commit| commit == mine), || {
                "the commit made during the landing is not in".into()
            })
        });
        (
            true,
            judged.map_err(|why| format!("{why} (landing: {ended})")),
        )
    });
}

/// The branch that the pieces land in may be checked out by a person, or by
/// the lead's own agent, who commits to it.
#[test]
fn a_commit_to_the_leads_branch_during_a_landing_is_never_lost() {
    beside_a_person(Way::Own, LEAD, Struck::ByHand, 5);
}

/// It lands with the piece, or after it.
#[test]
fn a_commit_to_a_piece_during_its_landing_is_never_left_out() {
    beside_a_person(Way::Shared, "by/ant", Struck::ByHandToAPiece, 8);
}

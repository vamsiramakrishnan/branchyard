//! `by split`: one task divided among several agents and joined into one
//! change; `by split resume`. And `by combine`: several attempts made into
//! one answer. Both run in the SDK ([`branchyard::Yard::plan_split`],
//! [`branchyard::Yard::run_split`], [`branchyard::Yard::combine`]); local
//! mode only. See docs/split.md and docs/fleet.md.

use std::path::PathBuf;

use branchyard::{
    AttemptCheck, BranchStatus, SplitPieceReport, SplitReport, SplitSpec, TaskOptions, Yard,
};
use serde_json::{json, Value};

use crate::args::{CombineArgs, Permissions, SplitAction, SplitArgs, TaskArgs};
use crate::commands::{self, print, Env, Failure, Outcome, Target};
use crate::errors::Report;
use crate::render::{self, Cell, Column, Style, Tone};

fn local_only(target: &Target, what: &str) -> Result<(), Failure> {
    match target {
        Target::Local => Ok(()),
        Target::Remote(_) => Err(
            Report::usage(format!("by {what} runs on this machine only"))
                .next("run it on the server's host, without --remote")
                .into(),
        ),
    }
}

pub fn main(
    env: &Env,
    target: &Target,
    action: Option<&SplitAction>,
    args: &SplitArgs,
    json: bool,
) -> Outcome {
    local_only(target, "split")?;
    match action {
        None => {
            let task = args.prompt.clone().unwrap_or_default();
            split(
                env,
                args,
                &task,
                None,
                args.task.permissions == Permissions::Yes,
                json,
            )
        }
        Some(action) => resume(env, action, json),
    }
}

/// The options of the branches a split or a combination starts.
fn options_for(
    env: &Env,
    yard: &Yard,
    live: &commands::Live,
    task: &TaskArgs,
) -> Result<TaskOptions, Failure> {
    Ok(TaskOptions {
        workspace: commands::workspace(env, yard)?,
        repository_skills: crate::skills_cmd::gate(yard.root()),
        user_skills: crate::skills_cmd::user_skills_for_new_branch(),
        ..live.options(task)?
    })
}

/// Plan the split (unless it is planned), show it, ask (unless `yes`), and
/// do it.
fn split(
    env: &Env,
    args: &SplitArgs,
    prompt: &str,
    recorded: Option<SplitSpec>,
    yes: bool,
    json: bool,
) -> Outcome {
    let task: &TaskArgs = &args.task;
    let helpers = args
        .helpers
        .as_ref()
        .map(|list| list.0.clone())
        .unwrap_or_default();
    let lead = commands::run_harness(task);
    let mut harnesses = vec![lead.clone()];
    harnesses.extend(helpers.iter().filter(|h| **h != lead).cloned());
    commands::admit(env, task, &harnesses, task.harness.is_none(), json)?;
    let yard = commands::open()?;
    let spec = match recorded {
        Some(spec) => spec,
        None => SplitSpec {
            hints: args.pieces_given.clone(),
            max_pieces: args.max_pieces.unwrap_or_else(|| {
                let given = u32::try_from(args.pieces_given.len()).unwrap_or(u32::MAX);
                branchyard::SPLIT_DEFAULT_PIECES.max(given)
            }),
            helpers,
            check: task.check.clone(),
            launch: launch(),
            ..SplitSpec::new(yard.split_name(task.name.as_deref(), prompt)?, prompt)
        },
    };
    let live = commands::Live::start_to(env, task, true, json, None);
    let options = options_for(env, &yard, &live, task)?;
    if spec.plan.is_none() {
        eprintln!(
            "by: split {}: {} reads the code and plans the pieces (read-only)",
            spec.name, lead
        );
    }
    let planned = yard.plan_split(spec, &options);
    if planned.is_err() {
        live.console.finish();
    }
    let spec = planned?;
    if !spec.started {
        // Activity goes to standard error with --json, and so does this.
        let text = plan_text(&spec, &lead, env.style());
        match json {
            true => eprint!("{text}"),
            false => print(&text)?,
        }
        let count = spec.plan.as_ref().map_or(0, |p| p.pieces.len());
        let question = match count {
            1 => "Start it?".to_owned(),
            n => format!("Start these {n} pieces?"),
        };
        if !yes && !crate::attempts::confirm(env, &question) {
            live.console.finish();
            return not_started(&spec, json);
        }
    }
    let result = yard.run_split(&spec.name, &options);
    live.console.finish();
    finish(&result?, env.style(), json)
}

/// What `by split resume` needs: this command line and where it ran.
fn launch() -> Value {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let cwd = std::env::current_dir().unwrap_or_default();
    json!({ "argv": argv, "cwd": cwd })
}

/// Go on with a split, with the command line that started it, from where it
/// ran, and with the limits that are raised now.
fn resume(env: &Env, action: &SplitAction, json: bool) -> Outcome {
    let SplitAction::Resume {
        name,
        yes,
        budget_usd,
        max_turns,
    } = action;
    let yard = commands::open()?;
    let spec = yard.split(name)?;
    let unusable = |why: String| -> Failure {
        Report::new(
            "state",
            format!("split {name}'s recorded command line {why}"),
        )
        .next(format!("by send {name} \"<what is left to do>\""))
        .into()
    };
    let argv: Vec<String> = serde_json::from_value(spec.launch["argv"].clone())
        .map_err(|e| unusable(format!("is not usable: {e}")))?;
    let cwd = spec.launch["cwd"]
        .as_str()
        .map_or_else(|| yard.root().to_path_buf(), PathBuf::from);
    let cli = crate::args::parse_from(std::iter::once("by".to_owned()).chain(argv))
        .map_err(|e| unusable(format!("does not parse: {e}")))?;
    let Some(command) = cli.command else {
        return Err(unusable("has no command".into()));
    };
    std::env::set_current_dir(&cwd).map_err(|e| {
        Report::new(
            "io",
            format!(
                "split {name} ran in {}: {}",
                cwd.display(),
                crate::errors::plain_io(&e)
            ),
        )
    })?;
    let vars = |var: &str| std::env::var(var).ok();
    let (_, mut command) = crate::defaults::apply(&cwd, &vars, cli.globals, command)
        .map_err(|why| crate::errors::config(&why))?;
    crate::defaults::settle(&cwd, &vars, &mut command).map_err(Report::usage)?;
    let crate::args::Command::Split {
        action: None,
        split: mut args,
        ..
    } = command
    else {
        return Err(unusable("is not a by split".into()));
    };
    args.task.budget_usd = budget_usd.or(args.task.budget_usd);
    args.task.max_turns = max_turns.or(args.task.max_turns);
    let yes = *yes || args.task.permissions == Permissions::Yes;
    let prompt = spec.task.clone();
    split(env, &args, &prompt, Some(spec), yes, json)
}

/// The plan as a person reads it before the pieces start.
fn plan_text(spec: &SplitSpec, lead: &str, style: Style) -> String {
    let Some(plan) = &spec.plan else {
        return String::new();
    };
    let count = plan.pieces.len();
    let mut text = format!(
        "\n{}: {count} piece{}\n",
        style.paint(Tone::Bold, &spec.name),
        if count == 1 { "" } else { "s" }
    );
    for piece in &plan.pieces {
        let harness = spec.harness_of(piece).unwrap_or_else(|| lead.to_owned());
        text.push_str(&format!(
            "\n  {}  {harness}\n",
            style.paint(Tone::Cyan, &piece.name)
        ));
        let first = piece.prompt.trim().lines().next().unwrap_or_default();
        text.push_str(&format!("    {}\n", render::truncate(first, 160)));
        if !piece.owns.is_empty() {
            text.push_str(&format!("    changes  {}\n", piece.owns.join(", ")));
        }
        if !piece.depends_on.is_empty() {
            text.push_str(&format!("    after    {}\n", piece.depends_on.join(", ")));
        }
    }
    if count == 1 && spec.max_pieces > 1 {
        text.push_str(&format!(
            "\n{lead} sees nothing to split here, so one agent does the job. Know better? Name \
             the pieces with --piece.\n"
        ));
    }
    text.push('\n');
    text
}

/// The plan is recorded and nobody said to start it.
fn not_started(spec: &SplitSpec, json: bool) -> Outcome {
    if json {
        return print(&crate::json::text(
            &json!({ "name": spec.name, "plan": spec.plan, "started": false }),
        ));
    }
    print(&format!(
        "Nothing started. The plan is kept.\nnext\n  by split resume {} --yes\n  by rm {}\n",
        spec.name, spec.name
    ))
}

/// One line about the check on the result.
fn check_line(check: &AttemptCheck) -> &'static str {
    match check {
        AttemptCheck::Passed | AttemptCheck::PassedAtMerge => "the check passes on the result",
        AttemptCheck::Failed { .. } => "the check fails on the result",
        AttemptCheck::TimedOut { .. } => "the check did not finish in time",
        AttemptCheck::Error { .. } => "the check could not run",
        AttemptCheck::None => "no check was given (--check)",
        AttemptCheck::NotRun => "the check has not run on the result",
        AttemptCheck::NoCandidate => "nothing changed",
    }
}

/// The last lines of a failed check, for the closing summary.
fn check_tail(check: &AttemptCheck) -> String {
    let output = match check {
        AttemptCheck::Failed { output_tail } | AttemptCheck::TimedOut { output_tail } => {
            output_tail
        }
        AttemptCheck::Error { message } => message,
        _ => return String::new(),
    };
    let lines: Vec<&str> = output.trim_end().lines().collect();
    lines[lines.len().saturating_sub(10)..]
        .iter()
        .map(|line| format!("  {}\n", render::truncate(line, 200)))
        .collect()
}

/// What to do with a branch that is ready, or is not.
fn next_lines(branch: &str, done: bool, resume: Option<String>) -> String {
    match (done, resume) {
        (true, _) => format!("next\n  by diff {branch}\n  by merge {branch}\n"),
        (false, resume) => format!(
            "next\n  by log {branch}\n{}  by send {branch} \"<what to fix>\"\n",
            resume.map(|r| format!("  {r}\n")).unwrap_or_default()
        ),
    }
}

/// How to go on with a split whose lead ended as `status`. What it spent and
/// how many turns it ran count on, so those limits have to be raised first.
fn go_on(name: &str, status: &BranchStatus) -> String {
    let more = match status {
        BranchStatus::BudgetExceeded { limit } if limit == "max_usd" => " --budget-usd <MORE>",
        BranchStatus::BudgetExceeded { limit } if limit == "max_turns" => " --max-turns <MORE>",
        _ => "",
    };
    format!("by split resume {name}{more}")
}

/// What became of a piece, for the closing table.
fn outcome(piece: &SplitPieceReport) -> (String, Tone) {
    let agent = piece
        .stopped
        .as_deref()
        .map(|why| format!("its agent {why}"));
    match (piece.taken_over, agent) {
        (true, Some(agent)) => (format!("finished by the lead: {agent}"), Tone::Green),
        (false, Some(agent)) => {
            let work = match piece.joined {
                true => "joined".to_owned(),
                false => format!("on by/{}", piece.branch),
            };
            let said = format!("not finished: {agent}; what it wrote is {work}");
            (said, Tone::Red)
        }
        (true, None) if !piece.joined => ("done by the lead".to_owned(), Tone::Green),
        _ if piece.joined => ("joined".to_owned(), Tone::Green),
        _ => match &piece.status {
            BranchStatus::NoChanges => ("changed nothing".to_owned(), Tone::Dim),
            BranchStatus::Ready => {
                let why = piece.note.as_deref().unwrap_or("it did not land");
                (format!("not joined: {why}"), Tone::Red)
            }
            status => (render::status_text(status).0, Tone::Red),
        },
    }
}

fn finish(report: &SplitReport, style: Style, json: bool) -> Outcome {
    let name = &report.lead.name;
    if json {
        print(&crate::json::text(
            &serde_json::to_value(report).unwrap_or_default(),
        ))?;
    } else {
        let column = |header, max| Column {
            header,
            max,
            right: false,
        };
        let rows: Vec<Vec<Cell>> = report
            .pieces
            .iter()
            .map(|piece| {
                let (said, tone) = outcome(piece);
                vec![
                    Cell::plain(piece.name.clone()),
                    Cell::plain(piece.harness.clone()),
                    Cell::toned(said, tone),
                ]
            })
            .collect();
        let table = render::table(
            &[
                column("PIECE", 40),
                column("HARNESS", 24),
                column("RESULT", 100),
            ],
            &rows,
            style,
        );
        let cost = report
            .cost_usd
            .map(|usd| format!(" ({} reported)", render::usd(usd)))
            .unwrap_or_default();
        let stopped = branchyard::operations::stop_text(&report.lead.status);
        let what = match (report.done, stopped) {
            (true, _) => "one change, ready to merge".to_owned(),
            (false, None) => "not finished".to_owned(),
            (false, Some(why)) => format!("not finished: the lead {why}"),
        };
        print(&format!(
            "\n{table}\n{name}: {what}; {}{cost}\n{}\n{}",
            check_line(&report.check),
            check_tail(&report.check),
            next_lines(name, report.done, Some(go_on(name, &report.lead.status)))
        ))?;
    }
    match report.done {
        true => Ok(()),
        false => Err(Failure::Reported),
    }
}

/// `by combine <fan|branches...>`.
pub fn combine(env: &Env, target: &Target, args: &CombineArgs) -> Outcome {
    local_only(target, "combine")?;
    let task: &TaskArgs = &args.task;
    commands::admit(
        env,
        task,
        &[commands::run_harness(task)],
        task.harness.is_none(),
        args.json,
    )?;
    let yard = commands::open()?;
    let names = crate::fleet_cmd::attempts_named(&yard, &args.targets);
    let live = commands::Live::start_to(env, task, false, args.json, None);
    let options = options_for(env, &yard, &live, task)?;
    eprintln!(
        "by: running the check of {}, then building one answer from them",
        names.join(", ")
    );
    let result = yard.combine(&names, args.note.as_deref(), &options);
    live.console.finish();
    let report = result?;
    let name = &report.branch.name;
    match args.json {
        true => print(&crate::json::text(
            &serde_json::to_value(&report).unwrap_or_default(),
        ))?,
        false => {
            let what = match report.done {
                true => "one change, ready to merge",
                false => "not finished",
            };
            print(&format!(
                "\n{name}: made from {}: {what}; {}\n{}\n{}",
                report.from.join(", "),
                check_line(&report.check),
                check_tail(&report.check),
                next_lines(name, report.done, None)
            ))?;
        }
    }
    match report.done {
        true => Ok(()),
        false => Err(Failure::Reported),
    }
}

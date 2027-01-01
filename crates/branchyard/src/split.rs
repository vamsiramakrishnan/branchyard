//! `by split`: one task, several agents at once, one change to merge.
//!
//! A lead branch plans the pieces in a read-only turn ([`plan`]). The
//! caller may show that plan before anything starts. [`run`] then gives
//! each piece its own branch, agent and files, lets the engine land each
//! one in the lead's branch as it gets ready (`crate::land`: a piece that
//! conflicts, or that changed files it does not own, is sent a turn to fix
//! it), and runs the split's check on the joined result. When the check
//! fails, or a piece could not be done or joined, the lead gets a turn to
//! finish the work, at most [`FIXES`] of them.
//!
//! An agent that stops before it finished (it reached its spending or time
//! limit, failed or was interrupted) leaves work behind. That is joined as
//! it is ([`join_left`]), and the lead is told to go on from it. The
//! pieces that waited for that one start once the lead has finished it
//! ([`release`]).
//!
//! The check belongs to the joined result, so the pieces are started
//! without it: half of a feature fails a whole test suite. The lead gets it
//! once they are joined, and `by merge` runs it again on the merge.
//!
//! Every step is recorded before the next one starts, in
//! `.branchyard/splits/<lead>/split.json` and the branches' own records, so
//! both calls go on from where an interrupted run stopped. See
//! `docs/split.md`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use branchyard_support::time::now_ms;
use serde::{Deserialize, Serialize};

use crate::compare::AttemptCheck;
use crate::{
    Branch, BranchInfo, BranchStatus, ChildBudget, DelegationPlan, DependencyRef, Envelope, Error,
    GraphEdit, SpawnSpec, TaskOptions, Yard,
};

/// Pieces a split plans at most, unless told otherwise.
pub const DEFAULT_PIECES: u32 = 4;
/// Most pieces a split may have.
pub const MAX_PIECES: u32 = 16;
/// Turns the lead gets to finish the joined work before the split stops and
/// says what is wrong.
pub const FIXES: u32 = 2;

/// How the prompt of a planning turn starts.
const PLAN_HEADER: &str = "<branchyard-split-plan>";
/// How the prompt of the turn after an unusable plan starts.
const REPLAN_HEADER: &str = "<branchyard-split-replan>";
/// How the prompt of a turn that finishes the joined work starts.
const FINISH_HEADER: &str = "<branchyard-split-finish>";
/// Part of the lead's budget kept for finishing the joined work.
const LEAD_SHARE: f64 = 0.2;
/// Characters of the task repeated in the brief every piece reads.
const TASK_SHOWN: usize = 6_000;
/// Characters of the brief a planner may write.
const BRIEF_MAX: usize = 6_000;
/// Bytes of the repository's file list a planner is shown.
const LAYOUT_SHOWN: usize = 12_000;
/// Characters of a failed check's output the lead is shown.
const OUTPUT_SHOWN: usize = 6_000;
/// Characters of an agent's last message the lead is shown.
const SAID_SHOWN: usize = 1_200;

/// One piece of a split: what one agent does.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SplitPiece {
    /// A short name; its branch is `<split>-<name>`.
    pub name: String,
    /// What this agent does.
    pub prompt: String,
    /// The harness that does it; the split's helpers take turns otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness: Option<String>,
    /// The files, directories and globs it may change.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub owns: Vec<String>,
    /// Pieces that must have landed before this one starts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub depends_on: Vec<String>,
}

/// The pieces of a split, and what all of them share.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SplitPlan {
    /// What every piece must agree on: names, signatures, formats.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub brief: Option<String>,
    /// The pieces, at least one.
    pub pieces: Vec<SplitPiece>,
}

/// A split as it is recorded: what was asked, the plan, and how far it got.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SplitSpec {
    /// The split's name, which is its lead branch's.
    pub name: String,
    /// What the person asked for.
    pub task: String,
    /// Pieces the person already has in mind, in their words.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hints: Vec<String>,
    /// Most pieces the plan may have.
    pub max_pieces: u32,
    /// The harnesses that share the pieces; empty is the lead's own.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub helpers: Vec<String>,
    /// The check the joined result must pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<Vec<String>>,
    /// What the caller needs to run it again, such as its command line.
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub launch: serde_json::Value,
    /// When it was asked for, in milliseconds since 1970.
    pub created_ms: u64,
    /// The pieces, once planned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<SplitPlan>,
    /// The plan was accepted and its pieces started.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub started: bool,
    /// Pieces the lead took over, because they could not be done or joined.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub taken_over: Vec<String>,
}

impl SplitSpec {
    /// A split of `task` named `name`, with the default limits.
    pub fn new(name: impl Into<String>, task: impl Into<String>) -> SplitSpec {
        SplitSpec {
            name: name.into(),
            task: task.into(),
            hints: Vec::new(),
            max_pieces: DEFAULT_PIECES,
            helpers: Vec::new(),
            check: None,
            launch: serde_json::Value::Null,
            created_ms: 0,
            plan: None,
            started: false,
            taken_over: Vec::new(),
        }
    }

    /// The branch of the piece named `piece`.
    pub fn branch_of(&self, piece: &str) -> String {
        format!("{}-{piece}", self.name)
    }

    /// The harness that does `piece`: its own, or the helpers in turn.
    /// `None` is the lead's.
    pub fn harness_of(&self, piece: &SplitPiece) -> Option<String> {
        if piece.harness.is_some() || self.helpers.is_empty() {
            return piece.harness.clone();
        }
        let index = self
            .plan
            .iter()
            .flat_map(|plan| plan.pieces.iter().filter(|p| p.harness.is_none()))
            .position(|p| p.name == piece.name)
            .unwrap_or(0);
        self.helpers.get(index % self.helpers.len()).cloned()
    }
}

/// What became of one piece.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SplitPieceReport {
    /// The piece's name.
    pub name: String,
    /// The branch it ran on.
    pub branch: String,
    /// The harness that did it.
    pub harness: String,
    /// That branch's status.
    pub status: BranchStatus,
    /// Its work is in the lead's branch.
    pub joined: bool,
    /// The lead took it over, because it could not be done or joined.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub taken_over: bool,
    /// Why its agent stopped before it finished, when it left work behind,
    /// in words that follow it: `ran out of money (--budget-usd)`. That work
    /// is in the lead's branch when `joined`, else on `branch`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stopped: Option<String>,
    /// Its latest landing: where it landed, or why it has not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// How a split ended.
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SplitReport {
    /// The branch that holds the joined change.
    pub lead: BranchInfo,
    /// How each piece ended, in the plan's order.
    pub pieces: Vec<SplitPieceReport>,
    /// The check, run on the joined result.
    pub check: AttemptCheck,
    /// Every piece is joined or taken over, and the check passed or there
    /// is none: the change is ready to merge.
    pub done: bool,
    /// Turns the lead ran to finish the joined work, in this run.
    pub finishing_turns: u32,
    /// What the lead and the pieces cost, as far as their harnesses say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

fn dir_of(root: &Path, name: &str) -> PathBuf {
    crate::state::dir(root).join("splits").join(name)
}

fn save(yard: &Yard, spec: &SplitSpec) -> Result<(), Error> {
    let text = serde_json::to_string_pretty(spec).map_err(|e| Error::State(e.to_string()))?;
    let path = dir_of(yard.root(), &spec.name).join("split.json");
    branchyard_support::fs::write_atomically(&path, format!("{text}\n").as_bytes(), None)?;
    Ok(())
}

fn load(yard: &Yard, name: &str) -> Result<Option<SplitSpec>, Error> {
    let path = dir_of(yard.root(), name).join("split.json");
    match fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| Error::State(format!("{} is not a split: {e}", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The recorded split named `name`.
pub(crate) fn spec(yard: &Yard, name: &str) -> Result<SplitSpec, Error> {
    // It names a directory.
    crate::names::validate(name)?;
    load(yard, name)?.ok_or_else(|| {
        Error::Unsupported(format!(
            "there is no split named {name:?}; start one with `by split \"<task>\"`"
        ))
    })
}

/// The name a split of `task` takes: `explicit`, or a free one from the
/// task's words.
pub(crate) fn name_for(yard: &Yard, explicit: Option<&str>, task: &str) -> Result<String, Error> {
    let name =
        crate::names::plan_one(&yard.store(), yard.root(), explicit, task, &BTreeSet::new())?;
    if load(yard, &name)?.is_some() {
        // Its branch may be gone while its record is not, when a removal was
        // cut short; not while another process plans it.
        let _lock = locked(yard, &name)?;
        forget(yard, &name);
    }
    if load(yard, &name)?.is_some() {
        return Err(Error::Unsupported(format!(
            "a split named {name} exists; go on with it (`by split resume {name}`) or choose \
             another --name"
        )));
    }
    Ok(name)
}

fn locked(yard: &Yard, name: &str) -> Result<crate::DirLock, Error> {
    let dir = dir_of(yard.root(), name);
    fs::create_dir_all(&dir)?;
    crate::DirLock::acquire(&dir, &format!("by split {name}")).map_err(|e| {
        match e.to_string().contains("already in use") {
            true => Error::State(format!("split {name} is running in another process")),
            false => e,
        }
    })
}

/// Check what can be checked before any agent runs.
fn check_spec(spec: &SplitSpec) -> Result<(), Error> {
    crate::names::validate(&spec.name)?;
    if spec.task.trim().is_empty() {
        return Err(Error::Unsupported("a split needs a task".into()));
    }
    if !(1..=MAX_PIECES).contains(&spec.max_pieces) {
        return Err(Error::Unsupported(format!(
            "a split has 1 to {MAX_PIECES} pieces, not {}",
            spec.max_pieces
        )));
    }
    if spec.hints.len() > spec.max_pieces as usize {
        return Err(Error::Unsupported(format!(
            "{} pieces were given and at most {} are allowed; raise the limit",
            spec.hints.len(),
            spec.max_pieces
        )));
    }
    for helper in &spec.helpers {
        crate::harness::select(Some(helper))?;
    }
    Ok(())
}

/// What the planner is told of the repository's `files`, since a read-only
/// turn may be refused every shell command, `ls` included: all of them, or
/// in a large repository its directories and how many files each holds, as
/// deep as fits.
fn layout(files: &[&str]) -> String {
    let whole = files.join("\n");
    if whole.len() <= LAYOUT_SHOWN {
        return whole;
    }
    let mut text = String::new();
    for depth in 1.. {
        let mut entries: BTreeMap<String, usize> = BTreeMap::new();
        for file in files {
            let parts: Vec<&str> = file.split('/').collect();
            let entry = match parts.len() > depth {
                true => format!("{}/", parts[..depth].join("/")),
                false => (*file).to_owned(),
            };
            *entries.entry(entry).or_default() += 1;
        }
        let listed: Vec<String> = entries
            .iter()
            .map(|(entry, count)| match entry.ends_with('/') {
                true => format!("{entry} ({count} files)"),
                false => entry.clone(),
            })
            .collect();
        let next = listed.join("\n");
        if next.len() > LAYOUT_SHOWN || next == text {
            break;
        }
        text = next;
    }
    match text.is_empty() {
        // The top level alone is too long: show where it starts.
        true => format!(
            "{}\n[...]",
            whole.chars().take(LAYOUT_SHOWN).collect::<String>()
        ),
        false => text,
    }
}

/// The planning turn's prompt; `files` are the tracked files it starts from.
pub(crate) fn planning_prompt(spec: &SplitSpec, files: &[&str]) -> String {
    let helpers = match spec.helpers.is_empty() {
        true => String::new(),
        false => format!(
            " A piece may name the \"harness\" that suits it best, one of: {}. Leave it out when \
             any will do.",
            spec.helpers.join(", ")
        ),
    };
    let hints = match spec.hints.is_empty() {
        true => String::new(),
        false => format!(
            "\n\n## Pieces the person asked for\nMake one piece of each, in this order; add \
             another only when the task needs work none of them covers.\n{}",
            spec.hints
                .iter()
                .map(|h| format!("- {}", h.trim()))
                .collect::<Vec<_>>()
                .join("\n")
        ),
    };
    format!(
        "{PLAN_HEADER}\nSplit this task into pieces that different agents do at the same time, \
         each in its own copy of the repository. This turn is read-only: read and search the \
         code, change nothing, and start no agents yourself. The pieces are joined into one \
         change afterwards.\n\nRules:\n\
         - At most {max} pieces, and fewer when the task is small. One piece is a fine answer \
         when the work cannot be divided.\n\
         - Give each piece \"owns\": the files, directories or globs it may change, tests \
         included. No two pieces may own the same file; when several need one, give that file to \
         a single piece and let the others depend on it.\n\
         - A piece starts before the others finish, so write down in \"brief\" everything they \
         must agree on: exact names, signatures, types, formats and file paths.\n\
         - Use \"depends_on\" only when a piece cannot start without another's finished code: it \
         waits for that piece.\n\
         - Write each \"prompt\" for an agent that has seen nothing but the brief: what to \
         build, where, and how to tell it works.{helpers}\n\n\
         End your reply with one ```json block of this shape, and nothing after it:\n```json\n\
         {{\"brief\": \"...\", \"pieces\": [{{\"name\": \"short-name\", \"prompt\": \"...\", \
         \"owns\": [\"src/export/**\"], \"depends_on\": []}}]}}\n```{hints}\n\n## Files\nEverything git tracks here; commands such as `ls` may be refused, so \
         open these with your file tools.\n{layout}\n\n## Task\n{task}",
        layout = crate::untrusted::quote("the repository's files", &layout(files)),
        max = spec.max_pieces,
        task = spec.task
    )
}

/// Why `plan` cannot run as it is, when two pieces that do not wait for each
/// other own one path: the second to land would conflict. Only what is
/// certain counts, one entry equal to or inside another; two globs that may
/// meet are left to the merge.
fn shared_paths(plan: &SplitPlan) -> Option<String> {
    let waits = |from: &SplitPiece, on: &SplitPiece| {
        let mut ahead: Vec<&str> = vec![&from.name];
        let mut seen = BTreeSet::new();
        while let Some(name) = ahead.pop() {
            if name == on.name {
                return true;
            }
            if seen.insert(name) {
                let piece = plan.pieces.iter().find(|p| p.name == name);
                ahead.extend(piece.iter().flat_map(|p| &p.depends_on).map(String::as_str));
            }
        }
        false
    };
    for (i, a) in plan.pieces.iter().enumerate() {
        for b in &plan.pieces[i + 1..] {
            if a.owns.is_empty() || b.owns.is_empty() || waits(a, b) || waits(b, a) {
                continue;
            }
            let inside = |entries: &[String], scope: &[String]| {
                entries
                    .iter()
                    .find(|e| scope.contains(e) || crate::scope::covers(scope, e))
                    .cloned()
            };
            if let Some(path) = inside(&a.owns, &b.owns).or_else(|| inside(&b.owns, &a.owns)) {
                return Some(format!(
                    "pieces {} and {} both own {path}; give it to one, or have one depend on \
                     the other",
                    a.name, b.name
                ));
            }
        }
    }
    None
}

/// The pieces in a planner's `reply`, checked: usable, distinct names,
/// known dependencies without a cycle, allowed harnesses, usable paths, and
/// no path owned by two pieces at once.
pub(crate) fn parse_plan(reply: &str, spec: &SplitSpec) -> Result<SplitPlan, String> {
    let value = crate::map_input::parse_answer(reply)?;
    let mut plan: SplitPlan =
        serde_json::from_value(value).map_err(|e| format!("the plan's JSON is wrong: {e}"))?;
    if plan.pieces.is_empty() {
        return Err("the plan has no pieces".into());
    }
    if plan.pieces.len() > spec.max_pieces as usize {
        return Err(format!(
            "the plan has {} pieces and at most {} are allowed",
            plan.pieces.len(),
            spec.max_pieces
        ));
    }
    let long = plan.brief.as_ref().map_or(0, |b| b.chars().count());
    if long > BRIEF_MAX {
        return Err(format!(
            "the brief is {long} characters and at most {BRIEF_MAX} are allowed"
        ));
    }
    // The names a dependency may use, each to the name its branch gets.
    let mut names: BTreeMap<String, String> = BTreeMap::new();
    for piece in &mut plan.pieces {
        let given = piece.name.trim().to_owned();
        let name = crate::names::slug(&given);
        crate::names::validate(&spec.branch_of(&name))
            .map_err(|e| format!("the piece name {given:?} does not work: {e}"))?;
        if names.values().any(|n| *n == name) {
            return Err(format!("two pieces are named {name}"));
        }
        names.insert(given, name.clone());
        piece.name = name;
        if piece.prompt.trim().is_empty() {
            return Err(format!("piece {} has no prompt", piece.name));
        }
        if let Some(harness) = &piece.harness {
            if !spec.helpers.contains(harness) {
                return Err(match spec.helpers.is_empty() {
                    true => format!("piece {} may not name a harness", piece.name),
                    false => format!(
                        "piece {} names the harness {harness:?}; it may be {}",
                        piece.name,
                        spec.helpers.join(", ")
                    ),
                });
            }
        }
        for owned in &mut piece.owns {
            *owned = crate::scope::normalize(owned).map_err(|e| format!("{}: {e}", piece.name))?;
        }
    }
    for piece in &mut plan.pieces {
        for wanted in &mut piece.depends_on {
            let known = names
                .get(wanted.trim())
                .or_else(|| names.values().find(|n| *n == wanted))
                .ok_or_else(|| {
                    format!(
                        "piece {} depends on {wanted:?}, which is no piece",
                        piece.name
                    )
                })?;
            *wanted = known.clone();
        }
    }
    // Every round starts what waits for nothing; what is left waits for
    // itself.
    let mut started: BTreeSet<&str> = BTreeSet::new();
    loop {
        let before = started.len();
        for piece in &plan.pieces {
            if piece
                .depends_on
                .iter()
                .all(|d| started.contains(d.as_str()))
            {
                started.insert(&piece.name);
            }
        }
        if started.len() == plan.pieces.len() {
            return shared_paths(&plan).map_or(Ok(plan), Err);
        }
        if started.len() == before {
            let stuck: Vec<&str> = plan
                .pieces
                .iter()
                .map(|p| p.name.as_str())
                .filter(|n| !started.contains(n))
                .collect();
            return Err(format!("{} wait for each other", stuck.join(", ")));
        }
    }
}

/// Whether `branch` ended its turn on its own, and what it was otherwise.
fn ended(info: &BranchInfo) -> Result<(), Error> {
    match &info.status {
        BranchStatus::Ready | BranchStatus::NoChanges | BranchStatus::Merged { .. } => Ok(()),
        status => Err(Error::Harness(format!(
            "{} stopped before it finished: it {}; `by log {}` says more",
            info.name,
            why(status),
            info.name
        ))),
    }
}

/// Why a branch that did not end its turn stopped, or why it never started,
/// in words that follow who ran it.
fn why(status: &BranchStatus) -> String {
    crate::operations::stop_text(status).unwrap_or_else(|| "has not finished".to_owned())
}

/// Plan `asked`, or return its recorded plan: a branch named after the
/// split reads the code, changes nothing, and answers with the pieces. An
/// answer that is no plan gets one more turn. Nothing has started when this
/// returns.
pub(crate) fn plan(
    yard: &Yard,
    asked: SplitSpec,
    options: &TaskOptions,
) -> Result<SplitSpec, Error> {
    check_spec(&asked)?;
    let _lock = locked(yard, &asked.name)?;
    let mut spec = match load(yard, &asked.name)? {
        Some(recorded) if recorded.task != asked.task => {
            return Err(Error::Unsupported(format!(
                "a split named {} exists with a different task; choose another --name",
                asked.name
            )))
        }
        Some(recorded) => recorded,
        None => {
            let spec = SplitSpec {
                created_ms: now_ms(),
                ..asked
            };
            save(yard, &spec)?;
            spec
        }
    };
    if spec.plan.is_some() {
        return Ok(spec);
    }
    let read_only = TaskOptions {
        policy: crate::plan::read_only(),
        name: Some(spec.name.clone()),
        // The joined result's, not the pieces': see the module's text.
        check: None,
        delegation: Some(envelope(&spec)),
        plan: false,
        goal: None,
        ..options.clone()
    };
    let profile = crate::harness::select(options.harness.as_deref())?;
    if !options.unapproved_tools {
        crate::plan::check_profile(profile)?;
    }
    let base = options.base.as_deref().unwrap_or("HEAD");
    let files = crate::git::run(yard.root(), &["ls-tree", "-r", "-z", "--name-only", base])?;
    let files: Vec<&str> = files.split('\0').filter(|f| !f.is_empty()).collect();
    let prompt = planning_prompt(&spec, &files);
    let mut lead = match yard.store().backend().read(&spec.name)? {
        None => yard
            .task(&prompt)
            .options(read_only.clone())
            .run()
            .inspect_err(|_| forget(yard, &spec.name))?,
        // An earlier run was cut off while it planned, or before it kept the
        // plan. What a turn that was cut off said may not be all of it.
        Some(_) => {
            let lead = yard.branch(&spec.name)?;
            match ended(lead.info()).is_ok() && answered(&lead, &spec).is_ok() {
                true => lead,
                false => lead.send(&prompt, crate::goal::send_options(&read_only))?,
            }
        }
    };
    // The branch is about the task, not about planning it: its title in
    // `by ls`, its pull request.
    amend(yard, &spec.name, |record| {
        record.info.prompt = spec.task.clone();
    })?;
    ended(lead.info())?;
    let planned = match answered(&lead, &spec) {
        Ok(planned) => planned,
        Err(why) => {
            lead = lead.send(
                &format!(
                    "{REPLAN_HEADER}\nThat plan cannot be used: {why}. Answer again with the whole \
                     plan. This turn is read-only too. The task and the rules, again:\n\n{prompt}"
                ),
                crate::goal::send_options(&read_only),
            )?;
            ended(lead.info())?;
            answered(&lead, &spec).map_err(|why| {
                Error::Harness(format!(
                    "{} gave no usable plan in two turns: {why}. Its answer is in `by log {}`; \
                     try again with --piece to say what the pieces are",
                    spec.name, spec.name
                ))
            })?
        }
    };
    spec.plan = Some(planned);
    save(yard, &spec)?;
    Ok(spec)
}

/// Drop the record of the split whose lead was `name`, which is no branch
/// any more, or never came to be: its name is free for another.
pub(crate) fn forget(yard: &Yard, name: &str) {
    let path = dir_of(yard.root(), name).join("split.json");
    if path.exists() && matches!(yard.store().backend().read(name), Ok(None)) {
        branchyard_support::cleanup_file(&path);
    }
}

fn answered(lead: &Branch, spec: &SplitSpec) -> Result<SplitPlan, String> {
    let events = lead.events().map_err(|e| e.to_string())?;
    parse_plan(&crate::judge::message(&events), spec)
}

/// Room for the pieces, on the split's helpers. The split waits for them
/// itself, so the lead is not woken.
fn envelope(spec: &SplitSpec) -> Envelope {
    Envelope {
        max_depth: 1,
        max_children: spec.max_pieces,
        harnesses: spec.helpers.clone(),
        ..Envelope::default()
    }
    .no_wake()
}

/// `text` cut to `max` characters, saying so.
fn shown(text: &str, max: usize) -> String {
    match text.char_indices().nth(max) {
        None => text.to_owned(),
        Some((at, _)) => format!("{}\n... (cut here)", &text[..at]),
    }
}

/// What every piece reads: the whole task, who does what, the planner's
/// brief, and the check they are joined under.
fn shared_brief(spec: &SplitSpec, plan: &SplitPlan) -> String {
    let mut text = format!(
        "Several agents share one task, each doing one piece at the same time in its own copy \
         of the repository. Do your piece only. Your work is joined with the others' when your \
         turn ends, so leave it complete.\n\n## The whole task\n{}\n\n## The pieces\n",
        shown(&spec.task, TASK_SHOWN)
    );
    for piece in &plan.pieces {
        let owns = match piece.owns.is_empty() {
            true => String::new(),
            false => format!(": owns {}", shown(&piece.owns.join(", "), 300)),
        };
        text.push_str(&format!("- {}{owns}\n", piece.name));
    }
    if let Some(brief) = &plan.brief {
        text.push_str(&format!(
            "\n## What the pieces agree on\n{}\n",
            brief.trim()
        ));
    }
    if let Some(check) = &spec.check {
        text.push_str(&format!(
            "\n## The check\n`{}` runs on the joined result. It may fail in your copy for what \
             the other pieces add.\n",
            check.join(" ")
        ));
    }
    text
}

/// Start the pieces of `spec` that have not started, and submit again those
/// an earlier run was cut off in.
fn start(
    yard: &Yard,
    spec: &SplitSpec,
    plan: &SplitPlan,
    options: &TaskOptions,
) -> Result<(), Error> {
    let lead = yard.branch(&spec.name)?;
    let delegate = lead.delegate(options.clone())?;
    let children = &lead.info().children;
    let missing: Vec<&SplitPiece> = plan
        .pieces
        .iter()
        .filter(|p| !children.contains(&spec.branch_of(&p.name)))
        .collect();
    // A capped lead must cap its children: they share what it has left.
    let each = options
        .budget
        .max_usd
        .map(|cap| cap - lead.info().cost_usd.unwrap_or(0.0))
        .map(|left| left * (1.0 - LEAD_SHARE) / plan.pieces.len() as f64);
    // Created all or none, so an earlier run either started them or not.
    if missing.len() == plan.pieces.len() {
        delegate.delegate(DelegationPlan {
            brief: Some(shared_brief(spec, plan)),
            tasks: missing
                .iter()
                .map(|piece| SpawnSpec {
                    prompt: piece.prompt.clone(),
                    name: Some(spec.branch_of(&piece.name)),
                    harness: spec.harness_of(piece),
                    owns: piece.owns.clone(),
                    depends_on: piece.depends_on.iter().map(|d| spec.branch_of(d)).collect(),
                    after: crate::After::Integrated,
                    budget: each.map(|max_usd| ChildBudget {
                        max_usd: Some(max_usd),
                        ..ChildBudget::default()
                    }),
                    ..SpawnSpec::default()
                })
                .collect(),
            land: true,
            review: None,
        })?;
        return Ok(());
    }
    for piece in &plan.pieces {
        let Ok(record) = yard.store().read(&spec.branch_of(&piece.name)) else {
            continue;
        };
        if record.retry.is_some() && !spec.taken_over.contains(&piece.name) {
            delegate.retry(&record.info.name)?;
        }
    }
    Ok(())
}

/// Wait until no piece runs or can start, and land those that are ready.
fn settle(yard: &Yard, name: &str, options: &TaskOptions) -> Result<(), Error> {
    for _ in 0..=crate::land::FIXES + 1 {
        run_all(yard, name, options)?;
        // An earlier run's pieces were left ready, with no one to land them.
        if crate::land::pending_children(&yard.store(), name).is_empty() {
            return Ok(());
        }
        crate::land::settle(yard, name, Some(options));
    }
    run_all(yard, name, options)
}

/// Wait for the pieces that run, starting any that can: an earlier run may
/// have stopped before it did.
fn run_all(yard: &Yard, name: &str, options: &TaskOptions) -> Result<(), Error> {
    loop {
        crate::delegation::wait_subtree(yard, name)?;
        let pieces = yard.store().read(name)?.info.children;
        if crate::graph::advance(yard, &pieces, Some(options))?.is_empty() {
            return Ok(());
        }
    }
}

/// Change `name`'s record between its turns.
pub(crate) fn amend(
    yard: &Yard,
    name: &str,
    change: impl FnOnce(&mut crate::state::Record),
) -> Result<(), Error> {
    let (mut record, lease) = crate::ops::hold(yard, name)?;
    change(&mut record);
    yard.store().write_fenced(&record, lease.fence())?;
    lease.release()
}

/// Record that `name` is ready: the joined result is right, though the
/// lead's last turn stopped before it said so.
fn made_ready(yard: &Yard, name: &str) -> Result<(), Error> {
    if ended(&yard.store().read(name)?.info).is_ok() {
        return Ok(());
    }
    let (mut record, lease) = crate::ops::hold(yard, name)?;
    let before = std::mem::replace(&mut record.info.status, BranchStatus::Ready);
    lease.finish(&crate::state::Ending::changed(&record, &before))
}

/// The check of `name`, run now on exactly what its branch holds.
pub(crate) fn checked(yard: &Yard, name: &str) -> Result<AttemptCheck, Error> {
    let attempts = crate::compare::compare(yard, &[name.to_owned()], true)?;
    Ok(attempts
        .into_iter()
        .next()
        .map_or(AttemptCheck::NoCandidate, |a| a.check))
}

/// Whether a result with this check can be merged as it is.
pub(crate) fn passes(check: &AttemptCheck) -> bool {
    matches!(
        check,
        AttemptCheck::None | AttemptCheck::Passed | AttemptCheck::PassedAtMerge
    )
}

/// What a failed check said, for the prompt of the turn that fixes it;
/// `None` when it did not fail.
pub(crate) fn failure(check: &AttemptCheck, argv: Option<&[String]>) -> Option<String> {
    let command = argv.map(|a| a.join(" ")).unwrap_or_default();
    let (said, output) = match check {
        AttemptCheck::Failed { output_tail } => ("failed", output_tail.as_str()),
        AttemptCheck::TimedOut { output_tail } => ("did not finish in time", output_tail.as_str()),
        AttemptCheck::Error { message } => ("could not run", message.as_str()),
        _ => return None,
    };
    // The end of the output has the reason.
    Some(format!(
        "`{command}` {said} on this branch:\n\n{}\n",
        crate::untrusted::quote("the check's output", end_of(output, OUTPUT_SHOWN))
    ))
}

/// The last `max` characters of `text`.
fn end_of(text: &str, max: usize) -> &str {
    let from = text.char_indices().rev().nth(max - 1);
    &text[from.map_or(0, |(at, _)| at)..]
}

/// A piece the lead has to finish.
struct Open<'a> {
    piece: &'a SplitPiece,
    report: &'a SplitPieceReport,
    /// Where its agent worked.
    folder: PathBuf,
    /// What its agent had written and said, when it stopped before the end.
    left: Option<LeftBehind>,
}

/// What an agent that stopped before it finished left behind.
struct LeftBehind {
    /// Why it stopped.
    why: String,
    /// The command that shows its work, and how much that is.
    work: String,
    /// The end of the last thing it said, which often says what is left to
    /// do.
    said: String,
}

/// What the agent of the piece `report` is about left behind; `None` when
/// it ended its turn, or stopped with nothing written.
fn left_behind(yard: &Yard, report: &SplitPieceReport) -> Result<Option<LeftBehind>, Error> {
    let Some(why) = report.stopped.clone() else {
        return Ok(None);
    };
    let store = yard.store();
    let info = store.read(&report.branch)?.info;
    let size = info.candidate.as_ref().map_or_else(String::new, |c| {
        format!(
            ": {} file{}, +{} -{}",
            c.files_changed,
            if c.files_changed == 1 { "" } else { "s" },
            c.insertions,
            c.deletions
        )
    });
    Ok(Some(LeftBehind {
        why,
        work: format!(
            "`git diff {} by/{}`{size}",
            short(&info.base),
            report.branch
        ),
        said: end_of(
            &crate::delegation::last_message(&crate::record::read(&store, &report.branch)?),
            SAID_SHOWN,
        )
        .to_owned(),
    }))
}

fn short(commit: &str) -> &str {
    &commit[..commit.len().min(10)]
}

/// What the lead is told to do about one piece.
fn how_to_finish(open: &Open<'_>) -> String {
    let SplitPieceReport {
        branch,
        status,
        note,
        joined,
        ..
    } = open.report;
    let not_joined = format!(
        "could not be joined{}. Merge that branch here (`git merge by/{branch}`) and resolve \
         what conflicts",
        note.as_ref().map(|n| format!(": {n}")).unwrap_or_default()
    );
    let Some(left) = &open.left else {
        return match status {
            BranchStatus::Ready => {
                format!("Its work is on by/{branch} but {not_joined}, or do the piece again.")
            }
            BranchStatus::Failed { reason } if reason.contains(crate::engine::UNSAVED) => format!(
                "What its agent wrote could not be committed ({reason}), and is in its folder \
                 still: {}. Read it there first, keep what works and finish what is missing.",
                open.folder.display()
            ),
            status => format!("Its agent did not do it: it {}. Do it.", why(status)),
        };
    };
    let mut text = format!(
        "Its agent stopped before it finished: it {}. {} Read what it wrote first ({}), keep what \
         works and finish what is missing.",
        left.why,
        match joined {
            true => "What it wrote is joined here already.".to_owned(),
            false => format!("What it wrote is on by/{branch} but {not_joined}."),
        },
        left.work
    );
    if !left.said.is_empty() {
        text.push_str(&format!(
            "\n\nThe last thing it said:\n{}",
            crate::untrusted::quote(&format!("the agent of {branch}"), &left.said)
        ));
    }
    text
}

/// The prompt of a turn that finishes the joined work: the pieces the lead
/// takes over, what the check said, and why the lead's last turn here
/// stopped, if it did.
fn finish_prompt(
    spec: &SplitSpec,
    open: &[Open<'_>],
    failed: Option<&str>,
    stopped: Option<&str>,
) -> String {
    let mut text = format!(
        "{FINISH_HEADER}\nThe pieces you planned are joined in this branch, and you finish the \
         work here, in this worktree. You may change files now. Start no agents.\n"
    );
    if let Some(why) = stopped {
        text.push_str(&format!(
            "\nYour last turn here stopped before you finished: it {why}. What you changed is still \
             here: go on from it.\n"
        ));
    }
    if !open.is_empty() {
        text.push_str("\n## Pieces to finish\n");
        for open in open {
            text.push_str(&format!(
                "\n### {}\n{}\n\nWhat it was asked to do:\n{}\n",
                open.piece.name,
                how_to_finish(open),
                open.piece.prompt.trim()
            ));
        }
    }
    if let Some(failed) = failed {
        text.push_str(&format!("\n## The check\n{failed}"));
    }
    text.push_str(&format!(
        "\nFix the cause, keep what works, and leave no piece out{}.\n\n## The whole task\n{}",
        match &spec.check {
            Some(check) => format!("; `{}` must pass", check.join(" ")),
            None => String::new(),
        },
        spec.task
    ));
    text
}

fn piece_reports(
    yard: &Yard,
    spec: &SplitSpec,
    plan: &SplitPlan,
) -> Result<Vec<SplitPieceReport>, Error> {
    plan.pieces
        .iter()
        .map(|piece| {
            let record = yard.store().read(&spec.branch_of(&piece.name))?;
            Ok(SplitPieceReport {
                name: piece.name.clone(),
                branch: record.info.name.clone(),
                harness: record.info.harness.clone(),
                joined: matches!(record.info.status, BranchStatus::Merged { .. }),
                taken_over: spec.taken_over.contains(&piece.name),
                stopped: crate::land::unfinished(&record).map(str::to_owned),
                status: record.info.status,
                note: record.landing.and_then(|l| l.note),
            })
        })
        .collect()
}

/// Whether `piece` is still to be finished: its work is not in the lead's
/// branch, or its agent stopped before the end of it, and there was some to
/// do.
fn unfinished(piece: &SplitPieceReport) -> bool {
    !piece.taken_over
        && (!piece.joined || piece.stopped.is_some())
        && piece.status != BranchStatus::NoChanges
}

/// The pieces the lead finishes now: every unfinished one but those that
/// never started because they wait for one of these. They start once it is
/// finished ([`release`]).
fn open_now<'a>(
    plan: &'a SplitPlan,
    reports: &'a [SplitPieceReport],
) -> Vec<(&'a SplitPiece, &'a SplitPieceReport)> {
    let open: Vec<_> = plan
        .pieces
        .iter()
        .zip(reports)
        .filter(|(_, report)| unfinished(report))
        .collect();
    let is_open = |name: &String| open.iter().any(|(piece, _)| piece.name == *name);
    open.iter()
        .filter(|(piece, report)| {
            !crate::graph::unstarted(&report.status) || !piece.depends_on.iter().any(is_open)
        })
        .copied()
        .collect()
}

/// Whether a branch stopped at a limit that each of its turns has anew: the
/// clock, or one of the harness's own. What it spent and how many turns it
/// ran count on.
fn next_turn_has_its_own(status: &BranchStatus) -> bool {
    matches!(status, BranchStatus::BudgetExceeded { limit }
        if limit == "max_duration" || limit.starts_with("harness "))
}

/// Join what the pieces left to join: what the agents that stopped before
/// they finished had written, so the lead goes on from it instead of doing
/// it again, and the finished work that did not land, because the lead had
/// stopped or something failed for the moment.
fn join_left(yard: &Yard, spec: &SplitSpec, plan: &SplitPlan) -> Result<(), Error> {
    let mut found = Vec::new();
    for piece in &plan.pieces {
        if spec.taken_over.contains(&piece.name) {
            continue;
        }
        let record = crate::candidate::current(yard, &spec.branch_of(&piece.name))?;
        let ended =
            crate::land::stopped(&record).is_some() || record.info.status == BranchStatus::Ready;
        if ended && record.info.candidate.is_some() {
            found.push(record.info.name);
        }
    }
    match found.is_empty() {
        true => Ok(()),
        false => crate::land::join(yard, &spec.name, &found),
    }
}

/// Start the pieces that waited for one the lead has finished: its work is
/// in the lead's branch, where they start from. True when one started.
fn release(yard: &Yard, spec: &SplitSpec, options: &TaskOptions) -> Result<bool, Error> {
    let store = yard.store();
    let unstarted = |name: &str| -> Result<bool, Error> {
        Ok(crate::graph::unstarted(&store.read(name)?.info.status))
    };
    let done: BTreeSet<String> = spec.taken_over.iter().map(|p| spec.branch_of(p)).collect();
    let mut waited = Vec::new();
    for edge in store.graph().dependencies(&spec.name)? {
        if done.contains(&edge.prerequisite)
            && !done.contains(&edge.dependent)
            && unstarted(&edge.dependent)?
        {
            waited.push(DependencyRef {
                dependent: edge.dependent,
                prerequisite: edge.prerequisite,
            });
        }
    }
    if waited.is_empty() {
        return Ok(false);
    }
    let delegate = yard.branch(&spec.name)?.delegate(options.clone())?;
    let edits: Vec<GraphEdit> = waited
        .iter()
        .cloned()
        .map(GraphEdit::RemoveDependency)
        .collect();
    for some in edits.chunks(crate::MAX_EDITS) {
        let revision = delegate.graph(&spec.name)?.revision;
        delegate.apply_graph(some.to_vec(), revision)?;
    }
    for edge in &waited {
        if !unstarted(&edge.dependent)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Do the planned split `name`: start its pieces, land them, check the
/// joined result, and have the lead finish what is not right. Called again
/// after a crash, it goes on from what the branches' records say.
pub(crate) fn run(yard: &Yard, name: &str, options: &TaskOptions) -> Result<SplitReport, Error> {
    let _lock = locked(yard, name)?;
    let mut spec = spec(yard, name)?;
    let Some(plan) = spec.plan.clone() else {
        return Err(Error::Unsupported(format!(
            "split {name} has no plan yet; plan it first"
        )));
    };
    let options = TaskOptions {
        check: None,
        delegation: None,
        result: None,
        ..crate::goal::send_options(options)
    };
    if !spec.started {
        spec.started = true;
        save(yard, &spec)?;
    }
    start(yard, &spec, &plan, &options)?;
    settle(yard, name, &options)?;
    if let Some(check) = &spec.check {
        amend(yard, name, |record| {
            record.check = Some(check.clone());
            record.check_inherited = false;
        })?;
    }
    let mut turns = 0;
    // Turns since the last piece ended: one that starts late has its own.
    let mut tries = 0;
    // The lead's last turn here stopped, and one more would stop as well. An
    // earlier run's says nothing about this one.
    let mut stuck = false;
    loop {
        join_left(yard, &spec, &plan)?;
        if release(yard, &spec, &options)? {
            settle(yard, name, &options)?;
            tries = 0;
            continue;
        }
        let pieces = piece_reports(yard, &spec, &plan)?;
        let open = open_now(&plan, &pieces);
        let check = match open.is_empty() {
            true => checked(yard, name)?,
            // It would fail for what is missing.
            false => AttemptCheck::NotRun,
        };
        let done = open.is_empty() && passes(&check);
        if done {
            made_ready(yard, name)?;
        }
        let lead = yard.branch(name)?;
        // Nothing to check: the pieces changed nothing, and no turn helps.
        if done || stuck || tries == FIXES || matches!(check, AttemptCheck::NoCandidate) {
            return report(yard, lead, pieces, check, done, turns);
        }
        let mut told = Vec::new();
        for (piece, report) in &open {
            told.push(Open {
                piece,
                report,
                folder: yard.store().read(&report.branch)?.info.worktree,
                left: left_behind(yard, report)?,
            });
        }
        let stopped = ended(lead.info())
            .is_err()
            .then(|| why(&lead.info().status));
        let prompt = finish_prompt(
            &spec,
            &told,
            failure(&check, spec.check.as_deref()).as_deref(),
            stopped.as_deref(),
        );
        let taken: Vec<String> = open.iter().map(|(piece, _)| piece.name.clone()).collect();
        turns += 1;
        tries += 1;
        let lead = lead.send(&prompt, options.clone())?;
        let finished = ended(lead.info()).is_ok();
        stuck = !finished && !next_turn_has_its_own(&lead.info().status);
        // Theirs only once the turn that was told of them ended: a run cut
        // off before that tells it again.
        if finished && !taken.is_empty() {
            spec.taken_over.extend(taken);
            save(yard, &spec)?;
        }
        settle(yard, name, &options)?;
    }
}

fn report(
    yard: &Yard,
    lead: Branch,
    pieces: Vec<SplitPieceReport>,
    check: AttemptCheck,
    done: bool,
    finishing_turns: u32,
) -> Result<SplitReport, Error> {
    let mut costs = vec![lead.info().cost_usd];
    for piece in &pieces {
        costs.push(yard.store().read(&piece.branch)?.info.cost_usd);
    }
    let costs: Vec<f64> = costs.into_iter().flatten().collect();
    Ok(SplitReport {
        lead: lead.info().clone(),
        pieces,
        check,
        done,
        finishing_turns,
        cost_usd: (!costs.is_empty()).then(|| costs.iter().sum()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> SplitSpec {
        SplitSpec {
            helpers: vec!["antigravity".into(), "codex".into()],
            ..SplitSpec::new("invoices", "Add CSV export to invoices")
        }
    }

    fn reply(pieces: &str) -> String {
        format!("Two parts.\n```json\n{{\"brief\": \"csv\", \"pieces\": {pieces}}}\n```\n")
    }

    #[test]
    fn a_plan_is_read_from_the_end_of_the_reply() {
        let plan = parse_plan(
            &reply(
                r#"[{"name": "Export Service", "prompt": "write it", "owns": ["./src/export/"]},
                    {"name": "button", "prompt": "add it", "harness": "codex",
                     "depends_on": ["Export Service"]}]"#,
            ),
            &spec(),
        )
        .unwrap();
        assert_eq!(plan.brief.as_deref(), Some("csv"));
        assert_eq!(plan.pieces[0].name, "export-service");
        assert_eq!(plan.pieces[0].owns, ["src/export"]);
        assert_eq!(plan.pieces[1].depends_on, ["export-service"]);
    }

    #[test]
    fn a_plan_that_cannot_run_says_why() {
        let mut two = spec();
        two.max_pieces = 1;
        for (pieces, said, spec) in [
            ("[]", "no pieces", spec()),
            (
                r#"[{"name": "a", "prompt": " "}]"#,
                "a has no prompt",
                spec(),
            ),
            (
                r#"[{"name": "a", "prompt": "x"}, {"name": "A", "prompt": "y"}]"#,
                "two pieces are named a",
                spec(),
            ),
            (
                r#"[{"name": "a", "prompt": "x", "depends_on": ["b"]}]"#,
                "which is no piece",
                spec(),
            ),
            (
                r#"[{"name": "a", "prompt": "x", "depends_on": ["b"]},
                    {"name": "b", "prompt": "y", "depends_on": ["a"]}]"#,
                "a, b wait for each other",
                spec(),
            ),
            (
                r#"[{"name": "a", "prompt": "x", "harness": "goose"}]"#,
                "it may be antigravity, codex",
                spec(),
            ),
            (
                r#"[{"name": "a", "prompt": "x", "owns": ["../b"]}]"#,
                "owned path",
                spec(),
            ),
            (
                r#"[{"name": "a", "prompt": "x"}, {"name": "b", "prompt": "y"}]"#,
                "at most 1 are allowed",
                two,
            ),
        ] {
            let why = parse_plan(&reply(pieces), &spec).unwrap_err();
            assert!(why.contains(said), "{pieces}: {why}");
        }
        assert!(parse_plan("I would start with the service.", &spec())
            .unwrap_err()
            .contains("fenced"));
    }

    #[test]
    fn helpers_take_turns_and_a_named_harness_stays() {
        let mut spec = spec();
        let piece = |name: &str, harness: Option<&str>| SplitPiece {
            name: name.into(),
            prompt: "x".into(),
            harness: harness.map(str::to_owned),
            ..SplitPiece::default()
        };
        let pieces = vec![
            piece("a", None),
            piece("b", Some("antigravity")),
            piece("c", None),
            piece("d", None),
        ];
        spec.plan = Some(SplitPlan {
            brief: None,
            pieces: pieces.clone(),
        });
        let given: Vec<_> = pieces.iter().map(|p| spec.harness_of(p).unwrap()).collect();
        assert_eq!(
            given,
            ["antigravity", "antigravity", "codex", "antigravity"]
        );
        spec.helpers.clear();
        assert_eq!(spec.harness_of(&pieces[0]), None);
    }

    #[test]
    fn the_planner_is_told_the_limits_and_the_pieces_asked_for() {
        let mut spec = spec();
        spec.hints = vec!["the export service".into()];
        let prompt = planning_prompt(&spec, &["src/invoices.py", "README.md"]);
        for said in [
            "src/invoices.py\nREADME.md",
            "At most 4 pieces",
            "one of: antigravity, codex",
            "- the export service",
            "## Task\nAdd CSV export to invoices",
            "read-only",
        ] {
            assert!(prompt.contains(said), "{said:?} is not in {prompt}");
        }
    }

    #[test]
    fn a_large_repository_is_shown_as_deep_as_fits() {
        let small = ["a/b.rs", "c.rs"];
        assert_eq!(layout(&small), "a/b.rs\nc.rs");
        let names: Vec<String> = (0..2_000)
            .map(|i| format!("src/part{}/deep/file{i}.rs", i % 4))
            .chain(["README.md".to_owned()])
            .collect();
        let files: Vec<&str> = names.iter().map(String::as_str).collect();
        let shown = layout(&files);
        assert!(shown.contains("README.md"));
        assert!(shown.contains("src/part3/deep/ (500 files)"), "{shown}");
        assert!(shown.len() <= LAYOUT_SHOWN);
        let flat: Vec<String> = (0..2_000)
            .map(|i| format!("a-long-file-name-{i}"))
            .collect();
        let files: Vec<&str> = flat.iter().map(String::as_str).collect();
        assert!(layout(&files).ends_with("[...]"));
    }

    #[test]
    fn two_pieces_at_once_cannot_own_one_path() {
        let plan = |a: &str, b: &str, after: &[&str]| {
            let piece = |name: &str, owns: &str, after: &[&str]| SplitPiece {
                name: name.into(),
                owns: vec![owns.into()],
                depends_on: after.iter().map(|d| (*d).to_owned()).collect(),
                ..SplitPiece::default()
            };
            SplitPlan {
                brief: None,
                pieces: vec![piece("a", a, &[]), piece("b", b, after)],
            }
        };
        for (a, b) in [
            ("x.rs", "x.rs"),
            ("src", "src/x.rs"),
            ("src/x.rs", "src/**"),
        ] {
            let why = shared_paths(&plan(a, b, &[])).unwrap();
            assert!(why.contains("a and b both own"), "{why}");
            assert_eq!(shared_paths(&plan(a, b, &["a"])), None);
        }
        assert_eq!(shared_paths(&plan("src/a", "src/b", &[])), None);
    }

    #[test]
    fn a_failed_check_shows_the_end_of_its_output() {
        let output = format!("start{}the reason", "x".repeat(OUTPUT_SHOWN));
        let said = failure(
            &AttemptCheck::Failed {
                output_tail: output,
            },
            Some(&["make".into(), "test".into()]),
        )
        .unwrap();
        assert!(said.starts_with("`make test` failed"));
        assert!(said.contains("the reason") && !said.contains("start"));
        assert_eq!(failure(&AttemptCheck::Passed, None), None);
    }
}

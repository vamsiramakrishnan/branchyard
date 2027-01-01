//! Preparing branches for a turn: `run`, `run_on`, `send` and `fork`.
//!
//! Everything that can be checked without creating anything is checked
//! first: the harness, its executable, the base and the name.

use std::path::PathBuf;

use branchyard_harness::profiles::{self, Profile};
use branchyard_harness::SessionMode;
use branchyard_sandbox::SandboxSpec;
use branchyard_workspace::Commit;
use serde_json::json;

use crate::delegation::{self, Grant};
use crate::engine::{self, Turn};
use crate::placement;
use crate::record;
use crate::recover;
use crate::state::{Ending, Lease, Record, Taken};
use crate::{
    git, harness, names, Branch, BranchInfo, BranchStatus, CandidateInfo, Error, NativeSession,
    Provider, Provisioning, TaskOptions, Yard,
};
use branchyard_support::time::now_ms;

pub(crate) fn planned_names(
    yard: &Yard,
    prompt: &str,
    options: &TaskOptions,
    harnesses: &[&str],
) -> Result<Vec<String>, Error> {
    names::plan(
        &yard.store(),
        &yard.root,
        options.name.as_deref(),
        prompt,
        harnesses,
    )
}

/// A resolved profile and the command that will launch it.
pub(crate) struct Launch {
    pub profile: &'static Profile,
    pub command: Vec<String>,
}

/// The executable is looked for on this host only when the harness runs
/// here; a sandbox's image must provide it.
pub(crate) fn launch(
    yard: &Yard,
    id: Option<&str>,
    command: Option<&[String]>,
    provider: Option<&Provider>,
    options: &TaskOptions,
) -> Result<Launch, Error> {
    yard.admit_provider(provider, options)?;
    let profile = harness::select(id)?;
    // Unrouted approvals first, as before; the composition check after
    // installation, so a harness that is not there says so first.
    harness::check_approvals(profile, options.unapproved_tools)?;
    let command = harness::command(profile, command);
    placement::check(yard, provider)?;
    if !placement::sandboxed(provider) {
        harness::check_available(id.unwrap_or(profile.harness), &command)?;
    }
    harness::check_composition(
        profile,
        options,
        options.isolated || placement::sandboxed(provider),
        &yard.approval_settings(),
    )?;
    Ok(Launch { profile, command })
}

pub(crate) fn resolve_base(yard: &Yard, rev: Option<&str>) -> Result<String, Error> {
    let rev = rev.unwrap_or("HEAD");
    yard.repo
        .resolve(rev)
        .map(|commit| commit.0)
        .map_err(|_| Error::Git(format!("{rev:?} does not name a commit")))
}

/// What a new branch starts from.
pub(crate) struct NewBranch<'a> {
    pub name: &'a str,
    pub prompt: &'a str,
    pub profile: &'static Profile,
    pub base: String,
    pub parent: Option<String>,
    pub check: Option<Vec<String>>,
    pub command: Option<Vec<String>>,
    pub home: Option<PathBuf>,
    pub cost_baseline: Option<f64>,
    pub provider: Option<Provider>,
    pub grant: Option<Grant>,
    pub depth: u32,
    pub provision: Option<Provisioning>,
    /// Its workspace lifecycle; see `crate::workspace`.
    pub workspace: Option<crate::WorkspaceSpec>,
    /// The provider snapshot its first sandbox should come from; see
    /// `crate::snapshots`.
    pub seed: Option<crate::snapshots::SandboxSeed>,
    /// Who it acts for at the connector gateway; see `crate::connectors`.
    pub actor: Option<crate::connectors::Actor>,
    /// The task it is an attempt of, recorded once its record is written;
    /// `None` for a branch that is part of another's work (a delegated
    /// child, an adopted worktree).
    pub task: Option<crate::tasks::Joining>,
    /// What its first turn was asked for, for a top-level branch: its limits,
    /// result contract, plan and goal are stored with the branch's first
    /// write, so no crash leaves a branch that a retry would run without
    /// them.
    pub asked: Option<&'a TaskOptions>,
    /// Tools it is denied outright, stored with it; see [`Record::deny`].
    pub deny: Vec<String>,
    /// The run lets the harness's own permissions decide what its profile
    /// cannot keep from the policy; kept on the record for later turns.
    pub unapproved_tools: bool,
    /// The repository skills it runs with: fixed from its base for a branch
    /// created from a revision, its parent's otherwise; see
    /// `crate::skills`.
    pub skills: Option<crate::skills::BranchSkills>,
    /// The person's skills folder its turns read their own skills from
    /// ([`crate::TaskOptions::user_skills`]); inherited by forks,
    /// reincarnations and children.
    pub user_skills: Option<PathBuf>,
}

/// `kept`, then each of `added` not already in it.
pub(crate) fn with_denials(kept: &[String], added: &[String]) -> Vec<String> {
    let mut deny = kept.to_vec();
    for pattern in added {
        if !deny.contains(pattern) {
            deny.push(pattern.clone());
        }
    }
    deny
}

/// The journaled step that creates a branch's worktree.
pub(crate) const STEP_CREATE: &str = "create";

/// Write the record for a reserved name, take its lease for the first
/// turn, and create its worktree as a journaled step. A worktree that
/// cannot be created leaves the branch `Failed`.
pub(crate) fn create(yard: &Yard, mut new: NewBranch<'_>) -> Result<(Record, Lease), Error> {
    let store = yard.store();
    let joining = new.task.take();
    let record = new_record(&store, new)?;
    if let Some(joining) = &joining {
        crate::tasks::attach(&yard.root, joining, &record.info.name)?;
    }
    let planning = crate::plan::planning(&record).then(crate::plan::planning_event);
    let lease = match store.create(&record, planning.as_slice())? {
        Taken::Granted(lease) => lease,
        Taken::Stale | Taken::Changed => return Err(Error::Running(record.info.name.clone())),
    };
    materialize(yard, record, lease)
}

/// The record of a branch not yet created, `running` its first turn.
pub(crate) fn new_record(store: &crate::state::Store, new: NewBranch<'_>) -> Result<Record, Error> {
    let branch = names::validate(new.name)?;
    let created_ms = now_ms();
    let asked = new.asked;
    let mut record = Record {
        info: BranchInfo {
            name: new.name.to_owned(),
            git_branch: branch.branch(),
            worktree: store.worktree(new.name),
            prompt: new.prompt.to_owned(),
            harness: new.profile.harness.to_owned(),
            profile: new.profile.id.to_owned(),
            session: None,
            parent: new.parent,
            children: Vec::new(),
            depth: new.depth,
            base: new.base.clone(),
            candidate: None,
            status: BranchStatus::Running,
            turns: 0,
            cost_usd: None,
            created_at: created_ms / 1000,
            stalled: false,
            awaiting: None,
            stage: None,
            liveness: None,
            superseded_by: None,
            model: new.provision.as_ref().and_then(|p| p.model.clone()),
            provider: crate::providers::label_of(new.provider.as_ref()),
            isolated: new.home.is_some() && !placement::sandboxed(new.provider.as_ref()),
            guard: None,
            usage_gaps: 0,
        },
        created_ms,
        check: new.check,
        check_inherited: false,
        limits: None,
        retry: None,
        stopped: false,
        command: new.command,
        home: new
            .home
            .or_else(|| placement::private_home(new.provider.as_ref(), store, new.name)),
        cost_baseline: new.cost_baseline,
        cost_session: None,
        session_costs: Default::default(),
        provider: new.provider,
        managed_sandbox: crate::sandboxplex::enabled(),
        grant: new.grant,
        provision: new.provision,
        bindings: Vec::new(),
        start_base: None,
        checkpoint: Some(0),
        context: None,
        workspace: new.workspace.map(crate::workspace::WorkspaceState::new),
        sandbox_seed: new.seed,
        merged: None,
        actor: new.actor,
        plan: None,
        goal: None,
        deny: new.deny,
        unapproved_tools: new.unapproved_tools,
        removed: Vec::new(),
        metered_from: None,

        result_contract: None,
        parked: None,
        wakes: 0,
        lost: None,
        landing: None,
        skills: new.skills,
        user_skills: new.user_skills,
        manifest: None,
        credential: None,
        instructions_digest: None,
        capabilities_digest: None,
    };
    if let Some(options) = asked {
        crate::delegation::remember_limits(&mut record, &options.budget);
        record.result_contract = options.result.clone();
        record.plan = options.plan.then(crate::plan::planning_state);
        record.goal = options.goal.as_ref().map(crate::goal::state);
    }
    Ok(record)
}

/// Whether `record`'s branch was never made: no turn of it ran and git has
/// neither its worktree nor its branch, as [`unmake`] leaves it. Its next
/// turn makes it first.
fn never_made(yard: &Yard, record: &Record) -> Result<bool, Error> {
    Ok(record.info.turns == 0
        && record.info.candidate.is_none()
        && !record.info.worktree.exists()
        && !git::branch_exists(&yard.root, &record.info.git_branch)?)
}

/// Undo what a cut-short [`materialize`] left of `record`'s worktree and git
/// branch. Nothing ran in it, so nothing of it is anyone's work: a checkout
/// a crash stopped halfway lacks files its base has, and must never be taken
/// for a turn's changes.
pub(crate) fn unmake(yard: &Yard, record: &Record) -> Result<(), Error> {
    let branch = names::validate(&record.info.name)?;
    let _lock = git::lock();
    yard.repo
        .undo_creation(
            &branch,
            &Commit(record.info.base.clone()),
            &record.info.worktree,
        )
        .map_err(git::error)
}

/// Create the worktree of a branch whose first turn holds `lease`, from
/// `record.info.base`, as a journaled step: a ready slot of its warm pool
/// when it has one (`crate::pool`), else a new worktree. A worktree that
/// cannot be created leaves the branch `Failed`.
pub(crate) fn materialize(
    yard: &Yard,
    mut record: Record,
    lease: Lease,
) -> Result<(Record, Lease), Error> {
    let store = yard.store();
    let branch = names::validate(&record.info.name)?;
    let base = record.info.base.clone();
    let fence = lease.fence().clone();
    let settled = (|| {
        let intent = json!({ "base": base, "worktree": record.info.worktree });
        store
            .backend()
            .begin_step(&fence, fence.turn, STEP_CREATE, &intent)?;
        let started = std::time::Instant::now();
        let pooled = crate::pool::eligible(&record);
        let taken = pooled.then(|| crate::pool::take(yard, &record, &base));
        let mut slot = None;
        let mut missed = None;
        let created = match taken {
            Some(Ok(taken)) => {
                let adopted = {
                    let _lock = git::lock();
                    yard.repo.adopt_worktree(
                        &branch,
                        &Commit(base.clone()),
                        std::path::Path::new(&taken.row.path),
                        &record.info.worktree,
                    )
                };
                match adopted {
                    Ok(workspace) => {
                        crate::pool::settle(yard, &taken);
                        slot = Some(taken);
                        Ok(workspace)
                    }
                    Err(error) => {
                        crate::pool::abandon(yard, &taken);
                        missed = Some(format!("could not take slot {}: {error}", taken.row.id));
                        let _lock = git::lock();
                        yard.repo.create_branch(
                            &branch,
                            &Commit(base.clone()),
                            &record.info.worktree,
                        )
                    }
                }
            }
            taken => {
                missed = taken.and_then(Result::err);
                let _lock = git::lock();
                yard.repo
                    .create_branch(&branch, &Commit(base.clone()), &record.info.worktree)
            }
        };
        if pooled {
            let used = crate::PoolUse {
                slot: slot.as_ref().map(|t| t.row.id.clone()),
                reason: match &slot {
                    Some(t) if t.behind > 0 => Some(format!(
                        "brought forward {} commit{}",
                        t.behind,
                        if t.behind == 1 { "" } else { "s" }
                    )),
                    Some(_) => None,
                    None => missed,
                },
                requested_ms: record.created_ms,
                worktree_ms: started.elapsed().as_millis() as u64,
            };
            let claim = match &slot {
                Some(taken) => crate::pool::claim_of(taken, used),
                None => crate::pool::PoolClaim {
                    used,
                    key: None,
                    method: None,
                    shared: Vec::new(),
                    produced: Vec::new(),
                },
            };
            if let Some(workspace) = record.workspace.as_mut() {
                workspace.pool = Some(claim);
            }
        }
        let outcome = match created {
            Ok(workspace) => {
                record.info.worktree = workspace.path;
                // A task's own repository keeps large files as pointers.
                if let Err(error) = crate::tasks::after_checkout(yard, &record.info.worktree) {
                    record.info.status = BranchStatus::Failed {
                        reason: format!("could not restore its large files: {error}"),
                    };
                }
                match &slot {
                    Some(taken) => json!({
                        "worktree": record.info.worktree,
                        "pool_slot": taken.row.id,
                    }),
                    None => json!({ "worktree": record.info.worktree }),
                }
            }
            Err(error) => {
                let reason = format!("could not create the worktree: {error}");
                record.info.status = BranchStatus::Failed {
                    reason: reason.clone(),
                };
                keep_first_prompt(&mut record);
                json!({ "error": reason })
            }
        };
        if let Some(home) = &record.home {
            std::fs::create_dir_all(home)?;
        }
        store.write_fenced(&record, &fence)?;
        store
            .backend()
            .finish_step(&fence, fence.turn, STEP_CREATE, &outcome)
    })();
    match settled {
        Ok(()) => Ok((record, lease)),
        Err(error) => {
            branchyard_support::best_effort(
                "undo the branch's unfinished worktree",
                unmake(yard, &record),
            );
            keep_first_prompt(&mut record);
            record.info.status = BranchStatus::Failed {
                reason: format!("could not create the branch: {error}"),
            };
            branchyard_support::best_effort(
                "finish the lease",
                lease.finish(&Ending::settled(&record)),
            );
            Err(error)
        }
    }
}

/// Keep the prompt of a branch whose first turn will not run, for
/// `by send --retry`: as that turn would have submitted it.
pub(crate) fn keep_first_prompt(record: &mut Record) {
    let task = &record.info.prompt;
    if record.info.turns > 0 || record.retry.is_some() || task.trim().is_empty() {
        return;
    }
    record.retry = Some(match crate::plan::planning(record) {
        true => crate::plan::planning_prompt(task),
        // A child's stored prompt already carries its contract.
        false if record.info.depth > 0 => task.clone(),
        false => crate::contract::prompt(task, record.result_contract.as_ref()),
    });
}

/// Write again the files of `record`'s worktree that a power cut emptied,
/// before a turn or a snapshot takes them for the work, and say so in its
/// log. `booted_ms` as in [`branchyard_workspace::Workspace::restore_unsynced`].
pub(crate) fn restore_unsynced(
    yard: &Yard,
    record: &Record,
    fence: &crate::state::Fence,
    booted_ms: Option<u64>,
) -> Result<(), Error> {
    let branch = names::validate(&record.info.name)?;
    let _lock = git::lock();
    let Some(workspace) = yard.repo.workspace(&branch).map_err(git::error)? else {
        return Ok(());
    };
    let restored = workspace.restore_unsynced(booted_ms).map_err(git::error)?;
    if restored.is_empty() {
        return Ok(());
    }
    let some = restored.iter().take(3).cloned().collect::<Vec<_>>();
    let more = if restored.len() > some.len() {
        ", ..."
    } else {
        ""
    };
    let event = crate::RecordedEvent {
        at_ms: now_ms(),
        activity: crate::Activity::Warning(format!(
            "the machine stopped before {} of its files reached the disk; written again as git \
             last saw them: {}{more}",
            restored.len(),
            some.join(", ")
        )),
    };
    yard.store()
        .append(&record.info.name, &event, Some(fence))
        .map(|_| ())
}

/// Settle a branch that was created but whose turn will not run.
pub(crate) fn abandon(lease: Lease, mut record: Record, why: &Error) {
    keep_first_prompt(&mut record);
    record.info.status = BranchStatus::Failed {
        reason: format!("its turn did not start: {why}"),
    };
    branchyard_support::best_effort("finish the lease", lease.finish(&Ending::settled(&record)));
}

/// Start a new top-level branch's goal, as `options` ask, under
/// its first turn's lease. A branch that cannot have them is abandoned.
pub(crate) fn begin_new(
    yard: &Yard,
    record: &mut Record,
    lease: &Lease,
    options: &TaskOptions,
) -> Result<(), Error> {
    // Written before the turn runs, so an engine that stops in it leaves
    // them for the turn that continues it.
    let mut changed = crate::delegation::remember_limits(record, &options.budget);
    if let Some(contract) = &options.result {
        record.result_contract = Some(contract.clone());
        changed = true;
    }
    if changed {
        yard.store().write_fenced(record, lease.fence())?;
    }
    if let Some(goal) = &options.goal {
        crate::goal::begin(yard, record, lease.fence(), goal)?;
    }
    Ok(())
}

/// The first turn's prompt: the task, or the planning prompt around it.
pub(crate) fn first_prompt(prompt: &str, options: &TaskOptions) -> String {
    match options.plan {
        true => crate::plan::planning_prompt(prompt),
        false => crate::contract::prompt(prompt, options.result.as_ref()),
    }
}

/// Refuse a plan or goal that cannot work, before anything is created.
fn check_plan_and_goal(profile: &'static Profile, options: &TaskOptions) -> Result<(), Error> {
    if options.session_patch.is_some() {
        return Err(Error::Denied(
            "session_patch is only supported by send".into(),
        ));
    }
    if let Some(contract) = &options.result {
        contract.check()?;
        if contract.is_deliverable() && options.goal.is_some() {
            return Err(Error::Unsupported("a result deliverable cannot use an automatic goal loop; inspect its result and request revisions explicitly".into()));
        }
    }
    if options.plan {
        crate::plan::check_profile(profile)?;
    }
    if options
        .goal
        .as_ref()
        .is_some_and(|g| g.text.trim().is_empty())
    {
        return Err(Error::Unsupported("a goal needs text".into()));
    }
    Ok(())
}

pub(crate) fn isolated_home(yard: &Yard, options: &TaskOptions, name: &str) -> Option<PathBuf> {
    options.isolated.then(|| yard.store().home(name))
}

/// Whether a new branch with `options` gets a home of its own.
fn new_home_private(options: &TaskOptions) -> bool {
    options.isolated || placement::sandboxed(options.provider.as_ref())
}

/// The grant for a branch the caller starts: the envelope and any seats,
/// with nothing imposed by a parent. Check that a reachable MCP server
/// exists when needed and that the seats are a tree whose provisioning can be
/// honored when the branch's home is `private`.
fn root_grant(options: &TaskOptions, private: bool) -> Result<Option<Grant>, Error> {
    let Some(envelope) = &options.delegation else {
        if options.seats.is_some() {
            return Err(seats_need_delegation());
        }
        return Ok(None);
    };
    if !crate::sandboxplex::enabled() {
        crate::projection::tools(options)?;
    }
    if let Some(seats) = &options.seats {
        seats.validate()?;
        seats.check_provisioning(private)?;
    }
    Ok(Some(Grant {
        seats: options.seats.clone(),
        ..Grant::root(envelope.clone())
    }))
}

fn seats_need_delegation() -> Error {
    Error::Unsupported("seats need a delegation envelope to spawn them within".into())
}

pub(crate) fn run(yard: &Yard, prompt: &str, options: &TaskOptions) -> Result<Branch, Error> {
    let launch = launch(
        yard,
        options.harness.as_deref(),
        options.command.as_deref(),
        options.provider.as_ref(),
        options,
    )?;
    check_plan_and_goal(launch.profile, options)?;
    let grant = root_grant(options, new_home_private(options))?;
    crate::provisioning::check(options.provision.as_ref(), new_home_private(options))?;
    crate::egress::check(options.provision.as_ref(), options.provider.as_ref())?;
    let guard_preset = match options.plan {
        true => Some(crate::PolicyPreset::ReadOnly),
        false => options.policy.preset(),
    };
    crate::guard::check(
        yard,
        guard_preset,
        options.provision.as_ref(),
        options.provider.as_ref(),
        options.isolated,
        None,
    )?;
    let base = resolve_base(yard, options.base.as_deref())?;
    let skills = crate::skills::fix(&yard.root, &base, &options.repository_skills);
    let store = yard.store();
    let joining = crate::tasks::joining(yard, prompt, options, "run")?;
    let name = names::reserve(&store, &yard.root, options.name.as_deref(), prompt, &[])?.remove(0);
    let record = create(
        yard,
        NewBranch {
            name: &name,
            prompt,
            profile: launch.profile,
            base,
            parent: None,
            check: options.check.clone(),
            command: options.command.clone(),
            home: isolated_home(yard, options, &name),
            cost_baseline: None,
            provider: options.provider.clone(),
            grant,
            depth: 0,
            deny: options.deny.clone(),
            unapproved_tools: options.unapproved_tools,
            skills,
            user_skills: options.user_skills.clone(),
            provision: options.provision.clone(),
            workspace: options.workspace.clone(),
            seed: None,
            actor: options.actor.clone(),
            task: Some(joining),
            asked: Some(options),
        },
    );
    let (mut record, lease) = record.inspect_err(|_| store.release(&name))?;
    if let Err(error) = begin_new(yard, &mut record, &lease, options) {
        abandon(lease, record, &error);
        return Err(error);
    }
    let first = first_prompt(prompt, options);
    engine::execute(
        Turn {
            yard,
            record,
            profile: launch.profile,
            command: launch.command,
            mode: SessionMode::Fresh,
            prompt: &first,
            options,
            fork_source: None,
            note: None,
            sandbox: Default::default(),
        },
        lease,
    )
}

pub(crate) fn run_on(
    yard: &Yard,
    prompt: &str,
    options: &TaskOptions,
    harnesses: &[&str],
) -> Result<Vec<Branch>, Error> {
    if harnesses.is_empty() {
        return Err(Error::State("run_on needs at least one harness".into()));
    }
    let launches = harnesses
        .iter()
        .map(|id| {
            launch(
                yard,
                Some(id),
                options.command.as_deref(),
                options.provider.as_ref(),
                options,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    for launch in &launches {
        check_plan_and_goal(launch.profile, options)?;
    }
    let grant = root_grant(options, new_home_private(options))?;
    crate::provisioning::check(options.provision.as_ref(), new_home_private(options))?;
    crate::egress::check(options.provision.as_ref(), options.provider.as_ref())?;
    let guard_preset = match options.plan {
        true => Some(crate::PolicyPreset::ReadOnly),
        false => options.policy.preset(),
    };
    crate::guard::check(
        yard,
        guard_preset,
        options.provision.as_ref(),
        options.provider.as_ref(),
        options.isolated,
        None,
    )?;
    let base = resolve_base(yard, options.base.as_deref())?;
    let skills = crate::skills::fix(&yard.root, &base, &options.repository_skills);
    let store = yard.store();
    let origin = if harnesses.len() > 1 { "fan" } else { "run" };
    let joining = crate::tasks::joining(yard, prompt, options, origin)?;
    let reserved = names::reserve(
        &store,
        &yard.root,
        options.name.as_deref(),
        prompt,
        harnesses,
    )?;
    let first = first_prompt(prompt, options);
    let mut turns = Vec::new();
    for (index, (name, launch)) in reserved.iter().zip(launches).enumerate() {
        let record = create(
            yard,
            NewBranch {
                name,
                prompt,
                profile: launch.profile,
                base: base.clone(),
                parent: None,
                check: options.check.clone(),
                command: options.command.clone(),
                home: isolated_home(yard, options, name),
                cost_baseline: None,
                provider: options.provider.clone(),
                grant: grant.clone(),
                depth: 0,
                deny: options.deny.clone(),
                unapproved_tools: options.unapproved_tools,
                skills: skills.clone(),
                user_skills: options.user_skills.clone(),
                provision: options.provision.clone(),
                workspace: options.workspace.clone(),
                seed: None,
                actor: options.actor.clone(),
                task: Some(joining.clone()),
                asked: Some(options),
            },
        )
        .and_then(|(mut record, lease)| {
            match begin_new(yard, &mut record, &lease, options) {
                Ok(()) => Ok((record, lease)),
                Err(error) => {
                    abandon(lease, record, &error);
                    Err(error)
                }
            }
        });
        match record {
            Ok((record, lease)) => turns.push((
                Turn {
                    yard,
                    record,
                    profile: launch.profile,
                    command: launch.command,
                    mode: SessionMode::Fresh,
                    prompt: &first,
                    options,
                    fork_source: None,
                    note: None,
                    sandbox: Default::default(),
                },
                lease,
            )),
            Err(error) => {
                for name in &reserved[index..] {
                    store.release(name);
                }
                for (turn, lease) in turns {
                    abandon(lease, turn.record, &error);
                }
                return Err(error);
            }
        }
    }
    prepare_fan(yard, options, &mut turns);
    let results: Vec<Result<Branch, Error>> = std::thread::scope(|scope| {
        let handles: Vec<_> = turns
            .into_iter()
            .map(|(turn, lease)| scope.spawn(move || engine::execute(turn, lease)))
            .collect();
        handles
            .into_iter()
            .map(|handle| match handle.join() {
                Ok(result) => result,
                Err(panic) => std::panic::resume_unwind(panic),
            })
            .collect()
    });
    results.into_iter().collect()
}

/// One branch of [`run_attempts`]: what differs from the task's options.
pub(crate) struct AttemptSpec {
    /// The name's suffix, as a fan's harness: `<name>-<label>`. `None` for
    /// a single branch named as `run` names it.
    pub label: Option<String>,
    pub harness: Option<String>,
    /// Replaces the task's command when set.
    pub command: Option<Vec<String>>,
    /// Replaces the task's provisioning.
    pub provision: Option<Provisioning>,
    /// Replaces the task's budget when set.
    pub budget: Option<crate::Budget>,
    /// Recorded on the branch before its first turn.
    pub events: Vec<crate::Activity>,
}

/// `run`, or `run_on` with a harness, command, provisioning and budget per
/// branch, recording each spec's events before its turn: a routed run or
/// fan (`crate::fleet`). Branches with labels run in parallel, as a fan.
pub(crate) fn run_attempts(
    yard: &Yard,
    prompt: &str,
    options: &TaskOptions,
    specs: Vec<AttemptSpec>,
) -> Result<Vec<Branch>, Error> {
    if specs.is_empty() {
        return Err(Error::State(
            "run_attempts needs at least one attempt".into(),
        ));
    }
    let per: Vec<TaskOptions> = specs
        .iter()
        .map(|spec| TaskOptions {
            harness: spec.harness.clone().or(options.harness.clone()),
            command: spec.command.clone().or(options.command.clone()),
            provision: spec.provision.clone(),
            budget: spec.budget.clone().unwrap_or(options.budget.clone()),
            ..options.clone()
        })
        .collect();
    let launches = per
        .iter()
        .map(|o| {
            launch(
                yard,
                o.harness.as_deref(),
                o.command.as_deref(),
                o.provider.as_ref(),
                o,
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    for launch in &launches {
        check_plan_and_goal(launch.profile, options)?;
    }
    let grant = root_grant(options, new_home_private(options))?;
    for o in &per {
        crate::provisioning::check(o.provision.as_ref(), new_home_private(o))?;
        crate::egress::check(o.provision.as_ref(), o.provider.as_ref())?;
        let guard_preset = match o.plan {
            true => Some(crate::PolicyPreset::ReadOnly),
            false => o.policy.preset(),
        };
        crate::guard::check(
            yard,
            guard_preset,
            o.provision.as_ref(),
            o.provider.as_ref(),
            o.isolated,
            None,
        )?;
    }
    let first = first_prompt(prompt, options);
    let base = resolve_base(yard, options.base.as_deref())?;
    let skills = crate::skills::fix(&yard.root, &base, &options.repository_skills);
    let store = yard.store();
    let labels: Vec<&str> = specs.iter().filter_map(|s| s.label.as_deref()).collect();
    if !labels.is_empty() && labels.len() != specs.len() {
        return Err(Error::State(
            "run_attempts needs a label for every attempt or for none".into(),
        ));
    }
    if labels.is_empty() && specs.len() > 1 {
        return Err(Error::State("several attempts need labels".into()));
    }
    let origin = if specs.len() > 1 { "fan" } else { "run" };
    let joining = crate::tasks::joining(yard, prompt, options, origin)?;
    let reserved = names::reserve(&store, &yard.root, options.name.as_deref(), prompt, &labels)?;
    let mut turns = Vec::new();
    for (index, ((name, launch), (spec, o))) in reserved
        .iter()
        .zip(launches)
        .zip(specs.iter().zip(&per))
        .enumerate()
    {
        let created = create(
            yard,
            NewBranch {
                name,
                prompt,
                profile: launch.profile,
                base: base.clone(),
                parent: None,
                check: options.check.clone(),
                command: o.command.clone(),
                home: isolated_home(yard, options, name),
                cost_baseline: None,
                provider: options.provider.clone(),
                grant: grant.clone(),
                depth: 0,
                deny: options.deny.clone(),
                unapproved_tools: options.unapproved_tools,
                skills: skills.clone(),
                user_skills: options.user_skills.clone(),
                provision: o.provision.clone(),
                workspace: options.workspace.clone(),
                seed: None,
                actor: options.actor.clone(),
                task: Some(joining.clone()),
                asked: Some(options),
            },
        )
        .and_then(|(mut record, lease)| {
            for activity in &spec.events {
                let event = crate::RecordedEvent {
                    at_ms: now_ms(),
                    activity: activity.clone(),
                };
                if let Err(error) = store.append(name, &event, Some(lease.fence())) {
                    abandon(lease, record, &error);
                    return Err(error);
                }
            }
            if let Err(error) = begin_new(yard, &mut record, &lease, options) {
                abandon(lease, record, &error);
                return Err(error);
            }
            Ok((record, lease))
        });
        match created {
            Ok((record, lease)) => turns.push((
                Turn {
                    yard,
                    record,
                    profile: launch.profile,
                    command: launch.command,
                    mode: SessionMode::Fresh,
                    prompt: &first,
                    options: o,
                    fork_source: None,
                    note: None,
                    sandbox: Default::default(),
                },
                lease,
            )),
            Err(error) => {
                for name in &reserved[index..] {
                    store.release(name);
                }
                for (turn, lease) in turns {
                    abandon(lease, turn.record, &error);
                }
                return Err(error);
            }
        }
    }
    prepare_fan(yard, options, &mut turns);
    let results: Vec<Result<Branch, Error>> = std::thread::scope(|scope| {
        let handles: Vec<_> = turns
            .into_iter()
            .map(|(turn, lease)| scope.spawn(move || engine::execute(turn, lease)))
            .collect();
        handles
            .into_iter()
            .map(|handle| match handle.join() {
                Ok(result) => result,
                Err(panic) => std::panic::resume_unwind(panic),
            })
            .collect()
    });
    results.into_iter().collect()
}

/// A fan of sandboxed branches that share a provider which can live-branch
/// and have setup to run: the setup runs once, in a sandbox prepared on the
/// first branch's worktree, which is paused and live-branched into one
/// sandbox per branch, each rebound to its own worktree and home. The first
/// branch's worktree then has what setup produced; each other branch gets a
/// copy when its turn starts ([`crate::snapshots::inherited`]). The
/// prepared sandbox is destroyed. Anything that does not work leaves the
/// branch on the ordinary path, with the reason recorded when its sandbox
/// starts. See `docs/sandbox-snapshots.md`.
fn prepare_fan(yard: &Yard, options: &TaskOptions, turns: &mut [(Turn<'_>, Lease)]) {
    use crate::placement::SandboxPlan;
    use crate::snapshots::{SandboxOrigin, SnapshotMethod};
    let setup = options
        .workspace
        .as_ref()
        .is_some_and(|w| !w.setup.is_empty());
    if turns.len() < 2 || !setup || yard.hub.scripts_denied() {
        return;
    }
    let fresh = |turns: &mut [(Turn<'_>, Lease)], why: String| {
        for (turn, _) in turns.iter_mut() {
            turn.sandbox = SandboxPlan::Fresh(format!("fan setup runs in each branch: {why}"));
        }
    };
    let Ok(Some((mut spec, provider))) = crate::placement::fan_spec(yard, &turns[0].0.record)
    else {
        return;
    };
    // A prepared environment of the fan's key already holds its setup:
    // every branch branches from it instead.
    let prepared = options.workspace.as_ref().and_then(|w| {
        let key = turns[0]
            .0
            .record
            .provider
            .as_ref()
            .map(crate::snapshots::provider_key)?;
        crate::environments::for_sandbox(&yard.root, w, &turns[0].0.record.info.worktree, &key)
    });
    if prepared.is_some() {
        return;
    }
    let capabilities = provider.capabilities();
    if !capabilities.has(branchyard_sandbox::LIVE_BRANCH) {
        return fresh(
            turns,
            "provider can't live-branch: it does not declare live branch".into(),
        );
    }
    let store = yard.store();
    let first = turns[0].0.record.info.name.clone();
    spec.name = format!("{}-fan", spec.name.chars().take(120).collect::<String>());
    // Attached to this process where the provider ties sandboxes to it, so
    // an engine that stops mid-fan leaves it nothing to clean up.
    spec.persist = false;
    if let Err(error) = provider.ensure(&spec) {
        branchyard_support::best_effort("destroy the sandbox", provider.destroy(&spec.name));
        return fresh(
            turns,
            format!("could not create the prepared sandbox: {error}"),
        );
    }
    let prepared = {
        let (turn, lease) = &mut turns[0];
        let mut recorder =
            crate::record::Recorder::fenced(&store, lease.fence(), turn.options.observer.clone());
        let runner = crate::workspace::Runner::Sandbox {
            provider: provider.as_ref(),
            name: &spec.name,
            cwd: crate::placement::WORKSPACE.to_owned(),
            mounted: true,
        };
        crate::workspace::prepare(
            yard,
            &mut turn.record,
            lease.fence(),
            &mut recorder,
            &|| lease.lost(),
            &runner,
            None,
        )
    };
    match prepared {
        Ok(Ok(())) => {}
        Ok(Err(why)) => {
            branchyard_support::best_effort("destroy the sandbox", provider.destroy(&spec.name));
            return fresh(
                turns,
                format!("its setup failed in the prepared sandbox: {why}"),
            );
        }
        Err(error) => {
            branchyard_support::best_effort("destroy the sandbox", provider.destroy(&spec.name));
            return fresh(turns, format!("its setup could not run: {error}"));
        }
    }
    // Paused, every child is captured at the same point.
    if capabilities.has(branchyard_sandbox::PAUSE) {
        branchyard_support::best_effort("pause the sandbox", provider.pause(&spec.name));
    }
    let mut children = Vec::new();
    for (turn, lease) in turns.iter() {
        let child = match crate::placement::fan_spec(yard, &turn.record) {
            // Handed to each branch's turn, which runs through a provider
            // value of its own: it must outlive this one, which destroys
            // what it holds when dropped. The turn destroys or keeps it.
            Ok(Some((child, _))) => SandboxSpec {
                image: None,
                resources: Default::default(),
                persist: true,
                ..child
            },
            _ => SandboxSpec::new(format!("{}-unplaced", turn.record.info.name)),
        };
        branchyard_support::best_effort(
            "journal the handed-over sandbox",
            crate::placement::journal_handed(yard, &turn.record, lease.fence(), &child.name),
        );
        children.push(child);
    }
    let made = provider.branch_live(&spec.name, &children);
    branchyard_support::best_effort("destroy the sandbox", provider.destroy(&spec.name));
    for (((turn, _), child), made) in turns.iter_mut().zip(children).zip(made) {
        turn.sandbox = match made {
            Ok(_) => SandboxPlan::Handed {
                name: child.name,
                origin: SandboxOrigin::Prepared {
                    branch: first.clone(),
                    method: SnapshotMethod::LiveBranch,
                },
            },
            Err(error) => SandboxPlan::Fresh(format!(
                "could not branch the fan's prepared sandbox: {error}"
            )),
        };
    }
    // Every other branch inherits the first one's setup now, before any
    // harness runs: what it produced is copied into each worktree.
    let Some((source, rest)) = turns.split_first_mut() else {
        return;
    };
    let produced = source
        .0
        .record
        .workspace
        .as_ref()
        .map(|w| w.produced.clone())
        .unwrap_or_default();
    for (turn, lease) in rest {
        let SandboxPlan::Handed { name, .. } = &turn.sandbox else {
            continue;
        };
        let inherit = crate::workspace::Inherit {
            from: first.clone(),
            worktree: Some(source.0.record.info.worktree.clone()),
            produced: produced.clone(),
            environment: None,
        };
        let runner = crate::workspace::Runner::Sandbox {
            provider: provider.as_ref(),
            name,
            cwd: crate::placement::WORKSPACE.to_owned(),
            mounted: true,
        };
        let mut recorder =
            crate::record::Recorder::fenced(&store, lease.fence(), turn.options.observer.clone());
        branchyard_support::best_effort(
            "prepare the workspace in the fan's sandbox",
            crate::workspace::prepare(
                yard,
                &mut turn.record,
                lease.fence(),
                &mut recorder,
                &|| lease.lost(),
                &runner,
                Some(&inherit),
            ),
        );
    }
}

pub(crate) fn send(
    yard: &Yard,
    name: &str,
    prompt: &str,
    options: &TaskOptions,
) -> Result<Branch, Error> {
    let prepared = prepare_send(yard, name, prompt, options, false)?;
    let prompt = prepared.prompt(prompt);
    // The edit was committed with the lease. Automatic wakes use the stored
    // provisioning rather than replaying the command that changed it.
    let mut turn_options = options.clone();
    turn_options.session_patch = None;
    engine::execute(
        Turn {
            yard,
            record: prepared.record,
            profile: prepared.profile,
            command: prepared.command,
            mode: prepared.mode,
            prompt: &prompt,
            options: &turn_options,
            fork_source: None,
            note: prepared.note,
            sandbox: Default::default(),
        },
        prepared.lease,
    )
}

/// A send checked and recorded as running under its lease, ready to
/// execute.
pub(crate) struct Prepared {
    pub record: Record,
    pub lease: Lease,
    pub profile: &'static Profile,
    pub command: Vec<String>,
    pub mode: SessionMode,
    /// Recorded as a warning when the turn starts.
    pub note: Option<String>,
}

impl Prepared {
    /// The prompt to submit: `prompt`, after the summary a rewind left for
    /// a fresh session, if any.
    pub fn prompt(&self, prompt: &str) -> String {
        let prompt = match &self.record.lost {
            Some(note) if note.starts_with(crate::wake::RECOVERED_OPEN) => {
                format!("{note}{prompt}")
            }
            _ => prompt.to_owned(),
        };
        match &self.record.context {
            Some(context) => crate::checkpoint::compose(context, &prompt),
            None => prompt,
        }
    }
}

/// The prompt `by send --retry` submits again: that of `record`'s last turn
/// recovery found cut off, kept until a prompt reaches its harness.
pub(crate) fn retry_prompt(record: &Record) -> Result<String, Error> {
    record.retry.clone().ok_or_else(|| {
        let name = &record.info.name;
        Error::Denied(format!(
            "{name} has no cut-off turn to retry: --retry submits again the prompt of a turn \
             its engine stopped in, or that failed before its harness had it, until a prompt \
             reaches its harness. Send it a prompt instead, `by send {name} \"<prompt>\"`"
        ))
    })
}

/// Check that `name` can continue its session, and mark it running under
/// a new lease. Refused while an engine runs a turn on it; a turn left by
/// an engine that stopped is recovered first. `idle` also refuses a branch
/// whose status says it is running a turn.
pub(crate) fn prepare_send(
    yard: &Yard,
    name: &str,
    prompt: &str,
    options: &TaskOptions,
    idle: bool,
) -> Result<Prepared, Error> {
    let start = match idle {
        true => Start::Idle,
        false => Start::Send,
    };
    prepare(yard, name, prompt, options, start)?.ok_or_else(|| Error::Running(name.to_owned()))
}

/// [`prepare_send`] for an approval or a re-plan (`crate::plan`): only a
/// branch awaiting plan approval, whose plan moves as `decision` says in the write
/// that takes the lease, so no crash leaves the turn started and the plan
/// awaiting. `None` when it awaits no such decision, or no longer does.
pub(crate) fn prepare_plan(
    yard: &Yard,
    name: &str,
    prompt: &str,
    options: &TaskOptions,
    decision: &crate::plan::Decision,
) -> Result<Option<Prepared>, Error> {
    prepare(yard, name, prompt, options, Start::Plan(decision))
}

/// The automatic wake of a branch waiting on its children
/// (`crate::wake`): [`prepare_send`], started only if the branch is still
/// parked, in a compare-and-swap. `None` when it no longer is.
pub(crate) fn prepare_wake(
    yard: &Yard,
    name: &str,
    prompt: &str,
    options: &TaskOptions,
) -> Result<Option<Prepared>, Error> {
    prepare(yard, name, prompt, options, Start::Wake)
}

/// Why a turn starts, which decides the branches it may start on.
#[derive(Clone, Copy)]
enum Start<'a> {
    Send,
    /// A send that also refuses a branch whose status says it is running.
    Idle,
    Plan(&'a crate::plan::Decision),
    Wake,
}

/// Prepare a turn from the branch as it is when its lease is taken: another
/// engine's change in between starts the preparation over.
fn prepare(
    yard: &Yard,
    name: &str,
    prompt: &str,
    options: &TaskOptions,
    start: Start<'_>,
) -> Result<Option<Prepared>, Error> {
    loop {
        match prepare_once(yard, name, prompt, options, start)? {
            Attempt::Ready(prepared) => return Ok(Some(*prepared)),
            Attempt::NotParked => return Ok(None),
            Attempt::Changed => {}
        }
    }
}

/// What [`prepare_once`] came to.
enum Attempt {
    Ready(Box<Prepared>),
    /// Not in the state [`Start::Wake`] or [`Start::Plan`] starts from.
    NotParked,
    /// Another engine changed the branch meanwhile.
    Changed,
}

/// `prompt` is what the turn was asked for. It is stored with the lease, so
/// an engine that stops before submitting it leaves it for `--retry`.
fn prepare_once(
    yard: &Yard,
    name: &str,
    prompt: &str,
    options: &TaskOptions,
    start: Start<'_>,
) -> Result<Attempt, Error> {
    let wake = matches!(start, Start::Wake);
    let decision = match start {
        Start::Plan(decision) => Some(decision),
        _ => None,
    };
    let plan = decision.is_some();
    if let Some(patch) = &options.session_patch {
        if plan || wake {
            return Err(Error::Denied(
                "session_patch is only supported by send".into(),
            ));
        }
        patch.check().map_err(Error::Denied)?;
        if options.provision.is_some() {
            return Err(Error::Denied(
                "session_patch and provision are mutually exclusive".into(),
            ));
        }
    }
    let store = yard.store();
    recover::stale(yard, name)?;
    let mut record = store.read(name)?;
    let seen = record.clone();
    // What is still held after recovery belongs to a live engine.
    if store.backend().leases()?.iter().any(|l| l.branch == name) {
        return Err(Error::Running(name.to_owned()));
    }
    if decision.is_some_and(|decision| !decision.is_awaited(&record)) {
        return Ok(Attempt::NotParked);
    }
    if !matches!(start, Start::Send) && record.info.status == BranchStatus::Running {
        return Err(Error::Running(name.to_owned()));
    }
    match &record.info.status {
        BranchStatus::WaitingOnChildren => {}
        _ if wake => return Ok(Attempt::NotParked),
        BranchStatus::Waiting => {
            return Err(Error::Denied(format!(
                "{name} is waiting for its prerequisites and has not started; it starts when \
                 they settle, or change its dependencies with a graph proposal"
            )))
        }
        BranchStatus::Blocked { reason } => {
            return Err(Error::Denied(format!(
                "{name} never started and is blocked: {reason}; remove or replace the \
                 dependency with a graph proposal to start it"
            )))
        }
        // Settled for good: it holds no slot and only what it spent of its
        // parent's budget because it never runs again.
        BranchStatus::Discarded { reason } => {
            return Err(Error::Denied(format!(
                "{name} was discarded ({reason}) and runs no more turns; `by rm {name}` \
                 removes it"
            )))
        }
        BranchStatus::AwaitingPlanApproval if !plan => {
            return Err(Error::Denied(format!(
                "{name}'s plan awaits approval; approve it (by plan approve {name}) or reject \
                 it (by plan reject {name} [--replan]) before sending it anything"
            )))
        }
        _ => {}
    }
    let decided = match (decision, record.plan.as_mut()) {
        (Some(decision), Some(plan)) => plan.decide(decision),
        _ => Vec::new(),
    };
    let profile = profiles::by_id(&record.info.profile)
        .ok_or_else(|| Error::UnknownHarness(record.info.profile.clone()))?;
    if let Some(id) = &options.harness {
        if harness::select(Some(id))?.id != profile.id {
            return Err(Error::Unsupported(format!(
                "{name} runs {}; a send cannot change its harness",
                profile.id
            )));
        }
    }
    // A branch none of whose turns submitted a prompt has no conversation
    // to continue, such as one cancelled before its harness opened a
    // session: it starts a fresh one, and says so.
    let (mode, note) = match record.info.session.as_deref().and_then(NativeSession::new) {
        Some(session) => {
            if !profile.driver().capabilities().resume {
                return Err(Error::Unsupported(format!(
                    "{} cannot resume a session",
                    profile.id
                )));
            }
            (SessionMode::Resume(session), None)
        }
        None if record.context.is_some() => (
            SessionMode::Fresh,
            Some(format!(
                "{name}'s harness session cannot be continued (it was rewound to a checkpoint \
                 the session cannot continue from, or reincarnated in place); this turn starts \
                 a fresh session whose prompt begins with a summary of the turns before it"
            )),
        ),
        None if record.checkpoint == Some(0) && record.info.turns > 0 => (
            SessionMode::Fresh,
            Some(format!(
                "{name} was rewound to its base; this turn starts a fresh session with only \
                 this prompt"
            )),
        ),
        None if record.info.turns == 0 => (
            SessionMode::Fresh,
            Some(format!(
                "{name} has no harness session to resume, and no earlier turn submitted a \
                 prompt; this turn starts a fresh session with only this prompt"
            )),
        ),
        // Its turns ran, but its harness never recorded a session before
        // its engine stopped: start a fresh one that begins with every
        // prompt it was given, so the task is not lost with the session.
        None => {
            let events = record::read(&store, name)?;
            record.context = Some(crate::checkpoint::lost_session_summary(name, &events));
            (
                SessionMode::Fresh,
                Some(format!(
                    "{name} has no harness session to resume: its harness never recorded \
                     one before its turn was cut off. This turn starts a fresh session whose \
                     prompt begins with every prompt it was given before"
                )),
            )
        }
    };
    if options.command.is_some() {
        record.command = options.command.clone();
    }
    // Wakes use the stored allocation target. Their options retain the
    // caller's provider only as evidence for the admission callback.
    if !wake && options.provider.is_some() {
        record.provider = options.provider.clone();
    }
    yard.admit_turn(&record, options)?;
    record.managed_sandbox |= crate::sandboxplex::enabled();
    // A branch started with the opt-out keeps it for its later turns.
    let inherited;
    let options = match record.unapproved_tools && !options.unapproved_tools {
        true => {
            inherited = TaskOptions {
                unapproved_tools: true,
                ..options.clone()
            };
            &inherited
        }
        false => options,
    };
    // The policy the turn runs under, with the branch's stored and
    // inherited denials, and the branch's own home as provisioning will
    // have it: its home, or the one a sandbox gets below.
    let composing = TaskOptions {
        policy: crate::delegation::effective_policy(&record, &options.policy),
        ..options.clone()
    };
    harness::check_composition(
        profile,
        &composing,
        record.home.is_some() || placement::sandboxed(record.provider.as_ref()),
        &yard.approval_settings(),
    )?;
    let command = harness::command(profile, record.command.as_deref());
    placement::check(yard, record.provider.as_ref())?;
    if !placement::sandboxed(record.provider.as_ref()) {
        harness::check_available(profile.harness, &command)?;
    } else if record.home.is_none() {
        let home = store.home(name);
        std::fs::create_dir_all(&home)?;
        record.home = Some(home);
    }
    // What `by show` says about where it runs: kept in step with the
    // fields the turn uses, and set for a record from before it was kept.
    record.info.provider = crate::providers::label_of(record.provider.as_ref());
    record.info.isolated = record.home.is_some() && !placement::sandboxed(record.provider.as_ref());
    let make = never_made(yard, &record)?;
    if !make && !record.info.worktree.is_dir() {
        return Err(Error::State(format!(
            "{name}'s worktree {} is missing",
            record.info.worktree.display()
        )));
    }
    if options.check.is_some() {
        record.check = options.check.clone();
        record.check_inherited = false;
    }
    let asked = match (&options.provision, &options.session_patch) {
        (Some(spec), _) => Some(spec.clone()),
        (None, Some(patch)) => {
            let mut spec = record.provision.clone().unwrap_or_default();
            if let Some(model) = &patch.model {
                spec.model = Some(model.clone());
            }
            if let Some(effort) = patch.effort {
                spec.effort = Some(effort);
            }
            Some(spec)
        }
        (None, None) => None,
    };
    if let Some(asked) = asked {
        // When the caller only updated `guard`, keep the rest of the branch's
        // stored provisioning intact (secrets, model, network, etc.).
        let merged = if asked.guard.is_some()
            && asked
                == (crate::Provisioning {
                    guard: asked.guard,
                    ..Default::default()
                }) {
            let mut spec = record.provision.clone().unwrap_or_default();
            spec.guard = asked.guard;
            spec
        } else {
            let mut spec = same_model(name, &record, asked)?;
            if spec.guard.is_none() {
                spec.guard = record.provision.as_ref().and_then(|p| p.guard);
            }
            spec
        };
        let mut spec = merged;
        // A delegated child's connectors stay within its parent's grant,
        // whoever sends it.
        // So do its network policy and file guard enforcement.
        if let (Some(parent), true) = (&record.info.parent, record.info.depth > 0) {
            let parent_spec = store.read(parent).ok().and_then(|p| p.provision);
            let parent_grant = parent_spec
                .as_ref()
                .map(|p| p.connectors.clone())
                .unwrap_or_default();
            spec.connectors =
                branchyard_provision::connectors::narrow(Some(&spec.connectors), &parent_grant)
                    .map_err(|why| Error::Denied(format!("{name}: {why}")))?;
            let asked = spec
                .network
                .clone()
                .or_else(|| record.provision.as_ref().and_then(|p| p.network.clone()));
            spec.network = branchyard_provision::network::narrow(
                asked.as_ref(),
                parent_spec.as_ref().and_then(|p| p.network.as_ref()),
            )
            .map_err(|why| Error::Denied(format!("{name}: {why}")))?;
            spec.guard = branchyard_provision::narrow_guard(
                spec.guard,
                parent_spec.as_ref().and_then(|p| p.guard),
            )
            .map_err(|why| Error::Denied(format!("{name}: {why}")))?;
            // And its models.
            let asked = spec
                .models
                .clone()
                .or_else(|| record.provision.as_ref().and_then(|p| p.models.clone()));
            spec.models = branchyard_provision::models::narrow(
                asked.as_ref(),
                parent_spec.as_ref().and_then(|p| p.models.as_ref()),
            )
            .map_err(|why| Error::Denied(format!("{name}: {why}")))?;
            // And its approvals, which may only be stricter.
            spec.approvals = branchyard_provision::approvals::narrow(
                spec.approvals.as_ref(),
                parent_spec.as_ref().and_then(|p| p.approvals.as_ref()),
            );
        }
        record.provision = Some(spec);
    }
    record.info.model = record.provision.as_ref().and_then(|p| p.model.clone());
    crate::provisioning::check(record.provision.as_ref(), record.home.is_some())?;
    crate::egress::check(record.provision.as_ref(), record.provider.as_ref())?;
    let guard_preset = if record
        .plan
        .as_ref()
        .is_some_and(|p| p.phase == crate::plan::PlanPhase::Planning)
    {
        Some(crate::PolicyPreset::ReadOnly)
    } else {
        composing.policy.preset()
    };
    crate::guard::check(
        yard,
        guard_preset,
        record.provision.as_ref(),
        record.provider.as_ref(),
        record.home.is_some(),
        Some(&record.info.worktree),
    )?;
    // A delegated child keeps the envelope and seats its parent gave it.
    if let (Some(envelope), 0) = (&options.delegation, record.info.depth) {
        if !crate::sandboxplex::enabled() {
            crate::projection::tools(options)?;
        }
        if let Some(seats) = &options.seats {
            seats.validate()?;
            seats.check_provisioning(record.home.is_some())?;
        }
        record.grant = Some(match record.grant.take() {
            Some(grant) => Grant {
                envelope: envelope.clone(),
                seats: options.seats.clone().or(grant.seats),
                ..grant
            },
            None => Grant {
                seats: options.seats.clone(),
                ..Grant::root(envelope.clone())
            },
        });
    } else if options.seats.is_some() {
        return Err(match record.info.depth {
            0 => seats_need_delegation(),
            _ => Error::Denied(format!(
                "{name} is a delegated child; its seats come from its parent's rig"
            )),
        });
    }
    // A turn after one its engine lost starts by saying so.
    if let Some(reason) = record.lost.take() {
        record.lost = Some(match reason.starts_with(crate::wake::RECOVERED_OPEN) {
            true => reason,
            false => crate::wake::recovered_note(&store, &record, &reason),
        });
    }
    // A wake of a branch parked merged keeps merged too, when it changes
    // nothing.
    let held = match &record.info.status {
        BranchStatus::WaitingOnChildren => record.parked.as_ref().map(|p| &p.ended),
        status => Some(status),
    };
    record.merged = held
        .filter(|status| matches!(status, BranchStatus::Merged { .. }))
        .cloned();
    record.info.status = BranchStatus::Running;
    // Written with the lease below.
    record.retry = Some(prompt.to_owned());
    record.stopped = false;
    crate::delegation::remember_limits(&mut record, &options.budget);
    // A turn something other than a wake starts resets the count of
    // automatic wakes; a wake adds one.
    record.parked = None;
    record.wakes = match wake {
        true => record.wakes.saturating_add(1),
        false => 0,
    };
    // A cancel is bound to the turn it was asked of, so one meant for an
    // earlier turn cannot stop this one.
    let lease = match store.acquire_saying(&seen, &record, &decided) {
        Ok(Taken::Granted(lease)) => lease,
        Ok(Taken::Changed) => return Ok(Attempt::Changed),
        // Another engine woke it.
        Ok(Taken::Stale) | Err(Error::Running(_)) if wake => return Ok(Attempt::NotParked),
        Ok(Taken::Stale) => return Err(Error::Running(name.to_owned())),
        Err(error) => return Err(error),
    };
    // Its first turn never ran and left no worktree: this one makes it. A
    // worktree that cannot be made leaves the record `Failed`, which the
    // engine records as this turn's end.
    let (record, lease) = match make {
        true => materialize(yard, record, lease)?,
        false => {
            restore_unsynced(yard, &record, lease.fence(), crate::proc::booted_ms())?;
            (record, lease)
        }
    };
    if let Some(observer) = &options.observer {
        for event in decided {
            record::observe(
                observer,
                &crate::BranchEvent {
                    branch: name.to_owned(),
                    activity: event.activity,
                },
            );
        }
    }
    Ok(Attempt::Ready(Box::new(Prepared {
        record,
        lease,
        profile,
        command,
        mode,
        note,
    })))
}

/// A send's provisioning keeps the session on the model and reasoning
/// effort it started with: unset, they are the branch's; a different model
/// is refused once a turn has run, since switching models mid-session is
/// not a continuation (reincarnate or fork with a fresh session instead).
fn same_model(name: &str, record: &Record, mut asked: Provisioning) -> Result<Provisioning, Error> {
    let had = record.provision.as_ref();
    match (had.and_then(|p| p.model.as_deref()), asked.model.as_deref()) {
        (Some(have), Some(want)) if have != want && record.info.turns > 0 => {
            return Err(Error::Unsupported(format!(
                "{name}'s session runs model {have}; a send cannot switch it to {want} \
                 mid-branch (reincarnate it with the other model instead)"
            )))
        }
        (Some(have), None) => asked.model = Some(have.to_owned()),
        _ => {}
    }
    if asked.effort.is_none() {
        asked.effort = had.and_then(|p| p.effort);
    }
    // A branch on the model gateway stays on it: its key never enters the
    // harness's reach, and its cost stays metered.
    if asked.models.is_none() {
        asked.models = had.and_then(|p| p.models.clone());
    }
    // So does a branch's approval policy, unless a send replaces it.
    if asked.approvals.is_none() {
        asked.approvals = had.and_then(|p| p.approvals.clone());
    }
    // And its connector grant: a send that names none keeps it, so a
    // provisioning that only changes the effort does not take a child's
    // connectors away.
    if asked.connectors.is_empty() {
        asked.connectors = had.map(|p| p.connectors.clone()).unwrap_or_default();
    }
    Ok(asked)
}

pub(crate) fn fork(
    yard: &Yard,
    name: &str,
    prompt: &str,
    fresh_session: bool,
    at: Option<u32>,
    options: &TaskOptions,
) -> Result<Branch, Error> {
    if options.session_patch.is_some() {
        return Err(Error::Denied(
            "session_patch is only supported by send".into(),
        ));
    }
    let store = yard.store();
    let parent = match at {
        // That is there, wherever the branch is now.
        Some(_) => crate::candidate::shown(yard, name)?,
        None => crate::candidate::current(yard, name)?,
    };
    crate::sandbox_delegation::check_fork(&parent)?;
    // At a checkpoint: its commit, and what the parent's events say of it.
    let checkpoint = match at {
        Some(turn) => {
            let events = record::read(&store, name)?;
            let list = crate::checkpoint::recorded(&events);
            let commit = crate::checkpoint::target_commit(yard, &parent, &list, turn)?;
            Some((turn, commit, list, events))
        }
        None => None,
    };
    let base = match &checkpoint {
        Some((_, commit, _, _)) => commit.clone(),
        None => {
            parent
                .info
                .candidate
                .clone()
                .ok_or_else(|| Error::NoCandidate(name.to_owned()))?
                .commit
        }
    };
    let parent_profile = profiles::by_id(&parent.info.profile)
        .ok_or_else(|| Error::UnknownHarness(parent.info.profile.clone()))?;
    let profile = match &options.harness {
        Some(id) => harness::select(Some(id))?,
        None => parent_profile,
    };
    let same = profile.id == parent_profile.id;
    let session = parent.info.session.as_deref().and_then(NativeSession::new);
    let unsupported = if !same {
        Some(format!(
            "a {} conversation cannot be forked into {}",
            parent_profile.id, profile.id
        ))
    } else if !profile.driver().capabilities().fork {
        Some(format!("{} cannot fork a session", profile.id))
    } else {
        None
    };
    let refusal = match (&unsupported, &session) {
        (Some(reason), _) => Some(reason.clone()),
        (None, None) => Some(format!("{name} has no harness session to fork")),
        (None, Some(_)) => None,
    };
    // At a checkpoint the session forks natively only if it ended there;
    // otherwise the fork starts fresh with a summary, and says so.
    let continuity = checkpoint.as_ref().map(|(turn, commit, list, events)| {
        let supported = match &unsupported {
            Some(reason) => Err(reason.clone()),
            None => Ok(()),
        };
        let continuity = crate::checkpoint::continuity(list, *turn, supported);
        let context = crate::checkpoint::summary(name, events, list, *turn, commit, &continuity);
        (*turn, commit.clone(), continuity, context)
    });
    let mode = match (&continuity, refusal, session) {
        (Some((_, _, crate::SessionContinuity::Native { session }, _)), _, _) => {
            SessionMode::Fork(NativeSession::new(session).ok_or_else(|| {
                Error::State(format!(
                    "{name}'s recorded session {session:?} is not usable"
                ))
            })?)
        }
        (Some(_), _, _) => SessionMode::Fresh,
        (None, None, Some(session)) => SessionMode::Fork(session),
        (None, Some(_), _) | (None, None, None) if fresh_session => SessionMode::Fresh,
        (None, Some(reason), _) => {
            return Err(Error::Unsupported(format!(
                "{reason}; pass --fresh-session (fresh_session in the SDK and the HTTP API) \
                 to start a new session on its candidate"
            )))
        }
        (None, None, None) => unreachable!("a missing session is a refusal"),
    };
    let forking = matches!(mode, SessionMode::Fork(_));
    let command = match (&options.command, same) {
        (Some(command), _) => Some(command.clone()),
        (None, true) => parent.command.clone(),
        (None, false) => None,
    };
    // A branch started with the opt-out passes it on.
    let inherited;
    let options = match parent.unapproved_tools && !options.unapproved_tools {
        true => {
            inherited = TaskOptions {
                unapproved_tools: true,
                ..options.clone()
            };
            &inherited
        }
        false => options,
    };
    let provider = options.provider.clone().or(parent.provider.clone());
    // A forked session shares its parent's home.
    let private_home = options.isolated
        || placement::sandboxed(provider.as_ref())
        || (forking && parent.home.is_some());
    // With the parent's stored and inherited denials, which the fork keeps.
    let composing = TaskOptions {
        policy: crate::delegation::effective_policy(&parent, &options.policy),
        ..options.clone()
    };
    harness::check_composition(profile, &composing, private_home, &yard.approval_settings())?;
    let launch_command = harness::command(profile, command.as_deref());
    yard.admit_provider(provider.as_ref(), options)?;
    placement::check(yard, provider.as_ref())?;
    if !placement::sandboxed(provider.as_ref()) {
        harness::check_available(
            options.harness.as_deref().unwrap_or(profile.harness),
            &launch_command,
        )?;
    }
    let private =
        options.isolated || parent.home.is_some() || placement::sandboxed(provider.as_ref());
    let grant = root_grant(options, private)?;
    // Checked before the name is reserved, so a refusal holds no name. The
    // fork has a private home when its parent had one, when it runs
    // isolated, or when its provider is a sandbox (`create` gives it one).
    let provision = match (&options.provision, &parent.provision) {
        (Some(asked), Some(inherited))
            if *asked
                == (crate::Provisioning {
                    guard: asked.guard,
                    ..Default::default()
                }) =>
        {
            let mut spec = inherited.clone();
            spec.guard = asked.guard;
            Some(spec)
        }
        (Some(asked), Some(inherited)) => {
            let mut spec = asked.clone();
            if spec.guard.is_none() {
                spec.guard = inherited.guard;
            }
            Some(spec)
        }
        (Some(asked), None) => Some(asked.clone()),
        (None, Some(inherited)) => Some(inherited.clone()),
        (None, None) => None,
    };
    crate::provisioning::check(provision.as_ref(), private)?;
    crate::egress::check(provision.as_ref(), provider.as_ref())?;
    let guard_preset = match options.plan {
        true => Some(crate::PolicyPreset::ReadOnly),
        false => composing.policy.preset(),
    };
    crate::guard::check(
        yard,
        guard_preset,
        provision.as_ref(),
        provider.as_ref(),
        options.isolated || parent.home.is_some(),
        None,
    )?;
    let joining = crate::tasks::joining_fork(yard, name, at, prompt, options)?;
    let reserved =
        names::reserve(&store, &yard.root, options.name.as_deref(), prompt, &[])?.remove(0);
    // A forked session lives in the parent's home when it ran isolated.
    let home = match (&parent.home, forking) {
        (Some(home), true) => Some(home.clone()),
        _ if options.isolated || parent.home.is_some() => Some(store.home(&reserved)),
        _ => None,
    };
    let cost_baseline = match (forking, parent.info.cost_usd, parent.cost_baseline) {
        (false, _, _) | (true, None, None) => None,
        (true, own, baseline) => Some(own.unwrap_or(0.0) + baseline.unwrap_or(0.0)),
    };
    // The fork's first sandbox, from the parent's provider snapshot at its
    // base when there is one (`crate::snapshots`), on the same provider.
    let seed = match provider == parent.provider {
        true => crate::snapshots::seed(&parent, at.or(parent.checkpoint.filter(|n| *n > 0)), &base),
        false => None,
    };
    let record = create(
        yard,
        NewBranch {
            name: &reserved,
            prompt,
            profile,
            base,
            parent: Some(name.to_owned()),
            check: options.check.clone().or(parent.check.clone()),
            command,
            home,
            cost_baseline,
            provider,
            grant,
            depth: 0,
            deny: with_denials(&parent.deny, &options.deny),
            unapproved_tools: options.unapproved_tools || parent.unapproved_tools,
            skills: parent.skills.clone(),
            user_skills: parent.user_skills.clone(),
            provision,
            workspace: options
                .workspace
                .clone()
                .or_else(|| parent.workspace.as_ref().map(|w| w.spec.clone())),
            seed,
            actor: options.actor.clone().or(parent.actor.clone()),
            task: Some(joining),
            asked: Some(options),
        },
    )
    .inspect_err(|_| store.release(&reserved))?;
    let (record, lease) = record;
    let mut note = None;
    let mut composed = prompt.to_owned();
    if let Some((turn, commit, continuity, context)) = continuity {
        if !continuity.native() {
            note = Some(format!(
                "forked from {name} at checkpoint {turn}; this branch {}",
                continuity.describe()
            ));
        }
        if let Some(context) = &context {
            composed = crate::checkpoint::compose(context, prompt);
        }
        let event = crate::RecordedEvent {
            at_ms: now_ms(),
            activity: crate::Activity::ForkedAt {
                branch: name.to_owned(),
                turn,
                commit,
                session: continuity,
            },
        };
        if let Err(error) = store.append(&reserved, &event, Some(lease.fence())) {
            abandon(lease, record, &error);
            return Err(error);
        }
    }
    engine::execute(
        Turn {
            yard,
            record,
            profile,
            command: launch_command,
            mode,
            prompt: &composed,
            options,
            fork_source: forking.then(|| parent.info.worktree.clone()),
            note,
            sandbox: Default::default(),
        },
        lease,
    )
}

/// A new branch from `name`'s latest candidate, always with a fresh session
/// and a generated handoff brief as its first prompt. Marks `name`
/// `superseded_by` the new branch, best-effort. See `docs/lifecycle.md`.
pub(crate) fn reincarnate(yard: &Yard, name: &str, options: &TaskOptions) -> Result<Branch, Error> {
    reincarnate_with(yard, name, options, Reincarnation::default())
}

/// How [`reincarnate_with`] differs from a plain reincarnation.
#[derive(Default)]
pub(crate) struct Reincarnation {
    /// Start from the branch's base when it has no candidate, with its
    /// original prompt when no turn of it submitted one, instead of
    /// refusing.
    pub from_base: bool,
    /// What the new name is a slug of, instead of the original prompt.
    pub stem: Option<String>,
    /// Recorded on the new branch before its turn.
    pub events: Vec<crate::Activity>,
    /// Why, for the handoff brief when the status does not say it.
    pub why: Option<String>,
}

/// [`reincarnate`], as a failover (`crate::fleet`) needs it.
pub(crate) fn reincarnate_with(
    yard: &Yard,
    name: &str,
    options: &TaskOptions,
    how: Reincarnation,
) -> Result<Branch, Error> {
    if options.session_patch.is_some() {
        return Err(Error::Denied(
            "session_patch is only supported by send".into(),
        ));
    }
    let store = yard.store();
    let parent = crate::candidate::current(yard, name)?;
    crate::sandbox_delegation::check_fork(&parent)?;
    let candidate = match (parent.info.candidate.clone(), how.from_base) {
        (Some(candidate), _) => Some(candidate),
        (None, true) => None,
        (None, false) => return Err(Error::NoCandidate(name.to_owned())),
    };
    let parent_profile = profiles::by_id(&parent.info.profile)
        .ok_or_else(|| Error::UnknownHarness(parent.info.profile.clone()))?;
    let profile = match &options.harness {
        Some(id) => harness::select(Some(id))?,
        None => parent_profile,
    };
    let command = match (&options.command, profile.id == parent_profile.id) {
        (Some(command), _) => Some(command.clone()),
        (None, true) => parent.command.clone(),
        (None, false) => None,
    };
    // A branch started with the opt-out passes it on.
    let inherited;
    let options = match parent.unapproved_tools && !options.unapproved_tools {
        true => {
            inherited = TaskOptions {
                unapproved_tools: true,
                ..options.clone()
            };
            &inherited
        }
        false => options,
    };
    let provider = options.provider.clone().or(parent.provider.clone());
    // With the parent's stored and inherited denials, which carry over.
    let composing = TaskOptions {
        policy: crate::delegation::effective_policy(&parent, &options.policy),
        ..options.clone()
    };
    harness::check_composition(
        profile,
        &composing,
        options.isolated || placement::sandboxed(provider.as_ref()),
        &yard.approval_settings(),
    )?;
    let launch_command = harness::command(profile, command.as_deref());
    yard.admit_provider(provider.as_ref(), options)?;
    placement::check(yard, provider.as_ref())?;
    if !placement::sandboxed(provider.as_ref()) {
        harness::check_available(
            options.harness.as_deref().unwrap_or(profile.harness),
            &launch_command,
        )?;
    }
    let private = options.isolated || placement::sandboxed(provider.as_ref());
    let grant = root_grant(options, private)?;
    let provision = options.provision.clone().or(parent.provision.clone());
    crate::provisioning::check(provision.as_ref(), private)?;
    let brief = match &candidate {
        Some(candidate) => {
            handoff_brief(&store, name, &parent, candidate, profile, parent_profile)?
        }
        // Nothing to hand off: no turn of it submitted a prompt.
        None if parent.info.turns == 0 => parent.info.prompt.clone(),
        None => base_brief(
            &store,
            name,
            &parent,
            profile,
            parent_profile,
            how.why.as_deref(),
        )?,
    };
    let reserved = names::reserve(
        &store,
        &yard.root,
        options.name.as_deref(),
        how.stem.as_deref().unwrap_or(&parent.info.prompt),
        &[],
    )?
    .remove(0);
    // A reincarnation never continues a session, so it never shares its
    // parent's home unless isolation or a sandbox provider asks for one.
    let home = private.then(|| store.home(&reserved));
    let asked = TaskOptions {
        result: options.result.clone().or(parent.result_contract.clone()),
        ..options.clone()
    };
    let record = create(
        yard,
        NewBranch {
            name: &reserved,
            prompt: &brief,
            profile,
            base: candidate
                .as_ref()
                .map_or(parent.info.base.clone(), |c| c.commit.clone()),
            parent: Some(name.to_owned()),
            check: options.check.clone().or(parent.check.clone()),
            command,
            home,
            cost_baseline: None,
            provider,
            grant,
            depth: 0,
            deny: with_denials(&parent.deny, &options.deny),
            unapproved_tools: options.unapproved_tools || parent.unapproved_tools,
            skills: parent.skills.clone(),
            user_skills: parent.user_skills.clone(),
            provision,
            workspace: options
                .workspace
                .clone()
                .or_else(|| parent.workspace.as_ref().map(|w| w.spec.clone())),
            seed: None,
            actor: options.actor.clone().or(parent.actor.clone()),
            task: Some(crate::tasks::joining_fork(
                yard,
                name,
                None,
                &parent.info.prompt,
                options,
            )?),
            asked: Some(&asked),
        },
    )
    .inspect_err(|_| store.release(&reserved))?;
    let (record, lease) = record;
    if let Some(contract) = &record.result_contract {
        if let Err(error) = contract
            .check()
            .and_then(|()| store.write_fenced(&record, lease.fence()))
        {
            abandon(lease, record, &error);
            return Err(error);
        }
    }
    let brief = crate::contract::prompt(&brief, record.result_contract.as_ref());
    let new_name = record.info.name.clone();
    for activity in how.events {
        let event = crate::RecordedEvent {
            at_ms: now_ms(),
            activity,
        };
        if let Err(error) = store.append(&new_name, &event, Some(lease.fence())) {
            abandon(lease, record, &error);
            return Err(error);
        }
    }
    // Best-effort and informational only: never blocks the new branch from
    // starting. Under the old branch's lease, so that it undoes nothing
    // another engine is writing there.
    branchyard_support::best_effort(
        "mark the old branch as superseded",
        crate::ops::hold(yard, name).and_then(|(mut old, lease)| {
            old.info.superseded_by = Some(new_name);
            store.write_fenced(&old, lease.fence())
        }),
    );
    engine::execute(
        Turn {
            yard,
            record,
            profile,
            command: launch_command,
            mode: SessionMode::Fresh,
            prompt: &brief,
            options,
            fork_source: None,
            note: Some(format!(
                "reincarnated from {name} with a fresh session and a handoff brief"
            )),
            sandbox: Default::default(),
        },
        lease,
    )
}

/// The first prompt for a branch failed over from one that ran turns but
/// left no candidate: the original task, what it last said, and why.
fn base_brief(
    store: &crate::state::Store,
    name: &str,
    parent: &Record,
    profile: &Profile,
    parent_profile: &Profile,
    why: Option<&str>,
) -> Result<String, Error> {
    // Its last message is part of the brief: a log that cannot be read stops
    // the restart rather than starting the branch over from a thinner brief.
    let events = record::read(store, name)
        .map_err(|e| e.could_not(format_args!("read the log of {name} for its brief")))?;
    let last = delegation::last_message(&events);
    let mut brief = format!(
        "{name} is being restarted with {}: do its task in a fresh session.\n\n\
         ## Original task\n{}\n\n\
         ## Progress so far\n{} turn(s) with {}, which left no changes.\n",
        profile.id, parent.info.prompt, parent.info.turns, parent_profile.id,
    );
    if !last.is_empty() {
        brief.push_str(&format!("\n## Its last message\n{last}\n"));
    }
    if let Some(why) = why {
        brief.push_str(&format!("\n## Why it was restarted\n{why}\n"));
    }
    brief.push_str("\nStart from the repository as it is and do the task.");
    Ok(brief)
}

/// The first prompt for a reincarnated branch: the original task, turns so
/// far, its last message, the latest candidate's diffstat, and why it was
/// reincarnated.
fn handoff_brief(
    store: &crate::state::Store,
    name: &str,
    parent: &Record,
    candidate: &CandidateInfo,
    profile: &Profile,
    parent_profile: &Profile,
) -> Result<String, Error> {
    // As in `base_brief`: no log, no handoff.
    let events = record::read(store, name)
        .map_err(|e| e.could_not(format_args!("read the log of {name} for its brief")))?;
    let last = delegation::last_message(&events);
    let mut brief = format!(
        "Continue {name}'s work in a fresh session.\n\n\
         ## Original task\n{}\n\n\
         ## Progress so far\n{} turn(s) completed with {}.\n\n\
         ## Latest candidate\n{} ({} file(s) changed, +{} -{})\n",
        parent.info.prompt,
        parent.info.turns,
        parent_profile.id,
        candidate.commit,
        candidate.files_changed,
        candidate.insertions,
        candidate.deletions,
    );
    if profile.id != parent_profile.id {
        brief.push_str(&format!(
            "\nThis run switches harness from {} to {}.\n",
            parent_profile.id, profile.id
        ));
    }
    if !last.is_empty() {
        brief.push_str(&format!("\n## Its last message\n{last}\n"));
    }
    match &parent.info.status {
        BranchStatus::Failed { reason } => brief.push_str(&format!(
            "\n## Why it was reincarnated\nIts last turn failed: {reason}\n"
        )),
        BranchStatus::BudgetExceeded { limit } => brief.push_str(&format!(
            "\n## Why it was reincarnated\nIts last turn hit its {limit} limit.\n"
        )),
        BranchStatus::Interrupted => {
            brief.push_str("\n## Why it was reincarnated\nIts last turn was interrupted.\n")
        }
        _ => {}
    }
    brief.push_str(
        "\nThe working tree is as the last turn left it; check it (`git status`, `git log`) \
         before going on. Pick up from the candidate above and continue the task.",
    );
    Ok(brief)
}

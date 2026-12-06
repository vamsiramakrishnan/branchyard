//! The trigger dispatcher inside a server or `by worker`: the [`Hub`]
//! routes and the dispatcher share, the [`AppSink`] that fires through the
//! server's own admission path, and the loop that ticks the [`Engine`].

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::Arc;
use std::time::Duration;

use branchyard::{BranchStatus, Fleet, LifecycleState, RouteOptions, SteerState, TaskKind};
use branchyard_client::api::{Operation, SendRequest, TaskRequest};
use branchyard_client::triggers::{Busy, TriggerRun};
use tokio::sync::{watch, Notify};

use super::engine::{Admitted, Delivered, Engine, Refusal, Sink};
use super::lifecycle::{self, Action, Stage, Standing};
use super::store::TriggerStore;
use super::{Settings, StoredTrigger};
use crate::api::{App, Caller, RepoState};
use crate::store::{Idempotency, Lane};

/// What the routes and the dispatcher share.
pub struct Hub {
    pub store: Arc<dyn TriggerStore>,
    pub settings: Settings,
    /// Wakes the dispatcher when a webhook recorded a run.
    pub wake: Notify,
    /// Where webhook senders reach this server.
    pub base_url: String,
    /// This process's name on its claims.
    pub worker: String,
}

impl Hub {
    pub fn new(store: Arc<dyn TriggerStore>, settings: Settings, base_url: String) -> Hub {
        Hub {
            store,
            base_url: settings.public_url.clone().unwrap_or(base_url),
            settings,
            wake: Notify::new(),
            worker: format!("t_{}", &branchyard_client::new_key()[..20]),
        }
    }
}

/// Fires through `app`: its repositories, registry, admission and
/// configuration.
pub struct AppSink {
    pub app: Arc<App>,
    pub runtime: tokio::runtime::Handle,
}

/// The idempotency scope of a trigger's tasks: unique per trigger, and
/// unlike any credential's subject.
pub fn idempotency_scope(trigger: &StoredTrigger) -> String {
    format!("trigger:{}/{}", trigger.tenant, trigger.id)
}

/// What the task `run` of `trigger` starts records of it: the trigger,
/// the run, and who caused its event.
fn task_trigger(trigger: &StoredTrigger, run: &TriggerRun) -> branchyard::tasks::TaskTrigger {
    branchyard::tasks::TaskTrigger {
        id: trigger.id.clone(),
        name: trigger.spec.name.clone(),
        run: run.id.clone(),
        actor: run.event.as_ref().and_then(|event| {
            event
                .author
                .as_ref()
                .map(|name| branchyard::tasks::TriggerActor {
                    source: event.source.clone(),
                    name: name.clone(),
                    bot: event.bot,
                })
        }),
    }
}

/// How long a run that steers waits for the engine running the turn to
/// take the input, as `POST .../steer` does.
const STEER_WAIT: Duration = Duration::from_secs(10);

impl AppSink {
    fn repo(&self, name: &str) -> Result<&RepoState, String> {
        self.app
            .repos
            .get(name)
            .ok_or_else(|| super::target::NOT_SERVED.to_owned())
    }

    /// The operation the run's key already names, if an earlier attempt
    /// admitted one: a run fired again after its dispatcher stopped finds
    /// it, whatever it rendered.
    fn replayed(&self, trigger: &StoredTrigger, key: &str) -> Result<Option<Admitted>, Refusal> {
        let scope = idempotency_scope(trigger);
        let existing = self
            .app
            .registry
            .by_key(&scope, key, &trigger.tenant)
            .map_err(|e| Refusal::Later(e.body.message.clone()))?;
        Ok(existing.map(|op| Admitted {
            operation: op.id,
            branches: op.branches,
        }))
    }

    /// The idempotency key of the run's operation, bound to what it sends.
    fn idempotency(&self, trigger: &StoredTrigger, key: &str, canonical: &str) -> Idempotency {
        Idempotency {
            caller: idempotency_scope(trigger),
            key: key.to_owned(),
            fingerprint: crate::api::fingerprint(&format!("trigger\n{canonical}")),
        }
    }

    /// Why the send to `branch` starts the branch's session over first, when
    /// its lifecycle made it dormant: how long it had rested, by the
    /// dispatcher's clock.
    fn reincarnation(&self, yard: &branchyard::Yard, branch: &str) -> Option<String> {
        let resting = yard.resting(branch).ok()?;
        (resting.state == Some(LifecycleState::Dormant)).then(|| {
            let now = self.app.triggers.settings.clock.now();
            format!(
                "it was dormant: no turn ended for {}",
                lifecycle::span(now.saturating_sub(resting.last_turn_end_ms) / 1000)
            )
        })
    }

    /// What an admission came to: the operation, the one another attempt
    /// bound the key to first, or the refusal.
    fn admitted(
        &self,
        trigger: &StoredTrigger,
        key: &str,
        admitted: Result<(Operation, bool), crate::error::ApiError>,
    ) -> Result<Admitted, Refusal> {
        match admitted {
            Ok((op, _)) => Ok(Admitted {
                operation: op.id,
                branches: op.branches,
            }),
            Err(e) => {
                // Another attempt bound the key first with a different
                // rendering: that one is the run's task.
                if let Ok(Some(admitted)) = self.replayed(trigger, key) {
                    return Ok(admitted);
                }
                let why = format!("{}: {}", e.body.code, e.body.message);
                // A stopping server is not the trigger's failure.
                match e.body.code.as_str() {
                    "shutting_down" => Err(Refusal::Later(why)),
                    _ => Err(Refusal::Failed(why)),
                }
            }
        }
    }
}

impl Sink for AppSink {
    fn repos(&self) -> Vec<(String, PathBuf)> {
        self.app
            .repos
            .values()
            .map(|r| (r.name.clone(), r.yard.root().to_path_buf()))
            .collect()
    }

    fn admit(
        &self,
        trigger: &StoredTrigger,
        run: &TriggerRun,
        mut request: TaskRequest,
    ) -> Result<Admitted, Refusal> {
        let key = &run.key;
        if let Some(admitted) = self.replayed(trigger, key)? {
            return Ok(admitted);
        }
        if self.app.config.triggers.require_file_guard {
            let provision = request.provision.get_or_insert_with(Default::default);
            if provision.guard.is_none() {
                provision.guard = Some(branchyard::GuardEnforce::Required);
            }
        }
        let canonical =
            serde_json::to_string(&request).map_err(|e| Refusal::Failed(e.to_string()))?;
        let idem = self.idempotency(trigger, key, &canonical);
        let caller = Caller::new(trigger.principal.clone());
        let app = self.app.clone();
        let repo = trigger.spec.repo.clone();
        let fired_by = Some(task_trigger(trigger, run));
        let admitted = self.runtime.block_on(async move {
            let repo = app.authorized_repo(&caller, &repo, "run")?.clone();
            crate::api::admit_task(&app, &repo, &caller, Some(idem), request, fired_by, None).await
        });
        self.admitted(trigger, key, admitted)
    }

    fn deliver(
        &self,
        trigger: &StoredTrigger,
        run: &TriggerRun,
        mut request: TaskRequest,
        busy: Busy,
    ) -> Result<Delivered, Refusal> {
        let key = &run.key;
        if let Some(admitted) = self.replayed(trigger, key)? {
            return Ok(Delivered::Admitted(admitted));
        }
        if self.app.config.triggers.require_file_guard {
            let provision = request.provision.get_or_insert_with(Default::default);
            if provision.guard.is_none() {
                provision.guard = Some(branchyard::GuardEnforce::Required);
            }
        }
        let branch = request.name.clone().unwrap_or_default();
        let request_name = branch.clone();
        let yard = self
            .repo(&trigger.spec.repo)
            .map_err(Refusal::Failed)?
            .yard
            .clone();
        let target = match yard.branch(&branch) {
            Ok(target) => target,
            // Missing: the task creates it, under the delivered name.
            Err(branchyard::Error::UnknownBranch(_)) => {
                return self.admit(trigger, run, request).map(Delivered::Admitted)
            }
            Err(e) => return Err(Refusal::Failed(e.to_string())),
        };
        let running = target.info().status == BranchStatus::Running;
        match (running, busy) {
            (true, Busy::Skip) => return Ok(Delivered::Busy),
            (true, Busy::Steer) => {
                let by = format!("trigger {}", trigger.spec.name);
                let steered = yard
                    .steer_as(&branch, &request.prompt, &by)
                    .and_then(|s| yard.wait_steer(&branch, s.id, STEER_WAIT));
                match steered {
                    Ok(steer) if !matches!(steer.state, SteerState::Refused { .. }) => {
                        return Ok(Delivered::Steered)
                    }
                    // The turn ended first, refused the input, or its
                    // harness takes none mid-turn: a send runs after it.
                    Ok(_)
                    | Err(branchyard::Error::NotRunning(_))
                    | Err(branchyard::Error::Unsupported(_)) => {}
                    Err(e) => return Err(Refusal::Failed(e.to_string())),
                }
            }
            _ => {}
        }
        // What the task would have given a new branch, the send gives this
        // one; its harness, base and name are the branch's own.
        let send = SendRequest {
            prompt: request.prompt,
            budget: request.budget,
            policy: request.policy,
            check: request.check,
            command: request.command,
            delegation: request.delegation,
            allow_delegation: request.allow_delegation,
            unapproved_tools: request.unapproved_tools,
            provision: request.provision,
            require_labels: request.require_labels,
            priority: request.priority,
            ..SendRequest::default()
        };
        let canonical = serde_json::to_string(&send).map_err(|e| Refusal::Failed(e.to_string()))?;
        let idem = self.idempotency(trigger, key, &canonical);
        let caller = Caller::new(trigger.principal.clone());
        let app = self.app.clone();
        let repo = trigger.spec.repo.clone();
        // A branch its lifecycle made dormant starts its session over: the
        // run's operation is that reincarnation, and its turn the first of
        // the new session.
        let reincarnate = self.reincarnation(&yard, &branch);
        let to = crate::api::SendTo {
            branch,
            request: send,
            reincarnate,
        };
        let admitted = self.runtime.block_on(async move {
            let repo = app.authorized_repo(&caller, &repo, "run")?.clone();
            crate::api::admit_send(&app, &repo, &caller, Some(idem), to, None, Lane::Normal).await
        });
        // The server admits one operation on a branch at a time: taken
        // meanwhile (a turn started since the look above, or another
        // send), the run does what its policy says, now that it knows.
        if let Err(e) = &admitted {
            if e.body.code == "branch_busy" {
                return match busy {
                    Busy::Skip => Ok(Delivered::Busy),
                    Busy::Queue | Busy::Steer => Err(Refusal::Later(format!(
                        "{request_name} is running a turn; the send waits for it"
                    ))),
                };
            }
        }
        self.admitted(trigger, key, admitted)
            .map(Delivered::Admitted)
    }

    fn operation(&self, id: &str) -> Option<Operation> {
        self.app.registry.get(id).ok().flatten()
    }

    fn standing(&self, trigger: &StoredTrigger, branch: &str) -> Result<Option<Standing>, String> {
        let repo = self.repo(&trigger.spec.repo)?;
        match repo.yard.resting(branch) {
            Ok(resting) if resting.finished() => Ok(None),
            Ok(resting) => Ok(Some(Standing {
                running: resting.engaged(),
                last_turn_end_ms: resting.last_turn_end_ms,
                stage: Stage::of(resting.state),
            })),
            Err(branchyard::Error::UnknownBranch(_)) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    fn rest(
        &self,
        trigger: &StoredTrigger,
        branch: &str,
        action: Action,
        reason: &str,
    ) -> Result<(), String> {
        let repo = self.repo(&trigger.spec.repo)?;
        // Held in the operation store, as a removal is, so no operation on
        // any server sharing it changes the branch meanwhile; one queued or
        // running holds it, and the step waits for the next look.
        let hold = self
            .app
            .registry
            .hold(&repo.name, branch, "its lifecycle")
            .map_err(|e| e.body.message.clone())?;
        let yard = &repo.yard;
        let done = match action {
            Action::Park => yard.park(branch, LifecycleState::Idle, reason).map(drop),
            Action::GoDormant => yard.park(branch, LifecycleState::Dormant, reason).map(drop),
            Action::Delete => yard.retire(branch, reason).map(drop),
        };
        drop(hold);
        done.map_err(|e| e.to_string())
    }

    fn prechecks_allowed(&self, repo: &str) -> bool {
        self.app.config.triggers.allow_prechecks.allows(repo)
    }

    fn route(
        &self,
        trigger: &StoredTrigger,
        mut request: TaskRequest,
        seed: u64,
    ) -> Result<TaskRequest, String> {
        let repo = self.repo(&trigger.spec.repo)?;
        let fleet = fleet_of(repo)?;
        let options = crate::work::task_options(&self.app, repo, &request)
            .map_err(|e| e.body.message.clone())?;
        let kind = match trigger.spec.route.as_ref().and_then(|r| r.kind.as_deref()) {
            Some(kind) => Some(kind.parse::<TaskKind>().map_err(|e| e.to_string())?),
            None => None,
        };
        let how = RouteOptions {
            kind,
            seed: Some(seed),
            attempts: Some(1),
            failover: Some(false),
            excluded: Default::default(),
            harnesses: self
                .app
                .registry
                .live_workers()
                .ok()
                .map(|workers| crate::store::WorkersGate::new(&repo.name, workers).into_arc()),
            // The images this repository's yard recorded; the server asks no registry.
            images: Some(repo.yard.image_labels()),
        };
        let route = repo
            .yard
            .route(&request.prompt, &options, &fleet, &how, Some(1))
            .map_err(|e| e.to_string())?;
        let pick = route
            .picks
            .first()
            .ok_or("the fleet table picked no candidate")?;
        request.harness = Some(pick.candidate.harness.clone());
        if pick.candidate.model.is_some() || pick.candidate.effort.is_some() {
            let mut provision = request.provision.take().unwrap_or_default();
            if let Some(model) = &pick.candidate.model {
                provision.model = Some(model.clone());
            }
            if pick.candidate.effort.is_some() {
                provision.effort = pick.candidate.effort;
            }
            request.provision = Some(provision);
        }
        tracing::info!(
            trigger = %trigger.spec.name,
            kind = %route.kind,
            harness = %pick.candidate.harness,
            reason = %pick.reason,
            "routed a trigger's task"
        );
        Ok(request)
    }

    fn scratch(&self) -> PathBuf {
        self.app.config.data_dir.join("triggers")
    }
}

/// The `[fleet]` of `repo`'s branchyard.toml, as the SDK routes with it.
fn fleet_of(repo: &RepoState) -> Result<Fleet, String> {
    let path = repo
        .yard
        .root()
        .join(branchyard_setup::config::PROJECT_FILE);
    let text = std::fs::read_to_string(&path).map_err(|e| {
        format!(
            "a routed trigger needs a [fleet] in {}: {e}",
            path.display()
        )
    })?;
    let config =
        branchyard_setup::config::parse(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    if config.fleet.is_empty() {
        return Err(format!(
            "a routed trigger needs a [fleet] in {}",
            path.display()
        ));
    }
    let mut entries = std::collections::BTreeMap::new();
    for (kind, entry) in &config.fleet {
        let mut candidates = Vec::new();
        for c in &entry.candidates {
            candidates.push(branchyard::FleetCandidate {
                harness: c.harness.clone(),
                model: c.model.clone(),
                effort: c
                    .effort
                    .as_deref()
                    .map(branchyard::Effort::parse)
                    .transpose()
                    .map_err(|e| format!("fleet.{kind}: {e}"))?,
                // A candidate's command is the repository's to choose; a
                // server uses its own harness_commands.
                command: None,
            });
        }
        entries.insert(
            kind.clone(),
            branchyard::FleetEntry {
                candidates,
                attempts: 1,
                budget: branchyard::Budget {
                    max_usd: entry.budget_usd,
                    max_turns: entry.max_turns,
                    max_duration: entry
                        .max_minutes
                        .and_then(|m| Duration::try_from_secs_f64(m * 60.0).ok()),
                    ..branchyard::Budget::default()
                },
                judge: None,
                failover: false,
                exploration: entry.exploration.unwrap_or(branchyard::DEFAULT_EXPLORATION),
                environment: entry.environment.clone(),
                connectors: entry.connectors.clone(),
                // A trigger's branch has no one waiting to approve a plan.
                plan: false,
                goal_judge: None,
            },
        );
    }
    Ok(Fleet { entries })
}

/// Who a scheduled consolidation's rows name as their proposer.
pub const CONSOLIDATION_BY: &str = "the dispatcher";

/// One scheduled consolidation of `repo`: every scope with observations no
/// run has read, in turn, each logged. A failure of one scope leaves the
/// others to run.
pub fn consolidate_due(yard: &branchyard::Yard, repo: &str) {
    let scopes = match yard.memory_scopes_due() {
        Ok(scopes) => scopes,
        Err(e) => {
            tracing::error!(%repo, error = %e, "listing memory scopes due for consolidation");
            return;
        }
    };
    for scope in scopes {
        match yard.consolidate_memory(&scope, CONSOLIDATION_BY, "schedule") {
            Ok(done) => tracing::info!(
                %repo,
                %scope,
                run = done.run.id,
                proposed = done.proposed.len(),
                knowledge = done.knowledge.len(),
                lost_race = done.lost_race,
                "memory consolidation"
            ),
            Err(e) => tracing::error!(%repo, %scope, error = %e, "memory consolidation"),
        }
    }
}

/// Tick the dispatcher until shutdown: every `settings.tick`, and at once
/// when a webhook records a run.
pub fn spawn(app: Arc<App>, mut shutdown: watch::Receiver<bool>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let hub = app.triggers.clone();
        let engine = Arc::new(Engine {
            store: hub.store.clone(),
            clock: hub.settings.clock.clone(),
            sink: Arc::new(AppSink {
                app: app.clone(),
                runtime: tokio::runtime::Handle::current(),
            }),
            worker: hub.worker.clone(),
            rested_at: AtomicU64::new(0),
            resting: AtomicBool::new(false),
        });
        // When this dispatcher last ran each repository's memory
        // consolidation (`memory.consolidate`), from its start: the first
        // run is at the cron's next time after the server came up.
        let mut memory_last: std::collections::BTreeMap<String, u64> =
            std::collections::BTreeMap::new();
        let started = hub.settings.clock.now();
        loop {
            tokio::select! {
                _ = hub.wake.notified() => {}
                _ = tokio::time::sleep(hub.settings.tick) => {}
                _ = shutdown.changed() => {}
            }
            if *shutdown.borrow() {
                return;
            }
            let ticking = engine.clone();
            let claimed = tokio::task::spawn_blocking(move || {
                let mut claimed = ticking.claim_due()?;
                while let Some(run) = ticking.claim_pending()? {
                    claimed.push(run);
                }
                if let Err(e) = ticking.settle() {
                    tracing::error!(error = %e, "settling trigger runs");
                }
                Ok::<_, std::io::Error>(claimed)
            })
            .await;
            let claimed = match claimed {
                Ok(Ok(claimed)) => claimed,
                Ok(Err(e)) => {
                    tracing::error!(error = %e, "claiming trigger runs");
                    continue;
                }
                Err(_) => return,
            };
            // A look done: what it claimed is recorded in the store. An
            // operator sees the dispatcher alive by this count rising, and
            // a test knows a whole look began after a change it made once
            // the count has risen by two.
            app.registry
                .observability()
                .metrics
                .inc(crate::metrics::TRIGGER_LOOKS, &[]);
            // The lifecycles of branches triggers keep alive, at their own
            // pace and on a thread of their own: a removal takes git.
            let resting = engine.clone();
            tokio::task::spawn_blocking(move || match resting.rest() {
                Ok(done) => {
                    for (trigger, branch, action) in done {
                        tracing::info!(%trigger, %branch, action = ?action, "trigger branch lifecycle");
                    }
                }
                Err(e) => tracing::error!(error = %e, "resting trigger branches"),
            });
            // Scheduled memory consolidation (docs/memory.md, section 4):
            // each served repository whose `memory.consolidate` cron came
            // due since this dispatcher last ran it has every scope with
            // unread observations consolidated. Two dispatchers that both
            // find it due are harmless: the watermark's compare-and-swap
            // lets one write and the other record `lost_race`.
            let now = hub.settings.clock.now();
            for (name, state) in &app.repos {
                let Some(cron) = state.yard.memory_settings().consolidate.clone() else {
                    continue;
                };
                let Ok(cron) = super::cron::Cron::parse(&cron, "UTC") else {
                    continue;
                };
                let last = memory_last.get(name).copied().unwrap_or(started);
                if cron.next_after(last).is_none_or(|due| due > now) {
                    continue;
                }
                memory_last.insert(name.clone(), now);
                let yard = state.yard.clone();
                let repo = name.clone();
                tokio::task::spawn_blocking(move || consolidate_due(&yard, &repo));
            }
            // Each run on a thread of its own: a precheck may take minutes.
            for (run, fence) in claimed {
                let firing = engine.clone();
                tokio::task::spawn_blocking(move || match firing.fire(run, fence) {
                    Ok(run) => tracing::info!(
                        trigger = %run.trigger,
                        run = %run.id,
                        state = %run.state.as_str(),
                        reason = %run.reason.as_deref().unwrap_or(""),
                        operation = %run.operation.as_deref().unwrap_or(""),
                        "trigger run"
                    ),
                    Err(e) => tracing::error!(error = %e, "firing a trigger run"),
                });
            }
        }
    })
}

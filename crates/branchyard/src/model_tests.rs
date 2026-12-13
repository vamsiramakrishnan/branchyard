//! Exhaustive in-process Stateright model checks for `crates/branchyard`:
//!
//! 1. [`LeaseEffectsModel`]: branch lease fencing (`acquire` / `renew` / `finish` /
//!    `take_over` / `write_fenced`), reservation reclamation, crash recovery
//!    (`recover::lease`), effect reconciliation (`effects::reconcile::{turn_running, orphans, run}`),
//!    and obligations (`obligations::list`, `of_effect`, `of_record`).
//! 2. [`DagModel`]: multi-hop task-graph scheduling (`graph::advance_with`,
//!    `graph::reopen`, `graph::settle_unstarted`) over a 4-node diamond DAG with
//!    `After::Settled` and `After::Integrated` dependencies.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

use branchyard_provision::approvals::EffectClass;
use branchyard_testkit::{MockHttp, Response, Scratch};
use branchyard_workspace::{Commit, Repository};
use serde_json::{json, Value};
use stateright::{Checker, Model, Property};

use crate::connectors::{Bundle, Gateway, GrantEntry, Packager};
use crate::effects::{
    EffectBackend as _, EffectChange, EffectEntry, EffectMove, EffectState, Lookup,
};
use crate::graph::{advance_with, reopen, settle_unstarted, After, GraphBackend as _};
use crate::obligations::{self, ObligationKind};
use crate::recover;
use crate::sqlite::Sqlite;
use crate::state::{Acquired, Backend as _, Begun, Fence, Owner, Record, Store, LEASE_TTL};
use crate::{
    names, Activity, BranchInfo, BranchStatus, Error, Provisioning, RecordedEvent, TaskOptions,
    Yard,
};

const T0: u64 = 1_000_000;
const LEASE_TTL_MS: u64 = 30_000;
const RESERVATION_TTL_MS: u64 = 600_000;

fn test_owner(idx: u8) -> Owner {
    Owner {
        id: format!("owner-{idx}"),
        // Distinct remote host name so `gone()` is false and lease expiry is
        // driven deterministically by the model clock.
        host: format!("remote-host-{idx}"),
        pid: 1000 + u32::from(idx),
        start: format!("start-{idx}"),
    }
}

#[derive(Debug)]
struct ModelPackager;

impl Packager for ModelPackager {
    fn served(&self) -> Result<Vec<Bundle>, String> {
        Ok(Vec::new())
    }

    fn package(&self, _bundle: &Bundle, _out: &Path) -> Result<(), String> {
        Ok(())
    }

    fn index(&self, _grants: &Path, _bundles: &[Bundle], _out: &Path) -> Result<(), String> {
        Ok(())
    }
}

struct SharedEnv {
    _scratch: Scratch,
    root: PathBuf,
    base_commit: String,
    worktree_b1: PathBuf,
    _mock_http: MockHttp,
    gateway_url: String,
}

fn shared_env() -> &'static SharedEnv {
    static ENV: OnceLock<SharedEnv> = OnceLock::new();
    ENV.get_or_init(|| {
        let scratch = Scratch::new("branchyard-model-tests");
        let root = scratch.path().join("repo");
        std::fs::create_dir_all(&root).expect("create repo dir");
        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .args(args)
                .current_dir(&root)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .expect("run git");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).expect("utf8 git output")
        };
        run_git(&["init", "-q", "-b", "main"]);
        run_git(&["config", "user.name", "Model Test"]);
        run_git(&["config", "user.email", "model@localhost"]);
        run_git(&["config", "commit.gpgsign", "false"]);
        std::fs::write(root.join("README.md"), "seed\n").expect("write seed");
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "initial"]);
        let base_commit = run_git(&["rev-parse", "HEAD"]).trim().to_owned();

        let repo = Repository::open(&root).expect("open repo");
        let branch_name = names::validate("b1").expect("valid branch name");
        let worktree_b1 = root.join(".branchyard/worktrees/b1");
        std::fs::create_dir_all(worktree_b1.parent().expect("parent")).expect("worktrees dir");
        repo.create_branch(&branch_name, &Commit(base_commit.clone()), &worktree_b1)
            .expect("create b1 worktree");

        let mock_http = MockHttp::start(|req| {
            let body: Value = serde_json::from_slice(&req.body).unwrap_or(Value::Null);
            let method = body.get("method").and_then(Value::as_str).unwrap_or("");
            let id = body.get("id").cloned().unwrap_or(json!(1));
            match method {
                "initialize" => Response::json(
                    200,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": crate::effects::mcp::PROTOCOL_VERSION,
                            "capabilities": {},
                            "serverInfo": {"name": "model-mock", "version": "1"}
                        }
                    }),
                )
                .header("Mcp-Session-Id", "model-sess"),
                "notifications/initialized" => Response::new(202, ""),
                "tools/list" => Response::json(
                    200,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "tools": [{
                                "name": "flaky__charge_lookup",
                                "inputSchema": {"type": "object", "properties": {}}
                            }]
                        }
                    }),
                ),
                "tools/call" => Response::json(
                    200,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{"type": "text", "text": "{\"found\": true}"}],
                            "structuredContent": {"found": true}
                        }
                    }),
                ),
                _ => Response::new(404, ""),
            }
        });
        let gateway_url = format!("{}/mcp", mock_http.url());

        SharedEnv {
            _scratch: scratch,
            root,
            base_commit,
            worktree_b1,
            _mock_http: mock_http,
            gateway_url,
        }
    })
}

fn with_thread_db<T>(f: impl FnOnce(&Arc<Sqlite>, &Arc<AtomicU64>) -> T) -> T {
    use std::cell::RefCell;
    thread_local! {
        static DB: RefCell<Option<(Arc<Sqlite>, Arc<AtomicU64>)>> = const { RefCell::new(None) };
    }
    DB.with(|cell| {
        let mut slot = cell.borrow_mut();
        let (sqlite, clock) = slot.get_or_insert_with(|| {
            let clock = Arc::new(AtomicU64::new(T0));
            let sqlite =
                Arc::new(Sqlite::open_in_memory(clock.clone()).expect("open in-memory db"));
            (sqlite, clock)
        });
        f(sqlite, clock)
    })
}

fn make_yard(sqlite: &Arc<Sqlite>, clock: &Arc<AtomicU64>, now_ms: u64, owner_idx: u8) -> Yard {
    let env = shared_env();
    clock.store(now_ms, Ordering::Relaxed);
    let repo = Repository::open(&env.root).expect("open shared repo");
    let store = Store::with_sqlite_for_test(
        env.root.join(".branchyard"),
        sqlite.clone(),
        test_owner(owner_idx),
    );
    let yard = Yard::with_store_for_test(env.root.clone(), repo, store);
    let gw =
        Gateway::local(&yard, &env.gateway_url, Arc::new(ModelPackager)).expect("local gateway");
    yard.use_connectors(gw);
    yard
}

// ---------------------------------------------------------------------------
// Model 1: Branch Lease Fencing, Crash Recovery, Reconciliation & Obligations
// ---------------------------------------------------------------------------

const MAX_MODEL1_OPS: u8 = 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum BranchStatusSnap {
    Running,
    Ready,
    Interrupted,
    Failed,
}

impl BranchStatusSnap {
    fn from_status(status: &BranchStatus) -> Self {
        match status {
            BranchStatus::Running => Self::Running,
            BranchStatus::Ready => Self::Ready,
            BranchStatus::Interrupted => Self::Interrupted,
            BranchStatus::Failed { .. } => Self::Failed,
            other => panic!("unexpected branch status in Model 1: {other:?}"),
        }
    }

    fn to_status(self) -> BranchStatus {
        match self {
            Self::Running => BranchStatus::Running,
            Self::Ready => BranchStatus::Ready,
            Self::Interrupted => BranchStatus::Interrupted,
            Self::Failed => BranchStatus::Failed {
                reason: "failed".into(),
            },
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ReservationSnap {
    name: String,
    owner_idx: u8,
    reserved_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct LeaseSnap {
    incarnation: i64,
    generation: u64,
    turn: u64,
    owner_idx: Option<u8>,
    expires_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct FenceSnap {
    incarnation: i64,
    generation: u64,
    turn: u64,
}

impl FenceSnap {
    fn from_fence(f: &Fence) -> Self {
        Self {
            incarnation: f.incarnation,
            generation: f.generation,
            turn: f.turn,
        }
    }

    fn to_fence(&self) -> Fence {
        Fence {
            branch: "b1".into(),
            incarnation: self.incarnation,
            generation: self.generation,
            turn: self.turn,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct StepSnap {
    turn: u64,
    step: String,
    generation: u64,
    has_outcome: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct EffectSnap {
    id: String,
    turn: u32,
    state: EffectState,
    has_lookup: bool,
    created_ms: u64,
    updated_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct TimerSnap {
    due_ms: u64,
    revision: u64,
    attempts: u32,
    claimed_until_ms: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct LeaseEffectsState {
    now_ms: u64,
    ops_used: u8,
    incarnation: i64,
    next_incarnation: i64,
    branch_created_ms: u64,
    branch_status: Option<BranchStatusSnap>,
    turns_completed: u32,
    lost_reason: Option<String>,
    reservation: Option<ReservationSnap>,
    /// A reservation that was reclaimed out from under `owner 0`, kept so
    /// we can test that `owner 0` attempting to `acquire` is refused with `BranchExists`.
    reclaimed_owner0_res: bool,
    lease: Option<LeaseSnap>,
    engine_fences: [Option<FenceSnap>; 2],
    stale_fences: Vec<FenceSnap>,
    steps: Vec<StepSnap>,
    effect: Option<EffectSnap>,
    timer: Option<TimerSnap>,
    /// Tracks whether `recover::lease` + `reconcile::run` settled `Unknown -> Confirmed`.
    settled_unknown_to_confirmed: bool,
    stale_fence_rejected: bool,
    reclaimed_double_create_refused: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum LeaseEffectsAction {
    Reserve(u8),
    Acquire(u8),
    ReclaimReservation,
    BeginStepSubmit(u8),
    OpenEffect { engine: u8, staged: bool },
    FinishTurn(u8),
    Renew(u8),
    TickLease,
    TickReservation,
    RecoverLease,
    ReconcileOrphans,
    ReconcileRun,
    DeleteBranch,
    ProbeStaleFences,
}

fn build_record_b1(
    created_ms: u64,
    status: BranchStatus,
    turns: u32,
    lost: Option<String>,
) -> Record {
    let env = shared_env();
    Record {
        info: BranchInfo {
            name: "b1".into(),
            git_branch: "by/b1".into(),
            worktree: env.worktree_b1.clone(),
            prompt: "work".into(),
            harness: "gemini-cli".into(),
            profile: "gemini-cli".into(),
            session: None,
            parent: None,
            children: Vec::new(),
            depth: 0,
            base: env.base_commit.clone(),
            candidate: None,
            status,
            turns,
            cost_usd: None,
            created_at: created_ms / 1000,
            stalled: false,
            awaiting: None,
            stage: None,
            liveness: None,
            superseded_by: None,
            model: None,
            provider: "local".into(),
            isolated: false,
            guard: None,
            usage_gaps: 0,
        },
        created_ms,
        check: None,
        check_inherited: false,
        limits: None,
        retry: None,
        command: None,
        home: None,
        cost_baseline: None,
        cost_session: None,
        session_costs: BTreeMap::new(),
        provider: None,
        managed_sandbox: false,
        grant: None,
        provision: Some(Provisioning {
            connectors: vec![GrantEntry::parse("flaky:write").expect("grant")],
            ..Provisioning::default()
        }),
        bindings: Vec::new(),
        start_base: None,
        checkpoint: Some(turns),
        context: None,
        workspace: None,
        sandbox_seed: None,
        merged: None,
        actor: None,
        plan: None,
        goal: None,
        parked: None,
        wakes: 0,
        lost,
        deny: Vec::new(),
        unapproved_tools: true,
        result_contract: None,
        removed: Vec::new(),
        landing: None,
        metered_from: None,
        skills: None,
        user_skills: None,
        manifest: None,
        credential: None,
        instructions_digest: None,
        capabilities_digest: None,
    }
}

fn build_effect_entry(snap: &EffectSnap) -> EffectEntry {
    EffectEntry {
        id: snap.id.clone(),
        task: "b1".into(),
        branch: "b1".into(),
        turn: snap.turn,
        subject: "local:me".into(),
        connector: "flaky".into(),
        operation: "charge".into(),
        operation_id: Some("flaky.charges.create".into()),
        account: None,
        class: EffectClass::Compensable,
        state: snap.state,
        request_digest: "blake3:00".into(),
        undo: None,
        compensate: None,
        undo_unavailable: None,
        approval: None,
        decided: None,
        undo_approval: None,
        deletion: false,
        staged: None,
        lookup: snap.has_lookup.then(|| Lookup {
            operation: "flaky.charges.lookup".into(),
            tool: "flaky__charge_lookup".into(),
            by: "key".into(),
            arguments: json!({"key": snap.id}),
        }),
        declared: true,
        detail: None,
        upstream_key: None,
        decision_key: None,
        created_ms: snap.created_ms,
        updated_ms: snap.updated_ms,
    }
}

fn hydrate_model1(sqlite: &Arc<Sqlite>, clock: &Arc<AtomicU64>, state: &LeaseEffectsState) {
    clock.store(state.now_ms, Ordering::Relaxed);
    sqlite.clear_for_test().expect("clear sqlite");
    sqlite
        .raw_tx_for_test(|tx| {
            use rusqlite::params;
            if state.incarnation > 0 {
                let rec_json = state
                    .branch_status
                    .map(|st| {
                        let r = build_record_b1(
                            state.branch_created_ms,
                            st.to_status(),
                            state.turns_completed,
                            state.lost_reason.clone(),
                        );
                        serde_json::to_string(&r).expect("encode record")
                    });
                tx.execute(
                    "INSERT INTO branches (incarnation, name, created_ms, record) VALUES (?1, 'b1', ?2, ?3)",
                    params![state.incarnation, state.branch_created_ms as i64, rec_json],
                )
                .expect("insert branch");
                tx.execute(
                    "INSERT OR REPLACE INTO sqlite_sequence (name, seq) VALUES ('branches', ?1)",
                    params![state.next_incarnation - 1],
                )
                .expect("set branches seq");
            } else if state.next_incarnation > 1 {
                tx.execute(
                    "INSERT OR REPLACE INTO sqlite_sequence (name, seq) VALUES ('branches', ?1)",
                    params![state.next_incarnation - 1],
                )
                .expect("set branches seq");
            }

            if let Some(res) = &state.reservation {
                let owner = test_owner(res.owner_idx);
                tx.execute(
                    "INSERT INTO reservations (name, owner, host, pid, pid_start, reserved_ms) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![
                        res.name,
                        owner.id,
                        owner.host,
                        owner.pid,
                        owner.start,
                        res.reserved_ms as i64
                    ],
                )
                .expect("insert reservation");
            }

            if let Some(lease) = &state.lease {
                let owner = lease.owner_idx.map(test_owner);
                let ref_owner = owner.clone().unwrap_or_else(|| test_owner(0));
                tx.execute(
                    "INSERT INTO leases (branch, incarnation, generation, turn, owner, host, pid, \
                     pid_start, acquired_ms, expires_ms, deadline_ms) \
                     VALUES ('b1', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL)",
                    params![
                        lease.incarnation,
                        lease.generation as i64,
                        lease.turn as i64,
                        owner.as_ref().map(|o| o.id.as_str()),
                        ref_owner.host,
                        ref_owner.pid,
                        ref_owner.start,
                        state.branch_created_ms as i64,
                        lease.expires_ms as i64,
                    ],
                )
                .expect("insert lease");
            }

            for step in &state.steps {
                let intent = json!({"prompt": "work"}).to_string();
                let outcome = step.has_outcome.then(|| json!({"turn": step.turn}).to_string());
                tx.execute(
                    "INSERT INTO steps (incarnation, turn, step, branch, generation, intent, outcome, started_ms, finished_ms) \
                     VALUES (?1, ?2, ?3, 'b1', ?4, ?5, ?6, ?7, ?8)",
                    params![
                        state.incarnation,
                        step.turn as i64,
                        step.step,
                        step.generation as i64,
                        intent,
                        outcome,
                        state.branch_created_ms as i64,
                        step.has_outcome.then_some(state.branch_created_ms as i64),
                    ],
                )
                .expect("insert step");
            }

            if let Some(eff) = &state.effect {
                let entry = build_effect_entry(eff);
                let entry_json = serde_json::to_string(&entry).expect("encode effect");
                tx.execute(
                    "INSERT INTO effects (id, branch, state, created_ms, entry) VALUES (?1, 'b1', ?2, ?3, ?4)",
                    params![eff.id, eff.state.as_str(), eff.created_ms as i64, entry_json],
                )
                .expect("insert effect");
                let opened = serde_json::to_string(&EffectChange::Opened {
                    entry: Box::new(build_effect_entry(&EffectSnap {
                        state: if eff.state == EffectState::Staged {
                            EffectState::Staged
                        } else {
                            EffectState::Begun
                        },
                        ..eff.clone()
                    })),
                })
                .expect("encode opened");
                tx.execute(
                    "INSERT INTO effect_events (id, at_ms, change) VALUES (?1, ?2, ?3)",
                    params![eff.id, eff.created_ms as i64, opened],
                )
                .expect("insert effect event");
                if !matches!(eff.state, EffectState::Begun | EffectState::Staged) {
                    let moved = serde_json::to_string(&EffectChange::Moved(Box::new(
                        EffectMove::to(eff.state),
                    )))
                    .expect("encode move");
                    tx.execute(
                        "INSERT INTO effect_events (id, at_ms, change) VALUES (?1, ?2, ?3)",
                        params![eff.id, eff.updated_ms as i64, moved],
                    )
                    .expect("insert effect move");
                }
            }

            if let Some(timer) = &state.timer {
                let eff_id = state.effect.as_ref().map_or("01HZZZZ", |e| e.id.as_str());
                tx.execute(
                    "INSERT INTO timers (kind, key, due_ms, revision, attempts, claimed_until_ms, payload) \
                     VALUES ('effect_lookup', ?1, ?2, ?3, ?4, ?5, 'null')",
                    params![
                        eff_id,
                        timer.due_ms as i64,
                        timer.revision as i64,
                        i64::from(timer.attempts),
                        timer.claimed_until_ms.map(|v| v as i64),
                    ],
                )
                .expect("insert timer");
            }
            Ok(())
        })
        .expect("hydrate model1");
}

fn snapshot_model1(sqlite: &Arc<Sqlite>, prev: &LeaseEffectsState) -> LeaseEffectsState {
    let mut next = prev.clone();
    sqlite
        .raw_tx_for_test(|tx| {
            use rusqlite::OptionalExtension as _;
            let branch_row: Option<(i64, i64, Option<String>)> = tx
                .query_row(
                    "SELECT incarnation, created_ms, record FROM branches WHERE name = 'b1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .expect("read branch");
            match branch_row {
                Some((inc, created, rec_json)) => {
                    next.incarnation = inc;
                    next.next_incarnation = next.next_incarnation.max(inc + 1);
                    next.branch_created_ms = created as u64;
                    if let Some(json) = rec_json {
                        let rec: Record = serde_json::from_str(&json).expect("decode record");
                        next.branch_status = Some(BranchStatusSnap::from_status(&rec.info.status));
                        next.turns_completed = rec.info.turns;
                        next.lost_reason = rec.lost;
                    } else {
                        next.branch_status = None;
                        next.turns_completed = 0;
                        next.lost_reason = None;
                    }
                }
                None => {
                    next.incarnation = 0;
                    next.branch_status = None;
                    next.turns_completed = 0;
                    next.lost_reason = None;
                }
            }

            let res_row: Option<(String, String, i64)> = tx
                .query_row(
                    "SELECT name, owner, reserved_ms FROM reservations WHERE name = 'b1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()
                .expect("read reservation");
            next.reservation = res_row.map(|(name, owner, reserved_ms)| ReservationSnap {
                name,
                owner_idx: owner
                    .strip_prefix("owner-")
                    .and_then(|s| s.parse::<u8>().ok())
                    .unwrap_or(0),
                reserved_ms: reserved_ms as u64,
            });

            let lease_row: Option<(i64, i64, i64, Option<String>, i64)> = tx
                .query_row(
                    "SELECT incarnation, generation, turn, owner, expires_ms FROM leases WHERE branch = 'b1'",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()
                .expect("read lease");
            next.lease = lease_row.map(|(inc, gen, turn, owner, exp)| LeaseSnap {
                incarnation: inc,
                generation: gen as u64,
                turn: turn as u64,
                owner_idx: owner.and_then(|o| o.strip_prefix("owner-")?.parse::<u8>().ok()),
                expires_ms: exp as u64,
            });

            let mut stmt = tx
                .prepare(
                    "SELECT turn, step, generation, outcome IS NOT NULL FROM steps \
                     WHERE incarnation = ?1 ORDER BY turn, step",
                )
                .expect("prep steps");
            next.steps = stmt
                .query_map([next.incarnation], |r| {
                    Ok(StepSnap {
                        turn: r.get::<_, i64>(0)? as u64,
                        step: r.get(1)?,
                        generation: r.get::<_, i64>(2)? as u64,
                        has_outcome: r.get(3)?,
                    })
                })
                .expect("query steps")
                .map(|r| r.expect("step row"))
                .collect();

            let eff_row: Option<String> = tx
                .query_row("SELECT entry FROM effects LIMIT 1", [], |r| r.get(0))
                .optional()
                .expect("read effect");
            next.effect = eff_row.map(|json| {
                let e: EffectEntry = serde_json::from_str(&json).expect("decode effect");
                EffectSnap {
                    id: e.id,
                    turn: e.turn,
                    state: e.state,
                    has_lookup: e.lookup.is_some(),
                    created_ms: e.created_ms,
                    updated_ms: e.updated_ms,
                }
            });

            let timer_row: Option<(i64, i64, i64, Option<i64>)> = tx
                .query_row(
                    "SELECT due_ms, revision, attempts, claimed_until_ms FROM timers LIMIT 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                )
                .optional()
                .expect("read timer");
            next.timer = timer_row.map(|(due, rev, att, until)| TimerSnap {
                due_ms: due as u64,
                revision: rev as u64,
                attempts: att as u32,
                claimed_until_ms: until.map(|v| v as u64),
            });

            Ok(())
        })
        .expect("snapshot model1");
    next
}

fn push_stale_fence(list: &mut Vec<FenceSnap>, fence: FenceSnap) {
    if !list.contains(&fence) && list.len() < 3 {
        list.push(fence);
    }
}

struct LeaseEffectsModel;

impl LeaseEffectsModel {
    fn has_live_lease(state: &LeaseEffectsState) -> bool {
        let Some(l) = &state.lease else {
            return false;
        };
        l.owner_idx.is_some() && state.now_ms < l.expires_ms
    }

    fn has_stale_lease(state: &LeaseEffectsState) -> bool {
        let Some(l) = &state.lease else {
            return false;
        };
        l.owner_idx.is_some() && l.expires_ms <= state.now_ms
    }
}

impl Model for LeaseEffectsModel {
    type State = LeaseEffectsState;
    type Action = LeaseEffectsAction;

    fn init_states(&self) -> Vec<Self::State> {
        let _ = shared_env();
        vec![LeaseEffectsState {
            now_ms: T0,
            ops_used: 0,
            incarnation: 0,
            next_incarnation: 1,
            branch_created_ms: T0,
            branch_status: None,
            turns_completed: 0,
            lost_reason: None,
            reservation: None,
            reclaimed_owner0_res: false,
            lease: None,
            engine_fences: [None, None],
            stale_fences: Vec::new(),
            steps: Vec::new(),
            effect: None,
            timer: None,
            settled_unknown_to_confirmed: false,
            stale_fence_rejected: false,
            reclaimed_double_create_refused: false,
        }]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        if state.ops_used >= MAX_MODEL1_OPS {
            return;
        }
        // Reservation lifecycle
        if state.incarnation == 0 && state.reservation.is_none() {
            actions.push(LeaseEffectsAction::Reserve(0));
            if state.reclaimed_owner0_res {
                actions.push(LeaseEffectsAction::Reserve(1));
            }
        }
        if let Some(res) = &state.reservation {
            if state.now_ms.saturating_sub(res.reserved_ms) >= RESERVATION_TTL_MS {
                actions.push(LeaseEffectsAction::ReclaimReservation);
            } else {
                actions.push(LeaseEffectsAction::TickReservation);
            }
        }

        // Acquire: allowed when branch exists (either reserved or settled without active lease),
        // or when owner 0's reservation was reclaimed and owner 1 re-reserved (double-create test).
        let lease_held = state.lease.as_ref().is_some_and(|l| l.owner_idx.is_some());
        if (state.incarnation > 0 && !lease_held) || state.reclaimed_owner0_res {
            actions.push(LeaseEffectsAction::Acquire(0));
        }

        // Active engine actions
        for r in 0..2u8 {
            if state.engine_fences[usize::from(r)].is_some() {
                let submitted = state
                    .steps
                    .iter()
                    .any(|s| s.step == crate::engine::STEP_SUBMIT);
                if !submitted {
                    actions.push(LeaseEffectsAction::BeginStepSubmit(r));
                }
                if submitted && state.effect.is_none() {
                    actions.push(LeaseEffectsAction::OpenEffect {
                        engine: r,
                        staged: false,
                    });
                    if state.turns_completed == 0 {
                        actions.push(LeaseEffectsAction::OpenEffect {
                            engine: r,
                            staged: true,
                        });
                    }
                }
                actions.push(LeaseEffectsAction::Renew(r));
                actions.push(LeaseEffectsAction::FinishTurn(r));
            }
        }

        // Time advance for lease expiry & recovery
        if Self::has_live_lease(state) {
            actions.push(LeaseEffectsAction::TickLease);
        }
        if Self::has_stale_lease(state) {
            actions.push(LeaseEffectsAction::RecoverLease);
        }

        // Reconciliation actions
        if let Some(eff) = &state.effect {
            if eff.state == EffectState::Begun {
                actions.push(LeaseEffectsAction::ReconcileOrphans);
            }
            if eff.state == EffectState::Unknown && eff.has_lookup {
                actions.push(LeaseEffectsAction::ReconcileRun);
            }
        }

        // Incarnation reset when branch is settled and unleased
        if state.incarnation == 1
            && state.branch_status.is_some()
            && !lease_held
            && state.effect.is_none()
        {
            actions.push(LeaseEffectsAction::DeleteBranch);
        }

        if !state.stale_fences.is_empty() && !state.stale_fence_rejected {
            actions.push(LeaseEffectsAction::ProbeStaleFences);
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        with_thread_db(|sqlite, clock| {
            hydrate_model1(sqlite, clock, state);
            let mut next = state.clone();
            next.ops_used += 1;

            match action {
                LeaseEffectsAction::Reserve(r) => {
                    let ok = sqlite.reserve("b1", &test_owner(r)).expect("reserve");
                    assert!(ok, "reserve should succeed when branch absent");
                }
                LeaseEffectsAction::ReclaimReservation => {
                    let rows = sqlite.reservations().expect("reservations");
                    let row = rows.into_iter().find(|r| r.name == "b1")?;
                    let freed = sqlite.reclaim(&row).expect("reclaim");
                    assert!(freed);
                    if row.owner == "owner-0" {
                        next.reclaimed_owner0_res = true;
                    }
                }
                LeaseEffectsAction::TickReservation => {
                    let res = state.reservation.as_ref()?;
                    next.now_ms = res.reserved_ms + RESERVATION_TTL_MS;
                    return Some(next);
                }
                LeaseEffectsAction::Acquire(r) => {
                    let created_ms = if state.incarnation > 0 {
                        state.branch_created_ms
                    } else {
                        state.now_ms
                    };
                    let rec = build_record_b1(
                        created_ms,
                        BranchStatus::Running,
                        state.turns_completed,
                        state.lost_reason.clone(),
                    );
                    match sqlite.acquire(&rec, &test_owner(r), LEASE_TTL) {
                        Ok(Acquired::Granted(fence)) => {
                            next.engine_fences[usize::from(r)] =
                                Some(FenceSnap::from_fence(&fence));
                            next.reclaimed_owner0_res = false;
                        }
                        Ok(Acquired::Held(_)) => {}
                        Err(Error::BranchExists(_)) => {
                            next.reclaimed_double_create_refused = true;
                        }
                        Err(Error::UnknownBranch(_)) if state.reclaimed_owner0_res => {
                            next.reclaimed_double_create_refused = true;
                        }
                        Err(e) => panic!("unexpected acquire error: {e}"),
                    }
                }
                LeaseEffectsAction::BeginStepSubmit(r) => {
                    let fence = next.engine_fences[usize::from(r)].as_ref()?.to_fence();
                    match sqlite.begin_step(
                        &fence,
                        fence.turn,
                        crate::engine::STEP_SUBMIT,
                        &json!({"prompt": "work"}),
                    ) {
                        Ok(Begun::Fresh | Begun::Pending(_) | Begun::Done(_)) => {}
                        Err(Error::Fenced(_)) => {
                            next.stale_fence_rejected = true;
                            push_stale_fence(
                                &mut next.stale_fences,
                                next.engine_fences[usize::from(r)].take()?,
                            );
                        }
                        Err(e) => panic!("unexpected begin_step error: {e}"),
                    }
                }
                LeaseEffectsAction::OpenEffect { engine, staged } => {
                    let snap = EffectSnap {
                        id: format!("01H0000000000000000000000{}", next.turns_completed + 1),
                        turn: next.turns_completed + 1,
                        state: if staged {
                            EffectState::Staged
                        } else {
                            EffectState::Begun
                        },
                        has_lookup: !staged,
                        created_ms: state.now_ms,
                        updated_ms: state.now_ms,
                    };
                    let entry = build_effect_entry(&snap);
                    sqlite.open_effect(&entry).expect("open_effect");
                    let _ = engine;
                }
                LeaseEffectsAction::Renew(r) => {
                    let fence = next.engine_fences[usize::from(r)].as_ref()?.to_fence();
                    match sqlite.renew(&fence, LEASE_TTL) {
                        Ok(()) => {}
                        Err(Error::Fenced(_)) => {
                            next.stale_fence_rejected = true;
                            push_stale_fence(
                                &mut next.stale_fences,
                                next.engine_fences[usize::from(r)].take()?,
                            );
                        }
                        Err(e) => panic!("unexpected renew error: {e}"),
                    }
                }
                LeaseEffectsAction::FinishTurn(r) => {
                    let fence = next.engine_fences[usize::from(r)].as_ref()?.to_fence();
                    let next_turns = if state
                        .steps
                        .iter()
                        .any(|s| s.step == crate::engine::STEP_SUBMIT)
                    {
                        state.turns_completed + 1
                    } else {
                        state.turns_completed
                    };
                    let rec = build_record_b1(
                        state.branch_created_ms,
                        BranchStatus::Ready,
                        next_turns,
                        None,
                    );
                    let ev = RecordedEvent {
                        at_ms: state.now_ms,
                        activity: Activity::Status(BranchStatus::Ready),
                    };
                    match sqlite.finish(&fence, Some(&rec), Some(&ev)) {
                        Ok(()) => {
                            let stale = next.engine_fences[usize::from(r)].take()?;
                            push_stale_fence(&mut next.stale_fences, stale);
                            // If a Begun effect was still open when turn finished cleanly in model,
                            // keep it as Begun (orphans will turn it Unknown).
                        }
                        Err(Error::Fenced(_)) => {
                            next.stale_fence_rejected = true;
                            push_stale_fence(
                                &mut next.stale_fences,
                                next.engine_fences[usize::from(r)].take()?,
                            );
                        }
                        Err(e) => panic!("unexpected finish error: {e}"),
                    }
                }
                LeaseEffectsAction::TickLease => {
                    let l = state.lease.as_ref()?;
                    next.now_ms = l.expires_ms;
                    return Some(next);
                }
                LeaseEffectsAction::RecoverLease => {
                    let yard = make_yard(sqlite, clock, state.now_ms, 1);
                    let row = sqlite
                        .leases()
                        .expect("leases")
                        .into_iter()
                        .find(|l| l.branch == "b1")?;
                    let why = row.stale(state.now_ms)?;
                    let prev_owner = row
                        .owner
                        .as_deref()
                        .and_then(|o| o.strip_prefix("owner-"))
                        .and_then(|s| s.parse::<u8>().ok());
                    let recovery = recover::lease(&yard, &row, &why).expect("recover::lease");
                    assert!(
                        recovery.is_some(),
                        "expected recovery to take over stale lease"
                    );
                    if let Some(po) = prev_owner {
                        if let Some(f) = next.engine_fences[usize::from(po)].take() {
                            push_stale_fence(&mut next.stale_fences, f);
                        }
                    }
                }
                LeaseEffectsAction::ReconcileOrphans => {
                    let yard = make_yard(sqlite, clock, state.now_ms, 1);
                    crate::effects::reconcile::orphans(&yard, state.now_ms).expect("orphans");
                }
                LeaseEffectsAction::ReconcileRun => {
                    let yard = make_yard(sqlite, clock, state.now_ms, 1);
                    let was_unknown = state
                        .effect
                        .as_ref()
                        .is_some_and(|e| e.state == EffectState::Unknown);
                    let report = crate::effects::reconcile::run(&yard, state.now_ms)
                        .expect("reconcile::run");
                    if was_unknown
                        && report
                            .settled
                            .iter()
                            .any(|(_, s)| *s == EffectState::Confirmed)
                    {
                        next.settled_unknown_to_confirmed = true;
                    }
                }
                LeaseEffectsAction::DeleteBranch => {
                    for f in next.engine_fences.iter_mut().flatten() {
                        push_stale_fence(&mut next.stale_fences, f.clone());
                    }
                    next.engine_fences = [None, None];
                    sqlite.delete("b1").expect("delete");
                }
                LeaseEffectsAction::ProbeStaleFences => {
                    let rec = build_record_b1(
                        state.branch_created_ms,
                        BranchStatus::Ready,
                        state.turns_completed,
                        None,
                    );
                    for f in &state.stale_fences {
                        let fence = f.to_fence();
                        assert!(matches!(
                            sqlite.write(&rec, Some(&fence)),
                            Err(Error::Fenced(_))
                        ));
                        assert!(matches!(
                            sqlite.renew(&fence, LEASE_TTL),
                            Err(Error::Fenced(_))
                        ));
                        assert!(matches!(
                            sqlite.finish(&fence, Some(&rec), None),
                            Err(Error::Fenced(_))
                        ));
                        next.stale_fence_rejected = true;
                    }
                    return Some(next);
                }
            }

            Some(snapshot_model1(sqlite, &next))
        })
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always(
                "stale_fence_cannot_write_renew_or_finish",
                |_, state: &LeaseEffectsState| {
                    if state.stale_fences.is_empty() {
                        return true;
                    }
                    with_thread_db(|sqlite, clock| {
                        hydrate_model1(sqlite, clock, state);
                        let rec = build_record_b1(
                            state.branch_created_ms,
                            BranchStatus::Ready,
                            state.turns_completed,
                            None,
                        );
                        state.stale_fences.iter().all(|f| {
                            let fence = f.to_fence();
                            matches!(sqlite.write(&rec, Some(&fence)), Err(Error::Fenced(_)))
                                && matches!(sqlite.renew(&fence, LEASE_TTL), Err(Error::Fenced(_)))
                                && matches!(
                                    sqlite.finish(&fence, Some(&rec), None),
                                    Err(Error::Fenced(_))
                                )
                        })
                    })
                },
            ),
            Property::always(
                "turn_running_never_false_for_live_owning_lease",
                |_, state: &LeaseEffectsState| {
                    let Some(eff) = &state.effect else {
                        return true;
                    };
                    if eff.state != EffectState::Begun {
                        return true;
                    }
                    let live_owning = state.branch_status == Some(BranchStatusSnap::Running)
                        && Self::has_live_lease(state)
                        && state.turns_completed + 1 == eff.turn
                        && eff.created_ms >= state.branch_created_ms;
                    if !live_owning {
                        return true;
                    }
                    with_thread_db(|sqlite, clock| {
                        hydrate_model1(sqlite, clock, state);
                        let yard = make_yard(sqlite, clock, state.now_ms, 0);
                        let entry = build_effect_entry(eff);
                        crate::effects::reconcile::turn_running(&yard.store(), &entry)
                            .expect("turn_running")
                    })
                },
            ),
            Property::always(
                "obligations_surface_unknown_staged_and_lost_turn",
                |_, state: &LeaseEffectsState| {
                    if state.branch_status.is_none() && state.effect.is_none() {
                        return true;
                    }
                    with_thread_db(|sqlite, clock| {
                        hydrate_model1(sqlite, clock, state);
                        let yard = make_yard(sqlite, clock, state.now_ms, 1);
                        let owed = obligations::list(&yard.store(), None, state.now_ms)
                            .expect("obligations::list");
                        let kinds: BTreeSet<ObligationKind> = owed.iter().map(|o| o.kind).collect();
                        if let Some(eff) = &state.effect {
                            match eff.state {
                                EffectState::Unknown => {
                                    if !kinds.contains(&ObligationKind::UnknownEffect) {
                                        return false;
                                    }
                                }
                                EffectState::Staged => {
                                    if !kinds.contains(&ObligationKind::StagedEffect) {
                                        return false;
                                    }
                                }
                                EffectState::Begun => {
                                    let entry = build_effect_entry(eff);
                                    let running = crate::effects::reconcile::turn_running(
                                        &yard.store(),
                                        &entry,
                                    )
                                    .expect("turn_running");
                                    if !running && !kinds.contains(&ObligationKind::UnknownEffect) {
                                        return false;
                                    }
                                    if running && kinds.contains(&ObligationKind::UnknownEffect) {
                                        return false;
                                    }
                                }
                                _ => {}
                            }
                        }
                        if state.branch_status == Some(BranchStatusSnap::Interrupted)
                            && state.lost_reason.is_some()
                            && !kinds.contains(&ObligationKind::LostTurn)
                        {
                            return false;
                        }
                        true
                    })
                },
            ),
            Property::always(
                "reclaimed_reservation_never_double_creates",
                |_, state: &LeaseEffectsState| {
                    let Some(res) = &state.reservation else {
                        return true;
                    };
                    if res.owner_idx == 0 {
                        return true;
                    }
                    with_thread_db(|sqlite, clock| {
                        hydrate_model1(sqlite, clock, state);
                        let rec = build_record_b1(state.now_ms, BranchStatus::Running, 0, None);
                        matches!(
                            sqlite.acquire(&rec, &test_owner(0), LEASE_TTL),
                            Err(Error::BranchExists(_))
                        )
                    })
                },
            ),
            Property::sometimes(
                "crash_after_submit_and_begun_recovers_and_confirms",
                |_, state: &LeaseEffectsState| {
                    state.settled_unknown_to_confirmed
                        && state.lost_reason.is_some()
                        && state.branch_status == Some(BranchStatusSnap::Interrupted)
                        && state
                            .effect
                            .as_ref()
                            .is_some_and(|e| e.state == EffectState::Confirmed)
                },
            ),
            Property::sometimes(
                "stale_fence_rejected_after_takeover",
                |_, state: &LeaseEffectsState| state.stale_fence_rejected,
            ),
            Property::sometimes(
                "reclaimed_reservation_blocks_slow_owner",
                |_, state: &LeaseEffectsState| state.reclaimed_double_create_refused,
            ),
            Property::sometimes(
                "turn_2_after_recovery_keeps_begun_live",
                |_, state: &LeaseEffectsState| {
                    state.turns_completed >= 1
                        && state.branch_status == Some(BranchStatusSnap::Running)
                        && state
                            .lease
                            .as_ref()
                            .is_some_and(|l| l.generation >= 3 && l.owner_idx.is_some())
                        && state
                            .effect
                            .as_ref()
                            .is_some_and(|e| e.state == EffectState::Begun && e.turn == 2)
                },
            ),
        ]
    }
}

// ---------------------------------------------------------------------------
// Model 2: DAG `graph::advance` / `reopen` / `settle_unstarted`
// ---------------------------------------------------------------------------

const MAX_DAG_OPS: u8 = 9;
const DAG_NODES: [&str; 4] = ["n0", "n1", "n2", "n3"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum DagStatus {
    Waiting,
    Running,
    Ready,
    NoChanges,
    Merged,
    Failed,
    Interrupted,
    Blocked,
}

impl DagStatus {
    fn from_branch_status(s: &BranchStatus) -> Self {
        match s {
            BranchStatus::Waiting => Self::Waiting,
            BranchStatus::Running => Self::Running,
            BranchStatus::Ready => Self::Ready,
            BranchStatus::NoChanges => Self::NoChanges,
            BranchStatus::Merged { .. } => Self::Merged,
            BranchStatus::Failed { .. } => Self::Failed,
            BranchStatus::Interrupted => Self::Interrupted,
            BranchStatus::Blocked { .. } => Self::Blocked,
            other => panic!("unexpected DagStatus: {other:?}"),
        }
    }

    fn to_branch_status(self) -> BranchStatus {
        match self {
            Self::Waiting => BranchStatus::Waiting,
            Self::Running => BranchStatus::Running,
            Self::Ready => BranchStatus::Ready,
            Self::NoChanges => BranchStatus::NoChanges,
            Self::Merged => BranchStatus::Merged {
                target: String::new(),
                commit: "c1".into(),
            },
            Self::Failed => BranchStatus::Failed {
                reason: "boom".into(),
            },
            Self::Interrupted => BranchStatus::Interrupted,
            Self::Blocked => BranchStatus::Blocked {
                reason: "prerequisite blocked".into(),
            },
        }
    }

    fn is_blocking(self) -> bool {
        matches!(self, Self::Failed | Self::Interrupted | Self::Blocked)
    }

    fn satisfies(self, after: After) -> bool {
        match after {
            After::Settled => matches!(self, Self::Ready | Self::NoChanges | Self::Merged),
            After::Integrated => matches!(self, Self::NoChanges | Self::Merged),
        }
    }
}

/// Edges on the 4-node diamond DAG:
/// - `n1` depends on `n0` (`After::Settled`)
/// - `n2` depends on `n0` (`After::Integrated`)
/// - `n3` depends on `n1` (`After::Settled`) and `n2` (`After::Settled`)
const DAG_EDGES: [(usize, usize, After); 4] = [
    (1, 0, After::Settled),
    (2, 0, After::Integrated),
    (3, 1, After::Settled),
    (3, 2, After::Settled),
];

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct DagState {
    statuses: [DagStatus; 4],
    leases: [Option<FenceSnap>; 4],
    next_generation: u64,
    ops_used: u8,
    last_op_was_resume: bool,
    ever_all_blocked: bool,
    probe_settle_bad_overwrite: bool,
    probe_reopen_bad_overwrite: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum DagAction {
    SettleRunning(usize, DagStatus),
    Integrate(usize),
    RecoverReady(usize),
    AdvanceFrom(usize),
    ResumeGraph,
    ProbeSettleUnstarted(usize),
    ProbeReopen(usize),
}

fn dag_record(name: &str, status: BranchStatus, created_ms: u64, parent: Option<&str>) -> Record {
    let mut rec = build_record_b1(created_ms, status, 0, None);
    rec.info.name = name.to_owned();
    rec.info.git_branch = if name == "root" {
        String::new()
    } else {
        format!("by/{name}")
    };
    rec.info.parent = parent.map(str::to_owned);
    rec.info.depth = u32::from(parent.is_some());
    rec.start_base = Some("base-sha".into());
    rec
}

fn hydrate_dag(sqlite: &Arc<Sqlite>, clock: &Arc<AtomicU64>, state: &DagState) {
    clock.store(T0, Ordering::Relaxed);
    sqlite.clear_for_test().expect("clear sqlite");
    sqlite
        .raw_tx_for_test(|tx| {
            use rusqlite::params;
            let mut root = dag_record("root", BranchStatus::WaitingOnChildren, T0, None);
            root.info.children = DAG_NODES.iter().map(|s| (*s).to_owned()).collect();
            let root_json = serde_json::to_string(&root).expect("encode root");
            tx.execute(
                "INSERT INTO branches (incarnation, name, created_ms, record) VALUES (1, 'root', ?1, ?2)",
                params![T0 as i64, root_json],
            )
            .expect("insert root");

            for (idx, name) in DAG_NODES.iter().enumerate() {
                let inc = (idx + 2) as i64;
                let created = T0 + (idx as u64) * 10 + 10;
                let rec = dag_record(name, state.statuses[idx].to_branch_status(), created, Some("root"));
                let json = serde_json::to_string(&rec).expect("encode node");
                tx.execute(
                    "INSERT INTO branches (incarnation, name, created_ms, record) VALUES (?1, ?2, ?3, ?4)",
                    params![inc, name, created as i64, json],
                )
                .expect("insert node");

                if let Some(fence) = &state.leases[idx] {
                    let owner = test_owner(0);
                    tx.execute(
                        "INSERT INTO leases (branch, incarnation, generation, turn, owner, host, pid, \
                         pid_start, acquired_ms, expires_ms, deadline_ms) \
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, NULL)",
                        params![
                            name,
                            inc,
                            fence.generation as i64,
                            fence.turn as i64,
                            owner.id,
                            owner.host,
                            owner.pid,
                            owner.start,
                            T0 as i64,
                            (T0 + LEASE_TTL_MS) as i64,
                        ],
                    )
                    .expect("insert node lease");
                } else if fence_generation_needed(state, idx) > 0 {
                    let owner = test_owner(0);
                    tx.execute(
                        "INSERT INTO leases (branch, incarnation, generation, turn, owner, host, pid, \
                         pid_start, acquired_ms, expires_ms, deadline_ms) \
                         VALUES (?1, ?2, ?3, ?3, NULL, ?4, ?5, ?6, ?7, 0, NULL)",
                        params![
                            name,
                            inc,
                            state.next_generation as i64,
                            owner.host,
                            owner.pid,
                            owner.start,
                            T0 as i64,
                        ],
                    )
                    .expect("insert released lease");
                }
            }

            tx.execute(
                "INSERT INTO graph_revisions (parent, revision) VALUES ('root', 1)",
                [],
            )
            .expect("insert rev");
            for (dep, pre, after) in DAG_EDGES {
                tx.execute(
                    "INSERT INTO graph_edges (parent, dependent, prerequisite, after) \
                     VALUES ('root', ?1, ?2, ?3)",
                    params![DAG_NODES[dep], DAG_NODES[pre], <&'static str>::from(after)],
                )
                .expect("insert edge");
            }
            Ok(())
        })
        .expect("hydrate dag");
}

fn fence_generation_needed(state: &DagState, idx: usize) -> u64 {
    match state.statuses[idx] {
        DagStatus::Waiting | DagStatus::Blocked => 0,
        _ => state.next_generation,
    }
}

fn snapshot_dag(sqlite: &Arc<Sqlite>, prev: &DagState) -> DagState {
    let mut next = prev.clone();
    sqlite
        .raw_tx_for_test(|tx| {
            use rusqlite::OptionalExtension as _;
            for (idx, name) in DAG_NODES.iter().enumerate() {
                let text: String = tx
                    .query_row("SELECT record FROM branches WHERE name = ?1", [name], |r| {
                        r.get(0)
                    })
                    .expect("read node");
                let rec: Record = serde_json::from_str(&text).expect("decode node");
                next.statuses[idx] = DagStatus::from_branch_status(&rec.info.status);

                let lease: Option<(i64, i64, i64, Option<String>)> = tx
                    .query_row(
                        "SELECT incarnation, generation, turn, owner FROM leases WHERE branch = ?1",
                        [name],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                    )
                    .optional()
                    .expect("read node lease");
                next.leases[idx] = match lease {
                    Some((inc, gen, turn, Some(_))) => {
                        next.next_generation = next.next_generation.max(gen as u64 + 1);
                        Some(FenceSnap {
                            incarnation: inc,
                            generation: gen as u64,
                            turn: turn as u64,
                        })
                    }
                    Some((_, gen, _, None)) => {
                        next.next_generation = next.next_generation.max(gen as u64 + 1);
                        None
                    }
                    None => None,
                };
            }
            Ok(())
        })
        .expect("snapshot dag");
    if next.statuses[1..].iter().all(|s| *s == DagStatus::Blocked) {
        next.ever_all_blocked = true;
    }
    next
}

fn claim_only_start(
    yard: &Yard,
    mut record: Record,
    _options: &TaskOptions,
) -> Result<Option<Record>, Error> {
    record.info.base = record
        .start_base
        .take()
        .unwrap_or_else(|| "base-sha".into());
    record.info.status = BranchStatus::Running;
    let store = yard.store();
    let Some(_fence) = store.graph().claim(&record, store.owner(), LEASE_TTL)? else {
        return Ok(None);
    };
    Ok(Some(record))
}

struct DagModel;

impl Model for DagModel {
    type State = DagState;
    type Action = DagAction;

    fn init_states(&self) -> Vec<Self::State> {
        let _ = shared_env();
        vec![DagState {
            statuses: [
                DagStatus::Running,
                DagStatus::Waiting,
                DagStatus::Waiting,
                DagStatus::Waiting,
            ],
            leases: [
                Some(FenceSnap {
                    incarnation: 2,
                    generation: 1,
                    turn: 1,
                }),
                None,
                None,
                None,
            ],
            next_generation: 2,
            ops_used: 0,
            last_op_was_resume: false,
            ever_all_blocked: false,
            probe_settle_bad_overwrite: false,
            probe_reopen_bad_overwrite: false,
        }]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        if state.ops_used >= MAX_DAG_OPS {
            return;
        }
        for (i, st) in state.statuses.iter().enumerate() {
            match st {
                DagStatus::Running => {
                    actions.push(DagAction::SettleRunning(i, DagStatus::Ready));
                    actions.push(DagAction::SettleRunning(i, DagStatus::NoChanges));
                    actions.push(DagAction::SettleRunning(i, DagStatus::Failed));
                    if i == 0 {
                        actions.push(DagAction::SettleRunning(i, DagStatus::Interrupted));
                    }
                }
                DagStatus::Ready | DagStatus::Interrupted if i == 0 => {
                    actions.push(DagAction::Integrate(i));
                }
                DagStatus::Failed if i == 0 => {
                    actions.push(DagAction::RecoverReady(i));
                }
                _ => {}
            }
        }
        for i in 0..3 {
            if matches!(
                state.statuses[i],
                DagStatus::Ready
                    | DagStatus::NoChanges
                    | DagStatus::Merged
                    | DagStatus::Failed
                    | DagStatus::Interrupted
                    | DagStatus::Blocked
            ) {
                actions.push(DagAction::AdvanceFrom(i));
            }
        }
        if !state.last_op_was_resume
            && state.statuses[1..]
                .iter()
                .any(|s| matches!(s, DagStatus::Waiting | DagStatus::Blocked))
        {
            actions.push(DagAction::ResumeGraph);
        }
        // Probe guards against improper overwrites on non-Waiting / non-Blocked states.
        if state.ops_used == 2 {
            actions.push(DagAction::ProbeSettleUnstarted(0));
            actions.push(DagAction::ProbeReopen(1));
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        with_thread_db(|sqlite, clock| {
            hydrate_dag(sqlite, clock, state);
            let mut next = state.clone();
            next.ops_used += 1;
            next.last_op_was_resume = false;

            let yard = make_yard(sqlite, clock, T0, 0);
            let opts = TaskOptions::default();

            match action {
                DagAction::SettleRunning(i, outcome) => {
                    let fence = Fence {
                        branch: DAG_NODES[i].into(),
                        incarnation: (i + 2) as i64,
                        generation: state.leases[i].as_ref()?.generation,
                        turn: state.leases[i].as_ref()?.turn,
                    };
                    let mut rec = sqlite.read(DAG_NODES[i]).expect("read").expect("exists");
                    rec.info.status = outcome.to_branch_status();
                    let ev = RecordedEvent {
                        at_ms: T0,
                        activity: Activity::Status(rec.info.status.clone()),
                    };
                    sqlite
                        .finish(&fence, Some(&rec), Some(&ev))
                        .expect("finish running node");
                }
                DagAction::Integrate(i) => {
                    let mut rec = sqlite.read(DAG_NODES[i]).expect("read").expect("exists");
                    rec.info.status = DagStatus::Merged.to_branch_status();
                    sqlite.write(&rec, None).expect("integrate write");
                }
                DagAction::RecoverReady(i) => {
                    let mut rec = sqlite.read(DAG_NODES[i]).expect("read").expect("exists");
                    rec.info.status = DagStatus::Ready.to_branch_status();
                    sqlite.write(&rec, None).expect("recover ready write");
                }
                DagAction::AdvanceFrom(i) => {
                    let deps: Vec<String> = sqlite
                        .dependents(DAG_NODES[i])
                        .expect("dependents")
                        .into_iter()
                        .map(|d| d.dependent)
                        .collect();
                    advance_with(&yard, &deps, Some(&opts), claim_only_start)
                        .expect("advance_with");
                }
                DagAction::ResumeGraph => {
                    let waiting: Vec<String> = sqlite
                        .list()
                        .expect("list")
                        .into_iter()
                        .filter(|r| {
                            matches!(
                                r.info.status,
                                BranchStatus::Waiting | BranchStatus::Blocked { .. }
                            )
                        })
                        .map(|r| r.info.name)
                        .collect();
                    advance_with(&yard, &waiting, Some(&opts), claim_only_start)
                        .expect("resume advance_with");
                    next.last_op_was_resume = true;
                }
                DagAction::ProbeSettleUnstarted(i) => {
                    let rec = sqlite.read(DAG_NODES[i]).expect("read").expect("exists");
                    let was_waiting = state.statuses[i] == DagStatus::Waiting;
                    let changed = settle_unstarted(&yard.store(), &rec, BranchStatus::Interrupted)
                        .expect("settle_unstarted");
                    if !was_waiting && changed {
                        next.probe_settle_bad_overwrite = true;
                    }
                }
                DagAction::ProbeReopen(i) => {
                    let rec = sqlite.read(DAG_NODES[i]).expect("read").expect("exists");
                    let was_blocked = state.statuses[i] == DagStatus::Blocked;
                    let changed = reopen(&yard.store(), &rec).expect("reopen");
                    if !was_blocked && changed {
                        next.probe_reopen_bad_overwrite = true;
                    }
                }
            }

            Some(snapshot_dag(sqlite, &next))
        })
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always(
                "no_running_child_has_unmet_after_prerequisite",
                |_, state: &DagState| {
                    for (dep, pre, after) in DAG_EDGES {
                        if state.statuses[dep] == DagStatus::Running
                            && !state.statuses[pre].satisfies(after)
                        {
                            return false;
                        }
                    }
                    true
                },
            ),
            Property::always(
                "settle_unstarted_never_overwrites_non_waiting",
                |_, state: &DagState| !state.probe_settle_bad_overwrite,
            ),
            Property::always(
                "reopen_never_overwrites_non_blocked",
                |_, state: &DagState| !state.probe_reopen_bad_overwrite,
            ),
            Property::always(
                "reopened_or_resumed_graph_converges_without_stale_waiting_or_blocked",
                |_, state: &DagState| {
                    if !state.last_op_was_resume {
                        return true;
                    }
                    for i in 1..4 {
                        let prereqs: Vec<(usize, After)> = DAG_EDGES
                            .iter()
                            .filter(|(d, _, _)| *d == i)
                            .map(|(_, p, a)| (*p, *a))
                            .collect();
                        let any_blocking = prereqs
                            .iter()
                            .any(|(p, _)| state.statuses[*p].is_blocking());
                        match state.statuses[i] {
                            // A Waiting node after full resume must not have a blocking prerequisite.
                            DagStatus::Waiting if any_blocking => return false,
                            // A Waiting node after full resume must not have all prerequisites met.
                            DagStatus::Waiting
                                if prereqs
                                    .iter()
                                    .all(|(p, a)| state.statuses[*p].satisfies(*a)) =>
                            {
                                return false;
                            }
                            // A Blocked node after full resume must actually have a blocking prerequisite.
                            DagStatus::Blocked if !any_blocking => return false,
                            _ => {}
                        }
                    }
                    true
                },
            ),
            Property::sometimes(
                "multi_hop_dag_completes_all_dependents",
                |_, state: &DagState| {
                    state.statuses.iter().all(|s| {
                        matches!(
                            s,
                            DagStatus::Ready | DagStatus::NoChanges | DagStatus::Merged
                        )
                    })
                },
            ),
            Property::sometimes(
                "failure_propagates_to_unstarted_dependents",
                |_, state: &DagState| {
                    state.statuses[0] == DagStatus::Failed
                        && state.statuses[1..].iter().all(|s| *s == DagStatus::Blocked)
                },
            ),
            Property::sometimes(
                "reopen_rearms_downstream_and_completes",
                |_, state: &DagState| {
                    state.ever_all_blocked
                        && state.statuses[1..]
                            .iter()
                            .all(|s| matches!(s, DagStatus::Ready | DagStatus::NoChanges))
                },
            ),
        ]
    }
}

#[test]
fn stateright_lease_fencing_recovery_reconcile_and_obligations() {
    let checker = LeaseEffectsModel.checker().spawn_bfs().join();
    let count = checker.unique_state_count();
    eprintln!("LeaseEffectsModel unique states explored: {count}");
    checker.assert_properties();
}

#[test]
fn stateright_dag_advance_reopen_and_settle_unstarted() {
    let checker = DagModel.checker().spawn_bfs().join();
    let count = checker.unique_state_count();
    eprintln!("DagModel unique states explored: {count}");
    checker.assert_properties();
}

pub(crate) fn fresh_in_memory_yard(
    now_ms: u64,
    owner_idx: u8,
) -> (Arc<Sqlite>, Arc<AtomicU64>, Yard) {
    let clock = Arc::new(AtomicU64::new(now_ms));
    let sqlite = Arc::new(Sqlite::open_in_memory(clock.clone()).expect("open in-memory db"));
    let yard = make_yard(&sqlite, &clock, now_ms, owner_idx);
    (sqlite, clock, yard)
}

pub(crate) fn yard_with(
    sqlite: &Arc<Sqlite>,
    clock: &Arc<AtomicU64>,
    now_ms: u64,
    owner_idx: u8,
) -> Yard {
    make_yard(sqlite, clock, now_ms, owner_idx)
}

pub(crate) fn sample_record(
    name: &str,
    status: BranchStatus,
    created_ms: u64,
    turns: u32,
    parent: Option<&str>,
) -> Record {
    let mut rec = dag_record(name, status, created_ms, parent);
    rec.info.turns = turns;
    rec.checkpoint = Some(turns);
    rec
}

pub(crate) fn sample_effect(id: &str, branch: &str, turn: u32, created_ms: u64) -> EffectEntry {
    let mut entry = build_effect_entry(&EffectSnap {
        id: id.to_owned(),
        turn,
        state: EffectState::Begun,
        has_lookup: true,
        created_ms,
        updated_ms: created_ms,
    });
    entry.task = branch.to_owned();
    entry.branch = branch.to_owned();
    entry
}

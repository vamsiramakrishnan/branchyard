//! Durable state: `.branchyard/state.db`, and the directories the engine
//! owns (worktrees, private homes, delegation tokens).
//!
//! [`Store`] is what the engine uses. It forwards to a [`Backend`], the one
//! abstraction for durable state: branch records, the event log, journaled
//! steps, leases, harness process identities, cancel signals and steered
//! input. Local mode
//! uses [`crate::sqlite::Sqlite`]; `docs/durability.md` maps the same
//! operations onto PostgreSQL for the server.
//!
//! Every write for a running turn carries a [`Fence`]: the turn's lease and
//! the generation it was granted. A backend refuses a fenced write once the
//! lease has moved on, in the same transaction as the write, so an engine
//! that lost its lease cannot change the branch.
//!
//! A branch name is reserved by creating its row without a record, with
//! the reserving engine named like a lease's owner; the record is written
//! when the branch is created. A reservation whose engine is gone from this
//! host, or that is older than [`RESERVATION_TTL`], is reclaimed by
//! recovery. A record's `children`
//! belong to [`Store::add_child`] and to a graph commit that creates
//! children ([`crate::graph::GraphBackend::commit_graph`], which is how the
//! engine adds them): every other write keeps the list in the
//! store, so a turn that ends after it spawned children cannot drop them.

use branchyard_support::time::now_ms;
use branchyard_support::{CondvarExt as _, LockExt as _};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::delegation::Grant;
use crate::graph::GraphBackend;
use crate::storage::StorageBackend;
use crate::{
    proc, Activity, BranchInfo, BranchStatus, Error, Message, Provider, RecordedEvent, SteerState,
};

pub(crate) const DIR: &str = ".branchyard";

/// How long a lease lasts without renewal.
pub(crate) const LEASE_TTL: Duration = Duration::from_secs(30);
/// How often a running turn renews its lease.
pub(crate) const HEARTBEAT: Duration = Duration::from_secs(5);
/// How long a reservation may stay without its branch being created
/// before any engine may reclaim it. Creating the branch follows reserving
/// its name within the same call, so this is far longer than it takes.
pub(crate) const RESERVATION_TTL: Duration = Duration::from_secs(600);
/// How often a waiting reader looks for another process's writes.
const POLL: Duration = Duration::from_millis(100);

/// The `.branchyard` directory of the repository at `root`.
pub(crate) fn dir(root: &Path) -> PathBuf {
    root.join(DIR)
}

/// A branch's record: its public info and what the engine needs to continue
/// it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Record {
    pub info: BranchInfo,
    /// Milliseconds since the Unix epoch, for ordering.
    pub created_ms: u64,
    pub check: Option<Vec<String>>,
    /// `check` is its parent's, inherited because its spawn gave none.
    /// Siblings that inherited one whole-suite check pass it only together.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub check_inherited: bool,
    /// The limits its turns were last given (`--budget-usd`,
    /// `--max-turns`, `--max-minutes`), kept for a later turn that gives
    /// none: the `by send` that continues it after its engine stopped runs
    /// under the same limits, and `by inspect` still shows its budget. A
    /// turn that gives one replaces it. A parent's limits on a delegated
    /// child are in its grant and narrow these.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<crate::delegation::Limits>,
    /// The prompt of its last turn that recovery found cut off (submitted
    /// with an unknown outcome, or never run), until a turn submits a
    /// prompt again: `by send <branch> --retry` submits it again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<String>,
    /// The cut-off turn whose prompt `retry` holds had been asked to stop,
    /// so only a person starts it again. Cleared by the next turn.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stopped: bool,
    /// Command override, reused by sends and forks.
    pub command: Option<Vec<String>>,
    /// Private `HOME` when the branch runs isolated.
    pub home: Option<PathBuf>,
    /// What the harness's cumulative cost counts that is not the branch's
    /// own session's spend: for a forked session, the parent's cost at the
    /// fork, which the harness keeps reporting as part of the fork's; once
    /// a fresh session starts, minus the branch's cost before it, which
    /// the session's total does not count.
    pub cost_baseline: Option<f64>,
    /// The native session `cost_baseline` is for: the one its last turn
    /// ran, and `None` while a fresh session has not yet reported its id.
    /// Every turn that resumes it keeps the baseline, so a turn cut off
    /// before the harness reported its total, whose live estimate the
    /// branch's cost already counts, is not counted again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_session: Option<String>,
    /// The cumulative cost of each native session the branch left for
    /// another (after a rewind, or a fresh session), by session id: its
    /// baseline plus the branch's cost when it was left. A rewind can resume
    /// an older session, whose total is lower than the latest one's: the
    /// turn that resumes it sets the baseline from that total, so the
    /// branch's cost never falls. Empty for a record from before it was
    /// kept.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub session_costs: BTreeMap<String, f64>,
    /// Where the harness runs; `None` is local.
    #[serde(default)]
    pub provider: Option<Provider>,
    /// Once managed, later turns still need operator admission. The live
    /// reservation itself stays in the scheduler, never in this record.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub managed_sandbox: bool,
    /// What the branch may delegate, and for a delegated child the limits
    /// and denials its parent imposed. `None`: no delegation.
    #[serde(default)]
    pub grant: Option<Grant>,
    /// What to provision before each turn; secrets by source, never value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provision: Option<branchyard_provision::Provisioning>,
    /// Scratch areas the branch is bound to for every turn; see
    /// `crate::graph`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub bindings: Vec<crate::graph::Binding>,
    /// For a `waiting` branch created with an explicit base, that base,
    /// resolved when it was planned; without one it starts from its
    /// parent's branch as it is when it starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_base: Option<String>,
    /// The checkpoint the branch is at: `Some(0)` for its base, the last
    /// turn's after a turn, the rewound-to one after a rewind. `None` for a
    /// branch created before checkpoints were recorded. See
    /// `crate::checkpoint`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<u32>,
    /// A summary of earlier turns that the next turn's prompt starts with,
    /// because a rewind could not continue the harness's own session.
    /// Cleared once a turn submits it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    /// The branch's workspace lifecycle: what prepares its worktree and
    /// cleans up after it, and whether its setup completed. See
    /// `crate::workspace`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<crate::workspace::WorkspaceState>,
    /// Where the branch's next sandbox should come from when it has none
    /// kept: a provider snapshot of this branch's source (its parent, or
    /// itself after a rewind). Cleared once a turn has used it. See
    /// `crate::snapshots`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox_seed: Option<crate::snapshots::SandboxSeed>,
    /// The `merged` status the branch had when its running turn started: a
    /// turn that changes nothing keeps it, as its candidate is the one
    /// already integrated. Cleared when the turn ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged: Option<crate::BranchStatus>,
    /// Who the branch acts for at the connector gateway (its token's `sub`
    /// and `by_tenant`): a server's principal, recorded when the branch is
    /// created and inherited by its forks and children. `None`: the yard's
    /// gateway default. See `crate::connectors`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<crate::connectors::Actor>,
    /// The branch's plan, when it was started with one: while it is being
    /// written its turns run read-only. See `crate::plan`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<crate::plan::PlanState>,
    /// The goal a judge verifies when a turn ends ready. See `crate::goal`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<crate::goal::GoalState>,
    /// While the branch is [`crate::BranchStatus::WaitingOnChildren`]: what
    /// its parked turn ended with and what wakes it. See `crate::wake`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parked: Option<crate::wake::Parked>,
    /// Automatic wakes since the last turn something else started; bounded
    /// by the envelope's `max_wakes`.
    #[serde(default, skip_serializing_if = "crate::wake::is_zero")]
    pub wakes: u32,
    /// Why its last turn was lost when its engine stopped, until a turn
    /// tells its harness: recovery sets it, and the next turn's prompt
    /// starts with what happened. See `crate::wake::recovered_note`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lost: Option<String>,
    /// Tools the branch was started denying (`by run --deny`), ahead of
    /// every policy its turns run under, and passed on to its children.
    /// A delegated child's own come from its parent, in its grant.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny: Vec<String>,
    /// The person let the harness's own permissions decide what its profile
    /// cannot keep from the policy ([`crate::TaskOptions::unapproved_tools`])
    /// when this branch, or the branch it came from, was started. Its sends,
    /// forks and delegated children keep it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unapproved_tools: bool,
    /// What the branch's parent asked of the answer it reports with
    /// `report`, given at spawn: a schema and whether a result is required.
    /// Kept for the branch's life; see `crate::contract`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_contract: Option<crate::contract::ResultContract>,
    /// Delegated children that were removed, with what each one's subtree
    /// had spent: the ledger that keeps a removed child's spend in this
    /// branch's subtree cost and budget. Appended by the store as it
    /// deletes the child, and kept by every later write of this record, as
    /// its children are.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub removed: Vec<RemovedChild>,
    /// For a child its parent left to the engine to land: what became of
    /// that, and the turns the engine sent it to fix its work. See
    /// `crate::land`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landing: Option<crate::land::Landing>,
    /// While a turn runs and its record's `cost_usd` also counts what the
    /// turn has spent so far (its usage reports as they arrive, or on the
    /// model gateway its metered calls as they happen, so a parent, an
    /// ancestor's cap and `by show` see them): what the branch had spent
    /// before the turn. A gateway turn's cost is added to it when the turn
    /// ends, or when recovery ends it, so a call is never counted twice,
    /// and the turn's own cost ([`crate::Activity::TurnCost`]) is counted
    /// from it. Cleared when the turn ends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metered_from: Option<f64>,
    /// The repository skills it runs with, fixed when it was created and
    /// inherited by its forks, reincarnations and children; `None` when
    /// its base commit had none. See `crate::skills`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skills: Option<crate::skills::BranchSkills>,
    /// The person's skills folder (`~/.config/branchyard/skills/`) its
    /// turns read their own skills from, set when it was created by `by`
    /// outside any branch and inherited by its forks, reincarnations and
    /// children; `None` for a branch a server or the SDK created. See
    /// `crate::skills`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_skills: Option<PathBuf>,
    /// What the session was admitted with, resolved when it started and
    /// again only when its tools change; every turn uses it. See
    /// `crate::manifest`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub manifest: Option<crate::manifest::TurnManifest>,
    /// While a turn runs whose sandbox holds its own credential proxy with
    /// a per-turn secret: the hash of the secret, and the turn and manifest
    /// it is bound to. Cleared when the turn ends. See
    /// `crate::connectors::issue`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<crate::connectors::TurnCredential>,
    /// SHA-256 hex digest of the standing instructions last submitted in the
    /// branch's current session, so resumed ACP turns omit unchanged
    /// `<branchyard-instructions>` preambles while still delivering updates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions_digest: Option<String>,
    /// SHA-256 hex digest of the `Your tools:` capabilities line last
    /// submitted in the branch's current session, so resumed turns omit
    /// redundant copies.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities_digest: Option<String>,
}

/// A delegated child that was removed, as its parent's record remembers it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub(crate) struct RemovedChild {
    pub name: String,
    /// What it and its descendants had spent when it was removed;
    /// unreported costs count as zero.
    pub spent_usd: f64,
    /// Milliseconds since the Unix epoch.
    pub removed_ms: u64,
}

impl Record {
    /// Whether this, as it was read, is still what is `stored`.
    pub(crate) fn is_stored_as(&self, stored: Option<&Record>) -> Result<bool, Error> {
        let value = |record: &Record| {
            serde_json::to_value(record).map_err(|e| Error::State(format!("compare records: {e}")))
        };
        match stored {
            Some(stored) => Ok(value(stored)? == value(self)?),
            None => Ok(false),
        }
    }

    /// What this branch and its descendants have spent: its own reported
    /// cost, its removed children's, and its children's, read with
    /// `read`. Unreported costs count as zero.
    pub(crate) fn subtree_spent(&self, read: &mut dyn FnMut(&str) -> Option<Record>) -> f64 {
        fn walk(
            record: &Record,
            read: &mut dyn FnMut(&str) -> Option<Record>,
            seen: &mut std::collections::BTreeSet<String>,
        ) -> f64 {
            if !seen.insert(record.info.name.clone()) {
                return 0.0;
            }
            let mut children = 0.0;
            for name in &record.info.children {
                if let Some(child) = read(name) {
                    children += walk(&child, read, seen);
                }
            }
            record.info.cost_usd.unwrap_or(0.0) + record.removed_spent() + children
        }
        walk(self, read, &mut std::collections::BTreeSet::new())
    }

    /// What its removed children's subtrees had spent.
    pub(crate) fn removed_spent(&self) -> f64 {
        self.removed.iter().map(|r| r.spent_usd).sum()
    }
}

/// Record in `parent`'s ledger that its child `removed` is being deleted,
/// with what its subtree spent (its descendants read with `read`), and
/// take it off `parent`'s children: one list of children, which `inspect`,
/// `children` and the envelope all read. False, and nothing changed, when
/// `removed` is not one of `parent`'s delegated children (a fork names the
/// branch it came from as its parent too).
pub(crate) fn note_removed(
    parent: &mut Record,
    removed: &Record,
    read: &mut dyn FnMut(&str) -> Option<Record>,
) -> bool {
    let name = &removed.info.name;
    if !parent.info.children.contains(name) {
        return false;
    }
    parent.removed.push(RemovedChild {
        name: name.clone(),
        spent_usd: removed.subtree_spent(read),
        removed_ms: now_ms(),
    });
    parent.info.children.retain(|child| child != name);
    true
}

/// The right to write a branch's state for one turn: the branch's current
/// incarnation (a removed and recreated branch is a new one), the lease
/// generation, and the turn the lease was granted for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Fence {
    pub branch: String,
    pub incarnation: i64,
    pub generation: u64,
    /// The engine call the lease was granted for; the key of its journaled
    /// steps. Equal to the generation it was granted with; a recovery that
    /// takes the lease over keeps the turn and bumps the generation.
    pub turn: u64,
}

/// An engine instance that can hold leases: one per opened [`Store`].
#[derive(Clone, Debug)]
pub(crate) struct Owner {
    pub id: String,
    /// Host and boot, from [`proc::host`].
    pub host: String,
    pub pid: u32,
    /// The process's start time, from [`proc::start_time`].
    pub start: String,
}

impl Owner {
    fn new() -> Owner {
        static N: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        Owner {
            id: format!(
                "{pid}-{:x}-{}",
                branchyard_support::time::now_nanos(),
                N.fetch_add(1, Ordering::Relaxed)
            ),
            host: proc::host().to_owned(),
            pid,
            start: proc::own_start().to_owned(),
        }
    }
}

/// A branch's lease as stored.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LeaseRow {
    pub branch: String,
    pub incarnation: i64,
    pub generation: u64,
    pub turn: u64,
    /// `None` once released.
    pub owner: Option<String>,
    pub host: String,
    pub pid: u32,
    pub start: String,
    pub expires_ms: u64,
    /// The turn's `max_duration` deadline, when it has one.
    pub deadline_ms: Option<u64>,
}

/// Whether the process `pid` that started at `start` on `host` is known
/// to be gone: it ran on this host and boot, and is not running now.
pub(crate) fn gone(host: &str, pid: u32, start: &str) -> bool {
    host == proc::host() && !proc::alive(pid, start)
}

impl LeaseRow {
    /// Why this held lease no longer protects a live engine, if it does
    /// not: its owner is gone from this host, or it expired.
    pub fn stale(&self, now_ms: u64) -> Option<String> {
        self.owner.as_ref()?;
        if gone(&self.host, self.pid, &self.start) {
            return Some(format!(
                "its engine (pid {}) is no longer running",
                self.pid
            ));
        }
        if self.expires_ms <= now_ms {
            return Some(format!(
                "its engine's lease expired {}s ago",
                (now_ms - self.expires_ms) / 1000
            ));
        }
        None
    }
}

/// A name reserved for a branch not yet created, and the engine that
/// reserved it.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ReservationRow {
    pub name: String,
    /// The reserving [`Owner`]'s ID.
    pub owner: String,
    pub host: String,
    pub pid: u32,
    pub start: String,
    pub reserved_ms: u64,
}

impl ReservationRow {
    /// Why this reservation can be reclaimed, if it can: the engine that
    /// made it is gone from this host, or it is older than
    /// [`RESERVATION_TTL`].
    pub fn stale(&self, now_ms: u64) -> Option<String> {
        if gone(&self.host, self.pid, &self.start) {
            return Some(format!(
                "the engine that reserved it (pid {}) is no longer running",
                self.pid
            ));
        }
        let age = now_ms.saturating_sub(self.reserved_ms);
        (age >= RESERVATION_TTL.as_millis() as u64)
            .then(|| format!("it was reserved {}s ago and never created", age / 1000))
    }
}

/// What [`Backend::acquire`] found.
#[derive(Debug)]
pub(crate) enum Acquired {
    Granted(Fence),
    /// Another owner holds the lease.
    Held(LeaseRow),
    /// The stored record is not the one the caller read.
    Changed,
}

/// What [`Backend::amend`] found.
#[derive(Debug, PartialEq)]
pub(crate) enum Amended {
    Written,
    /// Someone holds the branch's lease, live or not.
    Held,
    /// The stored record is not the one the caller read.
    Changed,
}

/// A journaled step as [`Backend::begin_step`] found it.
#[derive(Debug, PartialEq)]
pub(crate) enum Begun {
    /// The intent is now recorded; carry out the effect.
    Fresh,
    /// An earlier attempt recorded this intent and no outcome: the effect
    /// may or may not have happened.
    Pending(Value),
    /// The step already completed with this outcome.
    Done(Value),
}

/// One journaled step.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct StepRow {
    pub step: String,
    pub intent: Value,
    pub outcome: Option<Value>,
}

/// A harness process started for a turn.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ProcessRow {
    pub pid: u32,
    pub pgid: u32,
    pub start: String,
    pub host: String,
}

/// Input queued for a branch's running turn, bound to that turn like a
/// cancel.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct SteerRow {
    pub id: u64,
    pub branch: String,
    /// The engine call ([`Fence::turn`]) it was queued for.
    pub turn: u64,
    pub by: String,
    pub text: String,
    pub requested_ms: u64,
    pub state: SteerState,
    /// The inbox message this input carries, when a message is being
    /// delivered into the running turn by steering
    /// ([`crate::inbox::SteerDelivery`]).
    pub message: Option<u64>,
    /// Whether that message is already delivered, by this input or, when
    /// it raced the turn's start, in the turn's prompt.
    pub message_delivered: bool,
}

impl SteerState {
    /// The stored state name (the text serde puts in `state`) and reason.
    pub(crate) fn columns(&self) -> (&'static str, Option<&str>) {
        let reason = match self {
            SteerState::Refused { reason } => Some(reason.as_str()),
            _ => None,
        };
        (self.into(), reason)
    }

    /// The state a row stores; an error for a name no state has, rather
    /// than reading it as a refusal.
    pub(crate) fn from_columns(
        state: &str,
        reason: Option<String>,
    ) -> Result<SteerState, crate::store_codec::CodecError> {
        match state {
            "pending" => Ok(SteerState::Pending),
            // `delivered` is what `written` was stored as before.
            "written" | "delivered" => Ok(SteerState::Written),
            "accepted" => Ok(SteerState::Accepted),
            "refused" => Ok(SteerState::Refused {
                reason: reason.unwrap_or_default(),
            }),
            other => Err(crate::store_codec::CodecError::UnknownText {
                field: "steer state",
                text: other.to_owned(),
            }),
        }
    }
}

/// One event in the repository-wide feed.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct FeedRow {
    pub id: u64,
    pub branch: String,
    pub event: RecordedEvent,
}

/// Durable state for one repository. Every method is atomic. Methods that
/// take a [`Fence`] fail with [`Error::Fenced`] unless the branch's lease
/// still has the fence's incarnation and generation, checked in the same
/// transaction as the write.
pub(crate) trait Backend: Send + Sync + fmt::Debug {
    /// Reserve `name` for `owner`; false if it is already taken.
    fn reserve(&self, name: &str, owner: &Owner) -> Result<bool, Error>;
    /// Give up a reservation that has no record yet.
    fn release(&self, name: &str) -> Result<(), Error>;
    /// Every reservation whose branch has not been created, with the engine
    /// that made it. A reservation made by an earlier version names no
    /// engine and is not listed.
    fn reservations(&self) -> Result<Vec<ReservationRow>, Error>;
    /// Free the name `row` reserved, unless it changed since it was read:
    /// created, released, or reserved again. True if it was freed.
    fn reclaim(&self, row: &ReservationRow) -> Result<bool, Error>;
    fn taken(&self, name: &str) -> Result<bool, Error>;
    /// The created branch's record; `None` for a reservation or no branch.
    fn read(&self, name: &str) -> Result<Option<Record>, Error>;
    /// Every created branch, oldest first.
    fn list(&self) -> Result<Vec<Record>, Error>;
    /// Replace the record, keeping the stored `children`.
    fn write(&self, record: &Record, fence: Option<&Fence>) -> Result<(), Error>;
    /// Children are added by a graph commit; this remains for tests and
    /// tools that build a tree directly.
    #[cfg_attr(not(test), allow(dead_code))]
    fn add_child(&self, parent: &str, child: &str) -> Result<(), Error>;
    /// Delete the branch's record, lease, steps, processes, cancels and
    /// steered input. Its events stay in the feed.
    fn delete(&self, name: &str) -> Result<(), Error>;

    /// Write `record` and take the branch's lease for a new turn, unless a
    /// lease is held. Creating a reserved branch requires that `owner` made
    /// the reservation; one that was reclaimed and reserved again by
    /// another engine is refused with [`Error::BranchExists`].
    #[cfg(test)]
    fn acquire(&self, record: &Record, owner: &Owner, ttl: Duration) -> Result<Acquired, Error> {
        self.acquire_from(None, record, &[], owner, ttl)
    }
    /// [`Backend::acquire`], only if the stored record is still `seen`:
    /// `record` was made from it, and writing one made from an older one
    /// would undo what another engine did in between. `events` are appended
    /// in the same transaction.
    fn acquire_from(
        &self,
        seen: Option<&Record>,
        record: &Record,
        events: &[RecordedEvent],
        owner: &Owner,
        ttl: Duration,
    ) -> Result<Acquired, Error>;
    fn renew(&self, fence: &Fence, ttl: Duration) -> Result<(), Error>;
    /// Write what `ending` says, if given, then release the lease:
    /// atomically.
    fn finish(&self, fence: &Fence, ending: Option<&Ending<'_>>) -> Result<(), Error>;
    /// Write what `ending` says of a branch that nobody holds, only if its
    /// stored record is still `seen`: atomically, and with no lease taken.
    /// Whoever finds a lease leaves it to its holder to go on, as a landing
    /// and a wake do, and here nobody would.
    fn amend(&self, seen: &Record, ending: &Ending<'_>) -> Result<Amended, Error>;
    /// Every held lease.
    fn leases(&self) -> Result<Vec<LeaseRow>, Error>;
    /// The branch's current incarnation; `None` for no such branch.
    fn incarnation(&self, name: &str) -> Result<Option<i64>, Error>;
    /// How the store names its repository: the PostgreSQL scope, or the
    /// repository directory's name for a `state.db` of its own.
    fn label(&self) -> String;
    /// The store's clock, in milliseconds since the Unix epoch: what lease
    /// expiry is measured against. SQLite, one host's file, uses this
    /// host's clock; PostgreSQL uses the database's, so engines on several
    /// hosts agree on when a lease expired without synchronized clocks.
    fn clock_ms(&self) -> Result<u64, Error>;
    /// Take over `lease`, as observed, for recovery: a new generation for
    /// the same turn. `None` if it changed meanwhile.
    fn take_over(
        &self,
        lease: &LeaseRow,
        owner: &Owner,
        ttl: Duration,
    ) -> Result<Option<Fence>, Error>;
    fn set_deadline(&self, fence: &Fence, deadline_ms: Option<u64>) -> Result<(), Error>;

    /// Record the intent of step `(branch, turn, step)` unless it exists.
    fn begin_step(
        &self,
        fence: &Fence,
        turn: u64,
        step: &str,
        intent: &Value,
    ) -> Result<Begun, Error>;
    fn finish_step(
        &self,
        fence: &Fence,
        turn: u64,
        step: &str,
        outcome: &Value,
    ) -> Result<(), Error>;
    /// Forget a step whose effect failed without effect, so it can run
    /// again.
    fn abandon_step(&self, fence: &Fence, turn: u64, step: &str) -> Result<(), Error>;
    /// [`Backend::begin_step`], and, when this call records the intent,
    /// mark the inbox messages `deliver` delivered in the same transaction
    /// (as [`Backend::mark_delivered`] does), stamped with the step's start
    /// time: a turn's prompt and the messages it carries become durable
    /// together, or neither does.
    fn begin_step_delivering(
        &self,
        fence: &Fence,
        turn: u64,
        step: &str,
        intent: &Value,
        deliver: &[u64],
    ) -> Result<Begun, Error>;
    /// [`Backend::abandon_step`], and return to pending, in the same
    /// transaction, those of `deliver` that the step's
    /// [`Backend::begin_step_delivering`] marked delivered (not ones a
    /// steered input or another path delivered).
    fn abandon_step_delivering(
        &self,
        fence: &Fence,
        turn: u64,
        step: &str,
        deliver: &[u64],
    ) -> Result<(), Error>;
    /// The steps of one turn of the branch's current incarnation.
    fn steps(&self, name: &str, turn: u64) -> Result<Vec<StepRow>, Error>;

    /// Host/boot recorded by the latest native start of this incarnation.
    fn execution_host(&self, name: &str) -> Result<Option<String>, Error>;

    fn record_process(&self, fence: &Fence, process: &ProcessRow) -> Result<(), Error>;
    /// The processes recorded for one turn.
    fn processes(&self, name: &str, turn: u64) -> Result<Vec<ProcessRow>, Error>;

    /// Ask the branch's running turn to stop; false when no turn holds its
    /// lease. The first request for a turn is kept.
    fn request_cancel(&self, name: &str, by: &str, subtree: bool) -> Result<bool, Error>;
    /// Who asked to cancel the fenced turn, if anyone did.
    fn cancel_requested(&self, fence: &Fence) -> Result<Option<String>, Error>;

    /// Queue `text` from `by` for the branch's running turn, bound to that
    /// turn as a cancel is; its ID, or `None` when no turn holds the
    /// branch's lease. With `message`, the input carries that inbox
    /// message, linked to it in the same transaction; it fails with
    /// [`Error::Denied`], queueing nothing, when the message is unknown or
    /// already delivered.
    fn request_steer(
        &self,
        name: &str,
        by: &str,
        text: &str,
        message: Option<u64>,
    ) -> Result<Option<u64>, Error>;
    /// The fenced turn's steered input still [`SteerState::Pending`],
    /// oldest first.
    fn pending_steers(&self, fence: &Fence) -> Result<Vec<SteerRow>, Error>;
    /// Record what became of the fenced turn's steered input `id`. When it
    /// carries an inbox message, the message's delivery moves in the same
    /// transaction: [`SteerState::Written`] or [`SteerState::Accepted`]
    /// marks it delivered, and returns its id if this call did so;
    /// [`SteerState::Refused`] returns a message this input had delivered
    /// to pending, unlinked, for the recipient's next turn start.
    fn settle_steer(
        &self,
        fence: &Fence,
        id: u64,
        state: &SteerState,
    ) -> Result<Option<u64>, Error>;
    /// One steered input of the branch's current incarnation.
    fn steer(&self, name: &str, id: u64) -> Result<Option<SteerRow>, Error>;

    /// Append an event to the branch's log; returns its sequence number in
    /// the branch, counting from 1.
    fn append(
        &self,
        name: &str,
        event: &RecordedEvent,
        fence: Option<&Fence>,
    ) -> Result<u64, Error>;
    /// Up to `limit` events of the branch with sequence numbers after
    /// `after`.
    fn events_since(
        &self,
        name: &str,
        after: u64,
        limit: usize,
    ) -> Result<Vec<(u64, RecordedEvent)>, Error>;
    /// How many events the branch has.
    fn event_count(&self, name: &str) -> Result<u64, Error>;
    /// Up to `limit` events of every branch with feed positions after
    /// `after`. Positions only grow, in commit order.
    fn feed_since(&self, after: u64, limit: usize) -> Result<Vec<FeedRow>, Error>;
    /// The last feed position; 0 when empty.
    fn head(&self) -> Result<u64, Error>;

    /// Store a harness-to-harness message: assigns its id (counting from 1
    /// across the repository) and `at_ms`, appends [`crate::Activity::Message`]
    /// to the log of each of its endpoints that is a stored branch (the
    /// person keeps none), and returns the stored copy. The row and the log
    /// entries are one transaction, as [`Backend::commit_handoff`]'s are:
    /// a failure writing either leaves neither, so no message exists that
    /// no log names and no log names a message that does not exist.
    /// `key` is its idempotency key as [`crate::messaging::Envelope::scoped_key`]
    /// scopes it, unique across the repository: a second row with the same
    /// key is refused by the store (the pipeline reads the first with
    /// [`Backend::message_by_key`] before it inserts). A message with a
    /// `handoff` is refused: that is [`Backend::commit_handoff`]'s.
    fn send_message(&self, message: &Message, key: Option<&str>) -> Result<Message, Error>;
    /// The message stored with idempotency `key`, if one was.
    fn message_by_key(&self, key: &str) -> Result<Option<Message>, Error>;
    /// Freeze a validated result, grant its artifacts and enqueue its next-turn
    /// message in one transaction, returning the original message on a retry.
    fn commit_handoff(&self, commit: &crate::handoff::HandoffCommit) -> Result<Message, Error>;
    /// One message by id, if it exists.
    fn message(&self, id: u64) -> Result<Option<Message>, Error>;
    /// Every message addressed to `to`, oldest first.
    fn inbox(&self, to: &str) -> Result<Vec<Message>, Error>;
    /// Messages eligible for this recipient turn, excluding handoffs queued
    /// after that turn had already begun opening.
    fn inbox_for_turn(&self, to: &str, turn: u64) -> Result<Vec<Message>, Error>;
    /// Mark these messages delivered; already-delivered and unknown ids are
    /// ignored. Steered input still queued with a message marked here
    /// finds it delivered ([`SteerRow::message_delivered`]) and is refused
    /// unwritten.
    fn mark_delivered(&self, ids: &[u64]) -> Result<(), Error>;
    /// The first message that answers the question `question_id`, if one
    /// has arrived.
    fn answer_to(&self, question_id: u64) -> Result<Option<Message>, Error>;
    /// The newest [`crate::glance::QUESTIONS_MAX`] questions and
    /// escalations that no message answers, oldest first.
    fn unanswered(&self) -> Result<Vec<Message>, Error>;
    /// The steered input carrying message `id`, if one was queued for it
    /// (see [`Backend::request_steer`]) and has not been refused.
    fn message_steer(&self, id: u64) -> Result<Option<u64>, Error>;
    /// Record that a waiter is blocked for an answer to question `id` until
    /// `until_ms` (milliseconds since the Unix epoch), or, with `None`,
    /// that it stopped waiting.
    fn set_awaiting(&self, id: u64, until_ms: Option<u64>) -> Result<(), Error>;
    /// Whether `from` sent a question that has no answer yet and a waiter
    /// whose deadline is after `now_ms`.
    fn awaiting_answer(&self, from: &str, now_ms: u64) -> Result<bool, Error>;
}

/// Ports reserved for branches (`BRANCHYARD_PORT`), one per branch name,
/// none shared: each is unique across the store (across every repository
/// in a PostgreSQL database). A branch's reservation is deleted with the
/// branch by [`Backend::delete`]. See `crate::workspace`.
pub(crate) trait PortBackend: Send + Sync + fmt::Debug {
    /// `branch`'s port. When it has none, reserve the first port from
    /// `start` on, wrapping within [`crate::workspace::PORT_RANGE`], that no
    /// branch holds and for which `usable` is true, in one transaction.
    fn reserve_port(
        &self,
        branch: &str,
        start: u16,
        usable: &(dyn Fn(u16) -> bool + Sync),
    ) -> Result<u16, Error>;
    /// `branch`'s reserved port, if it has one.
    fn port(&self, branch: &str) -> Result<Option<u16>, Error>;
}

/// What a sandbox row records: a branch's kept sandbox, or one of its
/// sandbox snapshots. See `crate::snapshots`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SandboxKind {
    /// The branch's sandbox, paused between turns (`keep = "pause"`).
    Kept,
    /// A provider snapshot taken at one of the branch's checkpoints.
    Snapshot,
}

impl SandboxKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SandboxKind::Kept => "kept",
            SandboxKind::Snapshot => "snapshot",
        }
    }

    pub fn parse(text: &str) -> Result<SandboxKind, Error> {
        match text {
            "kept" => Ok(SandboxKind::Kept),
            "snapshot" => Ok(SandboxKind::Snapshot),
            other => Err(Error::State(format!("unknown sandbox kind {other:?}"))),
        }
    }
}

/// A provider-side sandbox or snapshot a branch owns, so that a later turn,
/// a fork or a removal in any process can find it, and eviction can pick
/// the least recently used across the store.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SandboxRow {
    pub branch: String,
    pub incarnation: i64,
    pub kind: SandboxKind,
    /// Which provider holds it, and where: `crate::snapshots::provider_key`.
    pub provider: String,
    /// The sandbox's name, or the snapshot's handle.
    pub name: String,
    /// For a snapshot, its checkpoint; for a kept sandbox, the checkpoint
    /// its state corresponds to, once recorded.
    pub turn: Option<u32>,
    /// Provider details as JSON: `crate::snapshots::Detail`.
    pub detail: String,
    /// Last parked or taken, for least-recently-used eviction.
    pub used_ms: u64,
}

/// Sandboxes and sandbox snapshots owned by branches. A row is claimed by
/// deleting it ([`SandboxBackend::take_sandbox`]): whoever deletes it owns
/// the sandbox, so an engine resuming a kept sandbox and another evicting
/// it never both act on it. Rows of a branch are deleted with it by
/// [`Backend::delete`]; the provider-side sandboxes are the engine's to
/// destroy first.
pub(crate) trait SandboxBackend: Send + Sync + fmt::Debug {
    /// Insert or replace the row for (`branch`, `kind`, `name`).
    fn put_sandbox(&self, row: &SandboxRow) -> Result<(), Error>;
    /// Restore an interactive allocation only while its branch fence still holds.
    fn put_sandbox_fenced(&self, row: &SandboxRow, fence: &Fence) -> Result<(), Error>;
    /// Every row of `branch`, oldest first.
    fn sandboxes(&self, branch: &str) -> Result<Vec<SandboxRow>, Error>;
    /// Every row of `kind` in the store whose provider is `provider`, least
    /// recently used first.
    fn sandboxes_of(&self, kind: SandboxKind, provider: &str) -> Result<Vec<SandboxRow>, Error>;
    /// Delete the row and return it, or `None` if another took it first.
    fn take_sandbox(
        &self,
        branch: &str,
        kind: SandboxKind,
        name: &str,
    ) -> Result<Option<SandboxRow>, Error>;
}

/// Where a warm pool's slot is in its life. See `crate::pool`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SlotState {
    /// Its worktree is being made by the process its row names.
    Filling,
    /// Ready and unclaimed.
    Ready,
    /// Taken by the process its row names: for a branch, or to be
    /// discarded. Never ready again.
    Claimed,
}

impl SlotState {
    pub fn as_str(self) -> &'static str {
        match self {
            SlotState::Filling => "filling",
            SlotState::Ready => "ready",
            SlotState::Claimed => "claimed",
        }
    }

    pub fn parse(text: &str) -> Result<SlotState, Error> {
        match text {
            "filling" => Ok(SlotState::Filling),
            "ready" => Ok(SlotState::Ready),
            "claimed" => Ok(SlotState::Claimed),
            other => Err(Error::State(format!("unknown pool slot state {other:?}"))),
        }
    }
}

/// A warm pool's slot as stored: a prepared worktree on one host's
/// checkout (`place`), and who is making or taking it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SlotRow {
    pub id: String,
    /// `<hostname>:<repository root>`: only processes there see its
    /// worktree.
    pub place: String,
    /// The pool it belongs to: what made it (`crate::pool::recipe`).
    pub recipe: String,
    pub state: SlotState,
    /// The commit its worktree is at.
    pub base: String,
    /// Its worktree.
    pub path: String,
    /// JSON: the environment restored into it, how, and for a claim the
    /// branch's worktree (`crate::pool::Detail`).
    pub detail: String,
    /// The process filling or claiming it, as a lease names its holder.
    pub host: String,
    pub pid: u32,
    pub start: String,
    /// The branch it was claimed for; `None` when claimed to be discarded.
    pub branch: Option<String>,
    pub created_ms: u64,
    /// When it last changed state.
    pub changed_ms: u64,
}

/// Warm pool slots ([`SlotRow`]). A slot changes state only by
/// compare-and-set ([`PoolBackend::update_slot`]), so of several engines
/// claiming one ready slot exactly one gets it, and a claimed slot is
/// never ready again. Rows belong to no branch: deleting a branch leaves
/// them.
pub(crate) trait PoolBackend: Send + Sync + fmt::Debug {
    /// Insert a new row; fails if its id exists.
    fn insert_slot(&self, row: &SlotRow) -> Result<(), Error>;
    /// Every row at `place` (every place with `None`), oldest first.
    fn slots(&self, place: Option<&str>) -> Result<Vec<SlotRow>, Error>;
    /// Replace the row with `row` if it is still in state `expected`;
    /// whether it was.
    fn update_slot(&self, row: &SlotRow, expected: SlotState) -> Result<bool, Error>;
    /// Delete the row; whether it existed.
    fn delete_slot(&self, id: &str) -> Result<bool, Error>;
}

/// [`PortBackend`], [`SandboxBackend`], the outcome store
/// ([`crate::fleet::OutcomeBackend`]), the knowledge store
/// ([`crate::knowledge::KnowledgeBackend`]), pool slots ([`PoolBackend`])
/// the model usage store ([`crate::models::UsageBackend`]) and the effect
/// ledger ([`crate::effects::EffectBackend`]) and durable timers
/// ([`crate::timers::TimerBackend`]) together,
/// so a [`Store`] holds one trait object for them.
pub(crate) trait Extras:
    PortBackend
    + SandboxBackend
    + crate::fleet::OutcomeBackend
    + crate::knowledge::KnowledgeBackend
    + crate::memory::store::MemoryBackend
    + PoolBackend
    + crate::models::UsageBackend
    + crate::effects::EffectBackend
    + crate::timers::TimerBackend
{
}

impl<
        T: PortBackend
            + SandboxBackend
            + crate::fleet::OutcomeBackend
            + crate::knowledge::KnowledgeBackend
            + crate::memory::store::MemoryBackend
            + PoolBackend
            + crate::models::UsageBackend
            + crate::effects::EffectBackend
            + crate::timers::TimerBackend,
    > Extras for T
{
}

/// The port a reservation takes: from `start`, the first not in `taken`
/// for which `usable` holds.
pub(crate) fn pick_port(
    start: u16,
    taken: &std::collections::BTreeSet<u16>,
    usable: &(dyn Fn(u16) -> bool + Sync),
) -> Result<u16, Error> {
    let (low, high) = crate::workspace::PORT_RANGE;
    let start = start.clamp(low, high);
    let mut port = start;
    loop {
        if !taken.contains(&port) && usable(port) {
            return Ok(port);
        }
        port = crate::workspace::next_port(port);
        if port == start {
            return Err(Error::State(format!(
                "no free port between {low} and {high} for a branch"
            )));
        }
    }
}

/// Wakes readers in this process when events are appended to a store.
#[derive(Debug, Default)]
struct Signal {
    appended: Mutex<u64>,
    changed: Condvar,
}

fn signal_for(path: &Path) -> Arc<Signal> {
    static SIGNALS: OnceLock<Mutex<HashMap<PathBuf, Arc<Signal>>>> = OnceLock::new();
    let mut signals = SIGNALS
        .get_or_init(Default::default)
        .lock_recovering("task signals");
    signals.entry(path.to_path_buf()).or_default().clone()
}

/// The engine's handle on durable state. Cheap to clone; clones share the
/// backend and the owner identity.
#[derive(Clone, Debug)]
pub(crate) struct Store {
    dir: PathBuf,
    backend: Arc<dyn Backend>,
    /// Artifact and scratch-area metadata: the same backend as `backend`,
    /// coerced to a second trait object so that feature does not enlarge
    /// [`Backend`]. See [`crate::storage`].
    storage: Arc<dyn StorageBackend>,
    /// Dependencies and graph revisions: the same backend again, as for
    /// `storage`. See [`crate::graph`].
    graph: Arc<dyn GraphBackend>,
    /// Branch ports, kept sandboxes and sandbox snapshots: the same backend
    /// again, as one trait object for both. See [`PortBackend`] and
    /// [`SandboxBackend`].
    extras: Arc<dyn Extras>,
    owner: Arc<Owner>,
    signal: Arc<Signal>,
}

impl Store {
    /// Open the repository's store, creating `.branchyard/` and importing
    /// branch records and event logs left by earlier versions.
    pub fn open(root: &Path) -> Result<Store, Error> {
        let dir = dir(root);
        let worktrees = dir.join("worktrees");
        std::fs::create_dir_all(&worktrees)
            .map_err(|e| Error::State(format!("create {}: {e}", worktrees.display())))?;
        let backend = Arc::new(crate::sqlite::Sqlite::open(&dir)?);
        let signal = signal_for(backend.path());
        Ok(Store {
            dir,
            backend: crate::store_trace::Traced::wrap("sqlite", backend.clone()),
            storage: backend.clone(),
            graph: backend.clone(),
            extras: backend,
            owner: Arc::new(Owner::new()),
            signal,
        })
    }

    #[cfg(test)]
    pub(crate) fn with_sqlite_for_test(
        dir: PathBuf,
        backend: Arc<crate::sqlite::Sqlite>,
        owner: Owner,
    ) -> Store {
        let signal = signal_for(backend.path());
        Store {
            dir,
            backend: crate::store_trace::Traced::wrap("sqlite", backend.clone()),
            storage: backend.clone(),
            graph: backend.clone(),
            extras: backend,
            owner: Arc::new(owner),
            signal,
        }
    }

    /// Open the repository's store in the PostgreSQL database at `url`,
    /// scoped to `scope`, keeping `.branchyard/` for worktrees, homes and
    /// delegation tokens. Nothing is imported from `state.db`.
    #[cfg(feature = "postgres")]
    pub fn open_postgres(root: &Path, url: &str, scope: &str) -> Result<Store, Error> {
        let dir = dir(root);
        let worktrees = dir.join("worktrees");
        std::fs::create_dir_all(&worktrees)
            .map_err(|e| Error::State(format!("create {}: {e}", worktrees.display())))?;
        let backend = Arc::new(crate::pg::Postgres::open(url, scope)?);
        let signal = signal_for(&dir.join(format!("postgres/{scope}")));
        Ok(Store {
            dir,
            backend: crate::store_trace::Traced::wrap("postgres", backend.clone()),
            storage: backend.clone(),
            graph: backend.clone(),
            extras: backend,
            owner: Arc::new(Owner::new()),
            signal,
        })
    }

    /// The `.branchyard` directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// How the store names its repository: the PostgreSQL scope, or the
    /// repository directory's name for a `state.db` of its own. What a
    /// memory observation records as its `repo`.
    pub fn label(&self) -> String {
        self.backend.label()
    }

    /// Memory observations, rows and runs; see
    /// `crate::memory::store::MemoryBackend`.
    pub fn memory(&self) -> &dyn crate::memory::store::MemoryBackend {
        self.extras.as_ref()
    }

    pub fn owner(&self) -> &Owner {
        &self.owner
    }

    pub fn backend(&self) -> &dyn Backend {
        self.backend.as_ref()
    }

    /// Artifact and scratch-area metadata; see [`crate::storage`].
    pub fn storage(&self) -> &dyn StorageBackend {
        self.storage.as_ref()
    }

    /// Dependencies and graph revisions; see [`crate::graph`].
    pub fn graph(&self) -> &dyn GraphBackend {
        self.graph.as_ref()
    }

    /// Branch ports; see [`PortBackend`].
    pub fn ports(&self) -> &dyn PortBackend {
        self.extras.as_ref()
    }

    /// Kept sandboxes and sandbox snapshots; see [`SandboxBackend`].
    pub fn sandboxes(&self) -> &dyn SandboxBackend {
        self.extras.as_ref()
    }

    /// Finished branches' outcomes; see [`crate::fleet::OutcomeBackend`].
    pub fn outcomes(&self) -> &dyn crate::fleet::OutcomeBackend {
        self.extras.as_ref()
    }

    /// Repository knowledge; see [`crate::knowledge::KnowledgeBackend`].
    pub fn knowledge(&self) -> &dyn crate::knowledge::KnowledgeBackend {
        self.extras.as_ref()
    }

    /// Warm pool slots; see [`PoolBackend`].
    pub fn pool(&self) -> &dyn PoolBackend {
        self.extras.as_ref()
    }

    /// Calls through the model gateway; see [`crate::models::UsageBackend`].
    pub fn usage(&self) -> &dyn crate::models::UsageBackend {
        self.extras.as_ref()
    }

    /// The effect ledger and approval asks; see
    /// [`crate::effects::EffectBackend`].
    pub fn effects(&self) -> &dyn crate::effects::EffectBackend {
        self.extras.as_ref()
    }

    /// Durable timers; see [`crate::timers::TimerBackend`].
    pub fn timers(&self) -> &dyn crate::timers::TimerBackend {
        self.extras.as_ref()
    }

    pub fn worktree(&self, name: &str) -> PathBuf {
        self.dir.join("worktrees").join(name)
    }

    pub fn home(&self, name: &str) -> PathBuf {
        self.dir.join("homes").join(name)
    }

    /// `name`'s private temporary directory, the `TMPDIR` its local
    /// harness runs with; see `docs/egress.md`.
    pub fn tmp(&self, name: &str) -> PathBuf {
        self.dir.join("tmp").join(name)
    }

    /// Where `name`'s egress proxy keeps its certificate authority and the
    /// bundle its harness is told to trust, when its policy inspects a
    /// host; see `docs/egress.md`.
    pub fn egress(&self, name: &str) -> PathBuf {
        self.dir.join("egress").join(name)
    }

    /// The file turn `turn` of `name` has its model calls' contents
    /// appended to when `[models] audit = "contents"`
    /// (`docs/model-gateway.md`).
    pub(crate) fn model_audit(&self, name: &str, turn: u32) -> PathBuf {
        self.dir
            .join("models")
            .join("audit")
            .join(name)
            .join(format!("{turn}.jsonl"))
    }

    /// Where the engine running `name` writes its delegation token and the
    /// address of its broker, while a turn runs.
    pub fn token_path(&self, name: &str) -> PathBuf {
        self.dir.join("delegation").join(format!("{name}.json"))
    }

    /// Private context-window telemetry file for `name`, written atomically
    /// by the model gateway and exposed to Straitjacket (`CTX_WINDOW_FILE`)
    /// outside the branch worktree.
    pub(crate) fn context_window(&self, name: &str) -> PathBuf {
        self.dir.join("context").join(format!("{name}-window.json"))
    }

    /// Whether a record or reservation exists for `name`. An unreadable
    /// store counts as taken.
    pub fn taken(&self, name: &str) -> bool {
        self.backend.taken(name).unwrap_or(true)
    }

    /// Reserve `name`; false if it is already taken.
    pub fn reserve(&self, name: &str) -> Result<bool, Error> {
        self.backend.reserve(name, &self.owner)
    }

    /// Give up a reservation made by [`Store::reserve`].
    pub fn release(&self, name: &str) {
        branchyard_support::best_effort("release a name reservation", self.backend.release(name));
    }

    /// Replace the record outside any turn, for tests that build one: the
    /// engine changes a record only under its lease, so that it never
    /// undoes another engine's change. The `children` already stored are
    /// kept.
    #[cfg(test)]
    pub fn write(&self, record: &Record) -> Result<(), Error> {
        self.backend.write(record, None)
    }

    /// Replace the record for the fenced turn.
    pub fn write_fenced(&self, record: &Record, fence: &Fence) -> Result<(), Error> {
        self.backend.write(record, Some(fence))
    }

    /// Append `child` to `parent`'s children.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn add_child(&self, parent: &str, child: &str) -> Result<(), Error> {
        self.backend.add_child(parent, child)
    }

    pub fn read(&self, name: &str) -> Result<Record, Error> {
        if name.is_empty() || name.contains(['/', '\\']) || name.starts_with('.') {
            return Err(Error::UnknownBranch(name.to_owned()));
        }
        let read = self.backend.read(name)?;
        #[cfg(test)]
        crate::fault::after_read();
        read.ok_or_else(|| Error::UnknownBranch(name.to_owned()))
    }

    /// Every created branch, oldest first.
    pub fn list(&self) -> Result<Vec<Record>, Error> {
        self.backend.list()
    }

    /// Delete a branch's record and what the engine kept for its turns,
    /// whoever holds its lease; [`Store::delete_held`] outside tests.
    #[cfg(test)]
    pub fn delete(&self, name: &str) -> Result<(), Error> {
        self.backend.delete(name)
    }

    /// Delete a branch whose lease `lease` holds: its lease goes with its
    /// record, so the lease is spent, not released (releasing it after
    /// would find no lease and warn that another engine took it). On an
    /// error nothing was deleted, and the lease is released as usual.
    pub fn delete_held(&self, lease: Lease) -> Result<(), Error> {
        let mut lease = lease;
        // Stopped first, so no renewal races the delete.
        lease.heartbeat.take();
        self.backend.delete(&lease.fence.branch)?;
        lease.dropped = None;
        Ok(())
    }

    /// Write `record` and take its branch's lease for a new turn. Refused
    /// with [`Error::Running`] while a live engine holds it; a lease left by
    /// a stopped engine is reported as [`Taken::Stale`] for recovery first.
    /// `record` was made from `seen`, as [`Store::read`] returned it: once
    /// another engine has changed the branch, nothing is written and the
    /// answer is [`Taken::Changed`].
    pub fn acquire(&self, seen: &Record, record: &Record) -> Result<Taken, Error> {
        self.take(Some(seen), record, &[])
    }

    /// [`Store::acquire`], with the `events` that say why the record
    /// changed, so that no crash separates the two.
    pub fn acquire_saying(
        &self,
        seen: &Record,
        record: &Record,
        events: &[RecordedEvent],
    ) -> Result<Taken, Error> {
        let taken = self.take(Some(seen), record, events)?;
        self.notify();
        Ok(taken)
    }

    /// The lease of a branch whose name this engine reserved, written with
    /// its first `record` and `events`.
    pub fn create(&self, record: &Record, events: &[RecordedEvent]) -> Result<Taken, Error> {
        self.take(None, record, events)
    }

    /// `name`'s record as stored, and its lease, taken from it.
    pub fn hold(&self, name: &str) -> Result<(Record, Taken), Error> {
        loop {
            let record = self.read(name)?;
            match self.acquire(&record, &record)? {
                // Another engine finished with it in between.
                Taken::Changed => {}
                taken => return Ok((record, taken)),
            }
        }
    }

    /// Write what `ending` says of a branch that nobody holds and that is
    /// still as `seen` ([`Backend::amend`]).
    pub fn amend(&self, seen: &Record, ending: &Ending<'_>) -> Result<Amended, Error> {
        let amended = self.backend.amend(seen, ending)?;
        if amended == Amended::Written {
            self.notify();
        }
        Ok(amended)
    }

    fn take(
        &self,
        seen: Option<&Record>,
        record: &Record,
        events: &[RecordedEvent],
    ) -> Result<Taken, Error> {
        match self
            .backend
            .acquire_from(seen, record, events, &self.owner, LEASE_TTL)?
        {
            Acquired::Granted(fence) => Ok(Taken::Granted(Lease::new(self.clone(), fence)?)),
            Acquired::Changed => Ok(Taken::Changed),
            Acquired::Held(row) => match row.stale(self.backend.clock_ms()?) {
                Some(_) => Ok(Taken::Stale),
                None => Err(Error::Running(record.info.name.clone())),
            },
        }
    }

    /// Ask the branch's running turn to stop, on behalf of `by`. False when
    /// no turn is running.
    pub fn request_cancel(&self, name: &str, by: &str, subtree: bool) -> Result<bool, Error> {
        self.backend.request_cancel(name, by, subtree)
    }

    /// Append an event; wakes waiting readers.
    pub fn append(
        &self,
        name: &str,
        event: &RecordedEvent,
        fence: Option<&Fence>,
    ) -> Result<u64, Error> {
        let seq = self.backend.append(name, event, fence)?;
        self.notify();
        Ok(seq)
    }

    /// Wake readers waiting in this process.
    pub fn notify(&self) {
        let mut appended = self.signal.appended.lock_recovering("appended");
        *appended += 1;
        self.signal.changed.notify_all();
    }

    /// Wait until `ready` returns something or `timeout` passes. Appends in
    /// this process wake the wait at once; another process's are seen
    /// within [`POLL`].
    pub fn wait<T>(
        &self,
        timeout: Duration,
        mut ready: impl FnMut() -> Result<Option<T>, Error>,
    ) -> Result<Option<T>, Error> {
        // A timeout too long to add to the clock (`Duration::MAX`) is a wait
        // with no deadline.
        let deadline = Instant::now().checked_add(timeout);
        loop {
            let seen = *self.signal.appended.lock_recovering("appended");
            if let Some(found) = ready()? {
                return Ok(Some(found));
            }
            let now = Instant::now();
            let remaining = match deadline {
                Some(deadline) if now >= deadline => return Ok(None),
                Some(deadline) => POLL.min(deadline - now),
                None => POLL,
            };
            let appended = self.signal.appended.lock_recovering("appended");
            if *appended == seen {
                drop(
                    self.signal
                        .changed
                        .wait_timeout_recovering(appended, remaining, "changed"),
                );
            }
        }
    }
}

/// What a lease ends with, or what is amended with no lease: the branch's
/// record, and the events its log gets in the same transaction.
///
/// The fields are private and every constructor derives the
/// [`Activity::Status`] event from the record, so a branch's status cannot
/// change without its log saying so (rule P1 of
/// `docs/durability-contract.md`): there is no way to write one alone.
#[derive(Debug)]
pub(crate) struct Ending<'a> {
    record: &'a Record,
    events: Vec<RecordedEvent>,
}

impl<'a> Ending<'a> {
    /// `record`, and its status in the log, whether or not it changed: how a
    /// turn, a merge or a recovery ends.
    pub fn settled(record: &'a Record) -> Ending<'a> {
        Ending {
            record,
            events: vec![RecordedEvent {
                at_ms: now_ms(),
                activity: Activity::Status(record.info.status.clone()),
            }],
        }
    }

    /// `record`, and its status in the log only if it is no longer `was`:
    /// for a step that is not a turn, and must not read as one.
    pub fn changed(record: &'a Record, was: &BranchStatus) -> Ending<'a> {
        match record.info.status == *was {
            true => Ending {
                record,
                events: Vec::new(),
            },
            false => Ending::settled(record),
        }
    }

    /// Log `activity` too, before the status.
    pub fn after(mut self, activity: Activity) -> Ending<'a> {
        let event = RecordedEvent {
            at_ms: now_ms(),
            activity,
        };
        let status = matches!(
            self.events.last().map(|e| &e.activity),
            Some(Activity::Status(_))
        );
        self.events
            .insert(self.events.len() - usize::from(status), event);
        self
    }

    /// The record to store.
    pub fn record(&self) -> &Record {
        self.record
    }

    /// What to append to the log, in order.
    pub fn events(&self) -> &[RecordedEvent] {
        &self.events
    }
}

/// What [`Store::acquire`] got.
pub(crate) enum Taken {
    Granted(Lease),
    /// Held by an engine that stopped; recover the branch, then retry.
    Stale,
    /// Another engine changed the branch since it was read; read it again.
    Changed,
}

/// A held lease, renewed by a [`Heartbeat`] while held. Released when
/// dropped unless finished first, so neither a turn that never ran nor a
/// last write that failed keeps its branch.
pub(crate) struct Lease {
    store: Store,
    fence: Fence,
    heartbeat: Option<Heartbeat>,
    /// What becomes of it when it is dropped; `None` once it is finished.
    dropped: Option<Dropped>,
}

/// What becomes of a lease that its holder did not finish, or could not.
#[derive(Clone, Copy)]
enum Dropped {
    /// The branch is as its record says, and free.
    Released,
    /// The next recovery takes the branch over with its journal.
    Lapsed,
    /// Its holder settles the branch under its fence.
    Held,
}

impl fmt::Debug for Lease {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Lease").field("fence", &self.fence).finish()
    }
}

impl Lease {
    /// Hold `fence`'s lease, renewing it until it is finished or dropped.
    /// An error when the renewal cannot be started, in which case the lease
    /// is released, not left to expire.
    pub fn new(store: Store, fence: Fence) -> Result<Lease, Error> {
        // Built first: if the heartbeat cannot start, dropping this
        // releases the lease.
        let mut lease = Lease {
            store,
            fence,
            heartbeat: None,
            dropped: Some(Dropped::Released),
        };
        let heartbeat = Heartbeat::start(&lease.store, &lease.fence).map_err(|e| {
            Error::State(format!(
                "could not start the heartbeat that renews the lease on branch {}: {e}",
                lease.fence.branch
            ))
        })?;
        lease.heartbeat = Some(heartbeat);
        Ok(lease)
    }

    pub fn fence(&self) -> &Fence {
        &self.fence
    }

    /// Whether a renewal was refused because another engine took the
    /// lease.
    pub fn lost(&self) -> bool {
        self.heartbeat.as_ref().is_some_and(Heartbeat::lost)
    }

    /// Write the branch's record and what its log says of it, and release
    /// the lease, atomically; wakes waiting readers. When that fails, the
    /// lease is as if dropped: a branch whose last write failed is not busy
    /// until the lease runs out.
    pub fn finish(self, ending: &Ending<'_>) -> Result<(), Error> {
        let store = self.store.clone();
        self.end(Some(ending))?;
        store.notify();
        Ok(())
    }

    /// Release the lease, leaving the branch's record as it is stored.
    pub fn release(self) -> Result<(), Error> {
        self.end(None)
    }

    fn end(mut self, ending: Option<&Ending<'_>>) -> Result<(), Error> {
        self.heartbeat.take();
        let ended = self.store.backend.finish(&self.fence, ending);
        // Another engine has it: there is nothing left to give up.
        if matches!(ended, Ok(()) | Err(Error::Fenced(_))) {
            self.dropped = None;
        }
        ended
    }

    /// From here on, dropping the lease unfinished, or failing to finish it,
    /// leaves it lapsed instead of released: the next recovery takes the
    /// branch over with its journal, which a released one no longer has a
    /// claim to.
    pub fn leave_to_recovery(&mut self) {
        self.dropped = Some(Dropped::Lapsed);
    }

    /// Undo [`Lease::leave_to_recovery`].
    pub fn release_if_dropped(&mut self) {
        self.dropped = Some(Dropped::Released);
    }

    /// From here on, failing to finish the lease leaves it as
    /// [`Lease::hand_over`] does.
    pub fn hold_if_unfinished(&mut self) {
        self.dropped = Some(Dropped::Held);
    }

    /// Stop renewing the lease and leave it held in the store, for recovery
    /// to take over: what an engine that cannot record its turn's end does
    /// with it. It lapses on its own if recovery cannot run either.
    pub fn hand_over(mut self) -> Fence {
        self.hold_if_unfinished();
        self.fence.clone()
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.heartbeat.take();
        match self.dropped {
            None | Some(Dropped::Held) => {}
            Some(Dropped::Lapsed) => {
                branchyard_support::best_effort(
                    "let a lease lapse for the next recovery",
                    self.store.backend.renew(&self.fence, Duration::ZERO),
                );
            }
            // A lease dropped without finishing (an early return, a panic)
            // still has to be released, and nothing here can return the
            // error: so it is logged, and the lease expires on its own.
            Some(Dropped::Released) => {
                branchyard_support::best_effort(
                    "release a lease dropped without finish",
                    self.store.backend.finish(&self.fence, None),
                );
            }
        }
    }
}

/// Renews a lease every [`HEARTBEAT`] until dropped. `lost` turns true
/// once a renewal is refused because the lease moved on, or once renewals
/// have failed for so long that it is about to expire (see [`Renewals`]).
pub(crate) struct Heartbeat {
    stop: Arc<(Mutex<bool>, Condvar)>,
    lost: Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

/// What the heartbeat does after one renewal attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Beat {
    /// Renewed: the lease runs a full lifetime more from the attempt.
    Held,
    /// Not renewed, and the lease still has time: try again next beat.
    Retry,
    /// The lease is no longer this engine's, or will not be by the next
    /// beat: the turn must stop writing.
    Lost,
}

/// The heartbeat's record of its lease: when it was last renewed, and what
/// each attempt's result means. A store that is busy or unreadable for a
/// beat or two is waited out; one that stays so until less than a beat of
/// the lease is left makes the lease lost, said so, rather than found out
/// when another engine takes the branch.
struct Renewals {
    branch: String,
    beat: Duration,
    ttl: Duration,
    /// When the lease was last known to be renewed (or acquired).
    renewed: Instant,
}

impl Renewals {
    fn new(branch: &str, beat: Duration, ttl: Duration, now: Instant) -> Renewals {
        Renewals {
            branch: branch.to_owned(),
            beat,
            ttl,
            renewed: now,
        }
    }

    /// Take the result of a renewal that was `attempted` and answered at
    /// `finished`. A renewal that succeeds counts from when it was
    /// attempted (the store's clock started after that, so the lease runs
    /// at least that long); one that fails is weighed at `finished`, since
    /// a store that was busy for 30 seconds before it refused has used them.
    fn after(&mut self, attempted: Instant, finished: Instant, result: Result<(), Error>) -> Beat {
        let step = format!("renew the lease on branch {}", self.branch);
        match result {
            Ok(()) => {
                // Says so, once, if it had been failing.
                branchyard_support::best_effort_once(&step, Ok::<(), Error>(()));
                self.renewed = attempted;
                Beat::Held
            }
            // Another engine took it; the turn's own writes report that.
            Err(Error::Fenced(_)) => Beat::Lost,
            Err(error) => {
                // Once per outage, not once per beat.
                branchyard_support::best_effort_once(&step, Err::<(), _>(&error));
                let silent = finished.saturating_duration_since(self.renewed);
                if self.ttl.saturating_sub(silent) > self.beat {
                    return Beat::Retry;
                }
                branchyard_support::best_effort(
                    &format!("keep the lease on branch {}", self.branch),
                    Err::<(), _>(format!(
                        "it was not renewed for {}s and expires within one beat; treating it \
                         as lost",
                        silent.as_secs()
                    )),
                );
                Beat::Lost
            }
        }
    }
}

impl Heartbeat {
    /// Start renewing `fence`'s lease. A thread that cannot be started is an
    /// error for the caller: a lease nothing renews expires under the turn.
    pub fn start(store: &Store, fence: &Fence) -> std::io::Result<Heartbeat> {
        let (renewing, fence) = (store.clone(), fence.clone());
        let branch = fence.branch.clone();
        Heartbeat::start_with(&branch, HEARTBEAT, LEASE_TTL, move || {
            renewing.backend.renew(&fence, LEASE_TTL)
        })
    }

    /// [`Heartbeat::start`] with the beat, the lease's lifetime and the
    /// renewal given, so a test can run the real thread in milliseconds.
    fn start_with(
        branch: &str,
        beat: Duration,
        ttl: Duration,
        mut renew: impl FnMut() -> Result<(), Error> + Send + 'static,
    ) -> std::io::Result<Heartbeat> {
        let stop = Arc::new((Mutex::new(false), Condvar::new()));
        let lost = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (stopping, losing) = (stop.clone(), lost.clone());
        let mut renewals = Renewals::new(branch, beat, ttl, Instant::now());
        let thread = std::thread::Builder::new()
            .name(format!("by-lease-{branch}"))
            .spawn(move || {
                let (flag, wake) = &*stopping;
                let mut stopped = flag.lock_recovering("heartbeat stop flag");
                loop {
                    let deadline = Instant::now() + beat;
                    while !*stopped && Instant::now() < deadline {
                        let left = deadline.saturating_duration_since(Instant::now());
                        stopped = wake.wait_timeout_recovering(stopped, left, "wake").0;
                    }
                    if *stopped {
                        return;
                    }
                    let attempted = Instant::now();
                    let result = renew();
                    if renewals.after(attempted, Instant::now(), result) == Beat::Lost {
                        losing.store(true, Ordering::Release);
                        return;
                    }
                }
            })?;
        Ok(Heartbeat {
            stop,
            lost,
            thread: Some(thread),
        })
    }

    pub fn lost(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        let (flag, wake) = &*self.stop;
        *flag.lock_recovering("heartbeat stop flag") = true;
        wake.notify_all();
        if let Some(thread) = self.thread.take() {
            branchyard_support::join_reporting("lease heartbeat", thread);
        }
    }
}

#[cfg(test)]
mod drop_tests {
    use super::*;
    use branchyard_support::testing::{capture, Level};

    fn record(name: &str) -> Record {
        serde_json::from_value(serde_json::json!({
            "info": {
                "name": name, "git_branch": format!("by/{name}"), "worktree": "/w",
                "prompt": "p", "harness": "h", "profile": "p", "session": null,
                "parent": null, "base": "b", "candidate": null,
                "status": {"state": "running"}, "turns": 0, "cost_usd": null,
                "created_at": 0
            },
            "created_ms": 0, "check": null, "command": null, "home": null,
            "cost_baseline": null
        }))
        .unwrap()
    }

    fn lease_on(store: &Store, name: &str) -> Lease {
        assert!(store.reserve(name).unwrap());
        match store.create(&record(name), &[]).unwrap() {
            Taken::Granted(lease) => lease,
            _ => panic!("a fresh branch has no lease"),
        }
    }

    #[test]
    fn a_lease_dropped_without_finish_releases_quietly() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let lease = lease_on(&store, "quiet");
        let (_, events) = capture(|| drop(lease));
        assert!(events.is_empty(), "{events:?}");
        // Released: the branch can be leased again.
        assert!(matches!(
            store.create(&record("quiet"), &[]).unwrap(),
            Taken::Granted(_)
        ));
    }

    #[test]
    fn a_failed_release_on_drop_is_logged_not_lost() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let lease = lease_on(&store, "fenced");
        // The branch's record and lease go away under the holder, as when
        // another engine took the lease over: its release is now refused.
        store.delete("fenced").unwrap();
        let (_, events) = capture(|| drop(lease));
        let warnings: Vec<_> = events.iter().filter(|e| e.level == Level::WARN).collect();
        assert_eq!(warnings.len(), 1, "{events:?}");
        assert!(
            warnings[0]
                .text
                .contains("release a lease dropped without finish"),
            "{}",
            warnings[0].text
        );
    }

    /// One write that failed, on a disk that was full for a moment, used to
    /// leave the branch busy until the lease ran out.
    #[test]
    fn a_lease_whose_last_write_failed_is_not_held_any_longer() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let full = |refused: bool| {
            let db = rusqlite::Connection::open(store.dir.join("state.db")).unwrap();
            db.execute_batch(match refused {
                true => {
                    "CREATE TRIGGER full BEFORE UPDATE ON branches
                     BEGIN SELECT RAISE(ABORT, 'database or disk is full'); END;"
                }
                false => "DROP TRIGGER full;",
            })
            .unwrap();
        };
        let mut done = record("merged");
        let lease = lease_on(&store, "merged");
        done.info.status = crate::BranchStatus::Ready;
        full(true);
        let failed = lease.finish(&Ending::settled(&done)).unwrap_err();
        assert!(failed.to_string().contains("disk is full"), "{failed}");
        full(false);
        let (seen, taken) = store.hold("merged").unwrap();
        assert_eq!(seen.info.status, crate::BranchStatus::Running);
        let Taken::Granted(mut lease) = taken else {
            panic!("the branch is still held");
        };

        // The holder that settles the branch itself keeps it.
        lease.hold_if_unfinished();
        full(true);
        lease.finish(&Ending::settled(&done)).unwrap_err();
        full(false);
        assert!(matches!(store.hold("merged"), Err(Error::Running(_))));
    }

    /// A reader that waits for a change and looks at a held branch each time
    /// would wake itself otherwise, and never rest.
    #[test]
    fn only_an_amended_record_wakes_who_waits() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let lease = lease_on(&store, "looked-at");
        let seen = store.read("looked-at").unwrap();
        let appended = || *store.signal.appended.lock_recovering("appended");
        let amend = || store.amend(&seen, &Ending::settled(&seen)).unwrap();
        let before = appended();
        assert_eq!(amend(), Amended::Held);
        assert_eq!(appended(), before);
        lease.release().unwrap();
        let before = appended();
        assert_eq!(amend(), Amended::Written);
        assert_eq!(appended(), before + 1);
    }

    fn locked() -> Error {
        Error::State("database is locked".into())
    }

    /// A store that stays unreadable is said so once, not once a beat, and
    /// the lease is reported lost while it still has a beat to run, not
    /// found out when another engine takes the branch.
    #[test]
    fn renewals_that_keep_failing_are_logged_once_and_then_the_lease_is_lost() {
        let (beat, ttl) = (Duration::from_secs(5), Duration::from_secs(30));
        let start = Instant::now();
        let mut renewals = Renewals::new("flaky-store", beat, ttl, start);
        let (beats, events) = capture(|| {
            (1..=5)
                .map(|n| renewals.after(start + beat * n, start + beat * n, Err(locked())))
                .collect::<Vec<_>>()
        });
        // At 25s of 30 one beat is left: the next attempt may come too late.
        assert_eq!(
            beats,
            [
                Beat::Retry,
                Beat::Retry,
                Beat::Retry,
                Beat::Retry,
                Beat::Lost
            ]
        );
        let warnings: Vec<_> = events.iter().filter(|e| e.level == Level::WARN).collect();
        assert_eq!(warnings.len(), 2, "{events:?}");
        assert!(
            warnings[0]
                .text
                .contains("renew the lease on branch flaky-store")
                && warnings[0].text.contains("database is locked"),
            "{}",
            warnings[0].text
        );
        assert!(
            warnings[1]
                .text
                .contains("keep the lease on branch flaky-store")
                && warnings[1].text.contains("treating it as lost"),
            "{}",
            warnings[1].text
        );
    }

    #[test]
    fn a_renewal_that_recovers_resets_the_clock_and_says_so() {
        let (beat, ttl) = (Duration::from_secs(5), Duration::from_secs(30));
        let start = Instant::now();
        let mut renewals = Renewals::new("recovering-store", beat, ttl, start);
        let at = |n: u32| start + beat * n;
        let (beats, events) = capture(|| {
            vec![
                renewals.after(at(1), at(1), Err(locked())),
                renewals.after(at(2), at(2), Ok(())),
                // 20s after the start, but only 10s after the last renewal.
                renewals.after(at(4), at(4), Err(locked())),
            ]
        });
        assert_eq!(beats, [Beat::Retry, Beat::Held, Beat::Retry]);
        let recovered = events
            .iter()
            .filter(|e| e.level == Level::INFO && e.text.contains("recovered"))
            .count();
        assert_eq!(recovered, 1, "{events:?}");
    }

    #[test]
    fn a_lease_another_engine_took_is_lost_without_a_log_line() {
        let start = Instant::now();
        let mut renewals = Renewals::new("taken", HEARTBEAT, LEASE_TTL, start);
        let (beat, events) =
            capture(|| renewals.after(start, start, Err(Error::Fenced("moved".into()))));
        assert_eq!(beat, Beat::Lost);
        assert!(events.is_empty(), "{events:?}");
    }

    /// SQLite makes a writer wait up to 30 seconds for the lock before it
    /// gives up: a renewal attempted at 5s that is refused at 35s says the
    /// lease expired in the meantime, though only one beat had passed since
    /// the attempt began.
    #[test]
    fn a_renewal_that_waited_out_the_lease_before_failing_is_a_lost_lease() {
        let (beat, ttl) = (Duration::from_secs(5), Duration::from_secs(30));
        let start = Instant::now();
        let mut renewals = Renewals::new("long-wait", beat, ttl, start);
        let (lost, _) = capture(|| renewals.after(start + beat, start + beat + ttl, Err(locked())));
        assert_eq!(lost, Beat::Lost);
    }

    /// The thread itself: a store that never renews makes `lost` true, and
    /// one that does keeps renewing and never does.
    #[test]
    fn the_heartbeat_thread_reports_a_lease_it_cannot_renew_as_lost() {
        use std::sync::atomic::AtomicUsize;
        let (beat, ttl) = (Duration::from_millis(5), Duration::from_millis(100));
        let failing = Heartbeat::start_with("unrenewable", beat, ttl, || Err(locked())).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let counting = calls.clone();
        let healthy = Heartbeat::start_with("renewable", beat, ttl, move || {
            counting.fetch_add(1, Ordering::SeqCst);
            Ok(())
        })
        .unwrap();
        branchyard_testkit::wait::until("the unrenewable lease is reported lost", || {
            failing.lost()
        });
        branchyard_testkit::wait::until("the healthy lease was renewed repeatedly", || {
            calls.load(Ordering::SeqCst) >= 5
        });
        assert!(!healthy.lost());
    }
}

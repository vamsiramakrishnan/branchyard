//! One conformance suite for every [`Backend`]: SQLite always, PostgreSQL
//! with the `postgres` feature when `BY_TEST_POSTGRES_URL` names a
//! database the tests may create tables in. Each test gets its own store:
//! a fresh SQLite file, or a fresh repository scope in the database.

use std::sync::{Arc, Barrier};
use std::time::Duration;

use crate::effects::EffectBackend;
use crate::fleet::{BranchOutcome, OutcomeBackend, OutcomeRecord, TaskKind};
use crate::graph::GraphBackend;
use crate::knowledge::KnowledgeBackend;
use crate::memory::store::{
    Decision as MemoryDecision, MemoryBackend, MemoryFilter, MemoryStatus, NewMemoryRecord,
    RunCounts, RunOutcome, Scope, ABANDONED, LOST_RACE, NOTHING_NEW, PROPOSED,
};
use crate::memory::{EventRef, MemoryKind, NewObservation, ObservationKind, Visibility};
use crate::models::UsageBackend;
use crate::state::{
    Acquired, Amended, Backend, Begun, Ending, Fence, Owner, PoolBackend, PortBackend, ProcessRow,
    Record, SandboxBackend, SandboxKind, SandboxRow, SlotRow, SlotState,
};
use crate::storage::StorageBackend;
use crate::timers::TimerBackend;
use crate::{Activity, BranchStatus, Error, RecordedEvent, SteerState};
use crate::{KnowledgeEntry, KnowledgeScope, KnowledgeSource, KnowledgeStatus};
use branchyard_support::time::now_ms;

const TTL: Duration = Duration::from_secs(30);

/// A store for one test, and whatever must outlive it.
pub(crate) struct Opened {
    pub backend: Arc<dyn Backend>,
    /// The same backend, as [`StorageBackend`]: see [`crate::storage`].
    pub storage: Arc<dyn StorageBackend>,
    /// The same backend, as [`GraphBackend`]: see [`crate::graph`].
    pub graph: Arc<dyn GraphBackend>,
    /// The same backend, as [`PortBackend`].
    pub ports: Arc<dyn PortBackend>,
    /// Opens another handle on the same store, as a second engine would.
    pub again: Box<dyn Fn() -> Arc<dyn Backend>>,
    /// [`Opened::again`], as [`PortBackend`].
    pub again_ports: Box<dyn Fn() -> Arc<dyn PortBackend> + Send + Sync>,
    /// The same backend, as [`SandboxBackend`].
    pub sandboxes: Arc<dyn SandboxBackend>,
    /// [`Opened::again`], as [`SandboxBackend`].
    pub again_sandboxes: Box<dyn Fn() -> Arc<dyn SandboxBackend> + Send + Sync>,
    /// The same backend, as [`OutcomeBackend`].
    pub outcomes: Arc<dyn OutcomeBackend>,
    /// [`Opened::again`], as [`OutcomeBackend`].
    pub again_outcomes: Box<dyn Fn() -> Arc<dyn OutcomeBackend> + Send + Sync>,
    /// The same backend, as [`KnowledgeBackend`].
    pub knowledge: Arc<dyn KnowledgeBackend>,
    /// [`Opened::again`], as [`KnowledgeBackend`].
    pub again_knowledge: Box<dyn Fn() -> Arc<dyn KnowledgeBackend> + Send + Sync>,
    /// The same backend, as [`PoolBackend`].
    pub pool: Arc<dyn PoolBackend>,
    /// [`Opened::again`], as [`PoolBackend`].
    pub again_pool: Box<dyn Fn() -> Arc<dyn PoolBackend> + Send + Sync>,
    /// The same backend, as [`UsageBackend`].
    pub usage: Arc<dyn UsageBackend>,
    /// [`Opened::again`], as [`UsageBackend`].
    pub again_usage: Box<dyn Fn() -> Arc<dyn UsageBackend> + Send + Sync>,
    /// The same backend, as [`EffectBackend`].
    pub effects: Arc<dyn EffectBackend>,
    /// [`Opened::again`], as [`EffectBackend`].
    pub again_effects: Box<dyn Fn() -> Arc<dyn EffectBackend> + Send + Sync>,
    /// The same backend, as [`TimerBackend`].
    pub timers: Arc<dyn TimerBackend>,
    /// [`Opened::again`], as [`TimerBackend`].
    pub again_timers: Box<dyn Fn() -> Arc<dyn TimerBackend> + Send + Sync>,
    /// The same backend, as [`MemoryBackend`].
    pub memory: Arc<dyn MemoryBackend>,
    /// [`Opened::again`], as [`MemoryBackend`].
    pub again_memory: Box<dyn Fn() -> Arc<dyn MemoryBackend> + Send + Sync>,
    /// Runs SQL on the store's own database, behind the backend's back: to
    /// plant rows no backend writes (see [`corrupt`]).
    pub raw: Box<dyn Fn(&str)>,
    /// The tables' name prefix: `""` on SQLite, `"by_"` on PostgreSQL.
    pub prefix: &'static str,
    /// The repository column's value on PostgreSQL, where every repository
    /// shares the tables; `None` on SQLite, a file of one repository.
    pub scope: Option<String>,
    _cleanup: Box<dyn std::any::Any>,
}

/// A name no other test in this process (or database scope) uses.
#[cfg(feature = "postgres")]
pub(crate) fn unique(name: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}-{name}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

pub(crate) fn sqlite(name: &str) -> Opened {
    let scratch = branchyard_testkit::Scratch::new(&format!("conformance-{name}"));
    let dir = scratch.path().to_path_buf();
    let shared = Arc::new(crate::sqlite::Sqlite::open(&dir).unwrap());
    let open = {
        let dir = dir.clone();
        move || Arc::new(crate::sqlite::Sqlite::open(&dir).unwrap()) as Arc<dyn Backend>
    };
    let open_ports = {
        let dir = dir.clone();
        move || Arc::new(crate::sqlite::Sqlite::open(&dir).unwrap()) as Arc<dyn PortBackend>
    };
    let open_sandboxes = {
        let dir = dir.clone();
        move || Arc::new(crate::sqlite::Sqlite::open(&dir).unwrap()) as Arc<dyn SandboxBackend>
    };
    let open_outcomes = {
        let dir = dir.clone();
        move || Arc::new(crate::sqlite::Sqlite::open(&dir).unwrap()) as Arc<dyn OutcomeBackend>
    };
    let open_knowledge = {
        let dir = dir.clone();
        move || Arc::new(crate::sqlite::Sqlite::open(&dir).unwrap()) as Arc<dyn KnowledgeBackend>
    };
    let open_pool = {
        let dir = dir.clone();
        move || Arc::new(crate::sqlite::Sqlite::open(&dir).unwrap()) as Arc<dyn PoolBackend>
    };
    let open_usage = {
        let dir = dir.clone();
        move || Arc::new(crate::sqlite::Sqlite::open(&dir).unwrap()) as Arc<dyn UsageBackend>
    };
    let open_effects = {
        let dir = dir.clone();
        move || Arc::new(crate::sqlite::Sqlite::open(&dir).unwrap()) as Arc<dyn EffectBackend>
    };
    let open_timers = {
        let dir = dir.clone();
        move || Arc::new(crate::sqlite::Sqlite::open(&dir).unwrap()) as Arc<dyn TimerBackend>
    };
    let open_memory = {
        let dir = dir.clone();
        move || Arc::new(crate::sqlite::Sqlite::open(&dir).unwrap()) as Arc<dyn MemoryBackend>
    };
    let raw = {
        let dir = dir.clone();
        move |sql: &str| {
            rusqlite::Connection::open(dir.join("state.db"))
                .unwrap()
                .execute_batch(sql)
                .unwrap()
        }
    };
    Opened {
        raw: Box::new(raw),
        prefix: "",
        scope: None,
        effects: shared.clone(),
        again_effects: Box::new(open_effects),
        timers: shared.clone(),
        again_timers: Box::new(open_timers),
        memory: shared.clone(),
        again_memory: Box::new(open_memory),
        pool: shared.clone(),
        again_pool: Box::new(open_pool),
        usage: shared.clone(),
        again_usage: Box::new(open_usage),
        backend: shared.clone(),
        storage: shared.clone(),
        graph: shared.clone(),
        ports: shared.clone(),
        outcomes: shared.clone(),
        again_outcomes: Box::new(open_outcomes),
        knowledge: shared.clone(),
        again_knowledge: Box::new(open_knowledge),
        sandboxes: shared,
        again: Box::new(open),
        again_ports: Box::new(open_ports),
        again_sandboxes: Box::new(open_sandboxes),
        _cleanup: Box::new(scratch),
    }
}

/// The database the PostgreSQL tests use, if one is configured.
#[cfg(feature = "postgres")]
pub(crate) fn postgres_url() -> Option<String> {
    std::env::var("BY_TEST_POSTGRES_URL")
        .ok()
        .filter(|u| !u.is_empty())
}

#[cfg(feature = "postgres")]
pub(crate) fn postgres(name: &str) -> Option<Opened> {
    postgres_url().map(|url| postgres_at(url, name))
}

/// A store in the database at `url` (which may choose a schema with
/// `search_path`), under a fresh repository scope.
#[cfg(feature = "postgres")]
pub(crate) fn postgres_at(url: String, name: &str) -> Opened {
    let scope = format!("conformance-{}", unique(name));
    let shared = Arc::new(crate::pg::Postgres::open(&url, &scope).unwrap());
    let open = {
        let url = url.clone();
        let scope = scope.clone();
        move || Arc::new(crate::pg::Postgres::open(&url, &scope).unwrap()) as Arc<dyn Backend>
    };
    let open_ports = {
        let url = url.clone();
        let scope = scope.clone();
        move || Arc::new(crate::pg::Postgres::open(&url, &scope).unwrap()) as Arc<dyn PortBackend>
    };
    let open_sandboxes = {
        let url = url.clone();
        let scope = scope.clone();
        move || {
            Arc::new(crate::pg::Postgres::open(&url, &scope).unwrap()) as Arc<dyn SandboxBackend>
        }
    };
    let open_outcomes = {
        let url = url.clone();
        let scope = scope.clone();
        move || {
            Arc::new(crate::pg::Postgres::open(&url, &scope).unwrap()) as Arc<dyn OutcomeBackend>
        }
    };
    let open_knowledge = {
        let url = url.clone();
        let scope = scope.clone();
        move || {
            Arc::new(crate::pg::Postgres::open(&url, &scope).unwrap()) as Arc<dyn KnowledgeBackend>
        }
    };
    let open_pool = {
        let url = url.clone();
        let scope = scope.clone();
        move || Arc::new(crate::pg::Postgres::open(&url, &scope).unwrap()) as Arc<dyn PoolBackend>
    };
    let open_usage = {
        let url = url.clone();
        let scope = scope.clone();
        move || Arc::new(crate::pg::Postgres::open(&url, &scope).unwrap()) as Arc<dyn UsageBackend>
    };
    let open_effects = {
        let url = url.clone();
        let scope = scope.clone();
        move || Arc::new(crate::pg::Postgres::open(&url, &scope).unwrap()) as Arc<dyn EffectBackend>
    };
    let open_timers = {
        let url = url.clone();
        let scope = scope.clone();
        move || Arc::new(crate::pg::Postgres::open(&url, &scope).unwrap()) as Arc<dyn TimerBackend>
    };
    let open_memory = {
        let url = url.clone();
        let scope = scope.clone();
        move || Arc::new(crate::pg::Postgres::open(&url, &scope).unwrap()) as Arc<dyn MemoryBackend>
    };
    let raw = {
        let url = url.clone();
        move |sql: &str| {
            crate::pg::connect(&url)
                .unwrap()
                .batch_execute(sql)
                .unwrap()
        }
    };
    Opened {
        raw: Box::new(raw),
        prefix: "by_",
        scope: Some(scope.clone()),
        effects: shared.clone(),
        again_effects: Box::new(open_effects),
        timers: shared.clone(),
        again_timers: Box::new(open_timers),
        memory: shared.clone(),
        again_memory: Box::new(open_memory),
        pool: shared.clone(),
        again_pool: Box::new(open_pool),
        usage: shared.clone(),
        again_usage: Box::new(open_usage),
        backend: shared.clone(),
        storage: shared.clone(),
        graph: shared.clone(),
        ports: shared.clone(),
        outcomes: shared.clone(),
        again_outcomes: Box::new(open_outcomes),
        knowledge: shared.clone(),
        again_knowledge: Box::new(open_knowledge),
        sandboxes: shared,
        again_ports: Box::new(open_ports),
        again_sandboxes: Box::new(open_sandboxes),
        again: Box::new(open),
        _cleanup: Box::new(()),
    }
}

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

fn record_with_parent(name: &str, parent: Option<&str>) -> Record {
    let mut record = record(name);
    record.info.parent = parent.map(str::to_owned);
    record.info.status = BranchStatus::Ready;
    record
}

fn owner(id: &str) -> Owner {
    Owner {
        id: id.into(),
        host: crate::proc::host().into(),
        pid: std::process::id(),
        start: crate::proc::own_start().into(),
    }
}

fn event(n: u64) -> RecordedEvent {
    RecordedEvent {
        at_ms: n,
        activity: Activity::Warning(format!("event {n}")),
    }
}

fn granted(acquired: Acquired) -> Fence {
    match acquired {
        Acquired::Granted(fence) => fence,
        other => panic!("not granted: {other:?}"),
    }
}

/// A lease is taken from the record its engine read, or not at all, and what
/// it says is written with it.
pub(crate) fn taken_as_read(s: Opened) {
    let store = &s.backend;
    assert!(store.reserve("b", &owner("a")).unwrap());
    let first = granted(store.acquire(&record("b"), &owner("a"), TTL).unwrap());
    let read = store.read("b").unwrap().unwrap();
    // Another engine's turn ends in between.
    let mut merged = read.clone();
    merged.info.turns += 1;
    store
        .finish(&first, Some(&Ending::settled(&merged)))
        .unwrap();
    let said = store.events_since("b", 0, 100).unwrap().len();
    let mut next = read.clone();
    next.info.prompt = "from an old record".into();
    let from = |seen: &Record| {
        store
            .acquire_from(Some(seen), &next, &[event(1)], &owner("b"), TTL)
            .unwrap()
    };
    assert!(matches!(from(&read), Acquired::Changed));
    let stored = store.read("b").unwrap().unwrap();
    assert_eq!(stored.info.turns, merged.info.turns);
    assert_ne!(stored.info.prompt, next.info.prompt);
    assert_eq!(store.events_since("b", 0, 100).unwrap().len(), said);
    assert!(store.leases().unwrap().is_empty());
    granted(from(&stored));
    assert_eq!(
        store.read("b").unwrap().unwrap().info.prompt,
        next.info.prompt
    );
    assert_eq!(store.events_since("b", 0, 100).unwrap().len(), said + 1);
    // Held, it is the holder that is told of, whatever was read.
    assert!(matches!(from(&read), Acquired::Held(_)));
}

/// A branch that nobody holds is amended from the record as it was read, or
/// not at all, and is not held by it.
pub(crate) fn amended_as_read(s: Opened) {
    let store = &s.backend;
    assert!(store.reserve("b", &owner("a")).unwrap());
    let first = granted(store.acquire(&record("b"), &owner("a"), TTL).unwrap());
    let read = store.read("b").unwrap().unwrap();
    let mut next = read.clone();
    next.info.prompt = "amended".into();
    next.info.children = vec!["not its own to say".into()];
    let amend = |seen: &Record| {
        let ending = Ending::changed(&next, &seen.info.status).after(event(1).activity);
        store.amend(seen, &ending).unwrap()
    };
    let is = |prompt: &str, events: u64| {
        let stored = store.read("b").unwrap().unwrap();
        assert_eq!(stored.info.prompt, prompt);
        assert_eq!(stored.info.children, read.info.children);
        assert_eq!(store.event_count("b").unwrap(), events);
    };
    assert_eq!(amend(&read), Amended::Held);
    is(&read.info.prompt, 0);
    store.finish(&first, None).unwrap();
    assert_eq!(amend(&read), Amended::Written);
    is("amended", 1);
    assert!(store.leases().unwrap().is_empty());
    // Another engine changed it since that one was read.
    assert_eq!(amend(&read), Amended::Changed);
    is("amended", 1);
    // What the lease was before stays over, and a new one is the next.
    assert!(matches!(store.renew(&first, TTL), Err(Error::Fenced(_))));
    let next = granted(store.acquire(&record("b"), &owner("b"), TTL).unwrap());
    assert_eq!(next.generation, first.generation + 1);
    let mut gone = read.clone();
    gone.info.name = "gone".into();
    let ending = Ending::settled(&gone);
    assert_eq!(store.amend(&gone, &ending).unwrap(), Amended::Changed);
    assert!(store.read("gone").unwrap().is_none());
}

pub(crate) fn fencing(s: Opened) {
    let store = &s.backend;
    assert!(store.reserve("b", &owner("a")).unwrap());
    assert!(!store.reserve("b", &owner("a")).unwrap());
    let first = granted(store.acquire(&record("b"), &owner("a"), TTL).unwrap());
    assert_eq!((first.generation, first.turn), (1, 1));
    let Acquired::Held(row) = store.acquire(&record("b"), &owner("b"), TTL).unwrap() else {
        panic!("a held lease was granted twice");
    };
    assert_eq!(row.owner.as_deref(), Some("a"));
    assert_eq!(row.stale(now_ms()), None, "a live owner in this process");
    store.append("b", &event(1), Some(&first)).unwrap();

    let second = store.take_over(&row, &owner("b"), TTL).unwrap().unwrap();
    assert_eq!((second.generation, second.turn), (2, 1));
    assert_eq!(store.take_over(&row, &owner("c"), TTL).unwrap(), None);
    for refused in [
        store.write(&record("b"), Some(&first)),
        store.append("b", &event(2), Some(&first)).map(|_| ()),
        store.renew(&first, TTL),
        store.set_deadline(&first, Some(1)),
        store
            .begin_step(&first, 1, "x", &serde_json::json!({}))
            .map(|_| ()),
        store.record_process(
            &first,
            &ProcessRow {
                pid: 1,
                pgid: 1,
                start: "s".into(),
                host: "h".into(),
            },
        ),
        store.finish(&first, Some(&Ending::settled(&record("b")))),
    ] {
        assert!(
            matches!(&refused, Err(Error::Fenced(why)) if why.contains("superseded")),
            "{refused:?}"
        );
    }
    assert_eq!(store.append("b", &event(3), Some(&second)).unwrap(), 2);
    store
        .finish(&second, Some(&Ending::settled(&record("b"))))
        .unwrap();
    assert!(matches!(
        store.renew(&second, TTL),
        Err(Error::Fenced(why)) if why.contains("released")
    ));
    assert!(store.leases().unwrap().is_empty());
    assert_eq!(store.event_count("b").unwrap(), 3);
}

pub(crate) fn expiry(s: Opened) {
    let store = &s.backend;
    store.reserve("b", &owner("a")).unwrap();
    let fence = granted(
        store
            .acquire(&record("b"), &owner("a"), Duration::ZERO)
            .unwrap(),
    );
    let row = store.leases().unwrap().remove(0);
    assert!(row.stale(now_ms()).unwrap().contains("expired"));
    store.set_deadline(&fence, Some(99)).unwrap();
    assert_eq!(store.leases().unwrap()[0].deadline_ms, Some(99));
    store.finish(&fence, None).unwrap();
    let next = granted(store.acquire(&record("b"), &owner("b"), TTL).unwrap());
    assert_eq!((next.generation, next.turn), (2, 2));
    assert_eq!(store.leases().unwrap()[0].deadline_ms, None);
}

pub(crate) fn steps(s: Opened) {
    let store = &s.backend;
    store.reserve("b", &owner("a")).unwrap();
    let fence = granted(store.acquire(&record("b"), &owner("a"), TTL).unwrap());
    let intent = serde_json::json!({ "prompt": "p" });
    assert_eq!(
        store.begin_step(&fence, 1, "submit", &intent).unwrap(),
        Begun::Fresh
    );
    assert_eq!(
        store.begin_step(&fence, 1, "submit", &intent).unwrap(),
        Begun::Pending(intent.clone())
    );
    let outcome = serde_json::json!({ "turn": 1 });
    store.finish_step(&fence, 1, "submit", &outcome).unwrap();
    assert_eq!(
        store.begin_step(&fence, 1, "submit", &intent).unwrap(),
        Begun::Done(outcome.clone())
    );
    store.abandon_step(&fence, 1, "submit").unwrap();
    store.begin_step(&fence, 1, "merge", &intent).unwrap();
    store.abandon_step(&fence, 1, "merge").unwrap();
    let steps = store.steps("b", 1).unwrap();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].outcome, Some(outcome));
    assert!(store.finish_step(&fence, 2, "submit", &intent).is_err());
    assert!(store.steps("nope", 1).unwrap().is_empty());

    for pid in [7, 8, 7] {
        store
            .record_process(
                &fence,
                &ProcessRow {
                    pid,
                    pgid: 7,
                    start: format!("s{pid}"),
                    host: "h".into(),
                },
            )
            .unwrap();
    }
    let mut pids: Vec<u32> = store
        .processes("b", fence.turn)
        .unwrap()
        .iter()
        .map(|p| p.pid)
        .collect();
    pids.sort();
    assert_eq!(pids, [7, 8], "a repeated pid replaces its row");
    assert!(store.processes("b", 99).unwrap().is_empty());
}

pub(crate) fn cancels(s: Opened) {
    let store = &s.backend;
    store.reserve("b", &owner("a")).unwrap();
    assert!(matches!(
        store.request_cancel("nope", "x", false),
        Err(Error::UnknownBranch(_))
    ));
    assert!(!store.request_cancel("b", "x", false).unwrap(), "no turn");
    let fence = granted(store.acquire(&record("b"), &owner("a"), TTL).unwrap());
    assert!(store.request_cancel("b", "first", true).unwrap());
    assert!(store.request_cancel("b", "second", false).unwrap());
    assert_eq!(
        store.cancel_requested(&fence).unwrap().as_deref(),
        Some("first")
    );
    store.finish(&fence, None).unwrap();
    let next = granted(store.acquire(&record("b"), &owner("a"), TTL).unwrap());
    assert_eq!(store.cancel_requested(&next).unwrap(), None);
}

pub(crate) fn steers(s: Opened) {
    let store = &s.backend;
    store.reserve("b", &owner("a")).unwrap();
    assert!(matches!(
        store.request_steer("nope", "x", "t", None),
        Err(Error::UnknownBranch(_))
    ));
    assert_eq!(
        store.request_steer("b", "x", "t", None).unwrap(),
        None,
        "no turn"
    );
    let fence = granted(store.acquire(&record("b"), &owner("a"), TTL).unwrap());
    let first = store
        .request_steer("b", "alice", "one", None)
        .unwrap()
        .unwrap();
    let second = store
        .request_steer("b", "bob", "two", None)
        .unwrap()
        .unwrap();
    assert!(second > first);
    let pending = store.pending_steers(&fence).unwrap();
    assert_eq!(
        pending
            .iter()
            .map(|r| (
                r.id,
                r.by.as_str(),
                r.text.as_str(),
                r.turn,
                r.state.clone()
            ))
            .collect::<Vec<_>>(),
        [
            (first, "alice", "one", fence.turn, SteerState::Pending),
            (second, "bob", "two", fence.turn, SteerState::Pending)
        ]
    );
    assert!(pending
        .iter()
        .all(|r| r.branch == "b" && r.requested_ms > 0));
    store
        .settle_steer(&fence, first, &SteerState::Written)
        .unwrap();
    store
        .settle_steer(&fence, first, &SteerState::Accepted)
        .unwrap();
    let refused = SteerState::Refused {
        reason: "no".into(),
    };
    store.settle_steer(&fence, second, &refused).unwrap();
    assert!(store.pending_steers(&fence).unwrap().is_empty());
    assert_eq!(
        store.steer("b", first).unwrap().map(|r| r.state),
        Some(SteerState::Accepted)
    );
    assert_eq!(
        store.steer("b", second).unwrap().map(|r| r.state),
        Some(refused)
    );
    assert_eq!(store.steer("b", second + 100).unwrap(), None);

    // Settling is fenced: an engine whose lease was taken over cannot.
    let third = store
        .request_steer("b", "carol", "three", None)
        .unwrap()
        .unwrap();
    let row = store.leases().unwrap().remove(0);
    let taken = store.take_over(&row, &owner("b"), TTL).unwrap().unwrap();
    assert!(matches!(
        store.settle_steer(&fence, third, &SteerState::Written),
        Err(Error::Fenced(_))
    ));
    // The takeover keeps the turn, so its input is still that turn's.
    assert_eq!(store.pending_steers(&taken).unwrap().len(), 1);

    // Bound to its turn: the next turn does not see it.
    store.finish(&taken, None).unwrap();
    let next = granted(store.acquire(&record("b"), &owner("a"), TTL).unwrap());
    assert!(store.pending_steers(&next).unwrap().is_empty());
    let fourth = store
        .request_steer("b", "dan", "four", None)
        .unwrap()
        .unwrap();
    assert_eq!(
        store
            .pending_steers(&next)
            .unwrap()
            .iter()
            .map(|r| r.id)
            .collect::<Vec<_>>(),
        [fourth]
    );
    store.finish(&next, None).unwrap();
    store.delete("b").unwrap();
    assert_eq!(store.steer("b", fourth).unwrap(), None);
}

pub(crate) fn messages(s: Opened) {
    let store = &s.backend;
    let sent = store
        .send_message(
            &crate::Message {
                id: 0,
                from: "kid".into(),
                to: "parent".into(),
                kind: crate::MessageKind::Question,
                text: "should I rename the module?".into(),
                in_reply_to: None,
                at_ms: 0,
                delivered: false,
                handoff: None,
                next_turn: false,
                meta: None,
            },
            None,
        )
        .unwrap();
    assert!(sent.id > 0);
    assert!(sent.at_ms > 0);
    assert!(!sent.delivered);
    assert_eq!(store.message(sent.id).unwrap().as_ref(), Some(&sent));
    assert_eq!(store.message(sent.id + 999).unwrap(), None);

    // A second, unrelated message to someone else does not show up in
    // parent's inbox or as an answer to the first.
    store
        .send_message(
            &crate::Message {
                id: 0,
                from: "other".into(),
                to: "elsewhere".into(),
                kind: crate::MessageKind::Report,
                text: "tests pass".into(),
                in_reply_to: None,
                at_ms: 0,
                delivered: false,
                handoff: None,
                next_turn: false,
                meta: None,
            },
            None,
        )
        .unwrap();

    let inbox = store.inbox("parent").unwrap();
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].id, sent.id);
    assert!(!inbox[0].delivered);
    assert!(store.answer_to(sent.id).unwrap().is_none());

    store.mark_delivered(&[sent.id]).unwrap();
    assert!(store.inbox("parent").unwrap()[0].delivered);
    // Delivering twice, or an id nobody sent, is not an error.
    store.mark_delivered(&[sent.id, sent.id + 999]).unwrap();

    let answer = store
        .send_message(
            &crate::Message {
                id: 0,
                from: "parent".into(),
                to: "kid".into(),
                kind: crate::MessageKind::Answer,
                text: "yes, rename it".into(),
                in_reply_to: Some(sent.id),
                at_ms: 0,
                delivered: false,
                handoff: None,
                next_turn: false,
                meta: None,
            },
            None,
        )
        .unwrap();
    assert_eq!(store.answer_to(sent.id).unwrap().as_ref(), Some(&answer));
    assert_eq!(store.inbox("kid").unwrap(), [answer]);

    let note = |from: &str, to: &str, kind: crate::MessageKind| {
        store
            .send_message(
                &crate::Message {
                    id: 0,
                    from: from.into(),
                    to: to.into(),
                    kind,
                    text: "note".into(),
                    in_reply_to: None,
                    at_ms: 0,
                    delivered: false,
                    handoff: None,
                    next_turn: false,
                    meta: None,
                },
                None,
            )
            .unwrap()
    };
    let delivered = |id: u64| store.message(id).unwrap().unwrap().delivered;

    // Steering a message: linked in the steer's own transaction, delivered
    // as that input settles written or accepted, pending again if refused.
    store.reserve("m", &owner("a")).unwrap();
    let fence = granted(store.acquire(&record("m"), &owner("a"), TTL).unwrap());
    let one = note("kid", "m", crate::MessageKind::Report);
    let first = store
        .request_steer("m", "kid", "one", Some(one.id))
        .unwrap()
        .unwrap();
    assert_eq!(store.message_steer(one.id).unwrap(), Some(first));
    let row = store.pending_steers(&fence).unwrap().remove(0);
    assert_eq!((row.message, row.message_delivered), (Some(one.id), false));
    // A delivered or unknown message is refused, and nothing is queued.
    for id in [sent.id, one.id + 999] {
        assert!(matches!(
            store.request_steer("m", "kid", "x", Some(id)),
            Err(Error::Denied(_))
        ));
    }
    assert_eq!(store.pending_steers(&fence).unwrap().len(), 1);
    assert_eq!(
        store
            .settle_steer(&fence, first, &SteerState::Written)
            .unwrap(),
        Some(one.id)
    );
    assert!(delivered(one.id));
    assert_eq!(
        store
            .settle_steer(&fence, first, &SteerState::Accepted)
            .unwrap(),
        None,
        "delivered once"
    );
    let refused = SteerState::Refused {
        reason: "dropped".into(),
    };
    assert_eq!(store.settle_steer(&fence, first, &refused).unwrap(), None);
    assert!(!delivered(one.id), "refused after all: pending again");
    assert_eq!(store.message_steer(one.id).unwrap(), None);

    // The turn's start delivers it first: the queued input sees that, and
    // refusing it does not undo the delivery.
    let second = store
        .request_steer("m", "kid", "one", Some(one.id))
        .unwrap()
        .unwrap();
    store.mark_delivered(&[one.id]).unwrap();
    let row = store.pending_steers(&fence).unwrap().remove(0);
    assert_eq!((row.id, row.message_delivered), (second, true));
    assert_eq!(store.settle_steer(&fence, second, &refused).unwrap(), None);
    assert!(delivered(one.id));
    store.finish(&fence, None).unwrap();

    // A waiter for an answer counts until its deadline or the answer.
    let question = note("asker", "parent", crate::MessageKind::Question);
    assert!(!store.awaiting_answer("asker", 1_000).unwrap());
    store.set_awaiting(question.id, Some(5_000)).unwrap();
    assert!(store.awaiting_answer("asker", 1_000).unwrap());
    assert!(!store.awaiting_answer("asker", 6_000).unwrap(), "past it");
    assert!(!store.awaiting_answer("parent", 1_000).unwrap());
    store.set_awaiting(question.id, None).unwrap();
    assert!(!store.awaiting_answer("asker", 1_000).unwrap());
    store.set_awaiting(question.id, Some(5_000)).unwrap();
    let mut reply = note("parent", "asker", crate::MessageKind::Answer);
    reply.in_reply_to = Some(question.id);
    assert!(store.awaiting_answer("asker", 1_000).unwrap());
    store.send_message(&reply, None).unwrap();
    assert!(!store.awaiting_answer("asker", 1_000).unwrap(), "answered");

    // The messaging layer's columns (`crate::messaging`): a peer message
    // waits for the next turn without a handoff, carries its meta back
    // whole, and is found by its idempotency key, which names one row.
    let meta = crate::messaging::MessageMeta {
        kind: Some("step".into()),
        schema_version: Some(2),
        payload: Some(serde_json::json!({"n": 1, "files": ["a.rs"]})),
        trace: Some("00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01".into()),
        deadline_ms: Some(9_000),
    };
    let peer = crate::Message {
        id: 0,
        from: "a".into(),
        to: "b".into(),
        kind: crate::MessageKind::Peer,
        text: "step one done".into(),
        in_reply_to: None,
        at_ms: 0,
        delivered: false,
        handoff: None,
        next_turn: true,
        meta: Some(meta.clone()),
    };
    let stored = store.send_message(&peer, Some("a/step-1")).unwrap();
    assert!(stored.next_turn);
    assert_eq!(stored.meta.as_ref(), Some(&meta));
    let read = store.message(stored.id).unwrap().unwrap();
    assert_eq!(read, stored, "meta and next_turn read back as stored");
    assert_eq!(read.kind, crate::MessageKind::Peer);
    assert_eq!(store.inbox("b").unwrap(), std::slice::from_ref(&stored));
    assert_eq!(
        store.inbox_for_turn("b", 1).unwrap(),
        std::slice::from_ref(&stored),
        "no fence: the next turn to open delivers it"
    );
    assert_eq!(
        store.message_by_key("a/step-1").unwrap(),
        Some(stored.clone())
    );
    assert_eq!(store.message_by_key("a/step-2").unwrap(), None);
    assert_eq!(
        store.message_by_key("b/step-1").unwrap(),
        None,
        "scoped to the sender"
    );
    // A second row with the same key is refused by the store itself.
    assert!(store.send_message(&peer, Some("a/step-1")).is_err());
    assert_eq!(store.inbox("b").unwrap().len(), 1);
    // A message with nothing to carry has no meta.
    let plain = note("a", "b", crate::MessageKind::Peer);
    assert_eq!(plain.meta, None);
    assert_eq!(store.message(plain.id).unwrap().unwrap().meta, None);
}

/// An ordinary message and its two log entries are one transaction: a
/// failure writing the recipient's entry (injected as a trigger on the
/// events table) leaves neither the row, nor the sender's entry, nor the
/// idempotency key, and the same send succeeds once the fault is gone,
/// logging once on each side. Run on SQLite here and on PostgreSQL in CI.
pub(crate) fn message_logs(s: Opened) {
    let store = &s.backend;
    let raw = &s.raw;
    store.write(&record("sender"), None).unwrap();
    store.write(&record("receiver"), None).unwrap();
    let peer = |text: &str| crate::Message {
        id: 0,
        from: "sender".into(),
        to: "receiver".into(),
        kind: crate::MessageKind::Peer,
        text: text.into(),
        in_reply_to: None,
        at_ms: 0,
        delivered: false,
        handoff: None,
        next_turn: true,
        meta: None,
    };
    let logged = |branch: &str| -> Vec<u64> {
        store
            .events_since(branch, 0, 100)
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.1.activity {
                Activity::Message(m) => Some(m.id),
                _ => None,
            })
            .collect()
    };

    // A message is logged on both endpoints in the transaction that stores it.
    let first = store.send_message(&peer("one"), None).unwrap();
    assert_eq!(logged("sender"), [first.id]);
    assert_eq!(logged("receiver"), [first.id]);
    // The person keeps no log, and a branch that is not stored gets none.
    let mut to_person = peer("to the person");
    to_person.to = crate::PERSON.into();
    to_person.kind = crate::MessageKind::Question;
    to_person.next_turn = false;
    let asked = store.send_message(&to_person, None).unwrap();
    assert_eq!(logged("sender"), [first.id, asked.id]);
    assert_eq!(store.event_count("receiver").unwrap(), 1);

    // Fail the recipient's log entry: the sender's entry, written first in
    // the same transaction, and the row go with it.
    // A name of its own on PostgreSQL, where functions are shared by every
    // test in the database; the scope is unique to this test.
    let fault = format!(
        "fail_message_log_{}",
        s.scope
            .as_deref()
            .unwrap_or("")
            .replace(|c: char| !c.is_ascii_alphanumeric(), "_")
    );
    let (install, remove) = match &s.scope {
        None => (
            format!(
                "CREATE TRIGGER {fault} BEFORE INSERT ON events WHEN NEW.branch = 'receiver' \
                 BEGIN SELECT RAISE(ABORT, 'injected log failure'); END"
            ),
            format!("DROP TRIGGER {fault}"),
        ),
        Some(repo) => (
            format!(
                "CREATE FUNCTION {fault}() RETURNS trigger LANGUAGE plpgsql AS \
                 $$ BEGIN RAISE EXCEPTION 'injected log failure'; END $$; \
                 CREATE TRIGGER {fault} BEFORE INSERT ON by_events FOR EACH ROW \
                 WHEN (NEW.repo = '{repo}' AND NEW.branch = 'receiver') \
                 EXECUTE FUNCTION {fault}()"
            ),
            format!("DROP TRIGGER {fault} ON by_events; DROP FUNCTION {fault}()"),
        ),
    };
    raw(&install);
    let inbox_before = store.inbox("receiver").unwrap();
    let events_before = (
        store.event_count("sender").unwrap(),
        store.event_count("receiver").unwrap(),
    );
    let refused = store.send_message(&peer("two"), Some("sender/two"));
    raw(&remove);
    assert!(refused.is_err(), "the injected fault must fail the send");
    assert_eq!(store.inbox("receiver").unwrap(), inbox_before, "no row");
    assert_eq!(
        (
            store.event_count("sender").unwrap(),
            store.event_count("receiver").unwrap()
        ),
        events_before,
        "no log entry on either side"
    );
    assert_eq!(store.message_by_key("sender/two").unwrap(), None, "no key");

    // Retried without the fault, it is stored and logged once each.
    let retried = store
        .send_message(&peer("two"), Some("sender/two"))
        .unwrap();
    assert_eq!(
        store.message_by_key("sender/two").unwrap().as_ref(),
        Some(&retried)
    );
    assert_eq!(logged("sender"), [first.id, asked.id, retried.id]);
    assert_eq!(logged("receiver"), [first.id, retried.id]);
}

pub(crate) fn records(s: Opened) {
    let store = &s.backend;
    assert!(!store.taken("a").unwrap());
    assert!(store.reserve("a", &owner("a")).unwrap());
    assert!(store.taken("a").unwrap());
    assert_eq!(store.read("a").unwrap().map(|r| r.info.name), None);
    store.release("a").unwrap();
    assert!(!store.taken("a").unwrap());

    let mut older = record("z");
    older.created_ms = 1;
    let mut newer = record("a");
    newer.created_ms = 2;
    store.write(&newer, None).unwrap();
    store.write(&older, None).unwrap();
    // A written record is not released as a reservation.
    store.release("a").unwrap();
    let names: Vec<String> = store
        .list()
        .unwrap()
        .into_iter()
        .map(|r| r.info.name)
        .collect();
    assert_eq!(names, ["z", "a"]);

    store.add_child("a", "kid").unwrap();
    store.add_child("a", "kid").unwrap();
    store.add_child("a", "other").unwrap();
    assert!(matches!(
        store.add_child("nope", "kid"),
        Err(Error::UnknownBranch(_))
    ));
    // Every other write keeps the stored children.
    let mut rewritten = newer.clone();
    rewritten.info.turns = 3;
    store.write(&rewritten, None).unwrap();
    let read = store.read("a").unwrap().unwrap();
    assert_eq!(read.info.children, ["kid", "other"]);
    assert_eq!(read.info.turns, 3);

    // A deleted branch's events stay in the feed; a new branch of that
    // name numbers its own from 1.
    store.append("a", &event(1), None).unwrap();
    store.append("z", &event(2), None).unwrap();
    store.delete("a").unwrap();
    store.delete("a").unwrap();
    assert!(!store.taken("a").unwrap());
    assert!(matches!(
        store.events_since("a", 0, 10),
        Err(Error::UnknownBranch(_))
    ));
    assert!(matches!(
        store.event_count("a"),
        Err(Error::UnknownBranch(_))
    ));
    store.write(&record("a"), None).unwrap();
    assert_eq!(store.append("a", &event(3), None).unwrap(), 1);
    let feed: Vec<(String, u64)> = store
        .feed_since(0, 10)
        .unwrap()
        .into_iter()
        .map(|f| (f.branch, f.event.at_ms))
        .collect();
    assert_eq!(feed, [("a".into(), 1), ("z".into(), 2), ("a".into(), 3)]);
}

/// Deleting a delegated child writes what its subtree spent into its
/// parent's ledger in the same transaction, and later writes of the
/// parent keep it, as they keep its children. A fork, which names the
/// branch it came from as its parent but is not its child, leaves no entry.
pub(crate) fn removed_children(s: Opened) {
    let store = &s.backend;
    let spent = |name: &str, parent: Option<&str>, cost: f64| {
        let mut r = record_with_parent(name, parent);
        r.info.cost_usd = Some(cost);
        r
    };
    store.write(&spent("root", None, 0.5), None).unwrap();
    store
        .write(&spent("kid", Some("root"), 0.25), None)
        .unwrap();
    store
        .write(&spent("grandkid", Some("kid"), 0.125), None)
        .unwrap();
    store
        .write(&spent("fork", Some("root"), 1.0), None)
        .unwrap();
    store.add_child("root", "kid").unwrap();
    store.add_child("kid", "grandkid").unwrap();

    store.delete("grandkid").unwrap();
    store.delete("kid").unwrap();
    store.delete("fork").unwrap();
    let root = store.read("root").unwrap().unwrap();
    assert_eq!(root.removed.len(), 1, "{:?}", root.removed);
    assert_eq!(root.removed[0].name, "kid");
    assert!((root.removed[0].spent_usd - 0.375).abs() < 1e-9);
    assert!((root.subtree_spent(&mut |_| None) - 0.875).abs() < 1e-9);

    // The removed child left its parent's children: one list, which
    // inspect and children both read.
    assert!(root.info.children.is_empty(), "{:?}", root.info.children);

    // A stale write of the parent keeps the ledger, and does not bring the
    // removed child back.
    let mut stale = spent("root", None, 0.5);
    stale.info.children = vec!["kid".into()];
    store.write(&stale, None).unwrap();
    let root = store.read("root").unwrap().unwrap();
    assert_eq!(root.removed.len(), 1);
    assert!(root.info.children.is_empty(), "{:?}", root.info.children);
}

pub(crate) fn reservations(s: Opened) {
    let store = &s.backend;
    assert!(store.reserve("r", &owner("a")).unwrap());
    let rows = store.reservations().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!((rows[0].name.as_str(), rows[0].owner.as_str()), ("r", "a"));
    // Only the reserving engine may create it.
    assert!(matches!(
        store.acquire(&record("r"), &owner("b"), TTL),
        Err(Error::BranchExists(_))
    ));
    // A stale read does not free a name reserved again since.
    let stale = rows[0].clone();
    assert!(store.reclaim(&stale).unwrap());
    assert!(!store.taken("r").unwrap());
    assert!(store.reserve("r", &owner("c")).unwrap());
    assert!(!store.reclaim(&stale).unwrap(), "reserved again since");
    assert!(store.taken("r").unwrap());
    // Creating it clears the reservation.
    granted(store.acquire(&record("r"), &owner("c"), TTL).unwrap());
    assert!(store.reservations().unwrap().is_empty());
    let mut current = stale;
    current.owner = "c".into();
    assert!(
        !store.reclaim(&current).unwrap(),
        "a created branch is kept"
    );
    assert!(store.taken("r").unwrap());
}

pub(crate) fn events(s: Opened) {
    let store = &s.backend;
    assert_eq!(store.head().unwrap(), 0);
    assert!(store.feed_since(0, 10).unwrap().is_empty());
    store.write(&record("a"), None).unwrap();
    store.write(&record("b"), None).unwrap();
    assert!(matches!(
        store.append("nope", &event(0), None),
        Err(Error::UnknownBranch(_))
    ));
    for n in 1..=6 {
        let branch = if n % 2 == 0 { "b" } else { "a" };
        assert_eq!(
            store.append(branch, &event(n), None).unwrap(),
            n.div_ceil(2)
        );
    }
    assert_eq!(store.event_count("a").unwrap(), 3);
    let page = store.events_since("a", 1, 10).unwrap();
    assert_eq!(
        page.iter()
            .map(|(seq, e)| (*seq, e.at_ms))
            .collect::<Vec<_>>(),
        [(2, 3), (3, 5)]
    );
    assert_eq!(store.events_since("a", 0, 1).unwrap().len(), 1);
    let feed = store.feed_since(0, 4).unwrap();
    assert_eq!(feed.len(), 4);
    assert!(feed.windows(2).all(|w| w[0].id < w[1].id));
    let rest = store.feed_since(feed[3].id, 10).unwrap();
    assert_eq!(
        rest.iter().map(|f| f.event.at_ms).collect::<Vec<_>>(),
        [5, 6]
    );
    assert_eq!(store.head().unwrap(), rest[1].id);
    assert_eq!(feed[0].event, event(1), "an activity round-trips unchanged");

    // A final event commits with the record and the lease's release.
    store.reserve("c", &owner("o")).unwrap();
    let fence = granted(store.acquire(&record("c"), &owner("o"), TTL).unwrap());
    let mut done = record("c");
    done.info.status = BranchStatus::Ready;
    store.finish(&fence, Some(&Ending::settled(&done))).unwrap();
    assert_eq!(
        store.read("c").unwrap().unwrap().info.status,
        BranchStatus::Ready
    );
    assert_eq!(
        store.events_since("c", 0, 10).unwrap()[0].1.activity,
        Activity::Status(BranchStatus::Ready)
    );
    assert!(store.leases().unwrap().is_empty());
}

/// Appends from several threads, each through its own handle as separate
/// engines would, get distinct feed positions in commit order and
/// contiguous numbers per branch.
pub(crate) fn concurrent_appends(s: Opened) {
    let branches = 4;
    let each = 25;
    for b in 0..branches {
        s.backend.write(&record(&format!("b{b}")), None).unwrap();
    }
    let start = Arc::new(Barrier::new(branches));
    let threads: Vec<_> = (0..branches)
        .map(|b| {
            let store = (s.again)();
            let start = start.clone();
            std::thread::spawn(move || {
                start.wait();
                (1..=each)
                    .map(|n| store.append(&format!("b{b}"), &event(n), None).unwrap())
                    .collect::<Vec<u64>>()
            })
        })
        .collect();
    for thread in threads {
        let seqs = thread.join().unwrap();
        assert_eq!(seqs, (1..=each).collect::<Vec<_>>());
    }
    let feed = s.backend.feed_since(0, 1000).unwrap();
    assert_eq!(feed.len(), branches * each as usize);
    assert!(feed.windows(2).all(|w| w[0].id < w[1].id));
    assert_eq!(s.backend.head().unwrap(), feed.last().unwrap().id);
    for b in 0..branches {
        let at: Vec<u64> = feed
            .iter()
            .filter(|f| f.branch == format!("b{b}"))
            .map(|f| f.event.at_ms)
            .collect();
        assert_eq!(at, (1..=each).collect::<Vec<_>>(), "per-branch order");
    }
}

/// How many engines [`contended_feed`] runs at once.
pub(crate) const CONTENDERS: usize = 8;
/// How many events each of them appends.
const CONTENDED_EVENTS: u64 = 20;

/// Engines appending to one repository's feed at once, each through its
/// own handle under its own lease, as a task graph's children do: fenced
/// appends, then a final event committed with the record and the lease's
/// release. See [`contend`].
pub(crate) fn contended_feed(s: Opened) {
    let handles = (0..CONTENDERS).map(|_| (s.again)()).collect();
    contend(&s, handles);
}

/// Drive [`contended_feed`] through `handles`, one engine each. Every
/// append succeeds and gets exactly one feed position; positions are dense
/// from 1 in commit order, so a reader polling meanwhile only ever sees a
/// gap-free prefix; each branch numbers its events from 1.
pub(crate) fn contend(s: &Opened, handles: Vec<Arc<dyn Backend>>) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let engines = handles.len();
    let each = CONTENDED_EVENTS;
    let total = each * u64::try_from(engines).unwrap();
    let start = Arc::new(Barrier::new(engines));
    let writing = Arc::new(AtomicBool::new(true));
    let reader = {
        let (store, writing) = ((s.again)(), writing.clone());
        std::thread::spawn(move || {
            let mut seen = 0;
            loop {
                // Read the flag first: a read after the last commit is
                // then always made.
                let last = !writing.load(Ordering::Acquire);
                let ids: Vec<u64> = store
                    .feed_since(0, 10_000)
                    .unwrap()
                    .iter()
                    .map(|f| f.id)
                    .collect();
                let prefix: Vec<u64> = (1..).take(ids.len()).collect();
                assert_eq!(ids, prefix, "a reader saw a position before an earlier one");
                assert!(ids.len() >= seen, "the feed shrank");
                seen = ids.len();
                if last {
                    return seen;
                }
            }
        })
    };
    // Each engine takes its branch's lease first, one at a time, so what
    // runs at once below is only appends.
    let leased: Vec<(String, Arc<dyn Backend>, Fence)> = handles
        .into_iter()
        .enumerate()
        .map(|(i, store)| {
            let name = format!("c{i}");
            let me = owner(&format!("engine{i}"));
            assert!(store.reserve(&name, &me).unwrap());
            let fence = granted(store.acquire(&record(&name), &me, TTL).unwrap());
            (name, store, fence)
        })
        .collect();
    let threads: Vec<_> = leased
        .into_iter()
        .map(|(name, store, fence)| {
            let start = start.clone();
            std::thread::spawn(move || {
                start.wait();
                for n in 1..each {
                    assert_eq!(store.append(&name, &event(n), Some(&fence)).unwrap(), n);
                }
                let mut done = record(&name);
                done.info.status = BranchStatus::Ready;
                store.finish(&fence, Some(&Ending::settled(&done))).unwrap();
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    writing.store(false, Ordering::Release);
    assert_eq!(u64::try_from(reader.join().unwrap()).unwrap(), total);
    let feed = s.backend.feed_since(0, 10_000).unwrap();
    assert_eq!(
        feed.iter().map(|f| f.id).collect::<Vec<_>>(),
        (1..=total).collect::<Vec<_>>(),
        "one position per event, dense from 1"
    );
    assert_eq!(s.backend.head().unwrap(), total);
    for i in 0..engines {
        let name = format!("c{i}");
        let events: Vec<_> = feed.iter().filter(|f| f.branch == name).collect();
        let (last, appended) = events.split_last().unwrap();
        let at: Vec<u64> = appended.iter().map(|f| f.event.at_ms).collect();
        assert_eq!(at, (1..each).collect::<Vec<_>>(), "{name}'s order");
        assert_eq!(
            last.event.activity,
            Activity::Status(BranchStatus::Ready),
            "{name}'s end is last"
        );
        assert_eq!(s.backend.event_count(&name).unwrap(), each);
    }
    assert!(s.backend.leases().unwrap().is_empty());
}

/// Engines racing for one name, then one lease on the created branch, then
/// one takeover: exactly one wins each.
pub(crate) fn races(s: Opened) {
    let contenders = 4;
    for round in 0..5 {
        let name = format!("r{round}");
        let start = Arc::new(Barrier::new(contenders));
        let threads: Vec<_> = (0..contenders)
            .map(|i| {
                let store = (s.again)();
                let (start, name) = (start.clone(), name.clone());
                std::thread::spawn(move || {
                    start.wait();
                    let reserved = store.reserve(&name, &owner(&format!("o{i}"))).unwrap();
                    // Only the reserving engine may create the branch; it
                    // does, and lets go of the lease, before the lease race.
                    if reserved {
                        let fence = granted(
                            store
                                .acquire(&record(&name), &owner(&format!("o{i}")), TTL)
                                .unwrap(),
                        );
                        store.finish(&fence, None).unwrap();
                    }
                    start.wait();
                    let acquired = matches!(
                        store
                            .acquire(&record(&name), &owner(&format!("l{i}")), TTL)
                            .unwrap(),
                        Acquired::Granted(_)
                    );
                    start.wait();
                    let row = store
                        .leases()
                        .unwrap()
                        .into_iter()
                        .find(|l| l.branch == name)
                        .unwrap();
                    start.wait();
                    let took = store
                        .take_over(&row, &owner(&format!("t{i}")), TTL)
                        .unwrap()
                        .is_some();
                    (reserved, acquired, took)
                })
            })
            .collect();
        let results: Vec<(bool, bool, bool)> =
            threads.into_iter().map(|t| t.join().unwrap()).collect();
        let count = |f: fn(&(bool, bool, bool)) -> bool| results.iter().filter(|r| f(r)).count();
        assert_eq!(count(|r| r.0), 1, "one reservation: {results:?}");
        assert_eq!(count(|r| r.1), 1, "one lease: {results:?}");
        assert_eq!(count(|r| r.2), 1, "one takeover: {results:?}");
    }
}

/// Prepare a real result event and immutable artifact for transaction checks.
fn handoff_fixture(s: &Opened) -> crate::handoff::HandoffCommit {
    use crate::storage::{Lineage, NewArtifact};
    for name in ["lead", "producer", "consumer"] {
        let mut r = record_with_parent(name, (name != "lead").then_some("lead"));
        r.info.turns = 1;
        s.backend.write(&r, None).unwrap();
    }
    let result = serde_json::json!({"finding": "recorded"});
    s.backend
        .append(
            "producer",
            &RecordedEvent {
                at_ms: now_ms(),
                activity: Activity::Result {
                    value: result.clone(),
                },
            },
            None,
        )
        .unwrap();
    let lineage = Lineage::from_identities(s.storage.identities().unwrap());
    let producer = lineage.id("producer").unwrap();
    let lead = lineage.id("lead").unwrap();
    let artifact = s
        .storage
        .create_artifact(&NewArtifact {
            digest: "frozen-digest".into(),
            size: 12,
            name: "evidence.txt".into(),
            media_type: "text/plain".into(),
            publisher_branch: "producer".into(),
            turn: 1,
            labels: Default::default(),
            ancestry: vec!["lead".into()],
            publisher_incarnation: producer,
            ancestry_incarnations: vec![lead],
        })
        .unwrap();
    crate::handoff::HandoffCommit {
        actor: Some(("lead".into(), lead)),
        recipient_incarnation: lineage.id("consumer").unwrap(),
        source_event_count: 1,
        dedupe_key: "one-handoff".into(),
        message: crate::Message {
            id: 0,
            from: "lead".into(),
            to: "consumer".into(),
            kind: crate::MessageKind::Answer,
            text: "use the finding".into(),
            in_reply_to: None,
            at_ms: 0,
            delivered: false,
            next_turn: true,
            meta: None,
            handoff: Some(crate::Handoff {
                source: "producer".into(),
                version: crate::SourceVersion {
                    incarnation: producer,
                    turn: 1,
                    result_event: 1,
                },
                result,
                candidate: None,
                artifacts: vec![artifact.artifact],
            }),
        },
    }
}

/// A handoff grants and journals once, and waits past a turn already opening.
pub(crate) fn handoffs(s: Opened) {
    let commit = handoff_fixture(&s);
    let recipient = s.backend.read("consumer").unwrap().unwrap();
    let lease = granted(
        s.backend
            .acquire(&recipient, &owner("consumer"), TTL)
            .unwrap(),
    );
    let delivered_turn = lease.turn.max(u64::from(recipient.info.turns)) + 1;
    let message = s.backend.commit_handoff(&commit).unwrap();
    assert_eq!(
        s.backend.message(message.id).unwrap(),
        Some(message.clone())
    );
    assert_eq!(
        s.backend.inbox("consumer").unwrap().as_slice(),
        std::slice::from_ref(&message)
    );
    assert!(s
        .backend
        .inbox_for_turn("consumer", delivered_turn - 1)
        .unwrap()
        .is_empty());
    assert_eq!(
        s.backend
            .inbox_for_turn("consumer", delivered_turn)
            .unwrap()
            .as_slice(),
        std::slice::from_ref(&message)
    );
    assert!(s
        .backend
        .request_steer("consumer", "lead", "do not steer", Some(message.id))
        .is_err());
    assert!(s.backend.pending_steers(&lease).unwrap().is_empty());
    assert_eq!(
        s.backend.read("consumer").unwrap().unwrap().info.turns,
        recipient.info.turns
    );
    let artifact = &message.handoff.as_ref().unwrap().artifacts[0];
    assert_eq!(
        s.storage.artifact_shares(&artifact.id).unwrap(),
        [crate::storage::Share {
            branch: "consumer".into(),
            incarnation: Some(commit.recipient_incarnation),
        }]
    );
    assert_eq!(s.backend.event_count("lead").unwrap(), 1);
    assert_eq!(s.backend.event_count("consumer").unwrap(), 1);
    assert_eq!(s.backend.commit_handoff(&commit).unwrap(), message);
    let intent = serde_json::json!({"prompt": "p", "messages": [message.id]});
    s.backend
        .begin_step_delivering(&lease, lease.turn, "submit", &intent, &[message.id])
        .unwrap();
    assert!(!s.backend.message(message.id).unwrap().unwrap().delivered);
    let mut completed = recipient.clone();
    completed.info.turns = lease.turn.try_into().unwrap();
    let as_it_was = Ending::changed(&completed, &completed.info.status);
    s.backend.finish(&lease, Some(&as_it_was)).unwrap();
    let next = granted(
        s.backend
            .acquire(&completed, &owner("consumer-next"), TTL)
            .unwrap(),
    );
    assert_eq!(next.turn, delivered_turn);
    s.backend
        .begin_step_delivering(&next, next.turn, "submit", &intent, &[message.id])
        .unwrap();
    let retry = s.backend.commit_handoff(&commit).unwrap();
    assert_eq!(retry.id, message.id);
    assert!(retry.delivered);
    assert_eq!(s.backend.event_count("consumer").unwrap(), 1);
    assert!(s.backend.send_message(&commit.message, None).is_err());

    // Reusing a recipient name inherits neither the frozen payload nor its grant.
    s.backend.delete("consumer").unwrap();
    s.backend
        .write(&record_with_parent("consumer", Some("lead")), None)
        .unwrap();
    assert!(s.backend.inbox("consumer").unwrap().is_empty());
    assert!(s.backend.inbox_for_turn("consumer", u64::MAX).is_err());
    assert!(s.backend.inbox_for_turn("consumer", 99).unwrap().is_empty());
    assert!(s.backend.commit_handoff(&commit).is_err());
    let lineage = crate::storage::Lineage::from_identities(s.storage.identities().unwrap());
    assert_ne!(
        lineage.id("consumer").unwrap(),
        commit.recipient_incarnation
    );
    assert_eq!(
        s.storage.artifact_shares(&artifact.id).unwrap()[0].incarnation,
        Some(commit.recipient_incarnation)
    );
}

/// Failed validation leaves every grant, message and event unchanged.
pub(crate) fn handoff_fencing(s: Opened) {
    let commit = handoff_fixture(&s);
    let artifact = commit.message.handoff.as_ref().unwrap().artifacts[0]
        .id
        .clone();
    let unchanged = || {
        assert!(s.storage.artifact_shares(&artifact).unwrap().is_empty());
        assert!(s.backend.inbox("consumer").unwrap().is_empty());
        assert_eq!(s.backend.event_count("consumer").unwrap(), 0);
    };
    let mut stale = commit.clone();
    stale.message.in_reply_to = Some(u64::MAX);
    assert!(s.backend.commit_handoff(&stale).is_err());
    unchanged();
    stale = commit.clone();
    stale.message.next_turn = false;
    assert!(s.backend.commit_handoff(&stale).is_err());
    unchanged();
    stale = commit.clone();
    stale.message.from = "consumer".into();
    assert!(s.backend.commit_handoff(&stale).is_err());
    unchanged();
    stale = commit.clone();
    stale.message.handoff.as_mut().unwrap().version.result_event = 0;
    assert!(s.backend.commit_handoff(&stale).is_err());
    unchanged();
    stale = commit.clone();
    stale.recipient_incarnation += 1000;
    assert!(s.backend.commit_handoff(&stale).is_err());
    unchanged();
    stale = commit.clone();
    stale.actor.as_mut().unwrap().1 += 1000;
    assert!(s.backend.commit_handoff(&stale).is_err());
    unchanged();
    stale = commit.clone();
    stale.message.handoff.as_mut().unwrap().version.incarnation += 1000;
    assert!(s.backend.commit_handoff(&stale).is_err());
    unchanged();
    stale = commit.clone();
    stale.message.handoff.as_mut().unwrap().artifacts[0].digest = "tampered".into();
    assert!(s.backend.commit_handoff(&stale).is_err());
    unchanged();
    stale = commit.clone();
    let mut missing = stale.message.handoff.as_ref().unwrap().artifacts[0].clone();
    missing.id = "missing-artifact".into();
    stale
        .message
        .handoff
        .as_mut()
        .unwrap()
        .artifacts
        .push(missing);
    assert!(s.backend.commit_handoff(&stale).is_err());
    unchanged();

    // A lease alone fences the producer, even before its status changes.
    let producer = s.backend.read("producer").unwrap().unwrap();
    let lease = granted(
        s.backend
            .acquire(&producer, &owner("producer"), TTL)
            .unwrap(),
    );
    assert!(s.backend.commit_handoff(&commit).is_err());
    unchanged();
    s.backend.finish(&lease, None).unwrap();
    s.backend.append("producer", &event(2), None).unwrap();
    assert!(s.backend.commit_handoff(&commit).is_err());
    unchanged();
}

/// Concurrent retriers enqueue one message; an operator's own event is idempotent too.
pub(crate) fn handoff_retries(s: Opened) {
    let commit = handoff_fixture(&s);
    let barrier = Arc::new(Barrier::new(2));
    let mut workers = Vec::new();
    for _ in 0..2 {
        let backend = (s.again)();
        let commit = commit.clone();
        let barrier = barrier.clone();
        workers.push(std::thread::spawn(move || {
            barrier.wait();
            backend.commit_handoff(&commit).unwrap()
        }));
    }
    let results: Vec<_> = workers
        .into_iter()
        .map(|worker| worker.join().unwrap())
        .collect();
    assert_eq!(results[0], results[1]);
    assert_eq!(s.backend.inbox("consumer").unwrap().len(), 1);
    assert_eq!(s.backend.event_count("consumer").unwrap(), 1);

    let mut operator = commit.clone();
    operator.actor = None;
    operator.message.from = "producer".into();
    operator.dedupe_key = "operator-handoff".into();
    let sent = s.backend.commit_handoff(&operator).unwrap();
    assert_eq!(s.backend.commit_handoff(&operator).unwrap(), sent);
    assert_eq!(s.backend.event_count("producer").unwrap(), 2);
    s.backend.append("producer", &event(3), None).unwrap();
    assert!(
        s.backend.commit_handoff(&operator).is_err(),
        "only the exact handoff's own event may be discounted"
    );
}

/// A handoff cannot read a producer version whose update has not committed.
#[cfg(feature = "postgres")]
fn handoff_waits_for_source_update(s: Opened) {
    let commit = handoff_fixture(&s);
    let base = postgres_url().unwrap();
    let repo = s.scope.as_ref().unwrap();
    let artifact = commit.message.handoff.as_ref().unwrap().artifacts[0]
        .id
        .clone();
    let application = format!("handoff-source-{repo}");
    let separator = if base.contains('?') { '&' } else { '?' };
    let url = format!("{base}{separator}application_name={application}");
    let handoff = crate::pg::Postgres::open(&url, repo).unwrap();
    let mut writer = crate::pg::connect(&base).unwrap();
    let mut observer = crate::pg::connect(&base).unwrap();
    let mut producer = s.backend.read("producer").unwrap().unwrap();
    producer.info.turns += 1;
    let record = crate::store_codec::encode("producer", &producer).unwrap();
    let mut change = writer.transaction().unwrap();
    change
        .execute(
            "UPDATE by_branches SET record = $3 WHERE repo = $1 AND name = $2",
            &[&repo, &"producer", &record],
        )
        .unwrap();
    let worker = std::thread::spawn(move || handoff.commit_handoff(&commit));
    branchyard_testkit::wait::until("handoff to wait for the producer row", || {
        observer.query_one("SELECT EXISTS (SELECT 1 FROM pg_stat_activity WHERE application_name = $1 AND wait_event_type = 'Lock')", &[&application])
            .unwrap().get::<_, bool>(0)
    });
    change.commit().unwrap();
    assert!(matches!(worker.join().unwrap(), Err(Error::Denied(_))));
    assert!(s.backend.inbox("consumer").unwrap().is_empty());
    assert_eq!(s.backend.event_count("consumer").unwrap(), 0);
    assert!(s.storage.artifact_shares(&artifact).unwrap().is_empty());
}

/// A turn's `submit` step and the inbox messages its prompt carries become
/// durable together: journaled with them marked delivered in one
/// transaction, nothing when fenced, and undone together, leaving what
/// another path delivered alone.
pub(crate) fn delivery(s: Opened) {
    let store = &s.backend;
    let send = |to: &str| {
        store
            .send_message(
                &crate::Message {
                    id: 0,
                    from: "kid".into(),
                    to: to.into(),
                    kind: crate::MessageKind::Report,
                    text: "done".into(),
                    in_reply_to: None,
                    at_ms: 0,
                    delivered: false,
                    handoff: None,
                    next_turn: false,
                    meta: None,
                },
                None,
            )
            .unwrap()
            .id
    };
    let delivered = |id: u64| store.message(id).unwrap().unwrap().delivered;
    assert!(store.reserve("b", &owner("a")).unwrap());
    let fence = granted(store.acquire(&record("b"), &owner("a"), TTL).unwrap());
    let (one, two, other) = (send("b"), send("b"), send("b"));
    // `other` was delivered by another path first.
    store.mark_delivered(&[other]).unwrap();
    // Delivery is told apart by its millisecond stamp.
    let before = now_ms();
    branchyard_testkit::wait::until("the millisecond clock to tick", || now_ms() > before);
    let intent = serde_json::json!({"prompt": "p", "messages": [one, two, other]});

    // Fenced: neither the step nor the delivery.
    let stale = Fence {
        generation: fence.generation + 1,
        ..fence.clone()
    };
    assert!(matches!(
        store.begin_step_delivering(&stale, 1, "submit", &intent, &[one, two, other]),
        Err(Error::Fenced(_))
    ));
    assert!(!delivered(one) && !delivered(two));
    assert!(store.steps("b", 1).unwrap().is_empty());

    assert_eq!(
        store
            .begin_step_delivering(&fence, 1, "submit", &intent, &[one, two, other])
            .unwrap(),
        Begun::Fresh
    );
    assert!(delivered(one) && delivered(two));
    // Already journaled: nothing is marked again.
    let three = send("b");
    assert_eq!(
        store
            .begin_step_delivering(&fence, 1, "submit", &intent, &[three])
            .unwrap(),
        Begun::Pending(intent.clone())
    );
    assert!(!delivered(three));

    store
        .abandon_step_delivering(&fence, 1, "submit", &[one, two, other])
        .unwrap();
    assert!(!delivered(one) && !delivered(two));
    assert!(
        delivered(other),
        "delivered by another path, it stays delivered"
    );
    assert!(store.steps("b", 1).unwrap().is_empty());

    // A finished step is not forgotten, nor are its messages returned.
    store
        .begin_step_delivering(&fence, 1, "submit", &intent, &[one])
        .unwrap();
    store
        .finish_step(&fence, 1, "submit", &serde_json::json!({"turn": 1}))
        .unwrap();
    store
        .abandon_step_delivering(&fence, 1, "submit", &[one])
        .unwrap();
    assert!(delivered(one));
    assert_eq!(store.steps("b", 1).unwrap().len(), 1);
}

/// Artifacts and scratch areas: [`crate::storage::StorageBackend`]. Grants
/// (ancestor, descendant, sibling refused until shared) decided on
/// incarnations, a parent bound at creation and kept after its removal, a
/// reused name inheriting no share or lock, digest dedup and refcounting,
/// and a scratch lock reclaimed once its holder stops running.
pub(crate) fn storage(s: Opened) {
    use crate::storage::{Grants, Lineage, LockOutcome, NewArtifact, NewScratch};
    let branches = &s.backend;
    let storage = &s.storage;
    // root -> a -> aa; root -> b (a sibling of a).
    for (name, parent) in [
        ("root", None),
        ("a", Some("root")),
        ("aa", Some("a")),
        ("b", Some("root")),
    ] {
        branches
            .write(&record_with_parent(name, parent), None)
            .unwrap();
    }
    let lineage = || Lineage::from_identities(storage.identities().unwrap());
    let id = |name: &str| lineage().id(name).unwrap();
    let (root, a, aa, b) = (id("root"), id("a"), id("aa"), id("b"));
    let identities = storage.identities().unwrap();
    let parent_of = |name: &str| {
        identities
            .iter()
            .find(|i| i.name == name)
            .unwrap()
            .parent_incarnation
    };
    // Each parent was bound when its child's record was first written.
    assert_eq!(parent_of("root"), None);
    assert_eq!(parent_of("a"), Some(root));
    assert_eq!(parent_of("aa"), Some(a));
    assert!(root < a && a < aa && aa < b);

    // Publishing the same bytes twice from different branches is recorded
    // as two artifacts sharing one digest; each gets its own id.
    let new = |publisher: &str, incarnation: i64, ancestry: Vec<i64>| NewArtifact {
        digest: "d0".into(),
        size: 3,
        name: "n".into(),
        media_type: "text/plain".into(),
        publisher_branch: publisher.into(),
        turn: 1,
        labels: Default::default(),
        ancestry: Vec::new(),
        publisher_incarnation: incarnation,
        ancestry_incarnations: ancestry,
    };
    let by_aa = storage
        .create_artifact(&new("aa", aa, vec![root, a]))
        .unwrap();
    let by_b = storage.create_artifact(&new("b", b, vec![root])).unwrap();
    assert_ne!(by_aa.artifact.id, by_b.artifact.id);
    assert_eq!(by_aa.publisher_incarnation, Some(aa));
    assert_eq!(
        storage.artifact(&by_aa.artifact.id).unwrap().as_ref(),
        Some(&by_aa)
    );
    assert_eq!(storage.digest_refcount("d0").unwrap(), 2);

    let readable = |reader: i64, id: &str| {
        let row = storage.artifact(id).unwrap().unwrap();
        let shares = storage.artifact_shares(id).unwrap();
        Grants {
            owner: row.publisher_incarnation,
            ancestry: &row.ancestry_incarnations,
            shares: &shares,
        }
        .readable(&lineage(), reader)
    };
    // root and a (ancestors of aa) can read; b (a's sibling) cannot until
    // shared; aa reads b's never, and a descendant reads its ancestor's.
    assert!(readable(root, &by_aa.artifact.id));
    assert!(readable(a, &by_aa.artifact.id));
    assert!(!readable(b, &by_aa.artifact.id));
    assert!(storage.share_artifact(&by_aa.artifact.id, "b", b).unwrap());
    assert!(readable(b, &by_aa.artifact.id));
    assert!(!storage.share_artifact("unknown", "b", b).unwrap());

    // b is removed and an unrelated branch takes its name: a new
    // incarnation, which the share to the old b does not reach.
    branches.delete("b").unwrap();
    branches
        .write(&record_with_parent("b", None), None)
        .unwrap();
    let b2 = id("b");
    assert!(b2 > b);
    assert!(!readable(b2, &by_aa.artifact.id));
    assert!(!readable(b2, &by_b.artifact.id), "b2 is not b's publisher");
    // Sharing again binds the name's current holder, replacing the old.
    assert!(storage.share_artifact(&by_aa.artifact.id, "b", b2).unwrap());
    assert!(readable(b2, &by_aa.artifact.id));
    assert_eq!(
        storage.artifact_shares(&by_aa.artifact.id).unwrap().len(),
        1
    );

    // a is removed: aa's parent stays bound, so aa still reads what a
    // published, and a new holder of the name a is nobody's parent.
    let by_a = storage.create_artifact(&new("a", a, vec![root])).unwrap();
    branches.delete("a").unwrap();
    branches
        .write(&record_with_parent("a", None), None)
        .unwrap();
    let a2 = id("a");
    assert!(readable(aa, &by_a.artifact.id));
    assert!(!readable(a2, &by_a.artifact.id));
    assert!(!readable(a2, &by_aa.artifact.id));
    assert!(readable(root, &by_a.artifact.id));

    assert_eq!(storage.artifacts().unwrap().len(), 3);
    storage.delete_artifact(&by_aa.artifact.id).unwrap();
    assert_eq!(storage.digest_refcount("d0").unwrap(), 2);
    assert!(storage.artifact(&by_aa.artifact.id).unwrap().is_none());
    assert!(storage
        .artifact_shares(&by_aa.artifact.id)
        .unwrap()
        .is_empty());

    // Scratch: one writer at a time, reclaimed once the holder is no
    // longer running. Each is created at a time of its own, 999 ms into a
    // second, far from the backend's clock.
    let created_ms = |name: &str| match name {
        "cache" => 1_700_000_000_999,
        _ => 1_700_000_100_999,
    };
    let scratch = |name: &str, owner: &str, incarnation: i64| NewScratch {
        name: name.into(),
        owner: owner.into(),
        owner_incarnation: incarnation,
        ancestry: vec!["root".into()],
        ancestry_incarnations: vec![root],
        created_ms: created_ms(name),
    };
    let cache = scratch("cache", "aa", aa);
    assert!(storage.create_scratch(&cache).unwrap());
    assert!(!storage.create_scratch(&scratch("cache", "b", b2)).unwrap());
    let row = storage.scratch("cache").unwrap().unwrap();
    // The row keeps the time it was created with, so the area the create
    // returned (`NewScratch::area`) is the area every read finds.
    assert_eq!(row.area, cache.area());
    assert_eq!(row.area.created_at, 1_700_000_000);
    assert_eq!(row.owner_incarnation, Some(aa));
    assert_eq!(row.ancestry_incarnations, vec![root]);
    assert!(storage.share_scratch("cache", "b", b2).unwrap());
    assert_eq!(
        storage.scratch_shares("cache").unwrap()[0].incarnation,
        Some(b2)
    );
    match storage.scratch_lock("cache", "aa", aa).unwrap().unwrap() {
        LockOutcome::Granted(lock) => assert_eq!(lock.holder_branch, "aa"),
        LockOutcome::Held(_) => panic!("a free lock was reported held"),
    }
    // Re-entrant for its own holder.
    assert!(matches!(
        storage.scratch_lock("cache", "aa", aa).unwrap().unwrap(),
        LockOutcome::Granted(_)
    ));
    // The backend enforces only the lock, not the grant (the grant is
    // `crate::storage`'s job); it finds aa's turn not running, so it
    // reclaims the lock for b.
    match storage.scratch_lock("cache", "b", b2).unwrap().unwrap() {
        LockOutcome::Granted(lock) => assert_eq!(lock.holder_branch, "b"),
        LockOutcome::Held(_) => panic!("a lock whose holder is not running was still held"),
    }
    let mut running = record_with_parent("root", None);
    running.info.status = BranchStatus::Running;
    branches.write(&running, None).unwrap();
    assert!(storage
        .create_scratch(&scratch("busy", "root", root))
        .unwrap());
    storage.scratch_lock("busy", "root", root).unwrap();
    match storage.scratch_lock("busy", "b", b2).unwrap().unwrap() {
        LockOutcome::Held(lock) => assert_eq!(lock.holder_branch, "root"),
        LockOutcome::Granted(_) => panic!("a live holder's lock was reclaimed"),
    }
    assert!(!storage.scratch_unlock("busy", b2).unwrap());
    assert!(storage.scratch_unlock("busy", root).unwrap());
    assert!(storage.scratch_lock_state("busy").unwrap().is_none());
    // A running holder that is removed is not running any more, and a new
    // holder of its name does not hold its lock.
    storage.scratch_lock("busy", "root", root).unwrap();
    branches.delete("root").unwrap();
    branches.write(&running, None).unwrap();
    let root2 = id("root");
    assert!(!storage.scratch_unlock("busy", root2).unwrap());
    assert!(matches!(
        storage.scratch_lock("busy", "b", b2).unwrap().unwrap(),
        LockOutcome::Granted(_)
    ));
    let listed: Vec<_> = storage
        .scratch_list()
        .unwrap()
        .into_iter()
        .map(|row| row.area)
        .collect();
    assert_eq!(
        listed,
        [cache.area(), scratch("busy", "root", root).area()],
        "oldest first, as created"
    );
    storage.delete_scratch("busy").unwrap();
    assert!(storage.scratch("busy").unwrap().is_none());
}

/// Upgrading a schema 1 store binds its name-only grants once, by
/// [`crate::storage::LegacyBinder`]'s rule. `downgrade` turns the freshly
/// opened store back into schema 1 (dropping the identity columns) and
/// inserts legacy rows through `legacy`'s SQL, with `{p}` the table prefix
/// and `{r}`/`{rv}` the repository column and value, if any; `reopen`
/// upgrades it.
pub(crate) fn upgrade(
    backend: &dyn Backend,
    exec: &mut dyn FnMut(&str),
    prefix: &str,
    repo: Option<&str>,
    reopen: &dyn Fn() -> Arc<dyn StorageBackend>,
) {
    use crate::storage::Lineage;
    let at = |name: &str, parent: Option<&str>, created_ms: u64| {
        let mut record = record_with_parent(name, parent);
        record.created_ms = created_ms;
        record
    };
    backend.write(&at("root", None, 0), None).unwrap();
    backend.write(&at("kid", Some("root"), 10), None).unwrap();
    // Took its name after the artifacts below were published.
    backend.write(&at("late", None, 5000), None).unwrap();
    let (r, rv) = match repo {
        Some(repo) => ("repo, ".to_owned(), format!("'{repo}', ")),
        None => (String::new(), String::new()),
    };
    let p = prefix;
    for (table, column) in [
        ("branches", "parent_incarnation"),
        ("artifacts", "publisher_incarnation"),
        ("artifacts", "ancestry_incarnations"),
        ("artifact_shares", "incarnation"),
        ("scratch_areas", "owner_incarnation"),
        ("scratch_areas", "ancestry_incarnations"),
        ("scratch_shares", "incarnation"),
        ("scratch_locks", "holder_incarnation"),
    ] {
        exec(&format!("ALTER TABLE {p}{table} DROP COLUMN {column}"));
    }
    exec(&format!(
        "UPDATE {p}meta SET value = '1' WHERE key = 'schema'"
    ));
    for (id, publisher) in [("art-kid", "kid"), ("art-late", "late")] {
        exec(&format!(
            "INSERT INTO {p}artifacts ({r}id, digest, size, name, media_type, publisher, \
             ancestry, turn, created_ms, labels) VALUES ({rv}'{id}', 'd', 1, 'n', 't', \
             '{publisher}', '[\"root\", \"gone\"]', 1, 1000, '{{}}')"
        ));
    }
    exec(&format!(
        "INSERT INTO {p}artifact_shares ({r}id, branch) VALUES ({rv}'art-late', 'kid')"
    ));
    exec(&format!(
        "INSERT INTO {p}artifact_shares ({r}id, branch) VALUES ({rv}'art-late', 'gone')"
    ));
    exec(&format!(
        "INSERT INTO {p}scratch_areas ({r}name, owner, ancestry, created_ms) \
         VALUES ({rv}'s', 'kid', '[\"root\"]', 1000)"
    ));
    exec(&format!(
        "INSERT INTO {p}scratch_shares ({r}name, branch) VALUES ({rv}'s', 'late')"
    ));
    exec(&format!(
        "INSERT INTO {p}scratch_locks ({r}name, holder, acquired_ms) VALUES ({rv}'s', 'late', 1000)"
    ));

    let storage = reopen();
    let identities = storage.identities().unwrap();
    let lineage = Lineage::from_identities(identities.clone());
    let (root, kid) = (lineage.id("root").unwrap(), lineage.id("kid").unwrap());
    let kid_identity = identities.iter().find(|i| i.name == "kid").unwrap();
    assert_eq!(kid_identity.parent_incarnation, Some(root));

    // Bound where a branch holding the name existed when it published.
    let art_kid = storage.artifact("art-kid").unwrap().unwrap();
    assert_eq!(art_kid.publisher_incarnation, Some(kid));
    assert_eq!(art_kid.ancestry_incarnations, vec![root]);
    assert_eq!(art_kid.ancestry, vec!["root".to_owned(), "gone".to_owned()]);
    // Not bound: late took the name after the artifact was published.
    let art_late = storage.artifact("art-late").unwrap().unwrap();
    assert_eq!(art_late.publisher_incarnation, None);
    let mut shares = storage.artifact_shares("art-late").unwrap();
    shares.sort_by(|x, y| x.branch.cmp(&y.branch));
    assert_eq!(
        shares
            .iter()
            .map(|s| (s.branch.as_str(), s.incarnation))
            .collect::<Vec<_>>(),
        vec![("gone", None), ("kid", Some(kid))]
    );
    let area = storage.scratch("s").unwrap().unwrap();
    assert_eq!(area.owner_incarnation, Some(kid));
    assert_eq!(area.ancestry_incarnations, vec![root]);
    assert_eq!(
        storage.scratch_shares("s").unwrap()[0].incarnation,
        Some(lineage.id("late").unwrap())
    );
    // late's lock was taken before late existed: unbound, so reclaimable
    // by anyone and releasable by no one.
    assert!(!storage
        .scratch_unlock("s", lineage.id("late").unwrap())
        .unwrap());
    // Upgrading is done once.
    let again = reopen();
    assert_eq!(
        again
            .artifact("art-kid")
            .unwrap()
            .unwrap()
            .publisher_incarnation,
        Some(kid)
    );
}

/// Graph proposals commit whole or not at all; a `waiting` branch leaves
/// that state by one compare-and-swap; removal takes a branch's own edges.
pub(crate) fn graph(s: Opened) {
    use crate::graph::{After, Dependency, DependencyRef, GraphCommit};
    let branches = &s.backend;
    let graph = &s.graph;
    branches
        .write(&record_with_parent("root", None), None)
        .unwrap();
    let waiting = |name: &str| {
        let mut record = record_with_parent(name, Some("root"));
        record.info.status = BranchStatus::Waiting;
        record
    };
    let edge = |dependent: &str, prerequisite: &str, after: After| Dependency {
        dependent: dependent.into(),
        prerequisite: prerequisite.into(),
        after,
    };
    let commit = |expected: Option<u64>, create: Vec<Record>, add: Vec<Dependency>| GraphCommit {
        parent: "root".into(),
        expected,
        create,
        add,
        remove: Vec::new(),
    };
    let children = || branches.read("root").unwrap().unwrap().info.children;
    let unchanged = |revision: u64, kids: &[&str], edges: usize| {
        assert_eq!(graph.graph_revision("root").unwrap(), revision);
        assert_eq!(children(), kids);
        assert_eq!(graph.dependencies("root").unwrap().len(), edges);
    };
    assert_eq!(graph.graph_revision("root").unwrap(), 0);

    // A stale revision: nothing is created.
    let stale = graph.commit_graph(&commit(
        Some(3),
        vec![waiting("a"), waiting("b")],
        vec![edge("b", "a", After::Settled)],
    ));
    assert!(
        matches!(
            stale,
            Err(Error::StaleRevision {
                expected: 3,
                actual: 0,
                ..
            })
        ),
        "{stale:?}"
    );
    assert!(branches.read("a").unwrap().is_none());
    unchanged(0, &[], 0);

    // The whole proposal commits together.
    let revision = graph
        .commit_graph(&commit(
            Some(0),
            vec![waiting("a"), waiting("b")],
            vec![edge("b", "a", After::Integrated)],
        ))
        .unwrap();
    assert_eq!(revision, 1);
    unchanged(1, &["a", "b"], 1);
    assert_eq!(
        graph.prerequisites("b").unwrap(),
        [edge("b", "a", After::Integrated)]
    );
    assert_eq!(graph.dependents("a").unwrap().len(), 1);
    assert!(graph.dependents("b").unwrap().is_empty());
    assert_eq!(
        branches.read("b").unwrap().unwrap().info.status,
        BranchStatus::Waiting
    );

    // A taken name, a duplicate edge, a missing edge, an edge on a branch
    // that has started: each refused, and nothing of the proposal lands.
    let taken = graph.commit_graph(&commit(
        Some(1),
        vec![waiting("c"), waiting("a")],
        vec![edge("c", "a", After::Settled)],
    ));
    assert!(
        matches!(taken, Err(Error::BranchExists(ref n)) if n == "a"),
        "{taken:?}"
    );
    assert!(branches.read("c").unwrap().is_none());
    unchanged(1, &["a", "b"], 1);
    let duplicate = graph.commit_graph(&commit(
        Some(1),
        vec![waiting("c")],
        vec![edge("b", "a", After::Settled)],
    ));
    assert!(matches!(duplicate, Err(Error::Denied(_))), "{duplicate:?}");
    assert!(branches.read("c").unwrap().is_none());
    unchanged(1, &["a", "b"], 1);
    let missing = graph.commit_graph(&GraphCommit {
        remove: vec![DependencyRef {
            dependent: "a".into(),
            prerequisite: "b".into(),
        }],
        ..commit(Some(1), Vec::new(), Vec::new())
    });
    assert!(matches!(missing, Err(Error::Denied(_))), "{missing:?}");
    let mut running = branches.read("a").unwrap().unwrap();
    running.info.status = BranchStatus::Running;
    branches.write(&running, None).unwrap();
    let started = graph.commit_graph(&commit(
        Some(1),
        Vec::new(),
        vec![edge("a", "b", After::Settled)],
    ));
    assert!(matches!(started, Err(Error::Denied(_))), "{started:?}");
    unchanged(1, &["a", "b"], 1);
    // Without an expected revision (a plain spawn), the revision still
    // moves on.
    assert_eq!(
        graph
            .commit_graph(&commit(None, vec![waiting("c")], Vec::new()))
            .unwrap(),
        2
    );

    // Two engines claim a waiting branch: one wins, and only once.
    let mut claimed = branches.read("b").unwrap().unwrap();
    claimed.info.status = BranchStatus::Running;
    let first = graph.claim(&claimed, &owner("one"), TTL).unwrap();
    assert!(first.is_some());
    assert!(graph.claim(&claimed, &owner("two"), TTL).unwrap().is_none());
    assert_eq!(
        branches.read("b").unwrap().unwrap().info.status,
        BranchStatus::Running
    );
    let event = |status: BranchStatus| RecordedEvent {
        at_ms: 1,
        activity: Activity::Status(status),
    };
    let mut blocked = branches.read("b").unwrap().unwrap();
    blocked.info.status = BranchStatus::Blocked { reason: "x".into() };
    assert!(!graph
        .settle_waiting(&blocked, &event(blocked.info.status.clone()))
        .unwrap());

    // A waiting branch settles once; a dependency edit reopens it.
    let revision = graph
        .commit_graph(&commit(
            Some(2),
            vec![waiting("d")],
            vec![edge("d", "c", After::Settled)],
        ))
        .unwrap();
    assert_eq!(revision, 3);
    let mut d = branches.read("d").unwrap().unwrap();
    d.info.status = BranchStatus::Blocked {
        reason: "c failed".into(),
    };
    assert!(graph
        .settle_waiting(&d, &event(d.info.status.clone()))
        .unwrap());
    assert!(!graph
        .settle_waiting(&d, &event(d.info.status.clone()))
        .unwrap());
    assert_eq!(branches.event_count("d").unwrap(), 1);
    let reopened = graph
        .commit_graph(&GraphCommit {
            remove: vec![DependencyRef {
                dependent: "d".into(),
                prerequisite: "c".into(),
            }],
            ..commit(Some(3), Vec::new(), Vec::new())
        })
        .unwrap();
    assert_eq!(reopened, 4);
    assert_eq!(
        branches.read("d").unwrap().unwrap().info.status,
        BranchStatus::Waiting
    );
    assert!(graph.prerequisites("d").unwrap().is_empty());

    // Removal takes a branch's own edges and graph; what depended on it
    // keeps its edge, to be blocked.
    graph
        .commit_graph(&commit(
            Some(4),
            Vec::new(),
            vec![edge("d", "c", After::Settled)],
        ))
        .unwrap();
    branches.delete("c").unwrap();
    assert_eq!(graph.prerequisites("d").unwrap().len(), 1);
    branches.delete("b").unwrap();
    assert!(graph.prerequisites("b").unwrap().is_empty());
    assert_eq!(graph.dependents("a").unwrap().len(), 0);
    branches.delete("root").unwrap();
    assert_eq!(graph.graph_revision("root").unwrap(), 0);
    // d's own edge stays until d goes.
    assert_eq!(graph.dependencies("root").unwrap().len(), 1);
}

/// Branch ports: stable per branch, never shared, `usable` honored,
/// wrapping within the range, released when the branch is deleted, and
/// distinct when several engines reserve at once.
pub(crate) fn ports(s: Opened) {
    let (low, high) = crate::workspace::PORT_RANGE;
    let ports = &s.ports;
    let branches = &s.backend;
    let a = ports.reserve_port("a", low + 100, &|_| true).unwrap();
    assert!((low..=high).contains(&a));
    assert_eq!(ports.reserve_port("a", low + 7, &|_| true).unwrap(), a);
    assert_eq!(ports.port("a").unwrap(), Some(a));
    assert_eq!(ports.port("b").unwrap(), None);
    let b = ports.reserve_port("b", a, &|p| p % 5 == 0).unwrap();
    assert_ne!(a, b);
    assert_eq!(b % 5, 0, "only a usable port is reserved");
    let c = ports.reserve_port("c", high, &|_| true).unwrap();
    assert!((low..=high).contains(&c) && c != a && c != b);
    let none = ports.reserve_port("d", low, &|_| false);
    assert!(matches!(none, Err(Error::State(_))), "{none:?}");
    assert_eq!(ports.port("d").unwrap(), None);

    // Deleting the branch releases its port.
    assert!(branches.reserve("a", &owner("o")).unwrap());
    granted(branches.acquire(&record("a"), &owner("o"), TTL).unwrap());
    branches.delete("a").unwrap();
    assert_eq!(ports.port("a").unwrap(), None);
    assert_eq!(ports.port("b").unwrap(), Some(b));

    // Engines reserving at once from the same start get distinct ports.
    let barrier = Barrier::new(6);
    let reserved: Vec<u16> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..6)
            .map(|i| {
                let handle = (s.again_ports)();
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    handle
                        .reserve_port(&format!("racer-{i}"), low + 500, &|_| true)
                        .unwrap()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    let distinct: std::collections::BTreeSet<u16> = reserved.iter().copied().collect();
    assert_eq!(distinct.len(), reserved.len(), "{reserved:?}");
    assert!(!distinct.contains(&b) && !distinct.contains(&c));
}

/// Kept sandboxes and sandbox snapshots: rows survive a reopen, list per
/// branch and per provider least recently used first, are replaced by key,
/// are taken by exactly one of several engines racing for them, and go
/// with their branch.
pub(crate) fn sandboxes(s: Opened) {
    let rows = &s.sandboxes;
    let row = |branch: &str, kind, name: &str, used_ms| SandboxRow {
        branch: branch.into(),
        incarnation: 7,
        kind,
        provider: "microsandbox".into(),
        name: name.into(),
        turn: Some(2),
        detail: r#"{"method":"live_branch"}"#.into(),
        used_ms,
    };
    rows.put_sandbox(&row("a", SandboxKind::Kept, "by-a-1", 30))
        .unwrap();
    rows.put_sandbox(&row("b", SandboxKind::Kept, "by-b-1", 10))
        .unwrap();
    rows.put_sandbox(&row("a", SandboxKind::Snapshot, "by-a-1-turn-2", 20))
        .unwrap();
    let other = SandboxRow {
        provider: "substrate:http://x/yard/t".into(),
        ..row("c", SandboxKind::Kept, "by-c-1", 5)
    };
    rows.put_sandbox(&other).unwrap();
    // Replaced by key, not duplicated.
    let moved = SandboxRow {
        turn: None,
        ..row("a", SandboxKind::Kept, "by-a-1", 40)
    };
    rows.put_sandbox(&moved).unwrap();
    let again = (s.again_sandboxes)();
    let of_a = again.sandboxes("a").unwrap();
    assert_eq!(
        of_a,
        vec![
            row("a", SandboxKind::Snapshot, "by-a-1-turn-2", 20),
            moved.clone()
        ]
    );
    let kept: Vec<String> = again
        .sandboxes_of(SandboxKind::Kept, "microsandbox")
        .unwrap()
        .into_iter()
        .map(|r| r.name)
        .collect();
    assert_eq!(kept, ["by-b-1", "by-a-1"], "least recently used first");
    assert_eq!(
        again
            .sandboxes_of(SandboxKind::Kept, "substrate:http://x/yard/t")
            .unwrap(),
        vec![other]
    );

    // Several engines take one row at once: exactly one gets it.
    let barrier = Barrier::new(4);
    let taken: Vec<bool> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let handle = (s.again_sandboxes)();
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    handle
                        .take_sandbox("b", SandboxKind::Kept, "by-b-1")
                        .unwrap()
                        .is_some()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(taken.iter().filter(|t| **t).count(), 1, "{taken:?}");
    assert_eq!(
        rows.take_sandbox("b", SandboxKind::Kept, "by-b-1").unwrap(),
        None
    );

    // The branch's rows go with it.
    let branches = &s.backend;
    assert!(branches.reserve("a", &owner("o")).unwrap());
    granted(branches.acquire(&record("a"), &owner("o"), TTL).unwrap());
    branches.delete("a").unwrap();
    assert!(rows.sandboxes("a").unwrap().is_empty());
    assert_eq!(rows.sandboxes("c").unwrap().len(), 1);
}

/// Outcomes: rows survive a reopen, are replaced by id, list oldest first
/// by kind or all, keep every field, and outlive their branch.
/// Model gateway usage: rows kept as written, read from a time on, oldest
/// first, by any handle; a row written twice is kept once.
pub(crate) fn usage(s: Opened) {
    use crate::models::{Api, Tokens, UsageRecord, UsageState};
    let row = |id: &str, at_ms: u64, cost: Option<f64>| UsageRecord {
        id: id.into(),
        at_ms,
        branch: "app/b".into(),
        turn: 2,
        subject: "local:me".into(),
        model: "claude-sonnet-4-6".into(),
        api: Api::Anthropic,
        backend: "anthropic".into(),
        tokens: Tokens {
            input: 10,
            output: 5,
            cache_read: 100,
            cache_write: 30,
            cache_write_1h: 10,
        },
        usage_state: UsageState::Reported,
        requested_max_tokens: Some(4096),
        cost_usd: cost,
        latency_ms: 812,
        status: 200,
        streamed: true,
        dag: Some("app/root".into()),
        requested_model: Some("claude-opus-4-6".into()),
    };
    let (a, mut b, c) = (
        row("a", 2_000, Some(0.000_307_5)),
        row("b", 1_000, None),
        row("c", 3_000, Some(1.5)),
    );
    b.tokens = Tokens::default();
    b.usage_state = UsageState::Absent;
    b.requested_max_tokens = Some(512);
    for r in [&a, &b, &c] {
        s.usage.put_usage(r).unwrap();
    }
    s.usage.put_usage(&a).unwrap();
    let again = (s.again_usage)();
    assert_eq!(
        again.usage_since(0).unwrap(),
        [b.clone(), a.clone(), c.clone()]
    );
    assert_eq!(s.usage.usage_since(2_000).unwrap(), [a, c.clone()]);
    assert_eq!(again.usage_since(3_001).unwrap(), []);
    let mut other = row("d", 4_000, Some(0.25));
    other.api = Api::Openai;
    other.streamed = false;
    other.usage_state = UsageState::Partial;
    other.requested_max_tokens = None;
    again.put_usage(&other).unwrap();
    assert_eq!(s.usage.usage_since(3_000).unwrap(), [c, other]);
}

/// The effect ledger and approval asks: see [`effects_backend`].
pub(crate) fn effects(s: Opened) {
    let again = s.again_effects;
    effects_backend(s.effects, &*again);
}

/// One backend of the effect ledger and asks: entries open once, move only
/// from the states named, keep their events in order, and project from
/// them exactly as stored; a second handle sees the same; asks are
/// answered once, whoever answers first.
pub(crate) fn effects_backend(
    ledger: Arc<dyn EffectBackend>,
    again: &(dyn Fn() -> Arc<dyn EffectBackend> + Send + Sync),
) {
    use crate::effects::{
        project, ApprovalAsk, ApprovalRecord, AskAbout, AskAnswer, EffectClass, EffectEntry,
        EffectMove, EffectState, Undo, UndoKind,
    };
    let entry = |id: &str, branch: &str, at: u64| EffectEntry {
        id: id.into(),
        task: "root".into(),
        branch: branch.into(),
        turn: 2,
        subject: "local:me".into(),
        connector: "slack".into(),
        operation: "chat_post".into(),
        operation_id: None,
        account: Some("work".into()),
        class: EffectClass::Irreversible,
        state: EffectState::Begun,
        request_digest: "blake3:00".into(),
        undo: None,
        compensate: None,
        undo_unavailable: None,
        approval: Some(ApprovalRecord {
            by: "policy".into(),
            at_ms: at,
            surface: "policy".into(),
            allowed: true,
            reason: None,
        }),
        decided: None,
        undo_approval: None,
        deletion: false,
        staged: None,
        lookup: None,
        declared: false,
        detail: None,
        upstream_key: None,
        decision_key: None,
        created_ms: at,
        updated_ms: at,
    };
    let a = entry("01A", "app", 1_000);
    let b = entry("01B", "other", 2_000);
    ledger.open_effect(&a).unwrap();
    ledger.open_effect(&b).unwrap();
    // Opened once.
    assert!(ledger.open_effect(&a).is_err());
    let other = again();
    assert_eq!(other.effect("01A").unwrap(), Some(a.clone()));
    assert_eq!(other.effects(None).unwrap(), [a.clone(), b.clone()]);
    assert_eq!(
        other.effects(Some("other")).unwrap(),
        std::slice::from_ref(&b)
    );
    assert_eq!(other.effect("nope").unwrap(), None);

    // Moves only from the named states, from either handle.
    let confirm = EffectMove {
        class: Some(EffectClass::Reversible),
        operation_id: Some("chat.postMessage".into()),
        undo: Some(Undo {
            operation: "chat.delete".into(),
            tool: "slack__chat_delete".into(),
            arguments: serde_json::json!({"ts": "1.2"}),
            kind: UndoKind::Inverse,
            deadline_ms: Some(9_000),
        }),
        compensate: Some(Undo {
            operation: "chat.update".into(),
            tool: "slack__chat_update".into(),
            arguments: serde_json::json!({"ts": "1.2", "text": "(retracted)"}),
            kind: UndoKind::Compensate,
            deadline_ms: None,
        }),
        declared: Some(true),
        ..EffectMove::to(EffectState::Confirmed)
    };
    assert_eq!(
        ledger
            .move_effect("01A", &[EffectState::Staged], &confirm, 3_000)
            .unwrap(),
        None
    );
    assert_eq!(
        ledger.move_effect("missing", &[], &confirm, 3_000).unwrap(),
        None
    );
    let confirmed = other
        .move_effect("01A", &[EffectState::Begun], &confirm, 3_000)
        .unwrap()
        .unwrap();
    assert_eq!(confirmed.state, EffectState::Confirmed);
    assert_eq!(confirmed.class, EffectClass::Reversible);
    assert_eq!(confirmed.updated_ms, 3_000);
    assert_eq!(confirmed.approval, a.approval, "kept when not changed");
    assert_eq!(confirmed.operation_id.as_deref(), Some("chat.postMessage"));
    assert_eq!(
        confirmed.compensation_at(3_000).map(|c| c.tool.as_str()),
        Some("slack__chat_update")
    );
    // A second finish loses.
    let failed = EffectMove::to(EffectState::Failed);
    assert_eq!(
        ledger
            .move_effect("01A", &[EffectState::Begun], &failed, 3_500)
            .unwrap(),
        None
    );
    let undone = ledger
        .move_effect(
            "01A",
            &[EffectState::Confirmed, EffectState::UndoFailed],
            &EffectMove::to(EffectState::Undone).detail("deleted"),
            4_000,
        )
        .unwrap()
        .unwrap();
    assert_eq!(undone.state, EffectState::Undone);
    assert_eq!(undone.undo, confirmed.undo);
    // The events, in order, project to what is stored.
    let events = again().effect_events("01A").unwrap();
    assert_eq!(events.len(), 3);
    assert!(events.windows(2).all(|w| w[0].seq < w[1].seq));
    assert_eq!(events[2].at_ms, 4_000);
    assert_eq!(project(&events), Some(undone.clone()));
    assert_eq!(ledger.effect("01A").unwrap(), Some(undone));
    assert_eq!(ledger.effect_events("01B").unwrap().len(), 1);

    // Many movers race one entry: exactly one wins.
    let c = entry("01C", "app", 5_000);
    ledger.open_effect(&c).unwrap();
    let won: Vec<bool> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|i| {
                let handle = again();
                scope.spawn(move || {
                    handle
                        .move_effect(
                            "01C",
                            &[EffectState::Begun],
                            &EffectMove::to(EffectState::Unknown).detail(format!("{i}")),
                            6_000,
                        )
                        .unwrap()
                        .is_some()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(won.iter().filter(|w| **w).count(), 1, "{won:?}");
    assert_eq!(ledger.effect_events("01C").unwrap().len(), 2);

    // Asks: stored, listed waiting, answered once.
    let ask = |id: &str, at: u64| ApprovalAsk {
        id: id.into(),
        branch: "app".into(),
        turn: 2,
        subject: "local:me".into(),
        about: AskAbout::Tool {
            tool: "Bash".into(),
        },
        effect: None,
        resolved: None,
        request: Some(serde_json::json!({"command": "ls"})),
        created_ms: at,
        deadline_ms: Some(at + 60_000),
        answer: None,
    };
    let (first, second) = (ask("Q1", 1_000), ask("Q2", 2_000));
    ledger.put_ask(&second).unwrap();
    ledger.put_ask(&first).unwrap();
    assert!(ledger.put_ask(&first).is_err());
    assert_eq!(other.asks(true).unwrap(), [first.clone(), second.clone()]);
    let yes = AskAnswer {
        allow: true,
        by: "ana".into(),
        surface: "api".into(),
        at_ms: 3_000,
        reason: None,
    };
    let no = AskAnswer {
        allow: false,
        by: "parent".into(),
        surface: "parent".into(),
        at_ms: 3_001,
        reason: Some("no".into()),
    };
    let (answered, won) = other.answer_ask("Q1", &yes).unwrap().unwrap();
    assert!(won);
    assert_eq!(answered.answer, Some(yes.clone()));
    let (kept, won) = ledger.answer_ask("Q1", &no).unwrap().unwrap();
    assert!(!won);
    assert_eq!(kept.answer, Some(yes));
    assert_eq!(ledger.answer_ask("nope", &no).unwrap(), None);
    assert_eq!(ledger.asks(true).unwrap(), [second]);
    assert_eq!(again().asks(false).unwrap().len(), 2);
    assert_eq!(ledger.ask("Q1").unwrap().unwrap().answer.unwrap().by, "ana");
}

#[test]
fn effects_in_memory() {
    let memory: Arc<dyn EffectBackend> = Arc::new(crate::effects::memory::Memory::default());
    let shared = memory.clone();
    effects_backend(memory, &move || shared.clone());
}

pub(crate) fn outcomes(s: Opened) {
    let rows = &s.outcomes;
    let row = |id: &str, kind, outcome, at| OutcomeRecord {
        id: id.into(),
        repo: "/src/app".into(),
        branch: id.split('#').next().unwrap().into(),
        kind,
        harness: "codex".into(),
        model: Some("large".into()),
        effort: Some("high".into()),
        outcome,
        score: None,
        cost_usd: Some(0.25),
        duration_ms: Some(1500),
        turns: 2,
        routed: true,
        decided_by: Some("router".into()),
        recorded_ms: at,
    };
    rows.put_outcome(&row("a#1", TaskKind::Bugfix, BranchOutcome::Ready, 10))
        .unwrap();
    rows.put_outcome(&row("b#2", TaskKind::Docs, BranchOutcome::Failed, 5))
        .unwrap();
    let plain = OutcomeRecord {
        model: None,
        effort: None,
        score: None,
        cost_usd: None,
        duration_ms: None,
        routed: false,
        decided_by: None,
        ..row("c#3", TaskKind::Bugfix, BranchOutcome::Interrupted, 20)
    };
    rows.put_outcome(&plain).unwrap();
    // Replaced by id, not duplicated: judged best with a score.
    let judged = OutcomeRecord {
        score: Some(87.5),
        outcome: BranchOutcome::JudgedBest,
        recorded_ms: 30,
        ..row("a#1", TaskKind::Bugfix, BranchOutcome::Ready, 10)
    };
    rows.put_outcome(&judged).unwrap();
    let again = (s.again_outcomes)();
    assert_eq!(again.outcome("a#1").unwrap(), Some(judged.clone()));
    assert_eq!(again.outcome("nope#0").unwrap(), None);
    assert_eq!(
        again.outcomes(Some(TaskKind::Bugfix)).unwrap(),
        vec![plain.clone(), judged.clone()],
        "oldest first"
    );
    let all: Vec<String> = again
        .outcomes(None)
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(all, ["b#2", "c#3", "a#1"]);
    assert!(again.outcomes(Some(TaskKind::Tests)).unwrap().is_empty());

    // A removed branch's outcome stays: it is what the router learns from.
    let branches = &s.backend;
    assert!(branches.reserve("a", &owner("o")).unwrap());
    granted(branches.acquire(&record("a"), &owner("o"), TTL).unwrap());
    branches.delete("a").unwrap();
    assert_eq!(rows.outcome("a#1").unwrap(), Some(judged));
}

pub(crate) fn knowledge(s: Opened) {
    let store = &s.knowledge;
    assert!(store.knowledge_entries().unwrap().is_empty());
    let entry = |text: &str, scope: KnowledgeScope, status| KnowledgeEntry {
        id: 0,
        scope,
        text: text.into(),
        source: KnowledgeSource::Branch {
            branch: "fix".into(),
            turn: Some(2),
            via: "send".into(),
        },
        status,
        created_ms: 0,
        adopted_by: None,
        decided_ms: None,
        note: Some("why".into()),
    };
    let a = store
        .add_knowledge(&entry(
            "Run fmt",
            KnowledgeScope::repo(),
            KnowledgeStatus::Proposed,
        ))
        .unwrap();
    let b = store
        .add_knowledge(&entry(
            "Parser rule",
            KnowledgeScope {
                path: Some("src/parser/**".into()),
                kind: Some(TaskKind::Bugfix),
            },
            KnowledgeStatus::Adopted,
        ))
        .unwrap();
    assert!(a.id >= 1 && b.id > a.id, "ids grow: {} {}", a.id, b.id);
    assert!(a.created_ms > 0);
    // Another engine on the same store reads the same rows, by id.
    let again = (s.again_knowledge)();
    assert_eq!(again.knowledge(b.id).unwrap(), Some(b.clone()));
    assert_eq!(again.knowledge_entries().unwrap(), [a.clone(), b.clone()]);
    assert_eq!(again.knowledge(b.id + 1000).unwrap(), None);
    // An update is a compare-and-swap on the status.
    let adopted = KnowledgeEntry {
        status: KnowledgeStatus::Adopted,
        adopted_by: Some("ana".into()),
        decided_ms: Some(5),
        text: "Run cargo fmt".into(),
        ..a.clone()
    };
    assert!(!store
        .put_knowledge(&adopted, KnowledgeStatus::Rejected)
        .unwrap());
    assert!(store
        .put_knowledge(&adopted, KnowledgeStatus::Proposed)
        .unwrap());
    assert!(!again
        .put_knowledge(&adopted, KnowledgeStatus::Proposed)
        .unwrap());
    assert_eq!(again.knowledge(a.id).unwrap(), Some(adopted.clone()));
    // Concurrent adds from two handles get distinct ids.
    let handles: Vec<_> = (0..2)
        .map(|n| {
            let store = (s.again_knowledge)();
            std::thread::spawn(move || {
                (0..5)
                    .map(|i| {
                        store
                            .add_knowledge(&KnowledgeEntry {
                                id: 0,
                                scope: KnowledgeScope::repo(),
                                text: format!("rule {n}-{i}"),
                                source: KnowledgeSource::Person { name: "p".into() },
                                status: KnowledgeStatus::Proposed,
                                created_ms: 1,
                                adopted_by: None,
                                decided_ms: None,
                                note: None,
                            })
                            .unwrap()
                            .id
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    let mut ids: Vec<u64> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 10);
    assert_eq!(store.knowledge_entries().unwrap().len(), 12);
    // Entries outlive the branches they came from, and delete by id.
    assert!(s.backend.reserve("fix", &owner("o")).unwrap());
    granted(s.backend.acquire(&record("fix"), &owner("o"), TTL).unwrap());
    s.backend.delete("fix").unwrap();
    assert_eq!(store.knowledge(b.id).unwrap(), Some(b.clone()));
    assert!(store.remove_knowledge(b.id).unwrap());
    assert!(!again.remove_knowledge(b.id).unwrap());
    assert_eq!(store.knowledge(b.id).unwrap(), None);
}

/// An observation for the memory cases, of the repository `repo` labels (the
/// store's own label, as the engine records it).
pub(crate) fn observation(
    repo: &str,
    tenant: &str,
    subject: Option<&str>,
    branch: &str,
    turn: u32,
    text: &str,
    at_ms: u64,
) -> NewObservation {
    NewObservation {
        tenant: tenant.into(),
        repo: repo.into(),
        branch: branch.into(),
        incarnation: 1,
        turn,
        events: vec![EventRef {
            incarnation: 1,
            seq: u64::from(turn) * 10,
        }],
        visibility: match subject {
            None => Visibility::Shared,
            Some(subject) => Visibility::Private {
                subject: subject.into(),
            },
        },
        kind: ObservationKind::Correction,
        text: text.into(),
        paths: vec!["src/**".into()],
        task_kind: Some(TaskKind::Bugfix),
        harness: "fake".into(),
        model: None,
        author: None,
        at_ms,
        scrubbed: Vec::new(),
    }
}

fn repo_scope(repo: &str, tenant: &str) -> Scope {
    Scope::Repo {
        tenant: tenant.into(),
        repo: repo.into(),
    }
}

fn person_scope(tenant: &str, subject: &str) -> Scope {
    Scope::Person {
        tenant: tenant.into(),
        subject: subject.into(),
        repo: None,
    }
}

/// Memory observations: stored once by key (a turn settled twice yields
/// one set, a new incarnation a new one), read per scope above a watermark
/// in id order with a limit, two tenants on one repository kept apart, a
/// private observation read by its person's scope alone, and the scopes
/// with unread observations listed.
pub(crate) fn memory_observations(s: Opened) {
    let store = &s.memory;
    let repo = s.backend.label();
    let acme = repo_scope(&repo, "acme");
    let globex = repo_scope(&repo, "globex");
    assert!(store.observations_since(&acme, 0, 10).unwrap().is_empty());
    let first = store
        .observe(&[
            observation(&repo, "acme", None, "fix", 1, "Run fmt", 10),
            observation(&repo, "globex", None, "fix", 1, "Run fmt", 10),
            observation(&repo, "acme", Some("ana"), "fix", 1, "Keep notes", 11),
        ])
        .unwrap();
    assert_eq!(first.len(), 3);
    assert!(
        first[0] >= 1 && first[1] > first[0] && first[2] > first[1],
        "{first:?}"
    );
    // The same turn settled twice: the same ids, nothing new.
    let again = (s.again_memory)();
    let twice = again
        .observe(&[
            observation(&repo, "acme", None, "fix", 1, "Run fmt", 99),
            observation(&repo, "globex", None, "fix", 1, "Run fmt", 99),
        ])
        .unwrap();
    assert_eq!(twice, first[..2]);
    // A recreated branch (a new incarnation) is a new source.
    let mut recreated = observation(&repo, "acme", None, "fix", 1, "Run fmt", 12);
    recreated.incarnation = 2;
    recreated.events[0].incarnation = 2;
    let third = store.observe(&[recreated]).unwrap();
    assert_eq!(third.len(), 1);
    assert!(third[0] > first[2]);
    // Each tenant's scope reads its own; the person's reads the private one.
    let mine: Vec<u64> = store
        .observations_since(&acme, 0, 10)
        .unwrap()
        .iter()
        .map(|o| o.id)
        .collect();
    assert_eq!(mine, [first[0], third[0]]);
    let theirs = again.observations_since(&globex, 0, 10).unwrap();
    assert_eq!(theirs.len(), 1);
    assert_eq!(theirs[0].id, first[1]);
    assert_eq!(theirs[0].tenant, "globex");
    assert_eq!(
        theirs[0].events,
        [EventRef {
            incarnation: 1,
            seq: 10
        }]
    );
    let private = store
        .observations_since(&person_scope("acme", "ana"), 0, 10)
        .unwrap();
    assert_eq!(private.len(), 1);
    assert_eq!(private[0].text, "Keep notes");
    assert_eq!(private[0].visibility.subject(), Some("ana"));
    assert!(store
        .observations_since(&person_scope("acme", "bob"), 0, 10)
        .unwrap()
        .is_empty());
    // Above a watermark, in id order, bounded.
    assert_eq!(
        store
            .observations_since(&acme, first[0], 10)
            .unwrap()
            .iter()
            .map(|o| o.id)
            .collect::<Vec<_>>(),
        [third[0]]
    );
    assert_eq!(store.observations_since(&acme, 0, 1).unwrap().len(), 1);
    // By id, missing ones skipped.
    let by_id = store.observations(&[first[2], 9_999, first[0]]).unwrap();
    assert_eq!(
        by_id.iter().map(|o| o.id).collect::<Vec<_>>(),
        [first[0], first[2]]
    );
    // Every scope with unread observations, until a run reads them.
    let due = store.scopes_with_observations().unwrap();
    assert_eq!(due.len(), 3, "{due:?}");
    assert!(due
        .iter()
        .any(|sc| sc.tenant() == "globex" && sc.subject().is_none()));
    assert!(due.iter().any(|sc| sc.subject() == Some("ana")));
    let run = store
        .run_started(&globex, 0, "test", "asked", 1_000, 2_000)
        .unwrap();
    assert!(store
        .run_finished(
            &run,
            &RunOutcome {
                watermark_written: first[1],
                now_ms: 1_001,
                ..RunOutcome::default()
            }
        )
        .unwrap()
        .is_some());
    let due = store.scopes_with_observations().unwrap();
    assert_eq!(due.len(), 2, "{due:?}");
    assert!(!due.iter().any(|sc| sc.tenant() == "globex"));
}

/// The memory-run fence is enforced: a renewal within the hold moves it, a
/// renewal after it ran out fails, a later run of the scope closes the
/// dead run's row as abandoned (and the abandoned run cannot renew even
/// within its old hold), and a run whose fence is still good is left alone.
pub(crate) fn memory_fence(s: Opened) {
    let store = &s.memory;
    let repo = s.backend.label();
    let scope = repo_scope(&repo, "fenceco");
    let dead = store
        .run_started(&scope, 0, "ana", "asked", 100, 1_100)
        .unwrap();
    assert!(store.run_renew(&dead, 1_000, 2_000).unwrap());
    // Past the renewed hold, it cannot be renewed.
    assert!(!store.run_renew(&dead, 2_001, 9_000).unwrap());
    // A live run of the scope, started while the other's fence is good,
    // leaves it open.
    let live = store
        .run_started(&scope, 0, "bob", "schedule", 1_500, 2_500)
        .unwrap();
    let rows = store.runs(Some(&scope), 10).unwrap();
    assert!(rows.iter().all(|r| r.outcome.is_none()), "{rows:?}");
    // After the dead run's fence, a new run takes over: its row is closed.
    let next = store
        .run_started(&scope, 0, "ana", "asked", 3_000, 4_000)
        .unwrap();
    let rows = store.runs(Some(&scope), 10).unwrap();
    let outcome = |id: u64| {
        rows.iter()
            .find(|r| r.id == id)
            .and_then(|r| r.outcome.clone())
    };
    assert_eq!(outcome(dead.id).as_deref(), Some(ABANDONED), "{rows:?}");
    assert_eq!(outcome(live.id).as_deref(), Some(ABANDONED), "{rows:?}");
    assert_eq!(outcome(next.id), None);
    assert!(
        !store.run_renew(&dead, 3_000, 9_000).unwrap(),
        "an abandoned run has no fence"
    );
    assert!(store.run_renew(&next, 3_500, 9_000).unwrap());
}

/// Observations written at once by several engines are read in an order
/// that never skips one: a reader that polls above its watermark, as a
/// consolidation does, sees every id exactly once. (PostgreSQL stores
/// observations under the repository's feed lock, so ids commit in order;
/// SQLite's writers are serialized.)
pub(crate) fn memory_commit_order(s: Opened) {
    const WRITERS: usize = 3;
    const BATCHES: u32 = 6;
    let repo = s.backend.label();
    let scope = repo_scope(&repo, "orderco");
    let handles: Vec<_> = (0..WRITERS)
        .map(|writer| {
            let store = (s.again_memory)();
            let repo = repo.clone();
            std::thread::spawn(move || {
                let mut ids = Vec::new();
                for batch in 0..BATCHES {
                    let text = format!("writer {writer} batch {batch}");
                    let obs = [
                        observation(
                            &repo,
                            "orderco",
                            None,
                            &format!("w{writer}"),
                            batch,
                            &text,
                            1,
                        ),
                        observation(
                            &repo,
                            "orderco",
                            None,
                            &format!("w{writer}"),
                            batch + 100,
                            &text,
                            1,
                        ),
                    ];
                    ids.extend(store.observe(&obs).unwrap());
                }
                ids
            })
        })
        .collect();
    let want = WRITERS * BATCHES as usize * 2;
    let mut seen: Vec<u64> = Vec::new();
    let mut watermark = 0;
    let reader = (s.again_memory)();
    // Read while the writers run, then until every observation is read: a
    // read that starts after the last writer finished and finds nothing
    // means an observation was skipped.
    while seen.len() < want {
        let done = handles.iter().all(|h| h.is_finished());
        let batch = reader.observations_since(&scope, watermark, 4).unwrap();
        if let Some(last) = batch.last() {
            watermark = last.id;
        }
        seen.extend(batch.iter().map(|o| o.id));
        if batch.is_empty() {
            assert!(
                !done,
                "the writers finished and {} of {want} observations were never read",
                seen.len()
            );
            std::thread::yield_now();
        }
    }
    let mut written: Vec<u64> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    written.sort_unstable();
    let mut read = seen.clone();
    read.sort_unstable();
    assert_eq!(read, written, "every id read once, none skipped");
    assert_eq!(seen.len(), want);
}

/// Memory rows and runs: a proposal gets an id and is read back by filter;
/// a decision is a compare-and-swap (two deciders, one wins); an edit
/// keeps the status; a merge unions provenance and sums `seen`; a run's
/// finish swaps the watermark and writes proposals, evidence, knowledge
/// and expiry in one transaction, and a run whose watermark moved
/// meanwhile writes nothing and records `lost_race`; runs list newest
/// first; forget deletes.
pub(crate) fn memory_rows(s: Opened) {
    let store = &s.memory;
    let repo = s.backend.label();
    let again = (s.again_memory)();
    let scope = repo_scope(&repo, "acme");
    let new = |title: &str, provenance: Vec<u64>| NewMemoryRecord {
        scope: scope.clone(),
        kind: MemoryKind::Rule,
        title: title.into(),
        body: format!("Body of {title}."),
        paths: vec!["src/**".into()],
        task_kinds: vec![TaskKind::Bugfix],
        provenance,
        note: Some("deterministic".into()),
        now_ms: 100,
    };
    assert_eq!(store.watermark(&scope).unwrap(), 0);
    assert!(store.memories(&MemoryFilter::default()).unwrap().is_empty());
    // Provenance ids no observation of this case has: 901 and on.
    let a = store.propose(&new("Run fmt", vec![901, 902])).unwrap();
    let b = again
        .propose(&new("Keep commits small", vec![903]))
        .unwrap();
    assert!(a >= 1 && b > a);
    let row = store.memory(a).unwrap().unwrap();
    assert_eq!(
        (row.id, row.status, row.seen),
        (a, MemoryStatus::Proposed, 1)
    );
    assert_eq!(row.provenance, [901, 902]);
    assert_eq!(row.scope, scope);
    assert_eq!(store.memory(b + 1_000).unwrap(), None);
    let proposed = again
        .memories(&MemoryFilter {
            scope: Some(scope.clone()),
            status: Some(MemoryStatus::Proposed),
            ..MemoryFilter::default()
        })
        .unwrap();
    assert_eq!(proposed.iter().map(|m| m.id).collect::<Vec<_>>(), [a, b]);
    assert!(store
        .memories(&MemoryFilter {
            scope: Some(repo_scope(&repo, "globex")),
            ..MemoryFilter::default()
        })
        .unwrap()
        .is_empty());
    assert_eq!(
        store
            .memories(&MemoryFilter {
                tenant: Some("acme".into()),
                ..MemoryFilter::default()
            })
            .unwrap()
            .len(),
        2
    );
    // Two deciders: one wins.
    let approve = MemoryDecision {
        status: MemoryStatus::Approved,
        by: "ana".into(),
        now_ms: 200,
        note: None,
        published: Some(crate::memory::Published {
            skill: "memory-src".into(),
            digest: "d".into(),
            path: "references/run-fmt.md".into(),
        }),
    };
    let reject = MemoryDecision {
        status: MemoryStatus::Rejected,
        by: "bob".into(),
        now_ms: 201,
        note: Some("wrong".into()),
        published: None,
    };
    assert!(store.decide(a, MemoryStatus::Proposed, &approve).unwrap());
    assert!(!again.decide(a, MemoryStatus::Proposed, &reject).unwrap());
    let approved = store.memory(a).unwrap().unwrap();
    assert_eq!(approved.status, MemoryStatus::Approved);
    assert_eq!(approved.decided_by.as_deref(), Some("ana"));
    assert_eq!(
        approved.published.as_ref().map(|p| p.skill.as_str()),
        Some("memory-src")
    );
    assert!(store.decide(b, MemoryStatus::Proposed, &reject).unwrap());
    assert_eq!(
        store.memory(b).unwrap().unwrap().note.as_deref(),
        Some("wrong")
    );
    // An edit keeps the status and needs the expected one.
    let edited = crate::memory::MemoryRecord {
        title: "Run cargo fmt".into(),
        ..approved.clone()
    };
    assert!(!store.put_memory(&edited, MemoryStatus::Proposed).unwrap());
    assert!(again.put_memory(&edited, MemoryStatus::Approved).unwrap());
    assert_eq!(store.memory(a).unwrap().unwrap().title, "Run cargo fmt");
    // A run: proposals, evidence, knowledge and the watermark in one go.
    let run = store
        .run_started(&scope, 0, "ana", "asked", 300, 300 + 60_000)
        .unwrap();
    assert_eq!((run.watermark_read, run.by.as_str()), (0, "ana"));
    assert!(store.run_renew(&run, 301, 300 + 120_000).unwrap());
    // Another scope of the same tenant, old and below the run's watermark,
    // which that scope has not consolidated: the run must not expire it.
    let private = store
        .observe(&[observation(
            &repo,
            "acme",
            Some("ana"),
            "old",
            3,
            "Old and private",
            1,
        )])
        .unwrap();
    let old = store
        .observe(&[
            observation(&repo, "acme", None, "old", 1, "Old and unreferenced", 1),
            observation(&repo, "acme", None, "old", 2, "Old but referenced", 2),
            observation(&repo, "acme", None, "new", 1, "New", 400),
        ])
        .unwrap();
    let outcome = RunOutcome {
        watermark_written: old[2],
        proposals: vec![new("From the run", vec![old[1]])],
        evidence: vec![(a, vec![old[2]])],
        knowledge: vec![KnowledgeEntry {
            id: 0,
            scope: KnowledgeScope::repo(),
            text: "Short rule".into(),
            source: KnowledgeSource::Consolidation {
                run: run.id,
                observations: vec![old[2]],
            },
            status: KnowledgeStatus::Proposed,
            created_ms: 400,
            adopted_by: None,
            decided_ms: None,
            note: None,
        }],
        expire_before_ms: Some(3),
        counts: RunCounts {
            observations: 3,
            clusters: 2,
            proposed: 1,
            merged: 1,
            knowledge: 1,
            expired: 0,
        },
        now_ms: 401,
    };
    let ids = store.run_finished(&run, &outcome).unwrap().unwrap();
    assert_eq!(ids.len(), 1);
    assert_eq!(store.watermark(&scope).unwrap(), old[2]);
    assert!(
        !store.run_renew(&run, 402, 1_000_000).unwrap(),
        "a finished run has no fence"
    );
    let from_run = store.memory(ids[0]).unwrap().unwrap();
    assert_eq!(from_run.title, "From the run");
    let with_evidence = store.memory(a).unwrap().unwrap();
    assert_eq!(with_evidence.provenance, [old[2], 901, 902]);
    assert_eq!((with_evidence.seen, with_evidence.last_seen_ms), (2, 401));
    let knowledge = s.knowledge.knowledge_entries().unwrap();
    assert_eq!(knowledge.len(), 1);
    assert!(matches!(
        &knowledge[0].source,
        KnowledgeSource::Consolidation { run: r, observations } if *r == run.id && observations == &vec![old[2]]
    ));
    // Expiry took the old unreferenced observation and kept the referenced one.
    let left: Vec<u64> = store
        .observations(&old)
        .unwrap()
        .iter()
        .map(|o| o.id)
        .collect();
    assert_eq!(left, [old[1], old[2]]);
    assert_eq!(
        store.observations(&private).unwrap().len(),
        1,
        "another scope's observation is kept"
    );
    let rows = store.runs(Some(&scope), 10).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].outcome.as_deref(), Some(PROPOSED));
    assert_eq!(rows[0].counts.expired, 1);
    assert_eq!(rows[0].proposed, ids);
    assert_eq!(rows[0].watermark_written, Some(old[2]));
    // A run that read the old watermark loses the race and writes nothing.
    let stale = again
        .run_started(&scope, 0, "bob", "schedule", 500, 500 + 60_000)
        .unwrap();
    let racing = RunOutcome {
        watermark_written: old[2],
        proposals: vec![new("Never stored", vec![old[2]])],
        now_ms: 501,
        ..RunOutcome::default()
    };
    assert_eq!(again.run_finished(&stale, &racing).unwrap(), None);
    assert_eq!(
        store.memories(&MemoryFilter::default()).unwrap().len(),
        3,
        "the loser's proposal was not stored"
    );
    let rows = store.runs(None, 10).unwrap();
    assert_eq!(rows.len(), 2, "newest first");
    assert_eq!(rows[0].id, stale.id);
    assert_eq!(rows[0].outcome.as_deref(), Some(LOST_RACE));
    assert_eq!(rows[1].id, run.id);
    // Nothing new: the watermark holds, the run says so.
    let quiet = store
        .run_started(&scope, old[2], "ana", "asked", 600, 600 + 60_000)
        .unwrap();
    assert_eq!(
        store
            .run_finished(
                &quiet,
                &RunOutcome {
                    watermark_written: old[2],
                    now_ms: 601,
                    ..RunOutcome::default()
                }
            )
            .unwrap(),
        Some(Vec::new())
    );
    assert_eq!(
        store.runs(Some(&scope), 1).unwrap()[0].outcome.as_deref(),
        Some(NOTHING_NEW)
    );
    // Merge unions provenance and sums seen; forget deletes.
    store.merge(a, ids[0]).unwrap();
    assert_eq!(store.memory(ids[0]).unwrap(), None);
    let merged = store.memory(a).unwrap().unwrap();
    assert_eq!(merged.provenance, [old[1], old[2], 901, 902]);
    assert_eq!(merged.seen, 3);
    let forgotten = again.forget(b).unwrap();
    assert_eq!(forgotten.memory.title, "Keep commits small");
    assert_eq!(store.memory(b).unwrap(), None);
    assert!(matches!(store.forget(b), Err(Error::UnknownMemory(_))));
}

/// Warm pool slots: inserted once by id, listed per place oldest first,
/// changed only from the state expected, claimed by exactly one of several
/// engines racing for a ready one and never ready again, deleted by id, and
/// left alone when a branch is deleted.
pub(crate) fn pools(s: Opened) {
    let pool = &s.pool;
    let row = |id: &str, place: &str, created_ms| SlotRow {
        id: id.into(),
        place: place.into(),
        recipe: "r1".into(),
        state: SlotState::Filling,
        base: "c0ffee".into(),
        path: format!("/repo/.branchyard/pool/{id}"),
        detail: "{}".into(),
        host: "h/boot".into(),
        pid: 42,
        start: "s".into(),
        branch: None,
        created_ms,
        changed_ms: created_ms,
    };
    pool.insert_slot(&row("a", "h:/repo", 10)).unwrap();
    assert!(pool.insert_slot(&row("a", "h:/repo", 11)).is_err());
    pool.insert_slot(&row("b", "h:/repo", 20)).unwrap();
    pool.insert_slot(&row("c", "elsewhere:/repo", 5)).unwrap();
    let ids = |rows: Vec<SlotRow>| rows.into_iter().map(|r| r.id).collect::<Vec<_>>();
    assert_eq!(ids(pool.slots(Some("h:/repo")).unwrap()), ["a", "b"]);
    assert_eq!(ids(pool.slots(None).unwrap()), ["c", "a", "b"]);
    assert_eq!(
        pool.slots(Some("h:/repo")).unwrap()[0],
        row("a", "h:/repo", 10)
    );

    // Filling to ready, once.
    let ready = SlotRow {
        state: SlotState::Ready,
        detail: r#"{"key":"k"}"#.into(),
        changed_ms: 30,
        ..row("a", "h:/repo", 10)
    };
    assert!(pool.update_slot(&ready, SlotState::Filling).unwrap());
    assert!(!pool.update_slot(&ready, SlotState::Filling).unwrap());
    let again = (s.again_pool)();
    assert_eq!(again.slots(Some("h:/repo")).unwrap()[0], ready);

    // Engines claiming the ready slot at once: exactly one gets it.
    let barrier = Barrier::new(6);
    let won: Vec<bool> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..6)
            .map(|i| {
                let handle = (s.again_pool)();
                let barrier = &barrier;
                let claim = SlotRow {
                    state: SlotState::Claimed,
                    branch: Some(format!("racer-{i}")),
                    pid: 100 + i,
                    changed_ms: 40,
                    ..ready.clone()
                };
                scope.spawn(move || {
                    barrier.wait();
                    handle.update_slot(&claim, SlotState::Ready).unwrap()
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().unwrap()).collect()
    });
    assert_eq!(won.iter().filter(|w| **w).count(), 1, "{won:?}");
    let claimed = pool.slots(Some("h:/repo")).unwrap().remove(0);
    assert_eq!(claimed.state, SlotState::Claimed);
    let winner = won.iter().position(|w| *w).unwrap();
    assert_eq!(claimed.branch, Some(format!("racer-{winner}")));
    assert_eq!(claimed.pid, 100 + winner as u32);
    // Never ready again.
    assert!(!pool.update_slot(&ready, SlotState::Ready).unwrap());

    // Rows belong to no branch.
    assert!(s.backend.reserve("racer-0", &owner("o")).unwrap());
    granted(
        s.backend
            .acquire(&record("racer-0"), &owner("o"), TTL)
            .unwrap(),
    );
    s.backend.delete("racer-0").unwrap();
    assert_eq!(pool.slots(None).unwrap().len(), 3);
    assert!(pool.delete_slot("a").unwrap());
    assert!(!again.delete_slot("a").unwrap());
    assert_eq!(ids(again.slots(Some("h:/repo")).unwrap()), ["b"]);
}

/// `result` is an error that names `field`: a bad value is refused and says
/// where, never clamped or defaulted.
#[track_caller]
fn refuses<T: std::fmt::Debug>(result: Result<T, Error>, field: &str) {
    match result {
        Ok(value) => panic!("expected an error naming {field:?}, got {value:?}"),
        Err(error) => assert!(
            error.to_string().contains(field),
            "the error should name {field:?}: {error}"
        ),
    }
}

/// A number the database cannot hold is an error naming its column, not a
/// clamped value; the largest one it can hold comes back unchanged.
pub(crate) fn limits(s: Opened) {
    use crate::models::{Api, Tokens, UsageRecord};
    let store = &s.backend;
    let too_large = u64::MAX;
    let largest = i64::MAX as u64;

    let mut huge = record("huge");
    huge.created_ms = too_large;
    refuses(store.write(&huge, None), "created_ms");
    assert!(store.read("huge").unwrap().is_none(), "nothing was stored");

    store.write(&record("a"), None).unwrap();
    let late = RecordedEvent {
        at_ms: too_large,
        activity: Activity::Warning("late".into()),
    };
    refuses(store.append("a", &late, None), "at_ms");
    assert_eq!(store.event_count("a").unwrap(), 0, "nothing was appended");
    let edge = RecordedEvent {
        at_ms: largest,
        ..event(1)
    };
    store.append("a", &edge, None).unwrap();
    assert_eq!(
        store.events_since("a", 0, 10).unwrap()[0].1.at_ms,
        largest,
        "the largest storable value is not changed"
    );

    let outcome = OutcomeRecord {
        id: "a#1".into(),
        repo: "/src/app".into(),
        branch: "a".into(),
        kind: TaskKind::Bugfix,
        harness: "codex".into(),
        model: None,
        effort: None,
        outcome: BranchOutcome::Ready,
        score: None,
        cost_usd: None,
        duration_ms: None,
        turns: 1,
        routed: false,
        decided_by: None,
        recorded_ms: too_large,
    };
    refuses(s.outcomes.put_outcome(&outcome), "recorded_ms");
    assert!(s.outcomes.outcomes(None).unwrap().is_empty());

    let usage = UsageRecord {
        id: "u".into(),
        at_ms: too_large,
        branch: "a".into(),
        turn: 1,
        subject: "local:me".into(),
        model: "m".into(),
        api: Api::Generic,
        backend: "b".into(),
        tokens: Tokens {
            input: too_large,
            output: 0,
            cache_read: 0,
            cache_write: 0,
            cache_write_1h: 0,
        },
        usage_state: crate::models::UsageState::Reported,
        requested_max_tokens: None,
        cost_usd: None,
        latency_ms: 1,
        status: 200,
        streamed: false,
        dag: None,
        requested_model: None,
    };
    refuses(s.usage.put_usage(&usage), "at_ms");
    let tokens = UsageRecord {
        at_ms: 1,
        ..usage.clone()
    };
    refuses(s.usage.put_usage(&tokens), "input");
    let max_tok = UsageRecord {
        at_ms: 1,
        tokens: Tokens::default(),
        requested_max_tokens: Some(too_large),
        ..usage
    };
    refuses(s.usage.put_usage(&max_tok), "requested_max_tokens");
    assert!(s.usage.usage_since(0).unwrap().is_empty());
}

/// Rows a backend never writes (a negative timestamp or PID, text no
/// variant has) make a load fail naming the field. They are never read as
/// `0`, as a default variant or as a refusal.
pub(crate) fn corrupt(s: Opened) {
    use crate::graph::{After, Dependency, GraphCommit};
    use crate::models::{Api, Tokens, UsageRecord, UsageState};
    let store = &s.backend;
    let (p, raw) = (s.prefix, &s.raw);
    let scope = match &s.scope {
        Some(repo) => format!("repo = '{repo}'"),
        None => "1 = 1".to_owned(),
    };

    // A negative timestamp.
    store.write(&record("a"), None).unwrap();
    store.append("a", &event(1), None).unwrap();
    raw(&format!("UPDATE {p}events SET at_ms = -5 WHERE {scope}"));
    refuses(store.events_since("a", 0, 10), "at_ms");
    refuses(store.feed_since(0, 10), "at_ms");

    // A steer state no state has: not a refusal.
    store.reserve("b", &owner("o")).unwrap();
    let fence = granted(store.acquire(&record("b"), &owner("o"), TTL).unwrap());
    let steer = store
        .request_steer("b", "alice", "one", None)
        .unwrap()
        .unwrap();
    assert_eq!(store.pending_steers(&fence).unwrap().len(), 1);
    raw(&format!(
        "UPDATE {p}steers SET state = 'bogus' WHERE id = {steer}"
    ));
    refuses(store.steer("b", steer), "steer state");

    // A dependency that waits for no known moment: not `settled`.
    store
        .write(&record_with_parent("root", None), None)
        .unwrap();
    let waiting = |name: &str| {
        let mut record = record_with_parent(name, Some("root"));
        record.info.status = BranchStatus::Waiting;
        record
    };
    s.graph
        .commit_graph(&GraphCommit {
            parent: "root".into(),
            expected: None,
            create: vec![waiting("x"), waiting("y")],
            add: vec![Dependency {
                dependent: "y".into(),
                prerequisite: "x".into(),
                after: After::Integrated,
            }],
            remove: Vec::new(),
        })
        .unwrap();
    assert_eq!(s.graph.dependencies("root").unwrap().len(), 1);
    raw(&format!(
        "UPDATE {p}graph_edges SET after = 'eventually' WHERE {scope}"
    ));
    refuses(s.graph.dependencies("root"), "after");

    // An outcome and a task kind no router recorded.
    let outcome = OutcomeRecord {
        id: "a#1".into(),
        repo: "/src/app".into(),
        branch: "a".into(),
        kind: TaskKind::Bugfix,
        harness: "codex".into(),
        model: None,
        effort: None,
        outcome: BranchOutcome::Ready,
        score: None,
        cost_usd: None,
        duration_ms: None,
        turns: 1,
        routed: false,
        decided_by: None,
        recorded_ms: 5,
    };
    s.outcomes.put_outcome(&outcome).unwrap();
    raw(&format!(
        "UPDATE {p}outcomes SET outcome = 'bogus' WHERE {scope}"
    ));
    refuses(s.outcomes.outcomes(None), "outcome");
    raw(&format!(
        "UPDATE {p}outcomes SET outcome = 'ready', kind = 'nonsense' WHERE {scope}"
    ));
    refuses(s.outcomes.outcomes(None), "kind");

    // A model API, usage_state and token count no gateway wrote.
    let usage = UsageRecord {
        id: "u".into(),
        at_ms: 5,
        branch: "a".into(),
        turn: 1,
        subject: "local:me".into(),
        model: "m".into(),
        api: Api::Anthropic,
        backend: "b".into(),
        tokens: Tokens {
            input: 1,
            output: 1,
            cache_read: 0,
            cache_write: 0,
            cache_write_1h: 0,
        },
        usage_state: UsageState::Reported,
        requested_max_tokens: None,
        cost_usd: None,
        latency_ms: 1,
        status: 200,
        streamed: false,
        dag: None,
        requested_model: None,
    };
    s.usage.put_usage(&usage).unwrap();
    assert_eq!(
        s.usage.usage_since(0).unwrap(),
        std::slice::from_ref(&usage)
    );
    // Rows written before `usage_state` existed (NULL) read as `reported`.
    raw(&format!(
        "UPDATE {p}model_usage SET usage_state = NULL WHERE {scope}"
    ));
    assert_eq!(s.usage.usage_since(0).unwrap(), [usage]);
    raw(&format!(
        "UPDATE {p}model_usage SET usage_state = 'bogus' WHERE {scope}"
    ));
    refuses(s.usage.usage_since(0), "usage_state");
    raw(&format!(
        "UPDATE {p}model_usage SET usage_state = 'reported', requested_max_tokens = -1 WHERE {scope}"
    ));
    refuses(s.usage.usage_since(0), "requested_max_tokens");
    raw(&format!(
        "UPDATE {p}model_usage SET requested_max_tokens = NULL, api = 'bogus' WHERE {scope}"
    ));
    refuses(s.usage.usage_since(0), "api");
    raw(&format!(
        "UPDATE {p}model_usage SET api = 'anthropic', input = -1 WHERE {scope}"
    ));
    refuses(s.usage.usage_since(0), "input");

    // A negative PID: not the kernel's reserved PID 0.
    assert_eq!(store.leases().unwrap().len(), 1);
    raw(&format!("UPDATE {p}leases SET pid = -1 WHERE {scope}"));
    refuses(store.leases(), "pid");
}

/// Schema 2 messages survive adding frozen handoff delivery metadata.
fn upgrade_handoffs(
    backend: &dyn Backend,
    exec: &mut dyn FnMut(&str),
    prefix: &str,
    reopen: &dyn Fn() -> Arc<dyn Backend>,
) {
    let ordinary = backend
        .send_message(
            &crate::Message {
                id: 0,
                from: "legacy-sender".into(),
                to: "legacy-recipient".into(),
                kind: crate::MessageKind::Report,
                text: "legacy message".into(),
                in_reply_to: None,
                at_ms: 0,
                delivered: false,
                handoff: None,
                next_turn: false,
                meta: None,
            },
            None,
        )
        .unwrap();
    exec(&format!("DROP INDEX {prefix}messages_handoff"));
    for column in [
        "handoff",
        "next_turn",
        "handoff_key",
        "recipient_incarnation",
        "min_recipient_turn",
    ] {
        exec(&format!(
            "ALTER TABLE {prefix}messages DROP COLUMN {column}"
        ));
    }
    exec(&format!(
        "UPDATE {prefix}meta SET value = '2' WHERE key = 'schema'"
    ));
    let upgraded = reopen();
    assert_eq!(
        upgraded.message(ordinary.id).unwrap(),
        Some(ordinary.clone())
    );
    assert_eq!(
        upgraded.inbox_for_turn("legacy-recipient", 1).unwrap(),
        [ordinary]
    );
    let new = upgraded
        .send_message(
            &crate::Message {
                id: 0,
                from: "new-sender".into(),
                to: "new-recipient".into(),
                kind: crate::MessageKind::Report,
                text: "new message".into(),
                in_reply_to: None,
                at_ms: 0,
                delivered: false,
                handoff: None,
                next_turn: false,
                meta: None,
            },
            None,
        )
        .unwrap();
    assert_eq!(upgraded.message(new.id).unwrap(), Some(new));
}

/// The store's clock: close to this host's, and what a lease's expiry is
/// written by, on grant and on renewal, so every engine judges expiry by
/// one clock. (SQLite's is this host's; PostgreSQL's is the database's.)
pub(crate) fn clock(s: Opened) {
    let store = s.backend;
    let clock = store.clock_ms().unwrap();
    assert!(clock.abs_diff(now_ms()) < 60_000, "{clock} vs {}", now_ms());
    let ttl = u64::try_from(TTL.as_millis()).unwrap();
    let expiry = |store: &Arc<dyn Backend>| {
        store
            .leases()
            .unwrap()
            .into_iter()
            .find(|row| row.branch == "b")
            .unwrap()
            .expires_ms
    };
    store.reserve("b", &owner("a")).unwrap();
    let before = store.clock_ms().unwrap();
    let fence = granted(store.acquire(&record("b"), &owner("a"), TTL).unwrap());
    let after = store.clock_ms().unwrap();
    let granted_until = expiry(&store);
    assert!(
        (before + ttl..=after + ttl).contains(&granted_until),
        "{granted_until} outside {before}..={after} + {ttl}"
    );
    let before = store.clock_ms().unwrap();
    store.renew(&fence, TTL).unwrap();
    let after = store.clock_ms().unwrap();
    let renewed_until = expiry(&store);
    assert!(
        (before + ttl..=after + ttl).contains(&renewed_until),
        "{renewed_until} outside {before}..={after} + {ttl}"
    );
}

/// Durable timers: set, claim, a claim holding off others until its lease
/// lapses, a revision guarding finish, and a second handle seeing it all.
pub(crate) fn timers(s: Opened) {
    let timers = s.timers;
    let other = (s.again_timers)();
    let payload = serde_json::json!({"why": "test"});

    // Claiming a missing timer creates it, due now, claimed.
    let first = timers.claim_timer("k", "a", 1_000, 500).unwrap().unwrap();
    assert_eq!(
        (first.due_ms, first.revision, first.attempts),
        (1_000, 1, 1)
    );
    assert_eq!(first.claimed_until_ms, Some(1_500));
    // Held: no one else claims it until the lease lapses.
    assert_eq!(other.claim_timer("k", "a", 1_499, 500).unwrap(), None);
    let again = other.claim_timer("k", "a", 1_500, 500).unwrap().unwrap();
    assert_eq!((again.revision, again.attempts), (1, 2));

    // Setting it again bumps the revision, drops the claim, keeps attempts.
    let revision = timers.set_timer("k", "a", 5_000, &payload).unwrap();
    assert_eq!(revision, 2);
    let set = other.timer("k", "a").unwrap().unwrap();
    assert_eq!((set.due_ms, set.revision, set.attempts), (5_000, 2, 2));
    assert_eq!(set.claimed_until_ms, None);
    assert_eq!(set.payload, payload);
    // A finish naming the old revision deletes nothing.
    assert!(!timers.finish_timer("k", "a", 1).unwrap());
    // Not due yet.
    assert_eq!(timers.claim_timer("k", "a", 4_999, 500).unwrap(), None);
    let due = timers.claim_timer("k", "a", 5_000, 500).unwrap().unwrap();
    assert_eq!((due.revision, due.attempts), (2, 3));
    assert!(other.finish_timer("k", "a", 2).unwrap());
    assert_eq!(timers.timer("k", "a").unwrap(), None);
    assert!(!timers.finish_timer("k", "a", 2).unwrap(), "already gone");

    // A new timer starts at revision 1 with no attempts; listing by kind.
    assert_eq!(timers.set_timer("k", "b", 300, &payload).unwrap(), 1);
    assert_eq!(timers.set_timer("j", "c", 200, &payload).unwrap(), 1);
    let b = timers.timer("k", "b").unwrap().unwrap();
    assert_eq!(b.attempts, 0);
    let all: Vec<(String, String)> = other
        .timers(None)
        .unwrap()
        .into_iter()
        .map(|t| (t.kind, t.key))
        .collect();
    assert_eq!(all, [("j".into(), "c".into()), ("k".into(), "b".into())]);
    let ks: Vec<String> = timers
        .timers(Some("k"))
        .unwrap()
        .into_iter()
        .map(|t| t.key)
        .collect();
    assert_eq!(ks, ["b"]);
}

/// Generate one `#[test]` per conformance check for a backend.
macro_rules! suite {
    ($open:expr) => {
        suite!($open; fencing, taken_as_read, amended_as_read, expiry, steps, cancels, steers, records, removed_children,
            reservations, events,
            concurrent_appends, contended_feed, races, storage, artifact_capture, messages, message_logs, delivery, handoffs, handoff_fencing, handoff_retries, graph, ports, sandboxes,
            outcomes, knowledge, memory_observations, memory_rows, memory_fence, memory_commit_order, pools, usage, effects, timers,
            clock, limits, corrupt);
    };
    ($open:expr; $($check:ident),*) => {
        $(
            #[test]
            fn $check() {
                match $open(stringify!($check)) {
                    Some(opened) => crate::conformance::$check(opened),
                    None => eprintln!(
                        "skipped: set BY_TEST_POSTGRES_URL to run the PostgreSQL conformance tests"
                    ),
                }
            }
        )*
    };
}

mod sqlite {
    suite!(|name| Some(crate::conformance::sqlite(name)));

    #[test]
    fn upgrade() {
        use crate::sqlite::Sqlite;
        use std::sync::Arc;
        let scratch = branchyard_testkit::Scratch::new("conformance-upgrade");
        let dir = scratch.path().to_path_buf();
        let backend = Sqlite::open(&dir).unwrap();
        let conn = rusqlite::Connection::open(dir.join("state.db")).unwrap();
        crate::conformance::upgrade(
            &backend,
            &mut |sql| conn.execute_batch(sql).unwrap(),
            "",
            None,
            &|| Arc::new(Sqlite::open(&dir).unwrap()),
        );
        crate::conformance::upgrade_handoffs(
            &backend,
            &mut |sql| conn.execute_batch(sql).unwrap(),
            "",
            &|| Arc::new(Sqlite::open(&dir).unwrap()),
        );
        scratch.close();
    }
}

#[cfg(feature = "postgres")]
mod postgres {
    suite!(crate::conformance::postgres);

    #[test]
    fn handoff_waits_for_source_update() {
        let Some(store) = crate::conformance::postgres("handoff-source-update") else {
            return;
        };
        super::handoff_waits_for_source_update(store);
    }

    /// In a schema of its own: it drops columns, which would break every
    /// other test sharing the tables.
    #[test]
    fn upgrade() {
        use crate::pg::Postgres;
        use std::sync::Arc;
        let Some(base) = crate::conformance::postgres_url() else {
            eprintln!("skipped: set BY_TEST_POSTGRES_URL to run the PostgreSQL conformance tests");
            return;
        };
        let schema = format!("by_upgrade_{}", super::unique("x").replace('-', "_"));
        let mut admin = crate::pg::connect(&base).unwrap();
        admin
            .batch_execute(&format!(
                "DROP SCHEMA IF EXISTS {schema} CASCADE; CREATE SCHEMA {schema}"
            ))
            .unwrap();
        let separator = if base.contains('?') { '&' } else { '?' };
        let url = format!("{base}{separator}options=-csearch_path%3D{schema}");
        let backend = Postgres::open(&url, "repo").unwrap();
        let mut raw = crate::pg::connect(&url).unwrap();
        crate::conformance::upgrade(
            &backend,
            &mut |sql| raw.batch_execute(sql).unwrap(),
            "by_",
            Some("repo"),
            &|| Arc::new(Postgres::open(&url, "repo").unwrap()),
        );
        crate::conformance::upgrade_handoffs(
            &backend,
            &mut |sql| raw.batch_execute(sql).unwrap(),
            "by_",
            &|| Arc::new(Postgres::open(&url, "repo").unwrap()),
        );
        drop(raw);
        drop(backend);
        admin
            .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .unwrap();
    }
}

/// Capture metadata and its receipt commit together, once, under the producer's live fence.
pub(crate) fn artifact_capture(s: Opened) {
    use crate::storage::NewArtifact;
    let digest = "a".repeat(64);
    let producer = record("capture-producer");
    s.backend.write(&producer, None).unwrap();
    let fence = granted(
        s.backend
            .acquire(&producer, &owner("capture"), TTL)
            .unwrap(),
    );
    let new = |fence: &Fence, size| NewArtifact {
        digest: "content".into(),
        size,
        name: "evidence.txt".into(),
        media_type: "text/plain".into(),
        publisher_branch: fence.branch.clone(),
        turn: fence.turn,
        labels: Default::default(),
        ancestry: Vec::new(),
        publisher_incarnation: fence.incarnation,
        ancestry_incarnations: Vec::new(),
    };
    let expired = record("capture-expired");
    s.backend.write(&expired, None).unwrap();
    let expired = granted(
        s.backend
            .acquire(&expired, &owner("expired"), Duration::ZERO)
            .unwrap(),
    );
    assert!(matches!(
        s.storage
            .capture_artifacts(&expired, &digest, &[new(&expired, 12)]),
        Err(Error::Fenced(_))
    ));
    let artifacts = vec![new(&fence, 12), new(&fence, 24)];
    let published = s
        .storage
        .capture_artifacts(&fence, &digest, &artifacts)
        .unwrap();
    assert_eq!(published.len(), 2);
    assert_eq!(s.storage.artifacts().unwrap().len(), 2);
    let step = s
        .backend
        .steps(&fence.branch, fence.turn)
        .unwrap()
        .into_iter()
        .find(|step| step.step == crate::contract::CAPTURE_STEP)
        .unwrap();
    assert_eq!(step.intent, serde_json::json!({"manifest_sha256":digest}));
    assert_eq!(
        step.outcome,
        Some(serde_json::to_value(&published).unwrap())
    );
    assert_eq!(
        s.storage.capture_artifacts(&fence, &digest, &[]).unwrap(),
        published
    );
    assert!(s
        .storage
        .capture_artifacts(&fence, &"b".repeat(64), &artifacts)
        .is_err());
    let forged = Fence {
        turn: fence.turn + 1,
        ..fence.clone()
    };
    assert!(s
        .storage
        .capture_artifacts(&forged, &digest, &[new(&forged, 12)])
        .is_err());
    let mut wrong_publisher = new(&fence, 12);
    wrong_publisher.publisher_branch = "another-branch".into();
    assert!(s
        .storage
        .capture_artifacts(&fence, &digest, &[wrong_publisher])
        .is_err());
    assert!(s
        .backend
        .request_cancel(&fence.branch, "operator", false)
        .unwrap());
    assert!(s.storage.capture_artifacts(&fence, &digest, &[]).is_err());
    let lease = s
        .backend
        .leases()
        .unwrap()
        .into_iter()
        .find(|lease| lease.branch == fence.branch)
        .unwrap();
    let taken = s
        .backend
        .take_over(&lease, &owner("new-capture"), TTL)
        .unwrap()
        .unwrap();
    assert!(matches!(
        s.storage.capture_artifacts(&fence, &digest, &artifacts),
        Err(Error::Fenced(_))
    ));
    s.backend.finish(&taken, None).unwrap();
    s.backend.delete(&fence.branch).unwrap();
    s.backend.write(&producer, None).unwrap();
    let replaced = granted(
        s.backend
            .acquire(&producer, &owner("replacement"), TTL)
            .unwrap(),
    );
    assert_ne!(replaced.incarnation, fence.incarnation);
    assert!(matches!(
        s.storage.capture_artifacts(&fence, &digest, &artifacts),
        Err(Error::Fenced(_))
    ));
    assert!(s
        .backend
        .steps(&replaced.branch, replaced.turn)
        .unwrap()
        .is_empty());

    // An error inserting the second artifact rolls the first insertion back as well.
    let rollback = record("capture-rollback");
    s.backend.write(&rollback, None).unwrap();
    let rollback = granted(
        s.backend
            .acquire(&rollback, &owner("rollback"), TTL)
            .unwrap(),
    );
    let before = s.storage.artifacts().unwrap();
    assert!(s
        .storage
        .capture_artifacts(
            &rollback,
            &digest,
            &[new(&rollback, 12), new(&rollback, u64::MAX)]
        )
        .is_err());
    assert_eq!(s.storage.artifacts().unwrap(), before);
    assert!(s
        .backend
        .steps(&rollback.branch, rollback.turn)
        .unwrap()
        .is_empty());
    let completed = s
        .storage
        .capture_artifacts(&rollback, &digest, &[new(&rollback, 12)])
        .unwrap();
    assert_eq!(completed.len(), 1);
    assert_eq!(
        s.storage
            .capture_artifacts(&rollback, &digest, &[])
            .unwrap(),
        completed
    );
}

//! Exhaustive in-process Stateright model checks for `branchyard-sync`
//! distributed leases, GC sweep-lock mutual exclusion, grace periods, and
//! manifest CAS safety, driving real production code over `MemoryStore`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use branchyard::services::Clock;
use branchyard_support::LockExt as _;
use stateright::{Checker, Model, Property};

use crate::engine::{Options, Remote, Settings};
use crate::error::Kind;
use crate::gc::check_grace;
use crate::lease::Lease;
use crate::manifest::{
    chunk_key, index_key, manifest_key, ChunkIndex, IndexEntry, Manifest, Writer,
};
use crate::pace::{RetryPolicy, Sleeper};
use crate::seal::Encryption;
use crate::source::ChunkId;
use crate::store::memory::{MemoryStore, StoreSnapshot};
use crate::store::{Entry, Generation, Object, ObjectStore};
use crate::Result;

const T0: u64 = 1_000_000;
const LEASE_TTL_MS: u64 = 4;
const SKEW_MS: u64 = 2;
const LEASE_TIME_STEP_MS: u64 = 2;
const LEASE_MAX_TIME_MS: u64 = T0 + 8;
const MAX_LEASE_OPS: u8 = 5;

const WRITER_TTL_MS: u64 = 4;
const GRACE_MS: u64 = 6;
const GC_TIME_STEP_MS: u64 = 3;
const GC_MAX_TIME_MS: u64 = T0 + 12;
const MAX_GC_OPS: u8 = 5;

const TASK_ID: &str = "task1";
const ATTEMPT_ID: &str = "att1";
const CHUNK_A: &[u8] = b"chunk-alpha";
const CHUNK_B: &[u8] = b"chunk-beta";

struct NoopSleeper;

impl Sleeper for NoopSleeper {
    fn sleep(&self, _duration: Duration) {}
}

fn holder_name(runner: usize) -> String {
    format!("runner-{runner}")
}

fn remote_settings(device: &str, writer_ttl_ms: u64, grace_ms: u64) -> Settings {
    Settings {
        device: device.to_owned(),
        concurrency: 1,
        retry: RetryPolicy {
            attempts: 1,
            base: Duration::from_millis(1),
            cap: Duration::from_millis(1),
            seed: 7,
        },
        max_rounds: 1,
        writer_ttl: Duration::from_millis(writer_ttl_ms),
        grace: Duration::from_millis(grace_ms),
        quota_bytes: None,
        retention: None,
        skew: Duration::from_millis(SKEW_MS),
    }
}

fn open_remote_with_store(
    store: Arc<dyn ObjectStore>,
    device: &str,
    clock_ms: u64,
    writer_ttl_ms: u64,
    grace_ms: u64,
) -> (Remote, Arc<AtomicU64>) {
    let (clock, atomic_time) = Clock::manual(clock_ms);
    let options = Options {
        encryption: Encryption::None,
        settings: remote_settings(device, writer_ttl_ms, grace_ms),
        clock,
        sleeper: Arc::new(NoopSleeper),
        bandwidth: None,
        journal: Arc::new(crate::store::NoJournal),
    };
    let remote = Remote::open(store, options).expect("open remote");
    (remote, atomic_time)
}

fn seed_keyring(writer_ttl_ms: u64, grace_ms: u64) -> StoreSnapshot {
    let (clock, _) = Clock::manual(T0);
    let mem = Arc::new(MemoryStore::new().with_clock(clock));
    drop(open_remote_with_store(
        mem.clone(),
        "seed",
        T0,
        writer_ttl_ms,
        grace_ms,
    ));
    mem.snapshot()
}

fn skewed_clock(base_ms: u64, offset: i64) -> u64 {
    if offset >= 0 {
        base_ms.saturating_add(offset as u64)
    } else {
        base_ms.saturating_sub(offset.unsigned_abs())
    }
}

// ---------------------------------------------------------------------------
// Model 1: Distributed Lease Mutual Exclusion, Skew, Crash Takeover & CAS
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct LeaseState {
    store: StoreSnapshot,
    now_ms: u64,
    ops_used: u8,
    leases: [Option<Lease>; 2],
    incarnation_epoch: u64,
    max_epoch_seen: u64,
    cas_retry_won: bool,
    stale_renew_rejected: bool,
    stale_release_preserved: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum LeaseAction {
    Acquire(usize),
    ContendedAcquire(usize),
    Renew(usize),
    Release(usize),
    Tick,
}

struct ContentionStore {
    inner: Arc<MemoryStore>,
    triggered: AtomicBool,
    other_snapshot_clock: u64,
    other_device: String,
    other_holder: String,
    release_instead: Option<Lease>,
    acquired_by_other: Mutex<Option<Lease>>,
}

impl ObjectStore for ContentionStore {
    fn url(&self) -> String {
        self.inner.url()
    }
    fn get(&self, key: &str) -> Result<Object> {
        self.inner.get(key)
    }
    fn get_range(&self, key: &str, start: u64, len: u64) -> Result<Vec<u8>> {
        self.inner.get_range(key, start, len)
    }
    fn stat(&self, key: &str) -> Result<Option<Entry>> {
        self.inner.stat(key)
    }
    fn put_if_absent(&self, key: &str, data: &[u8]) -> Result<Generation> {
        if key.starts_with("leases/") && !self.triggered.swap(true, Ordering::SeqCst) {
            self.inject_interloper();
        }
        self.inner.put_if_absent(key, data)
    }
    fn put_if_match(&self, key: &str, data: &[u8], generation: &str) -> Result<Generation> {
        if key.starts_with("leases/") && !self.triggered.swap(true, Ordering::SeqCst) {
            self.inject_interloper();
        }
        self.inner.put_if_match(key, data, generation)
    }
    fn list(&self, prefix: &str) -> Result<Vec<Entry>> {
        self.inner.list(prefix)
    }
    fn delete_if_match(&self, key: &str, generation: &str) -> Result<()> {
        self.inner.delete_if_match(key, generation)
    }
}

impl ContentionStore {
    fn inject_interloper(&self) {
        let (other, _) = open_remote_with_store(
            self.inner.clone(),
            &self.other_device,
            self.other_snapshot_clock,
            WRITER_TTL_MS,
            GRACE_MS,
        );
        if let Some(lease) = &self.release_instead {
            other
                .release_lease(lease.clone())
                .expect("interloper release_lease");
        } else if let Ok(lease) = other.acquire_lease(
            TASK_ID,
            ATTEMPT_ID,
            &self.other_holder,
            Duration::from_millis(LEASE_TTL_MS),
        ) {
            *self.acquired_by_other.lock_recovering("acquired_by_other") = Some(lease);
        }
    }
}

struct LeaseModel {
    offsets: [i64; 2],
}

impl LeaseModel {
    fn runner_clock(&self, state: &LeaseState, runner: usize) -> u64 {
        skewed_clock(state.now_ms, self.offsets[runner])
    }

    fn remote_lease(&self, state: &LeaseState) -> Option<crate::lease::LeaseRecord> {
        let (clock, _) = Clock::manual(state.now_ms);
        let mem = Arc::new(MemoryStore::from_snapshot(&state.store, clock));
        let (remote, _) =
            open_remote_with_store(mem, "observer", state.now_ms, WRITER_TTL_MS, GRACE_MS);
        remote
            .lease_state(TASK_ID, ATTEMPT_ID)
            .expect("lease_state")
    }

    fn holder_valid(&self, state: &LeaseState, runner: usize) -> bool {
        let Some(lease) = &state.leases[runner] else {
            return false;
        };
        self.runner_clock(state, runner) < lease.record().expires_ms
    }
}

impl Model for LeaseModel {
    type State = LeaseState;
    type Action = LeaseAction;

    fn init_states(&self) -> Vec<Self::State> {
        vec![LeaseState {
            store: seed_keyring(WRITER_TTL_MS, GRACE_MS),
            now_ms: T0,
            ops_used: 0,
            leases: [None, None],
            incarnation_epoch: 0,
            max_epoch_seen: 0,
            cas_retry_won: false,
            stale_renew_rejected: false,
            stale_release_preserved: false,
        }]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        if state.ops_used < MAX_LEASE_OPS {
            for r in 0..2 {
                if state.leases[r].is_none() {
                    actions.push(LeaseAction::Acquire(r));
                    if !state.cas_retry_won {
                        actions.push(LeaseAction::ContendedAcquire(r));
                    }
                } else {
                    actions.push(LeaseAction::Renew(r));
                    actions.push(LeaseAction::Release(r));
                }
            }
        }
        if state.now_ms + LEASE_TIME_STEP_MS <= LEASE_MAX_TIME_MS {
            actions.push(LeaseAction::Tick);
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = state.clone();
        match action {
            LeaseAction::Acquire(r) => {
                next.ops_used += 1;
                let clock_ms = self.runner_clock(state, r);
                let (clock, _) = Clock::manual(clock_ms);
                let mem = Arc::new(MemoryStore::from_snapshot(&state.store, clock));
                let (remote, _) = open_remote_with_store(
                    mem.clone(),
                    &holder_name(r),
                    clock_ms,
                    WRITER_TTL_MS,
                    GRACE_MS,
                );
                let prev_remote = self.remote_lease(state);
                match remote.acquire_lease(
                    TASK_ID,
                    ATTEMPT_ID,
                    &holder_name(r),
                    Duration::from_millis(LEASE_TTL_MS),
                ) {
                    Ok(lease) => {
                        if let Some(prev) = prev_remote {
                            if prev.holder != holder_name(r) {
                                assert_eq!(lease.epoch(), prev.epoch + 1);
                            }
                        }
                        next.incarnation_epoch = lease.epoch();
                        next.max_epoch_seen = next.max_epoch_seen.max(lease.epoch());
                        next.leases[r] = Some(lease);
                        next.store = mem.snapshot();
                    }
                    Err(e) => {
                        assert!(e.is(Kind::LeaseHeld), "unexpected acquire error: {e}");
                    }
                }
            }
            LeaseAction::ContendedAcquire(r) => {
                next.ops_used += 1;
                let other = 1 - r;
                let clock_r = self.runner_clock(state, r);
                let clock_other = self.runner_clock(state, other);
                let (clock, _) = Clock::manual(clock_r);
                let mem = Arc::new(MemoryStore::from_snapshot(&state.store, clock));
                let contending_store = Arc::new(ContentionStore {
                    inner: mem.clone(),
                    triggered: AtomicBool::new(false),
                    other_snapshot_clock: clock_other,
                    other_device: holder_name(other),
                    other_holder: holder_name(other),
                    release_instead: state.leases[other].clone(),
                    acquired_by_other: Mutex::new(None),
                });
                let (remote, _) = open_remote_with_store(
                    contending_store.clone(),
                    &holder_name(r),
                    clock_r,
                    WRITER_TTL_MS,
                    GRACE_MS,
                );
                let res = remote.acquire_lease(
                    TASK_ID,
                    ATTEMPT_ID,
                    &holder_name(r),
                    Duration::from_millis(LEASE_TTL_MS),
                );
                if state.leases[other].is_some() {
                    next.leases[other] = None;
                    next.incarnation_epoch = 0;
                } else if let Some(other_lease) = contending_store
                    .acquired_by_other
                    .lock_recovering("acquired_by_other")
                    .take()
                {
                    next.incarnation_epoch = other_lease.epoch();
                    next.max_epoch_seen = next.max_epoch_seen.max(other_lease.epoch());
                    next.leases[other] = Some(other_lease);
                }
                match res {
                    Ok(lease) => {
                        next.cas_retry_won = true;
                        next.incarnation_epoch = lease.epoch();
                        next.max_epoch_seen = next.max_epoch_seen.max(lease.epoch());
                        next.leases[r] = Some(lease);
                    }
                    Err(e) => {
                        assert!(e.is(Kind::LeaseHeld), "unexpected contended error: {e}");
                    }
                }
                next.store = mem.snapshot();
            }
            LeaseAction::Renew(r) => {
                next.ops_used += 1;
                let clock_ms = self.runner_clock(state, r);
                let (clock, _) = Clock::manual(clock_ms);
                let mem = Arc::new(MemoryStore::from_snapshot(&state.store, clock));
                let (remote, _) = open_remote_with_store(
                    mem.clone(),
                    &holder_name(r),
                    clock_ms,
                    WRITER_TTL_MS,
                    GRACE_MS,
                );
                let mut lease = next.leases[r].take()?;
                match remote.renew_lease(&mut lease) {
                    Ok(()) => {
                        next.leases[r] = Some(lease);
                    }
                    Err(e) => {
                        assert!(e.is(Kind::LeaseHeld), "unexpected renew error: {e}");
                        next.stale_renew_rejected = true;
                    }
                }
                next.store = mem.snapshot();
            }
            LeaseAction::Release(r) => {
                next.ops_used += 1;
                let clock_ms = self.runner_clock(state, r);
                let (clock, _) = Clock::manual(clock_ms);
                let mem = Arc::new(MemoryStore::from_snapshot(&state.store, clock));
                let (remote, _) = open_remote_with_store(
                    mem.clone(),
                    &holder_name(r),
                    clock_ms,
                    WRITER_TTL_MS,
                    GRACE_MS,
                );
                let lease = next.leases[r].take()?;
                remote.release_lease(lease).expect("release_lease");
                next.store = mem.snapshot();
                if self.remote_lease(&next).is_none() {
                    next.incarnation_epoch = 0;
                } else {
                    next.stale_release_preserved = true;
                }
            }
            LeaseAction::Tick => {
                next.now_ms += LEASE_TIME_STEP_MS;
            }
        }
        Some(next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("lease_mutual_exclusion_under_skew", |model, state| {
                !(model.holder_valid(state, 0) && model.holder_valid(state, 1))
            }),
            Property::always(
                "epoch_monotonic_within_incarnation",
                |model, state| match model.remote_lease(state) {
                    Some(rec) => rec.epoch >= 1 && rec.epoch >= state.incarnation_epoch,
                    None => state.incarnation_epoch == 0,
                },
            ),
            Property::always("valid_local_holder_matches_remote", |model, state| {
                let remote = model.remote_lease(state);
                for r in 0..2 {
                    if model.holder_valid(state, r) {
                        let Some(rec) = &remote else {
                            return false;
                        };
                        if rec.holder != holder_name(r) {
                            return false;
                        }
                    }
                }
                true
            }),
            Property::sometimes("crash_takeover_succeeds", |_, state: &LeaseState| {
                state.max_epoch_seen >= 2
            }),
            Property::sometimes("cas_contention_retry_succeeds", |_, state: &LeaseState| {
                state.cas_retry_won
            }),
            Property::sometimes("stale_renew_gets_lease_held", |_, state: &LeaseState| {
                state.stale_renew_rejected
            }),
            Property::sometimes(
                "stale_release_preserves_new_holder",
                |_, state: &LeaseState| state.stale_release_preserved,
            ),
        ]
    }
}

// ---------------------------------------------------------------------------
// Model 2: GC Sweep Lock, Writer Marks, Grace Period & Manifest Referential Integrity
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum ChunkChoice {
    Alpha,
    Beta,
}

impl ChunkChoice {
    fn bytes(self) -> &'static [u8] {
        match self {
            ChunkChoice::Alpha => CHUNK_A,
            ChunkChoice::Beta => CHUNK_B,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct GcState {
    store: StoreSnapshot,
    now_ms: u64,
    ops_used: u8,
    writer_mark: Option<crate::engine::Mark>,
    deferred_for_writer: bool,
    gc_stall_attempted: bool,
    gc_stall_deferred: bool,
    orphan_collected: bool,
    reused_orphan_kept: bool,
    grace_protected_orphan: bool,
    crashed_with_chunk: Option<ChunkChoice>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum GcAction {
    WriterBegin,
    WriterCrashWithChunk(ChunkChoice),
    WriterCompleteSync(ChunkChoice),
    GcRun,
    GcStallDuringMark(ChunkChoice),
    Tick,
}

struct GcStallInterceptor {
    inner: Arc<MemoryStore>,
    shared_clock: Arc<AtomicU64>,
    stalled: AtomicBool,
    chunk: ChunkChoice,
}

impl ObjectStore for GcStallInterceptor {
    fn url(&self) -> String {
        self.inner.url()
    }
    fn get(&self, key: &str) -> Result<Object> {
        self.inner.get(key)
    }
    fn get_range(&self, key: &str, start: u64, len: u64) -> Result<Vec<u8>> {
        self.inner.get_range(key, start, len)
    }
    fn stat(&self, key: &str) -> Result<Option<Entry>> {
        self.inner.stat(key)
    }
    fn put_if_absent(&self, key: &str, data: &[u8]) -> Result<Generation> {
        self.inner.put_if_absent(key, data)
    }
    fn put_if_match(&self, key: &str, data: &[u8], generation: &str) -> Result<Generation> {
        self.inner.put_if_match(key, data, generation)
    }
    fn list(&self, prefix: &str) -> Result<Vec<Entry>> {
        let entries = self.inner.list(prefix)?;
        // Trigger a stall at the end of Step 3 marking (`segments/`) right before
        // Step 4 (`delete_if_match`), advancing the clock past `writer_ttl + skew`
        // so a concurrent writer enters `begin_write()`, reuses `self.chunk`, and
        // commits a live manifest referencing it.
        if prefix == "segments/" && !self.stalled.swap(true, Ordering::SeqCst) {
            let delta = WRITER_TTL_MS + SKEW_MS + 1;
            let stalled_ms = self.shared_clock.fetch_add(delta, Ordering::SeqCst) + delta;
            let (writer, _) = open_remote_with_store(
                self.inner.clone(),
                "stalled-racer",
                stalled_ms,
                WRITER_TTL_MS,
                GRACE_MS,
            );
            let mut mark = writer.begin_write()?;
            commit_chunk_manifest(&writer, &mut mark, self.chunk);
            writer.end_write(mark);
        }
        Ok(entries)
    }
    fn delete_if_match(&self, key: &str, generation: &str) -> Result<()> {
        self.inner.delete_if_match(key, generation)
    }
}

fn commit_chunk_manifest(remote: &Remote, mark: &mut crate::engine::Mark, chunk: ChunkChoice) {
    let data = chunk.bytes();
    let id = ChunkId::of(data);
    remote
        .write_content("chunk", chunk_key, data, true)
        .expect("write chunk");
    let mut chunks = BTreeMap::new();
    chunks.insert(id.hex(), data.len() as u64);
    let index = ChunkIndex { chunks };
    let index_bytes = serde_json::to_vec(&index).expect("serialize index");
    let (index_name, _, index_len) = remote
        .write_content("index", index_key, &index_bytes, false)
        .expect("write index");

    let sealer = remote.sealer();
    let existing = remote.manifest(TASK_ID).expect("read manifest");
    let mut next = existing.as_ref().map_or_else(
        || Manifest::empty(TASK_ID, &remote.settings().device, 0),
        |(m, _)| m.clone(),
    );
    next.seq = existing.as_ref().map_or(0, |(m, _)| m.seq) + 1;
    next.writer = Writer {
        device: remote.settings().device.clone(),
        commit: format!("c-{}", next.seq),
        at_ms: remote.clock().now(),
    };
    next.chunk_indexes = vec![IndexEntry {
        name: index_name,
        chunks: 1,
        bytes: index_len,
    }];
    assert!(
        remote.keep_mark(mark).expect("keep_mark"),
        "mark should still be valid"
    );
    let mkey = manifest_key(&sealer.task_dir(TASK_ID));
    let framed = sealer
        .seal(&mkey, &next.encode().expect("encode manifest"))
        .expect("seal manifest");
    match existing {
        None => {
            remote
                .store()
                .put_if_absent(&mkey, &framed)
                .expect("put_if_absent manifest");
        }
        Some((_, g)) => {
            remote
                .store()
                .put_if_match(&mkey, &framed, &g)
                .expect("put_if_match manifest");
        }
    }
}

struct GcWriterModel {
    allow_gc_stall: bool,
}

impl GcWriterModel {
    fn all_manifest_refs_exist(&self, state: &GcState) -> bool {
        let (clock, _) = Clock::manual(state.now_ms);
        let mem = Arc::new(MemoryStore::from_snapshot(&state.store, clock));
        let (remote, _) = open_remote_with_store(
            mem.clone(),
            "verifier",
            state.now_ms,
            WRITER_TTL_MS,
            GRACE_MS,
        );
        let Ok(Some((manifest, _))) = remote.manifest(TASK_ID) else {
            return true;
        };
        for key in manifest.object_keys() {
            match mem.stat(&key) {
                Ok(Some(_)) => {}
                _ => return false,
            }
        }
        for idx_entry in &manifest.chunk_indexes {
            let Ok(data) =
                remote.read_content("index", &index_key(&idx_entry.name), &idx_entry.name)
            else {
                return false;
            };
            let Ok(list) = serde_json::from_slice::<ChunkIndex>(&data) else {
                return false;
            };
            for hex in list.chunks.keys() {
                let Ok(id) = ChunkId::parse(hex) else {
                    return false;
                };
                let ckey = chunk_key(&remote.sealer().name("chunk", &id.hash()));
                match mem.stat(&ckey) {
                    Ok(Some(_)) => {}
                    _ => return false,
                }
            }
        }
        true
    }
}

impl Model for GcWriterModel {
    type State = GcState;
    type Action = GcAction;

    fn init_states(&self) -> Vec<Self::State> {
        check_grace(
            Duration::from_millis(GRACE_MS),
            Duration::from_millis(WRITER_TTL_MS),
        )
        .expect("grace >= writer_ttl");
        vec![GcState {
            store: seed_keyring(WRITER_TTL_MS, GRACE_MS),
            now_ms: T0,
            ops_used: 0,
            writer_mark: None,
            deferred_for_writer: false,
            gc_stall_attempted: false,
            gc_stall_deferred: false,
            orphan_collected: false,
            reused_orphan_kept: false,
            grace_protected_orphan: false,
            crashed_with_chunk: None,
        }]
    }

    fn actions(&self, state: &Self::State, actions: &mut Vec<Self::Action>) {
        if state.ops_used < MAX_GC_OPS {
            if state.writer_mark.is_none() {
                actions.push(GcAction::WriterBegin);
            } else {
                actions.push(GcAction::WriterCrashWithChunk(ChunkChoice::Alpha));
                actions.push(GcAction::WriterCompleteSync(ChunkChoice::Alpha));
                actions.push(GcAction::WriterCompleteSync(ChunkChoice::Beta));
            }
            actions.push(GcAction::GcRun);
            if self.allow_gc_stall && !state.gc_stall_attempted && state.writer_mark.is_none() {
                let alpha_key = chunk_key(&ChunkId::of(CHUNK_A).hex());
                if state.store.objects.contains_key(&alpha_key) {
                    actions.push(GcAction::GcStallDuringMark(ChunkChoice::Alpha));
                }
            }
        }
        if state.now_ms + GC_TIME_STEP_MS <= GC_MAX_TIME_MS {
            actions.push(GcAction::Tick);
        }
    }

    fn next_state(&self, state: &Self::State, action: Self::Action) -> Option<Self::State> {
        let mut next = state.clone();
        match action {
            GcAction::WriterBegin => {
                next.ops_used += 1;
                let (clock, _) = Clock::manual(state.now_ms);
                let mem = Arc::new(MemoryStore::from_snapshot(&state.store, clock));
                let (remote, _) = open_remote_with_store(
                    mem.clone(),
                    "writer-1",
                    state.now_ms,
                    WRITER_TTL_MS,
                    GRACE_MS,
                );
                if let Ok(mark) = remote.begin_write() {
                    next.writer_mark = Some(mark);
                }
                next.store = mem.snapshot();
            }
            GcAction::WriterCrashWithChunk(chunk) => {
                next.ops_used += 1;
                let (clock, _) = Clock::manual(state.now_ms);
                let mem = Arc::new(MemoryStore::from_snapshot(&state.store, clock));
                let (remote, _) = open_remote_with_store(
                    mem.clone(),
                    "writer-1",
                    state.now_ms,
                    WRITER_TTL_MS,
                    GRACE_MS,
                );
                remote
                    .write_content("chunk", chunk_key, chunk.bytes(), true)
                    .expect("write orphan chunk");
                // Crash: drop `writer_mark` without `end_write()` or swapping manifest.
                next.writer_mark = None;
                next.crashed_with_chunk = Some(chunk);
                next.store = mem.snapshot();
            }
            GcAction::WriterCompleteSync(chunk) => {
                next.ops_used += 1;
                let (clock, _) = Clock::manual(state.now_ms);
                let mem = Arc::new(MemoryStore::from_snapshot(&state.store, clock));
                let (remote, _) = open_remote_with_store(
                    mem.clone(),
                    "writer-1",
                    state.now_ms,
                    WRITER_TTL_MS,
                    GRACE_MS,
                );
                let mut mark = next.writer_mark.take()?;
                if remote.keep_mark(&mut mark).expect("keep_mark") {
                    commit_chunk_manifest(&remote, &mut mark, chunk);
                    if state.crashed_with_chunk == Some(chunk) {
                        next.reused_orphan_kept = true;
                    }
                }
                remote.end_write(mark);
                next.store = mem.snapshot();
            }
            GcAction::GcRun => {
                next.ops_used += 1;
                let (clock, _) = Clock::manual(state.now_ms);
                let mem = Arc::new(MemoryStore::from_snapshot(&state.store, clock));
                let (remote, _) = open_remote_with_store(
                    mem.clone(),
                    "gc-1",
                    state.now_ms,
                    WRITER_TTL_MS,
                    GRACE_MS,
                );
                let had_live_writer = mem
                    .list("locks/writers/")
                    .expect("list writers")
                    .into_iter()
                    .any(|e| {
                        let Ok((plain, _)) = remote.read(&e.key) else {
                            return false;
                        };
                        let Ok(lock) = serde_json::from_slice::<crate::engine::LockRecord>(&plain)
                        else {
                            return false;
                        };
                        remote.lock_live(&lock)
                    });
                let report = remote.gc(false).expect("gc");
                if had_live_writer {
                    assert!(report.deferred.is_some());
                    assert!(report.deleted.is_empty());
                    next.deferred_for_writer = true;
                }
                if report.in_grace > 0 {
                    next.grace_protected_orphan = true;
                }
                if !report.deleted.is_empty() {
                    next.orphan_collected = true;
                }
                next.store = mem.snapshot();
            }
            GcAction::GcStallDuringMark(chunk) => {
                next.ops_used += 1;
                let (shared_clock, shared_atomic) = Clock::manual(state.now_ms);
                let mem = Arc::new(MemoryStore::from_snapshot(
                    &state.store,
                    shared_clock.clone(),
                ));
                let interceptor = Arc::new(GcStallInterceptor {
                    inner: mem.clone(),
                    shared_clock: shared_atomic.clone(),
                    stalled: AtomicBool::new(false),
                    chunk,
                });
                let options = Options {
                    encryption: Encryption::None,
                    settings: remote_settings("gc-stalled", WRITER_TTL_MS, GRACE_MS),
                    clock: shared_clock,
                    sleeper: Arc::new(NoopSleeper),
                    bandwidth: None,
                    journal: Arc::new(crate::store::NoJournal),
                };
                let remote = Remote::open(interceptor, options).expect("open gc remote");
                let report = remote.gc(false).expect("stalled gc");
                next.gc_stall_attempted = true;
                if report.deferred.is_some() {
                    next.gc_stall_deferred = true;
                }
                next.now_ms = shared_atomic.load(Ordering::SeqCst);
                next.store = mem.snapshot();
            }
            GcAction::Tick => {
                next.now_ms += GC_TIME_STEP_MS;
            }
        }
        Some(next)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        let mut props = vec![
            Property::always(
                "no_dangling_manifest_refs",
                |model: &Self, state: &GcState| model.all_manifest_refs_exist(state),
            ),
            Property::sometimes("gc_defers_for_live_writer", |_, state: &GcState| {
                state.deferred_for_writer
            }),
            Property::sometimes("orphan_protected_during_grace", |_, state: &GcState| {
                state.grace_protected_orphan
            }),
            Property::sometimes("orphan_collected_after_grace", |_, state: &GcState| {
                state.orphan_collected
            }),
            Property::sometimes("reused_orphan_kept_by_gc", |_, state: &GcState| {
                state.reused_orphan_kept
            }),
        ];
        if self.allow_gc_stall {
            props.push(Property::sometimes(
                "gc_stall_defers_safely",
                |_, state: &GcState| state.gc_stall_deferred,
            ));
        }
        props
    }
}

#[test]
fn stateright_leases_hold_mutual_exclusion_and_monotonic_epochs_under_skew() {
    for offsets in [[-1, 1], [1, -1], [0, 0]] {
        let checker = LeaseModel { offsets }.checker().spawn_bfs().join();
        eprintln!(
            "LeaseModel offsets={offsets:?}: unique_states={}",
            checker.unique_state_count()
        );
        checker.assert_properties();
        assert!(
            checker.unique_state_count() > 20,
            "expected nontrivial state space, got {}",
            checker.unique_state_count()
        );
    }
}

#[test]
fn stateright_gc_respects_writer_marks_grace_and_manifest_integrity() {
    let checker = GcWriterModel {
        allow_gc_stall: false,
    }
    .checker()
    .spawn_bfs()
    .join();
    eprintln!(
        "GcWriterModel(stall=false): unique_states={}",
        checker.unique_state_count()
    );
    checker.assert_properties();
    assert!(
        checker.unique_state_count() > 20,
        "expected nontrivial state space, got {}",
        checker.unique_state_count()
    );
}

#[test]
fn stateright_gc_stall_preserves_manifest_referential_integrity() {
    let checker = GcWriterModel {
        allow_gc_stall: true,
    }
    .checker()
    .spawn_bfs()
    .join();
    eprintln!(
        "GcWriterModel(stall=true): unique_states={}",
        checker.unique_state_count()
    );
    checker.assert_properties();
}

#[test]
#[ignore = "interactive Stateright Explorer UI for manual inspection"]
fn explore_lease_model_ui() {
    LeaseModel { offsets: [-1, 1] }
        .checker()
        .serve("127.0.0.1:3000");
}

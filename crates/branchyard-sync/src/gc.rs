//! Garbage collection: two-phase mark and sweep from every manifest, with
//! a grace period, per-task retention, legal holds and the tenant's usage.
//!
//! One collection:
//!
//! 1. **Sweep lock.** Take `locks/sweep` (a lease object with an expiry),
//!    then look for live writers (`locks/writers/*`, which each sync
//!    writes before it uploads and removes after it swaps). If any is
//!    live, release the lock and stop: the collection is deferred. A
//!    writer checks for the sweep lock after marking itself, so a writer
//!    and a sweep never overlap (each object store here is strongly
//!    consistent for these operations). Expired writer marks are removed.
//! 2. **Retention.** A task whose manifest has not changed for longer
//!    than its retention (the manifest's `retention_days`, else the
//!    remote's setting) is deleted, unless it is on legal hold.
//! 3. **Mark.** Everything any manifest references (its packs, chunk
//!    indexes and every chunk they list, its segments) is live. Every
//!    other content object becomes a candidate, stamped with when it was
//!    first seen unreferenced and its generation; a candidate referenced
//!    again is unmarked.
//! 4. **Sweep.** A candidate first seen unreferenced longer ago than the
//!    grace period, still unreferenced now and still at the same
//!    generation, is deleted (conditionally). The grace period is longer
//!    than any upload takes, so an object uploaded for a manifest not yet
//!    swapped is never collected from under its writer.
//! 5. **Usage.** The bytes and objects left are written to `gc/usage`,
//!    which quota checks read.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::engine::{LockRecord, Remote};
use crate::error::{Error, Kind, Result};
use crate::manifest::{chunk_key, ChunkIndex, Manifest, CONTENT_PREFIXES};
use crate::source::ChunkId;
use crate::store::{Entry, ObjectStore as _};

/// The tenant's stored bytes, as the collector last counted them.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub bytes: u64,
    pub objects: u64,
    pub at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Candidate {
    marked_ms: u64,
    generation: String,
    size: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct Candidates {
    marks: BTreeMap<String, Candidate>,
}

/// What a collection did (or, dry, would do).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcReport {
    pub dry_run: bool,
    /// Why nothing was swept, when nothing was.
    pub deferred: Option<String>,
    pub manifests: usize,
    pub held: Vec<String>,
    /// Tasks deleted for retention.
    pub expired_tasks: Vec<String>,
    pub referenced: usize,
    pub unreferenced: usize,
    /// Unreferenced objects still within their grace period.
    pub in_grace: usize,
    pub deleted: Vec<String>,
    pub bytes_freed: u64,
    pub usage: Usage,
}

const SWEEP: &str = "locks/sweep";
const CANDIDATES: &str = "gc/candidates";
const USAGE: &str = "gc/usage";

struct SweepLock {
    generation: String,
    renewed_ms: u64,
    expires_ms: u64,
}

impl Remote {
    fn write_framed(&self, key: &str, data: &[u8]) -> Result<()> {
        let framed = self.write_sealer()?.seal(key, data)?;
        match self.store.stat(key)? {
            Some(entry) => self
                .store
                .put_if_match(key, &framed, &entry.generation)
                .map(|_| ()),
            None => self.store.put_if_absent(key, &framed).map(|_| ()),
        }
    }

    fn take_sweep_lock(&self) -> Result<Option<SweepLock>> {
        let now = self.clock.now();
        let expires_ms = now + self.settings.writer_ttl.as_millis() as u64;
        let record = LockRecord {
            holder: self.settings.device.clone(),
            expires_ms,
        };
        let framed = self
            .write_sealer()?
            .seal(SWEEP, &serde_json::to_vec(&record)?)?;
        let generation = match self.read(SWEEP) {
            Err(e) if e.is(Kind::NotFound) => match self.store.put_if_absent(SWEEP, &framed) {
                Ok(g) => g,
                Err(e) if e.is(Kind::Precondition) => return Ok(None),
                Err(e) => return Err(e),
            },
            Err(e) => return Err(e),
            Ok((plain, generation)) => {
                let held: LockRecord = serde_json::from_slice(&plain)?;
                if self.lock_live(&held) {
                    return Ok(None);
                }
                match self.store.put_if_match(SWEEP, &framed, &generation) {
                    Ok(g) => g,
                    Err(e) if e.is(Kind::Precondition) => return Ok(None),
                    Err(e) => return Err(e),
                }
            }
        };
        Ok(Some(SweepLock {
            generation,
            renewed_ms: now,
            expires_ms,
        }))
    }

    /// Renew the sweep lock when half its time is gone; `false` when it already
    /// expired or another collector took it over (so a writer may have entered).
    fn keep_sweep_lock(&self, lock: &mut SweepLock) -> Result<bool> {
        let now = self.clock.now();
        if now >= lock.expires_ms {
            return Ok(false);
        }
        let ttl = self.settings.writer_ttl.as_millis() as u64;
        if now < lock.renewed_ms + ttl / 2 {
            return Ok(true);
        }
        let expires_ms = now + ttl;
        let record = LockRecord {
            holder: self.settings.device.clone(),
            expires_ms,
        };
        let framed = self
            .write_sealer()?
            .seal(SWEEP, &serde_json::to_vec(&record)?)?;
        match self.store.put_if_match(SWEEP, &framed, &lock.generation) {
            Ok(g) => {
                lock.generation = g;
                lock.renewed_ms = now;
                lock.expires_ms = expires_ms;
                Ok(true)
            }
            Err(e) if e.is(Kind::Precondition) => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn ensure_sweep_lock(
        &self,
        lock: &mut Option<&mut SweepLock>,
        report: &mut GcReport,
    ) -> Result<bool> {
        let Some(lock) = lock.as_deref_mut() else {
            return Ok(true);
        };
        if self.keep_sweep_lock(lock)? {
            Ok(true)
        } else {
            report.deferred = Some("the sweep lock expired during collection; try again".into());
            Ok(false)
        }
    }

    /// Collect garbage, as the module says. `dry_run` takes no lock and
    /// changes nothing.
    pub fn gc(&self, dry_run: bool) -> Result<GcReport> {
        let mut report = GcReport {
            dry_run,
            ..GcReport::default()
        };
        let mut lock = match dry_run {
            true => None,
            false => match self.take_sweep_lock()? {
                Some(lock) => Some(lock),
                None => {
                    report.deferred = Some("another collector holds the sweep lock".into());
                    return Ok(report);
                }
            },
        };
        let result = self.collect(&mut report, dry_run, lock.as_mut());
        if let Some(lock) = lock {
            branchyard_support::best_effort(
                "delete the object if it is unchanged",
                self.store.delete_if_match(SWEEP, &lock.generation),
            );
        }
        result.map(|_| report)
    }

    fn collect(
        &self,
        report: &mut GcReport,
        dry_run: bool,
        mut sweep_lock: Option<&mut SweepLock>,
    ) -> Result<()> {
        let now = self.clock.now();
        // 1. Writers.
        let mut live_writers = 0;
        for entry in self.store.list("locks/writers/")? {
            let record: Option<LockRecord> = self
                .read(&entry.key)
                .ok()
                .and_then(|(plain, _)| serde_json::from_slice(&plain).ok());
            match record {
                Some(r) if self.lock_live(&r) => live_writers += 1,
                _ if !dry_run => {
                    branchyard_support::best_effort(
                        "delete the object if it is unchanged",
                        self.store.delete_if_match(&entry.key, &entry.generation),
                    );
                }
                _ => {}
            }
        }
        if live_writers > 0 {
            report.deferred = Some(format!(
                "{live_writers} writer(s) are uploading; try again when they finish"
            ));
            if !dry_run {
                return Ok(());
            }
        }
        // 2. Retention and holds.
        let sealer = self.sealer();
        let task_entries = self.store.list("tasks/")?;
        let holds: BTreeSet<String> = task_entries
            .iter()
            .filter(|e| e.key.ends_with("/hold"))
            .map(|e| e.key.trim_end_matches("/hold").to_owned())
            .collect();
        let mut manifests: Vec<Manifest> = Vec::new();
        for entry in task_entries.iter().filter(|e| e.key.ends_with("/manifest")) {
            let (plain, generation) = match self.read(&entry.key) {
                Ok(r) => r,
                Err(e) if e.is(Kind::NotFound) => continue,
                Err(e) => return Err(e),
            };
            let manifest = Manifest::decode(&plain)?;
            let dir = entry.key.trim_end_matches("/manifest");
            let held = holds.contains(dir);
            if held {
                report.held.push(manifest.task.clone());
            }
            let retention_ms = manifest
                .retention_days
                .map(|d| d as u64 * 86_400_000)
                .or_else(|| self.settings.retention.map(|r| r.as_millis() as u64));
            if let (false, Some(keep)) = (held, retention_ms) {
                if manifest.writer.at_ms + keep <= now {
                    if !dry_run {
                        if !self.ensure_sweep_lock(&mut sweep_lock, report)? {
                            return Ok(());
                        }
                        match self.store.delete_if_match(&entry.key, &generation) {
                            Ok(()) => {}
                            // Changed meanwhile: it is not idle.
                            Err(e) if e.is(Kind::Precondition) => {
                                manifests.push(manifest);
                                continue;
                            }
                            Err(e) => return Err(e),
                        }
                    }
                    report.expired_tasks.push(manifest.task.clone());
                    continue;
                }
            }
            manifests.push(manifest);
        }
        report.manifests = manifests.len();
        // 3. Mark.
        let mut referenced: BTreeSet<String> = BTreeSet::new();
        for manifest in &manifests {
            referenced.extend(manifest.object_keys());
            for index in &manifest.chunk_indexes {
                let data = self.read_content(
                    "index",
                    &crate::manifest::index_key(&index.name),
                    &index.name,
                )?;
                let list: ChunkIndex = serde_json::from_slice(&data)?;
                for hex in list.chunks.keys() {
                    let id = ChunkId::parse(hex)?;
                    referenced.insert(chunk_key(&sealer.name("chunk", &id.hash())));
                }
            }
        }
        report.referenced = referenced.len();
        let mut listing: Vec<Entry> = Vec::new();
        for prefix in CONTENT_PREFIXES {
            listing.extend(self.store.list(prefix)?);
        }
        // The collector holds the sweep lock, so it alone writes the marks.
        let old = match self.read(CANDIDATES) {
            Ok((plain, _)) => serde_json::from_slice::<Candidates>(&plain)?,
            Err(e) if e.is(Kind::NotFound) => Candidates::default(),
            Err(e) => return Err(e),
        };
        let grace = self.settings.grace.as_millis() as u64;
        let mut next = Candidates::default();
        let mut sweep: Vec<(String, Candidate)> = Vec::new();
        for entry in &listing {
            if referenced.contains(&entry.key) {
                continue;
            }
            report.unreferenced += 1;
            let candidate = match old.marks.get(&entry.key) {
                Some(c) if c.generation == entry.generation => c.clone(),
                _ => Candidate {
                    marked_ms: now,
                    generation: entry.generation.clone(),
                    size: entry.size,
                },
            };
            if candidate.marked_ms + grace <= now && report.deferred.is_none() {
                sweep.push((entry.key.clone(), candidate));
            } else {
                report.in_grace += 1;
                next.marks.insert(entry.key.clone(), candidate);
            }
        }
        // 4. Sweep.
        if !dry_run && !self.ensure_sweep_lock(&mut sweep_lock, report)? {
            return Ok(());
        }
        let mut freed = BTreeSet::new();
        for (key, candidate) in sweep {
            if dry_run {
                report.deleted.push(key.clone());
                report.bytes_freed += candidate.size;
                continue;
            }
            if !self.ensure_sweep_lock(&mut sweep_lock, report)? {
                return Ok(());
            }
            match self.store.delete_if_match(&key, &candidate.generation) {
                Ok(()) => {
                    report.bytes_freed += candidate.size;
                    report.deleted.push(key.clone());
                    freed.insert(key);
                }
                Err(e) if e.is(Kind::Precondition) => {}
                Err(e) => return Err(e),
            }
        }
        // 5. Marks and usage.
        report.usage = Usage {
            bytes: listing
                .iter()
                .filter(|e| !freed.contains(&e.key))
                .map(|e| e.size)
                .sum(),
            objects: (listing.len() - freed.len()) as u64,
            at_ms: now,
        };
        if !dry_run {
            if !self.ensure_sweep_lock(&mut sweep_lock, report)? {
                return Ok(());
            }
            self.write_framed(CANDIDATES, &serde_json::to_vec(&next)?)?;
            self.write_framed(USAGE, &serde_json::to_vec(&report.usage)?)?;
        }
        Ok(())
    }
}

/// Refuse a collection setting that would be unsafe.
pub fn check_grace(grace: std::time::Duration, writer_ttl: std::time::Duration) -> Result<()> {
    match grace >= writer_ttl {
        true => Ok(()),
        false => Err(Error::config(format!(
            "the grace period ({}s) must be at least a writer's mark ({}s)",
            grace.as_secs(),
            writer_ttl.as_secs()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use branchyard::services::Clock;

    use super::*;
    use crate::engine::{Options, Settings};
    use crate::manifest::{index_key, manifest_key, IndexEntry, Writer};
    use crate::pace::{ManualSleeper, RetryPolicy};
    use crate::seal::Encryption;
    use crate::store::memory::MemoryStore;
    use crate::store::{Generation, Object, ObjectStore};

    type OnSegments = Box<dyn Fn(&Arc<MemoryStore>, u64) + Send + Sync>;

    struct StallOnPrefix {
        inner: Arc<MemoryStore>,
        clock: Arc<AtomicU64>,
        advance_ms: u64,
        stalled: AtomicBool,
        on_segments: OnSegments,
    }

    impl ObjectStore for StallOnPrefix {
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
            if prefix == "segments/" && !self.stalled.swap(true, Ordering::SeqCst) {
                let now = self.clock.fetch_add(self.advance_ms, Ordering::SeqCst) + self.advance_ms;
                (self.on_segments)(&self.inner, now);
            }
            Ok(entries)
        }
        fn delete_if_match(&self, key: &str, generation: &str) -> Result<()> {
            self.inner.delete_if_match(key, generation)
        }
    }

    fn remote_for(
        store: Arc<dyn ObjectStore>,
        device: &str,
        clock_ms: u64,
    ) -> (Remote, Arc<AtomicU64>) {
        let (clock, atomic) = Clock::manual(clock_ms);
        let sleeper = Arc::new(ManualSleeper::new(atomic.clone()));
        let remote = Remote::open(
            store,
            Options {
                encryption: Encryption::None,
                settings: Settings {
                    device: device.into(),
                    writer_ttl: Duration::from_millis(100),
                    grace: Duration::from_millis(200),
                    skew: Duration::from_millis(20),
                    retry: RetryPolicy {
                        attempts: 1,
                        base: Duration::from_millis(1),
                        cap: Duration::from_millis(1),
                        seed: 1,
                    },
                    max_rounds: 1,
                    ..Settings::default()
                },
                clock,
                sleeper,
                ..Options::default()
            },
        )
        .unwrap();
        (remote, atomic)
    }

    #[test]
    fn gc_defers_when_sweep_lock_expires_mid_collection() {
        let base_ms = 1_000_000u64;
        let (clock, atomic) = Clock::manual(base_ms);
        let mem = Arc::new(MemoryStore::new().with_clock(clock));
        let (gc_setup, _) = remote_for(mem.clone(), "gc", base_ms);

        // Upload an unreferenced chunk and mark it at `base_ms`.
        let payload = b"reused-chunk";
        let (_, ckey, _) = gc_setup
            .write_content("chunk", chunk_key, payload, true)
            .unwrap();
        assert!(gc_setup.gc(false).unwrap().deleted.is_empty());

        // Advance past the grace period.
        atomic.fetch_add(250, Ordering::SeqCst);
        let t_gc = atomic.load(Ordering::SeqCst);

        // Stall GC past `writer_ttl + skew` during Step 3 while a concurrent writer
        // enters `begin_write`, reuses `ckey`, and commits a live manifest.
        let (stall_clock, stall_atomic) = Clock::manual(t_gc);
        let interceptor = Arc::new(StallOnPrefix {
            inner: mem.clone(),
            clock: stall_atomic.clone(),
            advance_ms: 150,
            stalled: AtomicBool::new(false),
            on_segments: Box::new(|inner, now| {
                let (writer, _) = remote_for(inner.clone(), "writer", now);
                let mark = writer.begin_write().unwrap();
                writer
                    .write_content("chunk", chunk_key, b"reused-chunk", true)
                    .unwrap();
                let mut chunks = BTreeMap::new();
                chunks.insert(ChunkId::of(b"reused-chunk").hex(), 12);
                let idx_bytes = serde_json::to_vec(&ChunkIndex { chunks }).unwrap();
                let (idx_name, _, idx_len) = writer
                    .write_content("index", index_key, &idx_bytes, false)
                    .unwrap();
                let mut m = Manifest::empty("t1", "writer", now);
                m.seq = 1;
                m.writer = Writer {
                    device: "writer".into(),
                    commit: "c1".into(),
                    at_ms: now,
                };
                m.chunk_indexes.push(IndexEntry {
                    name: idx_name,
                    chunks: 1,
                    bytes: idx_len,
                });
                let mkey = manifest_key("t1");
                let framed = writer.sealer().seal(&mkey, &m.encode().unwrap()).unwrap();
                writer.store().put_if_absent(&mkey, &framed).unwrap();
                writer.end_write(mark);
            }),
        });
        let gc_stalled = Remote::open(
            interceptor,
            Options {
                encryption: Encryption::None,
                settings: Settings {
                    device: "gc".into(),
                    writer_ttl: Duration::from_millis(100),
                    grace: Duration::from_millis(200),
                    skew: Duration::from_millis(20),
                    max_rounds: 1,
                    ..Settings::default()
                },
                clock: stall_clock,
                sleeper: Arc::new(ManualSleeper::new(stall_atomic)),
                ..Options::default()
            },
        )
        .unwrap();

        let report = gc_stalled.gc(false).unwrap();
        assert!(report.deferred.is_some(), "expected deferral: {report:?}");
        assert!(report.deleted.is_empty(), "must not delete: {report:?}");
        assert!(mem.stat(&ckey).unwrap().is_some(), "chunk must survive");
    }

    #[test]
    fn gc_renews_sweep_lock_past_half_ttl_and_completes() {
        let base_ms = 1_000_000u64;
        let (clock, atomic) = Clock::manual(base_ms);
        let mem = Arc::new(MemoryStore::new().with_clock(clock));
        let (gc_setup, _) = remote_for(mem.clone(), "gc", base_ms);

        let (_, ckey, _) = gc_setup
            .write_content("chunk", chunk_key, b"orphan-chunk", true)
            .unwrap();
        assert!(gc_setup.gc(false).unwrap().deleted.is_empty());

        atomic.fetch_add(250, Ordering::SeqCst);
        let t_gc = atomic.load(Ordering::SeqCst);
        let (stall_clock, stall_atomic) = Clock::manual(t_gc);
        // Advance 60ms (> writer_ttl / 2 = 50ms, < writer_ttl = 100ms): renewal succeeds.
        let interceptor = Arc::new(StallOnPrefix {
            inner: mem.clone(),
            clock: stall_atomic.clone(),
            advance_ms: 60,
            stalled: AtomicBool::new(false),
            on_segments: Box::new(|inner, now| {
                // Sweep lock was still live when GC started, and stays live after renewal.
                let (writer, _) = remote_for(inner.clone(), "writer", now);
                assert!(writer.begin_write().is_err());
            }),
        });
        let gc_renewed = Remote::open(
            interceptor,
            Options {
                encryption: Encryption::None,
                settings: Settings {
                    device: "gc".into(),
                    writer_ttl: Duration::from_millis(100),
                    grace: Duration::from_millis(200),
                    skew: Duration::from_millis(20),
                    max_rounds: 1,
                    ..Settings::default()
                },
                clock: stall_clock,
                sleeper: Arc::new(ManualSleeper::new(stall_atomic)),
                ..Options::default()
            },
        )
        .unwrap();

        let report = gc_renewed.gc(false).unwrap();
        assert!(report.deferred.is_none(), "{report:?}");
        assert_eq!(report.deleted, vec![ckey.clone()]);
        assert!(mem.stat(&ckey).unwrap().is_none());
    }
}

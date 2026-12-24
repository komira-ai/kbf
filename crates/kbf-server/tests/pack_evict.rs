//! `--pack-store-size-bytes` and the evictor of a frontend that keeps its blobs in packs: the
//! flag's parse and its refusals, and a round of the evictor over packs on an in-memory store
//! and an in-memory pack index, driven by the index's manual clock and observed through the
//! rendered metrics and the round counter, never by time.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bytes::Bytes;
use kbf_front::{PackSettings, Packs};
use kbf_objstore::{
    ByteRange, Capabilities, KeyPrefix, ListPage, ListToken, MemoryStore, ObjectKey, ObjectStore,
    ObjectStoreError, PageSize,
};
use kbf_pack::{PackKeys, WriterKind};
use kbf_pack_index::memory::MemoryPackIndex;
use kbf_pack_index::{BlobDigest, PackIndex};
use kbf_server::frontend::{self, EVICT_EVERY, EvictMetrics, FrontendFlags, PackEvictor};
use kbf_state::ManualClock;
use kbf_types::Digest;
use tokio::sync::Notify;

/// The flags of a frontend, parsed from `extra` after the flags every frontend needs.
fn parsed(extra: &[&str]) -> Result<FrontendFlags, clap::Error> {
    let mut argv = vec![
        "frontend",
        "--storage=http://127.0.0.1:1",
        "--listen=127.0.0.1:0",
        "--worker-listen=127.0.0.1:0",
        "--api-listen=127.0.0.1:0",
        "--state-store=postgres:///kbf?host=/run/postgresql",
    ];
    argv.extend_from_slice(extra);
    let matches = frontend::command().try_get_matches_from(argv)?;
    frontend::parse(&matches)
}

/// The flags that make a pack store.
const PACK_STORE: [&str; 4] = [
    "--pack-index",
    "--pack-store-endpoint=http://127.0.0.1:1",
    "--pack-store-bucket=kbf-fake",
    "--pack-store-credentials-file=/nonexistent/credentials.json",
];

/// Asserts that `--pack-store-size-bytes` with a pack store parses into the size in bytes.
#[test]
fn the_size_flag_parses_into_the_flags() {
    let mut extra = PACK_STORE.to_vec();
    extra.push("--pack-store-size-bytes=123456789012");
    let flags = parsed(&extra).expect("flags");
    assert_eq!(flags.pack_store_size, Some(123_456_789_012));
}

/// Asserts that a frontend given no `--pack-store-size-bytes` has no size, so nothing is evicted.
#[test]
fn left_out_the_size_is_none() {
    let flags = parsed(&PACK_STORE).expect("flags");
    assert_eq!(flags.pack_store_size, None);
}

/// Asserts that a size of 0 and a size that is not a number are refused by the flag's own
/// parser, with the flag named.
#[test]
fn a_zero_or_a_non_number_size_is_refused() {
    for bad in ["0", "many", "-5", ""] {
        let flag = format!("--pack-store-size-bytes={bad}");
        let mut extra = PACK_STORE.to_vec();
        extra.push(&flag);
        let error = parsed(&extra).expect_err(bad).to_string();
        assert!(error.contains("--pack-store-size-bytes"), "{bad}: {error}");
    }
}

/// Asserts that a size with no `--pack-store-endpoint` is refused, naming both flags: there is
/// no store for the size to bound.
#[test]
fn a_size_without_a_pack_store_is_refused() {
    let error = parsed(&["--pack-store-size-bytes=1000"])
        .expect_err("a size with no store")
        .to_string();
    assert!(error.contains("--pack-store-size-bytes"), "{error}");
    assert!(error.contains("--pack-store-endpoint"), "{error}");
}

/// A memory store that answers a create-only write 507 InsufficientStorage while it is armed,
/// as a SeaweedFS volume server with no room does, refuses every delete while told to, holds
/// the next delete once told to (saying so on `delete_held`, and going on once
/// `delete_released` is notified; the deletes after it are not held), and otherwise is a
/// memory store.
struct Roomy {
    inner: MemoryStore,
    full: AtomicBool,
    refuses_deletes: AtomicBool,
    holds_next_delete: AtomicBool,
    delete_held: Notify,
    delete_released: Notify,
}

impl ObjectStore for Roomy {
    fn capabilities(&self) -> Capabilities {
        self.inner.capabilities()
    }

    async fn put_new(
        &self,
        key: &ObjectKey,
        body: Bytes,
        retain_until: Option<std::time::SystemTime>,
    ) -> Result<(), ObjectStoreError> {
        if self.full.load(Ordering::SeqCst) {
            return Err(ObjectStoreError::Service {
                status: 507,
                code: "InsufficientStorage".to_owned(),
                message: "no room".to_owned(),
            });
        }
        self.inner.put_new(key, body, retain_until).await
    }

    async fn get_range(
        &self,
        key: &ObjectKey,
        range: ByteRange,
    ) -> Result<Bytes, ObjectStoreError> {
        self.inner.get_range(key, range).await
    }

    async fn delete(&self, key: &ObjectKey) -> Result<(), ObjectStoreError> {
        if self.holds_next_delete.swap(false, Ordering::SeqCst) {
            self.delete_held.notify_one();
            self.delete_released.notified().await;
        }
        if self.refuses_deletes.load(Ordering::SeqCst) {
            return Err(ObjectStoreError::Service {
                status: 403,
                code: "AccessDenied".to_owned(),
                message: "no deletes".to_owned(),
            });
        }
        self.inner.delete(key).await
    }

    async fn list(
        &self,
        prefix: &KeyPrefix,
        after: Option<&ListToken>,
        max_keys: PageSize,
    ) -> Result<ListPage, ObjectStoreError> {
        self.inner.list(prefix, after, max_keys).await
    }
}

/// Packs over a store and an index on a manual clock, and the evictor over them.
struct Rig {
    packs: Packs,
    store: Arc<Roomy>,
    index: Arc<MemoryPackIndex>,
    clock: Arc<ManualClock>,
    leader: Arc<AtomicBool>,
}

impl Rig {
    fn new() -> Self {
        let store = Arc::new(Roomy {
            inner: MemoryStore::new(Capabilities {
                conditional_put: true,
                object_lock: false,
            }),
            full: AtomicBool::new(false),
            refuses_deletes: AtomicBool::new(false),
            holds_next_delete: AtomicBool::new(false),
            delete_held: Notify::new(),
            delete_released: Notify::new(),
        });
        let clock = Arc::new(ManualClock::default());
        let index = Arc::new(MemoryPackIndex::new(Arc::clone(&clock) as _));
        let dynamic: Arc<dyn PackIndex> = Arc::clone(&index) as Arc<dyn PackIndex>;
        let keys = PackKeys::new(WriterKind::Frontend, "fe1", "boot1").expect("keys");
        let packs =
            Packs::new(Arc::clone(&store), dynamic, keys, PackSettings::default()).expect("packs");
        Self {
            packs,
            store,
            index,
            clock,
            leader: Arc::new(AtomicBool::new(true)),
        }
    }

    /// Stores one blob of `len` bytes, every byte `fill`, in a pack of its own.
    async fn put(&self, fill: u8, len: usize) -> Digest {
        let bytes = Bytes::from(vec![fill; len]);
        let digest = kbf_segments::sha256(&bytes);
        self.packs
            .put(vec![(digest, bytes)])
            .await
            .expect("a stored blob");
        digest
    }

    /// The bytes kbf holds, as the index counts them.
    fn held(&self) -> u64 {
        self.index.held().expect("held").bytes
    }

    /// The number of objects the store holds.
    async fn objects(&self) -> usize {
        let prefix = KeyPrefix::new("cas/").expect("a prefix");
        let page = self
            .store
            .list(&prefix, None, PageSize::MAX)
            .await
            .expect("list");
        page.objects.len()
    }

    /// Whether the index has no row of `digest`.
    fn forgotten(&self, digest: &Digest) -> bool {
        let asked = [BlobDigest {
            hash: digest.hash,
            size: digest.size_bytes,
        }];
        self.index.find_missing(&asked).expect("find_missing") == asked
    }

    /// The evictor over these packs for a store of `size` bytes, started; it leads while
    /// `self.leader` is true.
    fn start(&self, size: u64) -> Started {
        let leader = Arc::clone(&self.leader);
        let evictor = PackEvictor::new(
            self.packs.clone(),
            size,
            Box::new(move || leader.load(Ordering::SeqCst)),
        );
        let metrics = evictor.metrics();
        let rounds = metrics.rounds();
        let task = tokio::spawn(evictor.run());
        Started {
            metrics,
            rounds,
            task,
        }
    }
}

/// A running evictor.
struct Started {
    metrics: Arc<EvictMetrics>,
    rounds: tokio::sync::watch::Receiver<u64>,
    task: tokio::task::JoinHandle<()>,
}

impl Started {
    /// Waits, by the round counter and not by time, until `n` rounds have finished.
    async fn rounds(&mut self, n: u64) {
        self.rounds
            .wait_for(|done| *done >= n)
            .await
            .expect("the evictor runs");
    }

    /// The rendered metrics.
    fn render(&self) -> String {
        let mut out = String::new();
        self.metrics.render(&mut out);
        out
    }
}

impl Drop for Started {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// The value of the sample `name` (a family with no labels) in `out`.
fn value(out: &str, name: &str) -> u64 {
    let prefix = format!("{name} ");
    let line = out
        .lines()
        .find(|line| line.starts_with(&prefix))
        .unwrap_or_else(|| panic!("no {name} in\n{out}"));
    line[prefix.len()..].trim().parse().expect("a number")
}

/// The families the evictor renders, with their types.
const FAMILIES: [(&str, &str); 6] = [
    ("kbf_pack_store_used_bytes", "gauge"),
    ("kbf_pack_store_size_bytes", "gauge"),
    ("kbf_pack_evicted_objects_total", "counter"),
    ("kbf_pack_evicted_bytes_total", "counter"),
    ("kbf_pack_evict_short_bytes", "gauge"),
    ("kbf_pack_evict_failures_total", "counter"),
];

/// Asserts that the evictor renders every family with a HELP and a TYPE line, before and after
/// its first round, and that after a round of a leader under no pressure the size is the flag's
/// and the used bytes are the bytes the index holds, with nothing evicted.
#[tokio::test]
async fn a_round_renders_the_families_and_what_is_held() {
    let rig = Rig::new();
    rig.put(1, 700).await;
    rig.put(2, 900).await;
    let held = rig.held();
    assert!(held >= 1600, "{held}");
    let mut started = rig.start(held * 10);
    started.rounds(1).await;
    let out = started.render();
    for (family, kind) in FAMILIES {
        assert!(
            out.contains(&format!("# HELP {family} ")),
            "{family}\n{out}"
        );
        assert!(
            out.contains(&format!("# TYPE {family} {kind}\n")),
            "{family}\n{out}"
        );
    }
    assert_eq!(value(&out, "kbf_pack_store_size_bytes"), held * 10);
    assert_eq!(value(&out, "kbf_pack_store_used_bytes"), held);
    assert_eq!(value(&out, "kbf_pack_evicted_objects_total"), 0);
    assert_eq!(value(&out, "kbf_pack_evicted_bytes_total"), 0);
    assert_eq!(value(&out, "kbf_pack_evict_short_bytes"), 0);
    assert_eq!(value(&out, "kbf_pack_evict_failures_total"), 0);
    assert_eq!(rig.objects().await, 2);
}

/// Asserts that a frontend that is not the leader renders used 0, evicts nothing and keeps every
/// object and row, though the store is full and every pack is cold.
#[tokio::test]
async fn a_follower_measures_and_evicts_nothing() {
    let rig = Rig::new();
    let first = rig.put(1, 700).await;
    rig.clock.advance(Duration::from_secs(3 * 3600));
    rig.put(2, 900).await;
    rig.clock.advance(Duration::from_secs(3 * 3600));
    rig.leader.store(false, Ordering::SeqCst);
    let held = rig.held();
    let mut started = rig.start(held);
    started.rounds(1).await;
    let out = started.render();
    assert_eq!(value(&out, "kbf_pack_store_size_bytes"), held);
    assert_eq!(value(&out, "kbf_pack_store_used_bytes"), 0);
    assert_eq!(value(&out, "kbf_pack_evicted_objects_total"), 0);
    assert_eq!(rig.held(), held);
    assert_eq!(rig.objects().await, 2);
    assert!(!rig.forgotten(&first));
}

/// A rig holding a cold pack of 3000 bytes of blob and then packs used now, of which the bytes
/// held are a multiple of 9 so that `size * 90 == held * 100` has a whole `size`; with that size.
async fn at_the_boundary() -> (Rig, Digest, u64) {
    let rig = Rig::new();
    let cold = rig.put(1, 3000).await;
    rig.clock.advance(Duration::from_secs(51 * 60));
    for len in 10..400 {
        rig.put(2, len).await;
        let held = rig.held();
        if held.is_multiple_of(9) {
            return (rig, cold, held / 9 * 10);
        }
    }
    panic!("no number of packs makes the bytes held a multiple of 9");
}

/// Asserts that a store held at exactly 90% is evicted from: the cold pack (not used for 51
/// minutes) is forgotten and its object deleted, a pack used since is kept, and the metrics
/// count the object and its bytes.
#[tokio::test]
async fn held_exactly_ninety_percent_is_evicted() {
    let (rig, cold, size) = at_the_boundary().await;
    let held = rig.held();
    assert_eq!(held * 100, size * 90);
    let packs = rig.objects().await;
    let mut started = rig.start(size);
    started.rounds(1).await;
    let out = started.render();
    assert_eq!(value(&out, "kbf_pack_evicted_objects_total"), 1);
    let bytes = value(&out, "kbf_pack_evicted_bytes_total");
    assert_eq!(rig.held(), held - bytes);
    assert!(rig.held() * 100 <= size * 80);
    assert_eq!(value(&out, "kbf_pack_evict_short_bytes"), 0);
    assert_eq!(rig.objects().await, packs - 1);
    assert!(rig.forgotten(&cold));
}

/// Asserts that a store held just under 90% (one byte more of size) is not evicted from: the
/// round measures and keeps every pack.
#[tokio::test]
async fn held_just_under_ninety_percent_is_kept() {
    let (rig, cold, size) = at_the_boundary().await;
    let held = rig.held();
    let packs = rig.objects().await;
    let mut started = rig.start(size + 1);
    started.rounds(1).await;
    let out = started.render();
    assert_eq!(value(&out, "kbf_pack_store_used_bytes"), held);
    assert_eq!(value(&out, "kbf_pack_evicted_objects_total"), 0);
    assert_eq!(rig.held(), held);
    assert_eq!(rig.objects().await, packs);
    assert!(!rig.forgotten(&cold));
}

/// Asserts that a store over its size whose every pack was used within the last 51 minutes
/// loses none: nothing is evicted, the bytes that could not be freed are the shortfall, and a
/// blob of such a pack is still found.
#[tokio::test]
async fn packs_used_within_fifty_one_minutes_are_spared() {
    let rig = Rig::new();
    let digest = rig.put(1, 3000).await;
    rig.clock.advance(Duration::from_secs(49 * 60));
    rig.put(2, 3000).await;
    let held = rig.held();
    let mut started = rig.start(held / 2);
    started.rounds(1).await;
    let out = started.render();
    assert_eq!(value(&out, "kbf_pack_evicted_objects_total"), 0);
    assert!(value(&out, "kbf_pack_evict_short_bytes") > 0, "{out}");
    assert_eq!(rig.held(), held);
    assert!(!rig.forgotten(&digest));
}

/// Asserts that a blob whose pack was evicted can be uploaded again: the index lists it as
/// missing after the round, and stores it anew into a pack the index then holds.
#[tokio::test]
async fn an_evicted_blob_is_uploaded_again() {
    let (rig, cold, size) = at_the_boundary().await;
    let mut started = rig.start(size);
    started.rounds(1).await;
    assert!(rig.forgotten(&cold));
    let again = rig.put(1, 3000).await;
    assert_eq!(again, cold);
    assert!(!rig.forgotten(&cold));
}

/// Asserts that a write the store refuses for want of room (a 507) is that write's failure,
/// counted once in the store's refusals, and that it wakes a round at once: a follower's first
/// round evicts nothing from a full store; once it leads, the refusal wakes a second round, which
/// evicts the cold pack, before the paused runtime clock has reached the interval of the rounds,
/// so no timer started it.
#[tokio::test(start_paused = true)]
async fn a_write_refused_for_want_of_room_wakes_a_round() {
    let rig = Rig::new();
    let cold = rig.put(1, 700).await;
    rig.clock.advance(Duration::from_secs(3 * 3600));
    rig.put(2, 300).await;
    rig.leader.store(false, Ordering::SeqCst);
    let mut started = rig.start(rig.held());
    started.rounds(1).await;
    let first = tokio::time::Instant::now();
    assert_eq!(
        value(&started.render(), "kbf_pack_evicted_objects_total"),
        0
    );
    assert_eq!(rig.packs.store_waits().refused_full(), 0);
    rig.leader.store(true, Ordering::SeqCst);
    rig.store.full.store(true, Ordering::SeqCst);
    let bytes = Bytes::from_static(b"refused for want of room");
    let digest = kbf_segments::sha256(&bytes);

    let refused = rig.packs.put(vec![(digest, bytes)]).await;
    started.rounds(2).await;

    assert!(refused.is_err());
    assert_eq!(rig.packs.store_waits().refused_full(), 1);
    assert!(
        tokio::time::Instant::now() < first + EVICT_EVERY,
        "the second round waited for the timer, not the refusal"
    );
    assert_eq!(
        value(&started.render(), "kbf_pack_evicted_objects_total"),
        1
    );
    assert!(rig.forgotten(&cold));
}

/// Asserts that a refusal for want of room that comes while a round runs is not lost: the first
/// round is held in the delete of the cold pack (the next delete alone is held, so the delete
/// of the refused write's own key goes on), a write is refused meanwhile (no round is waiting
/// for the refusal then), and once the delete goes on and the first round ends a second
/// round follows at once, before the paused runtime clock has reached the interval of the
/// rounds, so no timer started it.
#[tokio::test(start_paused = true)]
async fn a_refusal_during_a_round_wakes_the_next_round() {
    let rig = Rig::new();
    rig.put(1, 700).await;
    rig.clock.advance(Duration::from_secs(3 * 3600));
    rig.put(2, 300).await;
    rig.store.holds_next_delete.store(true, Ordering::SeqCst);
    let mut started = rig.start(rig.held());
    rig.store.delete_held.notified().await;
    let during = tokio::time::Instant::now();
    rig.store.full.store(true, Ordering::SeqCst);
    let bytes = Bytes::from_static(b"refused for want of room");
    let digest = kbf_segments::sha256(&bytes);

    let refused = rig.packs.put(vec![(digest, bytes)]).await;
    assert!(refused.is_err());
    assert_eq!(rig.packs.store_waits().refused_full(), 1);
    assert_eq!(
        *started.rounds.borrow(),
        0,
        "the first round ended while its delete was held"
    );
    rig.store.delete_released.notify_one();
    started.rounds(2).await;

    assert!(
        tokio::time::Instant::now() < during + EVICT_EVERY,
        "the round after a refusal made during a round waited for the timer"
    );
    assert_eq!(
        value(&started.render(), "kbf_pack_evicted_objects_total"),
        1
    );
}

/// Asserts that a round that fails is counted and the evictor goes on: with every delete
/// refused, the first round forgets the cold pack and fails on its delete, so it counts one
/// failure, evicts nothing, and still advances the round counter; the next round, with deletes
/// answered, finishes that delete, fails nothing more and measures what is held.
#[tokio::test(start_paused = true)]
async fn a_failed_round_is_counted_and_the_next_round_runs() {
    let rig = Rig::new();
    let cold = rig.put(1, 700).await;
    rig.clock.advance(Duration::from_secs(3 * 3600));
    rig.put(2, 300).await;
    let packs = rig.objects().await;
    rig.store.refuses_deletes.store(true, Ordering::SeqCst);
    let mut started = rig.start(rig.held());

    started.rounds(1).await;
    let out = started.render();
    rig.store.refuses_deletes.store(false, Ordering::SeqCst);

    assert_eq!(value(&out, "kbf_pack_evict_failures_total"), 1);
    assert_eq!(value(&out, "kbf_pack_evicted_objects_total"), 0);
    assert!(rig.forgotten(&cold));
    assert_eq!(
        rig.objects().await,
        packs,
        "the cold pack's object was deleted though the store refused the delete"
    );
    started.rounds(2).await;
    let out = started.render();
    assert_eq!(value(&out, "kbf_pack_evict_failures_total"), 1);
    assert_eq!(rig.objects().await, packs - 1);
    assert_eq!(value(&out, "kbf_pack_store_used_bytes"), rig.held());
}

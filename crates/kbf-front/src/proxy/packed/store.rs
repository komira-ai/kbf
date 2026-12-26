//! [`Packs`]: the packs of one frontend over one object store and one pack index.
//!
//! Everything that is a decision lives in [`Packs`], which is not generic: what the index
//! lacks, how a failure is answered, what is counted and logged. [`PackStore`] is the part
//! that depends on the object store's type, and it only hands calls to `kbf-pack`.

use std::fmt;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use futures::future::BoxFuture;
use kbf_objstore::{
    BodyStream, ByteRange, ContentBoundPut, ObjectKey, ObjectStore, ObjectStoreError,
};
use kbf_pack::{
    Blob, FRONTEND_PACK_BYTES, Fetch, Loss, LossGuard, PackError, PackKeys, Packed, Packer,
    PackerConfig, ReadCache, ReadError, ReadTimes, Reader, ReaderConfig, check_create_only,
    is_unreadable,
};
use kbf_pack_index::{BlobDigest, Location, MAX_BATCH, PackIndex, PackIndexError};
use kbf_types::{Digest, DigestFunction};
use tonic::Status;

use super::large::is_absent;
use super::metrics::PackMetrics;
use super::room::{Budget, DEFAULT_INFLIGHT_BYTES, Room};
use super::unreadable::Unreadable;
use super::uploaded::maybe_directories;
use super::verifying::VerifyingKeys;
use crate::cache::is_empty_blob;
use crate::known_dirs::KnownDirs;
use crate::large_backfill::LargeStore;
use crate::start_retry::{Ended, StartRetry, retriable};
use crate::store_retry::RetryPolicy;
use crate::store_wait::{Backoff, StoreWaits};
use crate::store_writes::{STORE_WRITES, StoreWrites, TREE_WRITES};

/// The largest blob a frontend puts in a pack or serves from one by default: 64 MiB, the
/// most it holds in memory to hash a blob before the first byte of it is sent.
pub const MAX_PACKED_BLOB_BYTES: u64 = 64 << 20;

/// How long an upload into packs may go without a byte of its body arriving, by default.
pub const DEFAULT_UPLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// The longest idle timeout [`Packs`] keeps: a day. A longer one is taken as a day, so that the
/// deadline of an upload (the time now and the timeout) never overflows the clock.
pub const MAX_UPLOAD_IDLE_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

/// How a frontend cuts its packs, how much it takes in at once and what it keeps of what it
/// read.
#[derive(Clone)]
pub struct PackSettings {
    /// The length at which a pack of client uploads is closed.
    pub pack_bytes: u64,
    /// The largest blob that is packed or served from a pack ([`Packs::max_blob_bytes`]).
    pub max_blob_bytes: u64,
    /// The bytes that the uploads into packs may hold in flight together: each takes the size
    /// of its blob before it reads a byte, and an upload that finds the rest spent waits.
    /// Reads are not counted. An upload of a blob larger than this is refused. At most
    /// `u32::MAX`.
    pub inflight_bytes: u32,
    /// How long a ByteStream upload may go without a byte of its body arriving before it is
    /// ended DEADLINE_EXCEEDED and gives its bytes back. Only bytes count as progress: a
    /// slow upload that keeps sending is never cut. At most [`MAX_UPLOAD_IDLE_TIMEOUT`].
    pub upload_idle_timeout: Duration,
    /// The blobs read from packs are kept here, when there is a cache.
    pub cache: Option<Arc<ReadCache>>,
    /// The most writes at the store at once, of every writer through the packs together but for
    /// an action tree's manifests, roots and lists, which have slots of their own
    /// (`crate::store_writes`): a write past it waits for one to end. A write whose body is in
    /// hand waits for its retries ([`PackSettings::store_retry`]) holding its slot.
    pub store_writes: NonZeroUsize,
    /// How every call to the store through the packs is retried (`crate::store_retry`).
    pub store_retry: RetryPolicy,
    /// How long an Execute's walk of its input tree over the packs may take before it is
    /// answered UNAVAILABLE, the reads it has in flight dropped ([`INPUT_WALK`] by default).
    pub input_walk: Duration,
}

/// The default of [`PackSettings::input_walk`]: the default budget of one call to the store
/// ([`RetryPolicy::DEFAULT`]), so a walk whose reads ride out a restart ends, and one whose store
/// stays down is answered within the budget of a single read, under the 150 s a frontend's
/// listener waits on a connection that moves no byte.
pub const INPUT_WALK: Duration = RetryPolicy::DEFAULT.budget;

impl Default for PackSettings {
    fn default() -> Self {
        Self {
            pack_bytes: FRONTEND_PACK_BYTES,
            max_blob_bytes: MAX_PACKED_BLOB_BYTES,
            inflight_bytes: DEFAULT_INFLIGHT_BYTES,
            upload_idle_timeout: DEFAULT_UPLOAD_IDLE_TIMEOUT,
            cache: None,
            store_writes: STORE_WRITES,
            store_retry: RetryPolicy::DEFAULT,
            input_walk: INPUT_WALK,
        }
    }
}

/// What [`Packs`] needs of an object store: the calls of `kbf-pack` over it. Nothing here
/// decides anything.
pub trait PackStore: Send + Sync {
    /// Packs `blobs` and records the packs (the write rule: stored, then recorded).
    fn pack(&self, blobs: Vec<Blob>) -> BoxFuture<'_, Result<Packed, PackError>>;

    /// Reads `digests` through the index and the packs, one [`Fetch`] each, with how long the
    /// index lookups and the ranged reads took ([`Reader::read_timed`]).
    fn read<'a>(
        &'a self,
        digests: &'a [BlobDigest],
    ) -> BoxFuture<'a, Result<(Vec<Fetch>, ReadTimes), ReadError>>;

    /// Checks that the store refuses to replace an object.
    fn check_create_only(&self) -> BoxFuture<'_, Result<(), PackError>>;

    /// The bytes of `range` of the object `key` that the store has, as the store answers.
    fn read_range<'a>(
        &'a self,
        key: &'a ObjectKey,
        range: ByteRange,
    ) -> BoxFuture<'a, Result<Bytes, ObjectStoreError>>;

    /// The length of the object `key`, or `None` if the store has none ([`ObjectStore::len`]).
    fn len<'a>(
        &'a self,
        key: &'a ObjectKey,
    ) -> BoxFuture<'a, Result<Option<u64>, ObjectStoreError>>;

    /// Writes the object `key` of exactly `len` bytes from `body` as it is sent
    /// ([`ObjectStore::put_stream`]): create-only, and an `Err` piece or a body of another length
    /// leaves nothing under `key`.
    fn put_stream<'a>(
        &'a self,
        key: &'a ObjectKey,
        len: u64,
        body: BodyStream,
    ) -> BoxFuture<'a, Result<(), ObjectStoreError>>;

    /// Writes the object `key`, whose SHA-256 is `sha256`, of exactly `len` bytes from `body` as
    /// it is sent, and repairs a damaged object under the key
    /// ([`ObjectStore::put_stream_content_bound`]): the store is given the digest and refuses a
    /// body that is not it, a write cut short among them, and an object of another length under
    /// the key is replaced where the store can replace one.
    fn put_stream_content_bound<'a>(
        &'a self,
        key: &'a ObjectKey,
        len: u64,
        body: BodyStream,
        sha256: [u8; 32],
    ) -> BoxFuture<'a, Result<ContentBoundPut, ObjectStoreError>>;

    /// Deletes the object `key`; an absent key is success ([`ObjectStore::delete`]).
    fn delete<'a>(&'a self, key: &'a ObjectKey) -> BoxFuture<'a, Result<(), ObjectStoreError>>;
}

/// A packer and a reader over one store.
struct Over<S: ObjectStore> {
    store: Arc<S>,
    keys: PackKeys,
    packer: Packer<S>,
    reader: Reader<S>,
}

impl<S: ObjectStore> PackStore for Over<S> {
    fn pack(&self, blobs: Vec<Blob>) -> BoxFuture<'_, Result<Packed, PackError>> {
        Box::pin(self.packer.pack(blobs))
    }

    fn read<'a>(
        &'a self,
        digests: &'a [BlobDigest],
    ) -> BoxFuture<'a, Result<(Vec<Fetch>, ReadTimes), ReadError>> {
        Box::pin(self.reader.read_timed(digests))
    }

    fn check_create_only(&self) -> BoxFuture<'_, Result<(), PackError>> {
        Box::pin(check_create_only(&*self.store, &self.keys))
    }

    fn read_range<'a>(
        &'a self,
        key: &'a ObjectKey,
        range: ByteRange,
    ) -> BoxFuture<'a, Result<Bytes, ObjectStoreError>> {
        Box::pin(self.store.get_range(key, range))
    }

    fn len<'a>(
        &'a self,
        key: &'a ObjectKey,
    ) -> BoxFuture<'a, Result<Option<u64>, ObjectStoreError>> {
        Box::pin(self.store.len(key))
    }

    fn put_stream<'a>(
        &'a self,
        key: &'a ObjectKey,
        len: u64,
        body: BodyStream,
    ) -> BoxFuture<'a, Result<(), ObjectStoreError>> {
        Box::pin(self.store.put_stream(key, len, body))
    }

    fn put_stream_content_bound<'a>(
        &'a self,
        key: &'a ObjectKey,
        len: u64,
        body: BodyStream,
        sha256: [u8; 32],
    ) -> BoxFuture<'a, Result<ContentBoundPut, ObjectStoreError>> {
        Box::pin(self.store.put_stream_content_bound(key, len, body, sha256))
    }

    fn delete<'a>(&'a self, key: &'a ObjectKey) -> BoxFuture<'a, Result<(), ObjectStoreError>> {
        Box::pin(self.store.delete(key))
    }
}

/// The clock that dates a task key's age.
pub type Clock = Arc<dyn Fn() -> SystemTime + Send + Sync>;

/// The frontend's packs. Cheap to clone; every clone is the same packs.
#[derive(Clone)]
pub struct Packs {
    pub(super) store: Arc<dyn PackStore>,
    pub(super) index: Arc<dyn PackIndex>,
    max_blob_bytes: u64,
    upload_idle_timeout: Duration,
    budget: Budget,
    pub(super) metrics: Arc<PackMetrics>,
    /// What the packs' object store has been asked ([`Packs::with_store_metrics`]).
    store_metrics: Arc<crate::store_metrics::StoreMetrics>,
    /// The retries of every call to the store ([`crate::store_wait`]).
    waits: Arc<StoreWaits>,
    /// [`PackSettings::store_retry`].
    store_retry: RetryPolicy,
    /// [`PackSettings::input_walk`].
    input_walk: Duration,
    pub(super) verifying: Arc<VerifyingKeys>,
    clock: Clock,
    /// When a pack a read found absent is taken for lost: shared by the reader of the blobs,
    /// the reads of large blobs, an action tree's check and a job's report of an absent object.
    pub(super) loss: Arc<LossGuard>,
    /// The blobs a read found the pack of without their bytes, which FindMissingBlobs lists
    /// and an upload packs again (`super::unreadable`).
    pub(super) unreadable: Arc<Unreadable>,
    /// The writer the packs are recorded under, which a large object is recorded under too.
    pub(super) writer: String,
    /// [`PackSettings::store_writes`].
    store_writes: NonZeroUsize,
    /// What the input walks over these packs know of Directories, the ones uploaded through
    /// them included ([`Packs::known_dirs`]).
    pub(super) known: Arc<KnownDirs>,
    /// The build nodes asked for each L2 sidecar the packs' sidecars write
    /// ([`Packs::with_sidecar_warm`]); none, none is asked.
    sidecar_warm: Option<Arc<crate::action_tree::SidecarWarm>>,
    /// Whether the tree lists stored through the packs are recorded ([`Packs::hold_trees`]).
    pub(super) holds_trees: Arc<std::sync::atomic::AtomicBool>,
}

impl fmt::Debug for Packs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Packs")
            .field("max_blob_bytes", &self.max_blob_bytes)
            .finish_non_exhaustive()
    }
}

impl Packs {
    /// Packs written to `store` under `keys` and recorded in `index`, as `settings` say. Every
    /// write to `store` through them, by any caller, takes one of
    /// [`PackSettings::store_writes`] slots, but for the writes of an action tree's manifests,
    /// root and list, which take one of the tree writes' own slots (`crate::store_writes`).
    ///
    /// # Errors
    /// [`PackError::NotCreateOnly`] when the store does not claim create-only writes. Call
    /// [`Packs::check_create_only`] at startup to check the claim.
    pub fn new<S: ObjectStore>(
        store: Arc<S>,
        index: Arc<dyn PackIndex>,
        keys: PackKeys,
        settings: PackSettings,
    ) -> Result<Self, PackError> {
        let config = PackerConfig {
            pack_bytes: settings.pack_bytes,
            ..PackerConfig::default()
        };
        let writer = keys.writer();
        let waits = Arc::<StoreWaits>::default();
        let backoff = Backoff::new(settings.store_retry, Arc::clone(&waits));
        let store = Arc::new(StoreWrites::new(
            store,
            settings.store_writes,
            TREE_WRITES,
            backoff,
        ));
        let packer = Packer::new(store.clone(), index.clone(), keys.clone(), config)?;
        let loss = Arc::<LossGuard>::default();
        let reader = Reader::new(
            Arc::clone(&store),
            Arc::clone(&index),
            settings.cache,
            ReaderConfig::default(),
        )
        .with_loss_guard(Arc::clone(&loss));
        let over = Over {
            store,
            keys,
            packer,
            reader,
        };
        let metrics = Arc::<PackMetrics>::default();
        Ok(Self {
            store: Arc::new(over),
            index,
            max_blob_bytes: settings.max_blob_bytes,
            upload_idle_timeout: settings.upload_idle_timeout.min(MAX_UPLOAD_IDLE_TIMEOUT),
            budget: Budget::new(settings.inflight_bytes, Arc::clone(&metrics)),
            metrics,
            store_metrics: Arc::new(crate::store_metrics::StoreMetrics::packs()),
            waits,
            store_retry: settings.store_retry,
            input_walk: settings.input_walk,
            verifying: Arc::default(),
            clock: Arc::new(SystemTime::now),
            loss,
            unreadable: Arc::default(),
            writer,
            store_writes: settings.store_writes,
            known: Arc::default(),
            sidecar_warm: None,
            holds_trees: Arc::default(),
        })
    }

    /// These packs rendering `metrics` as the packs' store's families (`kbf_pack_store_*`).
    /// Give the store the packs are made over the same handle through
    /// [`Counted`](crate::store_metrics::Counted); packs whose store is not counted render
    /// the families with zeros.
    #[must_use]
    pub fn with_store_metrics(mut self, metrics: Arc<crate::store_metrics::StoreMetrics>) -> Self {
        self.store_metrics = metrics;
        self
    }

    /// These packs, whose sidecars ([`Packs::sidecars`]) ask the build nodes of `warm` for each
    /// L2 sidecar they write, and whose metrics render the warm's counts.
    #[must_use]
    pub fn with_sidecar_warm(mut self, warm: crate::action_tree::SidecarWarm) -> Self {
        self.sidecar_warm = Some(Arc::new(warm));
        self
    }

    /// These packs judging the age of a task key by `clock` (the wall clock unless told); and the
    /// packs' [`LossGuard`], which every clone of these packs shares, timing the absences of a
    /// pack by it from then on.
    #[must_use]
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.loss.set_clock(Arc::clone(&clock));
        self.clock = clock;
        self
    }

    /// The time these packs judge the age of a task key by.
    #[must_use]
    pub fn now(&self) -> SystemTime {
        (self.clock)()
    }

    /// The task pack keys an ingest through these packs is verifying now: the janitor of
    /// `cas/b/` never deletes one. Shared by every clone.
    #[must_use]
    pub fn verifying_keys(&self) -> Arc<VerifyingKeys> {
        Arc::clone(&self.verifying)
    }

    /// The largest blob, in bytes, that is packed or served from a pack. A larger one is
    /// stored on and read from the storage nodes, as when there are no packs.
    #[must_use]
    pub fn max_blob_bytes(&self) -> u64 {
        self.max_blob_bytes
    }

    /// The bytes that uploads into packs may hold in flight together
    /// ([`PackSettings::inflight_bytes`]).
    #[must_use]
    pub fn inflight_bytes(&self) -> u32 {
        self.budget.cap()
    }

    /// The most writes at the store at once ([`PackSettings::store_writes`]).
    #[must_use]
    pub fn store_writes(&self) -> NonZeroUsize {
        self.store_writes
    }

    /// How long a ByteStream upload may go without a byte of its body arriving
    /// ([`PackSettings::upload_idle_timeout`]).
    #[must_use]
    pub fn upload_idle_timeout(&self) -> Duration {
        self.upload_idle_timeout
    }

    /// `bytes` of the room that uploads share ([`PackSettings::inflight_bytes`]), waiting for
    /// the uploads ahead to give enough back. The room is given back when it is dropped.
    ///
    /// # Errors
    /// RESOURCE_EXHAUSTED when `bytes` is over all of the room.
    pub(in crate::proxy) async fn reserve(&self, bytes: u64) -> Result<Room, Status> {
        self.budget.reserve(bytes).await
    }

    /// What these packs have counted.
    #[must_use]
    pub fn metrics(&self) -> &PackMetrics {
        &self.metrics
    }

    /// Appends the pack families to `out` in the Prometheus text format.
    pub fn render_metrics(&self, out: &mut String) {
        self.metrics.render(out);
        self.render_unreadable(out);
        super::metrics::render_queue(self.index.queue_stats(), out);
        self.metrics.l2.render(out);
        if let Some(warm) = &self.sidecar_warm {
            warm.render(out);
        }
        self.store_metrics.render(out);
        self.waits.render(out);
        self.waits.render_full(out);
    }

    /// The retries of these packs' calls to their store. Another caller of the same store (an
    /// action tree's writes, the janitor) records its own retries here too, so that the scrape
    /// counts every retry of the store once, and a store one caller found down is down for all.
    #[must_use]
    pub fn store_waits(&self) -> Arc<StoreWaits> {
        Arc::clone(&self.waits)
    }

    /// How these packs' calls to their store are retried ([`PackSettings::store_retry`]): the
    /// policy another caller of the same store takes too.
    #[must_use]
    pub const fn store_retry(&self) -> RetryPolicy {
        self.store_retry
    }

    /// How long an Execute's walk of its input tree over these packs may take
    /// ([`PackSettings::input_walk`]).
    #[must_use]
    pub const fn input_walk(&self) -> Duration {
        self.input_walk
    }

    /// Appends the pack families of `packs`, if a frontend has them, to `out`; without packs
    /// it appends nothing. A frontend's scrape calls this rather than matching the option
    /// itself, so that the choice is one branch of one function.
    pub fn render_metrics_of(packs: Option<&Packs>, out: &mut String) {
        if let Some(packs) = packs {
            packs.render_metrics(out);
        }
    }

    /// The writer of the L2 sidecars of tree lists over these packs: their cells are recorded
    /// in these packs' index and the sidecars written to their store, counted in their metrics,
    /// and a list left with none is filled in turn, up to
    /// [`FILL_QUEUE_BYTES`](crate::action_tree::FILL_QUEUE_BYTES) of lists queued. Each call makes
    /// a writer with a fill queue of its own. With [`Packs::with_sidecar_warm`], each sidecar it
    /// writes is asked of the warm's build nodes.
    #[must_use]
    pub fn sidecars(&self) -> crate::action_tree::Sidecars {
        let store: Arc<dyn LargeStore> = Arc::new(self.clone());
        let sidecars = crate::action_tree::Sidecars::new(Arc::clone(&self.index), store)
            .with_counters(Arc::clone(&self.metrics.l2))
            .with_fills(crate::action_tree::FILL_QUEUE_BYTES);
        match &self.sidecar_warm {
            Some(warm) => sidecars.with_warm(Arc::clone(warm)),
            None => sidecars,
        }
    }

    /// Checks that the object store refuses to replace an object, as the write rule needs:
    /// two writes of one key, the second of which must be refused. Run it once when the
    /// frontend starts and do not serve if it fails.
    ///
    /// The check is a call of the start ([`crate::start_retry`]): made again as `retry` says
    /// while the store answers it with an error that is retried. An attempt after one that
    /// failed so may find the key written by the attempt before it: the check takes an object of
    /// its own bytes there for its first write (`kbf_pack::check_create_only`), and one of other
    /// bytes for a key that is taken.
    ///
    /// # Errors
    /// [`Ended::Refused`] with why the check failed; [`Ended::GaveUp`] when the store kept
    /// failing it until the bound of `retry`.
    pub async fn check_create_only(&self, retry: &StartRetry) -> Result<(), Ended<PackError>> {
        let retried =
            |error: &PackError| matches!(error, PackError::Store(source) if retriable(source));
        let attempt = |_: u32| self.store.check_create_only();
        retry.run("the create-only check", retried, attempt).await
    }

    /// The digests among `asked` that the index has no row for, or that a read found the pack
    /// of without their bytes (`super::unreadable`), in the order asked. The empty blob is never
    /// among them and is not asked of the index: it has no bytes to pack, and a client may rely
    /// on every store holding it without ever uploading it (Buck2 does not).
    ///
    /// # Errors
    /// UNAVAILABLE when the index fails.
    pub async fn missing(&self, asked: &[Digest]) -> Result<Vec<Digest>, Status> {
        let mut absent = Vec::new();
        let unheld: Vec<&Digest> = asked.iter().filter(|d| !is_empty_blob(d)).collect();
        for chunk in unheld.chunks(MAX_BATCH) {
            let wanted: Vec<BlobDigest> = chunk.iter().copied().map(to_index).collect();
            let index = Arc::clone(&self.index);
            let lacking = offload(move || index.find_missing(&wanted)).await;
            absent.extend(lacking.map_err(index_failed)?.iter().map(from_index));
        }
        self.metrics.asked.add(asked.len() as u64);
        let absent = self.with_unreadable(asked, absent);
        self.metrics.found.add((asked.len() - absent.len()) as u64);
        Ok(absent)
    }

    /// Where the blob of each of `asked` lies, in the order asked: `None` for one with no row in
    /// the index, or over [`Packs::max_blob_bytes`] (never packed). The index is asked in calls
    /// of at most [`MAX_BATCH`]; nothing is read from a pack and nothing is written.
    ///
    /// # Errors
    /// UNAVAILABLE when the index fails.
    pub async fn locate(&self, asked: &[Digest]) -> Result<Vec<Option<Location>>, Status> {
        let inside: Vec<BlobDigest> = asked
            .iter()
            .filter(|d| self.fits(d))
            .map(to_index)
            .collect();
        let mut found = Vec::with_capacity(inside.len());
        for chunk in inside.chunks(MAX_BATCH) {
            let wanted = chunk.to_vec();
            let index = Arc::clone(&self.index);
            let located = offload(move || index.locate(&wanted)).await;
            found.extend(located.map_err(index_failed)?);
        }
        let mut found = found.into_iter();
        Ok(asked
            .iter()
            .map(|digest| {
                if self.fits(digest) {
                    found.next().flatten()
                } else {
                    None
                }
            })
            .collect())
    }

    /// The length of the object `key` in the pack store (a HEAD), `None` if there is none.
    ///
    /// # Errors
    /// UNAVAILABLE when the store fails or `key` is not an object key.
    pub async fn object_len(&self, key: &str) -> Result<Option<u64>, Status> {
        let failed = |e: &dyn fmt::Display| Status::unavailable(format!("object store: {e}"));
        let key = ObjectKey::new(key).map_err(|e| failed(&e))?;
        self.store.len(&key).await.map_err(|e| failed(&e))
    }

    /// A reader of the pack `key` was told the store does not have it, or has it shorter than
    /// `end` bytes (an `end` of 0: only a missing object counts): the absence goes to the
    /// packs' [`LossGuard`], which has the index forget the whole pack only once a second look
    /// (the object's length, asked here when its time comes) confirms it some time after the
    /// first, and the pack is old enough. Returns what it came to; a forget is counted in
    /// [`PackMetrics::lost_forgotten`].
    pub async fn absent(&self, key: &str, end: u64) -> Loss {
        let look = || self.object_len(key);
        let loss = self.loss.absent(&self.index, key, end, look).await;
        self.metrics.lost_forgotten.add(u64::from(loss.forgotten()));
        loss
    }

    /// A reader of the object `key` was refused its bytes `range` with a server error, once the
    /// retries were spent ([`is_unreadable`]): a store can keep an object's entry and lose the
    /// bytes under it. It goes to the packs' [`LossGuard`] as a refusal of the bytes up to the
    /// range's end ([`LossGuard::refused`]), and the second look, when its time comes, reads the
    /// range again: bytes
    /// given are held; the store answering that it does not have them, or failing them again
    /// while it answers the object's length, confirms the loss. Returns what it came to; a
    /// forget is counted in [`PackMetrics::lost_forgotten`].
    pub(crate) async fn unreadable(&self, key: &ObjectKey, range: ByteRange) -> Loss {
        let end = range.offset().saturating_add(range.size());
        let look = || async move {
            match self.store.read_range(key, range).await {
                Ok(bytes) => Ok(Some(range.offset().saturating_add(bytes.len() as u64))),
                Err(error) if is_absent(&error) => Ok(None),
                Err(error) if is_unreadable(&error) => self.store.len(key).await.map(|_| None),
                Err(error) => Err(error),
            }
        };
        let loss = self
            .loss
            .refused(&self.index, key.as_str(), end, look)
            .await;
        self.metrics.lost_forgotten.add(u64::from(loss.forgotten()));
        loss
    }

    /// Asks the store for the length of the pack `key` (a HEAD), and when it does not have it,
    /// or has it shorter than `end` bytes, takes that for an absence ([`Packs::absent`]), the
    /// length asked serving as the second look when its time has come. Returns whether the
    /// index forgot the pack. An action tree's check of the packs it names calls it.
    ///
    /// # Errors
    /// UNAVAILABLE when `key` is not an object key, or the store does not answer the length.
    pub(crate) async fn forget_lost(&self, key: &str, end: u64) -> Result<bool, Status> {
        let length = self.object_len(key).await?;
        if let Some(whole) = length.filter(|length| *length >= end) {
            self.loss.held(key, whole);
            return Ok(false);
        }
        let look = || std::future::ready(Ok::<_, Status>(length));
        let loss = self.loss.absent(&self.index, key, end, look).await;
        Ok(loss.forgotten())
    }

    /// How many times a read or a check through these packs, or any clone of them, has found a
    /// blob the index records absent from its pack, or other bytes than its digest, and how
    /// many forgets and drops of rows those ended in have returned ([`LossGuard::found`]): each
    /// loss is counted before its pack is forgotten or its location dropped, and again once that
    /// has returned, and this process removes a row of the index no other way (an upload of a
    /// blob marked unreadable counts its drop of the row so too). A walk of an input
    /// tree remembers what it found held only while this stays the same
    /// (`crate::input_walk::Blobs::epoch`). A row another process removes does not move it.
    pub(crate) fn losses(&self) -> u64 {
        self.loss.found()
    }

    /// Writes `blobs` into packs and records them. They are in the pack index, and the packs
    /// are stored, when this returns `Ok`. When it fails, the packs finished before the failure
    /// stay recorded (each pack is recorded before the next is started), so a call repeated
    /// packs only the rest; a pack that was stored and not recorded is an object no row points
    /// at.
    ///
    /// The bytes of `blobs` are taken from the room that uploads share first, waiting for it
    /// if the uploads ahead hold it all, and given back when this returns.
    ///
    /// # Errors
    /// INVALID_ARGUMENT when a blob's bytes are not its digest; UNAVAILABLE when the store
    /// or the index failed (a failure of the store that may pass, a 503 `SlowDown` among them, is
    /// not one until the retry's budget is spent: the pack is written again after a wait);
    /// RESOURCE_EXHAUSTED when the blobs together are over all of the room.
    pub async fn put(&self, blobs: Vec<(Digest, Bytes)>) -> Result<(), Status> {
        let bytes = blobs.iter().map(|(_, data)| data.len() as u64).sum();
        let room = self.reserve(bytes).await?;
        self.put_in(blobs, room).await
    }

    /// As [`Packs::put`], for blobs whose bytes are already counted in `room`, which is
    /// given back when this returns. A blob marked unreadable has its row dropped first, so it
    /// is packed again and the row names the new pack (`super::unreadable`); once the blobs are
    /// stored, their marks are cleared.
    ///
    /// # Errors
    /// As [`Packs::put`], but for RESOURCE_EXHAUSTED.
    pub(in crate::proxy) async fn put_in(
        &self,
        blobs: Vec<(Digest, Bytes)>,
        room: Room,
    ) -> Result<(), Status> {
        let directories = maybe_directories(&blobs);
        let digests: Vec<BlobDigest> = blobs.iter().map(|(digest, _)| to_index(digest)).collect();
        self.drop_unreadable_rows(&digests).await?;
        let blobs = blobs
            .into_iter()
            .map(|(digest, bytes)| Blob {
                digest: to_index(&digest),
                bytes,
            })
            .collect();
        let packed = self.store.pack(blobs).await;
        drop(room);
        self.stored(packed)?;
        self.unreadable.clear(&digests);
        self.learn_uploaded(directories);
        Ok(())
    }

    /// The blob `digest` from its pack, hashed; `None` when the packs do not serve it and
    /// the storage nodes are to be asked: the index has no row, the row's pack is gone, or
    /// the blob is over [`Packs::max_blob_bytes`].
    ///
    /// # Errors
    /// UNAVAILABLE when the index or the store failed, or the pack held other bytes than the
    /// digest (never served).
    pub async fn read(&self, digest: &Digest) -> Result<Option<Bytes>, Status> {
        self.read_timed(digest).await.0
    }

    /// [`Packs::read`], with how long the index lookup and the ranged read of the pack took
    /// (each `None` when the read did not take that step, or failed).
    pub(crate) async fn read_timed(
        &self,
        digest: &Digest,
    ) -> (Result<Option<Bytes>, Status>, ReadTimes) {
        let (mut answers, times) = self.read_many_timed(std::slice::from_ref(digest)).await;
        // One digest was asked: one answer comes back.
        (answers.swap_remove(0), times)
    }

    /// The blobs `digests` from their packs, one answer each in the order asked, as
    /// [`Packs::read`] answers. The blobs within [`Packs::max_blob_bytes`] are read together,
    /// so that the index is asked once for the batch and blobs that lie close together in a
    /// pack are one request; a larger blob is `Ok(None)` and is not asked for. The empty blob is
    /// served with no bytes without asking the index or the store ([`Packs::missing`] holds it
    /// too). When the index or the store fails, each blob that was asked for is that failure.
    pub async fn read_many(&self, digests: &[Digest]) -> Vec<Result<Option<Bytes>, Status>> {
        self.read_many_timed(digests).await.0
    }

    /// [`Packs::read_many`], with how long its index lookups and ranged reads took.
    async fn read_many_timed(
        &self,
        digests: &[Digest],
    ) -> (Vec<Result<Option<Bytes>, Status>>, ReadTimes) {
        let inside: Vec<&Digest> = digests
            .iter()
            .filter(|d| self.fits(d) && !is_empty_blob(d))
            .collect();
        let asked: Vec<BlobDigest> = inside.iter().copied().map(to_index).collect();
        let (read, times) = match self.store.read(&asked).await {
            Ok((fetched, times)) => (Ok(fetched), times),
            Err(error) => (Err(error), ReadTimes::default()),
        };
        let mut served = self.served(&inside, read).into_iter();
        let answers = digests
            .iter()
            .map(|digest| {
                if is_empty_blob(digest) {
                    Ok(Some(Bytes::new()))
                } else if self.fits(digest) {
                    served.next().unwrap_or(Ok(None))
                } else {
                    Ok(None)
                }
            })
            .collect();
        (answers, times)
    }

    /// Whether a blob of this digest is within [`Packs::max_blob_bytes`].
    pub(super) fn fits(&self, digest: &Digest) -> bool {
        digest.size_bytes <= self.max_blob_bytes
    }

    /// The answer to a write, and its counts.
    fn stored(&self, packed: Result<Packed, PackError>) -> Result<(), Status> {
        match packed {
            Ok(packed) => {
                for pack in &packed.packs {
                    self.metrics.writes.add(1);
                    self.metrics.written_bytes.add(pack.size);
                    self.metrics.written_blobs.add(pack.blobs as u64);
                    tracing::debug!(
                        key = %pack.key,
                        size = pack.size,
                        blobs = pack.blobs,
                        "pack written"
                    );
                }
                self.metrics.skipped_blobs.add(packed.skipped as u64);
                Ok(())
            }
            Err(PackError::DigestMismatch { claimed }) => {
                let digest = from_index(&claimed);
                let message = format!("the bytes of a blob do not hash to its digest {digest}");
                Err(Status::invalid_argument(message))
            }
            Err(error) => {
                self.metrics.write_failures.add(1);
                tracing::warn!(%error, "blobs were not stored in packs");
                let message = format!("storing blobs in packs: {error}");
                Err(Status::unavailable(message))
            }
        }
    }

    /// The answers to a read of `digests`, one each in order, and their counts.
    fn served(
        &self,
        digests: &[&Digest],
        read: Result<Vec<Fetch>, ReadError>,
    ) -> Vec<Result<Option<Bytes>, Status>> {
        match read {
            Ok(fetched) => digests
                .iter()
                .zip(fetched)
                .map(|(digest, fetch)| self.fetched(digest, fetch))
                .collect(),
            Err(error) => digests
                .iter()
                .map(|digest| Err(self.failed(digest, &error)))
                .collect(),
        }
    }

    /// The answer to a read of `digest` that found `fetch`, and its counts.
    fn fetched(&self, digest: &Digest, fetch: Fetch) -> Result<Option<Bytes>, Status> {
        match fetch {
            Fetch::Found(bytes) => {
                self.metrics.reads.add(1);
                self.metrics.read_bytes.add(bytes.len() as u64);
                self.unreadable.clear(&[to_index(digest)]);
                Ok(Some(bytes))
            }
            Fetch::Missing => {
                self.metrics.fallbacks.add(1);
                self.unreadable.clear(&[to_index(digest)]);
                tracing::debug!(%digest, "not in a pack: asking the storage nodes");
                Ok(None)
            }
            Fetch::Lost { forgotten } => {
                // When the reader's guard confirmed the loss and the index forgot the pack, the
                // index no longer has a row for the digest: FindMissingBlobs lists it, so a
                // client uploads it again. Until then the row stays, and the blob is marked
                // unreadable so that FindMissingBlobs lists it all the same.
                self.metrics.lost.add(1);
                self.metrics.lost_forgotten.add(u64::from(forgotten));
                let marked = self.lost(digest, forgotten);
                tracing::warn!(
                    %digest,
                    forgotten,
                    marked,
                    "the index has the blob and its pack does not: asking the storage nodes"
                );
                Ok(None)
            }
            Fetch::Damaged { dropped } => {
                // This read is refused. When the reader dropped the location, the index no
                // longer has a row for the digest, so the next read of it finds no pack and
                // falls back as for any blob the index lacks.
                self.metrics.digest_mismatches.add(1);
                self.metrics.locations_dropped.add(u64::from(dropped));
                tracing::error!(
                    %digest,
                    dropped,
                    "a pack holds other bytes than the digest names: not served"
                );
                let message = format!("blob {digest} is in a pack as other bytes than its digest");
                Err(Status::unavailable(message))
            }
            Fetch::Unreadable(error) => {
                // This blob's pack only: the other blobs of the read were answered. A pack
                // whose bytes the store keeps failing is forgotten once the guard confirms it,
                // and the blob is then a miss (`Fetch::Lost`, above).
                self.metrics.read_errors.add(1);
                tracing::warn!(%digest, %error, "a pack could not be read");
                Err(Status::unavailable(format!(
                    "reading blob {digest} from packs: {error}"
                )))
            }
        }
    }

    /// The failure of a read of `digest`, and its count.
    fn failed(&self, digest: &Digest, error: &ReadError) -> Status {
        self.metrics.read_errors.add(1);
        tracing::warn!(%digest, %error, "a pack could not be read");
        Status::unavailable(format!("reading blob {digest} from packs: {error}"))
    }
}

/// The index's form of a digest.
pub(super) fn to_index(digest: &Digest) -> BlobDigest {
    BlobDigest {
        hash: digest.hash,
        size: digest.size_bytes,
    }
}

/// The digest an index row names.
pub(super) fn from_index(digest: &BlobDigest) -> Digest {
    Digest::new(DigestFunction::Sha256, digest.hash, digest.size)
}

/// UNAVAILABLE for an index that could not say which blobs it has, and a warning that it
/// could not.
pub(super) fn index_failed(error: PackIndexError) -> Status {
    tracing::warn!(%error, "the pack index could not say which blobs it has");
    Status::unavailable(format!("pack index: {error}"))
}

/// Runs `work`, which blocks (a call of the pack index), on the runtime's blocking pool and
/// waits for it.
///
/// # Panics
/// If `work` panics, or the runtime shuts down under it: neither is an error to hand back.
pub(super) async fn offload<T, F>(work: F) -> T
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    let joined = tokio::task::spawn_blocking(work).await;
    joined.expect("a blocking pack index call panicked")
}

impl LargeStore for Packs {
    fn len<'a>(
        &'a self,
        key: &'a ObjectKey,
    ) -> BoxFuture<'a, Result<Option<u64>, ObjectStoreError>> {
        self.store.len(key)
    }

    fn put<'a>(
        &'a self,
        key: &'a ObjectKey,
        len: u64,
        body: BodyStream,
    ) -> BoxFuture<'a, Result<(), ObjectStoreError>> {
        self.store.put_stream(key, len, body)
    }

    fn delete<'a>(&'a self, key: &'a ObjectKey) -> BoxFuture<'a, Result<(), ObjectStoreError>> {
        self.store.delete(key)
    }

    fn hold_tree<'a>(&'a self, key: &'a ObjectKey, len: u64) -> BoxFuture<'a, ()> {
        Box::pin(self.record_tree(key, len))
    }

    fn read_range<'a>(
        &'a self,
        key: &'a ObjectKey,
        offset: u64,
        len: u64,
    ) -> BoxFuture<'a, Result<Bytes, ObjectStoreError>> {
        match ByteRange::new(offset, len) {
            Some(range) => self.store.read_range(key, range),
            None => Box::pin(std::future::ready(Err(ObjectStoreError::Unsupported(
                "a read of no bytes",
            )))),
        }
    }
}

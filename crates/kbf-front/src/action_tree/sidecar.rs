//! The L2 sidecar of a tree list (tierstore's `docs/design/fetch-cache-serve.md`, 3.5): dual
//! emission, the miss path and the backfill.
//!
//! The tree's id does not change: the version 2 list stays at `cas/l/<id>`, `<id>` the SHA-256 of
//! its bytes, and the L2 list is an additional object, the sidecar, at `cas/l2/<id>`
//! ([`tierstore_list::sidecar_key`]), made by [`tierstore_list::sidecar_from_v2`] from the
//! version 2 list and the cells of every object it names. Old readers read the version 2 list and
//! never the sidecar; new readers read only the sidecar.
//!
//! - [`Sidecars::emit`] is dual emission: it writes the sidecar from the cells the pack index
//!   holds, and reads no object. A whole object of at most one cell (1 MiB) needs no recorded
//!   cells: the list gives them, as its span is `[0, size)` of `cas/l/<sha256>` and its SHA-256
//!   is the key's, which is its one cell's digest ([`single_cells`]); the pack index is asked only
//!   for the other keys. A list naming any other object with no recorded cells gets no sidecar:
//!   its tree is recorded unlisted ([`kbf_pack_index::PackIndex::record_unlisted`]) and counted
//!   (`kbf_l2_sidecar_missing_total`), for the backfill. It comes in two parts: what it reads
//!   (the sidecar's HEAD and the cells query, `Sidecars::stage`), which writes nothing and so
//!   may run while the list itself is being stored, and what it writes from that
//!   (`Sidecars::emit_staged`), which the tree writer makes only once the list is stored, so no
//!   sidecar and no unlisted row names a list the store does not have.
//! - The tree writer's dual emission (`Sidecars::emit_staged`) does not leave a list naming an
//!   object with no recorded cells to the fill: it runs the fill's backfill then and there, so
//!   the list has its sidecar before it is handed to a job, which reads the sidecar and not the
//!   list. Each such object is read once, at most `READS_IN_FLIGHT` at a time, and its cells
//!   recorded, so the next list naming it reads nothing. Only a list whose sidecar still was not
//!   written (an object could not be read, or the sidecar's reads or write failed) is recorded
//!   unlisted and counted in `kbf_l2_sidecar_missing_total` or `kbf_l2_sidecars_total`, and
//!   queued for the fill unless an object it names is lost.
//! - [`Sidecars::backfill`] is the miss path and the backfill: it reads each object the list names
//!   whose cells are not recorded, once, in [`READ_WINDOW`] pieces fed to a
//!   [`tierstore_list::CellHasher`] as they arrive, records the cells, writes the sidecar, and
//!   drops the tree's unlisted row. An object the store answers 404 for is
//!   [`SidecarError::Lost`]: the tree is not present. It reads a whole object of one cell too,
//!   so a backfill still finds a tree whose object the store lost.
//! - [`Sidecars::with_fills`] is the fill: a list left unlisted is queued, and one
//!   task of the frontend's runs the backfill on each queued list in turn (its failure counted in
//!   `kbf_l2_sidecar_fills_total`, not in `kbf_l2_sidecars_total`), so the list
//!   gets its sidecar soon after its write and every object it named has its cells recorded or
//!   derived as dual emission derives them: the next list naming them gets its sidecar at its
//!   write ([`super::fill`]).
//! - [`Sidecars::record_missing`] records the cells of objects whose bytes the caller holds (the
//!   base tree's, as the frontend publishes it), for those the pack index has none of;
//!   [`Sidecars::record_missing_later`] does it in a task of its own.
//!
//! Every tree list dual emission or the miss path handled is counted once in
//! `kbf_l2_tree_lists_total`, by whether it had its sidecar when its write ended: the share of
//! lists with a sidecar is that family's `written` and `present` over its sum.
//!
//! - [`Sidecars::with_warm`] warms each sidecar written: once it is in the store, the S3 front of
//!   each build node's tierstore is asked for its first byte, so each node's cache fills it before
//!   a job's `Prepare` reads it ([`super::warm`]). The asks run on tasks of their own; the write
//!   does not wait for them.
//!
//! Every pack is written with one PUT (`upload_part_size` 0) and no pack is marked shared (the
//! `shared` bit is set by a later change). The sidecar is written create-only; one already
//! written is kept (its `shared` bit may be stale, which costs fetch order and never a byte,
//! design 3.5). Nothing here fails the list it is the sidecar of.

use std::collections::BTreeMap;
use std::sync::Arc;

use bytes::Bytes;
use futures::{StreamExt as _, TryStreamExt as _, stream};
use kbf_objstore::{ObjectKey, ObjectStoreError};
use kbf_pack_index::cells::ObjectCells;
use kbf_pack_index::{MAX_BATCH, PackIndex, PackIndexError};
use tierstore::{TreeDigest, TreeLimits, TreeListV2};
use tierstore_list::{CELL_BYTES, CellHasher, PackCells, PackInfo};

use super::fill::Fills;
use super::place::store_object;
use super::retry::PutRetry;
use super::warm::SidecarWarm;
use crate::large_backfill::LargeStore;
use crate::metrics::{Counter, Families};

/// The bytes one read of [`Sidecars::backfill`] asks for: 8 cells.
pub const READ_WINDOW: u64 = 8 << 20;

/// The objects a backfill reads at once, each one [`READ_WINDOW`] at a time: what a tree writer
/// waits for when a list names several objects with no recorded cells is the longest of them,
/// not their sum.
const READS_IN_FLIGHT: usize = 4;

/// What the L2 sidecars of tree lists are written with: the pack index's cells and unlisted
/// trees, and the store the lists are in. A clone writes to the same store and index, counts in
/// the same counters and queues on the same fill.
#[derive(Clone)]
pub struct Sidecars {
    pub(super) index: Arc<dyn PackIndex>,
    pub(super) store: Arc<dyn LargeStore>,
    retry: PutRetry,
    pub(super) counters: Arc<SidecarCounters>,
    /// The queue of lists left unlisted ([`Sidecars::with_fills`]); none, none is queued.
    pub(super) fills: Option<Arc<Fills>>,
    /// The nodes asked for each sidecar written ([`Sidecars::with_warm`]); none, none is asked.
    warm: Option<Arc<SidecarWarm>>,
}

/// What [`Sidecars::emit`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Emitted {
    /// The sidecar is in the store: written now, or found written.
    Written,
    /// `missing` objects the list names have no recorded cells: no sidecar was written and the
    /// tree is recorded unlisted.
    Unlisted {
        /// How many.
        missing: usize,
    },
}

/// What [`Sidecars::stage`] found, for [`Sidecars::emit_staged`] to write from.
#[derive(Debug)]
pub(crate) struct Staged {
    /// The tree id: the SHA-256 of the version 2 list.
    tree: [u8; 32],
    /// The sidecar's key.
    sidecar: ObjectKey,
    found: Found,
}

/// What the store and the pack index hold for one sidecar.
#[derive(Debug)]
enum Found {
    /// The sidecar is in the store already.
    Present,
    /// `missing` objects the list names have no recorded cells.
    Unlisted { missing: usize },
    /// The recorded cells of every object the list names.
    Cells(BTreeMap<String, ObjectCells>),
}

/// What dual emission does with a list naming an object, other than a whole object of one cell,
/// that has no recorded cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Miss {
    /// Records the tree unlisted and queues it for the fill ([`Sidecars::emit`]): no object is
    /// read.
    Leave,
    /// Reads each such object now, records its cells and writes the sidecar, as the fill would
    /// ([`Sidecars::emit_staged`], the tree writer's): the list has its sidecar when its write
    /// returns. Only a list whose objects could not be read is left as [`Miss::Leave`] leaves it.
    Read,
}

/// How a backfill takes the cells of a whole object of one cell that has none recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Single {
    /// From the list, as dual emission does: no read ([`single_cells`]). The fill's.
    Derive,
    /// Read from the store like any other object, which proves it is there.
    /// [`Sidecars::backfill`]'s: the operator's backfill and the miss path.
    Read,
}

/// What [`Sidecars::backfill`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Backfilled {
    /// The objects read for their cells.
    pub objects_read: usize,
    /// The bytes read for them: each object's size, once.
    pub bytes_read: u64,
}

/// Why no sidecar was written.
#[derive(Debug, thiserror::Error)]
pub enum SidecarError {
    /// The store answered 404 for an object the list names: the tree is not present.
    #[error("the store has no object {key} the tree list names")]
    Lost {
        /// The object's key.
        key: String,
    },
    /// The bytes are not a version 2 list tierstore's reader opens.
    #[error("not a tree list: {0}")]
    NotAList(String),
    /// The list is not one the writer takes, or the cells are not those of an object it names.
    #[error("no L2 sidecar of the tree list: {0}")]
    List(#[from] tierstore_list::WriteError),
    /// The pack index failed.
    #[error("the pack index failed: {0}")]
    Index(#[from] PackIndexError),
    /// The store failed, or answered a read with other bytes than were asked for.
    #[error("the store failed: {0}")]
    Store(#[from] ObjectStoreError),
}

/// The counters of the sidecars: `kbf_l2_...`.
#[derive(Debug, Default)]
pub struct SidecarCounters {
    written: Counter,
    present: Counter,
    failed: Counter,
    missing: Counter,
    objects_read: Counter,
    bytes_read: Counter,
    /// The tree lists handled, by whether they had their sidecar when their write ended.
    lists: ListCounters,
    /// The fills, by how each ended.
    pub(super) fills: FillCounters,
    /// The cells recorded from bytes in hand ([`Sidecars::record_missing`]).
    cells_recorded: Counter,
}

/// `kbf_l2_tree_lists_total`, by `sidecar`.
#[derive(Debug, Default)]
struct ListCounters {
    written: Counter,
    present: Counter,
    missing: Counter,
    failed: Counter,
}

/// `kbf_l2_sidecar_fills_total`, by `result`.
#[derive(Debug, Default)]
pub(super) struct FillCounters {
    pub(super) written: Counter,
    pub(super) lost: Counter,
    pub(super) failed: Counter,
    pub(super) dropped: Counter,
}

impl SidecarCounters {
    /// Appends the families to `out`.
    pub fn render(&self, out: &mut String) {
        use std::fmt::Write as _;
        let mut families = Families(std::mem::take(out));
        let name = "kbf_l2_sidecars_total";
        families.head(
            name,
            "counter",
            "L2 sidecars of tree lists, by how their write ended: written, already present, failed",
        );
        for (result, counter) in [
            ("written", &self.written),
            ("present", &self.present),
            ("failed", &self.failed),
        ] {
            let _ = writeln!(
                families.0,
                "{name}{{result=\"{result}\"}} {}",
                counter.get()
            );
        }
        families.counter(
            "kbf_l2_sidecar_missing_total",
            "Tree lists written with no L2 sidecar, because an object they name has no recorded \
             cells: each is left to the backfill",
            self.missing.get(),
        );
        families.counter(
            "kbf_l2_cells_read_objects_total",
            "Objects read once for their cell digests, by the miss path or the backfill",
            self.objects_read.get(),
        );
        families.counter(
            "kbf_l2_cells_read_bytes_total",
            "Bytes read for those cell digests",
            self.bytes_read.get(),
        );
        families.counter(
            "kbf_l2_cells_recorded_total",
            "Objects whose cell digests were recorded from bytes in hand (the base tree's, as it \
             is published), as the pack index had none",
            self.cells_recorded.get(),
        );
        let lists = &self.lists;
        let name = "kbf_l2_tree_lists_total";
        families.head(
            name,
            "counter",
            "Tree lists stored, by whether their L2 sidecar was in the store when the list's write \
             ended: written, present, missing (an object they name had no recorded cells) or failed",
        );
        for (sidecar, counter) in [
            ("written", &lists.written),
            ("present", &lists.present),
            ("missing", &lists.missing),
            ("failed", &lists.failed),
        ] {
            let _ = writeln!(
                families.0,
                "{name}{{sidecar=\"{sidecar}\"}} {}",
                counter.get()
            );
        }
        let fills = &self.fills;
        let name = "kbf_l2_sidecar_fills_total";
        families.head(
            name,
            "counter",
            "Tree lists stored with no L2 sidecar that the frontend then filled, by how the fill \
             ended: written, lost (an object they name is not in the store), failed, or dropped \
             (the queue was full: the list is left to the backfill)",
        );
        for (result, counter) in [
            ("written", &fills.written),
            ("lost", &fills.lost),
            ("failed", &fills.failed),
            ("dropped", &fills.dropped),
        ] {
            let _ = writeln!(
                families.0,
                "{name}{{result=\"{result}\"}} {}",
                counter.get()
            );
        }
        *out = families.0;
    }
}

impl Sidecars {
    /// Sidecars written to `store` (the frontend's packs) from the cells of `index`.
    #[must_use]
    pub fn new(index: Arc<dyn PackIndex>, store: Arc<dyn LargeStore>) -> Self {
        Self {
            index,
            store,
            retry: PutRetry::default(),
            counters: Arc::default(),
            fills: None,
            warm: None,
        }
    }

    /// These sidecars, asking the nodes of `warm` for the first byte of each sidecar they write,
    /// once it is in the store ([`super::warm`]).
    #[must_use]
    pub fn with_warm(mut self, warm: Arc<SidecarWarm>) -> Self {
        self.warm = Some(warm);
        self
    }

    /// These sidecars, queueing each list dual emission leaves unlisted for a fill, until the
    /// lists queued hold `limit` bytes: a list over that is dropped (counted) and left to the
    /// backfill ([`super::fill`]). A fill runs on the Tokio runtime of the list's write.
    #[must_use]
    pub fn with_fills(mut self, limit: u64) -> Self {
        self.fills = Some(Arc::new(Fills::new(limit)));
        self
    }

    /// These sidecars, counting in `counters` (shared with whatever renders them).
    #[must_use]
    pub fn with_counters(mut self, counters: Arc<SidecarCounters>) -> Self {
        self.counters = counters;
        self
    }

    /// The counters these sidecars count in.
    #[must_use]
    pub fn counters(&self) -> &Arc<SidecarCounters> {
        &self.counters
    }

    /// Dual emission of the version 2 list `v2` (read back, as the writer stores it): writes its
    /// sidecar from recorded cells and the cells the list gives of its whole objects of at most
    /// one cell ([`single_cells`]), and reads no object.
    ///
    /// # Errors
    /// [`SidecarError`]; nothing that fails here fails the list.
    pub async fn emit(&self, v2: &[u8]) -> Result<Emitted, SidecarError> {
        let emitted = self.emit_counted(v2).await;
        self.count(&emitted);
        emitted
    }

    async fn emit_counted(&self, v2: &[u8]) -> Result<Emitted, SidecarError> {
        let staged = self.stage(v2).await;
        self.write_staged(v2, staged?, Miss::Leave).await
    }

    /// What dual emission of `v2` reads, and nothing it writes: whether the sidecar is in the
    /// store already (a HEAD) and, when it is not, the cells of every object the list names: those
    /// of a whole object of at most one cell from the list ([`single_cells`]), the others' from the
    /// pack index's cells query. It may run while `v2` itself is being stored; what it
    /// found is written by [`Sidecars::emit_staged`] once `v2` is.
    ///
    /// # Errors
    /// [`SidecarError`]: `v2` is not a list, or the store or the pack index failed.
    pub(crate) async fn stage(&self, v2: &[u8]) -> Result<Staged, SidecarError> {
        let (list, tree, keys) = list_of(v2)?;
        let sidecar = key_of(&tree)?;
        if self.store.len(&sidecar).await?.is_some() {
            return Ok(Staged {
                tree,
                sidecar,
                found: Found::Present,
            });
        }
        let mut cells = single_cells(&list);
        let asked = unknown(&keys, &cells);
        let recorded = self.cells(&asked).await?;
        let missing = asked.len() - recorded.len();
        cells.extend(recorded);
        let found = match missing {
            0 => Found::Cells(cells),
            missing => Found::Unlisted { missing },
        };
        Ok(Staged {
            tree,
            sidecar,
            found,
        })
    }

    /// The tree writer's sidecar of the version 2 list `v2`, stored by now, from what
    /// [`Sidecars::stage`] of it found (`staged`, its failure included), before the list is
    /// handed out: the sidecar from the cells; or, when an object the list names has no recorded
    /// cells, the fill's backfill run now ([`Miss::Read`]: each such object read once and its
    /// cells recorded, then the sidecar written), so the tree has its sidecar when its write
    /// returns. Only a list whose sidecar still could not be written is recorded unlisted and
    /// queued for the fill: one whose objects could not be read (an object the store lost is
    /// recorded and not queued, as a fill would find it lost again), or whose sidecar's reads or
    /// write failed. Counted as [`Sidecars::emit`] counts.
    ///
    /// # Errors
    /// As [`Sidecars::emit`].
    pub(crate) async fn emit_staged(
        &self,
        v2: &[u8],
        staged: Result<Staged, SidecarError>,
    ) -> Result<Emitted, SidecarError> {
        let emitted = match staged {
            Ok(staged) => self.write_staged(v2, staged, Miss::Read).await,
            Err(error) => Err(error),
        };
        if emitted.is_err() {
            self.leave(v2).await;
        }
        self.count(&emitted);
        emitted
    }

    /// Records the tree of the stored list `v2`, whose sidecar's reads or write failed, unlisted,
    /// and queues it for the fill: best effort, as the list's write has ended; a row not recorded
    /// is logged (the fill, if queued, still writes the sidecar).
    async fn leave(&self, v2: &[u8]) {
        let tree = kbf_segments::sha256(v2).hash;
        let index = Arc::clone(&self.index);
        if let Err(error) = blocking(move || index.record_unlisted(&tree)).await {
            tracing::warn!(%error, "a tree list with no L2 sidecar was not recorded unlisted");
        }
        self.queue_fill(tree, v2);
    }

    /// Writes what `staged` says for the stored list `v2`; a list naming an object with no
    /// recorded cells is handled as `miss` says.
    async fn write_staged(
        &self,
        v2: &[u8],
        staged: Staged,
        miss: Miss,
    ) -> Result<Emitted, SidecarError> {
        let Staged {
            tree,
            sidecar,
            found,
        } = staged;
        match found {
            Found::Present => {
                self.counters.present.add(1);
                self.counters.lists.present.add(1);
                Ok(Emitted::Written)
            }
            Found::Unlisted { missing } => {
                let lost = match miss {
                    Miss::Leave => false,
                    Miss::Read => match self.backfill_counted(v2, Single::Derive).await {
                        Ok(done) => {
                            self.counters.lists.written.add(1);
                            tracing::debug!(
                                ?done,
                                missing,
                                "the L2 sidecar of a tree list naming objects with no recorded cells was written at its write"
                            );
                            return Ok(Emitted::Written);
                        }
                        Err(error) => {
                            tracing::warn!(%error, missing, "the objects of a tree list with no recorded cells were not read: the list is left unlisted");
                            matches!(error, SidecarError::Lost { .. })
                        }
                    },
                };
                let index = Arc::clone(&self.index);
                blocking(move || index.record_unlisted(&tree)).await?;
                if !lost {
                    self.queue_fill(tree, v2);
                }
                Ok(Emitted::Unlisted { missing })
            }
            Found::Cells(cells) => {
                self.write(v2, &sidecar, &cells).await?;
                self.counters.lists.written.add(1);
                Ok(Emitted::Written)
            }
        }
    }

    /// Counts what dual emission did.
    fn count(&self, emitted: &Result<Emitted, SidecarError>) {
        let lists = &self.counters.lists;
        match emitted {
            Ok(Emitted::Unlisted { .. }) => {
                self.counters.missing.add(1);
                lists.missing.add(1);
            }
            Ok(Emitted::Written) => {}
            Err(_) => {
                self.counters.failed.add(1);
                lists.failed.add(1);
            }
        }
    }

    /// The miss path of the version 2 list `v2`, stored by now: [`Sidecars::backfill`], and the
    /// list counted in `kbf_l2_tree_lists_total` by whether its sidecar was written.
    ///
    /// # Errors
    /// As [`Sidecars::backfill`].
    pub(crate) async fn republish(&self, v2: &[u8]) -> Result<Backfilled, SidecarError> {
        let filled = self.backfill(v2).await;
        let lists = &self.counters.lists;
        match &filled {
            Ok(_) => lists.written.add(1),
            Err(_) => lists.failed.add(1),
        }
        filled
    }

    /// The miss path and the backfill of the version 2 list `v2`: reads once each object it
    /// names that has no recorded cells, records them, writes the sidecar, and drops the tree's
    /// unlisted row.
    ///
    /// # Errors
    /// [`SidecarError::Lost`] for an object the store does not have; otherwise
    /// [`SidecarError`].
    pub async fn backfill(&self, v2: &[u8]) -> Result<Backfilled, SidecarError> {
        let filled = self.backfill_counted(v2, Single::Read).await;
        if filled.is_err() {
            self.counters.failed.add(1);
        }
        filled
    }

    /// [`Sidecars::backfill`] of `v2`, uncounted, the cells of its whole objects of one cell
    /// read or derived as `single` says.
    pub(super) async fn backfill_counted(
        &self,
        v2: &[u8],
        single: Single,
    ) -> Result<Backfilled, SidecarError> {
        let (list, tree, keys) = list_of(v2)?;
        let mut cells = match single {
            Single::Derive => single_cells(&list),
            Single::Read => BTreeMap::new(),
        };
        let asked = unknown(&keys, &cells);
        cells.extend(self.cells(&asked).await?);
        let unread = unknown(&keys, &cells);
        let read: Vec<(String, ObjectCells)> = stream::iter(unread)
            .map(|key| self.read_recorded(key))
            .buffered(READS_IN_FLIGHT)
            .try_collect()
            .await?;
        let mut done = Backfilled::default();
        for (key, row) in read {
            done.objects_read += 1;
            done.bytes_read += row.size;
            cells.insert(key, row);
        }
        let sidecar = key_of(&tree)?;
        self.write(v2, &sidecar, &cells).await?;
        let index = Arc::clone(&self.index);
        blocking(move || index.drop_unlisted(&tree)).await?;
        Ok(done)
    }

    /// The cells of the object `key`, read once ([`read_cells`]), counted and recorded.
    async fn read_recorded(&self, key: String) -> Result<(String, ObjectCells), SidecarError> {
        let object = object_key(&key)?;
        let read = read_cells(&*self.store, &object).await?;
        self.counters.objects_read.add(1);
        self.counters.bytes_read.add(read.size);
        let (index, owned, row) = (Arc::clone(&self.index), key.clone(), read.clone());
        blocking(move || index.record_cells(&owned, &row)).await?;
        Ok((key, read))
    }

    /// Records the cells of the object `key` whose bytes were just written or checked, as the
    /// writer hashed them: best effort, a failure is logged and the backfill reads it later.
    pub async fn record(&self, key: &ObjectKey, cells: ObjectCells) {
        let (index, owned) = (Arc::clone(&self.index), key.to_string());
        if let Err(error) = blocking(move || index.record_cells(&owned, &cells)).await {
            tracing::warn!(%key, %error, "the cells of an object written were not recorded: the backfill reads it");
        }
    }

    /// Records the cells of each object of `held` (its key, and the cells of the bytes the
    /// caller holds of it) the pack index has none of; how many it recorded. Cells already
    /// recorded are kept: the key is content-bound. The base tree's objects are recorded so as
    /// the frontend publishes it, as no other writer records theirs.
    ///
    /// An object of no bytes (an empty file of the base tree) has no cells, so it is passed
    /// over: nothing is asked or recorded for it and it is not counted. The pack index holds no
    /// row of size 0 ([`ObjectCells::checked`]), and no tree list names its key, as a file of
    /// size 0 has no key there, so no sidecar needs its cells.
    ///
    /// # Errors
    /// [`SidecarError::Index`]: the pack index failed. The cells recorded before it stay.
    pub async fn record_missing(
        &self,
        mut held: BTreeMap<String, ObjectCells>,
    ) -> Result<usize, SidecarError> {
        held.retain(|_, cells| cells.size > 0);
        let keys: Vec<String> = held.keys().cloned().collect();
        let found = self.cells(&keys).await?;
        let mut recorded = 0;
        for (key, cells) in held {
            if found.contains_key(&key) {
                continue;
            }
            let index = Arc::clone(&self.index);
            blocking(move || index.record_cells(&key, &cells)).await?;
            self.counters.cells_recorded.add(1);
            recorded += 1;
        }
        Ok(recorded)
    }

    /// [`Sidecars::record_missing`] of `held` in a task of its own, on the current Tokio
    /// runtime, so that the caller (the frontend's start, with the base tree's cells) does not
    /// wait on the pack index. The task logs how many it recorded, or why it stopped; the handle
    /// says when it ended.
    pub fn record_missing_later(
        &self,
        held: BTreeMap<String, ObjectCells>,
    ) -> tokio::task::JoinHandle<()> {
        let sidecars = self.clone();
        tokio::spawn(async move {
            match sidecars.record_missing(held).await {
                Ok(recorded) => {
                    tracing::info!(recorded, "recorded the cells of the base tree's objects")
                }
                Err(error) => {
                    tracing::warn!(%error, "the cells of the base tree's objects were not recorded: the sidecars' fill reads them");
                }
            }
        })
    }

    /// The recorded cells of each of `keys` that has some.
    async fn cells(&self, keys: &[String]) -> Result<BTreeMap<String, ObjectCells>, SidecarError> {
        let mut found = BTreeMap::new();
        for chunk in keys.chunks(MAX_BATCH) {
            let (index, batch) = (Arc::clone(&self.index), chunk.to_vec());
            let rows = blocking(move || index.object_cells(&batch)).await?;
            for (key, row) in chunk.iter().zip(rows) {
                if let Some(row) = row {
                    found.insert(key.clone(), row);
                }
            }
        }
        Ok(found)
    }

    /// Makes the sidecar of `v2` from `cells` (one for every key it names) and writes it to
    /// `sidecar`, create-only; then asks the nodes of the warm for it, if there is one.
    async fn write(
        &self,
        v2: &[u8],
        sidecar: &ObjectKey,
        cells: &BTreeMap<String, ObjectCells>,
    ) -> Result<(), SidecarError> {
        let bytes = tierstore_list::sidecar_from_v2(v2, |key| {
            cells.get(key).map(|row| PackInfo {
                cells: PackCells {
                    size: row.size,
                    digests: row.digests.clone(),
                },
                upload_part_size: 0,
                shared: false,
            })
        })?;
        store_object(&*self.store, &self.retry, sidecar, Bytes::from(bytes)).await?;
        self.counters.written.add(1);
        if let Some(warm) = &self.warm {
            // The asks run on their own; the write does not wait for them.
            drop(warm.ask(sidecar));
        }
        Ok(())
    }
}

/// The list `v2` opened, its tree id (the SHA-256 of its bytes) and the keys it names, sorted
/// and each once.
fn list_of(v2: &[u8]) -> Result<(TreeListV2<'_>, [u8; 32], Vec<String>), SidecarError> {
    let list = TreeListV2::open(v2).map_err(|error| SidecarError::NotAList(error.to_string()))?;
    let keys = list.keys().iter().map(|key| key.to_string()).collect();
    Ok((list, kbf_segments::sha256(v2).hash, keys))
}

/// The keys of `keys` that `known` has no cells of.
fn unknown(keys: &[String], known: &BTreeMap<String, ObjectCells>) -> Vec<String> {
    keys.iter()
        .filter(|key| !known.contains_key(*key))
        .cloned()
        .collect()
}

/// The cells of each object `list` names that is a whole object of one cell, which the list
/// itself gives, so no object is read and no cells need be recorded: a file whose span is
/// `[0, size)` of the key `cas/l/<sha256>`, `size` at most [`CELL_BYTES`], and whose own
/// SHA-256 in the list is that `<sha256>`. The key is content-bound (the object under it is the
/// bytes whose SHA-256 it names), so a span from its start with the same SHA-256 is the whole
/// object, its size is the span's, and its one cell's digest is the SHA-256 of all its bytes:
/// the key's. A span that starts past 0, is longer than a cell, names another key, or has
/// another SHA-256 (a prefix of the object) gives nothing; nor does a list the reader's walk
/// refuses (its keys are left to the recorded cells).
fn single_cells(list: &TreeListV2<'_>) -> BTreeMap<String, ObjectCells> {
    let keys = list.keys();
    let mut found = BTreeMap::new();
    let walked = list.check(&TreeLimits::default(), |span| {
        if span.offset != 0 || span.size > CELL_BYTES {
            return;
        }
        // The walk hands out only spans whose key number is one of the list's keys.
        let key = &keys[span.key as usize];
        let whole = key.strip_prefix("cas/l/").and_then(TreeDigest::from_hex);
        if whole == Some(span.sha256) {
            found.insert(
                key.to_string(),
                ObjectCells {
                    size: span.size,
                    digests: vec![*span.sha256.as_bytes()],
                },
            );
        }
    });
    match walked {
        Ok(_) => found,
        Err(_) => BTreeMap::new(),
    }
}

/// The key of the sidecar of the tree `tree`: `cas/l2/` and 64 hex digits, always a key.
fn key_of(tree: &[u8; 32]) -> Result<ObjectKey, SidecarError> {
    object_key(&tierstore_list::sidecar_key(tree))
}

/// `key` as an object key.
fn object_key(key: &str) -> Result<ObjectKey, SidecarError> {
    ObjectKey::new(key.to_owned()).map_err(|error| SidecarError::NotAList(error.to_string()))
}

/// The cells of the object `key`, read once from `store` in [`READ_WINDOW`] pieces fed to a
/// [`CellHasher`] as each arrives.
///
/// # Errors
/// [`SidecarError::Lost`] when the store has no object `key` (a HEAD that finds none, or a read
/// answered 404); [`SidecarError::Store`] when it fails or answers a read with another number of
/// bytes than were asked for.
pub async fn read_cells(
    store: &dyn LargeStore,
    key: &ObjectKey,
) -> Result<ObjectCells, SidecarError> {
    let lost = || SidecarError::Lost {
        key: key.to_string(),
    };
    let size = store.len(key).await?.ok_or_else(lost)?;
    let mut hasher = CellHasher::new();
    let mut offset = 0;
    while offset < size {
        let len = READ_WINDOW.min(size - offset);
        let piece = match store.read_range(key, offset, len).await {
            Err(ObjectStoreError::NotFound(_)) => return Err(lost()),
            other => other?,
        };
        if piece.len() as u64 != len {
            return Err(SidecarError::Store(ObjectStoreError::Body(format!(
                "{key}: {} bytes at {offset} where {len} were asked for",
                piece.len()
            ))));
        }
        hasher.update(&piece);
        offset += len;
    }
    let cells = hasher.finish();
    Ok(ObjectCells {
        size: cells.size,
        digests: cells.digests,
    })
}

/// Runs `work`, which blocks (a call of the pack index), on the runtime's blocking pool.
async fn blocking<T, F>(work: F) -> Result<T, PackIndexError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, PackIndexError> + Send + 'static,
{
    let joined = tokio::task::spawn_blocking(work).await;
    joined.unwrap_or_else(|broke| std::panic::resume_unwind(broke.into_panic()))
}

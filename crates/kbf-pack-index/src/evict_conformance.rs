//! The rules of [`crate::evict`], stated once for every index: the conformance suite of the
//! last use of a pack, the packs and tree lists an eviction ranks (`E1` to `E16`), over the same
//! [`PackBackend`] factory the pack index's suite uses, so the in-memory index and the Postgres
//! one run the same clauses. Every assertion message starts with its clause and says what a
//! wrong index would do. Time is the [`ManualClock`] the index is opened with; no clause reads
//! the wall clock.

use std::sync::Arc;
use std::time::Duration;

use crate::cells_conformance::cells;
use crate::conformance::{PackBackend, at, digest, packed, record, same, yes};
use crate::evict::{Cold, Evicted, Evicting, Held, HeldTree, TREE_WRITER, TreesHeld, USE_QUANTUM};
use crate::{BlobDigest, MAX_BATCH, NewPack, PackIndex, PackIndexError, micros};
use kbf_state::ManualClock;

/// Runs every clause against `backend`.
pub fn run_all<B: PackBackend>(backend: &B) {
    e1_held_counts_packs_and_trees_until_the_delete_is_done(backend);
    e2_the_coldest_come_by_last_use_then_record_order(backend);
    e3_the_unused_for_boundary_is_inclusive(backend);
    e4_a_lookup_is_a_use_of_the_packs_it_finds(backend);
    e5_a_use_within_the_quantum_is_not_written(backend);
    e6_recording_a_pack_again_is_a_use(backend);
    e7_a_touch_is_not_a_use(backend);
    e8_evicting_a_pack_forgets_its_rows_at_once(backend);
    e9_a_key_being_evicted_is_not_recorded(backend);
    e10_an_eviction_is_finished_once(backend);
    e11_the_evicting_list_is_oldest_first(backend);
    e12_the_lists_are_bounded(backend);
    e13_the_refusal_to_record_is_not_final(backend);
    e14_a_tree_list_is_held_ranked_and_evicted(backend);
    e15_the_tree_key_conflicts_as_a_pack_does(backend);
    e16_held_trees_are_recorded_unused_and_grown(backend);
}

const HOUR: Duration = Duration::from_secs(3600);

/// The `unused_for` of the clauses: ten minutes.
const UNUSED: Duration = Duration::from_secs(600);

const A: &str = "cas/f/w/1/1";
const B: &str = "cas/f/w/1/2";
const C: &str = "cas/f/w/1/3";
const TREE: &str = "cas/l/00ff";

/// The microsecond, the smallest step of the index's clock.
const MICRO: Duration = Duration::from_micros(1);

/// An index and its clock, an hour past the origin so that no time asked for is before it.
fn open<B: PackBackend>(backend: &B) -> (B::Index, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::default());
    let index = backend.open_index(Arc::clone(&clock));
    clock.advance(HOUR);
    (index, clock)
}

/// A tree list of `size` bytes: an object of no blobs, as its writer records it.
fn tree(key: &str, size: u64) -> NewPack {
    NewPack {
        key: key.to_owned(),
        writer: TREE_WRITER.to_owned(),
        size,
        blobs: Vec::new(),
    }
}

/// A pack of one blob of `size` bytes, so `size + 16` bytes long.
fn one(key: &str, n: u32, size: u64) -> NewPack {
    packed(key, "w", &[(n, size)])
}

fn cold(index: &dyn PackIndex, unused_for: Duration, limit: usize) -> Vec<Cold> {
    index.coldest(unused_for, true, limit).expect("coldest")
}

fn cold_keys(index: &dyn PackIndex, unused_for: Duration) -> Vec<String> {
    cold(index, unused_for, MAX_BATCH)
        .into_iter()
        .map(|c| c.key)
        .collect()
}

fn names(keys: &[&str]) -> Vec<String> {
    keys.iter().map(|k| (*k).to_owned()).collect()
}

fn held(index: &dyn PackIndex) -> Held {
    index.held().expect("held")
}

fn evict(index: &dyn PackIndex, key: &str, unused_for: Duration) -> Evicted {
    index.evict_pack(key, unused_for).expect("evict_pack")
}

fn evicting(index: &dyn PackIndex, limit: usize) -> Vec<Evicting> {
    index.evicting(limit).expect("evicting")
}

fn missing(index: &dyn PackIndex, digests: &[BlobDigest]) -> Vec<BlobDigest> {
    index.find_missing(digests).expect("checked")
}

/// What the index lists of the pack `key` as cold, or nothing when it does not.
fn entry(index: &dyn PackIndex, key: &str) -> Option<Cold> {
    cold(index, Duration::ZERO, MAX_BATCH)
        .into_iter()
        .find(|c| c.key == key)
}

/// The last use the index lists of the pack `key`.
fn used_of(index: &dyn PackIndex, key: &str) -> Option<i64> {
    entry(index, key).and_then(|c| c.used_us)
}

/// E1: `held` counts every recorded pack and every tree list, with the size of each (not the
/// sizes of the blobs in a pack on top), and nothing for an empty index. A pack forgotten by
/// `evict_pack` is still counted, as an evicting entry, until `evicted` says its object is
/// deleted: an index that stopped counting at the forget would show room the store does not have.
pub fn e1_held_counts_packs_and_trees_until_the_delete_is_done<B: PackBackend>(backend: &B) {
    let (index, clock) = open(backend);
    same(
        "E1 an empty index held something",
        held(&index),
        Held::default(),
    );
    record(&index, &one(A, 1, 10));
    record(&index, &packed(B, "w", &[(2, 20), (3, 30)]));
    record(&index, &tree(TREE, 100));
    same(
        "E1 held did not count two packs and a tree list by their sizes (26, 66 and 100 bytes)",
        held(&index),
        Held {
            objects: 3,
            bytes: 192,
        },
    );
    clock.advance(UNUSED);
    same(
        "E1 the eviction of a pack of one blob did not forget one row",
        evict(&index, A, UNUSED),
        Evicted::Forgotten { rows: 1 },
    );
    same(
        "E1 held stopped counting a pack that is forgotten but whose object is not deleted",
        held(&index),
        Held {
            objects: 3,
            bytes: 192,
        },
    );
    yes(
        "E1 evicted did not answer true for the entry",
        index.evicted(A).expect("evicted"),
    );
    same(
        "E1 held kept counting a pack whose delete is done",
        held(&index),
        Held {
            objects: 2,
            bytes: 166,
        },
    );
}

/// E2: `coldest` lists the packs by last use, oldest first, and a use moves a pack to the end:
/// a record sets the use to the clock, packs of one use come in the order they were recorded,
/// and a pack recorded first but used last is listed last. The entries say the key, the size,
/// that the object is no tree and the use as the clock read it. `limit` cuts the list.
pub fn e2_the_coldest_come_by_last_use_then_record_order<B: PackBackend>(backend: &B) {
    let (index, clock) = open(backend);
    record(&index, &one(A, 1, 10));
    record(&index, &one(B, 2, 10));
    let first = at(&clock);
    clock.advance(USE_QUANTUM * 2);
    record(&index, &one(C, 3, 10));
    let second = at(&clock);
    same(
        "E2 packs of one use did not come in the order they were recorded, the later use last",
        cold_keys(&index, Duration::ZERO),
        names(&[A, B, C]),
    );
    clock.advance(USE_QUANTUM * 2);
    same(
        "E2 the blob of the first pack was not found",
        missing(&index, &[digest(1, 10)]),
        Vec::new(),
    );
    let used = at(&clock);
    let listed = |key: &str, n: Option<i64>| Cold {
        key: key.to_owned(),
        size: 26,
        tree: false,
        used_us: n,
    };
    same(
        "E2 the pack recorded first and used last was not listed last, or an entry was wrong",
        cold(&index, Duration::ZERO, MAX_BATCH),
        vec![
            listed(B, Some(first)),
            listed(C, Some(second)),
            listed(A, Some(used)),
        ],
    );
    same(
        "E2 the limit did not cut the list to the coldest",
        cold(&index, Duration::ZERO, 2),
        vec![listed(B, Some(first)), listed(C, Some(second))],
    );
    same(
        "E2 a limit of nothing listed something",
        cold(&index, Duration::ZERO, 0),
        Vec::new(),
    );
}

/// E3: a pack used exactly `unused_for` ago is listed and one used a microsecond less ago is
/// not, with and without `never_used` (an index that always sets a use has no pack of none).
/// `evict_pack` has the same edge: a microsecond short of `unused_for` the pack is `Used`,
/// at `unused_for` it is forgotten.
pub fn e3_the_unused_for_boundary_is_inclusive<B: PackBackend>(backend: &B) {
    let (index, clock) = open(backend);
    record(&index, &one(A, 1, 10));
    clock.advance(UNUSED - MICRO);
    for never_used in [true, false] {
        same(
            "E3 a pack used a microsecond less than unused_for ago was listed",
            index.coldest(UNUSED, never_used, MAX_BATCH),
            Ok(Vec::new()),
        );
    }
    same(
        "E3 a pack used a microsecond less than unused_for ago was evicted",
        evict(&index, A, UNUSED),
        Evicted::Used,
    );
    clock.advance(MICRO);
    for never_used in [true, false] {
        let listed = index.coldest(UNUSED, never_used, MAX_BATCH);
        same(
            "E3 a pack used exactly unused_for ago was not listed",
            listed.map(|l| l.into_iter().map(|c| c.key).collect::<Vec<_>>()),
            Ok(names(&[A])),
        );
    }
    same(
        "E3 a pack used exactly unused_for ago was not evicted",
        evict(&index, A, UNUSED),
        Evicted::Forgotten { rows: 1 },
    );
}

/// E4: `find_missing` and `locate` are a use of the pack of every blob they find, and only of
/// those: a blob nobody recorded makes no pack used, and the answers are the ones they gave
/// before. Used packs move behind the ones not used.
pub fn e4_a_lookup_is_a_use_of_the_packs_it_finds<B: PackBackend>(backend: &B) {
    let (index, clock) = open(backend);
    record(&index, &packed(A, "w", &[(1, 10), (2, 20)]));
    record(&index, &one(B, 3, 30));
    let recorded = at(&clock);
    clock.advance(HOUR);
    same(
        "E4 find_missing did not answer the blob nobody recorded",
        missing(&index, &[digest(1, 10), digest(9, 9)]),
        vec![digest(9, 9)],
    );
    let found = at(&clock);
    same(
        "E4 find_missing did not set the use of the pack of the blob it found (and only that)",
        (used_of(&index, A), used_of(&index, B)),
        (Some(found), Some(recorded)),
    );
    same(
        "E4 the pack used last was not listed last",
        cold_keys(&index, Duration::ZERO),
        names(&[B, A]),
    );
    clock.advance(HOUR);
    let located = index
        .locate(&[digest(3, 30), digest(9, 9)])
        .expect("located");
    same(
        "E4 locate did not answer the blob it found and none for the blob nobody recorded",
        located.iter().map(Option::is_some).collect::<Vec<_>>(),
        vec![true, false],
    );
    let located_at = at(&clock);
    same(
        "E4 locate did not set the use of the pack of the blob it found (and only that)",
        (used_of(&index, A), used_of(&index, B)),
        (Some(found), Some(located_at)),
    );
    clock.advance(HOUR);
    same(
        "E4 a lookup of blobs nobody recorded answered one",
        missing(&index, &[digest(9, 9)]),
        vec![digest(9, 9)],
    );
    same(
        "E4 a lookup of blobs nobody recorded set the use of a pack",
        (used_of(&index, A), used_of(&index, B)),
        (Some(found), Some(located_at)),
    );
}

/// E5: a use is written at most once per quantum: a lookup that finds a pack used no longer
/// ago than `USE_QUANTUM` leaves its use alone (shown by the order, which a written use would
/// change), the edge is exact (a use of exactly the quantum is left, a microsecond older is
/// moved), and `locate` follows the same rule as `find_missing`.
pub fn e5_a_use_within_the_quantum_is_not_written<B: PackBackend>(backend: &B) {
    let (index, clock) = open(backend);
    record(&index, &one(A, 1, 10));
    let recorded = at(&clock);
    clock.advance(USE_QUANTUM);
    missing(&index, &[digest(1, 10)]);
    same(
        "E5 a use exactly one quantum after the last was written",
        used_of(&index, A),
        Some(recorded),
    );
    clock.advance(MICRO);
    missing(&index, &[digest(1, 10)]);
    let moved = at(&clock);
    same(
        "E5 a use a microsecond more than a quantum after the last was not written",
        used_of(&index, A),
        Some(moved),
    );
    clock.advance(Duration::from_secs(10));
    record(&index, &one(B, 2, 10));
    clock.advance(Duration::from_secs(20));
    missing(&index, &[digest(1, 10)]);
    same(
        "E5 find_missing within the quantum moved the pack behind one recorded later",
        cold_keys(&index, Duration::ZERO),
        names(&[A, B]),
    );
    index.locate(&[digest(1, 10)]).expect("located");
    same(
        "E5 locate within the quantum moved the pack behind one recorded later",
        cold_keys(&index, Duration::ZERO),
        names(&[A, B]),
    );
    same(
        "E5 a use within the quantum changed the pack's use",
        used_of(&index, A),
        Some(moved),
    );
}

/// E6: recording a pack again, as a client's retry does, is a use when the last is older than
/// the quantum, and not within it; it answers `created: false` and changes no row else.
pub fn e6_recording_a_pack_again_is_a_use<B: PackBackend>(backend: &B) {
    let (index, clock) = open(backend);
    let pack = one(A, 1, 10);
    record(&index, &pack);
    let first = at(&clock);
    clock.advance(Duration::from_secs(10));
    yes(
        "E6 a record of the same pack again answered that it was new",
        !record(&index, &pack).created,
    );
    same(
        "E6 a record again within the quantum changed the use",
        used_of(&index, A),
        Some(first),
    );
    clock.advance(USE_QUANTUM - Duration::from_secs(10));
    yes(
        "E6 a record of the same pack again answered that it was new",
        !record(&index, &pack).created,
    );
    same(
        "E6 a record again exactly one quantum after the use changed it",
        used_of(&index, A),
        Some(first),
    );
    clock.advance(MICRO);
    yes(
        "E6 a record of the same pack again answered that it was new",
        !record(&index, &pack).created,
    );
    same(
        "E6 a record again more than a quantum after the use did not set it",
        used_of(&index, A),
        Some(at(&clock)),
    );
}

/// E7: `touch` is not a use: it writes the blob's touch time and the pack's last use stays,
/// so a pack whose blobs are touched all day (to keep the blobs alive for compaction) still
/// goes cold.
pub fn e7_a_touch_is_not_a_use<B: PackBackend>(backend: &B) {
    let (index, clock) = open(backend);
    record(&index, &one(A, 1, 10));
    let recorded = at(&clock);
    clock.advance(USE_QUANTUM * 2);
    same(
        "E7 touch did not answer the one blob it touched",
        index.touch(&[digest(1, 10)]),
        Ok(1),
    );
    same(
        "E7 touch set the last use of the pack",
        used_of(&index, A),
        Some(recorded),
    );
    let located = index.locate(&[digest(1, 10)]).expect("located");
    same(
        "E7 touch did not set the touch time of the blob",
        located
            .first()
            .and_then(|l| l.as_ref())
            .map(|l| l.last_touch_us),
        Some(at(&clock)),
    );
}

/// E8: `evict_pack` answers `NotRecorded` for a key nobody recorded and `Used` (changing
/// nothing) for a pack used within `unused_for`; otherwise at once it removes the pack's row
/// and every blob row that points into it (and no row that points into another pack), and
/// the row of cells of its key (and no other's), counting the blob rows. Its blobs are then
/// missing, the pack is no longer listed as cold, its bytes are still held and the entry is
/// listed as evicting, and a second evict of the key is `NotRecorded`.
pub fn e8_evicting_a_pack_forgets_its_rows_at_once<B: PackBackend>(backend: &B) {
    let (index, clock) = open(backend);
    same(
        "E8 a key nobody recorded was not NotRecorded",
        evict(&index, "cas/f/none", Duration::ZERO),
        Evicted::NotRecorded,
    );
    record(&index, &packed(B, "w", &[(2, 20), (3, 30)]));
    record(&index, &packed(A, "w", &[(1, 10), (2, 20)]));
    let (mine, other) = (cells(100, 1), cells(100, 7));
    index.record_cells(A, &mine).expect("cells of the pack");
    index.record_cells(C, &other).expect("cells of another");
    let before = (held(&index), cold(&index, Duration::ZERO, MAX_BATCH));
    same(
        "E8 a pack used just now was evicted",
        evict(&index, A, UNUSED),
        Evicted::Used,
    );
    clock.advance(UNUSED - MICRO);
    same(
        "E8 a pack used a microsecond within unused_for was evicted",
        evict(&index, A, UNUSED),
        Evicted::Used,
    );
    same(
        "E8 a refused eviction changed what is held or listed",
        (held(&index), cold(&index, Duration::ZERO, MAX_BATCH)),
        before,
    );
    same(
        "E8 a refused eviction removed the cells of the key",
        index.object_cells(&names(&[A])),
        Ok(vec![Some(mine)]),
    );
    clock.advance(MICRO);
    same(
        "E8 the eviction did not count the one blob row that points into the pack",
        evict(&index, A, UNUSED),
        Evicted::Forgotten { rows: 1 },
    );
    same("E8 the pack still had its row", index.pack(A), Ok(None));
    yes(
        "E8 the other pack lost its row",
        index.pack(B).expect("read").is_some(),
    );
    same(
        "E8 the blob of the pack was not missing, or a blob of another pack was",
        missing(&index, &[digest(1, 10), digest(2, 20), digest(3, 30)]),
        vec![digest(1, 10)],
    );
    same(
        "E8 the evicted pack was still listed as cold",
        cold_keys(&index, Duration::ZERO),
        names(&[B]),
    );
    same(
        "E8 the bytes of the evicted pack (46) were not held with the other pack's (66)",
        held(&index),
        Held {
            objects: 2,
            bytes: 112,
        },
    );
    same(
        "E8 the evicting entry was not the key, the size and that it is no tree",
        evicting(&index, 10),
        vec![Evicting {
            key: A.to_owned(),
            size: 46,
            tree: false,
        }],
    );
    same(
        "E8 the cells of the evicted key stayed, or the cells of another key went",
        index.object_cells(&names(&[A, C])),
        Ok(vec![None, Some(other)]),
    );
    same(
        "E8 a second eviction of the key was not NotRecorded",
        evict(&index, A, UNUSED),
        Evicted::NotRecorded,
    );
}

/// E9: a key being evicted is not recorded: the same pack again and a pack of other contents
/// are both `Evicting` (naming the key), and nothing is written: no row, no blob row, no
/// change to what is held or evicting. Another key is recorded as usual. Once `evicted` has
/// said the object is deleted the key is recorded anew.
pub fn e9_a_key_being_evicted_is_not_recorded<B: PackBackend>(backend: &B) {
    let (index, clock) = open(backend);
    let pack = one(A, 1, 10);
    record(&index, &pack);
    clock.advance(UNUSED);
    evict(&index, A, UNUSED);
    let evicting_a = Err(PackIndexError::Evicting { key: A.to_owned() });
    same(
        "E9 the same pack under a key being evicted was recorded",
        index.record_pack(&pack),
        evicting_a.clone(),
    );
    same(
        "E9 a pack of other contents under a key being evicted was recorded or was a conflict",
        index.record_pack(&packed(A, "w2", &[(4, 40)])),
        evicting_a,
    );
    same(
        "E9 a refused record wrote the pack or a blob",
        (
            index.pack(A),
            missing(&index, &[digest(1, 10), digest(4, 40)]),
        ),
        (Ok(None), vec![digest(1, 10), digest(4, 40)]),
    );
    same(
        "E9 a refused record changed what is held or evicting",
        (held(&index), evicting(&index, 10).len()),
        (
            Held {
                objects: 1,
                bytes: 26,
            },
            1,
        ),
    );
    yes(
        "E9 another key was refused while a key was being evicted",
        record(&index, &one(B, 2, 20)).created,
    );
    yes(
        "E9 evicted did not answer true",
        index.evicted(A).expect("evicted"),
    );
    yes(
        "E9 the key was not recorded anew once its object was deleted",
        record(&index, &pack).created,
    );
    same(
        "E9 the blob of the pack recorded anew was still missing",
        missing(&index, &[digest(1, 10)]),
        Vec::new(),
    );
}

/// E10: `evicted` removes the entry and answers true once, false for the same key again and
/// for a key never evicted, and what is held then no longer counts the object.
pub fn e10_an_eviction_is_finished_once<B: PackBackend>(backend: &B) {
    let (index, clock) = open(backend);
    record(&index, &one(A, 1, 10));
    record(&index, &one(B, 2, 20));
    clock.advance(UNUSED);
    evict(&index, A, UNUSED);
    yes(
        "E10 evicted answered true for a key never evicted",
        !index.evicted(B).expect("evicted"),
    );
    yes(
        "E10 evicted answered true for a key that is not recorded at all",
        !index.evicted("cas/f/none").expect("evicted"),
    );
    yes(
        "E10 evicted did not answer true for the entry",
        index.evicted(A).expect("evicted"),
    );
    yes(
        "E10 evicted answered true twice for one entry",
        !index.evicted(A).expect("evicted"),
    );
    same(
        "E10 the finished entry was still listed, or its object still counted in what is held",
        (evicting(&index, 10), held(&index)),
        (
            Vec::new(),
            Held {
                objects: 1,
                bytes: 36,
            },
        ),
    );
}

/// E11: `evicting` lists the entries oldest first by when they were forgotten, those forgotten
/// at one time by key, cut by `limit`; finishing the first leaves the others in order. An entry
/// says whether its object is a tree list.
pub fn e11_the_evicting_list_is_oldest_first<B: PackBackend>(backend: &B) {
    let (index, clock) = open(backend);
    let (x, y, z) = ("cas/l/0001", "cas/f/y", "cas/f/z");
    record(&index, &tree(x, 100));
    record(&index, &one(y, 1, 10));
    record(&index, &one(z, 2, 10));
    clock.advance(UNUSED);
    evict(&index, z, UNUSED);
    clock.advance(Duration::from_secs(1));
    evict(&index, x, UNUSED);
    evict(&index, y, UNUSED);
    let entry = |key: &str, size: u64, tree: bool| Evicting {
        key: key.to_owned(),
        size,
        tree,
    };
    let (ez, ey, ex) = (
        entry(z, 26, false),
        entry(y, 26, false),
        entry(x, 100, true),
    );
    same(
        "E11 the entries were not the oldest forgotten first, the ones of one time by key",
        evicting(&index, 10),
        vec![ez.clone(), ey.clone(), ex.clone()],
    );
    same(
        "E11 the limit did not cut the list to the oldest",
        evicting(&index, 2),
        vec![ez, ey.clone()],
    );
    index.evicted(z).expect("evicted");
    same(
        "E11 finishing the oldest changed the order of the rest",
        evicting(&index, 10),
        vec![ey, ex],
    );
}

/// E12: the lists are bounded as every batch is: `coldest` and `evicting` take `MAX_BATCH`
/// and refuse one more with `TooMany` saying both numbers.
pub fn e12_the_lists_are_bounded<B: PackBackend>(backend: &B) {
    let (index, _) = open(backend);
    record(&index, &one(A, 1, 10));
    same(
        "E12 coldest refused a limit of MAX_BATCH or listed the pack twice",
        index
            .coldest(Duration::ZERO, true, MAX_BATCH)
            .map(|l| l.len()),
        Ok(1),
    );
    same(
        "E12 evicting refused a limit of MAX_BATCH",
        index.evicting(MAX_BATCH),
        Ok(Vec::new()),
    );
    let too_many = PackIndexError::TooMany {
        given: MAX_BATCH + 1,
        max: MAX_BATCH,
    };
    same(
        "E12 coldest took one more than MAX_BATCH",
        index.coldest(Duration::ZERO, true, MAX_BATCH + 1),
        Err(too_many.clone()),
    );
    same(
        "E12 evicting took one more than MAX_BATCH",
        index.evicting(MAX_BATCH + 1),
        Err(too_many),
    );
}

/// E13: the refusal to record a key being evicted says so in words an operator can act on
/// (the key, and that it records again once the object is deleted), and is not final: a repeat
/// of the record passes once the delete is done.
pub fn e13_the_refusal_to_record_is_not_final<B: PackBackend>(backend: &B) {
    let (index, clock) = open(backend);
    let pack = one(A, 1, 10);
    record(&index, &pack);
    clock.advance(UNUSED);
    evict(&index, A, UNUSED);
    let refused = index.record_pack(&pack).expect_err("refused");
    same(
        "E13 the refusal's message was not the one that names the key",
        refused.to_string(),
        "pack index: the object under \"cas/f/w/1/1\" is being evicted; it can be recorded again once it is deleted"
            .to_owned(),
    );
    yes(
        "E13 the refusal of a key being evicted was final, so a client would not retry it",
        !refused.is_final(),
    );
}

/// E14: a tree list (a record of no blobs by the tree writer) is held with its size, listed by
/// `coldest` as a tree among packs in the order of its use, and evicted like a pack with no blob
/// rows to count; its entry says it is a tree. Recording it again is not new and is a use.
pub fn e14_a_tree_list_is_held_ranked_and_evicted<B: PackBackend>(backend: &B) {
    let (index, clock) = open(backend);
    yes(
        "E14 a tree list was not recorded as new",
        record(&index, &tree(TREE, 100)).created,
    );
    let first = at(&clock);
    clock.advance(USE_QUANTUM * 2);
    record(&index, &one(A, 1, 10));
    let second = at(&clock);
    same(
        "E14 held did not count the tree list's 100 bytes and the pack's 26",
        held(&index),
        Held {
            objects: 2,
            bytes: 126,
        },
    );
    let listed = |key: &str, size: u64, tree: bool, used: i64| Cold {
        key: key.to_owned(),
        size,
        tree,
        used_us: Some(used),
    };
    same(
        "E14 the tree list was not listed as a tree, or the pack was listed as one",
        cold(&index, Duration::ZERO, MAX_BATCH),
        vec![listed(TREE, 100, true, first), listed(A, 26, false, second)],
    );
    clock.advance(USE_QUANTUM * 2);
    yes(
        "E14 recording the tree list again answered that it was new",
        !record(&index, &tree(TREE, 100)).created,
    );
    same(
        "E14 recording the tree list again did not move it behind the pack",
        cold_keys(&index, Duration::ZERO),
        names(&[A, TREE]),
    );
    clock.advance(UNUSED);
    same(
        "E14 the eviction of a tree list had rows to forget",
        evict(&index, TREE, UNUSED),
        Evicted::Forgotten { rows: 0 },
    );
    same(
        "E14 the evicting entry of the tree list did not say it is a tree",
        evicting(&index, 10),
        vec![Evicting {
            key: TREE.to_owned(),
            size: 100,
            tree: true,
        }],
    );
}

/// E15: a tree key conflicts as a pack's does: a larger size or a pack of blobs under it is a
/// `Conflict` naming the key and changes nothing. A smaller size is the same list (a held list's
/// size counts its sidecar, E16): recorded before, and nothing changed.
pub fn e15_the_tree_key_conflicts_as_a_pack_does<B: PackBackend>(backend: &B) {
    let (index, _) = open(backend);
    record(&index, &tree(TREE, 100));
    let conflict = Err(PackIndexError::Conflict {
        key: TREE.to_owned(),
    });
    same(
        "E15 a tree list of another size under the key was not a conflict",
        index.record_pack(&tree(TREE, 101)),
        conflict.clone(),
    );
    same(
        "E15 a pack of blobs under a tree list's key was not a conflict",
        index.record_pack(&one(TREE, 1, 10)),
        conflict,
    );
    yes(
        "E15 a tree list offered at less than its recorded size was not the same list",
        !record(&index, &tree(TREE, 99)).created,
    );
    same(
        "E15 a conflicting record changed the tree list",
        (held(&index), index.pack(TREE).map(|p| p.map(|p| p.size))),
        (
            Held {
                objects: 1,
                bytes: 100,
            },
            Ok(Some(100)),
        ),
    );
}

/// E16: `hold_trees` records each key no object is recorded under as a tree list of the size
/// given, written at the time given and of no use: `held` counts it, and `coldest` lists it
/// only when objects of no use are asked for, before every object of a use, judged by when it
/// was written, and the oldest written first though it was recorded after a newer one. A
/// recorded tree list grows to a larger size and keeps its size for a smaller
/// one, and its writer's record at the list's own size is still the same list. A pack of blobs
/// and a key being evicted are left as they are, the first of a key given twice is taken, and
/// more than `MAX_BATCH` is refused with `TooMany`.
pub fn e16_held_trees_are_recorded_unused_and_grown<B: PackBackend>(backend: &B) {
    let (index, clock) = open(backend);
    record(&index, &one(A, 1, 10));
    record(&index, &tree(TREE, 100));
    record(&index, &one(C, 3, 10));
    clock.advance(UNUSED);
    same(
        "E16 the pack to be evicted was not forgotten",
        evict(&index, C, UNUSED),
        Evicted::Forgotten { rows: 1 },
    );
    let (one_list, two_list) = ("cas/l/01", "cas/l/02");
    let now = at(&clock);
    let minutes = |n: u64| micros(Duration::from_secs(n * 60));
    let (newer, older) = (now - minutes(30), now - minutes(40));
    let held_tree = |key: &str, size: u64, written_us: i64| HeldTree {
        key: key.to_owned(),
        size,
        written_us,
    };
    same(
        "E16 the holds recorded or grew another count than the two new lists and the grown one",
        index.hold_trees(&[
            held_tree(one_list, 50, newer),
            held_tree(two_list, 60, older),
            held_tree(one_list, 70, newer),
            held_tree(TREE, 130, newer),
            held_tree(A, 500, newer),
            held_tree(C, 40, newer),
        ]),
        Ok(TreesHeld {
            recorded: 2,
            grown: 1,
        }),
    );
    same(
        "E16 held did not count the pack, the grown list, the two new lists and the evicting pack",
        held(&index),
        Held {
            objects: 5,
            bytes: 26 + 130 + 50 + 60 + 26,
        },
    );
    same(
        "E16 a smaller size, or the same, changed a held list",
        index.hold_trees(&[held_tree(TREE, 120, newer), held_tree(one_list, 50, newer)]),
        Ok(TreesHeld::default()),
    );
    let unused = |key: &str, size: u64| Cold {
        key: key.to_owned(),
        size,
        tree: true,
        used_us: None,
    };
    same(
        "E16 the held lists were listed though objects of no use were not asked for",
        index
            .coldest(Duration::ZERO, false, MAX_BATCH)
            .map(|c| c.into_iter().map(|c| c.key).collect::<Vec<_>>()),
        Ok(names(&[A, TREE])),
    );
    let listed = cold(&index, Duration::ZERO, MAX_BATCH);
    same(
        "E16 the listing did not have the two held lists, the pack and the tree list",
        listed.len(),
        4,
    );
    same(
        "E16 the held lists did not come first, of no use, at the sizes given, the list written \
         40 minutes ago before the one written 30 minutes ago and recorded first",
        listed[..2].to_vec(),
        vec![unused(two_list, 60), unused(one_list, 50)],
    );
    same(
        "E16 a held list was not judged by when it was written",
        cold_keys(&index, Duration::from_secs(35 * 60)),
        names(&[two_list]),
    );
    yes(
        "E16 the writer's record of a grown list at its own size was not the same list",
        !record(&index, &tree(TREE, 100)).created,
    );
    same(
        "E16 a held list written before the age asked was not evicted",
        evict(&index, two_list, Duration::from_secs(35 * 60)),
        Evicted::Forgotten { rows: 0 },
    );
    let many = vec![held_tree(one_list, 50, newer); MAX_BATCH + 1];
    same(
        "E16 more than MAX_BATCH lists were held",
        index.hold_trees(&many),
        Err(PackIndexError::TooMany {
            given: MAX_BATCH + 1,
            max: MAX_BATCH,
        }),
    );
}

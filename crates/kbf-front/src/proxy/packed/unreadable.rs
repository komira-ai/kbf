//! The blobs a read found the pack of without their bytes: the index has a row for each, and
//! the store answered that the pack is gone or shorter than the row says.
//!
//! The index keeps such a row until the packs' loss guard confirms the absence, some ten
//! minutes after the first look (`kbf_pack::LossGuard`): a store whose volume server restarts
//! answers "not found" for an object it still holds. Until then the row alone would have
//! FindMissingBlobs call the blob held while every read of it (an Execute's read of its Action,
//! Command or Directories among them) finds nothing; a client that checks first would upload
//! nothing and be refused MISSING again. So a blob a read found so is marked here, and while it
//! is marked:
//!
//! - [`Packs::missing`](super::Packs::missing) (FindMissingBlobs, an Execute's check of its
//!   input files, an action-cache hit's check) lists it as missing, so a client uploads it again;
//! - an upload of it ([`Packs::put`](super::Packs::put)) drops its row first, so the packer
//!   packs it again and the row names the new pack (the packer skips a blob the index has a
//!   row for, and the first row of a blob wins).
//!
//! A mark is cleared when a read finds the blob (the store is back), when a read finds the index
//! has no row for it (the pack was forgotten), and when an upload of it has been stored. The
//! marks are this process's own, like the loss guard's notes; their number is bounded
//! ([`MAX_UNREADABLE`]): past it the oldest mark goes, and its blob is reported held from its
//! row again until the next read of it finds it gone once more.
//!
//! Only reads of packed blobs mark: a blob over [`Packs::max_blob_bytes`], an object of its own,
//! is checked by its length where FindMissingBlobs answers (`super::large`), and a read of one
//! the store does not give is UNAVAILABLE, not a refusal for a blob not held.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use kbf_pack_index::{BlobDigest, MAX_BATCH, PackIndex, PackIndexError};
use kbf_types::Digest;
use tonic::Status;

use super::store::{Packs, index_failed, offload, to_index};
use crate::metrics::Families;

impl Packs {
    /// A read of `digest` found its pack without its bytes (`kbf_pack::Fetch::Lost`): when the
    /// index forgot the pack, the blob has no row and its mark goes; otherwise the blob is
    /// marked. Returns whether it was marked just now.
    pub(super) fn lost(&self, digest: &Digest, forgotten: bool) -> bool {
        let blob = to_index(digest);
        if forgotten {
            self.unreadable.clear(&[blob]);
            return false;
        }
        let marked = self.unreadable.mark(blob);
        if marked {
            // Counted as a removal of the blob's row is (`Packs::losses`): a walk of an input
            // tree that began before the mark and found the blob held is not believed after it.
            self.loss.damaged();
        }
        self.metrics.unreadable_marked.add(u64::from(marked));
        marked
    }

    /// `absent`, the digests among `asked` the index has no row for, with every digest of
    /// `asked` marked unreadable added, in the order asked.
    pub(super) fn with_unreadable(&self, asked: &[Digest], absent: Vec<Digest>) -> Vec<Digest> {
        if self.unreadable.is_empty() {
            return absent;
        }
        let blobs: Vec<BlobDigest> = asked.iter().map(to_index).collect();
        let marked = self.unreadable.marked(&blobs);
        if marked.is_empty() {
            return absent;
        }
        let lacking: BTreeSet<Digest> = absent.into_iter().collect();
        let mut listed = 0;
        let absent = asked
            .iter()
            .filter(|digest| {
                let unreadable = !lacking.contains(*digest) && marked.contains(&to_index(digest));
                listed += u64::from(unreadable);
                unreadable || lacking.contains(*digest)
            })
            .copied()
            .collect();
        self.metrics.unreadable_listed.add(listed);
        absent
    }

    /// Drops from the index the row of each of `digests` that is marked unreadable, before an
    /// upload of them packs them: the packer skips a blob the index has a row for, so the
    /// upload would otherwise store nothing and leave the row naming the pack the store does not
    /// give. A row another upload moved to a pack of its own a moment before is dropped too, and
    /// this upload packs the blob once more: a copy, never a blob left unreadable.
    ///
    /// # Errors
    /// UNAVAILABLE when the index fails (the upload fails with it, its blobs still marked).
    pub(super) async fn drop_unreadable_rows(&self, digests: &[BlobDigest]) -> Result<(), Status> {
        let marked: Vec<BlobDigest> = self.unreadable.marked(digests).into_iter().collect();
        if marked.is_empty() {
            return Ok(());
        }
        let (index, loss) = (Arc::clone(&self.index), Arc::clone(&self.loss));
        // Counted before the drops and again once they have returned, on the blocking call, as a
        // damaged read's drop is: a walk of an input tree believes what it found held only while
        // the count stays the same (`Packs::losses`).
        self.loss.damaged();
        let dropped = offload(move || {
            let dropped = drop_rows(&*index, &marked);
            loss.damaged();
            dropped
        })
        .await
        .map_err(index_failed)?;
        self.metrics.unreadable_rows_dropped.add(dropped);
        Ok(())
    }

    /// Appends the gauge of the blobs marked unreadable to `out`.
    pub(super) fn render_unreadable(&self, out: &mut String) {
        let mut families = Families(std::mem::take(out));
        families.gauge(
            "kbf_pack_unreadable_blobs",
            "Blobs marked unreadable now: a read found their pack without their bytes, so \
             FindMissingBlobs lists them until a read finds them or an upload stores them again",
            self.unreadable.len() as u64,
        );
        *out = families.0;
    }
}

/// Drops the row of each of `digests` from `index`, where it still names the pack it names
/// when looked up here. Returns how many rows were dropped.
fn drop_rows(index: &dyn PackIndex, digests: &[BlobDigest]) -> Result<u64, PackIndexError> {
    let mut dropped = 0;
    for chunk in digests.chunks(MAX_BATCH) {
        let located = index.locate(chunk)?;
        for (digest, at) in chunk.iter().zip(located) {
            if let Some(at) = at {
                dropped += u64::from(index.drop_location(digest, &at.pack_key)?);
            }
        }
    }
    Ok(dropped)
}

/// The most blobs marked unreadable at once: 65 536. Each mark is a digest held twice (by
/// digest and by age) with a sequence number, a few MiB in all at most.
pub(crate) const MAX_UNREADABLE: usize = 1 << 16;

/// The blobs marked unreadable. See the module.
#[derive(Debug)]
pub(crate) struct Unreadable {
    /// The most marks kept ([`MAX_UNREADABLE`] unless a test says otherwise); at least one.
    cap: usize,
    /// How many marks there are, read without the lock: a read or a FindMissingBlobs that finds
    /// none (the usual case) takes no lock at all.
    count: AtomicUsize,
    marks: Mutex<Marks>,
}

/// The marks, by digest and by the order they were made in.
#[derive(Debug, Default)]
struct Marks {
    by_digest: BTreeMap<BlobDigest, u64>,
    by_age: BTreeMap<u64, BlobDigest>,
    next: u64,
}

impl Default for Unreadable {
    fn default() -> Self {
        Self::with_cap(MAX_UNREADABLE)
    }
}

impl Unreadable {
    /// Marks kept up to `cap` at once (at least one).
    pub(crate) fn with_cap(cap: usize) -> Self {
        Self {
            cap: cap.max(1),
            count: AtomicUsize::new(0),
            marks: Mutex::default(),
        }
    }

    /// Marks `digest`, dropping the oldest mark when there are [`MAX_UNREADABLE`] already.
    /// Returns whether it was not marked before.
    pub(crate) fn mark(&self, digest: BlobDigest) -> bool {
        let mut marks = self.lock();
        if marks.by_digest.contains_key(&digest) {
            return false;
        }
        let full = marks.by_digest.len() >= self.cap;
        if let Some((_, oldest)) = full.then(|| marks.by_age.pop_first()).flatten() {
            marks.by_digest.remove(&oldest);
        }
        let seq = marks.next;
        marks.next += 1;
        marks.by_digest.insert(digest, seq);
        marks.by_age.insert(seq, digest);
        self.count.store(marks.by_digest.len(), Ordering::Relaxed);
        true
    }

    /// Clears the marks of `digests`; a digest not marked is passed over.
    pub(crate) fn clear(&self, digests: &[BlobDigest]) {
        if self.is_empty() {
            return;
        }
        let mut marks = self.lock();
        for digest in digests {
            if let Some(seq) = marks.by_digest.remove(digest) {
                marks.by_age.remove(&seq);
            }
        }
        self.count.store(marks.by_digest.len(), Ordering::Relaxed);
    }

    /// The digests among `digests` that are marked.
    pub(crate) fn marked(&self, digests: &[BlobDigest]) -> BTreeSet<BlobDigest> {
        if self.is_empty() {
            return BTreeSet::new();
        }
        let marks = self.lock();
        digests
            .iter()
            .filter(|digest| marks.by_digest.contains_key(*digest))
            .copied()
            .collect()
    }

    /// How many blobs are marked.
    pub(crate) fn len(&self) -> usize {
        self.count.load(Ordering::Relaxed)
    }

    /// Whether no blob is marked, read without the lock.
    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn lock(&self) -> MutexGuard<'_, Marks> {
        self.marks.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(n: u8) -> BlobDigest {
        BlobDigest {
            hash: [n; 32],
            size: u64::from(n) + 1,
        }
    }

    /// Asserts what a mark is: a blob marked is among the marked until it is cleared, a second
    /// mark of it changes nothing, and clearing a blob not marked (or clearing with no marks at
    /// all) is passed over.
    #[test]
    fn a_mark_holds_until_cleared() {
        let marks = Unreadable::default();
        marks.clear(&[digest(1)]);
        assert!(marks.marked(&[digest(1)]).is_empty());

        assert!(marks.mark(digest(1)));
        assert!(!marks.mark(digest(1)), "marked twice");
        assert!(marks.mark(digest(2)));
        let asked = [digest(1), digest(2), digest(3)];
        assert_eq!(marks.marked(&asked), BTreeSet::from([digest(1), digest(2)]));
        assert_eq!(marks.len(), 2);

        marks.clear(&[digest(1), digest(3)]);
        assert_eq!(marks.marked(&asked), BTreeSet::from([digest(2)]));
        assert_eq!(marks.len(), 1);
    }

    /// Asserts the bound: past the most marks the oldest mark goes, and only it; a cap of none
    /// keeps one mark.
    #[test]
    fn past_the_bound_the_oldest_mark_goes() {
        let marks = Unreadable::with_cap(2);
        for n in 1..=3 {
            assert!(marks.mark(digest(n)));
        }
        let asked = [digest(1), digest(2), digest(3)];
        assert_eq!(marks.marked(&asked), BTreeSet::from([digest(2), digest(3)]));
        assert_eq!(marks.len(), 2);

        let one = Unreadable::with_cap(0);
        assert!(one.mark(digest(1)));
        assert!(one.mark(digest(2)));
        assert_eq!(one.marked(&asked), BTreeSet::from([digest(2)]));
        assert_eq!(MAX_UNREADABLE, Unreadable::default().cap);
    }
}

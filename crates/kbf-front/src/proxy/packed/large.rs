//! Large blobs in the packs' object store, for a frontend that has no storage node.
//!
//! A blob over [`Packs::max_blob_bytes`] is never packed. Where there are storage nodes it goes
//! to them; a frontend without nodes (`crate::Backend::stored`) writes it itself as the object
//! `cas/l/<sha256 lowercase hex>`, the key tierstore's job reads and the large-object backfill
//! use, and records it in the pack index as a pack of one blob at offset 0 whose length is the
//! object's. The index is then the one place that says what is held, whatever the size, and a
//! read is the ranged read of the object that a read of any pack is.
//!
//! **Write** ([`Packs::put_large`]). The index is asked first: a blob it has is held and nothing
//! is read from the client. Otherwise one HEAD of the key: an object of the right length is
//! present (the key is content-bound, so whoever wrote it wrote these bytes) and only the row is
//! recorded. No object, or one of another length, is a content-bound streamed put of exactly
//! the blob's size ([`ObjectStore::put_stream_content_bound`](kbf_objstore::ObjectStore)): the
//! store is given the digest and refuses a body that is not it, and an object of another length
//! is replaced on the condition that it is still the one the store judged. A store can keep a
//! put whose body was cut short as the bytes that came, 0 of them when it failed before the
//! first (SeaweedFS 4.54 does, for a put that names no digest), and such an object under the key
//! would refuse every create-only write after it: the digest keeps it from being made, and the
//! replace mends one that was. The bytes are hashed as they pass and the put is given the blob
//! one piece behind, so the store has not received its last byte until the digest has checked:
//! bytes that are not the digest end the body in an error. The row is recorded only after the
//! object is stored whole: an object the store kept as it was, by its own HEAD or because
//! another write made the key first, is recorded only once a HEAD finds it of the blob's length,
//! and one of another length is refused, as a store that cannot replace an object leaves it. A
//! row never points at an object that is not there; a crash between the two leaves an object no
//! row names, which the next write of the blob records.
//!
//! **Held** ([`Packs::missing_checked`], FindMissingBlobs). A large blob the index has a row for
//! is held only while the store has its object whole: the object's length is asked of the store
//! (one HEAD per blob, at most [`MAX_LARGE_CHECKS`] blobs per question, [`HEADS_IN_FLIGHT`] at
//! once, each within [`LARGE_CHECK_TIMEOUT`]), and an object shorter than the blob (a write the
//! store kept cut short) is an absence of it for the packs' loss guard ([`Packs::absent`]), which
//! has the index forget it once a second look some time later confirms it. The blob is then
//! missing, and the client uploads it again, which replaces the object. Nothing on the farm reads
//! a large blob through the frontend for a job (tierstore reads `cas/l/` itself), so without this
//! no read would ever tell the guard. An object the store does not have at all is left to the
//! reads, as before. A length the store does not answer, or not in time, and a blob past the
//! first [`MAX_LARGE_CHECKS`], are answered from the row.
//!
//! **Read** ([`Packs::read_large`]). The range is read from the object in windows of
//! [`READ_WINDOW_BYTES`] and sent as it is read; when the range is the whole blob it is hashed on
//! the way and its last window is sent only once the digest checked. Bytes that are not the
//! digest end the stream UNAVAILABLE in place of the last window and the location is dropped
//! from the index. A range of part of a blob is not checked: the object is content-bound and
//! only ever written whole after a check. An object the store does not have, or whose window
//! it refuses with a server error once the retries are spent, ends the stream UNAVAILABLE and
//! goes to the packs' loss guard, which has the index forget the object once a second look
//! some time later confirms it ([`Packs::absent`], [`Packs::unreadable`]).

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt as _;
use futures::future::OptionFuture;
use futures::stream::{self, BoxStream};
use kbf_objstore::{BodyStream, ByteRange, ContentBoundPut, ObjectKey, ObjectStoreError};
use kbf_pack::is_unreadable;
use kbf_pack_index::{Location, NewPack, PackBlob};
use kbf_types::Digest;
use sha2::{Digest as _, Sha256};
use tonic::Status;

use super::Packs;
use super::store::{from_index, index_failed, offload, to_index};
use crate::READ_WINDOW_BYTES;
use crate::action_tree::HEADS_IN_FLIGHT;

/// The pieces of a large blob as a client sends them, or the client's own error.
pub type Pieces = BoxStream<'static, Result<Bytes, Status>>;

/// The windows of a range of a large blob, or the failure that ended it.
pub type LargeRead = BoxStream<'static, Result<Bytes, Status>>;

/// The most large blobs of one FindMissingBlobs whose objects are asked for their length: the
/// digests of a question are the client's, so the HEADs one makes are bounded without trusting
/// them. A large blob past them is answered from its row.
const MAX_LARGE_CHECKS: usize = 64;

/// How long the length of one large blob's object is waited for (the store's own retries
/// included) before the blob is answered from its row: a store that does not answer does not
/// hold FindMissingBlobs up.
const LARGE_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// The key a large blob is stored under.
#[must_use]
pub fn large_key(digest: &Digest) -> String {
    let mut key = String::from("cas/l/");
    for byte in digest.hash {
        key.push_str(&format!("{byte:02x}"));
    }
    key
}

impl Packs {
    /// Where the blob `digest` lies, of any size: the row of the index, `None` when it has none.
    /// ([`Packs::locate`] answers `None` for a blob over [`Packs::max_blob_bytes`], which it
    /// never reads.)
    ///
    /// # Errors
    /// UNAVAILABLE when the index fails.
    pub async fn locate_stored(&self, digest: &Digest) -> Result<Option<Location>, Status> {
        let wanted = vec![to_index(digest)];
        let index = Arc::clone(&self.index);
        let located = offload(move || index.locate(&wanted)).await;
        let mut found = located.map_err(index_failed)?;
        Ok(found.pop().flatten())
    }

    /// The bytes `[offset, end)` of the stored blob `digest`, as a stream of windows; `None`
    /// when the index has no row for it. `end` is at most the blob's size.
    ///
    /// # Errors
    /// UNAVAILABLE when the index failed; later failures are items of the stream (the object
    /// could not be read or is shorter than the row says, or the whole blob is not its digest).
    pub async fn read_large(
        &self,
        digest: &Digest,
        offset: u64,
        end: u64,
    ) -> Result<Option<LargeRead>, Status> {
        let Some(location) = self.locate_stored(digest).await? else {
            return Ok(None);
        };
        let key = ObjectKey::new(&location.pack_key)
            .map_err(|e| Status::unavailable(format!("the index names the key {e}")))?;
        let reading = Reading {
            packs: self.clone(),
            digest: *digest,
            key,
            base: location.offset,
            pos: offset,
            end,
            hasher: (offset == 0 && end == digest.size_bytes).then(Sha256::new),
            pack_key: location.pack_key,
        };
        Ok(Some(
            stream::unfold(Some(reading), |state| async move {
                let state = state?;
                match state.next().await {
                    Ok(Some((window, rest))) => Some((Ok(window), rest)),
                    Ok(None) => None,
                    Err(status) => Some((Err(status), None)),
                }
            })
            .boxed(),
        ))
    }

    /// The digests among `asked` that are not held, in the order asked: those the index has no
    /// row for ([`Packs::missing`]), and a large blob (over [`Packs::max_blob_bytes`]) whose row
    /// the index forgot because the store does not have its object whole (the module's
    /// **Held**). FindMissingBlobs answers this, so a client uploads such a blob again.
    ///
    /// # Errors
    /// UNAVAILABLE when the index fails.
    pub async fn missing_checked(&self, asked: &[Digest]) -> Result<Vec<Digest>, Status> {
        let absent = self.missing(asked).await?;
        let lacking: BTreeSet<Digest> = absent.iter().copied().collect();
        let large: BTreeSet<Digest> = (asked.iter())
            .filter(|digest| !self.fits(digest) && !lacking.contains(digest))
            .copied()
            .collect();
        let gone: BTreeSet<Digest> = stream::iter(large.into_iter().take(MAX_LARGE_CHECKS))
            .map(|digest| async move { self.large_gone(&digest).await.then_some(digest) })
            .buffer_unordered(HEADS_IN_FLIGHT)
            .filter_map(std::future::ready)
            .collect()
            .await;
        if gone.is_empty() {
            return Ok(absent);
        }
        Ok((asked.iter())
            .filter(|digest| lacking.contains(digest) || gone.contains(digest))
            .copied()
            .collect())
    }

    /// Whether the index forgot the large blob `digest` because the store has its object shorter
    /// than the blob ([`Packs::large_forgotten`]), asked within [`LARGE_CHECK_TIMEOUT`]. A length
    /// not answered, or not in time, and a failure of the index are not a forget.
    async fn large_gone(&self, digest: &Digest) -> bool {
        let check = self.large_forgotten(digest);
        match tokio::time::timeout(LARGE_CHECK_TIMEOUT, check).await {
            Ok(Ok(forgotten)) => forgotten,
            Ok(Err(status)) => {
                tracing::warn!(blob = %digest, %status, "a large blob's object could not be checked: answered from its row");
                false
            }
            Err(_) => {
                tracing::warn!(blob = %digest, "a large blob's object was not checked in time: answered from its row");
                false
            }
        }
    }

    /// The check of [`Packs::large_gone`], unbounded in time: an object the store has shorter
    /// than the blob is an absence of it for the packs' loss guard ([`Packs::absent`]), whose
    /// answer this is. An object of the blob's length, or longer, and one the store does not have
    /// at all (which the reads of it tell the guard, as before), are left as they are: a length
    /// asked here does not clear what a read noted.
    ///
    /// # Errors
    /// UNAVAILABLE when the index fails, or the store does not answer the length.
    async fn large_forgotten(&self, digest: &Digest) -> Result<bool, Status> {
        // A row gone since the index was asked (another forget) is no forget of this one's.
        let located = self.locate_stored(digest).await?;
        let checked = located.map(|location| self.short_forgotten(location, digest));
        Ok(OptionFuture::from(checked)
            .await
            .transpose()?
            .unwrap_or(false))
    }

    /// Whether the index forgot the pack `location` names, the large blob `digest`'s place,
    /// because the store has the object shorter than the blob's end ([`Packs::absent`]).
    ///
    /// # Errors
    /// UNAVAILABLE when the store does not answer the length.
    async fn short_forgotten(&self, location: Location, digest: &Digest) -> Result<bool, Status> {
        let end = location.offset.saturating_add(digest.size_bytes);
        match self.object_len(&location.pack_key).await? {
            Some(len) if len < end => Ok(self.absent(&location.pack_key, end).await.forgotten()),
            _ => Ok(false),
        }
    }

    /// Stores the blob `digest` (over [`Packs::max_blob_bytes`], or any other) as the object
    /// [`large_key`] from `pieces`, as it arrives, and records it in the index. Nothing is held
    /// whole. A blob the index already has is held: `open` is not called, so nothing is read.
    ///
    /// # Errors
    /// INVALID_ARGUMENT when the pieces `open` gives are not exactly the digest's bytes (nothing is stored);
    /// the client's own error when a piece is one; UNAVAILABLE when the object store or the
    /// index fails, or an object of another length is under the key and the store did not
    /// replace it.
    pub async fn put_large(
        &self,
        digest: &Digest,
        open: impl FnOnce() -> Pieces + Send,
    ) -> Result<(), Status> {
        if self.locate_stored(digest).await?.is_some() {
            return Ok(());
        }
        let name = large_key(digest);
        let key = ObjectKey::new(&name)
            .map_err(|e| Status::unavailable(format!("the key of {digest}: {e}")))?;
        let failed = |e: &dyn std::fmt::Display| Status::unavailable(format!("object store: {e}"));
        let held = self.store.len(&key).await.map_err(|e| failed(&e))?;
        if held != Some(digest.size_bytes) {
            let refused = Arc::new(Mutex::new(None));
            let body = verified(open(), *digest, Arc::clone(&refused));
            let size = digest.size_bytes;
            let written = self
                .store
                .put_stream_content_bound(&key, size, body, digest.hash);
            let put = written.await;
            let refusal = refused
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            if let Some(status) = refusal {
                return Err(status);
            }
            match put {
                Ok(ContentBoundPut::Created) => {}
                Ok(ContentBoundPut::Replaced { size }) => {
                    tracing::warn!(blob = %digest, replaced_bytes = size, "a large blob's object of another length was replaced");
                }
                // Kept as it was: recorded only if it is the blob's length.
                Ok(ContentBoundPut::Existed) => self.whole(&key, digest).await?,
                Err(e) => {
                    self.metrics.write_failures.add(1);
                    tracing::warn!(error = %e, blob = %digest, "a large blob was not stored");
                    return Err(failed(&e));
                }
            }
        }
        let pack = NewPack {
            key: name,
            writer: self.writer.clone(),
            size: digest.size_bytes,
            blobs: vec![PackBlob {
                digest: to_index(digest),
                offset: 0,
            }],
        };
        let index = Arc::clone(&self.index);
        let recorded = offload(move || index.record_pack(&pack)).await;
        recorded.map_err(index_failed)?;
        self.metrics.writes.add(1);
        self.metrics.written_bytes.add(digest.size_bytes);
        self.metrics.written_blobs.add(1);
        Ok(())
    }

    /// Checks that the object `key`, which a write left as the store had it, is the blob
    /// `digest`'s length.
    ///
    /// # Errors
    /// UNAVAILABLE when the store does not answer, has no object, or has one of another length,
    /// which is not replaced.
    async fn whole(&self, key: &ObjectKey, digest: &Digest) -> Result<(), Status> {
        let held = self.store.len(key).await;
        match held.map_err(|e| Status::unavailable(format!("object store: {e}")))? {
            Some(len) if len == digest.size_bytes => Ok(()),
            held => Err(Status::unavailable(format!(
                "object {key} is {}, not the {} bytes of {digest}: not replaced",
                held.map_or_else(|| "absent".to_owned(), |len| format!("{len} bytes")),
                digest.size_bytes
            ))),
        }
    }
}

/// One read of a range of a large blob, a window per step.
struct Reading {
    packs: Packs,
    digest: Digest,
    key: ObjectKey,
    pack_key: String,
    /// Where the blob starts in the object.
    base: u64,
    pos: u64,
    end: u64,
    /// The hash of the bytes read so far, when the range is the whole blob.
    hasher: Option<Sha256>,
}

impl Reading {
    /// The next window and the state after it, `None` at the end of the range.
    async fn next(mut self) -> Result<Option<(Bytes, Option<Self>)>, Status> {
        let Some(range) = ByteRange::new(
            self.base + self.pos,
            READ_WINDOW_BYTES.min(self.end.saturating_sub(self.pos)),
        ) else {
            return Ok(None);
        };
        let wanted = range.size();
        let window = match self.packs.store.read_range(&self.key, range).await {
            Ok(window) => window,
            Err(e) if is_absent(&e) => return Err(self.lost(e.to_string()).await),
            Err(e) if is_unreadable(&e) => return Err(self.unreadable(range, e).await),
            Err(e) => {
                self.packs.metrics.read_errors.add(1);
                return Err(Status::unavailable(format!(
                    "reading {} from the object store: {e}",
                    self.digest
                )));
            }
        };
        if window.len() as u64 != wanted {
            return Err(self
                .lost("it is shorter than the index says".to_owned())
                .await);
        }
        self.pos += wanted;
        let through = self.base.saturating_add(self.pos);
        self.packs.loss.held(&self.pack_key, through);
        self.packs.metrics.read_bytes.add(wanted);
        if let Some(hasher) = &mut self.hasher {
            hasher.update(&window);
        }
        if self.pos < self.end {
            return Ok(Some((window, Some(self))));
        }
        // The last window is sent only once the whole blob has checked.
        if let Some(hasher) = self.hasher.take() {
            let hash: [u8; 32] = hasher.finalize().into();
            if hash != self.digest.hash {
                return Err(self.damaged().await);
            }
        }
        self.packs.metrics.reads.add(1);
        Ok(Some((window, None)))
    }

    /// The failure of a blob whose object the store does not have, or has shorter than the index
    /// says (`why`): the absence goes to the packs' guard ([`Packs::absent`]), which has the
    /// index forget the pack once a second look, some time after the first absence, confirms
    /// it, so the blob is missing and a client uploads it again. The read is UNAVAILABLE either
    /// way: a client that asks again is answered NOT_FOUND once the row is gone.
    async fn lost(&self, why: String) -> Status {
        self.packs.metrics.lost.add(1);
        let end = self.base.saturating_add(self.digest.size_bytes);
        let loss = self.packs.absent(&self.pack_key, end).await;
        tracing::warn!(blob = %self.digest, ?loss, "a large blob's object is absent from the store");
        Status::unavailable(format!(
            "the object of {} could not be read: {why}",
            self.digest
        ))
    }

    /// The failure of a read of the window `range` that the store refused with a server error
    /// (`error`), its retries spent: told to the packs' guard ([`Packs::unreadable`]), which
    /// has the index forget the object once a second look, some time after, confirms that the
    /// store still does not give those bytes, so the blob is missing and a client uploads it
    /// again. The read is UNAVAILABLE either way: a client that asks again is answered
    /// NOT_FOUND once the row is gone.
    async fn unreadable(&self, range: ByteRange, error: ObjectStoreError) -> Status {
        self.packs.metrics.read_errors.add(1);
        let loss = self.packs.unreadable(&self.key, range).await;
        tracing::warn!(blob = %self.digest, ?loss, %error, "a large blob's object could not be read");
        Status::unavailable(format!(
            "reading {} from the object store: {error}",
            self.digest
        ))
    }

    /// The failure of a blob whose object is other bytes than its digest: the row is dropped,
    /// so the blob is missing and a client uploads it again.
    async fn damaged(&self) -> Status {
        let digest = to_index(&self.digest);
        let (index, pack_key) = (Arc::clone(&self.packs.index), self.pack_key.clone());
        let loss = Arc::clone(&self.packs.loss);
        // Counted before the drop and again once it has returned, on the blocking call, so that
        // a read dropped while it runs still counts its end (`kbf_pack::LossGuard::found`).
        self.packs.loss.damaged();
        let dropped = offload(move || {
            let dropped = index.drop_location(&digest, &pack_key);
            loss.damaged();
            dropped
        })
        .await;
        self.packs.metrics.digest_mismatches.add(1);
        self.packs
            .metrics
            .locations_dropped
            .add(u64::from(dropped.unwrap_or(false)));
        tracing::error!(blob = %from_index(&digest), "an object holds other bytes than its digest: not served");
        Status::unavailable(format!(
            "blob {} is stored as other bytes than its digest",
            self.digest
        ))
    }
}

/// Whether the store answered that it does not have the bytes asked for (the object is gone,
/// or ends before the range starts), as opposed to failing to answer.
pub(super) fn is_absent(error: &ObjectStoreError) -> bool {
    matches!(
        error,
        ObjectStoreError::NotFound(_) | ObjectStoreError::InvalidRange { .. }
    )
}

/// `pieces` as the body of a put of the blob `digest`: each piece handed on one piece late and
/// the last only once the bytes have hashed to the digest, so the put cannot have received the
/// whole blob before it is checked. A refusal (the client's error, more bytes than the digest
/// names, fewer, or other bytes) is left in `refused` and ends the body with an error.
fn verified(pieces: Pieces, digest: Digest, refused: Arc<Mutex<Option<Status>>>) -> BodyStream {
    let start = (pieces, Sha256::new(), 0_u64, None::<Bytes>);
    let refuse = move |status: Status| {
        let why = status.message().to_owned();
        refused
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get_or_insert(status);
        Some((Err(ObjectStoreError::Body(why)), None))
    };
    stream::unfold(Some(start), move |state| {
        let refuse = refuse.clone();
        async move {
            let (mut pieces, mut hasher, mut received, mut behind) = state?;
            loop {
                match pieces.next().await {
                    Some(Ok(piece)) if piece.is_empty() => {}
                    Some(Ok(piece)) => {
                        received += piece.len() as u64;
                        if received > digest.size_bytes {
                            let more =
                                format!("more than the {} bytes {digest} names", digest.size_bytes);
                            return refuse(Status::invalid_argument(more));
                        }
                        hasher.update(&piece);
                        if let Some(held) = behind.replace(piece) {
                            let rest = (pieces, hasher, received, behind);
                            return Some((Ok(held), Some(rest)));
                        }
                    }
                    Some(Err(status)) => return refuse(status),
                    None => {
                        if received != digest.size_bytes {
                            let why = format!(
                                "{received} bytes were sent for {digest}, which names {}",
                                digest.size_bytes
                            );
                            return refuse(Status::invalid_argument(why));
                        }
                        let hash: [u8; 32] = hasher.finalize().into();
                        if hash != digest.hash {
                            let why = format!("blob {digest}: the data is of another digest");
                            return refuse(Status::invalid_argument(why));
                        }
                        // A blob of a size of at least one byte has a last piece.
                        return behind.map(|last| (Ok(last), None));
                    }
                }
            }
        }
    })
    .boxed()
}

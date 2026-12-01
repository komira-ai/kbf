//! The store as the engine needs it: a `LargeStore` over an object store, and the listing the
//! scan of every tree list and the pass over the older manifests need.

use std::sync::Arc;

use bytes::Bytes;
use futures::future::BoxFuture;
use kbf_front::large_backfill::LargeStore;
use kbf_objstore::s3::S3Store;
use kbf_objstore::{
    BodyStream, ByteRange, KeyPrefix, ListToken, ObjectKey, ObjectStore, ObjectStoreError, PageSize,
};

/// A [`LargeStore`] over the object store `S`: the bucket the frontends write their packs and
/// tree lists to.
pub struct Bucket<S: ObjectStore> {
    store: Arc<S>,
}

impl<S: ObjectStore> Bucket<S> {
    /// The calls of the engine over `store`.
    #[must_use]
    pub fn new(store: Arc<S>) -> Self {
        Self { store }
    }
}

impl<S: ObjectStore> LargeStore for Bucket<S> {
    fn len<'a>(
        &'a self,
        key: &'a ObjectKey,
    ) -> BoxFuture<'a, Result<Option<u64>, ObjectStoreError>> {
        Box::pin(self.store.len(key))
    }

    fn put<'a>(
        &'a self,
        key: &'a ObjectKey,
        len: u64,
        body: BodyStream,
    ) -> BoxFuture<'a, Result<(), ObjectStoreError>> {
        Box::pin(self.store.put_stream(key, len, body))
    }

    fn read_range<'a>(
        &'a self,
        key: &'a ObjectKey,
        offset: u64,
        len: u64,
    ) -> BoxFuture<'a, Result<Bytes, ObjectStoreError>> {
        match ByteRange::new(offset, len) {
            Some(range) => Box::pin(self.store.get_range(key, range)),
            None => Box::pin(std::future::ready(Err(ObjectStoreError::Unsupported(
                "a read of no bytes",
            )))),
        }
    }

    fn delete<'a>(&'a self, key: &'a ObjectKey) -> BoxFuture<'a, Result<(), ObjectStoreError>> {
        Box::pin(self.store.delete(key))
    }
}

/// One object of a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    /// The object's key.
    pub key: ObjectKey,
    /// The object's size in bytes.
    pub size: u64,
    /// When the store says the object was written, in milliseconds since the Unix epoch, or
    /// `None` from a listing that gives no times. A create-only write of a key the store holds
    /// changes nothing, so this is the time of the first write.
    pub written_ms: Option<u64>,
}

/// One page of a listing, in ascending key order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    /// The objects of the page.
    pub objects: Vec<Listed>,
    /// Whether the store holds keys after the page's last.
    pub more: bool,
}

/// What the scan needs of the store besides the [`LargeStore`] calls: a page of the keys under
/// a prefix.
pub trait Lister: Send + Sync {
    /// Up to 1000 of the keys under `prefix`, in ascending order, starting after the key
    /// `after` (which need not exist) or at the first.
    fn page<'a>(
        &'a self,
        prefix: &'a str,
        after: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Listing, ObjectStoreError>>;
}

/// The two views of the store a run is given: the engine's calls, and the listing.
pub struct Stores {
    /// What the engine reads and writes through.
    pub store: Arc<dyn LargeStore>,
    /// What the scan lists through.
    pub lister: Arc<dyn Lister>,
}

/// A prefix or key the store refuses is an error of the call, not a panic.
fn refused(error: impl std::fmt::Display) -> ObjectStoreError {
    ObjectStoreError::Protocol(format!("a listing key the store refuses: {error}"))
}

/// A key or prefix of a listing, checked.
fn listing_args(
    prefix: &str,
    after: Option<&str>,
) -> Result<(KeyPrefix, Option<ListToken>), ObjectStoreError> {
    let prefix = KeyPrefix::new(prefix).map_err(refused)?;
    let token = after
        .map(ObjectKey::new)
        .transpose()
        .map_err(refused)?
        .map(|key| ListToken::after(&key));
    Ok((prefix, token))
}

/// The listing of a store that gives no write times: every [`Listed::written_ms`] is `None`.
impl<S: ObjectStore> Lister for Bucket<S> {
    fn page<'a>(
        &'a self,
        prefix: &'a str,
        after: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Listing, ObjectStoreError>> {
        Box::pin(async move {
            let (prefix, token) = listing_args(prefix, after)?;
            let page = self
                .store
                .list(&prefix, token.as_ref(), PageSize::MAX)
                .await?;
            Ok(Listing {
                objects: page
                    .objects
                    .into_iter()
                    .map(|info| Listed {
                        key: info.key,
                        size: info.size,
                        written_ms: None,
                    })
                    .collect(),
                more: page.next.is_some(),
            })
        })
    }
}

/// The listing of an S3 store with the time it says each object was written
/// (`ListObjectsV2`'s `LastModified`), which the pass over the older manifests reads.
pub struct Stamped {
    store: Arc<S3Store>,
}

impl Stamped {
    /// The listing of `store`.
    #[must_use]
    pub fn new(store: Arc<S3Store>) -> Self {
        Self { store }
    }
}

impl Lister for Stamped {
    fn page<'a>(
        &'a self,
        prefix: &'a str,
        after: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Listing, ObjectStoreError>> {
        Box::pin(async move {
            let (prefix, token) = listing_args(prefix, after)?;
            let page = self
                .store
                .list_stamped(&prefix, token.as_ref(), PageSize::MAX)
                .await;
            page.map(|page| Listing {
                objects: page
                    .objects
                    .into_iter()
                    .map(|object| Listed {
                        key: object.key,
                        size: object.size,
                        written_ms: Some(object.modified_millis),
                    })
                    .collect(),
                more: page.next.is_some(),
            })
        })
    }
}

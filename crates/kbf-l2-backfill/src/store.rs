//! The store as the engine needs it: a `LargeStore` over an object store, and the listing the
//! scan of every tree list needs.

use std::sync::Arc;

use bytes::Bytes;
use futures::future::BoxFuture;
use kbf_front::large_backfill::LargeStore;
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
}

/// One object of a listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    /// The object's key.
    pub key: ObjectKey,
    /// The object's size in bytes.
    pub size: u64,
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

impl<S: ObjectStore> Lister for Bucket<S> {
    fn page<'a>(
        &'a self,
        prefix: &'a str,
        after: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Listing, ObjectStoreError>> {
        Box::pin(async move {
            let prefix = KeyPrefix::new(prefix).map_err(refused)?;
            let token = after
                .map(ObjectKey::new)
                .transpose()
                .map_err(refused)?
                .map(|key| ListToken::after(&key));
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
                    })
                    .collect(),
                more: page.next.is_some(),
            })
        })
    }
}

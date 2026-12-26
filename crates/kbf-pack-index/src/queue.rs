//! The pack index's calls on their way to its connections ([`Queued`]).
//!
//! Today a call goes straight on to the index, and so to the state store's pool of connections,
//! which fails it when every connection stays in use for the pool's checkout wait. [`Queued`]
//! passes each call on as it comes.

use std::marker::PhantomData;
use std::sync::Arc;
use std::time::Duration;

use kbf_state::Clock;

use crate::action::ActionEntry;
use crate::share::Share;
use crate::{BlobDigest, Location, PackIndexError};

mod forward;

/// The calls of the index `inner`, passed on as they come.
pub struct Queued<I> {
    inner: I,
    share: Share,
    locates: Pending<Vec<BlobDigest>, Vec<Option<Location>>>,
    missing: Pending<Vec<BlobDigest>, Vec<BlobDigest>>,
    actions: Pending<BlobDigest, Option<ActionEntry>>,
}

/// How the calls of a [`Queued`] index take turns at its connections.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueStats {
    /// The connections the calls take turns at, and where the number came from.
    pub share: Share,
    /// The calls that have a connection now.
    pub in_use: usize,
    /// The calls waiting now.
    pub waiting: usize,
    /// The calls that waited.
    pub waits: u64,
    /// The time those calls waited, added up.
    pub waited: Duration,
    /// The calls answered by another call's statement.
    pub coalesced: u64,
}

/// The calls asking the same rows. Today none are joined.
struct Pending<K, T>(PhantomData<fn() -> (K, T)>);

impl<K, T> Pending<K, T> {
    fn new() -> Pending<K, T> {
        Pending(PhantomData)
    }
}

impl<I> Queued<I> {
    /// The calls of `inner`, which has `share`'s connections.
    #[must_use]
    pub fn new(inner: I, share: Share, clock: Arc<dyn Clock>) -> Queued<I> {
        let _ = clock;
        Queued {
            inner,
            share,
            locates: Pending::new(),
            missing: Pending::new(),
            actions: Pending::new(),
        }
    }

    /// The index the calls are passed on to.
    #[must_use]
    pub fn inner(&self) -> &I {
        &self.inner
    }

    /// How the calls take turns: today none waits.
    #[must_use]
    pub fn stats(&self) -> QueueStats {
        QueueStats {
            share: self.share,
            in_use: 0,
            waiting: 0,
            waits: 0,
            waited: Duration::ZERO,
            coalesced: 0,
        }
    }

    /// Runs `call` at once.
    fn in_turn<T>(&self, call: impl FnOnce() -> T) -> T {
        call()
    }

    /// Runs `call` at once.
    fn shared<K, T>(
        &self,
        pending: &Pending<K, T>,
        key: K,
        call: impl FnOnce() -> Result<T, PackIndexError>,
    ) -> Result<T, PackIndexError> {
        let _ = (pending, key);
        call()
    }
}

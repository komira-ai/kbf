//! Stand-ins for tests of a burst of calls against the state store's pool of connections:
//! [`Crowded`], an in-memory index behind a stand-in of that pool, and [`Ticks`], a manual clock
//! whose reads a test can wait for.
//!
//! [`Crowded`] has a few connections and lends one to each call for as long as the call runs.
//! A call that finds every one in use waits for one, as the store's pool does: it gets the
//! first that comes back, or, once it has waited the store's checkout wait ([`CHECKOUT_WAIT`])
//! by the stand-in clock, it fails with the store's own words. The wait is judged when the test
//! says the clock has moved ([`Crowded::tick`]), never by the wall clock. A test can make the
//! next calls keep their connection until it lets them go ([`Crowded::hold`]), wait until they
//! hold it ([`Crowded::wait_held`]), and make the next call to get a connection panic
//! ([`Crowded::panic_next`]).
//!
//! Behind the stand-in pool stands a stand-in server, which takes as many connections as the
//! test gives it room for ([`Crowded::room`]; no bound until it is given one). The pool opens a
//! connection only when none it has opened is free, and keeps every one it opened; one the
//! server has no room for is refused with the store's words for a server that has too many
//! (SQLSTATE 53300), and a test can wait for the refusals ([`Crowded::wait_refused`]).
//!
//! Every wait of these stand-ins reads the clock when it begins, and so does a wait of
//! [`crate::queue::Queued`]: [`Ticks::wait_past`] is how a test knows a call is waiting.
//!
//! Test support (feature `test-support`).

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use kbf_state::{Clock, ManualClock, StoreError, StoreTime};

use crate::action::{ActionEntry, ActionPut, ActionStore};
use crate::memory::MemoryPackIndex;
use crate::{BlobDigest, Location, NewPack, PackIndex, PackIndexError, PackInfo, Recorded};

/// How long the state store's pool lets a call wait for a connection before it fails it: its
/// default checkout wait.
pub const CHECKOUT_WAIT: Duration = Duration::from_secs(10);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A manual clock that counts its reads, so that a test can wait for the next one.
#[derive(Debug, Default)]
pub struct Ticks {
    clock: ManualClock,
    reads: Mutex<u64>,
    read: Condvar,
}

impl Ticks {
    /// Moves the clock on by `by`.
    pub fn advance(&self, by: Duration) {
        self.clock.advance(by);
    }

    /// How many times the clock has been read.
    #[must_use]
    pub fn reads(&self) -> u64 {
        *lock(&self.reads)
    }

    /// Blocks until the clock has been read more than `seen` times in all.
    pub fn wait_past(&self, seen: u64) {
        let reads = lock(&self.reads);
        let waited = self.read.wait_while(reads, |reads| *reads <= seen);
        drop(waited.unwrap_or_else(PoisonError::into_inner));
    }
}

impl Clock for Ticks {
    fn now(&self) -> StoreTime {
        let now = self.clock.now();
        *lock(&self.reads) += 1;
        self.read.notify_all();
        now
    }
}

/// A call waiting for a connection of [`Crowded`].
struct Waiting {
    id: u64,
    began: StoreTime,
    /// Its wait ran out at a [`Crowded::tick`]: it fails when it wakes.
    out: bool,
}

/// What [`Crowded`]'s connections are doing.
#[derive(Default)]
struct Crowd {
    in_use: usize,
    most_in_use: usize,
    /// How many of the next calls keep their connection until let go.
    to_hold: usize,
    /// How many calls in all have kept their connection until let go.
    holds: usize,
    let_go: usize,
    /// The next call to get a connection panics.
    panic_next: bool,
    waiting: Vec<Waiting>,
    next: u64,
    /// The calls that got a connection, by name, in the order they got it.
    entered: Vec<&'static str>,
    /// The connections the pool has opened, free or lent; it keeps every one.
    opened: usize,
    /// The connections the server takes in all; `None` takes any number.
    room: Option<usize>,
    /// The connections the server refused for having no room.
    refused: usize,
}

/// An in-memory index behind a stand-in of the state store's pool of `places` connections.
pub struct Crowded {
    inner: MemoryPackIndex,
    places: usize,
    clock: Arc<Ticks>,
    crowd: Mutex<Crowd>,
    changed: Condvar,
}

impl Crowded {
    /// An empty in-memory index behind `places` connections, whose waits `clock` judges.
    #[must_use]
    pub fn new(places: usize, clock: Arc<Ticks>) -> Crowded {
        Crowded {
            inner: MemoryPackIndex::new(Arc::new(ManualClock::default())),
            places,
            clock,
            crowd: Mutex::new(Crowd::default()),
            changed: Condvar::new(),
        }
    }

    /// The next `n` calls to get a connection keep it until [`Crowded::let_go`] lets them go.
    pub fn hold(&self, n: usize) {
        lock(&self.crowd).to_hold += n;
    }

    /// Lets `n` of the calls that hold a connection go on.
    pub fn let_go(&self, n: usize) {
        lock(&self.crowd).let_go += n;
        self.changed.notify_all();
    }

    /// Blocks until at least `n` calls in all, since the index was made, have kept their
    /// connection until let go: the ones let go since count too.
    pub fn wait_held(&self, n: usize) {
        let crowd = lock(&self.crowd);
        let held = self.changed.wait_while(crowd, |crowd| crowd.holds < n);
        drop(held.unwrap_or_else(PoisonError::into_inner));
    }

    /// Gives the server room for `connections` in all, those the pool has opened included: a
    /// connection the pool opens past them is refused.
    pub fn room(&self, connections: usize) {
        lock(&self.crowd).room = Some(connections);
    }

    /// The connections the pool has opened.
    #[must_use]
    pub fn opened(&self) -> usize {
        lock(&self.crowd).opened
    }

    /// The connections the server has refused.
    #[must_use]
    pub fn refused(&self) -> usize {
        lock(&self.crowd).refused
    }

    /// Blocks until the server has refused at least `n` connections in all.
    pub fn wait_refused(&self, n: usize) {
        let crowd = lock(&self.crowd);
        let refused = self.changed.wait_while(crowd, |crowd| crowd.refused < n);
        drop(refused.unwrap_or_else(PoisonError::into_inner));
    }

    /// The next call to get a connection panics, once it has it.
    pub fn panic_next(&self) {
        lock(&self.crowd).panic_next = true;
    }

    /// How many calls wait for a connection now.
    #[must_use]
    pub fn waiting(&self) -> usize {
        lock(&self.crowd).waiting.len()
    }

    /// The most connections that were in use at once.
    #[must_use]
    pub fn most_in_use(&self) -> usize {
        lock(&self.crowd).most_in_use
    }

    /// The calls that got a connection, by the name of the index's call, in the order they got
    /// it.
    #[must_use]
    pub fn entered(&self) -> Vec<&'static str> {
        lock(&self.crowd).entered.clone()
    }

    /// Ends, by the clock as it reads now, the wait of every call that has waited
    /// [`CHECKOUT_WAIT`] or longer: each fails as the store's pool fails it.
    pub fn tick(&self) {
        let now = self.clock.now();
        let mut crowd = lock(&self.crowd);
        for waiting in &mut crowd.waiting {
            if now.since(waiting.began) >= CHECKOUT_WAIT {
                waiting.out = true;
            }
        }
        drop(crowd);
        self.changed.notify_all();
    }

    /// `call` on a connection: one free now, else the first that comes back before the wait
    /// runs out.
    fn call<T>(
        &self,
        name: &'static str,
        call: impl FnOnce() -> Result<T, PackIndexError>,
    ) -> Result<T, PackIndexError> {
        self.take(name)?;
        let _back = Back(self);
        let panics = std::mem::take(&mut lock(&self.crowd).panic_next);
        assert!(!panics, "the stand-in panics in {name}, as the test asked");
        self.keep_if_held();
        call()
    }

    fn take(&self, name: &'static str) -> Result<(), PackIndexError> {
        let mut crowd = lock(&self.crowd);
        if crowd.in_use >= self.places {
            let id = crowd.next;
            crowd.next += 1;
            let began = self.clock.now();
            crowd.waiting.push(Waiting {
                id,
                began,
                out: false,
            });
            crowd = self
                .changed
                .wait_while(crowd, |crowd| {
                    crowd.in_use >= self.places && !ran_out(crowd, id)
                })
                .unwrap_or_else(PoisonError::into_inner);
            let out = ran_out(&crowd, id);
            crowd.waiting.retain(|w| w.id != id);
            if out {
                return Err(busy(self.places));
            }
        }
        if crowd.in_use == crowd.opened {
            if crowd.room.is_some_and(|room| crowd.opened >= room) {
                crowd.refused += 1;
                drop(crowd);
                self.changed.notify_all();
                return Err(too_many());
            }
            crowd.opened += 1;
        }
        crowd.in_use += 1;
        crowd.most_in_use = crowd.most_in_use.max(crowd.in_use);
        crowd.entered.push(name);
        Ok(())
    }

    fn keep_if_held(&self) {
        let mut crowd = lock(&self.crowd);
        if crowd.to_hold == 0 {
            return;
        }
        crowd.to_hold -= 1;
        crowd.holds += 1;
        self.changed.notify_all();
        let mut crowd = self
            .changed
            .wait_while(crowd, |crowd| crowd.let_go == 0)
            .unwrap_or_else(PoisonError::into_inner);
        crowd.let_go -= 1;
    }
}

/// Whether the wait of the call `id` ran out at a [`Crowded::tick`].
fn ran_out(crowd: &Crowd, id: u64) -> bool {
    crowd.waiting.iter().any(|w| w.id == id && w.out)
}

/// The error of the state store's pool for a call that waited its checkout wait and got no
/// connection, in its words.
fn busy(places: usize) -> PackIndexError {
    PackIndexError::Store(StoreError::Unavailable(format!(
        "every one of the store's {places} connections stayed in use for {CHECKOUT_WAIT:?}"
    )))
}

/// The store's error for a connection the server refused for having too many, in its words.
fn too_many() -> PackIndexError {
    PackIndexError::Store(StoreError::Failed(
        "FATAL: sorry, too many clients already (SQLSTATE 53300)".to_owned(),
    ))
}

/// Gives a connection back to [`Crowded`] when a call ends.
struct Back<'c>(&'c Crowded);

impl Drop for Back<'_> {
    fn drop(&mut self) {
        lock(&self.0.crowd).in_use -= 1;
        self.0.changed.notify_all();
    }
}

impl PackIndex for Crowded {
    fn record_pack(&self, pack: &NewPack) -> Result<Recorded, PackIndexError> {
        self.call("record_pack", || self.inner.record_pack(pack))
    }

    fn pack(&self, key: &str) -> Result<Option<PackInfo>, PackIndexError> {
        self.call("pack", || self.inner.pack(key))
    }

    fn locate(&self, digests: &[BlobDigest]) -> Result<Vec<Option<Location>>, PackIndexError> {
        self.call("locate", || self.inner.locate(digests))
    }

    fn find_missing(&self, digests: &[BlobDigest]) -> Result<Vec<BlobDigest>, PackIndexError> {
        self.call("find_missing", || self.inner.find_missing(digests))
    }

    fn touch(&self, digests: &[BlobDigest]) -> Result<usize, PackIndexError> {
        self.call("touch", || self.inner.touch(digests))
    }

    fn dead_packs(&self, grace: Duration, limit: usize) -> Result<Vec<PackInfo>, PackIndexError> {
        self.call("dead_packs", || self.inner.dead_packs(grace, limit))
    }

    fn unreferenced_keys(&self, keys: &[String]) -> Result<Vec<String>, PackIndexError> {
        self.call("unreferenced_keys", || self.inner.unreferenced_keys(keys))
    }
}

impl ActionStore for Crowded {
    fn get_action(&self, action: &BlobDigest) -> Result<Option<ActionEntry>, PackIndexError> {
        self.call("get_action", || self.inner.get_action(action))
    }

    fn put_action(
        &self,
        action: &BlobDigest,
        result: &[u8],
        packs: &[NewPack],
    ) -> Result<ActionPut, PackIndexError> {
        self.call("put_action", || {
            self.inner.put_action(action, result, packs)
        })
    }

    fn delete_action(&self, action: &BlobDigest) -> Result<bool, PackIndexError> {
        self.call("delete_action", || self.inner.delete_action(action))
    }
}

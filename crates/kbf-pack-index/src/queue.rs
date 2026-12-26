//! The pack index's calls taking turns at its connections ([`Queued`]).
//!
//! The index has a pool of connections to the state store ([`Share::connections`] of them), and
//! a call holds one for as long as it runs. A burst of reads brings more calls at once than
//! there are connections. [`Queued`] puts each call in a line before it reaches the pool: a call
//! that finds every connection taken waits, in the order the calls came, until one is given
//! back, and the connection goes to the first call waiting, never to one that came later. A
//! call does not fail for want of a connection, however long it waits: the only bound on its
//! wait is its caller's, who may stop waiting for the answer (a client's deadline). At most
//! [`Share::connections`] calls are past the line at once, so the pool behind it, of as many
//! connections, has one for every call that reaches it and never makes a call wait itself.
//!
//! A [`PackIndex::locate`], [`PackIndex::find_missing`] or [`ActionStore::get_action`] that asks
//! exactly what another call of the same kind asks, while that call still waits in the line,
//! waits for that call's answer and takes it, and needs no connection of its own. The call it
//! joins has not begun its statement, so the answer is no older than one it would get itself. A
//! call that has begun is not joined: a call that comes after it asks again, and so sees what
//! was written after the first began. A call that ends without an answer (its thread panicked)
//! fails the calls that joined it.
//!
//! [`Queued::stats`] says how the line is doing: the calls in and waiting now, the calls that
//! waited (for a connection, or for the answer of a call they joined) and the time they waited,
//! by the clock the line was given, and the calls answered by another's statement.
//!
//! [`PackIndex::locate`]: crate::PackIndex::locate
//! [`PackIndex::find_missing`]: crate::PackIndex::find_missing
//! [`ActionStore::get_action`]: crate::action::ActionStore::get_action

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use kbf_state::{Clock, StoreError};

use crate::action::ActionEntry;
use crate::share::Share;
use crate::{BlobDigest, Location, PackIndexError};

mod forward;

/// The calls of the index `inner`, taking turns at its connections in the order they came.
pub struct Queued<I> {
    inner: I,
    share: Share,
    clock: Arc<dyn Clock>,
    line: Line,
    locates: Pending<Vec<BlobDigest>, Vec<Option<Location>>>,
    missing: Pending<Vec<BlobDigest>, Vec<BlobDigest>>,
    actions: Pending<BlobDigest, Option<ActionEntry>>,
    coalesced: AtomicU64,
}

/// How the calls of a [`Queued`] index take turns at its connections.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QueueStats {
    /// The connections the calls take turns at, and where the number came from.
    pub share: Share,
    /// The calls that have a connection now.
    pub in_use: usize,
    /// The calls waiting for a connection now.
    pub waiting: usize,
    /// The calls that waited: for a connection, or for the answer of a call they joined.
    pub waits: u64,
    /// The time those calls waited, added up, by the line's clock.
    pub waited: Duration,
    /// The calls answered by the statement of a call they joined.
    pub coalesced: u64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<I> Queued<I> {
    /// The calls of `inner`, which has `share`'s connections, taking turns at them; waits are
    /// timed by `clock`.
    #[must_use]
    pub fn new(inner: I, share: Share, clock: Arc<dyn Clock>) -> Queued<I> {
        Queued {
            inner,
            line: Line::new(share.connections.get()),
            share,
            clock,
            locates: Pending::new(),
            missing: Pending::new(),
            actions: Pending::new(),
            coalesced: AtomicU64::new(0),
        }
    }

    /// The index the calls are passed on to.
    #[must_use]
    pub fn inner(&self) -> &I {
        &self.inner
    }

    /// How the calls take turns, now and since the index was made.
    #[must_use]
    pub fn stats(&self) -> QueueStats {
        let line = lock(&self.line.state);
        QueueStats {
            share: self.share,
            in_use: line.in_use,
            waiting: line.waiting.len(),
            waits: line.waits,
            waited: line.waited,
            coalesced: self.coalesced.load(Ordering::Relaxed),
        }
    }

    /// Runs `call` in its turn: at once while a connection is free and no call waits, else once
    /// the calls that came before it have had theirs and a connection is given back.
    fn in_turn<T>(&self, call: impl FnOnce() -> T) -> T {
        let _turn = self.line.take(&*self.clock);
        call()
    }

    /// The answer of a call that asks `key` and still waits for its turn, if there is one; else
    /// `call` in its turn, whose answer goes to every call that joins it while it waits.
    fn shared<K: Ord + Clone, T: Clone>(
        &self,
        pending: &Pending<K, T>,
        key: K,
        call: impl FnOnce() -> Result<T, PackIndexError>,
    ) -> Result<T, PackIndexError> {
        let joined = {
            let mut calls = lock(&pending.calls);
            match calls.get(&key) {
                Some(slot) => Err(Arc::clone(slot)),
                None => {
                    let slot = Arc::new(Slot::new());
                    calls.insert(key.clone(), Arc::clone(&slot));
                    Ok(slot)
                }
            }
        };
        let slot = match joined {
            Ok(slot) => slot,
            Err(slot) => return self.joined(&slot),
        };
        let leading = Leading { slot, done: false };
        let turn = self.line.take(&*self.clock);
        // Begun: a call asking the same from now on asks again.
        lock(&pending.calls).remove(&key);
        let answer = call();
        drop(turn);
        leading.finish(answer.clone());
        answer
    }

    /// The answer of the call `slot` waits on, once it has one; the wait is counted with the
    /// line's.
    fn joined<T: Clone>(&self, slot: &Slot<T>) -> Result<T, PackIndexError> {
        self.coalesced.fetch_add(1, Ordering::Relaxed);
        let began = self.clock.now();
        let answer = slot.answer();
        self.line.waited(self.clock.now().since(began));
        answer
    }
}

/// The connections, and the calls in line for them.
struct Line {
    places: usize,
    state: Mutex<LineState>,
}

#[derive(Default)]
struct LineState {
    in_use: usize,
    /// The calls waiting, first come first.
    waiting: VecDeque<Arc<Waiter>>,
    waits: u64,
    waited: Duration,
}

/// A call in line: woken when a connection is handed to it.
#[derive(Default)]
struct Waiter {
    /// A connection was handed over to it; read and written under the line's lock.
    turn: AtomicBool,
    wake: Condvar,
}

impl Line {
    fn new(places: usize) -> Line {
        Line {
            places,
            state: Mutex::new(LineState::default()),
        }
    }

    /// A turn: a connection free now, if no call waits for one, else the one handed over when
    /// every call before this one has had its turn. The wait is counted, timed by `clock`.
    fn take(&self, clock: &dyn Clock) -> Turn<'_> {
        let mut state = lock(&self.state);
        if state.waiting.is_empty() && state.in_use < self.places {
            state.in_use += 1;
            return Turn(self);
        }
        let began = clock.now();
        let waiter = Arc::new(Waiter::default());
        state.waiting.push_back(Arc::clone(&waiter));
        let mut state = waiter
            .wake
            .wait_while(state, |_| !waiter.turn.load(Ordering::Relaxed))
            .unwrap_or_else(PoisonError::into_inner);
        state.waits += 1;
        state.waited = state.waited.saturating_add(clock.now().since(began));
        Turn(self)
    }

    /// Counts a wait of `took` that was not for a connection.
    fn waited(&self, took: Duration) {
        let mut state = lock(&self.state);
        state.waits += 1;
        state.waited = state.waited.saturating_add(took);
    }

    /// Hands a connection given back to the first call waiting, or frees it if none waits.
    fn give_back(&self) {
        let mut state = lock(&self.state);
        match state.waiting.pop_front() {
            Some(next) => {
                next.turn.store(true, Ordering::Relaxed);
                next.wake.notify_one();
            }
            None => state.in_use -= 1,
        }
    }
}

/// A connection taken from the [`Line`], given back on drop (a call that panics included).
struct Turn<'l>(&'l Line);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.give_back();
    }
}

/// The calls of one kind that still wait for their turn, by what they ask.
struct Pending<K, T> {
    calls: Mutex<BTreeMap<K, Arc<Slot<T>>>>,
}

impl<K, T> Pending<K, T> {
    fn new() -> Pending<K, T> {
        Pending {
            calls: Mutex::new(BTreeMap::new()),
        }
    }
}

/// Where a call's answer is left for the calls that joined it.
struct Slot<T> {
    answer: Mutex<Option<Result<T, PackIndexError>>>,
    ready: Condvar,
}

impl<T> Slot<T> {
    fn new() -> Slot<T> {
        Slot {
            answer: Mutex::new(None),
            ready: Condvar::new(),
        }
    }

    fn fill(&self, answer: Result<T, PackIndexError>) {
        *lock(&self.answer) = Some(answer);
        self.ready.notify_all();
    }
}

impl<T: Clone> Slot<T> {
    /// The answer, once there is one.
    fn answer(&self) -> Result<T, PackIndexError> {
        let answer = self
            .ready
            .wait_while(lock(&self.answer), |answer| answer.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        answer.clone().unwrap_or_else(ended)
    }
}

/// The call the others joined: its answer is theirs, and if it ends without one (it panicked),
/// they fail.
struct Leading<T> {
    slot: Arc<Slot<T>>,
    done: bool,
}

impl<T> Leading<T> {
    fn finish(mut self, answer: Result<T, PackIndexError>) {
        self.slot.fill(answer);
        self.done = true;
    }
}

impl<T> Drop for Leading<T> {
    fn drop(&mut self) {
        if !self.done {
            self.slot.fill(ended());
        }
    }
}

/// The answer of a call whose call ended without one.
fn ended<T>() -> Result<T, PackIndexError> {
    Err(PackIndexError::Store(StoreError::Failed(
        "the call whose answer this one waited for, which asked the same rows, ended without one"
            .to_owned(),
    )))
}

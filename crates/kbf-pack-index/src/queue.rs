//! The pack index's calls taking turns at its connections ([`Queued`]).
//!
//! The index has a pool of connections to the state store ([`Share::connections`] of them at
//! most), and a call holds one for as long as it runs. A burst of reads brings more calls at once
//! than there are connections. [`Queued`] puts each call in a line before it reaches the pool: a
//! call that finds every connection taken waits, in the order the calls came, until one is given
//! back, and the connection goes to the first call waiting, never to one that came later. A
//! call does not fail for want of a connection, however long it waits: the only bound on its
//! wait is its caller's, who may stop waiting for the answer (a client's deadline). At most as
//! many calls as the line lets past are past it at once, so the pool behind it, of
//! [`Share::connections`], has one for every call that reaches it and never makes a call wait
//! itself.
//!
//! **A server with no connection left.** The share is worked out from the server's settings and
//! the frontends the operator counted; the server may still have no connection left when the
//! pool opens one: more frontends share it than were counted (a start-first roll runs two of
//! each while it lasts), or other clients hold connections. The server then refuses the
//! connection (SQLSTATE 53300, `too_many_connections`), and the call that met the refusal does
//! not fail: it goes back to the head of the line, and the line lets past from then on only as
//! many calls as the index's other calls running then, which hold the connections the pool has
//! (it opens one only when none is free). The call runs when the next of them is given back.
//! When the index holds no other connection, the call keeps its turn and asks again after
//! [`ALONE_RETRY`]. The line lets one more call past again each [`REGROW`] by its clock, while
//! calls wait for one (when a call comes, or a connection is given back), up to
//! [`Share::connections`]: a connection the server has room for again is taken, and one it
//! refuses brings the line back down. A frontend so never holds more of the server's
//! connections than the server gives it, and a read never fails because the server is full: it
//! waits, as for a busy pool.
//!
//! A [`PackIndex::locate`], [`PackIndex::find_missing`] or [`ActionStore::get_action`] that asks
//! exactly what another call of the same kind asks, while that call still waits in the line,
//! waits for that call's answer and takes it, and needs no connection of its own. The call it
//! joins has not begun its statement, so the answer is no older than one it would get itself. A
//! call that has begun is not joined: a call that comes after it asks again, and so sees what
//! was written after the first began. A call that ends without an answer (its thread panicked)
//! fails the calls that joined it.
//!
//! [`Queued::stats`] says how the line is doing: the calls in and waiting now, the calls it lets
//! past now, the calls that waited (for a connection, or for the answer of a call they joined)
//! and the time they waited, by the clock the line was given, the calls answered by another's
//! statement, and the connections the server refused.
//!
//! [`PackIndex::locate`]: crate::PackIndex::locate
//! [`PackIndex::find_missing`]: crate::PackIndex::find_missing
//! [`ActionStore::get_action`]: crate::action::ActionStore::get_action

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use kbf_state::{Clock, StoreError, StoreTime};

use crate::action::ActionEntry;
use crate::share::Share;
use crate::{BlobDigest, Location, PackIndexError};

mod forward;

/// How long, by the line's clock, a line that a refused connection brought down waits before it
/// lets one more call past, while calls wait for one: at most one refused connection a second
/// while the server stays full, and one more connection a second once it has room.
pub const REGROW: Duration = Duration::from_secs(1);

/// How long a call whose connection the server refused waits before it asks again, when the
/// index holds no other connection whose return could wake it.
pub const ALONE_RETRY: Duration = Duration::from_secs(1);

/// The end of the state store's words for a connection the server refused because it has too
/// many: SQLSTATE 53300 (`too_many_connections`), which the store's error names last.
const TOO_MANY: &str = "(SQLSTATE 53300)";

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
    /// The calls the line lets past at once now: [`Share::connections`], or fewer since the
    /// server refused a connection.
    pub open: usize,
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
    /// The connections the server refused for having too many (SQLSTATE 53300); each call that
    /// met one waited and asked again.
    pub refused: u64,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether `err` is the server's refusal of a connection for having too many.
fn refused(err: &PackIndexError) -> bool {
    matches!(err, PackIndexError::Store(StoreError::Failed(why)) if why.ends_with(TOO_MANY))
}

impl<I> Queued<I> {
    /// The calls of `inner`, which has `share`'s connections, taking turns at them; waits are
    /// timed by `clock`.
    #[must_use]
    pub fn new(inner: I, share: Share, clock: Arc<dyn Clock>) -> Queued<I> {
        Queued {
            inner,
            line: Line::new(share.connections.get(), Arc::clone(&clock)),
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
            open: line.open,
            in_use: line.in_use,
            waiting: line.waiting.len(),
            waits: line.waits,
            waited: line.waited,
            coalesced: self.coalesced.load(Ordering::Relaxed),
            refused: line.refused,
        }
    }

    /// Runs `call` in its turn: at once while the line lets a call past and no call waits, else
    /// once the calls that came before it have had theirs and a connection is given back.
    fn in_turn<T>(
        &self,
        call: impl Fn() -> Result<T, PackIndexError>,
    ) -> Result<T, PackIndexError> {
        let turn = self.line.take();
        self.run(turn, call)
    }

    /// Runs `call` in `turn`, and again in the turn it gets back each time the server refuses
    /// the call a connection ([`Line::refused`]). A call of the Postgres index takes its
    /// connection before its first statement, so a refused call has written nothing; the one
    /// call that takes a second connection, the record of a pack recorded before, takes it for
    /// the pack's use, which asking again writes again, as it would have.
    fn run<T>(
        &self,
        mut turn: Turn<'_>,
        call: impl Fn() -> Result<T, PackIndexError>,
    ) -> Result<T, PackIndexError> {
        loop {
            match call() {
                Err(err) if refused(&err) => self.line.refused(&mut turn),
                answer => return answer,
            }
        }
    }

    /// The answer of a call that asks `key` and still waits for its turn, if there is one; else
    /// `call` in its turn, whose answer goes to every call that joins it while it waits.
    fn shared<K: Ord + Clone, T: Clone>(
        &self,
        pending: &Pending<K, T>,
        key: K,
        call: impl Fn() -> Result<T, PackIndexError>,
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
        let turn = self.line.take();
        // Begun: a call asking the same from now on asks again.
        lock(&pending.calls).remove(&key);
        let answer = self.run(turn, call);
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
    /// The most calls let past at once: [`Share::connections`].
    places: usize,
    /// The clock that times the waits and the line's growth.
    clock: Arc<dyn Clock>,
    state: Mutex<LineState>,
}

struct LineState {
    /// The calls let past at once now: `places`, or fewer since the server refused a connection.
    open: usize,
    /// When `open` last moved while below `places`; `None` while it is `places`.
    capped_at: Option<StoreTime>,
    /// The calls past the line: running, or handed a turn and not yet woken.
    in_use: usize,
    /// The calls waiting, first come first.
    waiting: VecDeque<Arc<Waiter>>,
    waits: u64,
    waited: Duration,
    refused: u64,
}

/// A call in line: woken when a connection is handed to it.
#[derive(Default)]
struct Waiter {
    /// A connection was handed over to it; read and written under the line's lock.
    turn: AtomicBool,
    wake: Condvar,
}

impl Line {
    fn new(places: usize, clock: Arc<dyn Clock>) -> Line {
        Line {
            places,
            clock,
            state: Mutex::new(LineState {
                open: places,
                capped_at: None,
                in_use: 0,
                waiting: VecDeque::new(),
                waits: 0,
                waited: Duration::ZERO,
                refused: 0,
            }),
        }
    }

    /// A turn: a place free now, if no call waits for one, else the one handed over when every
    /// call before this one has had its turn. The wait is counted, timed by the line's clock.
    fn take(&self) -> Turn<'_> {
        let mut state = lock(&self.state);
        if state.waiting.is_empty() && state.in_use < state.open {
            state.in_use += 1;
            return Turn::of(self);
        }
        let began = self.clock.now();
        let waiter = Arc::new(Waiter::default());
        state.waiting.push_back(Arc::clone(&waiter));
        if self.grow(&mut state, began) {
            hand_over(&mut state);
        }
        if waiter.turn.load(Ordering::Relaxed) {
            // The place the line let past again went to this call, first in line: no wait.
            return Turn::of(self);
        }
        self.wait_turn(state, &waiter, began);
        Turn::of(self)
    }

    /// Lets one more call past, if the line is below `places` and [`REGROW`] has passed since it
    /// last moved, by `now`.
    fn grow(&self, state: &mut LineState, now: StoreTime) -> bool {
        let Some(at) = state.capped_at else {
            return false;
        };
        if now.since(at) < REGROW {
            return false;
        }
        state.open = (state.open + 1).min(self.places);
        state.capped_at = (state.open < self.places).then_some(now);
        true
    }

    /// Waits, under the line's lock `state`, until a connection is handed to `waiter`, and counts
    /// the wait since `began`.
    fn wait_turn(&self, state: MutexGuard<'_, LineState>, waiter: &Waiter, began: StoreTime) {
        let mut state = waiter
            .wake
            .wait_while(state, |_| !waiter.turn.load(Ordering::Relaxed))
            .unwrap_or_else(PoisonError::into_inner);
        state.waits += 1;
        state.waited = state.waited.saturating_add(self.clock.now().since(began));
    }

    /// Makes `turn`, in which the server refused a call a connection, the turn to ask again in.
    /// The line comes down to the calls running beside it, which hold every connection the pool
    /// has, and the call waits at the head of the line for the next of them to be given back.
    /// With none beside it, it keeps its turn and waits [`ALONE_RETRY`].
    fn refused<'l>(&'l self, turn: &mut Turn<'l>) {
        let mut state = lock(&self.state);
        // Read under the lock, as `take` reads it: a call seen reading it is in line once the
        // lock is let go.
        let began = self.clock.now();
        state.refused += 1;
        let beside = state.in_use - 1;
        state.open = state.open.min(beside).max(1);
        state.capped_at = (state.open < self.places).then_some(began);
        if beside == 0 {
            drop(state);
            std::thread::sleep(ALONE_RETRY);
            return;
        }
        // The turn goes back without being handed on: the line lets past no more than the calls
        // beside this one, and this one, first in line, gets the next of theirs given back.
        turn.0 = None;
        state.in_use -= 1;
        let waiter = Arc::new(Waiter::default());
        state.waiting.push_front(Arc::clone(&waiter));
        self.wait_turn(state, &waiter, began);
        *turn = Turn::of(self);
    }

    /// Counts a wait of `took` that was not for a connection.
    fn waited(&self, took: Duration) {
        let mut state = lock(&self.state);
        state.waits += 1;
        state.waited = state.waited.saturating_add(took);
    }

    /// Takes back a connection given back, and hands what the line lets past to the calls
    /// waiting first: one more, if the line a refusal brought down may grow by now.
    fn give_back(&self) {
        let mut state = lock(&self.state);
        state.in_use -= 1;
        if state.capped_at.is_some() && !state.waiting.is_empty() {
            let now = self.clock.now();
            self.grow(&mut state, now);
        }
        hand_over(&mut state);
    }
}

/// Hands a turn to each call waiting first, while the line lets more calls past than are past it.
fn hand_over(state: &mut LineState) {
    while state.in_use < state.open {
        let Some(next) = state.waiting.pop_front() else {
            return;
        };
        state.in_use += 1;
        next.turn.store(true, Ordering::Relaxed);
        next.wake.notify_one();
    }
}

/// A connection taken from the [`Line`], given back on drop (a call that panics included),
/// unless the line took it back itself (`None`).
struct Turn<'l>(Option<&'l Line>);

impl<'l> Turn<'l> {
    fn of(line: &'l Line) -> Turn<'l> {
        Turn(Some(line))
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        if let Some(line) = self.0 {
            line.give_back();
        }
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

#[cfg(test)]
mod tests {
    use kbf_state::StoreError;

    use super::refused;
    use crate::PackIndexError;

    /// Asserts that only the store's failure naming SQLSTATE 53300 last is a refused connection:
    /// the words of a full server and of a role or database at its own limit are; another
    /// SQLSTATE, the code anywhere but at the end, the store's busy pool and an error that is not
    /// the store's are not.
    #[test]
    fn only_the_servers_too_many_connections_is_a_refusal() {
        let failed = |why: &str| PackIndexError::Store(StoreError::Failed(why.to_owned()));
        for why in [
            "FATAL: sorry, too many clients already (SQLSTATE 53300)",
            "FATAL: too many connections for role \"kbf\" (SQLSTATE 53300)",
            "FATAL: too many connections for database \"kbf\" (SQLSTATE 53300)",
        ] {
            assert!(refused(&failed(why)), "{why}");
        }
        let not = [
            failed("FATAL: out of memory (SQLSTATE 53200)"),
            failed("ERROR: (SQLSTATE 53300) named in a statement's words, not last"),
            PackIndexError::Store(StoreError::Unavailable(
                "every one of the store's 8 connections stayed in use (SQLSTATE 53300)".to_owned(),
            )),
            PackIndexError::NotMigrated,
        ];
        for err in not {
            assert!(!refused(&err), "{err}");
        }
    }
}

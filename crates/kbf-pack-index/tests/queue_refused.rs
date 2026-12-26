//! The pack index's calls when the server has no connection left for its pool ([`Queued`]), over
//! the stand-in pool and server of [`Crowded`], which refuses a connection past the room the test
//! gives it with the store's words for SQLSTATE 53300, and a stand-in clock that only the test
//! moves ([`Ticks`]). No test reads the wall clock or asserts on time; each waits for the event
//! it needs (calls holding a connection, the server refusing one, a call reading the clock as
//! its wait begins). The call alone in its index waits `queue::ALONE_RETRY` before it asks
//! again, which is real time: that test waits it at least once, and asserts only what the calls
//! answer.

use std::num::NonZeroUsize;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use kbf_pack_index::crowded::{CHECKOUT_WAIT, Crowded, Ticks};
use kbf_pack_index::queue::{Queued, REGROW};
use kbf_pack_index::{BlobDigest, Location, NewPack, PackBlob, PackIndex, PackIndexError};

/// The connections of the index's pool, and of the stand-in pool.
const PLACES: usize = 3;

/// The key of the one pack the index holds.
const KEY: &str = "cas/f/fe1/1/1";

/// The pool's connections: [`PLACES`].
fn connections() -> NonZeroUsize {
    NonZeroUsize::new(PLACES).expect("a few")
}

fn digest(n: u8) -> BlobDigest {
    BlobDigest {
        hash: [n; 32],
        size: 10,
    }
}

/// The pack under [`KEY`], with the blob 1 in it.
fn pack() -> NewPack {
    NewPack {
        key: KEY.to_owned(),
        writer: "fe1".to_owned(),
        size: 10,
        blobs: vec![PackBlob {
            digest: digest(1),
            offset: 0,
        }],
    }
}

type Located = Result<Vec<Option<Location>>, PackIndexError>;

/// The pack keys a locate answered, one for each digest asked.
fn keys(located: Located) -> Result<Vec<Option<String>>, PackIndexError> {
    located.map(|found| {
        found
            .into_iter()
            .map(|at| at.map(|at| at.pack_key))
            .collect()
    })
}

/// A queued index over the stand-in pool, holding [`pack`], on a server with room for `room`
/// connections: the one that recorded the pack among them, when there is any room.
struct Rig {
    queued: Arc<Queued<Crowded>>,
    ticks: Arc<Ticks>,
}

fn rig(room: usize) -> Rig {
    let ticks = Arc::new(Ticks::default());
    let crowded = Crowded::new(PLACES, Arc::clone(&ticks));
    let queued = Arc::new(Queued::new(crowded, connections(), ticks.clone()));
    if room > 0 {
        queued.record_pack(&pack()).expect("recorded");
    }
    queued.inner().room(room);
    Rig { queued, ticks }
}

impl Rig {
    fn crowd(&self) -> &Crowded {
        self.queued.inner()
    }

    /// Starts `call` on a thread of its own.
    fn start<T: Send + 'static>(
        &self,
        call: impl FnOnce(&Queued<Crowded>) -> T + Send + 'static,
    ) -> JoinHandle<T> {
        let queued = Arc::clone(&self.queued);
        thread::spawn(move || call(&queued))
    }

    /// Starts `call` and returns once it waits in line: once it has read the clock as its wait
    /// began.
    fn start_waiting<T: Send + 'static>(
        &self,
        call: impl FnOnce(&Queued<Crowded>) -> T + Send + 'static,
    ) -> JoinHandle<T> {
        let seen = self.ticks.reads();
        let started = self.start(call);
        self.ticks.wait_past(seen);
        started
    }

    /// Starts a locate of blob 1 that keeps its connection until let go, and returns once it
    /// holds it.
    fn hold_one(&self) -> JoinHandle<Located> {
        self.crowd().hold(1);
        let holder = self.start(|queued| queued.locate(&[digest(1)]));
        self.crowd().wait_held(1);
        holder
    }

    /// Blocks until `n` calls wait in the line, asking its numbers a millisecond apart a bounded
    /// number of times, and fails the test if they never do.
    fn wait_in_line(&self, n: usize) {
        for _ in 0..60_000 {
            if self.queued.stats().waiting == n {
                return;
            }
            thread::sleep(Duration::from_millis(1));
        }
        panic!("never {n} calls in line: {:?}", self.queued.stats());
    }

    /// Starts `call`, which the server refuses a connection, and returns once it waits in line
    /// for one: once the server has refused it and it has read the clock as its wait began.
    fn start_refused<T: Send + 'static>(
        &self,
        call: impl FnOnce(&Queued<Crowded>) -> T + Send + 'static,
    ) -> JoinHandle<T> {
        let refused = self.crowd().refused();
        let seen = self.ticks.reads();
        let started = self.start(call);
        self.crowd().wait_refused(refused + 1);
        self.ticks.wait_past(seen);
        started
    }
}

/// Asserts that a locate the server refuses a connection, while another call holds the one
/// connection the pool has, does not fail: it waits first in line and is answered on the
/// connection given back, the line lets one call past from then on, and the pool opens no
/// connection past the server's room.
#[test]
fn a_locate_the_server_refuses_waits_for_the_connection_the_index_holds() {
    let rig = rig(1);
    let holder = rig.hold_one();

    let refused = rig.start_refused(|queued| queued.locate(&[digest(1), digest(2)]));
    let stats = rig.queued.stats();
    assert_eq!((stats.open, stats.in_use, stats.waiting), (1, 1, 1));
    assert_eq!(stats.refused, 1);
    rig.crowd().let_go(1);

    assert_eq!(
        keys(refused.join().expect("the call ends")),
        Ok(vec![Some(KEY.to_owned()), None])
    );
    assert_eq!(
        keys(holder.join().expect("the holder ends")),
        Ok(vec![Some(KEY.to_owned())])
    );
    let stats = rig.queued.stats();
    assert_eq!((stats.open, stats.in_use, stats.waiting), (1, 0, 0));
    assert_eq!((stats.refused, stats.waits), (1, 1));
    assert_eq!(
        rig.crowd().opened(),
        1,
        "the pool opened none past the room"
    );
}

/// Asserts that a call that fails for a reason other than the server's refusal is answered with
/// that failure at once and is not asked again: two locates the line lets past wait at a
/// stand-in pool of one connection that another call holds, and once their checkout wait runs
/// out each fails with the pool's own words, the line stays as it was (nothing refused, nothing
/// waiting in it) and the call holding the connection is answered.
#[test]
fn a_call_that_fails_another_way_is_answered_with_its_failure_and_not_asked_again() {
    let ticks = Arc::new(Ticks::default());
    let crowded = Crowded::new(1, Arc::clone(&ticks));
    let rig = Rig {
        queued: Arc::new(Queued::new(crowded, connections(), ticks.clone())),
        ticks,
    };
    let holder = rig.hold_one();
    let first = rig.start_waiting(|queued| queued.locate(&[digest(2)]));
    let second = rig.start_waiting(|queued| queued.locate(&[digest(3)]));
    assert_eq!(rig.crowd().waiting(), 2);

    rig.ticks.advance(CHECKOUT_WAIT);
    rig.crowd().tick();
    for call in [first, second] {
        let failed = call.join().expect("the call ends").expect_err("busy");
        assert_eq!(
            failed.to_string(),
            "state store busy: every one of the store's 1 connections stayed in use for 10s"
        );
    }
    let stats = rig.queued.stats();
    assert_eq!(
        (stats.open, stats.in_use, stats.waiting, stats.refused),
        (PLACES, 1, 0, 0),
        "{stats:?}"
    );
    rig.crowd().let_go(1);
    assert_eq!(
        keys(holder.join().expect("the holder ends")),
        Ok(vec![None])
    );
    assert_eq!(rig.crowd().refused(), 0);
}

/// Asserts that once the line is down to one, a call that finds that one in use waits in line
/// and does not reach the pool (the server refuses nothing more), and runs when it is given
/// back; the calls the line has let past never pass the one.
#[test]
fn a_line_a_refusal_brought_down_lets_past_only_what_the_pool_holds() {
    let rig = rig(1);
    let holder = rig.hold_one();
    let refused = rig.start_refused(|queued| queued.touch(&[digest(1)]));

    let behind = rig.start_waiting(|queued| queued.pack(KEY));
    assert_eq!(rig.queued.stats().waiting, 2);
    rig.crowd().let_go(1);

    assert_eq!(refused.join().expect("the call ends"), Ok(1));
    let found = behind.join().expect("the call ends").expect("answered");
    assert_eq!(found.map(|info| info.key), Some(KEY.to_owned()));
    holder.join().expect("the holder ends").expect("answered");
    assert_eq!(
        rig.crowd().refused(),
        1,
        "the call behind never reached the pool"
    );
    assert_eq!(rig.crowd().most_in_use(), 1);
}

/// Asserts that a line a refusal brought down lets one more call past once [`REGROW`] has passed
/// by its clock, and not before: a call that finds the one in use a millisecond short waits; at
/// [`REGROW`] the line lets one more past, which goes to the first call waiting and takes a
/// connection the server has room for again. The line grows so back to the whole pool, the
/// next call let past at once by the growth, and then stays there.
#[test]
fn the_line_lets_one_more_call_past_each_regrow_up_to_the_connections() {
    let rig = rig(1);
    let holder = rig.hold_one();
    let refused = rig.start_refused(|queued| queued.touch(&[digest(1)]));
    rig.crowd().room(PLACES);

    rig.ticks.advance(REGROW - Duration::from_millis(1));
    let early = rig.start_waiting(|queued| queued.touch(&[digest(1)]));
    assert_eq!(rig.queued.stats().open, 1, "not yet");
    rig.ticks.advance(Duration::from_millis(1));
    rig.crowd().hold(1);
    let late = rig.start(|queued| queued.touch(&[digest(1)]));
    rig.crowd().wait_held(2);
    let stats = rig.queued.stats();
    assert_eq!(
        (stats.open, stats.in_use, stats.waiting),
        (2, 2, 2),
        "the place went to the refused call, first in line: {stats:?}"
    );
    rig.crowd().let_go(2);
    for call in [refused, early, late] {
        assert_eq!(call.join().expect("the call ends"), Ok(1));
    }
    holder.join().expect("the holder ends").expect("answered");
    assert_eq!(rig.crowd().opened(), 2);

    rig.ticks.advance(REGROW);
    rig.crowd().hold(PLACES);
    let calls: Vec<_> = (0..PLACES)
        .map(|n| {
            let call = rig.start(|queued| queued.touch(&[digest(1)]));
            rig.crowd().wait_held(3 + n);
            call
        })
        .collect();
    let stats = rig.queued.stats();
    assert_eq!(
        (stats.open, stats.in_use, stats.waiting),
        (PLACES, PLACES, 0)
    );
    rig.crowd().let_go(PLACES);
    for call in calls {
        assert_eq!(call.join().expect("the call ends"), Ok(1));
    }
    rig.ticks.advance(REGROW * 10);
    assert_eq!(rig.queued.pack("gone"), Ok(None));
    let stats = rig.queued.stats();
    assert_eq!(
        (stats.open, stats.refused),
        (PLACES, 1),
        "never past the pool"
    );
    assert_eq!(rig.crowd().opened(), PLACES);
}

/// Asserts that a place the line lets past again at [`REGROW`], whose call the server refuses
/// again, brings the line back down to the calls beside it: the refused call, which the place
/// went to, waits first in line again, the call that came at [`REGROW`] waits behind it, and
/// both are answered on the connection given back.
#[test]
fn a_call_let_past_again_that_is_refused_again_brings_the_line_back_down() {
    let rig = rig(1);
    let holder = rig.hold_one();
    let refused = rig.start_refused(|queued| queued.touch(&[digest(1)]));
    rig.ticks.advance(REGROW);

    // Three reads of the clock: the call that comes as its wait begins, the refused call as it
    // wakes with the place, and the refused call as the server refuses it again.
    let seen = rig.ticks.reads();
    let behind = rig.start(|queued| queued.touch(&[digest(1)]));
    rig.crowd().wait_refused(2);
    rig.ticks.wait_past(seen + 2);
    let stats = rig.queued.stats();
    assert_eq!(
        (stats.open, stats.in_use, stats.waiting, stats.refused),
        (1, 1, 2, 2),
        "{stats:?}"
    );
    rig.crowd().let_go(1);

    assert_eq!(refused.join().expect("the call ends"), Ok(1));
    assert_eq!(behind.join().expect("the call ends"), Ok(1));
    holder.join().expect("the holder ends").expect("answered");
    assert_eq!(rig.crowd().opened(), 1);
}

/// Asserts that a call the server refuses while its index holds no other connection keeps its
/// turn and asks again: it is answered once the server has room, the call that came behind it
/// waits in line and is answered after it, and neither fails.
#[test]
fn a_call_refused_alone_asks_again_and_is_answered_once_the_server_has_room() {
    let rig = rig(0);
    let alone = rig.start_refused(|queued| queued.record_pack(&pack()));
    // Waited for in the line itself: the call alone reads the clock again each time it asks.
    let behind = rig.start(|queued| queued.pack(KEY));
    rig.wait_in_line(1);
    let stats = rig.queued.stats();
    assert_eq!((stats.open, stats.in_use, stats.waiting), (1, 1, 1));
    rig.crowd().room(1);

    assert!(
        alone
            .join()
            .expect("the call ends")
            .expect("recorded")
            .created
    );
    let found = behind.join().expect("the call ends").expect("answered");
    assert_eq!(found.map(|info| info.key), Some(KEY.to_owned()));
    assert!(rig.crowd().refused() >= 1);
    assert_eq!(rig.crowd().opened(), 1);
}

/// Asserts that a connection given back lets the line grow once [`REGROW`] has passed, with no
/// call coming: the two calls waiting when the holder gives its connection back both go past,
/// on the connection given back and one the server has room for again.
#[test]
fn a_connection_given_back_lets_the_line_grow_with_no_call_coming() {
    let rig = rig(1);
    let holder = rig.hold_one();
    let refused = rig.start_refused(|queued| queued.touch(&[digest(1)]));
    let second = rig.start_waiting(|queued| queued.touch(&[digest(1)]));
    rig.crowd().room(PLACES);
    rig.ticks.advance(REGROW);

    rig.crowd().hold(2);
    rig.crowd().let_go(1);
    rig.crowd().wait_held(2);
    let stats = rig.queued.stats();
    assert_eq!(
        (stats.open, stats.in_use, stats.waiting),
        (2, 2, 0),
        "both waiting calls went past: {stats:?}"
    );
    rig.crowd().wait_held(3);
    rig.crowd().let_go(2);

    holder.join().expect("the holder ends").expect("answered");
    assert_eq!(refused.join().expect("the call ends"), Ok(1));
    assert_eq!(second.join().expect("the call ends"), Ok(1));
    assert_eq!(rig.crowd().opened(), 2);
}

/// Asserts that a pool of one connection is never passed: a call refused alone in an index of
/// one connection leaves the line at one, a call that comes after [`REGROW`] waits behind it
/// instead of being let past, and both are answered once the server has room.
#[test]
fn a_pool_of_one_connection_stays_one_after_a_refusal() {
    let ticks = Arc::new(Ticks::default());
    let one = NonZeroUsize::MIN;
    let crowded = Crowded::new(1, Arc::clone(&ticks));
    crowded.room(0);
    let rig = Rig {
        queued: Arc::new(Queued::new(crowded, one, ticks.clone())),
        ticks,
    };
    let alone = rig.start_refused(|queued| queued.record_pack(&pack()));
    rig.ticks.advance(REGROW);

    let behind = rig.start(|queued| queued.pack(KEY));
    rig.wait_in_line(1);
    let stats = rig.queued.stats();
    assert_eq!((stats.open, stats.in_use, stats.waiting), (1, 1, 1));
    rig.crowd().room(1);

    assert!(
        alone
            .join()
            .expect("the call ends")
            .expect("recorded")
            .created
    );
    let found = behind.join().expect("the call ends").expect("answered");
    assert_eq!(found.map(|info| info.key), Some(KEY.to_owned()));
    assert_eq!(rig.queued.stats().open, 1);
    assert_eq!(rig.crowd().most_in_use(), 1);
}
